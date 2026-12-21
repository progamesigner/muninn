//! Stage complete generations privately. A failed sync never replaces a live view.
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use super::{
    Active, Config, MuninnServer, Peer, Role, Store, View,
    journal::Delta,
    snapshot::Manifest,
    wire::{Candidate, ChunkRequest, DocumentRequest, Empty, Leader, Payload},
};
use anyhow::{Context, Result, ensure};
use tempfile::TempDir;
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio_stream::{Stream, StreamExt};

/// Default for `MUNINN_SEARCH_SYNC_INTERVAL_MS`: the least time between two syncs.
const DEFAULT_SYNC_INTERVAL: Duration = Duration::from_secs(30);
/// Even an overdue sync waits this long so a burst of writes lands in one view.
const SETTLE: Duration = Duration::from_millis(40);
/// The audit covers lost filesystem events even when the stream stays silent.
const AUDIT: Duration = Duration::from_secs(1800);

struct Replica {
    config: Config,
    active: Active,
    store: Arc<Store>,
    peer: Peer,
    follower: bool,
    current: Option<Manifest>,
    wake: tokio::sync::watch::Sender<()>,
    assignment: Option<(Peer, Leader)>,
    interval: Duration,
    last_sync: Option<Instant>,
}

pub(super) fn start(
    config: Config,
    active: Active,
    store: Arc<Store>,
    wake: tokio::sync::watch::Sender<()>,
) -> Result<()> {
    let indexer = std::env::var("MUNINN_INDEXER_URL").ok();
    let advertised = std::env::var("MUNINN_ADVERTISE_URL").ok();
    ensure!(
        indexer.is_none() || advertised.is_none(),
        "choose either election or fixed follower"
    );
    let interval = match std::env::var("MUNINN_SEARCH_SYNC_INTERVAL_MS") {
        Ok(ms) if !ms.is_empty() => Duration::from_millis(
            ms.parse()
                .context("MUNINN_SEARCH_SYNC_INTERVAL_MS must be a non-negative integer")?,
        ),
        _ => DEFAULT_SYNC_INTERVAL,
    };
    let follower = indexer.is_some();
    let url = match indexer {
        Some(url) => url,
        None => std::env::var("MUNINN_VAULT_URL")?,
    };
    let upstream = Peer::new(url.clone(), Role::Search)?;
    // Data traffic can make h2 close its connection; the election must not share it.
    let elector = Peer::new(url, Role::Search)?;
    let mut replica = Replica {
        config,
        active,
        store,
        peer: upstream.clone(),
        follower,
        current: None,
        wake,
        assignment: None,
        interval,
        last_sync: None,
    };
    tokio::spawn(async move {
        loop {
            let result = async {
                if replica.current.is_none() {
                    tokio::task::block_in_place(|| replica.recover())?;
                }
                if let Some(url) = &advertised {
                    replica.run_election(&upstream, &elector, url).await
                } else {
                    replica.consume().await
                }
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%error,"replication delayed; retaining last complete view");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    Ok(())
}

impl Replica {
    fn recover(&mut self) -> Result<()> {
        if let Some(m) = self.store.current()? {
            match self.stage(Some(&m)) {
                Ok(work) => {
                    let server = self.prepare(work.path())?;
                    self.install(m, work, server)?
                }
                Err(error) => {
                    tracing::warn!(%error, "repairing incomplete local snapshot from upstream")
                }
            }
        }
        Ok(())
    }

    async fn run_election(&mut self, vault: &Peer, elector: &Peer, url: &str) -> Result<()> {
        let (mut stream, _campaign) = campaign(elector, url).await?;
        let mut leader = stream.message().await?.context("election closed")?;
        loop {
            self.follower = leader.url != url;
            self.peer = if self.follower {
                Peer::new(leader.url.clone(), Role::Search)?
            } else {
                vault.clone()
            };
            self.assignment = Some((vault.clone(), leader.clone()));
            tracing::info!(leader=%leader.url,follower=self.follower,"publisher assigned");
            // A publisher disconnect can precede the election update on a different channel.
            loop {
                tokio::select! {
                    biased;
                    next = stream.message() => {
                        leader = next?.context("election closed")?;
                        break;
                    }
                    result = self.consume() => {
                        if let Err(error) = result {
                            tracing::warn!(%error, "retrying subscription");
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }
    }

    fn verify(&self) -> Result<()> {
        if let Some((vault, leader)) = &self.assignment {
            Handle::current().block_on(vault.client().verify(vault.request(leader.clone())))?;
        }
        Ok(())
    }

    async fn consume(&mut self) -> Result<()> {
        let events = self
            .peer
            .client()
            .subscribe(self.peer.request(Empty {}))
            .await?
            .into_inner();
        let (mut events, _drain) = drain(events);
        loop {
            next_sync(&mut events, self.last_sync, self.interval).await?;
            self.last_sync = Some(Instant::now());
            tokio::task::block_in_place(|| self.sync())?;
        }
    }

    fn sync(&mut self) -> Result<()> {
        let rt = Handle::current();
        let mut client = self.peer.client();
        if self.follower {
            let request = self.peer.request(Payload {
                data: serde_json::to_vec(&self.current.as_ref().map(|m| &m.cursor))?,
            });
            let bytes = rt.block_on(client.snapshot(request))?.into_inner().data;
            let Some(next) = serde_json::from_slice::<Option<Manifest>>(&bytes)? else {
                return Ok(());
            };
            // A newly promoted replica may still serve a saved view from a previous Vault.
            if self
                .assignment
                .as_ref()
                .is_some_and(|(_, leader)| leader.epoch != next.cursor.epoch)
            {
                return Ok(());
            }
            if self.current.as_ref() == Some(&next) {
                return Ok(());
            }
            for hash in self.store.missing(&next)? {
                let request = self.peer.request(ChunkRequest { hash: hash.clone() });
                let data = rt.block_on(client.chunk(request))?.into_inner().data;
                self.store.put(&hash, &data)?;
            }
            let work = self.stage(Some(&next))?;
            let server = self.prepare(work.path())?;
            self.verify()?;
            self.store.activate(&next)?;
            return self.install(next, work, server);
        }

        let cursor = self.current.as_ref().map(|m| &m.cursor);
        let request = self.peer.request(Payload {
            data: serde_json::to_vec(&cursor)?,
        });
        let bytes = rt.block_on(client.changes(request))?.into_inner().data;
        let delta: Delta = serde_json::from_slice(&bytes)?;
        if !delta.reset && cursor == Some(&delta.cursor) {
            return Ok(());
        }
        let work = self.stage(self.current.as_ref())?;
        let root = work.path().join("vault");
        if delta.reset
            && let Some(old) = &self.current
        {
            let live: HashSet<_> = delta.files.iter().map(|e| e.path.as_str()).collect();
            for (name, _) in old.files() {
                if let Some(path) = name.strip_prefix("vault/")
                    && !live.contains(path)
                {
                    fs::remove_file(root.join(path))?;
                }
            }
        }
        let mut collision = false;
        let changed: HashSet<_> = delta.files.iter().map(|f| f.path.clone()).collect();
        let mut fetch = Vec::new();
        for entry in delta.files {
            ensure!(
                !entry.path.is_empty()
                    && Path::new(&entry.path)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "invalid document path"
            );
            let path = root.join(&entry.path);
            let Some(revision) = entry.revision else {
                if path.is_file() {
                    fs::remove_file(path)?;
                }
                continue;
            };
            let modified = entry.modified.context("missing modification time")?;
            if path.is_file() {
                let prior_mtime = path.metadata()?.modified()?;
                let data = fs::read(&path)?;
                if crate::storage::content_version(&data) == format!("sha256:{revision}") {
                    if prior_mtime != modified {
                        replace(&path, &data, modified)?;
                    }
                    continue;
                }
                collision |= prior_mtime == modified;
            }
            fetch.push((
                DocumentRequest {
                    path: entry.path,
                    revision,
                },
                modified,
            ));
        }
        let mut pending = fetch.as_slice();
        while !pending.is_empty() {
            let documents = pending
                .iter()
                .take(128)
                .map(|(doc, _)| doc.clone())
                .collect();
            let request = self.peer.request(super::wire::DocumentBatch { documents });
            let bodies = rt.block_on(client.documents(request))?.into_inner().bodies;
            ensure!(
                !bodies.is_empty() && bodies.len() <= pending.len(),
                "invalid batch"
            );
            for ((doc, modified), bytes) in pending.iter().zip(&bodies) {
                ensure!(
                    crate::storage::content_version(bytes) == format!("sha256:{}", doc.revision),
                    "revision mismatch"
                );
                replace(&root.join(&doc.path), bytes, *modified)?;
            }
            pending = &pending[bodies.len()..];
        }
        if collision {
            // Metadata-only recovery cannot detect a replacement with an identical timestamp.
            fs::rename(work.path().join("index"), work.path().join("stale"))?;
            fs::create_dir(work.path().join("index"))?;
        }
        let server = self.prepare(work.path())?;
        // Publication copies the index files, so no merge may still be rewriting them.
        server
            .toolbox
            .recall_engine()
            .context("missing recall engine")?
            .settle();
        self.verify()?;
        let next = match &self.current {
            Some(prior) if !delta.reset => {
                self.store
                    .publish_incremental(work.path(), delta.cursor, prior, &changed)?
            }
            _ => self.store.publish(work.path(), delta.cursor)?,
        };
        self.install(next, work, server)
    }

    fn stage(&self, manifest: Option<&Manifest>) -> Result<TempDir> {
        let work = tempfile::Builder::new().prefix("view-").tempdir()?;
        if let Some(m) = manifest {
            let previous = self.active.read().unwrap().clone();
            if let (Some(prior), Some(dir)) = (
                &self.current,
                previous.as_ref().and_then(|v| v._work.as_ref()),
            ) {
                self.store
                    .restore_incremental(m, work.path(), prior, dir.path())?;
            } else {
                self.store.restore(m, work.path())?;
            }
        } else {
            for dir in ["vault", "index"] {
                fs::create_dir(work.path().join(dir))?;
            }
        }
        Ok(work)
    }

    fn open(&self, work: &Path) -> Result<MuninnServer> {
        let mut cfg = self.config.clone();
        let vault = work.join("vault");
        for path in [
            &mut cfg.session_context_template_file,
            &mut cfg.session_bootstrap_template_file,
            &mut cfg.memory_layout_template_file,
            &mut cfg.memory_conventions_file,
        ] {
            if let Ok(relative) = path.strip_prefix(&cfg.root_dir) {
                *path = vault.join(relative);
            }
        }
        cfg.root_dir = vault;
        cfg.recall.index_dir = Some(work.join("index"));
        cfg.recall.freshness = Duration::MAX;
        Ok(MuninnServer::new_snapshot(&cfg)?)
    }

    /// Open and warm a server over `work`; cold opens must finish off the request path.
    fn prepare(&self, work: &Path) -> Result<MuninnServer> {
        let server = self.open(work)?;
        let engine = server
            .toolbox
            .recall_engine()
            .context("missing recall engine")?;
        engine.warm();
        server.toolbox.backlink_engine().warm();
        tracing::info!(ingested = engine.ingested_count(), "prepared Search view");
        Ok(server)
    }

    fn install(&mut self, manifest: Manifest, work: TempDir, server: MuninnServer) -> Result<()> {
        let view = Arc::new(View {
            server,
            cursor: Some(manifest.cursor.clone()),
            _work: Some(work),
        });
        let old = self.active.write().unwrap().replace(view);
        self.wake.send_replace(());
        drop(old);
        tracing::info!(sequence = manifest.cursor.sequence, "search view ready");
        self.current = Some(manifest);
        Ok(())
    }
}

/// Join the election; dropping the returned guard ends the heartbeat.
async fn campaign(elector: &Peer, url: &str) -> Result<(tonic::Streaming<Leader>, Arc<()>)> {
    use tokio_stream::wrappers::IntervalStream;
    let candidate = Candidate {
        url: url.to_owned(),
    };
    // Tonic may keep polling the request body after its response stream is dropped.
    let campaign = Arc::new(());
    let live = Arc::downgrade(&campaign);
    let heartbeat = IntervalStream::new(tokio::time::interval(Duration::from_secs(2)))
        .take_while(move |_| live.upgrade().is_some())
        .map(move |_| candidate.clone());
    let stream = elector
        .client()
        .campaign(elector.request(heartbeat))
        .await?
        .into_inner();
    Ok((stream, campaign))
}

/// Aborts its task when dropped.
struct Abort(tokio::task::JoinHandle<()>);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Read `events` on a separate task so unread frames never pile up on the connection
/// during a sync. At most one event waits; it stands for every change since the last sync.
fn drain<S, T, E>(mut events: S) -> (tokio_stream::wrappers::ReceiverStream<Result<(), E>>, Abort)
where
    S: Stream<Item = Result<T, E>> + Send + Unpin + 'static,
    T: Send,
    E: Send + 'static,
{
    use tokio::sync::mpsc::error::TrySendError;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let task = tokio::spawn(async move {
        while let Some(event) = events.next().await {
            match event {
                Ok(_) => {
                    if let Err(TrySendError::Closed(_)) = tx.try_send(Ok(())) {
                        return;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            }
        }
    });
    (tokio_stream::wrappers::ReceiverStream::new(rx), Abort(task))
}

/// Wait for a change event or the audit, then absorb further events until the
/// interval since the previous sync has passed, so each burst costs one sync.
async fn next_sync<S, T, E>(events: &mut S, last: Option<Instant>, interval: Duration) -> Result<()>
where
    S: Stream<Item = Result<T, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    if let Ok(next) = tokio::time::timeout(AUDIT, events.next()).await {
        next.context("subscription closed")??;
    }
    let due = Instant::now() + SETTLE;
    let due = last.map_or(due, |last| due.max(last + interval));
    // A failing stream still gets this sync; the next call reports the failure.
    while let Ok(Some(Ok(_))) = tokio::time::timeout_at(due, events.next()).await {}
    tokio::time::sleep_until(due).await;
    Ok(())
}

fn replace(path: &Path, bytes: &[u8], modified: std::time::SystemTime) -> Result<()> {
    let parent = path.parent().context("no parent")?;
    fs::create_dir_all(parent)?;
    // Replacing the inode also isolates mtime-only changes from active readers.
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().set_modified(modified)?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::UnboundedReceiverStream;

    type Events = UnboundedReceiverStream<Result<(), std::io::Error>>;

    fn events() -> (mpsc::UnboundedSender<Result<(), std::io::Error>>, Events) {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, UnboundedReceiverStream::new(rx))
    }

    mod flood {
        use super::super::super::wire::{self, cluster_server::Cluster};
        use super::*;
        use std::pin::Pin;
        use tokio::sync::watch;
        use tonic::{Request, Response, Status};

        type Out<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

        /// h2 closes a connection after about 10,000 unread 5-byte frames.
        pub const FRAMES: usize = 30_000;

        /// A Vault that floods every subscriber and re-announces the leader on demand.
        pub struct Vault {
            pub leader: watch::Sender<u32>,
            pub sent: Arc<std::sync::atomic::AtomicUsize>,
            /// Note bodies by vault path, served as one change set.
            pub notes: Vec<(String, Vec<u8>)>,
        }

        #[tonic::async_trait]
        impl Cluster for Vault {
            type SubscribeStream = Out<wire::Empty>;
            type CampaignStream = Out<Leader>;
            async fn subscribe(
                &self,
                _: Request<wire::Empty>,
            ) -> Result<Response<Self::SubscribeStream>, Status> {
                // Yielding between events sends each one in its own DATA frame, as Vault does.
                let sent = self.sent.clone();
                let flood = tokio_stream::iter(0..FRAMES)
                    .then(move |_| {
                        let sent = sent.clone();
                        async move {
                            tokio::task::yield_now().await;
                            sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            Ok(wire::Empty {})
                        }
                    })
                    .chain(tokio_stream::pending());
                Ok(Response::new(Box::pin(flood)))
            }
            async fn campaign(
                &self,
                request: Request<tonic::Streaming<Candidate>>,
            ) -> Result<Response<Self::CampaignStream>, Status> {
                let mut heartbeats = request.into_inner();
                tokio::spawn(async move { while let Some(Ok(_)) = heartbeats.next().await {} });
                let terms = tokio_stream::wrappers::WatchStream::new(self.leader.subscribe());
                Ok(Response::new(Box::pin(terms.map(|term| {
                    Ok(Leader {
                        url: "http://leader".into(),
                        term: term.to_string(),
                        epoch: "e".into(),
                    })
                }))))
            }
            async fn probe(
                &self,
                _: Request<wire::Empty>,
            ) -> Result<Response<wire::Empty>, Status> {
                Ok(Response::new(wire::Empty {}))
            }
            async fn verify(&self, _: Request<Leader>) -> Result<Response<wire::Empty>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn execute(
                &self,
                _: Request<wire::Call>,
            ) -> Result<Response<wire::Reply>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn changes(&self, _: Request<Payload>) -> Result<Response<Payload>, Status> {
                let files = self
                    .notes
                    .iter()
                    .map(|(path, body)| super::super::super::journal::Entry {
                        path: path.clone(),
                        revision: Some(
                            crate::storage::content_version(body)["sha256:".len()..].to_owned(),
                        ),
                        modified: Some(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(9)),
                    })
                    .collect();
                let delta = Delta {
                    cursor: super::super::super::Cursor {
                        epoch: "e".into(),
                        sequence: 1,
                    },
                    reset: false,
                    files,
                };
                Ok(Response::new(Payload {
                    data: serde_json::to_vec(&delta).unwrap(),
                }))
            }
            async fn documents(
                &self,
                request: Request<wire::DocumentBatch>,
            ) -> Result<Response<wire::Bodies>, Status> {
                let bodies = request
                    .into_inner()
                    .documents
                    .iter()
                    .map(|doc| {
                        let (_, body) = self.notes.iter().find(|(p, _)| *p == doc.path).unwrap();
                        body.clone()
                    })
                    .collect();
                Ok(Response::new(wire::Bodies { bodies }))
            }
            async fn document(
                &self,
                _: Request<DocumentRequest>,
            ) -> Result<Response<Payload>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn snapshot(&self, _: Request<Payload>) -> Result<Response<Payload>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn chunk(&self, _: Request<ChunkRequest>) -> Result<Response<Payload>, Status> {
                Err(Status::unimplemented(""))
            }
        }

        /// Serve a flooding Vault and return a factory for independent connections to it.
        pub async fn serve() -> (
            watch::Sender<u32>,
            impl Fn() -> Peer,
            Arc<std::sync::atomic::AtomicUsize>,
        ) {
            serve_notes(Vec::new()).await
        }

        pub async fn serve_notes(
            notes: Vec<(String, Vec<u8>)>,
        ) -> (
            watch::Sender<u32>,
            impl Fn() -> Peer,
            Arc<std::sync::atomic::AtomicUsize>,
        ) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (leader, _) = watch::channel(0);
            let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let service = wire::cluster_server::ClusterServer::new(Vault {
                leader: leader.clone(),
                sent: sent.clone(),
                notes,
            });
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(service)
                    .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
            );
            let connect = move || {
                Peer::connect(
                    tonic::transport::Endpoint::from_shared(url.clone()).unwrap(),
                    "t",
                )
                .unwrap()
            };
            (leader, connect, sent)
        }

        /// Wait for the next announcement on a campaign stream.
        pub async fn next_term(stream: &mut tonic::Streaming<Leader>) -> Result<String> {
            let leader = tokio::time::timeout(Duration::from_secs(10), stream.message())
                .await??
                .context("election closed")?;
            Ok(leader.term)
        }
    }

    /// Let a flood reach the client while nothing reads the subscription.
    async fn flood_unread(data: &Peer) -> tonic::Streaming<super::super::wire::Empty> {
        let events = data
            .client()
            .subscribe(data.request(super::super::wire::Empty {}))
            .await
            .unwrap()
            .into_inner();
        tokio::time::sleep(Duration::from_secs(2)).await;
        events
    }

    #[tokio::test]
    async fn an_unread_flood_closes_a_shared_campaign_connection() {
        let (leader, connect, _) = flood::serve().await;
        let shared = connect();
        let (mut stream, _guard) = campaign(&shared, "http://me").await.unwrap();
        assert_eq!(flood::next_term(&mut stream).await.unwrap(), "0");
        let _events = flood_unread(&shared).await;
        leader.send_replace(1);
        let error = flood::next_term(&mut stream).await.unwrap_err();
        assert!(
            format!("{error:?}").contains("too_many_data_frames"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn the_campaign_survives_an_unread_flood_on_the_data_connection() {
        let (leader, connect, _) = flood::serve().await;
        let (elector, data) = (connect(), connect());
        let (mut stream, _guard) = campaign(&elector, "http://me").await.unwrap();
        assert_eq!(flood::next_term(&mut stream).await.unwrap(), "0");
        let mut events = flood_unread(&data).await;
        leader.send_replace(1);
        assert_eq!(flood::next_term(&mut stream).await.unwrap(), "1");
        // The flood did close the data connection; only the election was spared.
        let end = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.message().await {
                    Ok(Some(_)) => continue,
                    other => break other,
                }
            }
        });
        let error = end.await.unwrap().unwrap_err();
        assert!(
            format!("{error:?}").contains("too_many_data_frames"),
            "{error:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flood_during_a_long_sync_is_drained_into_one_sync() {
        let (_leader, connect, sent) = flood::serve().await;
        let data = connect();
        let events = data
            .client()
            .subscribe(data.request(super::super::wire::Empty {}))
            .await
            .unwrap()
            .into_inner();
        let (mut events, _drain) = drain(events);
        // A sync blocks this worker, as `consume` does, until Vault has sent every event.
        tokio::task::block_in_place(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while sent.load(std::sync::atomic::Ordering::Relaxed) < flood::FRAMES {
                assert!(std::time::Instant::now() < deadline, "flood stalled");
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(Duration::from_millis(500));
        });
        // The connection survived far more frames than h2 tolerates unread.
        data.client()
            .probe(data.request(super::super::wire::Empty {}))
            .await
            .unwrap();
        next_sync(&mut events, None, Duration::ZERO).await.unwrap();
        let again = tokio::time::timeout(
            Duration::from_secs(1),
            next_sync(&mut events, None, Duration::ZERO),
        );
        assert!(again.await.is_err(), "the whole flood must cost one sync");
    }

    /// A publisher over `root` that has synced nothing yet.
    fn publisher(root: &Path, peer: Peer) -> Replica {
        use clap::Parser;
        let vault = root.join("empty");
        fs::create_dir_all(&vault).unwrap();
        let cli = crate::config::Cli::try_parse_from([
            "muninn".as_ref(),
            "--root-dir".as_ref(),
            vault.as_os_str(),
            "--lock-dir".as_ref(),
            root.join("locks").as_os_str(),
        ])
        .unwrap();
        let mut config = Config::from_cli_and_env(&cli).unwrap();
        config.recall.backend = crate::config::RecallBackendKind::Tantivy;
        config.recall.index_dir = None;
        Replica {
            config,
            active: Active::default(),
            store: Arc::new(Store::new(root.join("snapshots")).unwrap()),
            peer,
            follower: false,
            current: None,
            wake: tokio::sync::watch::Sender::new(()),
            assignment: None,
            interval: Duration::ZERO,
            last_sync: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publisher_installs_the_server_that_indexed_and_publishes_a_complete_index() {
        let notes: Vec<_> = (0..3)
            .map(|n| {
                (
                    format!("Lang/n{n}.md"),
                    format!("note {n} mentions word{n}").into_bytes(),
                )
            })
            .collect();
        let (_leader, connect, _) = flood::serve_notes(notes.clone()).await;
        let root = tempfile::tempdir().unwrap();
        let mut replica = publisher(root.path(), connect());
        tokio::task::block_in_place(|| replica.sync()).unwrap();

        let view = replica.active.read().unwrap().clone().unwrap();
        let engine = view.server.toolbox.recall_engine().unwrap();
        // A second server over the persisted index would have read no note at all.
        assert_eq!(engine.ingested_count(), notes.len() as u64);

        // The published snapshot restores into an index that already covers every note.
        let manifest = replica.store.current().unwrap().unwrap();
        let restored = root.path().join("restored");
        replica.store.restore(&manifest, &restored).unwrap();
        let server = replica.prepare(&restored).unwrap();
        let engine = server.toolbox.recall_engine().unwrap();
        assert_eq!(engine.ingested_count(), 0, "the restored index is complete");
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_within_the_interval_triggers_one_sync() {
        let (tx, mut stream) = events();
        let interval = Duration::from_secs(30);
        let start = Instant::now();
        // The previous sync just ran; five writes arrive over the next twenty seconds.
        let writer = tokio::spawn(async move {
            for _ in 0..5 {
                tx.send(Ok(())).unwrap();
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
            tx
        });
        next_sync(&mut stream, Some(start), interval).await.unwrap();
        assert_eq!(Instant::now() - start, interval);
        let _tx = writer.await.unwrap();
        // Every event was absorbed, so nothing else is pending until the audit.
        let idle = tokio::time::timeout(AUDIT / 2, next_sync(&mut stream, Some(start), interval));
        assert!(
            idle.await.is_err(),
            "the burst must not trigger a second sync"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_overdue_sync_only_waits_to_settle() {
        let (tx, mut stream) = events();
        let start = Instant::now();
        let last = start - Duration::from_secs(60);
        tx.send(Ok(())).unwrap();
        next_sync(&mut stream, Some(last), Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(Instant::now() - start, SETTLE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_stream_syncs_at_the_audit() {
        let (_tx, mut stream) = events();
        let start = Instant::now();
        next_sync(&mut stream, None, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(Instant::now() - start, AUDIT + SETTLE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_stream_still_syncs_then_reports() {
        let (tx, mut stream) = events();
        tx.send(Ok(())).unwrap();
        tx.send(Err(std::io::Error::other("lost"))).unwrap();
        drop(tx);
        next_sync(&mut stream, None, Duration::from_secs(30))
            .await
            .unwrap();
        assert!(
            next_sync(&mut stream, None, Duration::from_secs(30))
                .await
                .is_err()
        );
    }
}
