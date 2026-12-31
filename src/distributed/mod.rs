//! One Vault, one publishing Search, and any number of independent readers.
mod api;
mod checkpoint;
mod election;
mod journal;
pub(crate) mod metrics;
mod security;
use security::Role;
use tokio::sync::watch;
mod replication;
mod snapshot;
mod wire {
    tonic::include_proto!("muninn.v1");
}

use crate::config::{Cli, Config, Grant, RecallBackendKind, Transport};
use crate::{MuninnError, MuninnServer};
use anyhow::{Context, Result, ensure};
pub(crate) use api::Remote;
pub use api::api;
use axum::{Router, http::StatusCode, routing::get};
use clap::Parser;
use journal::{Cursor, Journal};
use snapshot::Store;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tonic::{Request, Response, Status, transport::Channel};
use wire::{
    cluster_client::ClusterClient,
    cluster_server::{Cluster, ClusterServer},
    *,
};

const MAX_RPC: usize = 128 * 1024 * 1024;
/// Vault takes no new writes while a request has waited this long for the note catalog.
const BUSY: Duration = Duration::from_secs(10);
/// Vault asks to be restarted once a request has waited this long.
const STUCK: Duration = Duration::from_secs(5 * 60);

fn check<T>(request: &Request<T>, role: Role) -> Result<(), Status> {
    if security::authorize(request, &[role]) {
        Ok(())
    } else {
        Err(Status::permission_denied("RPC role denied"))
    }
}

fn config(mut cli: Cli, root: Option<&std::path::Path>) -> Result<Config> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    if let Some(path) = root {
        cli.root_dir = Some(path.to_owned());
    }
    let mut config = Config::from_cli_and_env(&cli)?;
    config.recall.backend = RecallBackendKind::Tantivy;
    config.recall.index_dir = None;
    crate::telemetry::init(&config.log_filter).map_err(anyhow::Error::msg)?;
    Ok(config)
}

#[derive(Clone)]
struct Peer {
    channel: Channel,
    token: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
}

impl Peer {
    fn new(url: String, role: Role) -> Result<Self> {
        let mut secret: tonic::metadata::MetadataValue<_> = security::token(role)?.parse()?;
        secret.set_sensitive(true);
        Ok(Self {
            channel: security::endpoint(url)?
                .connect_timeout(Duration::from_secs(1))
                .http2_keep_alive_interval(Duration::from_secs(10))
                .keep_alive_timeout(Duration::from_secs(5))
                .keep_alive_while_idle(true)
                .timeout(Duration::from_secs(120))
                .connect_lazy(),
            token: secret,
        })
    }
    fn request<T>(&self, data: T) -> Request<T> {
        let mut request = Request::new(data);
        request
            .metadata_mut()
            .insert("x-muninn-token", self.token.clone());
        request
    }
    fn client(&self) -> ClusterClient<Channel> {
        ClusterClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_RPC)
            .max_encoding_message_size(MAX_RPC)
    }
}

struct View {
    server: MuninnServer,
    manifest: Option<Arc<snapshot::Manifest>>,
    _work: Option<tempfile::TempDir>,
}

type Active = Arc<RwLock<Option<Arc<View>>>>;

fn longest_wait(active: &Active) -> Duration {
    let view = active.read().unwrap();
    view.as_ref()
        .map_or(Duration::ZERO, |v| v.server.toolbox.locks().longest_wait())
}

/// A restart would cut off a rename between its files, so an unfinished one always vetoes it.
fn needs_restart(wait: Duration, renaming: bool) -> bool {
    wait >= STUCK && !renaming
}

struct Node {
    authority: Option<Peer>,
    wake: watch::Sender<()>,
    election: Option<Arc<election::Election>>,
    active: Active,
    journal: Option<Journal>,
    store: Option<Arc<Store>>,
    started: Instant,
    /// The journal's epoch, readable while a rescan holds the journal. Empty on Search.
    epoch: String,
}

/// Vault gave up a queued mutation before it started, so nothing changed and nothing will.
#[derive(Debug, thiserror::Error)]
#[error("write not started")]
struct NotStarted;

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<Response<T>, Status> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Status::internal("worker stopped"))?
        .map(Response::new)
        .map_err(|error| {
            if error.is::<journal::RevisionChanged>() {
                return Status::aborted("file revision changed");
            }
            if error.is::<NotStarted>() {
                return Status::aborted("write not started");
            }
            tracing::warn!(%error, "internal request failed");
            Status::internal("internal request failed")
        })
}

#[tonic::async_trait]
impl Cluster for Arc<Node> {
    async fn probe(&self, request: Request<Empty>) -> Result<Response<VaultTime>, Status> {
        check(&request, Role::Api)?;
        self.journal
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("not Vault"))?;
        if longest_wait(&self.active) >= BUSY {
            return Err(Status::unavailable("requests are waiting"));
        }
        Ok(Response::new(VaultTime {
            epoch: self.epoch.clone(),
            millis: self.started.elapsed().as_millis() as u64,
        }))
    }
    type SubscribeStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<Empty, Status>> + Send>>;
    async fn subscribe(
        &self,
        request: Request<Empty>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        use futures_util::StreamExt;
        use tokio_stream::wrappers::WatchStream;
        check(&request, Role::Search)?;
        // The initial wake closes the race between subscribing and requesting the first delta.
        let stream = WatchStream::new(self.wake.subscribe())
            .map(|_| Ok(Empty {}))
            .take_until(crate::transport::shutdown_signal());
        Ok(Response::new(Box::pin(stream)))
    }
    type CampaignStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<Leader, Status>> + Send>>;
    async fn campaign(
        &self,
        request: Request<tonic::Streaming<Candidate>>,
    ) -> Result<Response<Self::CampaignStream>, Status> {
        check(&request, Role::Search)?;
        let election = self
            .election
            .clone()
            .ok_or_else(|| Status::failed_precondition("not Vault"))?;
        let mut stop = Box::pin(crate::transport::shutdown_signal());
        let events = tokio::select! {
            biased; // Listen for the signal before waiting for the first candidate.
            _ = &mut stop => return Err(Status::unavailable("shutting down")),
            events = election.campaign(request.into_inner()) => events?,
        };
        Ok(Response::new(Box::pin(
            futures_util::StreamExt::take_until(events, stop),
        )))
    }
    async fn verify(&self, request: Request<Leader>) -> Result<Response<Empty>, Status> {
        check(&request, Role::Search)?;
        if !self
            .election
            .as_ref()
            .is_some_and(|e| e.valid(request.get_ref()))
        {
            return Err(Status::failed_precondition("expired leader"));
        }
        Ok(Response::new(Empty {}))
    }

    async fn execute(&self, request: Request<Call>) -> Result<Response<Reply>, Status> {
        check(&request, Role::Api)?;
        let call = request.into_inner();
        let view = self
            .active
            .read()
            .unwrap()
            .clone()
            .ok_or_else(|| Status::unavailable("warming"))?;
        let vault = self.journal.is_some();
        let start_before = match &call.start_before {
            Some(time) if time.epoch == self.epoch => {
                Some(self.started + Duration::from_millis(time.millis))
            }
            // API asked the previous Vault process.
            Some(_) => return Err(Status::aborted("write not started")),
            None => None,
        };
        // Either the worker or the deadline claims the mutation, never both.
        let claimed = Arc::new(AtomicBool::new(false));
        let claim = claimed.clone();
        let work = blocking(move || {
            let grant: Grant = serde_json::from_slice(&call.grant)?;
            let tools = &view.server.toolbox;
            let result = match call.tool.as_str() {
                "layout" | "context" | "bootstrap" if !vault => {
                    let scope = serde_json::from_slice(&call.arguments)?;
                    if call.tool == "layout" {
                        serde_json::to_vec(&tools.render_layout(&scope, &grant)?)?
                    } else {
                        use crate::session_context::RenderKind;
                        let kind = if call.tool == "bootstrap" {
                            RenderKind::Bootstrap
                        } else {
                            RenderKind::Context
                        };
                        serde_json::to_vec(&tools.render_session_context(&scope, &grant, kind)?)?
                    }
                }
                name => {
                    let route = api::route(name).context("unknown tool")?;
                    ensure!(vault || route != api::Route::Write, "read-only node");
                    let args = serde_json::from_slice(&call.arguments)?;
                    let mut refused = false;
                    let result = tools
                        .call_if(name, &args, &grant, || {
                            refused = start_before.is_some_and(|t| Instant::now() >= t)
                                || claim.swap(true, Ordering::AcqRel);
                            if refused {
                                return Err(MuninnError::Transport {
                                    message: NotStarted.to_string(),
                                });
                            }
                            Ok(())
                        })
                        .context("unsupported tool")?;
                    if refused {
                        return Err(NotStarted.into());
                    }
                    serde_json::to_vec(&result.unwrap_or_else(|e| e.into_tool_result()))?
                }
            };
            Ok(Reply { result })
        });
        let Some(deadline) = start_before else {
            return work.await;
        };
        tokio::pin!(work);
        tokio::select! {
            reply = &mut work => return reply,
            () = tokio::time::sleep_until(deadline.into()) => {}
        }
        if claimed.swap(true, Ordering::AcqRel) {
            return work.await;
        }
        // The worker still waits for the lock, but it can no longer claim the mutation.
        Err(Status::aborted("write not started"))
    }

    async fn head(&self, request: Request<HeadRequest>) -> Result<Response<HeadReply>, Status> {
        check(&request, Role::Search)?;
        if request.get_ref().local {
            let active = self.active.read().unwrap();
            let manifest = active
                .as_ref()
                .and_then(|v| v.manifest.as_ref())
                .ok_or_else(|| Status::unavailable("no local view"))?;
            return Ok(Response::new(HeadReply {
                epoch: manifest.cursor.epoch.clone(),
                sequence: manifest.cursor.sequence,
                peers: Vec::new(),
            }));
        }
        // Fixed followers only know their publisher. Limit forwarding to a single hop.
        if !request.get_ref().vault_only
            && let Some(vault) = &self.authority
        {
            return vault
                .client()
                .head(vault.request(HeadRequest {
                    vault_only: true,
                    local: false,
                }))
                .await;
        }
        let node = self.clone();
        blocking(move || {
            let cursor = node.journal.as_ref().context("not Vault")?.head()?;
            Ok(HeadReply {
                epoch: cursor.epoch,
                sequence: cursor.sequence,
                peers: node.election.as_ref().context("not Vault")?.peers(),
            })
        })
        .await
    }

    async fn changes(&self, request: Request<Payload>) -> Result<Response<Payload>, Status> {
        check(&request, Role::Search)?;
        let node = self.clone();
        blocking(move || {
            let after: Option<Cursor> = serde_json::from_slice(&request.into_inner().data)?;
            let delta = node.journal.as_ref().context("not Vault")?.changes(after)?;
            Ok(Payload {
                data: serde_json::to_vec(&delta)?,
            })
        })
        .await
    }
    async fn documents(&self, request: Request<DocumentBatch>) -> Result<Response<Bodies>, Status> {
        check(&request, Role::Search)?;
        let node = self.clone();
        blocking(move || {
            let journal = node.journal.as_ref().context("not Vault")?;
            let mut bodies = Vec::new();
            let mut total = 0;
            for doc in request.into_inner().documents.into_iter().take(128) {
                let data = journal.fetch(&doc.path, &doc.revision)?;
                total += data.len();
                if total > 2 * 1024 * 1024 && !bodies.is_empty() {
                    break;
                }
                bodies.push(data);
            }
            Ok(Bodies { bodies })
        })
        .await
    }

    async fn document(
        &self,
        request: Request<DocumentRequest>,
    ) -> Result<Response<Payload>, Status> {
        check(&request, Role::Search)?;
        let node = self.clone();
        blocking(move || {
            let doc = request.into_inner();
            let data = node
                .journal
                .as_ref()
                .context("not Vault")?
                .fetch(&doc.path, &doc.revision)?;
            Ok(Payload { data })
        })
        .await
    }
    async fn snapshot(&self, request: Request<Payload>) -> Result<Response<Payload>, Status> {
        check(&request, Role::Search)?;
        let node = self.clone();
        blocking(move || {
            let known: Option<Cursor> = serde_json::from_slice(&request.into_inner().data)?;
            node.store.as_ref().context("not Search")?;
            let manifest = node
                .active
                .read()
                .unwrap()
                .as_ref()
                .and_then(|view| view.manifest.clone())
                .filter(|m| Some(&m.cursor) != known.as_ref());
            Ok(Payload {
                data: serde_json::to_vec(&manifest)?,
            })
        })
        .await
    }
    async fn chunk(&self, request: Request<ChunkRequest>) -> Result<Response<Payload>, Status> {
        check(&request, Role::Search)?;
        let node = self.clone();
        blocking(move || {
            let data = node
                .store
                .as_ref()
                .context("not Search")?
                .fetch(&request.into_inner().hash)?;
            Ok(Payload { data })
        })
        .await
    }
}

async fn serve(config: Config, node: Node) -> Result<()> {
    let Transport::Http { bind, .. } = config.transport else {
        anyhow::bail!("internal roles require HTTP")
    };
    security::token(Role::Search)?;
    let tls = security::server_tls()?;
    ensure!(
        tls.is_some() || std::env::var_os("MUNINN_RPC_TLS_CA").is_none(),
        "set MUNINN_RPC_TLS_BIND when using certificates"
    );
    let active = node.active.clone();
    let service = ClusterServer::new(Arc::new(node))
        .max_decoding_message_size(MAX_RPC)
        .max_encoding_message_size(MAX_RPC);
    let (gauges, liveness) = (active.clone(), active.clone());
    let probes = Router::new()
        .route(
            "/metrics",
            get(move || {
                let wait = longest_wait(&gauges).as_micros() as u64;
                metrics::LOCK_WAIT_MICROS.store(wait, Ordering::Relaxed);
                metrics::scrape()
            }),
        )
        .route(
            "/healthz",
            get(move || async move {
                let renaming = liveness
                    .read()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|v| v.server.toolbox.locks().renaming());
                if needs_restart(longest_wait(&liveness), renaming) {
                    (StatusCode::SERVICE_UNAVAILABLE, "stuck")
                } else {
                    (StatusCode::OK, "ok")
                }
            }),
        )
        .route(
            "/readyz",
            get(move || async move {
                if active.read().unwrap().is_some() && longest_wait(&active) < BUSY {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        );
    use axum::serve::ListenerExt;
    let listener = tokio::net::TcpListener::bind(bind).await?.tap_io(|socket| {
        // Send small HTTP/2 frames without waiting for a delayed ACK.
        if let Err(error) = socket.set_nodelay(true) {
            tracing::warn!(%error, "could not enable TCP_NODELAY");
        }
    });
    if let Some((address, tls)) = tls {
        let mut server = tonic::transport::Server::builder().tls_config(tls)?;
        let grpc = server
            .add_service(service)
            .serve_with_shutdown(address, crate::transport::shutdown_signal());
        let probes = axum::serve(listener, probes)
            .with_graceful_shutdown(crate::transport::shutdown_signal());
        // Wait for both: the probes stop first, and gRPC may still owe a caller its reply.
        tokio::try_join!(async { grpc.await.context("gRPC server") }, async {
            probes.await.context("probe server")
        })?;
        return Ok(());
    }
    let app = tonic::service::Routes::new(service)
        .into_axum_router()
        .merge(probes);
    axum::serve(listener, app)
        .with_graceful_shutdown(crate::transport::shutdown_signal())
        .await?;
    Ok(())
}

pub async fn vault() -> Result<()> {
    let mut config = config(Cli::parse(), None)?;
    config.recall.backend = RecallBackendKind::Off;
    config.recall.freshness = Duration::ZERO;
    let journal = Journal::new(config.root_dir.clone())?;
    let server = MuninnServer::new(&config)?;
    // Creating or renaming a note needs its referrers; do not make the first caller index them.
    // A plain thread lets the process exit without waiting for the warm-up.
    let backlinks = server.toolbox.backlink_engine();
    std::thread::spawn(move || backlinks.warm_vault());
    let view = View {
        manifest: None,
        server,
        _work: None,
    };
    serve(
        config,
        Node {
            started: Instant::now(),
            epoch: journal.epoch(),
            authority: None,
            active: Arc::new(RwLock::new(Some(Arc::new(view)))),
            wake: journal.wake.clone(),
            election: Some(election::Election::new(journal.epoch())),
            journal: Some(journal),
            store: None,
        },
    )
    .await
}

pub async fn search() -> Result<()> {
    let cli = Cli::parse();
    let dir = std::path::PathBuf::from(
        std::env::var("MUNINN_SEARCH_DIR").context("set MUNINN_SEARCH_DIR")?,
    );
    ensure!(dir.is_absolute(), "MUNINN_SEARCH_DIR must be absolute");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::File::create(dir.join("publisher.lock"))?;
    lock.try_lock().context("search directory already in use")?;
    let config = config(cli, Some(&dir))?;
    let durable = Arc::new(Store::new(dir.join("snapshots"))?);
    let store = Arc::new(Store::scratch()?);
    let (checkpoints, worker) = checkpoint::start(store.clone(), durable, lock);
    let active = Active::default();
    let wake = watch::Sender::new(());
    let replication = replication::start(
        config.clone(),
        active.clone(),
        store.clone(),
        wake.clone(),
        checkpoints,
    )?;
    let result = serve(
        config,
        Node {
            started: Instant::now(),
            epoch: String::new(),
            authority: if std::env::var_os("MUNINN_INDEXER_URL").is_none()
                && std::env::var_os("MUNINN_ADVERTISE_URL").is_none()
            {
                Some(Peer::new(std::env::var("MUNINN_VAULT_URL")?, Role::Search)?)
            } else {
                None
            },
            active,
            wake,
            election: None,
            store: Some(store),
            journal: None,
        },
    )
    .await;
    replication.abort();
    let _ = replication.await;
    worker.await?;
    result
}

#[test]
fn only_a_long_wait_without_a_rename_asks_for_a_restart() {
    assert!(needs_restart(STUCK, false));
    assert!(!needs_restart(STUCK, true));
    assert!(!needs_restart(BUSY, false));
}
