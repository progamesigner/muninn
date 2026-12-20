//! Exercise recovery with separate Vault, indexing Search, follower Search, and API processes.
#![cfg(feature = "distributed")]

mod common;

use std::net::TcpListener;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::time::sleep;

const PERSONA: &str = "Agents/@/PERSONA.md";

#[test]
fn role_info_works_without_runtime_configuration() {
    for bin in [
        env!("CARGO_BIN_EXE_muninn"),
        env!("CARGO_BIN_EXE_muninn-api"),
        env!("CARGO_BIN_EXE_muninn-vault"),
        env!("CARGO_BIN_EXE_muninn-search"),
    ] {
        for flag in ["--version", "--help"] {
            let output = std::process::Command::new(bin)
                .env_remove("MUNINN_SEARCH_DIR")
                .arg(flag)
                .output()
                .unwrap();
            assert!(output.status.success(), "{bin} {flag}: {output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains(if flag == "--version" {
                env!("CARGO_PKG_VERSION")
            } else {
                "Usage:"
            }));
        }
    }
}

struct Role {
    command: Command,
    url: String,
}

impl Role {
    fn new(bin: &str, root: &std::path::Path) -> Self {
        let bind = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut command = Command::new(bin);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("MUNINN_") {
                command.env_remove(name);
            }
        }
        command
            .kill_on_drop(true)
            .env(
                "MUNINN_LOCK_DIR",
                root.join(format!("locks-{}", bind.port())),
            )
            .env("MUNINN_RPC_TOKEN", "test-service-token")
            .env("MUNINN_HTTP_BIND", bind.to_string());
        Self {
            command,
            url: format!("http://{bind}"),
        }
    }

    async fn start(&mut self, http: &Client) -> Child {
        let mut child = self.command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            assert_eq!(child.try_wait().unwrap(), None, "{} exited", self.url);
            if let Ok(response) = http.get(format!("{}/readyz", self.url)).send().await
                && response.status().is_success()
            {
                return child;
            }
            assert!(
                Instant::now() < deadline,
                "{} did not become ready",
                self.url
            );
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn call(&self, http: &Client, name: &str, mut args: Value) -> Value {
        args["agent"] = json!("jarvis");
        args["user"] = json!("tony");
        let body: Value = http
            .post(format!("{}/mcp", self.url))
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(body["result"].is_object(), "{body}");
        body["result"].clone()
    }

    async fn metric(&self, http: &Client, name: &str) -> u64 {
        let body = http
            .get(format!("{}/metrics", self.url))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        body.lines()
            .find_map(|l| l.strip_prefix(&format!("muninn_{name} ")))
            .unwrap()
            .parse()
            .unwrap()
    }

    async fn wait_for_hit(&self, http: &Client, word: &str) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let result = self
                .call(
                    http,
                    "recall_memory_notes",
                    json!({"query":word,"filters":[]}),
                )
                .await;
            if result["structuredContent"]["hits"][0]["path"] == PERSONA {
                break;
            }
            assert!(Instant::now() < deadline, "missing {word}: {result}");
            sleep(Duration::from_millis(100)).await;
        }
    }
}

#[tokio::test]
async fn follower_serves_during_outages_and_catches_up_after_vault_epoch_change() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("vault");
    std::fs::create_dir(&data).unwrap();
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(40))
        .build()
        .unwrap();

    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), root);
    vault.command.env("MUNINN_ROOT_DIR", &data);
    let mut writer = vault.start(&http).await;

    let mut indexer = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    indexer
        .command
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_DIR", root.join("indexer"));
    let mut publisher = indexer.start(&http).await;

    let mut reader = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    reader
        .command
        .env("MUNINN_INDEXER_URL", &indexer.url)
        .env("MUNINN_SEARCH_DIR", root.join("reader"));
    let mut follower = reader.start(&http).await;

    let mut api = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    api.command
        .env("MUNINN_SEARCH_URL", &reader.url)
        .env("MUNINN_VAULT_URL", &vault.url);
    let _server = api.start(&http).await;

    let write = api
        .call(
            &http,
            "write_memory_note",
            json!({"path":PERSONA,"content":"albatross"}),
        )
        .await;
    assert_ne!(write["isError"], true, "{write}");
    let read = api
        .call(&http, "read_memory_note", json!({"path":PERSONA}))
        .await;
    assert_eq!(read["structuredContent"]["content"], "albatross", "{read}");
    api.wait_for_hit(&http, "albatross").await;

    let note = data
        .join("Agents/@jarvis.tony")
        .join(format!("{}.md", common::stem(&data, "PERSONA")));
    let dirs = [
        root.join("indexer/snapshots"),
        root.join("reader/snapshots"),
    ];
    let deadline = Instant::now() + Duration::from_secs(60);
    let first = reader.metric(&http, "sequence").await;
    for (role, dir) in [&indexer, &reader].into_iter().zip(&dirs) {
        loop {
            if role.metric(&http, "checkpoint_pending").await == 0
                && role.metric(&http, "checkpoint_sequence").await == first
                && let Ok(bytes) = std::fs::read(dir.join("CURRENT"))
                && serde_json::from_slice::<Value>(&bytes).unwrap()["cursor"]["sequence"] == first
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "initial checkpoint did not finish"
            );
            sleep(Duration::from_millis(100)).await;
        }
        std::fs::rename(dir.join("chunks"), dir.join("saved")).unwrap();
        std::fs::write(
            dir.join("chunks"),
            "simulate unavailable checkpoint storage",
        )
        .unwrap();
    }
    for marker in ["petrel", "cormorant"] {
        std::fs::write(&note, marker).unwrap();
        tokio::time::timeout(Duration::from_secs(20), api.wait_for_hit(&http, marker))
            .await
            .expect("replication blocked on checkpoint storage");
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let latest = reader.metric(&http, "sequence").await;
    assert!(latest > first);
    for role in [&reader, &indexer] {
        assert_eq!(role.metric(&http, "sequence").await, latest);
        while role.metric(&http, "checkpoint_failures_total").await == 0 {
            assert!(Instant::now() < deadline, "checkpoint failure not observed");
            sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(role.metric(&http, "checkpoint_pending").await, 1);
        assert_eq!(role.metric(&http, "checkpoint_sequence").await, first);
        assert_eq!(role.metric(&http, "subscription_retries_total").await, 0);
    }
    for dir in &dirs {
        std::fs::remove_file(dir.join("chunks")).unwrap();
        std::fs::rename(dir.join("saved"), dir.join("chunks")).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    for role in [&reader, &indexer] {
        while role.metric(&http, "checkpoint_pending").await != 0 {
            assert!(Instant::now() < deadline, "checkpoint retry stalled");
            sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(role.metric(&http, "checkpoint_sequence").await, latest);
        assert!(role.metric(&http, "checkpoint_failures_total").await > 0);
    }

    writer.kill().await.unwrap();
    publisher.kill().await.unwrap();
    let fallback = api
        .call(&http, "read_memory_note", json!({"path":PERSONA}))
        .await;
    assert_eq!(
        fallback["structuredContent"]["content"], "cormorant",
        "{fallback}"
    );
    assert_eq!(fallback["structuredContent"]["stale"], true);
    let context = api.call(&http, "load_session_context", json!({})).await;
    assert!(
        context["structuredContent"]["rendered"]
            .as_str()
            .unwrap()
            .contains("cormorant")
    );

    let http_context = http
        .get(format!("{}/v1/context?agent=jarvis&user=tony", api.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(http_context.contains("cormorant"), "{http_context}");

    // A fresh API can serve an authorized scope while both upstream writers are offline.
    let grants = root.join("grants.json");
    std::fs::write(
        &grants,
        json!({"tokens":[{"token":"scoped-test","scopes":{"agent":"jarvis","user":"tony"}}]})
            .to_string(),
    )
    .unwrap();
    let mut extra = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    extra
        .command
        .env("MUNINN_SEARCH_URL", &reader.url)
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_HTTP_TOKENS_FILE", grants);
    let _second = extra.start(&http).await;
    let metrics = format!("{}/metrics", extra.url);
    assert_eq!(http.get(&metrics).send().await.unwrap().status(), 401);
    let body = http
        .get(metrics)
        .bearer_auth("scoped-test")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.lines().any(|l| l == "muninn_unknown_writes_total 0"));
    for (user, status) in [("tony", 200), ("other", 403)] {
        let result = http
            .get(format!("{}/v1/context?agent=jarvis&user={user}", extra.url))
            .bearer_auth("scoped-test")
            .send()
            .await
            .unwrap();
        assert_eq!(result.status().as_u16(), status);
        let text = result.text().await.unwrap();
        assert_eq!(text.contains("cormorant"), status == 200);
    }

    let start = Instant::now();
    let error = api
        .call(
            &http,
            "write_memory_note",
            json!({"path":PERSONA,"content":"forbidden"}),
        )
        .await;
    assert_eq!(error["isError"], true, "{error}");
    assert_eq!(
        error["structuredContent"]["code"], "vault_unavailable",
        "{error}"
    );
    assert_eq!(error["structuredContent"]["retryable"], true);
    assert!(start.elapsed() >= Duration::from_secs(4));
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "cormorant");

    // The retained snapshot must be usable before either upstream returns.
    follower.kill().await.unwrap();
    let _restored_reader = reader.start(&http).await;
    api.wait_for_hit(&http, "cormorant").await;
    let _restored_indexer = indexer.start(&http).await;
    std::fs::write(&note, "kingfisher").unwrap();
    let _restored_vault = vault.start(&http).await;
    api.wait_for_hit(&http, "kingfisher").await;
    let stale = api
        .call(
            &http,
            "recall_memory_notes",
            json!({"query":"cormorant","filters":[]}),
        )
        .await;
    assert_eq!(stale["structuredContent"]["hits"], json!([]));
}

#[tokio::test]
async fn publisher_failover_and_rejoin() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("vault");
    std::fs::create_dir(&data).unwrap();
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(35))
        .build()
        .unwrap();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), root);
    let mut first = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    let mut second = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    vault.command.env("MUNINN_ROOT_DIR", &data).env(
        "MUNINN_SEARCH_PEERS",
        format!("{},{}", first.url, second.url),
    );
    for (role, dir) in [(&mut first, "one"), (&mut second, "two")] {
        role.command
            .env("MUNINN_ADVERTISE_URL", &role.url)
            .env("MUNINN_VAULT_URL", &vault.url)
            .env("MUNINN_SEARCH_DIR", root.join(dir));
    }
    let _writer = vault.start(&http).await;
    let mut leader = first.start(&http).await;
    let _follower = second.start(&http).await;
    let mut api = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    api.command
        .env("MUNINN_SEARCH_URL", &second.url)
        .env("MUNINN_VAULT_URL", &vault.url);
    let _api = api.start(&http).await;
    for word in ["starling", "tern"] {
        if word == "tern" {
            leader.kill().await.unwrap();
        }
        let result = api
            .call(
                &http,
                "write_memory_note",
                json!({"path":PERSONA,"content":word}),
            )
            .await;
        assert_ne!(result["isError"], true, "{result}");
        api.wait_for_hit(&http, word).await;
    }
    let _rejoined = first.start(&http).await;
    let mut observe = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    observe
        .command
        .env("MUNINN_SEARCH_URL", &first.url)
        .env("MUNINN_VAULT_URL", &vault.url);
    let _observe = observe.start(&http).await;
    observe.wait_for_hit(&http, "tern").await;
    let result = api
        .call(
            &http,
            "write_memory_note",
            json!({"path":PERSONA,"content":"pelican"}),
        )
        .await;
    assert_ne!(result["isError"], true, "{result}");
    observe.wait_for_hit(&http, "pelican").await;
    let stats = http
        .get(format!("{}/metrics", vault.url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        stats
            .lines()
            .any(|l| l == "muninn_publisher_elections_total 2"),
        "{stats}"
    );
}

mod wire {
    tonic::include_proto!("muninn.v1");
}

fn authorized<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert("x-muninn-token", "test-service-token".parse().unwrap());
    request
}

#[tokio::test]
async fn slow_subscriber_does_not_revoke_publisher_during_a_write_burst() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("vault");
    std::fs::create_dir(&data).unwrap();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), tmp.path());
    let url = "http://search.test:8000";
    vault
        .command
        .env("MUNINN_ROOT_DIR", &data)
        .env("MUNINN_SEARCH_PEERS", url);
    let _vault = vault.start(&Client::new()).await;
    let channel = tonic::transport::Endpoint::from_shared(vault.url)
        .unwrap()
        .initial_connection_window_size(65535)
        .connect()
        .await
        .unwrap();
    let mut client = wire::cluster_client::ClusterClient::new(channel);
    let beat = tokio_stream::StreamExt::map(
        tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_millis(
            200,
        ))),
        move |_| wire::Candidate { url: url.into() },
    );
    let mut campaign = client
        .campaign(authorized(beat))
        .await
        .unwrap()
        .into_inner();
    let leader = campaign.message().await.unwrap().unwrap();
    let mut events = client
        .subscribe(authorized(wire::Empty {}))
        .await
        .unwrap()
        .into_inner();
    events.message().await.unwrap().unwrap();
    // Index construction keeps the subscriber from polling while the watcher receives edits.
    use std::io::Write;
    let mut note = std::fs::File::create(data.join("burst.md")).unwrap();
    for _ in 0..400 {
        note.write_all(b"x").unwrap();
        sleep(Duration::from_millis(4)).await;
    }
    drop(note);
    sleep(Duration::from_millis(100)).await;
    if let Err(err) = client.verify(authorized(leader)).await {
        panic!(
            "verify: {err}, campaign: {:?}",
            tokio::time::timeout(Duration::from_secs(2), campaign.message()).await
        );
    }
    tokio::time::timeout(Duration::from_secs(3), events.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), events.message())
            .await
            .is_err()
    );
    let delta = client
        .changes(authorized(wire::Payload {
            data: b"null".to_vec(),
        }))
        .await
        .unwrap()
        .into_inner();
    let value: Value = serde_json::from_slice(&delta.data).unwrap();
    assert_eq!(value["files"][0]["path"], "burst.md");
    std::fs::write(data.join("next.md"), "second batch").unwrap();
    tokio::time::timeout(Duration::from_secs(3), events.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let stale = wire::DocumentRequest {
        path: "burst.md".into(),
        revision: value["files"][0]["revision"].as_str().unwrap().to_owned(),
    };
    std::fs::write(data.join("burst.md"), "edited during fetch").unwrap();
    let error = client
        .documents(authorized(wire::DocumentBatch {
            documents: vec![stale],
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Aborted);
}
