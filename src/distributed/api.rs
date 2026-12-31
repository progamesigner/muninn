use super::{Call, Empty, Grant, MuninnServer, Peer, Role, VaultTime, config};
use crate::MuninnError;
use anyhow::Result;
use clap::Parser as _;
use rmcp::{
    ErrorData,
    model::{CallToolResult, ContentBlock, JsonObject},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::{Instant, timeout, timeout_at};

/// How long API waits for the result of a write.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long Vault may queue a write. The rest of the timeout is for running it and answering.
const WRITE_QUEUE: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Route {
    Write,
    Fresh,
    Search,
}

pub(super) fn route(name: &str) -> Option<Route> {
    Some(match name {
        "write_memory_note"
        | "write_memory_notes"
        | "edit_memory_note"
        | "delete_memory_note"
        | "rename_memory_note"
        | "update_note_properties"
        | "append_diary_entry" => Route::Write,
        "read_memory_note" | "read_memory_notes" | "read_note_properties" => Route::Fresh,
        "list_memory_notes" | "load_session_context" | "recall_memory_notes" => Route::Search,
        _ => return None,
    })
}

#[derive(Clone)]
pub(crate) struct Remote {
    vault: Peer,
    search: Vec<Peer>,
    next: Arc<AtomicUsize>,
}

fn failure(code: &str, message: &str, retryable: bool) -> CallToolResult {
    let mut result = CallToolResult::error(vec![ContentBlock::text(message.to_string())]);
    result.structured_content = Some(json!({"code":code,"message":message,"retryable":retryable}));
    result
}

impl Remote {
    async fn search(&self, call: Call) -> Result<Vec<u8>> {
        let start = self.next.fetch_add(1, Ordering::Relaxed);
        timeout(Duration::from_secs(30), async {
            for offset in 0..self.search.len() {
                let peer = &self.search[start.wrapping_add(offset) % self.search.len()];
                match peer.client().execute(peer.request(call.clone())).await {
                    Ok(reply) => return Ok(reply.into_inner().result),
                    Err(e) if e.code() == tonic::Code::Unavailable => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            anyhow::bail!("no ready Search")
        })
        .await?
    }

    pub(crate) fn render<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        scope: &BTreeMap<String, String>,
        grant: &Grant,
    ) -> Result<T, MuninnError> {
        let unavailable = || MuninnError::Transport {
            message: "Search unavailable".into(),
        };
        let call = Call {
            tool: method.into(),
            arguments: serde_json::to_vec(scope).expect("scope"),
            grant: serde_json::to_vec(grant).expect("grant"),
            start_before: None,
        };
        let data = tokio::runtime::Handle::current()
            .block_on(self.search(call))
            .map_err(|_| unavailable())?;
        serde_json::from_slice(&data).map_err(|_| unavailable())
    }

    pub(crate) async fn call(
        &self,
        name: &str,
        args: &JsonObject,
        grant: &Grant,
    ) -> Result<CallToolResult, ErrorData> {
        let route = route(name)
            .ok_or_else(|| ErrorData::invalid_params(format!("unknown tool '{name}'"), None))?;
        let mut call = Call {
            tool: name.to_string(),
            arguments: serde_json::to_vec(args).expect("JSON arguments"),
            grant: serde_json::to_vec(grant).expect("grant"),
            start_before: None,
        };
        if route != Route::Search {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut delay = Duration::from_millis(100);
            loop {
                let mut client = self.vault.client();
                // Probe a pooled connection before dispatch. Only the probe may be replayed.
                let ready = route == Route::Fresh
                    || match timeout_at(deadline, client.probe(self.vault.request(Empty {}))).await
                    {
                        Ok(Ok(now)) => {
                            let now = now.into_inner();
                            // Vault versions without a clock ignore the limit.
                            call.start_before = (!now.epoch.is_empty()).then(|| VaultTime {
                                millis: now.millis + WRITE_QUEUE.as_millis() as u64,
                                ..now
                            });
                            true
                        }
                        _ => false,
                    };
                if ready {
                    // Never replay a mutation after handing its bytes to the transport.
                    let reply = timeout(
                        if route == Route::Fresh {
                            Duration::from_secs(5)
                        } else {
                            WRITE_TIMEOUT
                        },
                        client.execute(self.vault.request(call.clone())),
                    )
                    .await;
                    // Only Vault itself answers a write with this status; the transport never does.
                    let not_started =
                        matches!(&reply, Ok(Err(e)) if e.code() == tonic::Code::Aborted);
                    if let Ok(Ok(response)) = reply
                        && let Ok(result) = serde_json::from_slice(&response.into_inner().result)
                    {
                        return Ok(result);
                    }
                    if route == Route::Write && not_started {
                        super::metrics::REFUSED_WRITES.fetch_add(1, Ordering::Relaxed);
                        return Ok(failure(
                            "vault_unavailable",
                            "Vault is busy. No changes were made. Retry shortly.",
                            true,
                        ));
                    }
                    if route == Route::Write {
                        super::metrics::UNKNOWN_WRITES.fetch_add(1, Ordering::Relaxed);
                        return Ok(failure(
                            "write_outcome_unknown",
                            "The write may have completed. Check the note before retrying.",
                            false,
                        ));
                    }
                    break;
                }
                if route == Route::Fresh {
                    break;
                }
                if Instant::now() >= deadline {
                    super::metrics::REFUSED_WRITES.fetch_add(1, Ordering::Relaxed);
                    return Ok(failure(
                        "vault_unavailable",
                        "Vault unavailable. No changes were sent. Retry shortly.",
                        true,
                    ));
                }
                let jitter =
                    Duration::from_millis(getrandom::u32().unwrap_or_default() as u64 % 100);
                tokio::time::sleep_until((Instant::now() + delay + jitter).min(deadline)).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
        let Ok(mut result) = self
            .search(call)
            .await
            .and_then(|data| Ok(serde_json::from_slice::<CallToolResult>(&data)?))
        else {
            return Ok(failure(
                "search_unavailable",
                "Search unavailable. Retry shortly.",
                true,
            ));
        };
        if route == Route::Fresh {
            super::metrics::FALLBACKS.fetch_add(1, Ordering::Relaxed);
            result.content.push(ContentBlock::text(
                "Vault unavailable. This snapshot may be stale.",
            ));
            if let Some(serde_json::Value::Object(ref mut obj)) = result.structured_content {
                obj.insert("stale".into(), true.into());
            }
        }
        Ok(result)
    }
}

pub async fn api() -> Result<()> {
    let cli = super::Cli::parse();
    let scratch = tempfile::tempdir()?;
    let root = scratch.path().join("schema");
    std::fs::create_dir(&root)?;
    let mut config = config(cli, Some(&root))?;
    config.lock_dir = scratch.path().join("locks");
    let mut server = MuninnServer::new(&config)?;
    server.remote = Some(Remote {
        vault: Peer::new(std::env::var("MUNINN_VAULT_URL")?, Role::Api)?,
        search: std::env::var("MUNINN_SEARCH_URL")?
            .split(',')
            .map(|s| Peer::new(s.trim().to_string(), Role::Api))
            .collect::<Result<_>>()?,
        next: Arc::default(),
    });
    crate::transport::serve(&config, server).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn all_advertised_tools_have_a_route() {
        for tool in crate::tools::TOOL_NAMES {
            assert!(route(tool).is_some(), "{tool}");
        }
        assert!(route("recall_memory_notes") == Some(Route::Search));
        assert!(route("unknown").is_none());
    }

    #[tokio::test]
    async fn lost_write_reply_is_not_replayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = tonic::transport::Endpoint::from_shared(format!(
            "http://{}",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let peer = Peer {
            channel: endpoint.connect_lazy(),
            token: "test".parse().unwrap(),
        };
        let remote = Remote {
            vault: peer.clone(),
            search: vec![peer],
            next: Arc::default(),
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let router = axum::Router::new()
            .route(
                "/muninn.v1.Cluster/Probe",
                axum::routing::post(|| async {
                    (
                        [("content-type", "application/grpc"), ("grpc-status", "0")],
                        vec![0u8; 5],
                    )
                }),
            )
            .fallback(move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                axum::http::StatusCode::BAD_GATEWAY
            });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let result = remote
            .call("append_diary_entry", &JsonObject::new(), &Grant::AllScopes)
            .await
            .unwrap();
        let error = result.structured_content.unwrap();
        assert_eq!(error["code"], "write_outcome_unknown");
        assert_eq!(error["retryable"], false);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
