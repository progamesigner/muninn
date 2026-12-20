//! A single writer checkpoints the newest complete view, skipping superseded pending views.
use super::{Store, metrics, snapshot::Manifest};
use anyhow::Result;
use std::sync::{Arc, Weak, atomic::Ordering::Relaxed};
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};

pub(super) struct Checkpoints {
    durable: Arc<Store>,
    latest: watch::Sender<Option<Arc<Manifest>>>,
    pins: Vec<Weak<Manifest>>,
    previous: Option<Arc<Manifest>>,
}

impl Checkpoints {
    pub fn recover(&self, live: &Store) -> Result<Option<Manifest>> {
        let Some(manifest) = self.durable.current()? else {
            return Ok(None);
        };
        live.copy_from(&self.durable, &manifest)?;
        metrics::CHECKPOINT.store(manifest.cursor.sequence, Relaxed);
        Ok(Some(manifest))
    }

    pub fn submit(&mut self, manifest: Arc<Manifest>, recovered: bool) {
        self.pins.push(Arc::downgrade(&manifest));
        if !recovered {
            self.latest.send_modify(|slot| {
                metrics::PENDING.store(1, Relaxed);
                *slot = Some(manifest.clone());
            });
        }
    }

    pub fn prune(&mut self, live: &Store, previous: Option<Arc<Manifest>>) {
        // Protect the previous generation for slow readers and any generation still being synced.
        self.previous = previous;
        self.pins.retain(|m| m.strong_count() > 0);
        let pinned: Vec<_> = self.pins.iter().filter_map(Weak::upgrade).collect();
        if let Err(error) = live.retain_live(pinned.iter().map(Arc::as_ref)) {
            tracing::warn!(%error, "could not prune temporary Search chunks");
        }
    }
}

pub(super) fn start(
    live: Arc<Store>,
    durable: Arc<Store>,
    lock: std::fs::File,
) -> (Checkpoints, JoinHandle<()>) {
    let (latest, mut rx) = watch::channel::<Option<Arc<Manifest>>>(None);
    let checkpoints = Checkpoints {
        durable: durable.clone(),
        latest,
        pins: Vec::new(),
        previous: None,
    };
    let worker = tokio::spawn(async move {
        let _lock = lock;
        while rx.changed().await.is_ok() {
            loop {
                let manifest = rx.borrow_and_update().clone().unwrap();
                let result = tokio::task::block_in_place(|| {
                    durable.copy_from(&live, &manifest)?;
                    durable.activate(&manifest)
                });
                match result {
                    Ok(()) => {
                        metrics::CHECKPOINT.store(manifest.cursor.sequence, Relaxed);
                        let latest = rx.borrow();
                        if latest.as_ref().is_some_and(|m| Arc::ptr_eq(m, &manifest)) {
                            metrics::PENDING.store(0, Relaxed);
                        }
                        break;
                    }
                    Err(error) => {
                        metrics::CHECKPOINT_FAILURES.fetch_add(1, Relaxed);
                        tracing::warn!(%error, "checkpoint failed; keeping live Search view");
                        if rx.has_changed().is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    });
    (checkpoints, worker)
}
