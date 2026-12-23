//! Bounded advisory locks shared by all cooperating writers of one vault.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use crate::MuninnError;

pub const DEFAULT_STRIPES: usize = 256;
pub const MAX_STRIPES: usize = 65_536;

#[derive(Debug)]
pub struct WriteLocks {
    dir: PathBuf,
    stripes: Vec<Mutex<()>>,
    /// When each request of this process started waiting for the note catalog.
    waiting: Mutex<Vec<Instant>>,
    renames: AtomicUsize,
}

/// Marks a rename as unfinished until dropped.
pub(crate) struct Renaming<'a>(&'a AtomicUsize);

impl Drop for Renaming<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct WriteGuard<'a> {
    _files: Vec<File>,
    _local: Vec<MutexGuard<'a, ()>>,
}

fn open_lock(path: &Path) -> Result<File, MuninnError> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(MuninnError::Config {
            message: "lock must be a regular file".into(),
        });
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| MuninnError::io("opening stripe lock", &e))?;
    if !file
        .metadata()
        .map_err(|e| MuninnError::io("checking stripe lock", &e))?
        .is_file()
    {
        return Err(MuninnError::Config {
            message: "lock must be a regular file".into(),
        });
    }
    Ok(file)
}

impl WriteLocks {
    pub(crate) fn catalog_lock(&self, read: bool) -> Result<File, MuninnError> {
        // Everyone queues here first, so new readers cannot keep passing a waiting writer.
        let queue = open_lock(&self.dir.join("notes.queue"))?;
        let file = open_lock(&self.dir.join("notes.lock"))?;
        let started = Instant::now();
        self.waiting().push(started);
        let locked = if read {
            queue.lock_shared().and_then(|()| file.lock_shared())
        } else {
            queue.lock().and_then(|()| file.lock())
        };
        let mut waiting = self.waiting();
        if let Some(i) = waiting.iter().position(|t| *t == started) {
            waiting.swap_remove(i);
        }
        drop(waiting);
        locked.map_err(|e| MuninnError::io("locking note catalog", &e))?;
        Ok(file)
    }

    fn waiting(&self) -> MutexGuard<'_, Vec<Instant>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How long the oldest request still waiting for the note catalog has waited.
    #[cfg(feature = "distributed")]
    pub(crate) fn longest_wait(&self) -> std::time::Duration {
        let oldest = self.waiting().iter().min().copied();
        oldest.map(|t| t.elapsed()).unwrap_or_default()
    }

    pub(crate) fn start_rename(&self) -> Renaming<'_> {
        self.renames.fetch_add(1, Ordering::AcqRel);
        Renaming(&self.renames)
    }

    #[cfg(any(test, feature = "distributed"))]
    pub(crate) fn renaming(&self) -> bool {
        self.renames.load(Ordering::Acquire) > 0
    }

    pub fn new(dir: &Path, stripes: usize) -> Result<Self, MuninnError> {
        if !dir.is_absolute() || !(1..=MAX_STRIPES).contains(&stripes) {
            return Err(MuninnError::Config {
                message: "MUNINN_LOCK_DIR must be absolute; MUNINN_LOCK_STRIPES must be 1–65536"
                    .into(),
            });
        }
        std::fs::create_dir_all(dir).map_err(|e| MuninnError::io("creating lock directory", &e))?;
        let init = open_lock(&dir.join("layout.lock"))?;
        init.lock()
            .map_err(|e| MuninnError::io("locking stripe layout", &e))?;
        let expected = format!("muninn-locks-v1\nfnv1a64-utf8-vault-relative\n{stripes}\n");
        let layout = dir.join("layout");
        match std::fs::symlink_metadata(&layout) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(MuninnError::Config {
                    message: "invalid lock layout file".into(),
                });
            }
            Ok(_) => {
                let actual = std::fs::read_to_string(&layout)
                    .map_err(|e| MuninnError::io("reading lock layout", &e))?;
                if actual != expected {
                    return Err(MuninnError::Config {
                        message: "MUNINN_LOCK_STRIPES or lock layout differs from existing writers"
                            .into(),
                    });
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let pending = dir.join("layout.pending");
                let mut temp = open_lock(&pending)?;
                temp.set_len(0)
                    .map_err(|e| MuninnError::io("resetting lock layout", &e))?;
                temp.write_all(expected.as_bytes())
                    .map_err(|e| MuninnError::io("writing lock layout", &e))?;
                temp.sync_all()
                    .map_err(|e| MuninnError::io("syncing lock layout", &e))?;
                std::fs::rename(&pending, &layout)
                    .map_err(|e| MuninnError::io("publishing lock layout", &e))?;
                #[cfg(unix)]
                File::open(dir)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| MuninnError::io("syncing lock directory", &e))?;
            }
            Err(e) => return Err(MuninnError::io("checking lock layout", &e)),
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            stripes: (0..stripes).map(|_| Mutex::new(())).collect(),
            waiting: Mutex::default(),
            renames: AtomicUsize::new(0),
        })
    }

    pub fn stripe(&self, relative: &str) -> usize {
        let hash = relative
            .as_bytes()
            .iter()
            .fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
        (hash % self.stripes.len() as u64) as usize
    }

    /// Acquire once per operation; callbacks must not acquire this manager again.
    pub fn acquire<'a, 'p>(
        &'a self,
        relative: impl IntoIterator<Item = &'p str>,
    ) -> Result<WriteGuard<'a>, MuninnError> {
        let ids: std::collections::BTreeSet<_> =
            relative.into_iter().map(|path| self.stripe(path)).collect();
        let mut guard = WriteGuard {
            _files: Vec::with_capacity(ids.len()),
            _local: Vec::with_capacity(ids.len()),
        };
        for id in ids {
            guard
                ._local
                .push(self.stripes[id].lock().unwrap_or_else(|e| e.into_inner()));
            let file = open_lock(&self.dir.join(format!("stripe-{id:05}.lock")))?;
            file.lock()
                .map_err(|e| MuninnError::io("locking stripe", &e))?;
            guard._files.push(file);
        }
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn overlapping_readers_do_not_starve_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let locks = WriteLocks::new(dir.path(), 4).unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        std::thread::scope(|s| {
            for i in 0..4 {
                let locks = &locks;
                s.spawn(move || {
                    std::thread::sleep(Duration::from_millis(5 * i));
                    while Instant::now() < end {
                        let _lock = locks.catalog_lock(true).unwrap();
                        std::thread::sleep(Duration::from_millis(20));
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(100));
            drop(locks.catalog_lock(false).unwrap());
            assert!(Instant::now() + Duration::from_secs(1) < end);
        });
    }
}
