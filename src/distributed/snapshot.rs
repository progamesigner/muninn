//! Content-addressed chunks. CURRENT identifies the last checkpoint that survived a restart.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::journal::Cursor;
use sha2::{Digest, Sha256};

const FORMAT: u32 = 1;
const CHUNK_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    format: u32,
    pub cursor: Cursor,
    files: BTreeMap<String, Record>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Record {
    modified: SystemTime,
    chunks: Vec<String>,
    offset: usize,
    size: u64,
}

impl Record {
    fn new(meta: fs::Metadata) -> Result<Self> {
        Ok(Self {
            modified: meta.modified()?,
            size: meta.len(),
            offset: 0,
            chunks: Vec::new(),
        })
    }
}

impl Manifest {
    pub fn files(&self) -> impl Iterator<Item = (&str, SystemTime)> {
        self.files
            .iter()
            .map(|(name, rec)| (name.as_str(), rec.modified))
    }

    fn hashes(&self) -> BTreeSet<&str> {
        self.files
            .values()
            .flat_map(|r| r.chunks.iter().map(String::as_str))
            .collect()
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.format == FORMAT, "unsupported snapshot format");
        for (name, rec) in &self.files {
            validate_path(name)?;
            ensure!(
                rec.offset < CHUNK_BYTES
                    && rec.chunks.iter().all(|h| valid_hash(h))
                    && rec
                        .size
                        .checked_add(rec.offset as u64)
                        .is_some_and(
                            |end| end.div_ceil(CHUNK_BYTES as u64) == rec.chunks.len() as u64
                        ),
                "invalid chunk digest"
            );
        }
        Ok(())
    }
}

fn validate_path(name: &str) -> Result<()> {
    ensure!(
        (name.starts_with("vault/") || name.starts_with("index/"))
            && !name.contains(['\\', ':', '\0'])
            && name.split('/').all(|part| {
                let mut parts = Path::new(part).components();
                matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
            }),
        "invalid snapshot path"
    );
    Ok(())
}

// Check each component so a changed path cannot traverse a symlink.
fn regular_file(root: &Path, name: &str) -> Result<Option<fs::Metadata>> {
    let mut path = root.to_owned();
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        ensure!(meta.is_dir() || meta.is_file(), "invalid snapshot entry");
        if meta.is_file() {
            return Ok(parts.peek().is_none().then_some(meta));
        }
    }
    Ok(None)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn digest(data: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(data) {
        write!(hex, "{b:02x}").unwrap();
    }
    hex
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub struct Store {
    root: PathBuf,
    chunks: PathBuf,
    synced: std::sync::Mutex<HashSet<String>>,
    scratch: Option<tempfile::TempDir>,
}

impl Store {
    pub fn new(root: PathBuf) -> Result<Self> {
        let chunks = root.join("chunks");
        fs::create_dir_all(&chunks)?;
        ensure!(
            chunks.symlink_metadata()?.is_dir(),
            "invalid chunk directory"
        );
        Ok(Self {
            root,
            chunks,
            synced: Default::default(),
            scratch: None,
        })
    }

    pub fn scratch() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("search-chunks-")
            .tempdir()?;
        let mut store = Self::new(dir.path().to_owned())?;
        store.scratch = Some(dir);
        Ok(store)
    }

    pub fn copy_from(&self, source: &Store, manifest: &Manifest) -> Result<()> {
        for hash in self.missing(manifest)? {
            self.put(&hash, &source.fetch(&hash)?)?;
        }
        Ok(())
    }

    pub fn current(&self) -> Result<Option<Manifest>> {
        match fs::read(self.root.join("CURRENT")) {
            Ok(data) => {
                let manifest: Manifest = serde_json::from_slice(&data)?;
                manifest.validate()?;
                Ok(Some(manifest))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn fetch(&self, hash: &str) -> Result<Vec<u8>> {
        ensure!(valid_hash(hash), "invalid chunk digest");
        let path = self.chunks.join(hash);
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= CHUNK_BYTES as u64,
            "invalid snapshot chunk"
        );
        let data = fs::read(path)?;
        ensure!(digest(&data) == hash, "corrupt snapshot chunk");
        Ok(data)
    }

    pub fn put(&self, hash: &str, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() <= CHUNK_BYTES && digest(data) == hash,
            "invalid snapshot chunk"
        );
        self.stage_chunk(hash, data)
    }

    fn stage_chunk(&self, hash: &str, data: &[u8]) -> Result<()> {
        let mut tmp = NamedTempFile::new_in(&self.chunks)?;
        tmp.write_all(data)?;
        let mut synced = self.synced.lock().unwrap();
        synced.remove(hash);
        tmp.persist(self.chunks.join(hash))?;
        Ok(())
    }

    pub fn missing(&self, manifest: &Manifest) -> Result<Vec<String>> {
        manifest.validate()?;
        Ok(manifest
            .hashes()
            .into_iter()
            .filter(|hash| self.fetch(hash).is_err())
            .map(str::to_owned)
            .collect())
    }

    /// The caller must quiesce both the mirror and index writers for the duration of publication.
    pub fn prepare(&self, work: &Path, cursor: Cursor) -> Result<Manifest> {
        let mut manifest = Manifest {
            format: FORMAT,
            cursor,
            files: BTreeMap::new(),
        };
        for name in ["vault", "index"] {
            let dir = work.join(name);
            ensure!(
                dir.symlink_metadata()?.is_dir(),
                "invalid snapshot directory"
            );
            Self::collect(&dir, name, &mut manifest)?;
        }
        self.pack(work, &mut manifest, None)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Include every added, edited, touched or deleted vault path since the current snapshot.
    pub fn prepare_incremental(
        &self,
        work: &Path,
        cursor: Cursor,
        prior: &Manifest,
        changed: &HashSet<String>,
    ) -> Result<Manifest> {
        let mut manifest = Manifest {
            format: FORMAT,
            cursor,
            files: BTreeMap::new(),
        };
        let index = work.join("index");
        ensure!(
            work.join("vault").symlink_metadata()?.is_dir() && index.symlink_metadata()?.is_dir(),
            "invalid snapshot directory"
        );
        Self::collect(&index, "index", &mut manifest)?;
        for relative in changed {
            let name = format!("vault/{relative}");
            validate_path(&name)?;
            if let Some(meta) = regular_file(work, &name)? {
                manifest.files.insert(name, Record::new(meta)?);
            }
        }
        self.pack(work, &mut manifest, Some(prior))?;
        for (name, record) in &prior.files {
            if let Some(relative) = name.strip_prefix("vault/")
                && !changed.contains(relative)
            {
                manifest.files.insert(name.clone(), record.clone());
            }
        }
        manifest.validate()?;
        Ok(manifest)
    }

    #[cfg(test)]
    fn publish(&self, work: &Path, cursor: Cursor) -> Result<Manifest> {
        let manifest = self.prepare(work, cursor)?;
        self.activate(&manifest)?;
        Ok(manifest)
    }

    #[cfg(test)]
    fn publish_incremental(
        &self,
        work: &Path,
        cursor: Cursor,
        prior: &Manifest,
        changed: &HashSet<String>,
    ) -> Result<Manifest> {
        let manifest = self.prepare_incremental(work, cursor, prior, changed)?;
        self.commit(&manifest, Some(prior))?;
        Ok(manifest)
    }

    fn collect(dir: &Path, prefix: &str, manifest: &mut Manifest) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().context("non-UTF-8 snapshot path")?;
            let relative = format!("{prefix}/{name}");
            let kind = entry.file_type()?;
            if kind.is_dir() {
                Self::collect(&entry.path(), &relative, manifest)?;
                continue;
            }
            ensure!(kind.is_file(), "snapshot contains a non-regular file");
            if prefix.starts_with("index")
                && matches!(name, ".tantivy-writer.lock" | ".tantivy-meta.lock")
            {
                continue;
            }
            manifest
                .files
                .insert(relative, Record::new(entry.metadata()?)?);
        }
        Ok(())
    }

    fn save_chunk(&self, data: &[u8]) -> Result<String> {
        let hash = digest(data);
        if self.fetch(&hash).is_err() {
            self.stage_chunk(&hash, data)?;
        }
        Ok(hash)
    }

    // Group adjacent small notes to avoid a network round trip and fsync per note.
    fn pack(&self, work: &Path, manifest: &mut Manifest, prior: Option<&Manifest>) -> Result<()> {
        let mut cached = None;
        let mut pending = Vec::<&mut Record>::new();
        let mut buf = Vec::with_capacity(CHUNK_BYTES);
        for (name, record) in &mut manifest.files {
            if record.size == 0 {
                continue;
            }
            let mut file = File::open(work.join(name))?;
            let standalone = record.size >= CHUNK_BYTES as u64;
            // Keep unchanged small index files in their original chunks, even across metadata edits.
            if !standalone
                && name.starts_with("index/")
                && let Some(old) = prior.and_then(|m| m.files.get(name))
                && old.size == record.size
                && let [hash] = old.chunks.as_slice()
            {
                if cached.as_ref().is_none_or(|(key, _)| *key != hash) {
                    cached = self.fetch(hash).ok().map(|data| (hash, data));
                }
                if let Some((_, bytes)) = &cached {
                    let mut current = vec![0; record.size as usize];
                    file.read_exact(&mut current)?;
                    if bytes.get(old.offset..old.offset + current.len()) == Some(current.as_slice())
                    {
                        record.offset = old.offset;
                        record.chunks.clone_from(&old.chunks);
                        continue;
                    }
                    std::io::Seek::rewind(&mut file)?;
                }
            }
            // Stable path boundaries keep insertions from shifting every subsequent chunk.
            if !pending.is_empty()
                && (standalone
                    || buf.len() + record.size as usize > CHUNK_BYTES
                    || Sha256::digest(name.as_bytes())[0] < 2)
            {
                let hash = self.save_chunk(&buf)?;
                for item in pending.drain(..) {
                    item.chunks.push(hash.clone());
                }
                buf.clear();
            }
            if standalone {
                let mut remaining = record.size;
                while remaining > 0 {
                    let size = remaining.min(CHUNK_BYTES as u64) as usize;
                    buf.resize(size, 0);
                    file.read_exact(&mut buf)?;
                    record.chunks.push(self.save_chunk(&buf)?);
                    remaining -= size as u64;
                }
                buf.clear();
            } else {
                record.offset = buf.len();
                buf.resize(record.offset + record.size as usize, 0);
                file.read_exact(&mut buf[record.offset..])?;
                pending.push(record);
            }
        }
        if !pending.is_empty() {
            let hash = self.save_chunk(&buf)?;
            for item in pending {
                item.chunks.push(hash.clone());
            }
        }
        Ok(())
    }

    pub fn activate(&self, manifest: &Manifest) -> Result<()> {
        ensure!(self.missing(manifest)?.is_empty(), "incomplete snapshot");
        self.commit(manifest, None)
    }

    fn commit(&self, manifest: &Manifest, prior: Option<&Manifest>) -> Result<()> {
        let previous = self.current()?;
        if let Some(prior) = prior {
            ensure!(previous.as_ref() == Some(prior), "stale snapshot base");
        }
        if let Some(old) = &previous {
            ensure!(!manifest.cursor.precedes(&old.cursor), "snapshot rollback");
        }
        let mut keep = manifest.hashes();
        let mut next = NamedTempFile::new_in(&self.root)?;
        next.write_all(&serde_json::to_vec(manifest)?)?;
        // Flush chunk contents, their names and the unpublished manifest before switching CURRENT.
        let mut synced = self.synced.lock().unwrap();
        let hashes: Vec<_> = keep
            .iter()
            .copied()
            .filter(|h| !synced.contains(*h))
            .collect();
        std::thread::scope(|scope| -> Result<()> {
            let directory = scope.spawn(|| sync_dir(&self.chunks));
            let workers: Vec<_> = hashes
                .chunks(hashes.len().div_ceil(4).max(1))
                .map(|batch| {
                    scope.spawn(move || -> Result<()> {
                        for hash in batch {
                            let path = self.chunks.join(hash);
                            ensure!(path.symlink_metadata()?.is_file(), "invalid chunk file");
                            File::options().write(true).open(path)?.sync_all()?;
                        }
                        Ok(())
                    })
                })
                .collect();
            next.as_file().sync_all()?;
            directory.join().expect("chunk directory sync panicked")?;
            for worker in workers {
                worker.join().expect("chunk sync panicked")?;
            }
            Ok(())
        })?;
        next.persist(self.root.join("CURRENT"))?;
        sync_dir(&self.root)?;
        *synced = keep.iter().map(|h| (*h).to_owned()).collect();
        drop(synced);
        // In-flight clients that fall more than one generation behind can restart at CURRENT.
        if let Some(old) = &previous {
            keep.extend(old.hashes());
        }
        self.prune(keep)
    }

    pub fn retain_live<'a>(&self, manifests: impl Iterator<Item = &'a Manifest>) -> Result<()> {
        ensure!(
            self.scratch.is_some(),
            "cannot prune a durable store as scratch"
        );
        self.prune(manifests.flat_map(Manifest::hashes).collect())
    }

    fn prune(&self, keep: BTreeSet<&str>) -> Result<()> {
        for entry in fs::read_dir(&self.chunks)?.flatten() {
            let name = entry.file_name();
            if let Some(hash) = name.to_str()
                && valid_hash(hash)
                && !keep.contains(hash)
                && let Err(error) = fs::remove_file(entry.path())
            {
                tracing::warn!(%error, "could not prune snapshot chunk");
            }
        }
        Ok(())
    }

    /// Restore into a private staging directory; writable index files must never alias chunks.
    pub fn restore(&self, manifest: &Manifest, work: &Path) -> Result<()> {
        self.stage(manifest, work, None, None)
    }

    /// The previous vault must be immutable. Replace linked files before changing data or mtime.
    pub fn restore_incremental(
        &self,
        manifest: &Manifest,
        work: &Path,
        prior: &Manifest,
        previous_work: &Path,
    ) -> Result<()> {
        self.stage(manifest, work, Some((prior, previous_work)), None)
    }

    // A retired vault can skip every unchanged hard link for ordinary content edits.
    pub fn reuse_vault(
        &self,
        manifest: &Manifest,
        work: &Path,
        prior: &Manifest,
        retired: &Path,
    ) -> Result<bool> {
        fn names(m: &Manifest) -> impl Iterator<Item = &String> {
            m.files.keys().filter(|name| name.starts_with("vault/"))
        }
        if !names(prior).eq(names(manifest)) {
            return Ok(false);
        }
        self.stage(manifest, work, None, Some((prior, retired)))?;
        Ok(true)
    }

    fn stage(
        &self,
        manifest: &Manifest,
        work: &Path,
        previous: Option<(&Manifest, &Path)>,
        retired: Option<(&Manifest, &Path)>,
    ) -> Result<()> {
        manifest.validate()?;
        fs::create_dir_all(work)?;
        ensure!(
            work.symlink_metadata()?.is_dir() && fs::read_dir(work)?.next().is_none(),
            "expected empty snapshot staging directory"
        );
        if let Some((_, dir)) = retired {
            fs::rename(dir.join("vault"), work.join("vault"))?;
        } else {
            fs::create_dir(work.join("vault"))?;
        }
        fs::create_dir(work.join("index"))?;
        let mut last_parent = None;
        let mut cached_hash = "";
        let mut data = Vec::new();
        for (name, record) in &manifest.files {
            let path = work.join(name);
            if let Some((prior, _)) = retired
                && name.starts_with("vault/")
            {
                let meta = regular_file(work, name)?.context("missing retired document")?;
                if prior.files.get(name) == Some(record)
                    && meta.len() == record.size
                    && meta.modified()? == record.modified
                {
                    continue;
                }
                fs::remove_file(&path)?;
            }
            let parent = Path::new(name)
                .parent()
                .context("missing snapshot parent")?;
            if last_parent != Some(parent) {
                fs::create_dir_all(work.join(parent))?;
                last_parent = Some(parent);
            }
            if let Some((prior, root)) = previous
                && name.starts_with("vault/")
                && prior.files.get(name) == Some(record)
                && let Ok(Some(meta)) = regular_file(root, name)
                && meta.len() == record.size
                && meta.modified().ok() == Some(record.modified)
                && fs::hard_link(root.join(name), &path).is_ok()
            {
                continue;
            }
            let mut file = File::create_new(path)?;
            let mut remaining = record.size;
            let mut offset = record.offset;
            for hash in &record.chunks {
                if cached_hash != hash {
                    data = self.fetch(hash)?;
                    cached_hash = hash;
                }
                let len = remaining.min((CHUNK_BYTES - offset) as u64) as usize;
                file.write_all(data.get(offset..offset + len).context("incomplete chunk")?)?;
                remaining -= len as u64;
                offset = 0;
            }
            // Both Tantivy and backlink reconciliation use the original mtime and size.
            file.set_modified(record.modified)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(sequence: u64) -> Cursor {
        Cursor {
            epoch: "first".into(),
            sequence,
        }
    }

    fn transfer(from: &Store, to: &Store, snapshot: &Manifest) -> Result<usize> {
        let missing = to.missing(snapshot)?;
        for hash in &missing {
            to.put(hash, &from.fetch(hash)?)?;
        }
        to.activate(snapshot)?;
        Ok(missing.len())
    }

    #[test]
    fn stalled_checkpoint_pins_its_chunks_and_skips_superseded_views() -> Result<()> {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()?;
        let _entered = runtime.enter();
        let root = tempfile::tempdir()?;
        let work = root.path();
        fs::create_dir(work.join("vault"))?;
        fs::create_dir(work.join("index"))?;
        let live = Arc::new(Store::scratch()?);
        let durable = Arc::new(Store::new(work.join("snapshots"))?);
        let (mut checkpoints, worker) = crate::distributed::checkpoint::start(
            live.clone(),
            durable.clone(),
            File::create(work.join("lock"))?,
        );
        let prepare = |sequence| -> Result<_> {
            fs::write(work.join("vault/note.md"), format!("generation {sequence}"))?;
            Ok(Arc::new(live.prepare(work, cursor(sequence))?))
        };
        let stall = durable.synced.lock().unwrap();
        let first = prepare(1)?;
        let hash = first.hashes().pop_first().unwrap().to_owned();
        checkpoints.submit(first.clone(), false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&first) < 3 {
            assert!(
                Instant::now() < deadline,
                "writer did not pick up first view"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut current = first;
        for sequence in 2..=5 {
            let next = prepare(sequence)?;
            checkpoints.submit(next.clone(), false);
            checkpoints.prune(&live, Some(current));
            current = next;
        }
        assert!(durable.current()?.is_none());
        assert_eq!(live.fetch(&hash)?, b"generation 1");
        assert!(live.missing(&current)?.is_empty());
        drop(checkpoints);
        drop(stall);
        runtime.block_on(worker)?;
        assert_eq!(durable.current()?.as_ref(), Some(current.as_ref()));
        // The durable store keeps the last two commits, so no intermediate view was committed.
        assert_eq!(durable.fetch(&hash)?, b"generation 1");
        Ok(())
    }

    #[test]
    fn incremental_transfer_restores_exact_files_and_reopens_tantivy() -> Result<()> {
        use tantivy::{
            Index, doc,
            schema::{STRING, Schema},
        };

        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        let index_path = work.join("index/region");
        fs::create_dir_all(&index_path)?;
        let mut schema = Schema::builder();
        let path = schema.add_text_field("path", STRING);
        let index = Index::create_in_dir(index_path, schema.build())?;
        let mut writer = index.writer_with_num_threads(1, 20_000_000)?;
        writer.add_document(doc!(path => "note.md"))?;
        writer.commit()?;
        writer.wait_merging_threads()?;
        drop(index);
        fs::create_dir_all(work.join("vault"))?;
        let note = work.join("vault/note.md");
        let mut body = vec![b'a'; CHUNK_BYTES + 1];
        fs::write(&note, &body)?;
        let source = Store::new(dir.path().join("source"))?;
        let replica = Store::new(dir.path().join("replica"))?;
        let initial = source.publish(&work, cursor(1))?;
        assert!(transfer(&source, &replica, &initial)? > 2);
        body[CHUNK_BYTES] = b'b';
        fs::write(&note, &body)?;
        let next = source.publish(&work, cursor(2))?;
        assert_eq!(transfer(&source, &replica, &next)?, 1);
        assert!(replica.activate(&initial).is_err());
        let restarted = Store::new(replica.root)?;
        assert_eq!(restarted.current()?, Some(next.clone()));
        let restored = dir.path().join("restored");
        restarted.restore(&next, &restored)?;
        let copy = restored.join("vault/note.md");
        assert_eq!(
            fs::metadata(&copy)?.modified()?,
            fs::metadata(note)?.modified()?
        );
        assert_eq!(fs::read(copy)?, body);
        let reopened = Index::open_in_dir(restored.join("index/region"))?;
        assert_eq!(reopened.reader()?.searcher().num_docs(), 1);
        Ok(())
    }

    #[test]
    fn incomplete_or_unsafe_publication_keeps_previous_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(work.join("index"))?;
        fs::create_dir_all(work.join("vault"))?;
        let store = Store::new(dir.path().join("store"))?;
        let first = store.publish(&work, cursor(1))?;
        let mut invalid = first.clone();
        invalid.cursor = cursor(0);
        assert!(store.activate(&invalid).is_err());
        invalid.cursor = first.cursor.clone();
        let hash = digest(b"document");
        invalid.files.insert(
            "vault/note.md".into(),
            Record {
                modified: SystemTime::now(),
                chunks: vec![hash.clone()],
                offset: 0,
                size: 8,
            },
        );
        assert!(store.activate(&invalid).is_err());
        // Losing a chunk before the sync barrier must not advance CURRENT.
        assert!(store.commit(&invalid, Some(&first)).is_err());
        assert_eq!(store.current()?.as_ref(), Some(&first));
        assert!(store.put(&hash, b"wrong").is_err());
        assert!(store.fetch("../CURRENT").is_err());
        store.put(&hash, b"document")?;
        let record = invalid.files.remove("vault/note.md").unwrap();
        for name in [
            "vault/../../escape",
            "vault/./alias",
            "vault//abs",
            "index/..\\x",
            "secret",
        ] {
            invalid.files.clear();
            invalid.files.insert(name.into(), record.clone());
            assert!(store.activate(&invalid).is_err());
            assert!(store.restore(&invalid, &dir.path().join("new")).is_err());
        }
        assert_eq!(store.current()?, Some(first));
        Ok(())
    }

    #[test]
    fn many_small_notes_share_transfers_and_edits_stay_local() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(work.join("index"))?;
        let vault = work.join("vault");
        fs::create_dir_all(&vault)?;
        for n in 0..256 {
            fs::write(vault.join(format!("{n}.md")), format!("note {n}"))?;
        }
        let source = Store::new(dir.path().join("source"))?;
        let replica = Store::new(dir.path().join("replica"))?;
        let initial = source.publish(&work, cursor(1))?;
        assert!(transfer(&source, &replica, &initial)? < 16);
        fs::write(vault.join("127.md"), "updated content")?;
        let next = source.publish(&work, cursor(2))?;
        assert_eq!(transfer(&source, &replica, &next)?, 1);
        let restored = dir.path().join("restored");
        replica.restore(&next, &restored)?;
        for n in 0..256 {
            let path = format!("{n}.md");
            assert_eq!(
                fs::read(vault.join(&path))?,
                fs::read(restored.join("vault").join(path))?
            );
        }
        Ok(())
    }

    #[test]
    fn incremental_publish_reads_only_changed_notes_and_refreshes_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        let vault = work.join("vault");
        fs::create_dir_all(vault.join("sub"))?;
        fs::create_dir_all(work.join("index"))?;
        fs::write(work.join("index/meta"), "old")?;
        fs::write(work.join("index/segment.store"), "unchanged segment")?;
        fs::write(vault.join("a"), "old")?;
        fs::write(vault.join("b"), "keep")?;
        fs::write(vault.join("sub/c"), "delete")?;
        let store = Store::new(dir.path().join("store"))?;
        let prior = store.publish(&work, cursor(1))?;
        // Make the unchanged file unavailable to catch accidental reads or a vault rescan.
        fs::rename(vault.join("b"), dir.path().join("hidden"))?;
        fs::write(vault.join("a"), "new")?;
        File::options()
            .write(true)
            .open(vault.join("a"))?
            .set_modified(prior.files["vault/a"].modified)?;
        fs::remove_file(vault.join("sub/c"))?;
        fs::write(vault.join("sub/d"), "")?;
        fs::write(work.join("index/meta"), "new index")?;
        let changed = HashSet::from(["a".into(), "sub/c".into(), "sub/d".into()]);
        let next = store.publish_incremental(&work, cursor(2), &prior, &changed)?;
        assert_eq!(next.files["vault/b"], prior.files["vault/b"]);
        assert_eq!(
            next.files["index/segment.store"],
            prior.files["index/segment.store"]
        );
        assert!(
            store
                .publish_incremental(&work, cursor(3), &prior, &changed)
                .is_err()
        );
        assert_eq!(store.current()?.as_ref(), Some(&next));
        let out = dir.path().join("out");
        store.restore(&next, &out)?;
        assert_eq!(fs::read(out.join("vault/a"))?, b"new");
        assert_eq!(fs::read(out.join("vault/b"))?, b"keep");
        assert!(!out.join("vault/sub/c").exists());
        assert!(fs::read(out.join("vault/sub/d"))?.is_empty());
        assert_eq!(fs::read(out.join("index/meta"))?, b"new index");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn incremental_publish_rejects_unsafe_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(work.join("vault"))?;
        fs::create_dir_all(work.join("index"))?;
        let store = Store::new(dir.path().join("store"))?;
        let prior = store.publish(&work, cursor(1))?;
        std::os::unix::fs::symlink(dir.path(), work.join("vault/link"))?;
        for path in ["../index/meta", "/absolute", "link/store/CURRENT"] {
            let changed = HashSet::from([path.to_owned()]);
            assert!(
                store
                    .publish_incremental(&work, cursor(2), &prior, &changed)
                    .is_err()
            );
        }
        assert_eq!(store.current()?, Some(prior));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn incremental_restore_links_only_unchanged_vault_files() -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(work.join("vault"))?;
        fs::create_dir_all(work.join("index"))?;
        for name in ["vault/keep", "vault/touch", "vault/missing", "index/meta"] {
            fs::write(work.join(name), name)?;
        }
        let store = Store::new(dir.path().join("store"))?;
        let prior = store.publish(&work, cursor(1))?;
        let previous = dir.path().join("previous");
        store.restore(&prior, &previous)?;
        fs::remove_file(previous.join("vault/missing"))?;
        File::options()
            .write(true)
            .open(work.join("vault/touch"))?
            .set_modified(SystemTime::UNIX_EPOCH)?;
        let next = store.publish_incremental(
            &work,
            cursor(2),
            &prior,
            &HashSet::from(["touch".into()]),
        )?;
        let stage = dir.path().join("stage");
        store.restore_incremental(&next, &stage, &prior, &previous)?;
        for name in ["vault/keep", "vault/touch", "index/meta"] {
            let old = previous.join(name).metadata()?;
            let new = stage.join(name).metadata()?;
            assert_eq!(old.ino() == new.ino(), name == "vault/keep");
            assert_eq!(new.modified()?, next.files[name].modified);
            assert_eq!(old.modified()?, prior.files[name].modified);
        }
        assert_eq!(fs::read(stage.join("vault/missing"))?, b"vault/missing");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn retired_tree_reuses_unchanged_files_without_modifying_active_links() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(work.join("vault"))?;
        fs::create_dir_all(work.join("index"))?;
        fs::write(work.join("vault/edit.md"), "old")?;
        fs::write(work.join("vault/keep.md"), "same")?;
        let store = Store::new(dir.path().join("store"))?;
        let prior = store.publish(&work, cursor(1))?;
        let retired = dir.path().join("retired");
        store.restore(&prior, &retired)?;
        let keep = fs::metadata(retired.join("vault/keep.md"))?.ino();
        let active = dir.path().join("active.md");
        fs::hard_link(retired.join("vault/edit.md"), &active)?;
        fs::write(work.join("vault/edit.md"), "new")?;
        let next = store.publish_incremental(
            &work,
            cursor(2),
            &prior,
            &HashSet::from(["edit.md".into()]),
        )?;
        let stage = dir.path().join("stage");
        assert!(store.reuse_vault(&next, &stage, &prior, &retired)?);
        assert_eq!(fs::metadata(stage.join("vault/keep.md"))?.ino(), keep);
        assert_eq!(fs::read(stage.join("vault/edit.md"))?, b"new");
        assert_eq!(fs::read(active)?, b"old");
        fs::remove_file(work.join("vault/edit.md"))?;
        let removed = store.publish(&work, cursor(3))?;
        assert!(!store.reuse_vault(&removed, &retired, &next, &stage)?);
        Ok(())
    }

    #[test]
    fn retention_preserves_previous_generation_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        fs::create_dir_all(work.join("index"))?;
        fs::create_dir_all(work.join("vault"))?;
        let store = Store::new(dir.path().join("store"))?;
        let note = work.join("vault/note.md");
        for n in 1..=3 {
            fs::write(&note, n.to_string())?;
            store.publish(&work, cursor(n))?;
        }
        assert!(store.fetch(&digest(b"1")).is_err());
        assert_eq!(store.fetch(&digest(b"2"))?, b"2");
        assert_eq!(store.fetch(&digest(b"3"))?, b"3");
        Ok(())
    }
}
