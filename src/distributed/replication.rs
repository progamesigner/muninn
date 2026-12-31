//! Stage complete generations privately. A failed sync never replaces a live view.
use super::metrics;
use std::collections::HashSet;
use std::fs;
use std::future::Future;
use std::path::{Component, Path};
use std::sync::{Arc, atomic::Ordering::Relaxed};
use std::time::{Duration, Instant, SystemTime};

use super::{
    Active, Config, MuninnServer, Peer, Role, Store, View,
    checkpoint::Checkpoints,
    journal::{Cursor, Delta},
    snapshot::Manifest,
    wire::{
        Candidate, ChunkRequest, DocumentRequest, Empty, HeadReply, HeadRequest, Leader, Payload,
    },
};
use anyhow::{Context, Result, ensure};
use tempfile::TempDir;
use tokio::runtime::Handle;

/// Default for `MUNINN_SEARCH_SYNC_INTERVAL_MS`, the least time between two syncs.
/// Zero keeps updates as fresh as possible; slow disks may trade freshness for fewer view rewrites.
const DEFAULT_SYNC_INTERVAL: Duration = Duration::ZERO;
/// Even an overdue sync waits this long so a burst of writes lands in one view.
const SETTLE: Duration = Duration::from_millis(40);
/// The audit covers lost filesystem events even when the stream stays silent.
const AUDIT: Duration = Duration::from_secs(1800);
const RPC_TIMEOUT: Duration = Duration::from_secs(120);

async fn rpc<T>(name: &str, request: impl Future<Output = Result<T, tonic::Status>>) -> Result<T> {
    // Endpoint timeouts stop at response headers; unary bodies and trailers can still stall.
    Ok(tokio::time::timeout(RPC_TIMEOUT, request)
        .await
        .with_context(|| format!("{name} RPC timed out"))??)
}

struct Replica {
    config: Config,
    active: Active,
    store: Arc<Store>,
    peer: Peer,
    follower: bool,
    current: Option<Arc<Manifest>>,
    target: Option<Cursor>,
    advertised: Option<String>,
    promoted: bool,
    checkpoints: Checkpoints,
    retired: Option<(Arc<Manifest>, TempDir)>,
    wake: tokio::sync::watch::Sender<()>,
    assignment: Option<(Peer, Leader)>,
    interval: Duration,
    last_sync: Option<tokio::time::Instant>,
}

pub(super) fn start(
    config: Config,
    active: Active,
    store: Arc<Store>,
    wake: tokio::sync::watch::Sender<()>,
    checkpoints: Checkpoints,
) -> Result<tokio::task::JoinHandle<()>> {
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
    // A transport failure while copying snapshots must not tear down the election stream.
    let campaign = advertised
        .clone()
        .map(|name| Peer::new(url.clone(), Role::Search).map(|peer| (name, peer)))
        .transpose()?;
    let upstream = Peer::new(url, Role::Search)?;
    let mut replica = Replica {
        config,
        active,
        store,
        peer: upstream.clone(),
        follower,
        current: None,
        target: None,
        advertised,
        promoted: false,
        checkpoints,
        retired: None,
        wake,
        assignment: None,
        interval,
        last_sync: None,
    };
    Ok(tokio::spawn(async move {
        if let Err(error) = tokio::task::block_in_place(|| replica.recover()) {
            tracing::warn!(%error, "repairing incomplete local snapshot from upstream");
        }
        loop {
            let result = async {
                if let Some((url, control)) = &campaign {
                    let result = replica.run_election(control, &upstream, url).await;
                    metrics::PUBLISHER.store(0, Relaxed);
                    metrics::DISCONNECTS.fetch_add(1, Relaxed);
                    result
                } else {
                    metrics::PUBLISHER.store(u64::from(!follower), Relaxed);
                    let result = replica.consume().await;
                    metrics::RETRIES.fetch_add(1, Relaxed);
                    result
                }
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%error,"replication delayed; retaining last complete view");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }))
}

impl Replica {
    fn recover(&mut self) -> Result<()> {
        if let Some(m) = self.checkpoints.recover(&self.store)? {
            self.current = Some(Arc::new(m));
        }
        Ok(())
    }

    async fn run_election(&mut self, control: &Peer, vault: &Peer, url: &str) -> Result<()> {
        use tokio_stream::{StreamExt, wrappers::IntervalStream};
        let name = url.to_owned();
        let active = self.active.clone();
        // Tonic may keep polling the request body after its response stream is dropped.
        let campaign = Arc::new(());
        let live = Arc::downgrade(&campaign);
        let heartbeat = IntervalStream::new(tokio::time::interval(Duration::from_secs(2)))
            .take_while(move |_| live.upgrade().is_some())
            .map(move |_| Candidate {
                url: name.clone(),
                open_micros: active
                    .read()
                    .unwrap()
                    .is_some()
                    .then(|| metrics::OPEN_MICROS.load(Relaxed)),
            });
        let mut stream = control
            .client()
            .campaign(control.request(heartbeat))
            .await?
            .into_inner();
        let mut leader = stream.message().await?.context("election closed")?;
        loop {
            self.follower = leader.url != url;
            self.promoted = !self.follower;
            metrics::PUBLISHER.store(u64::from(!self.follower), Relaxed);
            self.peer = if self.follower {
                Peer::new(leader.url.clone(), Role::Search)?
            } else {
                vault.clone()
            };
            self.assignment = Some((control.clone(), leader.clone()));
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
                            metrics::RETRIES.fetch_add(1, Relaxed);
                            tracing::warn!(%error, "retrying subscription");
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }
    }

    async fn head(&self) -> Result<HeadReply> {
        let authority = self
            .assignment
            .as_ref()
            .map_or(&self.peer, |(vault, _)| vault);
        let reply = rpc(
            "head",
            authority
                .client()
                .head(authority.request(HeadRequest::default())),
        )
        .await?
        .into_inner();
        ensure!(!reply.epoch.is_empty(), "missing Vault epoch");
        if let Some((_, leader)) = &self.assignment {
            ensure!(leader.epoch == reply.epoch, "Vault epoch changed");
        }
        Ok(reply)
    }

    fn verify(&self, cursor: &Cursor) -> Result<()> {
        if let Some(target) = &self.target {
            ensure!(
                cursor.epoch == target.epoch && cursor.sequence >= target.sequence,
                "startup target not reached"
            );
            if self.assignment.is_none() {
                let head = Handle::current().block_on(self.head())?;
                ensure!(
                    head.epoch == cursor.epoch && head.sequence >= cursor.sequence,
                    "Vault changed during startup"
                );
            }
        }
        if let Some((vault, leader)) = &self.assignment {
            ensure!(cursor.epoch == leader.epoch, "publisher epoch changed");
            Handle::current().block_on(rpc(
                "verify",
                vault.client().verify(vault.request(leader.clone())),
            ))?;
        }
        Ok(())
    }

    async fn bootstrap(&mut self) -> Result<()> {
        let warming = self.active.read().unwrap().is_none();
        if !warming && !self.promoted {
            return Ok(());
        }
        let head = self.head().await?;
        let cursor = Cursor {
            epoch: head.epoch,
            sequence: head.sequence,
        };
        if warming && self.target.as_ref().is_none_or(|t| t.epoch != cursor.epoch) {
            self.target = Some(cursor.clone());
            tracing::info!(epoch=%cursor.epoch, sequence=cursor.sequence, "Search startup target");
        }
        self.promoted = false;
        if let Some(current) = &self.current {
            ensure!(!cursor.precedes(&current.cursor), "Vault behind local view");
            if current.cursor == cursor {
                if warming {
                    let manifest = self.current.take().unwrap();
                    tokio::task::block_in_place(|| {
                        self.accept(Arc::unwrap_or_clone(manifest), true)
                    })?;
                }
                return Ok(());
            }
        }
        if let Some(url) = &self.advertised {
            let candidates = candidates(head.peers, url, &cursor, self.current.as_deref()).await;
            for (address, peer) in candidates {
                let result = tokio::task::block_in_place(|| self.seed(&peer, &cursor));
                match result {
                    Ok(()) => {
                        metrics::PEER_RECOVERIES.fetch_add(1, Relaxed);
                        tracing::info!(%address, "recovered Search from peer");
                        break;
                    }
                    Err(error) => tracing::warn!(%error, %address, "skipping peer snapshot"),
                }
            }
        }
        Ok(())
    }

    fn seed(&mut self, peer: &Peer, head: &Cursor) -> Result<()> {
        let next = self.snapshot(peer)?.context("peer no longer ahead")?;
        ensure!(
            next.cursor.epoch == head.epoch && next.cursor.sequence <= head.sequence,
            "peer outside Vault head"
        );
        ensure!(
            self.current
                .as_ref()
                .is_none_or(|old| old.cursor.epoch != next.cursor.epoch
                    || old.cursor.sequence < next.cursor.sequence),
            "peer behind local view"
        );
        let behind = self
            .target
            .as_ref()
            .is_some_and(|target| next.cursor.precedes(target));
        ensure!(!behind || !self.follower, "peer below startup target");
        self.download(peer, &next)?;
        if behind {
            // An incomplete catch-up is a private base for Vault deltas, never a serving view.
            self.current = Some(Arc::new(next));
            return Ok(());
        }
        self.accept(next, false)
    }

    fn snapshot(&self, peer: &Peer) -> Result<Option<Manifest>> {
        let request = peer.request(Payload {
            data: serde_json::to_vec(&self.current.as_ref().map(|m| &m.cursor))?,
        });
        let bytes = Handle::current()
            .block_on(rpc("snapshot", peer.client().snapshot(request)))?
            .into_inner()
            .data;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn download(&self, peer: &Peer, next: &Manifest) -> Result<()> {
        let mut client = peer.client();
        for hash in self.store.missing(next)? {
            let request = peer.request(ChunkRequest { hash: hash.clone() });
            let data = Handle::current()
                .block_on(rpc("chunk", client.chunk(request)))?
                .into_inner()
                .data;
            self.store.put(&hash, &data)?;
        }
        Ok(())
    }

    fn accept(&mut self, next: Manifest, recovered: bool) -> Result<()> {
        let retired = self.retired.take();
        let work = self.stage(Some(&next), retired)?;
        let server = self.open(work.path())?;
        self.verify(&next.cursor)?;
        self.install(next, work, server, recovered);
        Ok(())
    }

    async fn consume(&mut self) -> Result<()> {
        self.bootstrap().await?;
        let mut events = self
            .peer
            .client()
            .subscribe(self.peer.request(Empty {}))
            .await?
            .into_inner();
        // Drain HTTP/2 while the indexer is blocked. Only one pending catch-up is needed.
        let (wake, mut pending) = tokio::sync::watch::channel(Instant::now());
        let reader = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = wake.closed() => return Ok(()),
                    event = events.message() => {
                        event?.context("subscription closed")?;
                        wake.send_replace(Instant::now());
                    }
                }
            }
        });
        loop {
            let Some(since) = next_turn(&mut pending, self.last_sync, self.interval).await else {
                return reader.await?;
            };
            self.last_sync = Some(tokio::time::Instant::now());
            metrics::ATTEMPTS.fetch_add(1, Relaxed);
            let start = Instant::now();
            let result = tokio::task::block_in_place(|| self.sync());
            metrics::SYNC_MICROS.fetch_add(start.elapsed().as_micros() as u64, Relaxed);
            if let Err(error) = result {
                if !error
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|s| s.code() == tonic::Code::Aborted)
                {
                    return Err(error);
                }
                // Vault requeued this revision and sent a wake. Keep the existing subscription.
                metrics::CONFLICTS.fetch_add(1, Relaxed);
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            metrics::LAST_SYNC_MICROS.store(since.elapsed().as_micros() as u64, Relaxed);
        }
    }

    fn sync(&mut self) -> Result<()> {
        let rt = Handle::current();
        let mut client = self.peer.client();
        if self.follower {
            let Some(next) = self.snapshot(&self.peer)? else {
                return Ok(());
            };
            if let Some(target) = &self.target {
                ensure!(
                    next.cursor.epoch == target.epoch,
                    "waiting for publisher epoch"
                );
                if next.cursor.precedes(target) {
                    return Ok(());
                }
            }
            // A newly promoted replica may still serve a saved view from a previous Vault.
            if self
                .assignment
                .as_ref()
                .is_some_and(|(_, leader)| leader.epoch != next.cursor.epoch)
            {
                return Ok(());
            }
            // A newly elected publisher may be catching up to our last complete snapshot.
            if self
                .current
                .as_ref()
                .is_some_and(|old| next.cursor.precedes(&old.cursor) || old.as_ref() == &next)
            {
                return Ok(());
            }
            self.download(&self.peer, &next)?;
            return self.accept(next, false);
        }

        let cursor = self.current.as_ref().map(|m| &m.cursor);
        let request = self.peer.request(Payload {
            data: serde_json::to_vec(&cursor)?,
        });
        let bytes = rt
            .block_on(rpc("changes", client.changes(request)))?
            .into_inner()
            .data;
        let delta: Delta = serde_json::from_slice(&bytes)?;
        ensure!(
            !cursor.is_some_and(|old| delta.cursor.precedes(old)),
            "snapshot rollback"
        );
        if !delta.reset && cursor == Some(&delta.cursor) {
            return Ok(());
        }
        let retired = self.retired.take();
        let work = self.stage(self.current.as_deref(), retired)?;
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
            let bodies = rt
                .block_on(rpc("documents", client.documents(request)))?
                .into_inner()
                .bodies;
            ensure!(
                !bodies.is_empty() && bodies.len() <= pending.len().min(128),
                "invalid batch"
            );
            write_batch(&root, &pending[..bodies.len()], &bodies)?;
            pending = &pending[bodies.len()..];
        }
        if collision {
            // Metadata-only recovery cannot detect a replacement with an identical timestamp.
            fs::rename(work.path().join("index"), work.path().join("stale"))?;
            fs::create_dir(work.path().join("index"))?;
        }
        let server = self.open(work.path())?;
        let next = match &self.current {
            Some(prior) if !delta.reset => {
                self.store
                    .prepare_incremental(work.path(), delta.cursor, prior, &changed)?
            }
            _ => self.store.prepare(work.path(), delta.cursor)?,
        };
        self.verify(&next.cursor)?;
        self.install(next, work, server, false);
        Ok(())
    }

    fn stage(
        &self,
        manifest: Option<&Manifest>,
        retired: Option<(Arc<Manifest>, TempDir)>,
    ) -> Result<TempDir> {
        let work = tempfile::Builder::new().prefix("view-").tempdir()?;
        if let Some(m) = manifest {
            if let Some((old, dir)) = retired {
                match self.store.reuse_vault(m, work.path(), &old, dir.path()) {
                    Ok(true) => return Ok(work),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "discarding retired staging tree");
                        return self.stage(Some(m), None);
                    }
                }
            }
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
        let start = Instant::now();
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
        let server = MuninnServer::new_snapshot(&cfg)?;
        let engine = server
            .toolbox
            .recall_engine()
            .context("missing recall engine")?;
        engine.warm();
        engine.seal_snapshot()?;
        metrics::OPEN_MICROS.store(start.elapsed().as_micros() as u64, Relaxed);
        tracing::info!(
            ingested = engine.ingested_count(),
            elapsed = ?start.elapsed(),
            "prepared Search view"
        );
        Ok(server)
    }

    fn install(
        &mut self,
        manifest: Manifest,
        work: TempDir,
        server: MuninnServer,
        recovered: bool,
    ) {
        self.target = None;
        let manifest = Arc::new(manifest);
        let view = Arc::new(View {
            server,
            manifest: Some(manifest.clone()),
            _work: Some(work),
        });
        let old = {
            let mut active = self.active.write().unwrap();
            let old = active.replace(view);
            self.checkpoints.submit(manifest.clone(), recovered);
            metrics::SEQUENCE.store(manifest.cursor.sequence, Relaxed);
            metrics::SYNCS.fetch_add(1, Relaxed);
            old
        };
        self.wake.send_replace(());
        tracing::info!(sequence = manifest.cursor.sequence, "search view ready");
        // Never recycle a directory while an earlier request still holds its view.
        let work = old.and_then(Arc::into_inner).and_then(|view| view._work);
        let previous = self.current.replace(manifest);
        self.checkpoints.prune(&self.store, previous.clone());
        self.retired = previous.zip(work);
    }
}

/// Wait for an event or the audit, then until the interval since the last sync has
/// passed; the reader keeps folding events into `pending` meanwhile. Returns when the
/// latest event arrived, or `None` once the reader has stopped.
async fn next_turn(
    pending: &mut tokio::sync::watch::Receiver<Instant>,
    last: Option<tokio::time::Instant>,
    interval: Duration,
) -> Option<Instant> {
    match tokio::time::timeout(AUDIT, pending.changed()).await {
        Ok(Err(_)) => None,
        Err(_) => Some(Instant::now()),
        Ok(Ok(())) => {
            let due = tokio::time::Instant::now() + SETTLE;
            tokio::time::sleep_until(last.map_or(due, |last| due.max(last + interval))).await;
            Some(*pending.borrow_and_update())
        }
    }
}

async fn candidates(
    peers: Vec<String>,
    local: &str,
    head: &Cursor,
    current: Option<&Manifest>,
) -> Vec<(String, Peer)> {
    let mut probes = tokio::task::JoinSet::new();
    for url in peers.into_iter().filter(|url| url != local) {
        probes.spawn(async move {
            let peer = Peer::new(url.clone(), Role::Search).ok()?;
            let request = peer.request(HeadRequest {
                local: true,
                vault_only: false,
            });
            let reply = tokio::time::timeout(Duration::from_secs(1), peer.client().head(request))
                .await
                .ok()?
                .ok()?
                .into_inner();
            Some((reply, url, peer))
        });
    }
    let mut valid = Vec::new();
    while let Some(result) = probes.join_next().await {
        if let Ok(Some((reply, url, peer))) = result
            && reply.epoch == head.epoch
            && reply.sequence <= head.sequence
            && current
                .is_none_or(|m| m.cursor.epoch != head.epoch || m.cursor.sequence < reply.sequence)
        {
            valid.push((reply.sequence, url, peer));
        }
    }
    valid.sort_unstable_by_key(|(seq, _, _)| std::cmp::Reverse(*seq));
    valid
        .into_iter()
        .map(|(_, url, peer)| (url, peer))
        .collect()
}

fn write_batch(
    root: &Path,
    batch: &[(DocumentRequest, SystemTime)],
    bodies: &[Vec<u8>],
) -> Result<()> {
    let write = |docs: &[(DocumentRequest, SystemTime)], data: &[Vec<u8>]| -> Result<()> {
        for ((doc, modified), bytes) in docs.iter().zip(data) {
            ensure!(
                crate::storage::content_version(bytes) == format!("sha256:{}", doc.revision),
                "revision mismatch"
            );
            let path = root.join(&doc.path);
            // The notes that made this name a folder are gone, but the folder stays.
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            }
            replace(&path, bytes, *modified)?;
        }
        Ok(())
    };
    if batch.len() < 8 {
        return write(batch, bodies);
    }
    // Overlap disk writes on cold builds without spawning a thread per document.
    std::thread::scope(|scope| {
        let size = batch.len().div_ceil(4);
        let workers: Vec<_> = batch
            .chunks(size)
            .zip(bodies.chunks(size))
            .map(|(docs, data)| scope.spawn(move || write(docs, data)))
            .collect();
        workers
            .into_iter()
            .try_for_each(|w| w.join().expect("document writer panicked"))
    })
}

fn replace(path: &Path, bytes: &[u8], modified: SystemTime) -> Result<()> {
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

    #[tokio::test]
    async fn replication_response_stalls_obey_the_rpc_timeout() -> Result<()> {
        use axum::{
            Router,
            body::{Body, Bytes},
            http::Response,
            routing::post,
        };
        use prost::Message;
        use tokio_stream::wrappers::ReceiverStream;

        for (method, trailers) in [
            ("Snapshot", false),
            ("Snapshot", true),
            ("Changes", false),
            ("Changes", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (body, chunks) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
            let payload = Payload {
                data: b"null".to_vec(),
            }
            .encode_to_vec();
            let mut frame = vec![0];
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            frame.extend_from_slice(&payload);
            if trailers {
                body.send(Ok(Bytes::from(frame))).await?;
            }
            let chunks = Arc::new(std::sync::Mutex::new(Some(chunks)));
            let (requested, mut received) = tokio::sync::mpsc::channel(1);
            let app = Router::new().route(
                &format!("/muninn.v1.Cluster/{method}"),
                post(move || {
                    let chunks = chunks.lock().unwrap().take().unwrap();
                    let requested = requested.clone();
                    async move {
                        requested.send(()).await.unwrap();
                        Response::builder()
                            .header("content-type", "application/grpc")
                            .body(Body::from_stream(ReceiverStream::new(chunks)))
                            .unwrap()
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let peer = Peer {
                channel: tonic::transport::Endpoint::from_shared(format!("http://{address}"))?
                    .timeout(Duration::from_millis(100))
                    .connect_lazy(),
                token: "test-service-token".parse()?,
            };
            let root = tempfile::tempdir()?;
            let config = Config::from_cli_and_env(&crate::config::Cli {
                root_dir: Some(root.path().to_owned()),
                ..Default::default()
            })?;
            let store = Arc::new(Store::scratch()?);
            let (checkpoints, worker) = super::super::checkpoint::start(
                store.clone(),
                Arc::new(Store::new(root.path().join("snapshots"))?),
                fs::File::create(root.path().join("lock"))?,
            );
            let mut replica = Replica {
                config,
                active: Active::default(),
                store,
                peer: peer.clone(),
                follower: false,
                current: None,
                target: None,
                advertised: None,
                promoted: false,
                checkpoints,
                retired: None,
                wake: tokio::sync::watch::Sender::new(()),
                assignment: None,
                interval: Duration::ZERO,
                last_sync: None,
            };
            let mut request = tokio::task::spawn_blocking(move || {
                let result = if method == "Snapshot" {
                    replica.snapshot(&peer).map(|_| ())
                } else {
                    replica.sync()
                };
                assert!(replica.current.is_none());
                assert!(replica.active.read().unwrap().is_none());
                result
            });
            received
                .recv()
                .await
                .context("replication request not received")?;
            // Pass the endpoint deadline after headers while the body or trailers stay stalled.
            tokio::time::sleep(Duration::from_millis(200)).await;
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(121)).await;
            tokio::time::resume();
            let completed = tokio::time::timeout(Duration::from_secs(2), &mut request).await;
            drop(body);
            server.abort();
            let finished = completed.is_ok();
            let result = match completed {
                Ok(result) => result?,
                Err(_) => request.await?,
            };
            worker.abort();
            assert!(
                finished,
                "{method} hung after headers beyond the RPC timeout (trailers={trailers})"
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("{} RPC timed out", method.to_lowercase()))
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_within_the_interval_triggers_one_sync() {
        let (wake, mut pending) = tokio::sync::watch::channel(Instant::now());
        let interval = Duration::from_secs(30);
        let start = tokio::time::Instant::now();
        // The previous sync just ran; five writes arrive over the next twenty seconds.
        let writer = tokio::spawn(async move {
            for _ in 0..5 {
                wake.send_replace(Instant::now());
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
            wake
        });
        assert!(
            next_turn(&mut pending, Some(start), interval)
                .await
                .is_some()
        );
        assert_eq!(tokio::time::Instant::now() - start, interval);
        let _wake = writer.await.unwrap();
        // Every event was folded in, so nothing else is pending until the audit.
        let idle = tokio::time::timeout(AUDIT / 2, next_turn(&mut pending, Some(start), interval));
        assert!(
            idle.await.is_err(),
            "the burst must not trigger a second sync"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_overdue_sync_only_waits_to_settle() {
        let (wake, mut pending) = tokio::sync::watch::channel(Instant::now());
        let start = tokio::time::Instant::now();
        wake.send_replace(Instant::now());
        let last = start - Duration::from_secs(60);
        assert!(
            next_turn(&mut pending, Some(last), Duration::from_secs(30))
                .await
                .is_some()
        );
        assert_eq!(tokio::time::Instant::now() - start, SETTLE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_subscription_syncs_at_the_audit_and_a_closed_one_stops() {
        let (wake, mut pending) = tokio::sync::watch::channel(Instant::now());
        let start = tokio::time::Instant::now();
        assert!(
            next_turn(&mut pending, None, Duration::from_secs(30))
                .await
                .is_some()
        );
        assert_eq!(tokio::time::Instant::now() - start, AUDIT);
        drop(wake);
        assert!(
            next_turn(&mut pending, None, Duration::from_secs(30))
                .await
                .is_none()
        );
    }

    #[test]
    fn parallel_batch_checks_each_revision_before_replacing_the_file() -> Result<()> {
        let root = tempfile::tempdir()?;
        let modified = SystemTime::now();
        let mut bodies: Vec<_> = (0..13).map(|i| vec![i]).collect();
        let docs: Vec<_> = bodies
            .iter()
            .enumerate()
            .map(|(i, bytes)| {
                let revision = crate::storage::content_version(bytes);
                (
                    DocumentRequest {
                        path: format!("folder/{i}.md"),
                        revision: revision.strip_prefix("sha256:").unwrap().to_owned(),
                    },
                    modified,
                )
            })
            .collect();
        // A folder of deleted notes can leave its name to a new note.
        fs::create_dir_all(root.path().join("folder/3.md/old"))?;
        write_batch(root.path(), &docs, &bodies)?;
        for ((doc, _), body) in docs.iter().zip(&bodies) {
            assert_eq!(fs::read(root.path().join(&doc.path))?, *body);
        }
        bodies[12] = vec![42];
        assert!(write_batch(root.path(), &docs, &bodies).is_err());
        assert_eq!(fs::read(root.path().join("folder/12.md"))?, [12]);
        Ok(())
    }
}
