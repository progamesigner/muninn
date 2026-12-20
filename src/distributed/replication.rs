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

struct Replica {
    config: Config,
    active: Active,
    store: Arc<Store>,
    peer: Peer,
    follower: bool,
    current: Option<Manifest>,
    wake: tokio::sync::watch::Sender<()>,
    assignment: Option<(Peer, Leader)>,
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
    let follower = indexer.is_some();
    let url = match indexer {
        Some(url) => url,
        None => std::env::var("MUNINN_VAULT_URL")?,
    };
    let upstream = Peer::new(url, Role::Search)?;
    let mut replica = Replica {
        config,
        active,
        store,
        peer: upstream.clone(),
        follower,
        current: None,
        wake,
        assignment: None,
    };
    tokio::spawn(async move {
        loop {
            let result = async {
                if replica.current.is_none() {
                    tokio::task::block_in_place(|| replica.recover())?;
                }
                if let Some(url) = &advertised {
                    replica.run_election(&upstream, url).await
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
                Ok(work) => self.install(m, work)?,
                Err(error) => {
                    tracing::warn!(%error, "repairing incomplete local snapshot from upstream")
                }
            }
        }
        Ok(())
    }

    async fn run_election(&mut self, vault: &Peer, url: &str) -> Result<()> {
        use tokio_stream::{StreamExt, wrappers::IntervalStream};
        let candidate = Candidate {
            url: url.to_owned(),
        };
        // Tonic may keep polling the request body after its response stream is dropped.
        let campaign = Arc::new(());
        let live = Arc::downgrade(&campaign);
        let heartbeat = IntervalStream::new(tokio::time::interval(Duration::from_secs(2)))
            .take_while(move |_| live.upgrade().is_some())
            .map(move |_| candidate.clone());
        let mut stream = vault
            .client()
            .campaign(vault.request(heartbeat))
            .await?
            .into_inner();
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
        let mut events = self
            .peer
            .client()
            .subscribe(self.peer.request(Empty {}))
            .await?
            .into_inner();
        loop {
            // The audit covers lost filesystem events even when the stream stays silent.
            if let Ok(next) =
                tokio::time::timeout(Duration::from_secs(1800), events.message()).await
            {
                next?.context("subscription closed")?;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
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
            self.verify()?;
            self.store.activate(&next)?;
            return self.install(next, work);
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
        {
            let server = self.open(work.path())?;
            server
                .toolbox
                .recall_engine()
                .context("missing recall engine")?
                .warm();
            server.toolbox.backlink_engine().warm();
        }
        self.verify()?;
        let next = match &self.current {
            Some(prior) if !delta.reset => {
                self.store
                    .publish_incremental(work.path(), delta.cursor, prior, &changed)?
            }
            _ => self.store.publish(work.path(), delta.cursor)?,
        };
        self.install(next, work)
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

    fn install(&mut self, manifest: Manifest, work: TempDir) -> Result<()> {
        let server = self.open(work.path())?;
        // Cold opens and verification must finish off the request path.
        let engine = server
            .toolbox
            .recall_engine()
            .context("missing recall engine")?;
        engine.warm();
        server.toolbox.backlink_engine().warm();
        tracing::info!(ingested = engine.ingested_count(), "prepared Search view");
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
