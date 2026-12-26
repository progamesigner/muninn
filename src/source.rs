//! Shared freshness checks for recall and backlink manifests.

use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::path::PhysicalPath;
use crate::storage::Storage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceMeta {
    pub mtime: SystemTime,
    pub size: u64,
    /// Device, inode and ctime in nanoseconds. Staged views use zeros.
    pub identity: [u64; 3],
    /// Zero skips content verification. Otherwise record the body before caching.
    pub checksum: u64,
}

impl SourceMeta {
    pub fn stat(storage: &Storage, path: &PhysicalPath) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path.as_path())?;
        let mut source = Self {
            mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
            identity: [0; 3],
            checksum: 0,
        };
        // Replication checks revisions and drops the index on mtime collisions.
        // Restoring files and staging hard links can change every inode or ctime.
        #[cfg(feature = "distributed")]
        if storage.resolver().is_read_view() {
            return Ok(source);
        }
        #[cfg(not(feature = "distributed"))]
        let _ = storage;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let nanos = (meta.ctime() as u64)
                .wrapping_mul(1_000_000_000)
                .wrapping_add(meta.ctime_nsec() as u64);
            source.identity = [meta.dev(), meta.ino(), nanos];
        }
        #[cfg(not(unix))]
        {
            source.identity = [0, 0, u64::MAX];
        }
        // Two writes can share a clock tick. Verify recent or coarse stamps by content.
        let changed = source.identity[2];
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        const CLOCK_MARGIN_NS: u128 = 20_000_000;
        if changed.is_multiple_of(1_000_000)
            || u128::from(changed) + CLOCK_MARGIN_NS >= now.as_nanos()
        {
            source.checksum = 1;
        }
        Ok(source)
    }

    pub fn record(&mut self, body: &str) {
        if self.checksum != 0 {
            self.checksum = digest(body);
        }
    }

    pub fn unchanged(&mut self, current: Self, storage: &Storage, path: &PhysicalPath) -> bool {
        if self.mtime != current.mtime
            || self.size != current.size
            || self.identity != current.identity
        {
            return false;
        }
        if self.checksum != 0 {
            let Ok(body) = storage.read(path) else {
                return false;
            };
            if digest(&body) != self.checksum {
                return false;
            }
            // Once the clock has advanced, subsequent scans need only stat this file.
            if current.checksum == 0 {
                self.checksum = 0;
            }
        }
        true
    }
}

fn digest(body: &str) -> u64 {
    u64::from_le_bytes(Sha256::digest(body)[..8].try_into().unwrap()).max(1)
}
