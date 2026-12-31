//! The on-disk storage layer: atomic writes, search/replace edits, deletes,
//! directory walking with visibility filters, listing, and opaque pagination.
//!
//! All full-file writes use the temp-file + fsync + rename pattern for crash
//! safety. All cooperating writers use bounded process-local and cross-process
//! stripe locks, keyed by the actual vault-relative path.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use camino::{Utf8Component, Utf8Path};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sha2::{Digest, Sha256};

use crate::error::MuninnError;
use crate::path::{PathResolver, PhysicalPath, VirtualPath};
use crate::policy::Region;

/// Content identity for an exact on-disk snapshot, before any read transforms.
/// Identical bytes intentionally share a version; this is not a revision counter.
pub fn content_version(content: &[u8]) -> String {
    let hex: String = Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// A conditional write has exactly one precondition; there is no overwrite mode.
pub enum ExpectedState<'a> {
    Absent,
    Version(&'a str),
}

/// An opaque pagination cursor — a base64-encoded byte offset into the
/// deterministic listing order.
pub struct Cursor;

impl Cursor {
    pub fn encode(offset: u64) -> String {
        BASE64.encode(offset.to_string().as_bytes())
    }

    pub fn decode(cursor: &str) -> Result<u64, MuninnError> {
        let bytes = BASE64
            .decode(cursor)
            .map_err(|_| MuninnError::InvalidArgument {
                message: "cursor is not valid".to_string(),
            })?;
        let text = std::str::from_utf8(&bytes).map_err(|_| MuninnError::InvalidArgument {
            message: "cursor is not valid".to_string(),
        })?;
        text.parse::<u64>()
            .map_err(|_| MuninnError::InvalidArgument {
                message: "cursor is not valid".to_string(),
            })
    }
}

/// One visible note in a [`LinkIndex`]: its clean, vault-root-relative path with
/// the `.md` extension stripped, and the region it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkEntry {
    /// Clean path, extension stripped (e.g. `Agents/topics/rust`, `Actions/release`).
    pub clean_path: String,
    /// Whether the note is in the caller's own scope, a channel, or the shared region.
    pub region: Region,
}

/// An index of the caller's visible notes, keyed by clean basename (final path
/// segment with the `.md` extension stripped), for resolving `[[wikilink]]`
/// targets the way Obsidian does. Only notes that pass own-scope filtering and
/// the visibility filters appear here.
#[derive(Debug, Default)]
pub struct LinkIndex {
    by_basename: std::collections::BTreeMap<String, Vec<LinkEntry>>,
}

impl LinkIndex {
    /// Record one visible note from its clean vault-root-relative virtual path.
    pub(crate) fn insert(&mut self, clean_vpath: &str, region: Region) {
        let clean_path = clean_vpath
            .strip_suffix(".md")
            .unwrap_or(clean_vpath)
            .to_string();
        let basename = clean_path
            .rsplit_once('/')
            .map(|(_, name)| name)
            .unwrap_or(&clean_path)
            .to_string();
        self.by_basename
            .entry(basename)
            .or_default()
            .push(LinkEntry { clean_path, region });
    }

    /// Sort each basename's entries by clean path for deterministic resolution
    /// and rendering, regardless of filesystem walk order.
    pub(crate) fn sort(&mut self) {
        for entries in self.by_basename.values_mut() {
            entries.sort_by(|a, b| a.clean_path.cmp(&b.clean_path));
        }
    }

    /// Whether a note at `clean_path` (extension stripped) is indexed.
    pub(crate) fn contains(&self, clean_path: &str) -> bool {
        let basename = clean_path
            .rsplit_once('/')
            .map(|(_, name)| name)
            .unwrap_or(clean_path);
        self.entries_for_basename(basename)
            .iter()
            .any(|e| e.clean_path == clean_path)
    }

    /// Drop the note at `clean_vpath` (extension stripped internally, mirroring
    /// [`LinkIndex::insert`]). A no-op when the path is not indexed.
    pub(crate) fn remove(&mut self, clean_vpath: &str) {
        let clean_path = clean_vpath.strip_suffix(".md").unwrap_or(clean_vpath);
        let basename = clean_path
            .rsplit_once('/')
            .map(|(_, name)| name)
            .unwrap_or(clean_path);
        if let Some(entries) = self.by_basename.get_mut(basename) {
            entries.retain(|e| e.clean_path != clean_path);
        }
        if self
            .by_basename
            .get(basename)
            .is_some_and(|entries| entries.is_empty())
        {
            self.by_basename.remove(basename);
        }
    }

    /// All visible notes sharing `basename` (its final segment), in deterministic
    /// order.
    pub fn entries_for_basename(&self, basename: &str) -> &[LinkEntry] {
        self.by_basename
            .get(basename)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Every indexed entry, across all basenames.
    pub fn all_entries(&self) -> impl Iterator<Item = &LinkEntry> {
        self.by_basename.values().flatten()
    }
}

/// Compile an include-hidden glob list into a single `Gitignore` matcher, rooted
/// at the vault root. Each pattern is a gitignore-style glob; an entry that
/// matches a path (or, via `matched_path_or_any_parents`, one of its ancestors)
/// exempts that path from hidden-segment filtering. An empty list yields a
/// matcher that matches nothing.
pub(crate) fn compile_include_globs(
    root: &Path,
    patterns: &[String],
) -> Result<Gitignore, ignore::Error> {
    let mut builder = GitignoreBuilder::new(root);
    for pattern in patterns {
        builder.add_line(None, pattern)?;
    }
    builder.build()
}

/// The on-disk storage layer.
#[derive(Clone)]
pub struct Storage {
    resolver: PathResolver,
    honor_ignore_files: bool,
    include_hidden: bool,
    /// Glob matcher whose matches (path or any parent) exempt a dot-path from
    /// hidden filtering. Matches nothing when no patterns are configured.
    include_hidden_globs: Gitignore,
    /// The glob patterns as configured. Retained because the recall index
    /// fingerprint hashes the visibility settings that shape what gets ingested,
    /// and a compiled `Gitignore` cannot be read back.
    include_hidden_glob_patterns: Vec<String>,
    /// Remove parent folders a delete leaves empty. On by default.
    prune_empty_dirs: bool,
    locks: Arc<crate::write_locks::WriteLocks>,
}

/// Files a rename writes and syncs together, and so the most it keeps open.
const SYNC_GROUP: usize = 512;

/// Ask the kernel to start writing a file out. Only a hint: the later sync waits and reports.
fn start_writeback(file: &std::fs::File) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the call reads no memory, and `file` keeps the descriptor open.
        unsafe { libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}

/// Run `f` for every item on a few threads and keep the order of the results.
pub(crate) fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    if items.len() < 2 {
        return items.iter().map(f).collect();
    }
    let (f, chunk) = (&f, items.len().div_ceil(threads));
    std::thread::scope(|s| {
        let workers: Vec<_> = items
            .chunks(chunk)
            .map(|part| s.spawn(move || part.iter().map(f).collect::<Vec<_>>()))
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("worker panicked"))
            .collect()
    })
}

#[cfg(test)]
thread_local! {
    /// Disk steps left before a rename panics, as if the process died there.
    pub(crate) static STEPS_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    static SYNCED_DIRS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn disk_step() {
    if let Some(left) = STEPS_LEFT.get() {
        assert!(left > 0, "killed");
        STEPS_LEFT.set(Some(left - 1));
    }
}

/// Without this a power cut can undo a rename or removal in `dir`. The change is already in place,
/// so a failure is only logged: an error would make the caller repeat it.
fn sync_dir(dir: &Path) {
    #[cfg(test)]
    SYNCED_DIRS.with_borrow_mut(|dirs| dirs.push(dir.to_path_buf()));
    #[cfg(unix)]
    if let Err(error) = std::fs::File::open(dir).and_then(|dir| dir.sync_all())
        // Some network filesystems cannot sync a folder.
        && !matches!(
            error.kind(),
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
        )
    {
        tracing::warn!(dir = %dir.display(), %error, "could not sync a folder after changing it");
    }
    #[cfg(not(unix))]
    let _ = dir;
}

impl Storage {
    pub(crate) fn scan_snapshot(&self) -> Result<Self, MuninnError> {
        let mut copy = self.clone();
        copy.resolver.snapshot()?;
        Ok(copy)
    }

    pub(crate) fn snapshot(&mut self, read: bool) -> Result<std::fs::File, MuninnError> {
        #[cfg(feature = "distributed")]
        if !read && self.resolver.is_read_view() {
            return Err(MuninnError::Io {
                kind: std::io::ErrorKind::ReadOnlyFilesystem,
                context: "writing a search snapshot",
            });
        }
        let lock = self.locks.catalog_lock(read)?;
        self.resolver.snapshot()?;
        #[cfg(feature = "distributed")]
        self.duplicate_ids();
        Ok(lock)
    }

    /// The IDs that files share in this snapshot; also updates the gauge on Vault.
    pub(crate) fn duplicate_ids(&self) -> Vec<String> {
        let ids = self.resolver.duplicate_ids();
        #[cfg(feature = "distributed")]
        if !self.resolver.is_read_view() {
            crate::distributed::metrics::DUPLICATE_IDS
                .store(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        ids
    }

    pub(crate) fn locks(&self) -> &crate::write_locks::WriteLocks {
        &self.locks
    }

    pub(crate) fn note_id<'a>(&self, p: &'a PhysicalPath) -> Option<&'a str> {
        if !p
            .as_path()
            .starts_with(self.resolver.vault_root().join(self.resolver.agents_dir()))
        {
            return None;
        }
        let (_, id) = crate::notes::split(p.as_path().file_name()?.to_str()?)?;
        Some(id)
    }

    pub(crate) fn version(&self, p: &PhysicalPath, bytes: &[u8]) -> String {
        match self.note_id(p) {
            Some(id) => content_version(&[id.as_bytes(), bytes].concat()),
            None => content_version(bytes),
        }
    }

    pub fn new(
        resolver: PathResolver,
        honor_ignore_files: bool,
        include_hidden: bool,
        include_hidden_globs: &[String],
        locks: Arc<crate::write_locks::WriteLocks>,
    ) -> Storage {
        // Patterns are validated at config-load time; if compilation somehow
        // fails here, fall back to an empty matcher (no exemptions) rather than
        // panicking inside the storage layer.
        let include_hidden_glob_patterns = include_hidden_globs.to_vec();
        let include_hidden_globs =
            compile_include_globs(resolver.vault_root(), include_hidden_globs)
                .unwrap_or_else(|_| Gitignore::empty());
        Storage {
            resolver,
            honor_ignore_files,
            include_hidden,
            include_hidden_globs,
            include_hidden_glob_patterns,
            prune_empty_dirs: true,
            locks,
        }
    }

    /// Set whether [`Storage::prune_empty_parents`] removes emptied folders.
    pub fn with_prune_empty_dirs(mut self, prune: bool) -> Storage {
        self.prune_empty_dirs = prune;
        self
    }

    pub fn resolver(&self) -> &PathResolver {
        &self.resolver
    }

    /// Whether ignore files are honoured when listing.
    pub fn honor_ignore_files(&self) -> bool {
        self.honor_ignore_files
    }

    /// Whether hidden (dot) paths are visible.
    pub fn include_hidden(&self) -> bool {
        self.include_hidden
    }

    /// The configured hidden-exemption glob patterns, as written.
    pub fn include_hidden_glob_patterns(&self) -> &[String] {
        &self.include_hidden_glob_patterns
    }

    /// Read a note with the links hidden that not all of its readers may follow. Writes put the
    /// stored targets back, so text from here can be edited and saved.
    pub fn read(&self, physical: &PhysicalPath) -> Result<String, MuninnError> {
        let stored = self.read_stored(physical)?;
        self.resolver.mask_links(physical, stored)
    }

    /// Read a file's UTF-8 contents exactly as stored. Never show this to a caller.
    pub(crate) fn read_stored(&self, physical: &PhysicalPath) -> Result<String, MuninnError> {
        match std::fs::read(physical.as_path()) {
            Ok(bytes) => String::from_utf8(bytes).map_err(|_| MuninnError::Io {
                kind: std::io::ErrorKind::InvalidData,
                context: "reading note (not valid UTF-8)",
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MuninnError::NotFound {
                virtual_path: self.display_path(physical),
            }),
            Err(e) => Err(MuninnError::io("reading note", &e)),
        }
    }

    /// The bytes to store at `physical` for `content`, or an error if it adds a link that not
    /// every reader may follow. `source` is the note's file, which a rename has yet to move.
    pub(crate) fn unmask(
        &self,
        physical: &PhysicalPath,
        source: &PhysicalPath,
        content: &str,
    ) -> Result<String, MuninnError> {
        self.resolver.unmask_links(physical, content, || {
            self.resolver
                .same_audience(physical, source)
                .then(|| self.read_stored(source).ok())?
        })
    }

    /// Atomically compare and replace a note across Storage instances and
    /// processes sharing this vault. The filesystem must support advisory locks.
    /// External editors must cooperate with this lock to serialize their writes.
    pub fn write_conditional(
        &self,
        physical: &PhysicalPath,
        content: &str,
        expected: ExpectedState<'_>,
    ) -> Result<usize, MuninnError> {
        self.modify_conditional(physical, expected, |_| Ok(content.to_string()))
            .map(|(written, _)| written)
    }

    /// Atomically check `expected` under the stripe OS advisory lock, run `f`
    /// with the current UTF-8 content (or `None` when absent), and persist the
    /// result. Returns `(bytes_written, new_version)`.
    pub fn modify_conditional(
        &self,
        physical: &PhysicalPath,
        expected: ExpectedState<'_>,
        f: impl FnOnce(Option<String>) -> Result<String, MuninnError>,
    ) -> Result<(usize, String), MuninnError> {
        self.with_target_lock(physical.as_path(), || {
            let target = physical.as_path();
            let current = match std::fs::read(target) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(MuninnError::io("reading brief for comparison", &e)),
            };
            let matches = match (expected, current.as_deref()) {
                (ExpectedState::Absent, None) => true,
                (ExpectedState::Version(version), Some(bytes)) => {
                    self.version(physical, bytes) == version
                }
                _ => false,
            };
            if !matches {
                return Err(MuninnError::Conflict);
            }
            let current_text = match current {
                Some(bytes) => Some(String::from_utf8(bytes).map_err(|_| MuninnError::Io {
                    kind: std::io::ErrorKind::InvalidData,
                    context: "reading note (not valid UTF-8)",
                })?),
                None => None,
            };
            let current_text = current_text
                .map(|text| self.resolver.mask_links(physical, text))
                .transpose()?;
            let next = self.unmask(physical, physical, &f(current_text)?)?;
            let version = self.version(physical, next.as_bytes());
            let written = self.write_atomic_locked(physical, &next)?;
            Ok((written, version))
        })
    }

    /// Atomically write the full contents of a file: temp file in the same
    /// directory, fsync, then rename over the target. Returns the byte count.
    pub fn write_atomic(
        &self,
        physical: &PhysicalPath,
        content: &str,
    ) -> Result<usize, MuninnError> {
        self.with_target_lock(physical.as_path(), || {
            self.write_atomic_locked(physical, content)
        })
    }

    /// Read the current contents (treating a missing file as absent), hand them
    /// to `f` to compute the new contents, and persist atomically — all under the
    /// stripe lock so concurrent callers serialise. An `Err` from `f` aborts
    /// with the file unchanged. Used by the diary append, the verbatim append,
    /// and the frontmatter property merge.
    pub fn read_modify_write(
        &self,
        physical: &PhysicalPath,
        f: impl FnOnce(Option<String>) -> Result<String, MuninnError>,
    ) -> Result<usize, MuninnError> {
        self.with_target_lock(physical.as_path(), || {
            let current = match std::fs::read_to_string(physical.as_path()) {
                Ok(s) => Some(s),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(MuninnError::io("reading note", &e)),
            };
            let current = current
                .map(|text| self.resolver.mask_links(physical, text))
                .transpose()?;
            let next = f(current)?;
            self.write_atomic_locked(physical, &next)
        })
    }

    /// Atomically write several files, paying one fsync wait instead of one per
    /// file: every temp file is written and fsynced in parallel before any target
    /// is replaced, then each is renamed over its target in the given order, with
    /// `on_persist(i)` after each. A failure before the renames changes no target.
    pub fn write_atomic_many(
        &self,
        files: &[(&PhysicalPath, &str)],
        on_persist: impl FnMut(usize),
    ) -> Result<(), MuninnError> {
        self.write_atomic_many_with(files, &std::fs::File::sync_all, on_persist)
    }

    fn write_atomic_many_with(
        &self,
        files: &[(&PhysicalPath, &str)],
        sync: &(dyn Fn(&std::fs::File) -> std::io::Result<()> + Sync),
        on_persist: impl FnMut(usize),
    ) -> Result<(), MuninnError> {
        let targets: Vec<_> = files.iter().map(|(p, _)| p.as_path()).collect();
        let _guard = self.lock_paths(&targets)?;
        self.write_atomic_many_locked(files, None, sync, || Ok(()), on_persist)
    }

    fn write_atomic_many_locked(
        &self,
        files: &[(&PhysicalPath, &str)],
        moved_from: Option<&PhysicalPath>,
        sync: &(dyn Fn(&std::fs::File) -> std::io::Result<()> + Sync),
        before_persist: impl FnOnce() -> Result<(), MuninnError>,
        mut on_persist: impl FnMut(usize),
    ) -> Result<(), MuninnError> {
        let write = |(physical, content): &(&PhysicalPath, &str)| {
            // The first file of a rename is the moved note, whose stored text is still at the source.
            let source = moved_from
                .filter(|_| *physical == files[0].0)
                .unwrap_or(physical);
            let content = self.unmask(physical, source, content)?;
            let mut temp = self.open_temp_for(physical, source, &|_| {})?;
            temp.write_all(content.as_bytes())
                .map_err(|e| MuninnError::io("writing temp file", &e))?;
            start_writeback(temp.as_file());
            Ok::<_, MuninnError>(temp)
        };
        let sync = |temp: &tempfile::NamedTempFile| {
            sync(temp.as_file()).map_err(|e| MuninnError::io("syncing temp file", &e))
        };
        // Dropping the prepared temps on any error removes them all.
        let mut temps = Vec::with_capacity(files.len());
        for group in files.chunks(SYNC_GROUP) {
            // Written before the first sync, the files share a few journal commits.
            let written = in_parallel(group, 16, write)
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;
            in_parallel(&written, 16, sync)
                .into_iter()
                .collect::<Result<(), _>>()?;
            temps.extend(written.into_iter().map(|temp| temp.into_temp_path()));
        }
        before_persist()?;
        for (i, ((physical, _), temp)) in files.iter().zip(temps).enumerate() {
            #[cfg(test)]
            disk_step();
            temp.persist(physical.as_path())
                .map_err(|e| MuninnError::io("renaming temp file", &e.error))?;
            on_persist(i);
        }
        let folders: BTreeSet<_> = files.iter().map(|(p, _)| p.as_path().parent()).collect();
        folders.into_iter().flatten().for_each(sync_dir);
        Ok(())
    }

    fn write_atomic_locked(
        &self,
        physical: &PhysicalPath,
        content: &str,
    ) -> Result<usize, MuninnError> {
        let content = self.unmask(physical, physical, content)?;
        let mut temp = self.open_temp_for(physical, physical, &|_| {})?;
        temp.write_all(content.as_bytes())
            .map_err(|e| MuninnError::io("writing temp file", &e))?;
        temp.as_file()
            .sync_all()
            .map_err(|e| MuninnError::io("syncing temp file", &e))?;
        temp.persist(physical.as_path())
            .map_err(|e| MuninnError::io("renaming temp file", &e.error))?;
        physical.as_path().parent().into_iter().for_each(sync_dir);
        Ok(content.len())
    }

    /// Replace the unique occurrence of `search` with `replace`, persisting
    /// atomically. The search string must occur exactly once.
    pub fn edit_search_replace(
        &self,
        physical: &PhysicalPath,
        search: &str,
        replace: &str,
    ) -> Result<usize, MuninnError> {
        self.with_target_lock(physical.as_path(), || {
            let current = self.read(physical)?;
            let count = current.matches(search).count();
            match count {
                0 => Err(MuninnError::EditSearchNotFound),
                1 => {
                    let updated = current.replacen(search, replace, 1);
                    self.write_atomic_locked(physical, &updated)?;
                    Ok(search.len())
                }
                n => Err(MuninnError::EditSearchAmbiguous { count: n }),
            }
        })
    }

    /// Rewrite a note under its target lock: `edit` maps the current content to
    /// the new content, which is then written atomically.
    pub fn edit_with<F>(&self, physical: &PhysicalPath, edit: F) -> Result<(), MuninnError>
    where
        F: FnOnce(&str) -> Result<String, MuninnError>,
    {
        self.with_target_lock(physical.as_path(), || {
            let current = self.read(physical)?;
            let updated = edit(&current)?;
            self.write_atomic_locked(physical, &updated).map(|_| ())
        })
    }

    /// Delete a single file. Never removes directories; callers prune emptied
    /// parents separately with [`Storage::prune_empty_parents`].
    pub fn delete(&self, physical: &PhysicalPath) -> Result<(), MuninnError> {
        self.with_target_lock(physical.as_path(), || {
            match std::fs::remove_file(physical.as_path()) {
                Ok(()) => {
                    physical.as_path().parent().into_iter().for_each(sync_dir);
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MuninnError::NotFound {
                    virtual_path: self.display_path(physical),
                }),
                Err(e) => Err(MuninnError::io("deleting note", &e)),
            }
        })
    }

    /// Remove the parents of a deleted file that are now empty, deepest first,
    /// stopping at the first non-empty directory or prune boundary. Returns the
    /// removed directories. Errors end the walk and never propagate.
    pub fn prune_empty_parents(
        &self,
        physical: &PhysicalPath,
        rendered_scope: &str,
    ) -> Vec<PathBuf> {
        let mut removed = Vec::new();
        if !self.prune_empty_dirs {
            return removed;
        }
        let mut dir = physical.as_path().parent();
        while let Some(d) = dir {
            if self.resolver.is_prune_boundary(d, rendered_scope) {
                break;
            }
            // Non-recursive: fails on any remaining entry, so content is never lost.
            if let Err(e) = std::fs::remove_dir(d) {
                tracing::debug!(error = %e, "stopped pruning empty folders");
                break;
            }
            removed.push(d.to_path_buf());
            dir = d.parent();
        }
        removed
    }

    /// Create the parent directories and a temp file beside the target. A
    /// concurrent prune can remove a freshly created parent before the temp file
    /// exists, so a missing parent is recreated a bounded number of times.
    /// The temp file gets the mode of `source`, or the umask's when that is absent.
    /// `before_temp` runs before each temp-file attempt (a test seam).
    fn open_temp_for(
        &self,
        physical: &PhysicalPath,
        source: &PhysicalPath,
        before_temp: &dyn Fn(u32),
    ) -> Result<tempfile::NamedTempFile, MuninnError> {
        const ATTEMPTS: u32 = 3;
        let parent = physical.as_path().parent().ok_or(MuninnError::Io {
            kind: std::io::ErrorKind::InvalidInput,
            context: "resolving parent directory",
        })?;
        let mut attempt = 0;
        loop {
            self.mkdirs_for(physical)?;
            before_temp(attempt);
            let mut builder = tempfile::Builder::new();
            #[cfg(unix)]
            let kept = match std::fs::metadata(source.as_path()) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                kept => Some(kept.map_err(|e| MuninnError::io("reading file mode", &e))?),
            };
            #[cfg(unix)]
            if kept.is_none() {
                builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
            }
            match builder.tempfile_in(parent) {
                Ok(temp) => {
                    #[cfg(unix)]
                    if let Some(kept) = kept {
                        temp.as_file()
                            .set_permissions(kept.permissions())
                            .map_err(|e| MuninnError::io("setting file mode", &e))?;
                    }
                    return Ok(temp);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && attempt + 1 < ATTEMPTS => {
                    attempt += 1;
                }
                Err(e) => return Err(MuninnError::io("creating temp file", &e)),
            }
        }
    }

    /// Create any missing parent directories for a write target.
    pub fn mkdirs_for(&self, physical: &PhysicalPath) -> Result<(), MuninnError> {
        if let Some(parent) = physical.as_path().parent() {
            let missing = parent.ancestors().take_while(|dir| !dir.exists()).count();
            std::fs::create_dir_all(parent)
                .map_err(|e| MuninnError::io("creating parent directories", &e))?;
            parent.ancestors().skip(1).take(missing).for_each(sync_dir);
        }
        Ok(())
    }

    /// Whether a resolved physical path is visible (not hidden, not ignored)
    /// under the active filters. Direct read/write/edit/delete call this to
    /// reject excluded paths with `path_not_permitted` before any IO.
    pub fn is_visible(&self, physical: &PhysicalPath) -> bool {
        let root = self.resolver.vault_root();
        let Ok(rel_std) = physical.as_path().strip_prefix(root) else {
            return false;
        };
        let Some(rel) = Utf8Path::from_path(rel_std) else {
            return false;
        };

        if !self.include_hidden && self.is_hidden(rel) {
            return false;
        }
        if self.honor_ignore_files && self.is_ignored(rel) {
            return false;
        }
        true
    }

    /// List the caller's own-scope files inside the agents folder as clean
    /// virtual paths.
    pub fn list_inside_agents_folder(
        &self,
        rendered_scope: &str,
    ) -> Result<Vec<VirtualPath>, MuninnError> {
        if rendered_scope.is_empty() || rendered_scope.contains(['/', '\\']) {
            return Ok(Vec::new());
        }
        let agents_root = self.agents_root().join(format!("@{rendered_scope}"));
        if agents_root.is_symlink() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for (physical, _rel) in self.walk_files(&agents_root) {
            if let Some(clean) = self.resolver.strip_suffix(&physical, rendered_scope) {
                out.push(clean);
            }
        }
        Ok(out)
    }

    /// List files outside the agents folder (but inside the vault root) as clean
    /// virtual paths.
    pub fn list_outside_agents_folder(&self) -> Result<Vec<VirtualPath>, MuninnError> {
        if self.resolver.agents_dir().as_str().is_empty() {
            // The agents folder is the vault root; there is no outside region.
            return Ok(Vec::new());
        }
        let root = self.resolver.vault_root().to_path_buf();
        let agents_dir = self.resolver.agents_dir().to_owned();
        let mut out = Vec::new();
        for (_physical, rel) in self.walk_files(&root) {
            if rel.starts_with(&agents_dir) {
                continue;
            }
            // Reject case variants of the managed path on case-insensitive filesystems.
            if self.resolver.channels().region_of(&rel).is_some() {
                continue;
            }
            out.push(VirtualPath::new(rel.as_str())?);
        }
        Ok(out)
    }

    /// List the files of one configured channel as clean virtual paths.
    pub fn list_channel(
        &self,
        id: crate::channels::ChannelId,
    ) -> Result<Vec<VirtualPath>, MuninnError> {
        let dir = self
            .resolver
            .vault_root()
            .join(self.resolver.channels().path(id).as_str());
        let mut out = Vec::new();
        for (_physical, rel) in self.walk_files(&dir) {
            // Re-classify by name: a walk never follows links, but this keeps the
            // listing honest if a channel folder is nested inside another's name.
            if self.resolver.channels().region_of(&rel) != Some(Region::Channel(id)) {
                continue;
            }
            if let Some(path) = self.resolver.channel_path(&rel) {
                out.push(VirtualPath::new(&path)?);
            }
        }
        Ok(out)
    }

    /// The files of one region as clean virtual paths, for a caller scoped to
    /// `rendered_scope`.
    fn list_region(
        &self,
        rendered_scope: &str,
        region: Region,
    ) -> Result<Vec<VirtualPath>, MuninnError> {
        match region {
            Region::InsideAgentsFolder => self.list_inside_agents_folder(rendered_scope),
            Region::OutsideAgentsFolder => self.list_outside_agents_folder(),
            Region::Channel(id) => self.list_channel(id),
            Region::UnconfiguredChannel => Ok(Vec::new()),
        }
    }

    /// All virtual paths visible to a scope across the supplied regions,
    /// deduplicated and deterministically ordered.
    pub fn list_visible(
        &self,
        rendered_scope: &str,
        regions: &[Region],
    ) -> Result<Vec<VirtualPath>, MuninnError> {
        let mut set: BTreeSet<String> = BTreeSet::new();
        for region in regions {
            let paths = self.list_region(rendered_scope, *region)?;
            for p in paths {
                set.insert(p.as_str().to_string());
            }
        }
        set.into_iter()
            .map(|s| VirtualPath::new(&s))
            .collect::<Result<Vec<_>, _>>()
    }

    /// Build a [`LinkIndex`] of the caller's visible notes across `regions`, for
    /// wikilink resolution. Reuses the same own-scope filtering and visibility
    /// rules as listing, so an excluded (hidden/ignored) or other-scope note is
    /// never a resolution candidate.
    pub fn build_link_index(
        &self,
        rendered_scope: &str,
        regions: &[Region],
    ) -> Result<LinkIndex, MuninnError> {
        let mut index = LinkIndex::default();
        for region in regions {
            let paths = self.list_region(rendered_scope, *region)?;
            for p in paths {
                index.insert(p.as_str(), *region);
            }
        }
        index.sort();
        Ok(index)
    }

    /// The rendered-scope directory names directly under the agents folder (e.g.
    /// `jarvis.tony`). Each names one per-scope region; used by the recall engine
    /// to enumerate every scope for its eager startup build. Returns an empty list
    /// when the agents folder is the vault root (single-tenant: there are no
    /// per-scope directories).
    pub fn list_scope_dirs(&self) -> Vec<String> {
        if self.resolver.agents_dir().as_str().is_empty() {
            return Vec::new();
        }
        let agents_root = self.agents_root();
        let Ok(entries) = std::fs::read_dir(&agents_root) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(name) = entry.file_name().to_str()
                && let Some(scope) = name.strip_prefix('@')
                && self.resolver.scheme().decode_scope(scope).is_some()
            {
                out.push(scope.to_string());
            }
        }
        out.sort();
        out
    }

    // --- internals ---

    fn agents_root(&self) -> PathBuf {
        let dir = self.resolver.agents_dir();
        if dir.as_str().is_empty() {
            self.resolver.vault_root().to_path_buf()
        } else {
            self.resolver.vault_root().join(dir.as_str())
        }
    }

    /// Walk a start directory, applying ignore-file filtering (via the `ignore`
    /// crate) and hidden filtering (by hand, so the agents folder is exempt even
    /// when it begins with `.`). Returns `(physical, rel_to_root)` for each file.
    fn walk_files(&self, start: &Path) -> Vec<(PathBuf, camino::Utf8PathBuf)> {
        if !start.exists() {
            return Vec::new();
        }
        let root = self.resolver.vault_root().to_path_buf();
        let mut builder = WalkBuilder::new(start);
        builder
            .hidden(false) // hidden filtering done by hand (agents-folder exemption)
            .parents(self.honor_ignore_files)
            .git_global(self.honor_ignore_files)
            .git_ignore(self.honor_ignore_files)
            .git_exclude(self.honor_ignore_files)
            .ignore(self.honor_ignore_files)
            .require_git(false)
            .follow_links(false);
        if self.honor_ignore_files {
            builder.add_custom_ignore_filename(".obsidianignore");
        }

        let mut out = Vec::new();
        for entry in builder.build().flatten() {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            let Ok(rel_std) = path.strip_prefix(&root) else {
                continue;
            };
            let Some(rel) = Utf8Path::from_path(rel_std) else {
                continue;
            };
            if !self.include_hidden && self.is_hidden(rel) {
                continue;
            }
            out.push((path.to_path_buf(), rel.to_owned()));
        }
        out
    }

    /// A path is hidden if any segment begins with `.`, except segments that are
    /// part of the agents-folder prefix (so a `.agents` folder stays visible) or
    /// paths exempted by the include-hidden glob list.
    fn is_hidden(&self, rel: &Utf8Path) -> bool {
        let agents = self.resolver.agents_dir();
        let to_check: &Utf8Path = if !agents.as_str().is_empty() && rel.starts_with(agents) {
            rel.strip_prefix(agents).unwrap_or(rel)
        } else {
            rel
        };
        let dotted = to_check
            .components()
            .any(|c| matches!(c, Utf8Component::Normal(s) if s.starts_with('.')));
        if !dotted {
            return false;
        }
        // Dot-prefixed, so hidden by default — unless an include-hidden glob
        // matches the path or one of its parents (whole-subtree exemption).
        !self.is_hidden_exempt(rel)
    }

    /// Whether an include-hidden glob matches `rel` (relative to the vault root)
    /// or any of its parent directories, un-hiding it and its whole subtree.
    fn is_hidden_exempt(&self, rel: &Utf8Path) -> bool {
        let abs = self.resolver.vault_root().join(rel.as_str());
        self.include_hidden_globs
            .matched_path_or_any_parents(&abs, false)
            .is_ignore()
    }

    /// Whether the walker would skip `rel` (relative to the vault root). Each ignore file applies
    /// below its own folder, the nearest one wins, and an ignored folder hides all it holds.
    fn is_ignored(&self, rel: &Utf8Path) -> bool {
        let root = self.resolver.vault_root();
        let target = root.join(rel);
        let paths: Vec<_> = target.ancestors().take_while(|p| *p != root).collect();
        // The walker tries every file of one kind before the next kind.
        let rules = [".obsidianignore", ".ignore", ".gitignore"].map(|name| {
            let load = |path: &&Path| Gitignore::new(path.with_file_name(name)).0;
            paths.iter().map(load).collect::<Vec<_>>()
        });
        (0..paths.len()).rev().any(|i| {
            let nearest = |kind: &Vec<Gitignore>| {
                let mut matches = kind[i..].iter().map(|r| r.matched(paths[i], i > 0));
                matches.find(|m| !m.is_none()).map(|m| m.is_ignore())
            };
            rules.iter().find_map(nearest).unwrap_or(false)
        })
    }

    fn lock_paths(
        &self,
        paths: &[&Path],
    ) -> Result<crate::write_locks::WriteGuard<'_>, MuninnError> {
        let relative: Result<Vec<_>, _> = paths
            .iter()
            .map(|path| {
                let target = match (path.parent(), path.file_name()) {
                    (Some(parent), Some(name)) => {
                        crate::config::resolve_existing_prefix(parent).join(name)
                    }
                    _ => path.to_path_buf(),
                };
                target
                    .strip_prefix(self.resolver.vault_root())
                    .ok()
                    .and_then(|p| p.to_str())
                    .map(|p| {
                        if cfg!(windows) {
                            p.replace('\\', "/")
                        } else {
                            p.to_string()
                        }
                    })
                    .ok_or_else(|| MuninnError::Config {
                        message: "write target must be a UTF-8 path within the vault".into(),
                    })
            })
            .collect();
        let relative = relative?;
        self.locks.acquire(relative.iter().map(String::as_str))
    }

    fn with_target_lock<R>(
        &self,
        target: &Path,
        f: impl FnOnce() -> Result<R, MuninnError>,
    ) -> Result<R, MuninnError> {
        let _guard = self.lock_paths(&[target])?;
        f()
    }

    /// Validate every snapshot under one ordered lock set before applying the move. A managed note
    /// moves in one atomic step before any rewrite, because two files with its ID would lock it.
    /// Links follow the ID, so referrers stay readable until they are rewritten.
    pub fn rename_many(
        &self,
        source: &PhysicalPath,
        source_content: &str,
        files: &[(&PhysicalPath, &str, Option<&str>)],
        on_persist: impl FnMut(usize),
    ) -> Result<(), MuninnError> {
        let sync = &std::fs::File::sync_all;
        self.rename_many_with(source, source_content, files, sync, on_persist)
    }

    fn rename_many_with(
        &self,
        source: &PhysicalPath,
        source_content: &str,
        files: &[(&PhysicalPath, &str, Option<&str>)],
        sync: &(dyn Fn(&std::fs::File) -> std::io::Result<()> + Sync),
        on_persist: impl FnMut(usize),
    ) -> Result<(), MuninnError> {
        let mut paths = vec![source.as_path()];
        paths.extend(files.iter().map(|(p, _, _)| p.as_path()));
        let _guard = self.lock_paths(&paths)?;
        let check_unchanged = || {
            if self.read(source)? != source_content {
                return Err(MuninnError::Conflict);
            }
            for (path, _, expected) in files {
                match (expected, self.read(path)) {
                    (None, Err(MuninnError::NotFound { .. })) => {}
                    (Some(expected), Ok(actual)) if *expected == actual => {}
                    (None, Ok(_)) => {
                        return Err(MuninnError::DestinationExists {
                            virtual_path: self.display_path(path),
                        });
                    }
                    (_, Err(e)) if !matches!(e, MuninnError::NotFound { .. }) => return Err(e),
                    _ => return Err(MuninnError::Conflict),
                }
            }
            Ok(())
        };
        check_unchanged()?;
        let writes: Vec<_> = files.iter().map(|(p, c, _)| (*p, *c)).collect();
        let same_note = self.note_id(source).is_some()
            && files
                .first()
                .is_some_and(|(dest, _, _)| self.note_id(dest) == self.note_id(source));
        let mut moved = false;
        self.write_atomic_many_locked(
            &writes,
            Some(source),
            sync,
            || {
                // An editor that ignores the locks may have saved during the syncs.
                check_unchanged()?;
                if !same_note {
                    return Ok(());
                }
                #[cfg(test)]
                disk_step();
                match std::fs::rename(source.as_path(), files[0].0.as_path()) {
                    Ok(()) => moved = true,
                    // Another mount cannot move atomically: write the copy, then remove the source.
                    Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
                    Err(e) => return Err(MuninnError::io("moving note", &e)),
                }
                Ok(())
            },
            on_persist,
        )?;
        if !moved {
            #[cfg(test)]
            disk_step();
            std::fs::remove_file(source.as_path())
                .map_err(|e| MuninnError::io("deleting renamed source", &e))?;
        }
        source.as_path().parent().into_iter().for_each(sync_dir);
        Ok(())
    }

    fn display_path(&self, physical: &PhysicalPath) -> String {
        if physical
            .as_path()
            .starts_with(self.resolver.vault_root().join(self.resolver.agents_dir()))
        {
            return "<note>".into();
        }
        physical
            .as_path()
            .strip_prefix(self.resolver.vault_root())
            .ok()
            .and_then(Utf8Path::from_path)
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "<note>".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::Scheme;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use camino::Utf8PathBuf;

    fn storage(tmp: &TempDir, agents: &str, scheme: &str, honor: bool, hidden: bool) -> Storage {
        storage_with_globs(tmp, agents, scheme, honor, hidden, &[])
    }

    fn storage_with_globs(
        tmp: &TempDir,
        agents: &str,
        scheme: &str,
        honor: bool,
        hidden: bool,
        include_hidden_globs: &[String],
    ) -> Storage {
        let resolver = PathResolver::new(
            tmp.path().canonicalize().unwrap(),
            Utf8PathBuf::from(agents),
            Scheme::parse(scheme).unwrap(),
        );
        {
            let locks = std::sync::Arc::new(
                crate::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, honor, hidden, include_hidden_globs, locks)
        }
    }

    fn vp(s: &str) -> VirtualPath {
        VirtualPath::new(s).unwrap()
    }

    #[cfg(feature = "distributed")]
    #[test]
    fn generation_reuses_catalog_while_live_storage_refreshes() {
        let tmp = TempDir::new().unwrap();
        let mut live = storage(&tmp, "Agents", "", true, false);
        let existing = tmp.child("Agents/@s/old.1111111111111111.md");
        existing.write_str("old").unwrap();
        let mut generation = live.clone();
        generation.resolver = generation.resolver.into_read_view().unwrap();
        let revision = generation.resolver.catalog_revision().unwrap();
        tmp.child("Agents/@s/new.0123456789abcdef.md")
            .write_str("new")
            .unwrap();

        drop(generation.snapshot(true).unwrap());
        let scan = generation.scan_snapshot().unwrap();
        assert_eq!(generation.resolver.catalog_revision(), Some(revision));
        assert_eq!(scan.resolver.catalog_revision(), Some(revision));
        drop(live.snapshot(true).unwrap());
        assert_ne!(live.resolver.catalog_revision(), Some(revision));
        assert_eq!(
            live.resolver.link_path("s", "0123456789abcdef").as_deref(),
            Some("Agents/@/new.md")
        );
        assert!(generation.snapshot(false).is_err());
        assert_eq!(
            scan.resolver
                .resolve("s", &vp("Agents/@/old.md"))
                .unwrap()
                .as_path(),
            existing.path().canonicalize().unwrap()
        );
    }

    #[cfg(feature = "distributed")]
    #[test]
    fn missing_reads_do_not_reserve_note_ids() {
        let tmp = TempDir::new().unwrap();
        let mut scan = storage(&tmp, "Agents", "", true, false);
        scan.resolver = scan.resolver.into_read_view().unwrap();
        for i in 0..64 {
            let path = scan
                .resolver
                .resolve("s", &vp(&format!("Agents/@/{i}.md")))
                .unwrap();
            let (_, id) =
                crate::notes::split(path.as_path().file_name().unwrap().to_str().unwrap()).unwrap();
            assert_eq!(scan.resolver.link_path("s", id), None);
        }
    }

    #[test]
    fn write_atomic_many_syncs_files_in_parallel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        const FILES: usize = 8;
        const SYNC: Duration = Duration::from_millis(200);
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let targets: Vec<PhysicalPath> = (0..FILES)
            .map(|i| s.resolver().resolve("", &vp(&format!("n{i}.md"))).unwrap())
            .collect();
        let contents: Vec<String> = (0..FILES).map(|i| format!("note {i}")).collect();
        let files: Vec<(&PhysicalPath, &str)> = targets
            .iter()
            .zip(&contents)
            .map(|(p, c)| (p, c.as_str()))
            .collect();

        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let slow_sync = |_: &std::fs::File| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(SYNC);
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        };
        let mut persisted = Vec::new();
        s.write_atomic_many_with(&files, &slow_sync, |i| persisted.push(i))
            .unwrap();

        assert!(peak.load(Ordering::SeqCst) > 1, "syncs never overlapped");
        assert_eq!(persisted, (0..FILES).collect::<Vec<_>>());
        for (p, c) in &files {
            assert_eq!(std::fs::read_to_string(p.as_path()).unwrap(), *c);
        }
    }

    /// Syncs are only cheap together, and no file may move while another could still be lost.
    #[test]
    fn write_atomic_many_writes_then_syncs_then_moves() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const FILES: usize = SYNC_GROUP + 8;
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let targets: Vec<PhysicalPath> = (0..FILES)
            .map(|i| s.resolver().resolve("", &vp(&format!("n{i}.md"))).unwrap())
            .collect();
        let files: Vec<(&PhysicalPath, &str)> = targets.iter().map(|p| (p, "new")).collect();

        let (synced, written_first) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let sync = |_: &std::fs::File| {
            if synced.fetch_add(1, Ordering::SeqCst) == 0 {
                let entries = std::fs::read_dir(tmp.path()).unwrap().flatten();
                let whole = entries.filter(|e| e.metadata().is_ok_and(|m| m.len() == 3));
                written_first.store(whole.count(), Ordering::SeqCst);
            }
            Ok(())
        };
        let mut moved = 0;
        s.write_atomic_many_with(&files, &sync, |_| {
            assert_eq!(
                synced.load(Ordering::SeqCst),
                FILES,
                "moved before the last sync"
            );
            moved += 1;
        })
        .unwrap();
        assert_eq!(moved, FILES);
        assert_eq!(written_first.load(Ordering::SeqCst), SYNC_GROUP);
    }

    #[test]
    fn write_atomic_many_changes_nothing_when_a_sync_fails() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let targets: Vec<PhysicalPath> = (0..4)
            .map(|i| {
                let p = s.resolver().resolve("", &vp(&format!("n{i}.md"))).unwrap();
                s.write_atomic(&p, "old").unwrap();
                p
            })
            .collect();
        let files: Vec<(&PhysicalPath, &str)> = targets.iter().map(|p| (p, "new")).collect();

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let failing_sync = |_: &std::fs::File| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
                Err(std::io::Error::other("disk full"))
            } else {
                Ok(())
            }
        };
        let mut persisted = 0;
        assert!(
            s.write_atomic_many_with(&files, &failing_sync, |_| persisted += 1)
                .is_err()
        );

        assert_eq!(persisted, 0);
        for p in &targets {
            assert_eq!(std::fs::read_to_string(p.as_path()).unwrap(), "old");
        }
        // Every temp file of the failed batch is removed.
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            targets.len()
        );
    }

    /// Obsidian Sync ignores the locks and may save a note while a rename syncs.
    #[test]
    fn a_rename_refuses_files_that_changed_while_it_synced() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        const LINKS: usize = SYNC_GROUP + 1;
        let (old, new) = (vp("Agents/@/old.md"), vp("Agents/@/new.md"));
        let link = |i: usize| format!("n{i}.{:016}.md", i + 2);
        for edited in [
            "old.0000000000000001.md",
            &link(0),
            "new.0000000000000001.md",
        ] {
            let tmp = TempDir::new().unwrap();
            let dir = tmp.child("Agents/@s");
            dir.child("old.0000000000000001.md")
                .write_str("old")
                .unwrap();
            for i in 0..LINKS {
                dir.child(link(i)).write_str("link").unwrap();
            }
            let mut s = storage(&tmp, "Agents", "", true, false);
            s.resolver.snapshot().unwrap();
            let source = s.resolver().resolve("s", &old).unwrap();
            s.resolver().prepare_move("s", &old, &new).unwrap();
            let dest = s.resolver().resolve("s", &new).unwrap();
            let links: Vec<_> = (0..LINKS)
                .map(|i| {
                    s.resolver()
                        .resolve("s", &vp(&format!("Agents/@/n{i}.md")))
                        .unwrap()
                })
                .collect();
            let mut files = vec![(&dest, "moved", None)];
            files.extend(links.iter().map(|p| (p, "relinked", Some("link"))));

            let synced = AtomicUsize::new(0);
            let sync = |_: &std::fs::File| {
                if synced.fetch_add(1, Ordering::SeqCst) == LINKS {
                    std::fs::write(dir.path().join(edited), "edited outside")?;
                }
                Ok(())
            };
            let result = s.rename_many_with(&source, "old", &files, &sync, |_| {});

            let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).ok();
            assert_eq!(
                read(edited).as_deref(),
                Some("edited outside"),
                "{result:?}"
            );
            assert!(result.is_err(), "{edited}");
            for (name, content) in [("old.0000000000000001.md", "old"), (&link(1), "link")] {
                if name != edited {
                    assert_eq!(read(name).as_deref(), Some(content), "{edited}");
                }
            }
            let temps = std::fs::read_dir(dir.path()).unwrap().flatten();
            let temps = temps.filter(|e| e.file_name().to_string_lossy().starts_with(".tmp"));
            assert_eq!(temps.count(), 0, "{edited}");
        }
    }

    #[test]
    fn cursor_round_trips() {
        for offset in [0u64, 1, 50, 12345, u64::MAX] {
            assert_eq!(Cursor::decode(&Cursor::encode(offset)).unwrap(), offset);
        }
        assert!(Cursor::decode("!!!not base64!!!").is_err());
    }

    #[test]
    fn write_then_read_round_trips() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/PERSONA.md"))
            .unwrap();
        let n = s.write_atomic(&physical, "hello").unwrap();
        assert_eq!(n, 5);
        assert_eq!(s.read(&physical).unwrap(), "hello");
    }

    #[test]
    fn read_missing_is_not_found() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/missing.md"))
            .unwrap();
        assert!(matches!(
            s.read(&physical),
            Err(MuninnError::NotFound { .. })
        ));
    }

    #[test]
    fn write_creates_parent_dirs() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/deep/nested/note.md"))
            .unwrap();
        s.write_atomic(&physical, "x").unwrap();
        assert!(physical.as_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn new_notes_follow_the_umask_and_others_keep_their_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let note = s.resolver.resolve("s", &vp("Agents/@/n.md")).unwrap();
        s.write_atomic(&note, "x").unwrap();
        tmp.child("plain").write_str("x").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(note.as_path()), mode(&tmp.path().join("plain")));
        let moved = s.resolver.resolve("s", &vp("Agents/@/x/n.md")).unwrap();
        for kept in [0o600, 0o666] {
            let kept = std::fs::Permissions::from_mode(kept);
            std::fs::set_permissions(note.as_path(), kept.clone()).unwrap();
            s.write_atomic(&note, "y").unwrap();
            assert_eq!(mode(note.as_path()) & 0o777, kept.mode());
            s.rename_many(&note, "y", &[(&moved, "y", None)], |_| {})
                .unwrap();
            assert_eq!(mode(moved.as_path()) & 0o777, kept.mode());
            s.delete(&moved).unwrap();
            s.write_atomic(&note, "x").unwrap();
        }
        // A mode that cannot be read is not a new note's: here a parent of the source is a file.
        let odd = s.resolver.resolve("s", &vp("plain/n.md")).unwrap();
        assert!(s.open_temp_for(&note, &odd, &|_| {}).is_err());
    }

    /// The note is already in place, and an error would make the caller append it again.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_sync_does_not_fail_the_write() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let note = s.resolver.resolve("s", &vp("x/n.md")).unwrap();
        s.write_atomic(&note, "x").unwrap();
        let allow = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(tmp.path().join("x"), mode).unwrap();
        };
        allow(0o300);
        let written = s.write_atomic(&note, "xy");
        allow(0o700);
        assert_eq!(written.unwrap(), 2);
    }

    /// A rename or removal can be lost in a power cut until its folder is synced.
    #[test]
    fn changes_sync_the_folders_they_touch() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let root = tmp.path().canonicalize().unwrap();
        let synced = |f: &dyn Fn()| {
            SYNCED_DIRS.take();
            f();
            let dirs = SYNCED_DIRS.take();
            let relative = dirs.iter().map(|d| d.strip_prefix(&root).unwrap());
            relative
                .map(|d| d.to_str().unwrap().to_owned())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let set = |dirs: &[&str]| dirs.iter().map(|d| d.to_string()).collect();
        let a = s.resolver.resolve("s", &vp("x/y/a.md")).unwrap();
        let b = s.resolver.resolve("s", &vp("z/b.md")).unwrap();
        let write = || assert_eq!(s.write_atomic(&a, "x").unwrap(), 1);
        assert_eq!(synced(&write), set(&["", "x", "x/y"]));
        assert_eq!(synced(&write), set(&["x/y"]));
        let rename = || s.rename_many(&a, "x", &[(&b, "x", None)], |_| {}).unwrap();
        assert_eq!(synced(&rename), set(&["", "x/y", "z"]));
        assert_eq!(synced(&|| s.delete(&b).unwrap()), set(&["z"]));
    }

    #[test]
    fn edit_unique_succeeds_missing_and_ambiguous_fail() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/n.md"))
            .unwrap();

        s.write_atomic(&physical, "alpha beta gamma").unwrap();
        s.edit_search_replace(&physical, "beta", "BETA").unwrap();
        assert_eq!(s.read(&physical).unwrap(), "alpha BETA gamma");

        assert!(matches!(
            s.edit_search_replace(&physical, "zeta", "z"),
            Err(MuninnError::EditSearchNotFound)
        ));

        s.write_atomic(&physical, "dup dup").unwrap();
        assert!(matches!(
            s.edit_search_replace(&physical, "dup", "x"),
            Err(MuninnError::EditSearchAmbiguous { count: 2 })
        ));
    }

    #[test]
    fn delete_removes_file_and_missing_is_not_found() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/d.md"))
            .unwrap();
        s.write_atomic(&physical, "x").unwrap();
        s.delete(&physical).unwrap();
        assert!(!physical.as_path().exists());
        assert!(matches!(
            s.delete(&physical),
            Err(MuninnError::NotFound { .. })
        ));
    }

    fn write_note(s: &Storage, scope: &str, path: &str) -> PhysicalPath {
        let physical = s.resolver.resolve(scope, &vp(path)).unwrap();
        s.write_atomic(&physical, "x").unwrap();
        physical
    }

    #[test]
    fn prune_removes_emptied_parents_up_to_scope_root() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let note = write_note(&s, "jarvis.tony", "Agents/@/projects/old/notes.md");
        s.delete(&note).unwrap();
        let removed = s.prune_empty_parents(&note, "jarvis.tony");
        let root = s.resolver.vault_root().to_path_buf();
        assert_eq!(
            removed,
            vec![
                root.join("Agents/@jarvis.tony/projects/old"),
                root.join("Agents/@jarvis.tony/projects"),
            ]
        );
        assert!(root.join("Agents/@jarvis.tony").is_dir());
    }

    #[test]
    fn prune_stops_at_non_empty_ancestor() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let note = write_note(&s, "jarvis.tony", "Agents/@/projects/old/notes.md");
        write_note(&s, "jarvis.tony", "Agents/@/projects/todo.md");
        s.delete(&note).unwrap();
        let removed = s.prune_empty_parents(&note, "jarvis.tony");
        let root = s.resolver.vault_root().to_path_buf();
        assert_eq!(removed, vec![root.join("Agents/@jarvis.tony/projects/old")]);
    }

    #[test]
    fn prune_keeps_folder_with_hidden_leftover() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let note = write_note(&s, "jarvis.tony", "Agents/@/projects/notes.md");
        let dir = note.as_path().parent().unwrap().to_path_buf();
        std::fs::write(dir.join(".DS_Store"), b"").unwrap();
        s.delete(&note).unwrap();
        assert!(s.prune_empty_parents(&note, "jarvis.tony").is_empty());
        assert!(dir.is_dir());
    }

    #[test]
    fn prune_never_removes_vault_root() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "", "", true, false);
        let note = write_note(&s, "", "topics/rust.md");
        s.delete(&note).unwrap();
        let removed = s.prune_empty_parents(&note, "");
        let root = s.resolver.vault_root().to_path_buf();
        assert_eq!(removed, vec![root.join("topics")]);
        assert!(root.is_dir());
    }

    #[test]
    fn prune_disabled_keeps_folders() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false).with_prune_empty_dirs(false);
        let note = write_note(&s, "jarvis.tony", "Agents/@/projects/notes.md");
        s.delete(&note).unwrap();
        assert!(s.prune_empty_parents(&note, "jarvis.tony").is_empty());
        assert!(note.as_path().parent().unwrap().is_dir());
    }

    #[test]
    fn temp_file_recreates_parent_removed_concurrently() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/projects/new.md"))
            .unwrap();
        let parent = physical.as_path().parent().unwrap().to_path_buf();
        let temp = s
            .open_temp_for(&physical, &physical, &|attempt| {
                if attempt == 0 {
                    std::fs::remove_dir(&parent).unwrap();
                }
            })
            .unwrap();
        assert!(temp.path().starts_with(&parent));
    }

    #[test]
    fn temp_file_gives_up_after_bounded_attempts() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        let physical = s
            .resolver
            .resolve("jarvis.tony", &vp("Agents/@/projects/new.md"))
            .unwrap();
        let parent = physical.as_path().parent().unwrap().to_path_buf();
        let err = s
            .open_temp_for(&physical, &physical, &|_| {
                std::fs::remove_dir(&parent).unwrap()
            })
            .unwrap_err();
        assert!(matches!(
            err,
            MuninnError::Io {
                kind: std::io::ErrorKind::NotFound,
                ..
            }
        ));
    }

    #[test]
    fn listing_shows_only_own_scope() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        for (scope, name) in [
            ("jarvis.tony", "Agents/@/notes.md"),
            ("jarvis.sam", "Agents/@/notes.md"),
            ("friday.tony", "Agents/@/notes.md"),
        ] {
            let p = s.resolver.resolve(scope, &vp(name)).unwrap();
            s.write_atomic(&p, "x").unwrap();
        }
        let listed = s.list_inside_agents_folder("jarvis.tony").unwrap();
        let strs: Vec<_> = listed.iter().map(|p| p.as_str().to_string()).collect();
        assert_eq!(strs, vec!["Agents/@/notes.md"]);
    }

    #[test]
    fn hidden_files_excluded_but_agents_dot_dir_visible() {
        let tmp = TempDir::new().unwrap();
        // agents folder begins with '.': must stay visible.
        let s = storage(&tmp, ".agents", "", true, false);
        let visible = s.resolver.resolve("s", &vp(".agents/@/notes.md")).unwrap();
        let hidden = s.resolver.resolve("s", &vp(".agents/@/.tmp.md")).unwrap();
        s.write_atomic(&visible, "x").unwrap();
        s.write_atomic(&hidden, "x").unwrap();

        let listed = s.list_inside_agents_folder("s").unwrap();
        let strs: Vec<_> = listed.iter().map(|p| p.as_str().to_string()).collect();
        assert!(strs.contains(&".agents/@/notes.md".to_string()));
        assert!(!strs.iter().any(|s| s.contains(".tmp.md")));

        assert!(s.is_visible(&visible));
        assert!(!s.is_visible(&hidden));
    }

    #[test]
    fn gitignore_excludes_matched_files() {
        let tmp = TempDir::new().unwrap();
        tmp.child(".gitignore").write_str("*.wip.*.md\n").unwrap();
        let s = storage(&tmp, "Agents", "", true, false);

        let kept = s.resolver.resolve("s", &vp("Agents/@/keep.md")).unwrap();
        let ignored = s
            .resolver
            .resolve("s", &vp("Agents/@/draft.wip.md"))
            .unwrap();
        s.write_atomic(&kept, "x").unwrap();
        s.write_atomic(&ignored, "x").unwrap();

        let listed = s.list_inside_agents_folder("s").unwrap();
        let strs: Vec<_> = listed.iter().map(|p| p.as_str().to_string()).collect();
        assert!(strs.contains(&"Agents/@/keep.md".to_string()));
        assert!(!strs.iter().any(|s| s.contains("draft.wip.md")));
        assert!(!s.is_visible(&ignored));
        assert!(s.is_visible(&kept));
    }

    /// All virtual paths visible across both regions, as strings.
    fn visible_strs(s: &Storage) -> Vec<String> {
        s.list_visible(
            "s",
            &[Region::InsideAgentsFolder, Region::OutsideAgentsFolder],
        )
        .unwrap()
        .iter()
        .map(|p| p.as_str().to_string())
        .collect()
    }

    /// A `.ignore`-matched file is excluded from listings AND rejected by the
    /// direct-access check — the visible set and the addressable set agree.
    #[test]
    fn dot_ignore_file_excludes_consistently() {
        let tmp = TempDir::new().unwrap();
        tmp.child("Agents/@s/scratch/.ignore")
            .write_str("*.md\n")
            .unwrap();
        let s = storage(&tmp, "Agents", "", true, false);

        let ignored = s
            .resolver
            .resolve("s", &vp("Agents/@/scratch/wip.md"))
            .unwrap();
        let kept = s.resolver.resolve("s", &vp("Agents/@/keep.md")).unwrap();
        s.write_atomic(&ignored, "x").unwrap();
        s.write_atomic(&kept, "x").unwrap();

        let listed = visible_strs(&s);
        assert!(!listed.iter().any(|p| p.contains("scratch/wip.md")));
        assert!(listed.contains(&"Agents/@/keep.md".to_string()));
        assert!(!s.is_visible(&ignored));
        assert!(s.is_visible(&kept));
    }

    /// Disabling ignore-file enforcement turns off `.ignore` too.
    #[test]
    fn dot_ignore_disabled_when_not_honoring() {
        let tmp = TempDir::new().unwrap();
        tmp.child(".ignore").write_str("*.wip.*.md\n").unwrap();
        let s = storage(&tmp, "Agents", "", false, false);

        let was_ignored = s
            .resolver
            .resolve("s", &vp("Agents/@/draft.wip.md"))
            .unwrap();
        s.write_atomic(&was_ignored, "x").unwrap();
        assert!(s.is_visible(&was_ignored));
    }

    /// Nested ignore files compose per-directory like `git`: a rule in a
    /// subfolder applies only to that subtree, across all three ignore-file
    /// kinds, on both the listing and direct-access paths.
    #[test]
    fn nested_ignore_files_compose_per_directory() {
        for filename in [".ignore", ".gitignore", ".obsidianignore"] {
            let tmp = TempDir::new().unwrap();
            tmp.child(format!("Agents/@s/drafts/{filename}"))
                .write_str("*.tmp.*.md\n")
                .unwrap();
            let s = storage(&tmp, "Agents", "", true, false);

            let nested = s
                .resolver
                .resolve("s", &vp("Agents/@/drafts/wip.tmp.md"))
                .unwrap();
            let outside = s
                .resolver
                .resolve("s", &vp("Agents/@/keep.tmp.md"))
                .unwrap();
            s.write_atomic(&nested, "x").unwrap();
            s.write_atomic(&outside, "x").unwrap();

            let listed = visible_strs(&s);
            assert!(
                !listed.iter().any(|p| p.contains("drafts/wip.tmp.md")),
                "{filename}: nested rule should hide drafts/wip.tmp.md"
            );
            assert!(
                listed.contains(&"Agents/@/keep.tmp.md".to_string()),
                "{filename}: rule must not leak outside its subtree"
            );
            assert!(!s.is_visible(&nested), "{filename}: direct access agrees");
            assert!(s.is_visible(&outside));
        }
    }

    /// Direct access follows the walker: a pattern stays in its folder, `.obsidianignore` beats
    /// `.ignore` beats `.gitignore` at any depth, and an ignored folder hides all it holds.
    #[test]
    fn direct_access_agrees_with_listing_on_nested_ignore_files() {
        let tmp = TempDir::new().unwrap();
        for (path, rules) in [
            (".gitignore", "*.wip.*.md\n/closed/\nall/*\n"),
            (".ignore", "ig.*.md\n"),
            (".obsidianignore", "ob.*.md\n"),
            (
                "Agents/@s/a/.gitignore",
                "/top.*.md\n!keep.wip.*.md\n!ig.*.md\n",
            ),
            ("Agents/@s/a/.ignore", "sub/x.*.md\n!ob.*.md\n"),
            ("Agents/@s/closed/.gitignore", "!*.md\n"),
            ("closed/.gitignore", "!*.md\n"),
        ] {
            tmp.child(path).write_str(rules).unwrap();
        }
        let s = storage(&tmp, "Agents", "", true, false);
        for dir in ["", "a/", "a/sub/", "a/sub/sub/", "closed/", "all/"] {
            for name in ["top", "x", "ig", "ob", "keep.wip", "other.wip"] {
                for root in ["Agents/@/", ""] {
                    let path = vp(&format!("{root}{dir}{name}.md"));
                    let physical = s.resolver.resolve("s", &path).unwrap();
                    s.write_atomic(&physical, "x").unwrap();
                    let listed = visible_strs(&s).contains(&path.to_string());
                    assert_eq!(s.is_visible(&physical), listed, "{path}");
                }
            }
        }
    }

    /// An include-hidden glob un-hides a dot-directory and its whole subtree,
    /// while unrelated dot-paths stay excluded.
    #[test]
    fn include_hidden_glob_unhides_subtree() {
        let tmp = TempDir::new().unwrap();
        let s = storage_with_globs(
            &tmp,
            "Agents",
            "",
            true,
            false,
            &[".obsidian/**".to_string()],
        );

        let app = s.resolver.resolve("s", &vp(".obsidian/app.json")).unwrap();
        let plugin = s
            .resolver
            .resolve("s", &vp(".obsidian/plugins/x/data.json"))
            .unwrap();
        let other = s.resolver.resolve("s", &vp(".cache/tmp.md")).unwrap();
        s.write_atomic(&app, "x").unwrap();
        s.write_atomic(&plugin, "x").unwrap();
        s.write_atomic(&other, "x").unwrap();

        assert!(s.is_visible(&app));
        assert!(s.is_visible(&plugin));
        assert!(!s.is_visible(&other));

        let listed = visible_strs(&s);
        assert!(listed.contains(&".obsidian/app.json".to_string()));
        assert!(listed.contains(&".obsidian/plugins/x/data.json".to_string()));
        assert!(!listed.iter().any(|p| p.contains(".cache")));
    }

    /// With no globs configured, every dot-path stays excluded (today's default).
    #[test]
    fn empty_include_glob_list_excludes_all_dot_paths() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let hidden = s.resolver.resolve("s", &vp(".obsidian/app.json")).unwrap();
        s.write_atomic(&hidden, "x").unwrap();
        assert!(!s.is_visible(&hidden));
    }

    /// `include_hidden = true` makes the glob list a no-op (everything visible).
    #[test]
    fn include_hidden_true_makes_globs_a_noop() {
        let tmp = TempDir::new().unwrap();
        let s = storage_with_globs(
            &tmp,
            "Agents",
            "",
            true,
            true,
            &[".obsidian/**".to_string()],
        );
        let app = s.resolver.resolve("s", &vp(".obsidian/app.json")).unwrap();
        let other = s.resolver.resolve("s", &vp(".cache/tmp.md")).unwrap();
        s.write_atomic(&app, "x").unwrap();
        s.write_atomic(&other, "x").unwrap();
        assert!(s.is_visible(&app));
        assert!(s.is_visible(&other));
    }

    /// An exempted dot-path is still subject to ignore-file rules unless ignore
    /// enforcement is disabled.
    #[test]
    fn exempted_dot_path_still_honors_ignore_files() {
        let tmp = TempDir::new().unwrap();
        tmp.child(".gitignore")
            .write_str(".obsidian/secret.json\n")
            .unwrap();
        let globs = [".obsidian/**".to_string()];

        let s = storage_with_globs(&tmp, "Agents", "", true, false, &globs);
        let app = s.resolver.resolve("s", &vp(".obsidian/app.json")).unwrap();
        let secret = s
            .resolver
            .resolve("s", &vp(".obsidian/secret.json"))
            .unwrap();
        s.write_atomic(&app, "x").unwrap();
        s.write_atomic(&secret, "x").unwrap();
        assert!(s.is_visible(&app));
        assert!(
            !s.is_visible(&secret),
            "ignore rule applies despite exemption"
        );

        // With enforcement off, the ignored file becomes visible.
        let s2 = storage_with_globs(&tmp, "Agents", "", false, false, &globs);
        assert!(s2.is_visible(&secret));
    }

    /// The agents-folder exemption is independent of the include-hidden glob
    /// list: a `.agents` folder stays visible even with an unrelated glob set.
    #[test]
    fn agents_folder_exemption_unaffected_by_globs() {
        let tmp = TempDir::new().unwrap();
        let s = storage_with_globs(
            &tmp,
            ".agents",
            "",
            true,
            false,
            &[".obsidian/**".to_string()],
        );
        let note = s.resolver.resolve("s", &vp(".agents/@/notes.md")).unwrap();
        s.write_atomic(&note, "x").unwrap();
        assert!(s.is_visible(&note));
    }

    /// The link index contains own-scope and shared notes (keyed by clean
    /// basename) but excludes other scopes' files.
    #[test]
    fn link_index_spans_own_scope_and_shared_excludes_others() {
        let tmp = TempDir::new().unwrap();
        let s = storage(&tmp, "Agents", "<agent>.<user>", true, false);
        // Own scope, another scope, and a shared note.
        for (scope, name) in [
            ("jarvis.tony", "Agents/@/topics/rust.md"),
            ("jarvis.sam", "Agents/@/topics/rust.md"),
        ] {
            let p = s.resolver.resolve(scope, &vp(name)).unwrap();
            s.write_atomic(&p, "x").unwrap();
        }
        let shared = s.resolver.resolve("s", &vp("Actions/release.md")).unwrap();
        s.write_atomic(&shared, "x").unwrap();

        let index = s
            .build_link_index(
                "jarvis.tony",
                &[Region::InsideAgentsFolder, Region::OutsideAgentsFolder],
            )
            .unwrap();

        // Own-scope `rust` is present and tagged inside; sam's is not a candidate.
        let rust = index.entries_for_basename("rust");
        assert_eq!(rust.len(), 1, "only the caller's own rust.md is indexed");
        assert_eq!(rust[0].clean_path, "Agents/@/topics/rust");
        assert_eq!(rust[0].region, Region::InsideAgentsFolder);

        // Shared note is present and tagged outside.
        let release = index.entries_for_basename("release");
        assert_eq!(release.len(), 1);
        assert_eq!(release[0].clean_path, "Actions/release");
        assert_eq!(release[0].region, Region::OutsideAgentsFolder);
    }

    /// An ignored note is not a resolution candidate in the link index.
    #[test]
    fn link_index_excludes_ignored_notes() {
        let tmp = TempDir::new().unwrap();
        tmp.child(".gitignore").write_str("*.wip.*.md\n").unwrap();
        let s = storage(&tmp, "Agents", "", true, false);
        let kept = s.resolver.resolve("s", &vp("Agents/@/keep.md")).unwrap();
        let ignored = s
            .resolver
            .resolve("s", &vp("Agents/@/draft.wip.md"))
            .unwrap();
        s.write_atomic(&kept, "x").unwrap();
        s.write_atomic(&ignored, "x").unwrap();

        let index = s
            .build_link_index("s", &[Region::InsideAgentsFolder])
            .unwrap();
        assert_eq!(index.entries_for_basename("keep").len(), 1);
        assert!(index.entries_for_basename("draft.wip").is_empty());
    }

    /// Concurrent writes to the same diary file are serialised by the per-target
    /// lock so no append is lost or interleaved.
    #[test]
    fn concurrent_appends_are_serialised() {
        let tmp = TempDir::new().unwrap();
        let s = Arc::new(storage(&tmp, "Agents", "<agent>.<user>", true, false));
        let physical = Arc::new(
            s.resolver
                .resolve("jarvis.tony", &vp("Agents/@/diary/d.md"))
                .unwrap(),
        );

        let mut handles = Vec::new();
        for i in 0..16 {
            let s = s.clone();
            let physical = physical.clone();
            handles.push(std::thread::spawn(move || {
                s.read_modify_write(&physical, |cur| {
                    Ok(format!("{}line{i}\n", cur.unwrap_or_default()))
                })
                .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_contents = s.read(&physical).unwrap();
        assert_eq!(final_contents.lines().count(), 16);
    }
}
