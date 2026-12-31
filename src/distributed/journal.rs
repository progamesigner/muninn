//! Volatile Vault change log. An expired cursor requires a new manifest.
use crate::storage::content_version;
use anyhow::{Result, ensure};
use notify::event::{AccessKind, AccessMode};
use notify::{Config, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const LIMIT: usize = 10_000;
const AUDIT_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cursor {
    pub epoch: String,
    pub sequence: u64,
}

impl Cursor {
    pub fn precedes(&self, other: &Self) -> bool {
        self.epoch == other.epoch && self.sequence < other.sequence
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub revision: Option<String>,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Delta {
    pub cursor: Cursor,
    pub reset: bool,
    pub files: Vec<Entry>,
}

#[derive(Default)]
struct Pending {
    paths: BTreeSet<PathBuf>,
    rescan: bool,
}

impl Pending {
    fn is_empty(&self) -> bool {
        !self.rescan && self.paths.is_empty()
    }

    fn record(&mut self, event: notify::Result<notify::Event>) {
        if self.rescan {
            return;
        }
        match event {
            Ok(event) if !event.need_rescan() && !event.paths.is_empty() => {
                match event.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                    EventKind::Access(_) => return,
                    _ => {}
                }
                self.paths.extend(event.paths);
                self.rescan = self.paths.len() > LIMIT;
            }
            _ => self.rescan = true,
        }
    }
}

// Keep one publisher retry's exact revisions, even if Head advances the journal mid-transfer.
struct Pins {
    files: BTreeMap<String, (String, u64, usize)>,
    data: tempfile::SpooledTempFile,
}

impl Pins {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            data: tempfile::spooled_tempfile(2 * 1024 * 1024),
        }
    }

    fn insert(&mut self, path: &str, revision: String, bytes: &[u8]) -> Result<()> {
        let offset = self.data.stream_position()?;
        self.data.write_all(bytes)?;
        self.files
            .insert(path.to_owned(), (revision, offset, bytes.len()));
        Ok(())
    }

    fn get(&mut self, path: &str, revision: &str) -> Result<Option<Vec<u8>>> {
        let Some((hash, offset, len)) = self.files.get(path) else {
            return Ok(None);
        };
        if hash != revision {
            return Ok(None);
        }
        self.data.seek(SeekFrom::Start(*offset))?;
        let mut bytes = vec![0; *len];
        self.data.read_exact(&mut bytes)?;
        Ok(Some(bytes))
    }
}

struct State {
    conflicts: BTreeSet<String>,
    pins: Pins,
    cursor: Cursor,
    manifest: BTreeMap<String, Entry>,
    log: VecDeque<String>,
    last_scan: Option<Instant>,
    unreadable: BTreeSet<String>,
}

impl State {
    fn update(&mut self, path: String, entry: Option<Entry>) {
        if self.manifest.get(&path) == entry.as_ref() {
            return;
        }
        if let Some(entry) = entry {
            self.manifest.insert(path.clone(), entry);
        } else {
            self.manifest.remove(&path);
        }
        self.cursor.sequence += 1;
        if self.log.len() == LIMIT {
            self.log.pop_front();
        }
        self.log.push_back(path);
    }

    fn delta(&self, after: Option<Cursor>) -> Delta {
        let offset = after
            .filter(|c| c.epoch == self.cursor.epoch)
            .and_then(|c| self.cursor.sequence.checked_sub(c.sequence))
            .filter(|&n| n <= self.log.len() as u64);
        let files = match offset {
            None => self.manifest.values().cloned().collect(),
            Some(n) => self
                .log
                .iter()
                .rev()
                .take(n as usize)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|path| {
                    self.manifest.get(path).cloned().unwrap_or_else(|| Entry {
                        path: path.clone(),
                        revision: None,
                        modified: None,
                    })
                })
                .collect(),
        };
        Delta {
            cursor: self.cursor.clone(),
            reset: offset.is_none(),
            files,
        }
    }
}

// OPEN fires for every path component a read touches, which can overflow the queue.
fn watcher_config() -> Config {
    Config::default()
        .with_follow_symlinks(false)
        .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE)
}

#[derive(Debug, thiserror::Error)]
#[error("file revision changed")]
pub(super) struct RevisionChanged;

pub struct Journal {
    root: PathBuf,
    pending: Arc<Mutex<Pending>>,
    state: Mutex<State>,
    pub wake: tokio::sync::watch::Sender<()>,
    watcher: Mutex<RecommendedWatcher>,
    #[cfg(test)]
    remove_after_walk: Option<PathBuf>,
}

impl Journal {
    pub fn new(root: PathBuf) -> Result<Self> {
        let root = root.canonicalize()?;
        ensure!(root.is_dir(), "Vault root is not a directory");
        let pending = Arc::new(Mutex::new(Pending::default()));
        let queue = pending.clone();
        let wake = tokio::sync::watch::Sender::new(());
        let notify = wake.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event| {
                let mut pending = queue.lock().unwrap();
                // One wake covers all edits until changes() takes this batch.
                let idle = pending.is_empty();
                pending.record(event);
                if idle && !pending.is_empty() {
                    notify.send_replace(());
                }
            },
            watcher_config(),
        )?;
        // Register before the first scan so edits made during it are replayed next.
        watcher.watch(&root, RecursiveMode::Recursive)?;
        let mut epoch = [0; 16];
        getrandom::fill(&mut epoch).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Self {
            root,
            pending,
            state: Mutex::new(State {
                conflicts: BTreeSet::new(),
                pins: Pins::new(),
                cursor: Cursor {
                    epoch: format!("{:032x}", u128::from_be_bytes(epoch)),
                    sequence: 0,
                },
                manifest: BTreeMap::new(),
                log: VecDeque::new(),
                last_scan: None,
                unreadable: BTreeSet::new(),
            }),
            wake,
            watcher: Mutex::new(watcher),
            #[cfg(test)]
            remove_after_walk: None,
        })
    }

    pub fn epoch(&self) -> String {
        self.state.lock().unwrap().cursor.epoch.clone()
    }

    pub fn changes(&self, after: Option<Cursor>) -> Result<Delta> {
        Ok(self.refreshed(true)?.delta(after))
    }

    pub fn head(&self) -> Result<Cursor> {
        Ok(self.refreshed(false)?.cursor.clone())
    }

    fn refreshed(&self, publishing: bool) -> Result<std::sync::MutexGuard<'_, State>> {
        let mut state = self.state.lock().unwrap();
        let mut pending = std::mem::take(&mut *self.pending.lock().unwrap());
        let retry = publishing && !state.conflicts.is_empty();
        if publishing {
            let previous = std::mem::replace(&mut state.pins, Pins::new());
            if retry {
                // Alternating writers must not invalidate a path protected on an earlier retry.
                state.conflicts.extend(previous.files.into_keys());
                pending
                    .paths
                    .extend(state.conflicts.iter().map(|p| self.root.join(p)));
            }
        }
        let scan = pending.rescan
            || state
                .last_scan
                .is_none_or(|t| t.elapsed() >= AUDIT_INTERVAL);
        let paths = if scan {
            BTreeSet::from([self.root.clone()])
        } else {
            pending.paths
        };
        for path in paths {
            if let Err(error) = self.refresh(&mut state, &path, retry) {
                let mut pending = self.pending.lock().unwrap();
                if pending.is_empty() {
                    self.wake.send_replace(());
                }
                pending.rescan = true;
                return Err(error);
            }
        }
        if publishing {
            state.conflicts.clear();
        }
        if scan {
            state.last_scan = Some(Instant::now());
        }
        super::metrics::SEQUENCE.store(state.cursor.sequence, std::sync::atomic::Ordering::Relaxed);
        Ok(state)
    }

    fn refresh(&self, state: &mut State, path: &Path, retry: bool) -> Result<()> {
        let Some(rel) = relative(&self.root, path) else {
            return Ok(());
        };
        let prefix = if rel.is_empty() {
            String::new()
        } else {
            format!("{rel}/")
        };
        let mut removed: BTreeSet<_> = state
            .manifest
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
            .map(|(key, _)| key.clone())
            .collect();
        if state.manifest.contains_key(&rel) {
            removed.insert(rel);
        }
        let mut unreadable = BTreeSet::new();
        // Directory moves may report only their root. Reconcile the whole affected subtree.
        let exists = match path.symlink_metadata() {
            Ok(meta) => !meta.is_symlink(),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) && path != self.root =>
            {
                false
            }
            Err(e) if denied(&e) && path != self.root => {
                unreadable.insert(format!("{}: {e}", path.display()));
                false
            }
            Err(e) => return Err(e.into()),
        };
        if exists && path.is_dir() && !state.unreadable.is_empty() {
            // A folder that was unreadable at the start has no watch yet. Still unreadable is fine.
            let _ = (self.watcher.lock().unwrap()).watch(path, RecursiveMode::Recursive);
        }
        if exists {
            let mut keys = Vec::new();
            for item in ignore::WalkBuilder::new(path)
                .standard_filters(false)
                .follow_links(false)
                .filter_entry(|e| !excluded(e.file_name().to_str().unwrap_or("")))
                .build()
            {
                let item = match item {
                    Err(e)
                        if e.io_error().is_some_and(denied)
                            && (path != self.root || e.depth() != Some(0)) =>
                    {
                        unreadable.insert(e.to_string());
                        continue;
                    }
                    item => item?,
                };
                if !item.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let Some(key) = relative(&self.root, item.path()).filter(|s| supported(s)) else {
                    continue;
                };
                keys.push(key);
            }
            #[cfg(test)]
            if let Some(path) = &self.remove_after_walk {
                std::fs::remove_file(path)?;
            }
            let read = |key: &String| -> Result<_> {
                let mut file = match open(&self.root, key) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    file => file?,
                };
                let modified = file.metadata()?.modified()?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                let entry = Entry {
                    path: key.clone(),
                    revision: Some(revision_of(&bytes)),
                    modified: Some(modified),
                };
                Ok(Some((entry, retry.then_some(bytes))))
            };
            // Keep journal updates in walk order and retry buffers bounded.
            for batch in keys.chunks(if retry { 1 } else { 256 }) {
                for (key, result) in batch
                    .iter()
                    .zip(crate::storage::in_parallel(batch, 4, read))
                {
                    let (entry, bytes) = match result {
                        // Without its rules, Search would show the notes they hide.
                        Err(e) if !key.ends_with(".md") => {
                            return Err(e.context(format!("cannot read ignore rules in {key}")));
                        }
                        Err(e) if e.downcast_ref().is_some_and(denied) => {
                            unreadable.insert(format!("{}: {e}", self.root.join(key).display()));
                            continue;
                        }
                        Ok(None) => continue,
                        result => result?.unwrap(),
                    };
                    let key = &entry.path;
                    if let Some(bytes) = bytes
                        && (state.conflicts.contains(key)
                            || state.manifest.get(key) != Some(&entry))
                    {
                        state
                            .pins
                            .insert(key, entry.revision.clone().unwrap(), &bytes)?;
                    }
                    removed.remove(key);
                    state.update(key.clone(), Some(entry));
                }
            }
        }
        for key in removed {
            state.update(key, None);
        }
        for error in unreadable.difference(&state.unreadable) {
            tracing::warn!(%error, "skipped a path that Vault cannot read");
        }
        if path == self.root {
            state.unreadable.clear();
        }
        state.unreadable.append(&mut unreadable);
        Ok(())
    }

    pub fn fetch(&self, path: &str, revision: &str) -> Result<Vec<u8>> {
        ensure!(
            supported(path) && relative(&self.root, &self.root.join(path)).as_deref() == Some(path),
            "invalid replication path"
        );
        let mut bytes = Vec::new();
        let read = open(&self.root, path).and_then(|mut file| file.read_to_end(&mut bytes));
        if read.is_err() || revision_of(&bytes) != revision {
            let mut state = self.state.lock().unwrap();
            // Even a pinned reply must queue the newer edit if the watcher missed it.
            let mut pending = self.pending.lock().unwrap();
            if pending.is_empty() {
                self.wake.send_replace(());
            }
            if !pending.rescan {
                pending.paths.insert(self.root.join(path));
                pending.rescan = pending.paths.len() > LIMIT;
            }
            drop(pending);
            if let Err(error) = read
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
            if let Some(saved) = state.pins.get(path, revision)? {
                return Ok(saved);
            }
            state.conflicts.insert(path.to_owned());
            return Err(RevisionChanged.into());
        }
        Ok(bytes)
    }
}

fn denied(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
}

fn revision_of(content: &[u8]) -> String {
    content_version(content)
        .trim_start_matches("sha256:")
        .to_owned()
}

fn supported(path: &str) -> bool {
    path.ends_with(".md")
        || matches!(
            path.rsplit('/').next(),
            Some(".ignore" | ".gitignore" | ".obsidianignore")
        )
}

fn excluded(name: &str) -> bool {
    matches!(name, ".git" | ".obsidian" | ".trash" | "." | ".." | "")
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let path = path
        .strip_prefix(root)
        .ok()?
        .to_str()?
        .replace(std::path::MAIN_SEPARATOR, "/");
    if path.is_empty() || (!path.contains(['\\', '\0']) && !path.split('/').any(excluded)) {
        Some(path)
    } else {
        None
    }
}

#[cfg(unix)]
fn open(root: &Path, path: &str) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut file = File::open(root)?;
    for part in path.split('/') {
        let name = std::ffi::CString::new(part)?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        // The parent stays open and name is NUL-terminated throughout openat.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // openat returns a new descriptor owned exclusively by this File.
        file = unsafe { File::from_raw_fd(fd) };
    }
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open(root: &Path, path: &str) -> io::Result<File> {
    let path = root.join(path);
    if path.canonicalize()? != path || !path.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn wait_for(journal: &Journal, cursor: &Cursor, test: impl Fn(&[Entry]) -> bool) -> Delta {
        let start = Instant::now();
        loop {
            let delta = journal.changes(Some(cursor.clone())).unwrap();
            if test(&delta.files) {
                return delta;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{delta:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn scan_records_a_note_deleted_after_the_walk() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("gone.md");
        fs::write(&path, "gone")?;
        fs::write(root.path().join("keep.md"), "keep")?;
        let mut journal = Journal::new(root.path().to_owned())?;
        let cursor = journal.head()?;
        journal.remove_after_walk = Some(path);
        journal.pending.lock().unwrap().rescan = true;
        let delta = journal.changes(Some(cursor))?;
        assert_eq!(delta.files.len(), 1);
        assert_eq!(delta.files[0].path, "gone.md");
        assert_eq!(delta.files[0].revision, None);
        Ok(())
    }

    #[test]
    fn watcher_replays_subtree_rename_updates_and_tombstones() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("nested");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.md"), "before").unwrap();
        let journal = Journal::new(root.path().to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        assert!(first.reset);
        assert_eq!(first.files.len(), 1);
        let revision = first.files[0].revision.as_ref().unwrap();
        assert_eq!(journal.fetch("nested/a.md", revision).unwrap(), b"before");
        fs::write(dir.join("a.md"), "after!").unwrap();
        let updated = wait_for(&journal, &first.cursor, |files| !files.is_empty());
        assert!(!updated.reset);
        assert!(journal.fetch("nested/a.md", revision).is_err());
        assert_eq!(updated.files[0].revision, Some(revision_of(b"after!")));
        fs::rename(&dir, root.path().join("renamed")).unwrap();
        let renamed = wait_for(&journal, &updated.cursor, |files| files.len() == 2);
        assert_eq!(renamed.files[0].path, "nested/a.md");
        assert_eq!(renamed.files[0].revision, None);
        assert_eq!(renamed.files[1].path, "renamed/a.md");
        let replay = journal.changes(Some(first.cursor)).unwrap();
        assert_eq!(replay.files, renamed.files);
        let restarted = Journal::new(root.path().to_owned()).unwrap();
        let reset = restarted.changes(Some(replay.cursor)).unwrap();
        assert!(reset.reset);
        assert_eq!(reset.files, renamed.files[1..]);
    }

    fn woken(rx: &mut tokio::sync::watch::Receiver<()>) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if rx.has_changed().unwrap() {
                rx.mark_unchanged();
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn quiet(rx: &mut tokio::sync::watch::Receiver<()>) -> bool {
        std::thread::sleep(Duration::from_millis(300));
        !rx.has_changed().unwrap()
    }

    #[test]
    fn reads_and_audits_do_not_wake_even_with_pending_changes() {
        let root = tempfile::tempdir().unwrap();
        for d in 0..20 {
            let dir = root.path().join(format!("a/b/{d}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..50 {
                fs::write(dir.join(format!("{f}.md")), format!("{d}/{f}")).unwrap();
            }
        }
        let journal = Journal::new(root.path().to_owned()).unwrap();
        let mut rx = journal.wake.subscribe();
        rx.mark_unchanged();
        let first = journal.changes(None).unwrap();
        assert_eq!(first.files.len(), 1000);
        assert!(quiet(&mut rx), "the initial audit woke subscribers");
        fs::write(root.path().join("a/b/0/0.md"), "edited").unwrap();
        assert!(woken(&mut rx));
        // Pending work used to turn every later read event into another wake.
        for _ in 0..3 {
            for entry in &first.files {
                let _ = journal.fetch(&entry.path, entry.revision.as_ref().unwrap());
                fs::read(root.path().join(&entry.path)).unwrap();
            }
        }
        assert!(quiet(&mut rx), "reads woke subscribers");
        journal.state.lock().unwrap().last_scan = None;
        let audited = journal.changes(Some(first.cursor)).unwrap();
        assert_eq!(audited.files.len(), 1);
        assert_eq!(audited.files[0].path, "a/b/0/0.md");
        assert_eq!(audited.files[0].revision, Some(revision_of(b"edited")));
        assert!(quiet(&mut rx), "the forced audit woke subscribers");
        fs::write(root.path().join("a/b/1/0.md"), "again").unwrap();
        assert!(woken(&mut rx), "the watcher stopped reporting writes");
    }

    #[test]
    fn the_watcher_skips_read_events_but_keeps_writes() {
        let kinds = watcher_config().event_kinds();
        assert!(kinds.contains(EventKindMask::CORE));
        assert!(
            kinds.contains(EventKindMask::ACCESS_CLOSE),
            "close-write ends a write"
        );
        assert!(!kinds.intersects(EventKindMask::ACCESS_OPEN));
        assert!(!kinds.intersects(EventKindMask::ACCESS_CLOSE_NOWRITE));
    }

    #[test]
    fn content_changes_wake_and_replay_correctly() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        let journal = Journal::new(root.path().to_owned()).unwrap();
        let mut rx = journal.wake.subscribe();
        rx.mark_unchanged();
        let mut cursor = journal.changes(None).unwrap().cursor;
        let mut step = |change: &dyn Fn(), expect: &[(&str, Option<&[u8]>)]| {
            change();
            let want: Vec<_> = expect
                .iter()
                .map(|(p, c)| (p.to_string(), c.map(revision_of)))
                .collect();
            // A rename reports its two halves separately; each one must wake.
            let start = Instant::now();
            let delta = loop {
                assert!(woken(&mut rx), "no wake for {want:?}");
                let delta = journal.changes(Some(cursor.clone())).unwrap();
                assert!(!delta.reset);
                let got: Vec<_> = delta
                    .files
                    .iter()
                    .map(|e| (e.path.clone(), e.revision.clone()))
                    .collect();
                if got == want || start.elapsed() > Duration::from_secs(5) {
                    assert_eq!(got, want);
                    break delta;
                }
            };
            cursor = delta.cursor;
        };
        let path = root.path().join("dir/a.md");
        step(
            &|| fs::write(&path, "one").unwrap(),
            &[("dir/a.md", Some(b"one"))],
        );
        step(
            &|| fs::write(&path, "two").unwrap(),
            &[("dir/a.md", Some(b"two"))],
        );
        let moved = root.path().join("dir/b.md");
        step(
            &|| fs::rename(&path, &moved).unwrap(),
            &[("dir/a.md", None), ("dir/b.md", Some(b"two"))],
        );
        step(&|| fs::remove_file(&moved).unwrap(), &[("dir/b.md", None)]);
    }

    #[test]
    fn cursor_gap_and_future_sequence_reset_to_full_manifest() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.md"), "a").unwrap();
        let journal = Journal::new(root.path().to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        let mut cursor = first.cursor.clone();
        cursor.sequence += 1;
        assert_eq!(journal.changes(Some(cursor)).unwrap(), first);
        let mut state = journal.state.lock().unwrap();
        for _ in 0..=LIMIT {
            state.update("a.md".into(), None);
            state.update("a.md".into(), Some(first.files[0].clone()));
        }
        assert_eq!(state.log.len(), LIMIT);
        let delta = state.delta(Some(first.cursor));
        assert!(delta.reset);
        assert_eq!(delta.files, first.files);
    }

    #[test]
    fn cold_sync_finishes_while_a_late_batch_keeps_changing() -> Result<()> {
        let root = tempfile::tempdir()?;
        for i in 0..128 {
            fs::write(root.path().join(format!("{i}.md")), "stable")?;
        }
        let hot = root.path().join("hot.md");
        fs::write(&hot, "0")?;
        let journal = Journal::new(root.path().to_owned())?;
        journal.watcher.lock().unwrap().unwatch(root.path())?;
        for edit in 1..=3 {
            let delta = journal.changes(None)?;
            assert!(delta.reset);
            assert_eq!(delta.files.len(), 129);
            for file in &delta.files[..128] {
                assert_eq!(
                    journal.fetch(&file.path, file.revision.as_ref().unwrap())?,
                    b"stable"
                );
            }
            let revision = delta.files[128].revision.as_ref().unwrap();
            fs::write(&hot, edit.to_string())?;
            match journal.fetch("hot.md", revision) {
                Ok(bytes) => {
                    assert_eq!(&revision_of(&bytes), revision);
                    let next = journal.changes(Some(delta.cursor))?;
                    assert_eq!(next.files.len(), 1);
                    assert_eq!(
                        next.files[0].revision,
                        Some(revision_of(edit.to_string().as_bytes()))
                    );
                    return Ok(());
                }
                Err(error) if error.is::<RevisionChanged>() => continue,
                Err(error) => return Err(error),
            }
        }
        panic!("every full sync aborted on the last batch");
    }

    #[test]
    fn retries_protect_alternating_paths_across_head_checks_and_deletion() -> Result<()> {
        let root = tempfile::tempdir()?;
        let a = root.path().join("a.md");
        let b = root.path().join("b.md");
        fs::write(&a, "a")?;
        fs::write(&b, "b")?;
        let journal = Journal::new(root.path().to_owned())?;
        journal.watcher.lock().unwrap().unwatch(root.path())?;
        journal.changes(None)?;

        let large = vec![42; 3 * 1024 * 1024];
        fs::write(&a, &large)?;
        assert!(journal.fetch("a.md", &revision_of(b"a")).is_err());
        journal.head()?;
        journal.changes(None)?;
        fs::write(&b, "updated")?;
        assert!(journal.fetch("b.md", &revision_of(b"b")).is_err());
        let retry = journal.changes(None)?;
        fs::remove_file(a)?;
        fs::write(b, "latest")?;
        journal.pending.lock().unwrap().rescan = true;
        assert!(retry.cursor.precedes(&journal.head()?));
        for file in retry.files.iter().rev() {
            let bytes = journal.fetch(&file.path, file.revision.as_ref().unwrap())?;
            assert_eq!(
                bytes,
                if file.path == "a.md" {
                    &large[..]
                } else {
                    b"updated"
                }
            );
        }
        let next = journal.changes(Some(retry.cursor))?;
        assert_eq!(next.files.len(), 2);
        assert_eq!(next.files[0].revision, None);
        assert_eq!(next.files[1].revision, Some(revision_of(b"latest")));
        assert!(journal.fetch("a.md", &revision_of(&large)).is_err());
        Ok(())
    }

    #[test]
    fn stale_fetch_requeues_the_path_even_if_the_event_was_lost() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("lost.md"), "v1").unwrap();
        let journal = Journal::new(root.path().to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        journal
            .watcher
            .lock()
            .unwrap()
            .unwatch(root.path())
            .unwrap();
        fs::write(root.path().join("lost.md"), "v2").unwrap();
        let wake = journal.wake.subscribe();
        assert!(journal.fetch("lost.md", &revision_of(b"v1")).is_err());
        assert!(wake.has_changed().unwrap());
        let updated = journal.changes(Some(first.cursor)).unwrap();
        assert_eq!(updated.files[0].revision, Some(revision_of(b"v2")));
    }

    #[test]
    fn overflow_recovers_changes_even_when_paths_are_lost() {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::new(root.path().to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        journal
            .watcher
            .lock()
            .unwrap()
            .unwatch(root.path())
            .unwrap();
        fs::write(root.path().join("lost.md"), "recovered").unwrap();
        journal.pending.lock().unwrap().record(Ok(
            notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
        let updated = journal.changes(Some(first.cursor)).unwrap();
        assert_eq!(updated.files[0].path, "lost.md");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_paths_are_skipped_and_logged_once() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl Write for Log {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let root = tempfile::tempdir()?;
        let (note, dir) = (root.path().join("secret.md"), root.path().join("closed"));
        fs::create_dir(&dir)?;
        for path in [&note, &dir.join("inner.md"), &root.path().join("open.md")] {
            fs::write(path, "text")?;
        }
        let allow = |mode: u32| -> Result<()> {
            fs::set_permissions(&note, fs::Permissions::from_mode(mode))?;
            Ok(fs::set_permissions(&dir, fs::Permissions::from_mode(mode))?)
        };
        allow(0)?;
        if fs::read(&note).is_ok() {
            return allow(0o700); // Root reads everything.
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || -> Result<()> {
            let journal = Journal::new(root.path().to_owned())?;
            for _ in 0..3 {
                journal.pending.lock().unwrap().rescan = true;
                let files = journal.changes(None)?.files;
                assert_eq!(files.len(), 1, "{files:?}");
            }
            allow(0o700)?;
            journal.pending.lock().unwrap().rescan = true;
            assert_eq!(journal.changes(None)?.files.len(), 3);
            // The folder could not be watched at the start, so it must be watched now.
            let inner = dir.join("inner.md");
            fs::write(&inner, "edited")?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !journal.pending.lock().unwrap().paths.contains(&inner) {
                assert!(Instant::now() < deadline, "the edit went unnoticed");
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        })?;
        let log = String::from_utf8(log.0.lock().unwrap().clone())?;
        for path in ["secret.md", "/closed"] {
            assert_eq!(log.lines().filter(|l| l.contains(path)).count(), 1, "{log}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_ignore_file_stops_the_update() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let rules = root.path().join(".ignore");
        fs::write(&rules, "secret.md")?;
        fs::write(root.path().join("secret.md"), "text")?;
        let journal = Journal::new(root.path().to_owned())?;
        assert_eq!(journal.changes(None)?.files.len(), 2);
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o000))?;
        if fs::read(&rules).is_ok() {
            return Ok(()); // Root reads everything.
        }
        journal.pending.lock().unwrap().rescan = true;
        let error = journal.changes(None).unwrap_err();
        assert!(format!("{error}").contains(".ignore"), "{error}");
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o600))?;
        assert_eq!(journal.changes(None)?.files.len(), 2);
        Ok(())
    }

    #[test]
    fn exports_only_documents_and_ignore_rules_inside_the_root() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir(path.join(".obsidian")).unwrap();
        fs::write(path.join(".obsidian/private.md"), "text").unwrap();
        fs::write(path.join(".gitignore"), "text").unwrap();
        fs::write(path.join(".env"), "text").unwrap();
        fs::write(path.join("note.md"), "text").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("note.md", path.join("link.md")).unwrap();
            std::os::unix::fs::symlink(".", path.join("link")).unwrap();
        }
        let journal = Journal::new(path.to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        assert_eq!(first.files.len(), 2);
        for invalid in [
            ".obsidian/private.md",
            ".env",
            "../note.md",
            "link.md",
            "link/note.md",
            "/note.md",
            "./note.md",
            "dir//note.md",
        ] {
            assert!(
                journal.fetch(invalid, &revision_of(b"text")).is_err(),
                "{invalid}"
            );
        }
    }
}
