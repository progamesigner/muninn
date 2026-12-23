//! Rebuildable note identity map. Keys are vault-relative, with the real channel directory.
use crate::MuninnError;
use camino::{Utf8Path, Utf8PathBuf};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

pub(crate) fn link_id(target: &str) -> Option<&str> {
    let stem = target.strip_suffix(".md").unwrap_or(target);
    let (_, id) = stem.rsplit_once('.')?;
    valid_id(id).then_some(id)
}

/// The ID in a link that [`crate::path::PathResolver::mask_links`] hid.
pub(crate) fn masked_id(target: &str) -> Option<&str> {
    let id = target
        .strip_suffix(".md")
        .unwrap_or(target)
        .strip_prefix(MASK)?;
    valid_id(id).then_some(id)
}

/// No note can have this stored name: a managed name ends in `.<id>`.
pub(crate) const MASK: &str = "unavailable:";

fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| ALPHABET.contains(&b))
}

pub(crate) fn split(name: &str) -> Option<(&str, &str)> {
    let (stem, id) = name.strip_suffix(".md")?.rsplit_once('.')?;
    (!stem.is_empty() && valid_id(id)).then_some((stem, id))
}

pub(crate) fn generate() -> Result<String, MuninnError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| MuninnError::Io {
        kind: std::io::ErrorKind::Other,
        context: "generating note ID",
    })?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[(b & 31) as usize] as char)
        .collect())
}

#[derive(Debug, Default)]
pub(crate) struct Catalog {
    pub revision: [u8; 32],
    paths: HashMap<Utf8PathBuf, String>,
    ids: HashMap<String, Utf8PathBuf>,
    duplicate_ids: HashSet<String>,
    duplicate_paths: HashSet<Utf8PathBuf>,
}

#[cfg(test)]
thread_local! {
    /// Full catalog scans on this thread; each one walks every managed note.
    pub(crate) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Fail scans on this thread, as when a sync client removes a folder during one.
    pub(crate) static FAIL_SCANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Catalog {
    pub fn scan(root: &std::path::Path, agents: &Utf8Path) -> Result<Self, MuninnError> {
        #[cfg(test)]
        SCANS.set(SCANS.get() + 1);
        #[cfg(test)]
        if FAIL_SCANS.get() {
            return Err(MuninnError::Io {
                kind: std::io::ErrorKind::NotFound,
                context: "scanning note IDs",
            });
        }
        let mut result = Self::default();
        let start = root.join(agents);
        if !start
            .try_exists()
            .map_err(|e| MuninnError::io("checking agents directory", &e))?
        {
            return Ok(result);
        }
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for entry in ignore::WalkBuilder::new(&start)
            .sort_by_file_name(|a, b| a.cmp(b))
            .standard_filters(false)
            .follow_links(false)
            .build()
        {
            let entry = entry.map_err(|_| MuninnError::Io {
                kind: std::io::ErrorKind::Other,
                context: "scanning note IDs",
            })?;
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Some(path) = Utf8Path::from_path(entry.path()) else {
                continue;
            };
            let Some((stem, id)) = path.file_name().and_then(split) else {
                continue;
            };
            let key = path.as_std_path().strip_prefix(root).unwrap();
            // A replica may mount the same note IDs under a different absolute root.
            hash.update(key.as_os_str().as_encoded_bytes());
            hash.update([0]);
            let key = Utf8Path::from_path(key)
                .unwrap()
                .with_file_name(format!("{stem}.md"));
            if result.ids.insert(id.into(), key.clone()).is_some() {
                result.duplicate_ids.insert(id.into());
            }
            if result.paths.insert(key.clone(), id.into()).is_some() {
                result.duplicate_paths.insert(key);
            }
        }
        result.revision = hash.finalize().into();
        Ok(result)
    }

    pub fn contains_id(&self, id: &str) -> bool {
        self.ids.contains_key(id)
    }

    pub fn path(&self, id: &str) -> Option<&Utf8Path> {
        let key = self.ids.get(id)?;
        (!self.duplicate_ids.contains(id) && !self.duplicate_paths.contains(key)).then_some(key)
    }

    pub fn effective_paths(&self) -> HashMap<String, Utf8PathBuf> {
        self.ids
            .iter()
            .filter(|(id, path)| {
                !self.duplicate_ids.contains(id.as_str())
                    && !self.duplicate_paths.contains(path.as_path())
            })
            .map(|(id, path)| (id.clone(), path.clone()))
            .collect()
    }

    fn resolve_id(&self, key: &Utf8Path) -> Result<Cow<'_, str>, MuninnError> {
        if self.duplicate_paths.contains(key) {
            return Err(MuninnError::DuplicateVirtualPath);
        }
        if let Some(id) = self.paths.get(key) {
            if self.duplicate_ids.contains(id) {
                return Err(MuninnError::DuplicateNoteId);
            }
            return Ok(Cow::Borrowed(id));
        }
        let mut id = generate()?;
        while self.ids.contains_key(&id) {
            id = generate()?;
        }
        Ok(Cow::Owned(id))
    }

    #[cfg(feature = "distributed")]
    pub fn resolve_read_only(&self, key: &Utf8Path) -> Result<Utf8PathBuf, MuninnError> {
        // Optional reads need a physical path even on a miss, but never reserve its ID.
        let id = self.resolve_id(key)?;
        Ok(key.with_extension(format!("{id}.md")))
    }

    pub fn resolve(&mut self, key: &Utf8Path) -> Result<Utf8PathBuf, MuninnError> {
        let id = self.resolve_id(key)?;
        let path = key.with_extension(format!("{id}.md"));
        if let Cow::Owned(id) = id {
            self.paths.insert(key.to_owned(), id.clone());
            self.ids.insert(id, key.to_owned());
        }
        Ok(path)
    }

    pub fn duplicate_ids(&self) -> impl Iterator<Item = &str> {
        self.duplicate_ids.iter().map(String::as_str)
    }

    /// Hide the copy at `dest` when `src` and `dest` are the only two files with one ID.
    pub fn resume_move(&mut self, src: &Utf8Path, dest: &Utf8Path) -> bool {
        let Some(id) = self.paths.get(src).cloned() else {
            return false;
        };
        if src == dest
            || self.paths.get(dest) != Some(&id)
            || self.duplicate_paths.contains(src)
            || self.duplicate_paths.contains(dest)
            || self.paths.values().filter(|other| **other == id).count() != 2
        {
            return false;
        }
        self.paths.remove(dest);
        self.duplicate_ids.remove(&id);
        self.ids.insert(id, src.to_owned());
        true
    }

    pub fn move_to(&mut self, src: &Utf8Path, dest: &Utf8Path) {
        let id = self.paths[src].clone();
        self.paths.insert(dest.to_owned(), id);
    }
}

#[derive(Debug, Default)]
pub(crate) struct CatalogDiff {
    pub added: HashSet<String>,
    pub changed_or_removed: HashSet<String>,
}

impl CatalogDiff {
    pub(crate) fn between(
        old: &HashMap<String, Utf8PathBuf>,
        new: &HashMap<String, Utf8PathBuf>,
    ) -> Self {
        let mut diff = Self::default();
        for (id, old_path) in old {
            if new.get(id) != Some(old_path) {
                diff.changed_or_removed.insert(id.clone());
            }
        }
        for id in new.keys() {
            if !old.contains_key(id) {
                diff.added.insert(id.clone());
            }
        }
        diff
    }

    pub(crate) fn affects(&self, referenced_ids: Option<&[String]>) -> bool {
        match referenced_ids {
            Some(ids) => ids
                .iter()
                .any(|id| self.changed_or_removed.contains(id) || self.added.contains(id)),
            // Persisted entries without recorded IDs rescan only when an existing ID moved or vanished.
            None => !self.changed_or_removed.is_empty(),
        }
    }
}

#[test]
fn snapshot_catalog_revision_survives_relocation() {
    let dir = tempfile::tempdir().unwrap();
    let revision = |replica: &str| {
        let root = dir.path().join(replica);
        std::fs::create_dir_all(root.join("Agents")).unwrap();
        std::fs::write(root.join("Agents/note.0123456789abcdef.md"), "same").unwrap();
        Catalog::scan(&root, Utf8Path::new("Agents"))
            .unwrap()
            .revision
    };
    assert_eq!(revision("publisher"), revision("reader"));
}
