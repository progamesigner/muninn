//! Volatile Vault change log. An expired cursor requires a new manifest.
use crate::storage::content_version;
use anyhow::{Result, ensure};
use notify::event::{AccessKind, AccessMode};
use notify::{Config, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read};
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
    /// Returns whether the event added work that a subscriber has not been woken for.
    fn record(&mut self, event: notify::Result<notify::Event>) -> bool {
        if self.rescan {
            return false;
        }
        match event {
            Ok(event) if !event.need_rescan() && !event.paths.is_empty() => {
                match event.kind {
                    EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                    EventKind::Access(_) => return false,
                    _ => {}
                }
                let before = self.paths.len();
                self.paths.extend(event.paths);
                self.rescan = self.paths.len() > LIMIT;
                self.rescan || self.paths.len() > before
            }
            _ => {
                self.rescan = true;
                true
            }
        }
    }
}

struct State {
    cursor: Cursor,
    manifest: BTreeMap<String, Entry>,
    log: VecDeque<String>,
    last_scan: Option<Instant>,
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

pub struct Journal {
    root: PathBuf,
    pending: Arc<Mutex<Pending>>,
    state: Mutex<State>,
    pub wake: tokio::sync::watch::Sender<()>,
    _watcher: RecommendedWatcher,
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
                // Reads, including our own audits and fetches, must not wake subscribers.
                if queue.lock().unwrap().record(event) {
                    notify.send_replace(());
                }
            },
            Config::default()
                .with_follow_symlinks(false)
                .with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE),
        )?;
        // Register before the first scan so edits made during it are replayed next.
        watcher.watch(&root, RecursiveMode::Recursive)?;
        let mut epoch = [0; 16];
        getrandom::fill(&mut epoch).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Self {
            root,
            pending,
            state: Mutex::new(State {
                cursor: Cursor {
                    epoch: format!("{:032x}", u128::from_be_bytes(epoch)),
                    sequence: 0,
                },
                manifest: BTreeMap::new(),
                log: VecDeque::new(),
                last_scan: None,
            }),
            wake,
            _watcher: watcher,
        })
    }

    pub fn epoch(&self) -> String {
        self.state.lock().unwrap().cursor.epoch.clone()
    }

    pub fn changes(&self, after: Option<Cursor>) -> Result<Delta> {
        let mut state = self.state.lock().unwrap();
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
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
            if let Err(error) = self.refresh(&mut state, &path) {
                self.pending.lock().unwrap().rescan = true;
                return Err(error);
            }
        }
        if scan {
            state.last_scan = Some(Instant::now());
        }
        Ok(state.delta(after))
    }

    fn refresh(&self, state: &mut State, path: &Path) -> Result<()> {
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
            Err(e) => return Err(e.into()),
        };
        if exists {
            for item in ignore::WalkBuilder::new(path)
                .standard_filters(false)
                .follow_links(false)
                .filter_entry(|e| !excluded(e.file_name().to_str().unwrap_or("")))
                .build()
            {
                let item = item?;
                if !item.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let Some(key) = relative(&self.root, item.path()).filter(|s| supported(s)) else {
                    continue;
                };
                let mut file = open(&self.root, &key)?;
                let modified = file.metadata()?.modified()?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                let entry = Entry {
                    path: key.clone(),
                    revision: Some(revision_of(&bytes)),
                    modified: Some(modified),
                };
                removed.remove(&key);
                state.update(key, Some(entry));
            }
        }
        for key in removed {
            state.update(key, None);
        }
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
            // Repair a missed notification before the consumer retries this revision.
            let mut pending = self.pending.lock().unwrap();
            if !pending.rescan {
                // A later event for a queued path is deduplicated, so wake for it here.
                if pending.paths.insert(self.root.join(path)) {
                    self.wake.send_replace(());
                }
                pending.rescan = pending.paths.len() > LIMIT;
            }
            read?;
            anyhow::bail!("file revision changed");
        }
        Ok(bytes)
    }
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
    fn record_wakes_once_per_new_path_or_rescan() {
        use notify::event::{CreateKind, Flag};
        let path = PathBuf::from("/vault/a.md");
        let event = |kind| Ok(notify::Event::new(kind).add_path(path.clone()));
        let mut pending = Pending::default();
        assert!(!pending.record(event(EventKind::Access(AccessKind::Open(AccessMode::Any)))));
        assert!(!pending.record(event(EventKind::Access(AccessKind::Close(
            AccessMode::Read
        )))));
        assert!(pending.paths.is_empty());
        assert!(pending.record(event(EventKind::Create(CreateKind::File))));
        assert!(!pending.record(event(EventKind::Access(AccessKind::Close(
            AccessMode::Write
        )))));
        assert!(!pending.record(event(EventKind::Access(AccessKind::Open(AccessMode::Any)))));
        let rescan = Ok(notify::Event::new(EventKind::Other).set_flag(Flag::Rescan));
        assert!(pending.record(rescan));
        assert!(pending.rescan);
        assert!(!pending.record(event(EventKind::Create(CreateKind::File))));
        let mut fresh = Pending::default();
        assert!(fresh.record(event(EventKind::Access(AccessKind::Close(
            AccessMode::Write
        )))));
        let mut full = Pending::default();
        for i in 0..LIMIT {
            full.paths.insert(PathBuf::from(format!("/vault/{i}.md")));
        }
        assert!(full.record(event(EventKind::Create(CreateKind::File))));
        assert!(full.rescan);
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
    fn stale_fetch_requeues_the_path_even_if_the_event_was_lost() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("lost.md"), "v1").unwrap();
        let mut journal = Journal::new(root.path().to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        journal._watcher.unwatch(root.path()).unwrap();
        fs::write(root.path().join("lost.md"), "v2").unwrap();
        assert!(journal.fetch("lost.md", &revision_of(b"v1")).is_err());
        let updated = journal.changes(Some(first.cursor)).unwrap();
        assert_eq!(updated.files[0].revision, Some(revision_of(b"v2")));
    }

    #[test]
    fn overflow_recovers_changes_even_when_paths_are_lost() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = Journal::new(root.path().to_owned()).unwrap();
        let first = journal.changes(None).unwrap();
        journal._watcher.unwatch(root.path()).unwrap();
        fs::write(root.path().join("lost.md"), "recovered").unwrap();
        journal.pending.lock().unwrap().record(Ok(
            notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
        let updated = journal.changes(Some(first.cursor)).unwrap();
        assert_eq!(updated.files[0].path, "lost.md");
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
