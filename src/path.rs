//! Map private @ and shared channel paths to stable Markdown note IDs.

use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};

use crate::channels::ChannelSet;
use crate::error::MuninnError;
use crate::notes::Catalog;
use crate::policy::Region;
use crate::scheme::Scheme;

/// A validated, vault-root-relative virtual path with no traversal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualPath(Utf8PathBuf);

/// A resolved absolute path on the host filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalPath(std::path::PathBuf);

impl VirtualPath {
    /// Validate and normalise a client-supplied virtual path.
    ///
    /// Rejects empty input, embedded NUL bytes, absolute paths, and any `..`
    /// component. Bare `.` components are dropped. The result is always relative
    /// and traversal-free.
    pub fn new(raw: &str) -> Result<VirtualPath, MuninnError> {
        if raw.is_empty() {
            return Err(MuninnError::InvalidArgument {
                message: "path must not be empty".to_string(),
            });
        }
        if raw.contains('\0') {
            return Err(MuninnError::InvalidArgument {
                message: "path must not contain NUL bytes".to_string(),
            });
        }

        let candidate = Utf8Path::new(raw);
        if candidate.is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
            return Err(MuninnError::PathEscapesRoot {
                virtual_path: raw.to_string(),
            });
        }

        let mut normalised = Utf8PathBuf::new();
        for component in candidate.components() {
            use camino::Utf8Component::*;
            match component {
                CurDir => {}
                Normal(seg) => normalised.push(seg),
                ParentDir | RootDir | Prefix(_) => {
                    return Err(MuninnError::PathEscapesRoot {
                        virtual_path: raw.to_string(),
                    });
                }
            }
        }

        if normalised.as_str().is_empty() {
            return Err(MuninnError::InvalidArgument {
                message: "path must name a file".to_string(),
            });
        }

        Ok(VirtualPath(normalised))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn as_path(&self) -> &Utf8Path {
        &self.0
    }
}

impl std::fmt::Display for VirtualPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

impl PhysicalPath {
    pub fn as_path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn into_path_buf(self) -> std::path::PathBuf {
        self.0
    }
}

impl AsRef<std::path::Path> for PhysicalPath {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

/// Resolves virtual paths to physical paths under a fixed vault root, agents
/// folder, and scheme.
#[derive(Debug, Clone)]
pub struct PathResolver {
    /// Canonical absolute vault root.
    vault_root: std::path::PathBuf,
    /// Managed folder relative to the vault.
    agents_dir: Utf8PathBuf,
    scheme: Scheme,
    /// Shared channel paths and grants under the agents folder.
    channels: ChannelSet,
    catalog: Option<CatalogView>,
}

#[derive(Debug, Clone)]
enum CatalogView {
    Request(Arc<Mutex<Catalog>>),
    #[cfg(feature = "distributed")]
    Generation(Arc<Catalog>),
}

impl PathResolver {
    pub(crate) fn can_link(&self, from: Region, to: Region) -> bool {
        if let (Region::Channel(a), Region::Channel(b)) = (from, to) {
            return self.channels.covers(a, b);
        }
        crate::channels::may_link(from, to)
    }

    pub(crate) fn render_scope(
        &self,
        map: &std::collections::BTreeMap<String, String>,
    ) -> Result<String, crate::scheme::RenderError> {
        self.scheme.render(map)
    }

    pub(crate) fn private_dir(&self) -> Utf8PathBuf {
        self.agents_dir.join("@")
    }

    #[cfg(feature = "distributed")]
    pub(crate) fn into_read_view(mut self) -> Result<Self, MuninnError> {
        let catalog = Catalog::scan(&self.vault_root, &self.agents_dir)?;
        self.catalog = Some(CatalogView::Generation(Arc::new(catalog)));
        Ok(self)
    }

    #[cfg(feature = "distributed")]
    pub(crate) fn is_read_view(&self) -> bool {
        matches!(self.catalog, Some(CatalogView::Generation(_)))
    }

    pub(crate) fn snapshot(&mut self) -> Result<(), MuninnError> {
        #[cfg(feature = "distributed")]
        if self.is_read_view() {
            return Ok(());
        }
        let catalog = Catalog::scan(&self.vault_root, &self.agents_dir)?;
        self.catalog = Some(CatalogView::Request(Arc::new(Mutex::new(catalog))));
        Ok(())
    }

    pub(crate) fn catalog_revision(&self) -> Option<[u8; 32]> {
        match self.catalog.as_ref()? {
            CatalogView::Request(c) => Some(c.lock().unwrap().revision),
            #[cfg(feature = "distributed")]
            CatalogView::Generation(c) => Some(c.revision),
        }
    }

    pub(crate) fn catalog_paths(&self) -> Option<std::collections::HashMap<String, Utf8PathBuf>> {
        match self.catalog.as_ref()? {
            CatalogView::Request(c) => Some(c.lock().unwrap().effective_paths()),
            #[cfg(feature = "distributed")]
            CatalogView::Generation(c) => Some(c.effective_paths()),
        }
    }

    fn with_catalog<T>(
        &self,
        f: impl FnOnce(&Catalog) -> Result<T, MuninnError>,
    ) -> Result<T, MuninnError> {
        #[cfg(feature = "distributed")]
        if let Some(CatalogView::Generation(c)) = &self.catalog {
            return f(c);
        }
        self.with_mut_catalog(|c| f(c))
    }

    fn with_mut_catalog<T>(
        &self,
        f: impl FnOnce(&mut Catalog) -> Result<T, MuninnError>,
    ) -> Result<T, MuninnError> {
        match &self.catalog {
            Some(CatalogView::Request(c)) => f(&mut c.lock().unwrap()),
            #[cfg(feature = "distributed")]
            Some(CatalogView::Generation(_)) => Err(MuninnError::Io {
                kind: std::io::ErrorKind::ReadOnlyFilesystem,
                context: "writing a search snapshot",
            }),
            None => f(&mut Catalog::scan(&self.vault_root, &self.agents_dir)?),
        }
    }

    fn key(&self, scope: &str, path: &VirtualPath) -> Result<Utf8PathBuf, MuninnError> {
        let invalid = || MuninnError::PathNotPermitted {
            virtual_path: path.to_string(),
        };
        let rel = path
            .0
            .strip_prefix(&self.agents_dir)
            .map_err(|_| invalid())?;
        if rel.components().count() < 2
            || rel.extension() != Some("md")
            || rel.as_str().contains('\\')
        {
            return Err(invalid());
        }
        match self.detect_region(path) {
            Region::InsideAgentsFolder if !scope.is_empty() && !scope.contains(['/', '\\']) => {
                Ok(self
                    .agents_dir
                    .join(format!("@{scope}"))
                    .join(rel.strip_prefix("@").unwrap()))
            }
            Region::Channel(_) => Ok(path.0.clone()),
            _ => Err(invalid()),
        }
    }

    pub(crate) fn prepare_move(
        &self,
        scope: &str,
        src: &VirtualPath,
        dest: &VirtualPath,
    ) -> Result<(), MuninnError> {
        let from = self.key(scope, src)?;
        let to = self.key(scope, dest)?;
        self.with_mut_catalog(|c| {
            c.move_to(&from, &to);
            Ok(())
        })
    }

    /// Whether a killed rename left copies at both paths; `dest` is then hidden from this request.
    pub(crate) fn resume_move(&self, scope: &str, src: &VirtualPath, dest: &VirtualPath) -> bool {
        let (Ok(from), Ok(to)) = (self.key(scope, src), self.key(scope, dest)) else {
            return false;
        };
        self.with_mut_catalog(|c| Ok(c.resume_move(&from, &to)))
            .unwrap_or(false)
    }

    pub(crate) fn duplicate_ids(&self) -> Vec<String> {
        self.with_catalog(|c| Ok(c.duplicate_ids().map(str::to_owned).collect()))
            .unwrap_or_default()
    }

    pub(crate) fn channel_path(&self, rel: &Utf8Path) -> Option<String> {
        let (name, _) = crate::notes::split(rel.file_name()?)?;
        Some(rel.with_file_name(format!("{name}.md")).to_string())
    }

    /// The private folder or channel whose readers can read the managed note at `source`.
    fn audience(&self, source: &PhysicalPath) -> Option<(Utf8PathBuf, Option<Region>)> {
        let root = self.vault_root.join(&self.agents_dir);
        let rel = Utf8Path::from_path(source.as_path().strip_prefix(&root).ok()?)?;
        let first = rel.iter().next()?;
        Some(if first.starts_with('@') {
            (first.into(), None)
        } else {
            let region = self.channels.region_of(&self.agents_dir.join(rel));
            (Utf8PathBuf::new(), region)
        })
    }

    /// Whether every reader of `a` can read `b` and the other way round.
    pub(crate) fn same_audience(&self, a: &PhysicalPath, b: &PhysicalPath) -> bool {
        self.audience(a) == self.audience(b)
    }

    /// Whether a file has `id` but some reader of `source` may not read it.
    fn link_denied(&self, source: &PhysicalPath, id: &str) -> Result<bool, MuninnError> {
        let Some((owner, region)) = self.audience(source) else {
            return Ok(false);
        };
        let own = source.as_path().file_name().and_then(|n| n.to_str());
        if own
            .and_then(crate::notes::split)
            .is_some_and(|(_, own)| own == id)
        {
            return Ok(false);
        }
        let Some(dest) = self.with_catalog(|catalog| {
            Ok(catalog
                .contains_id(id)
                .then(|| catalog.path(id).map(Utf8Path::to_owned)))
        })?
        else {
            // A deleted target stays dangling even if its name is reused.
            return Ok(false);
        };
        // Two files share the ID, so nobody can say which one is meant.
        let Some(dest) = dest else {
            return Ok(true);
        };
        let target = self.channels.region_of(&dest);
        let allowed = if let Some(scope) = owner.as_str().strip_prefix('@') {
            dest.starts_with(self.agents_dir.join(&owner))
                || matches!(target, Some(Region::Channel(id)) if self
                    .scheme
                    .decode_scope(scope)
                    .is_some_and(|map| self.channels.access(&map).can_read(id)))
        } else {
            matches!((region, target), (Some(Region::Channel(a)), Some(Region::Channel(b)))
                if self.channels.covers(a, b))
        };
        Ok(!allowed)
    }

    /// Hide the name and path of every link that some reader of `source` may not follow.
    pub(crate) fn mask_links(
        &self,
        source: &PhysicalPath,
        stored: String,
    ) -> Result<String, MuninnError> {
        if self.audience(source).is_none() {
            return Ok(stored);
        }
        crate::wikilink::rewrite_links_and_code(&stored, |kind, target| {
            let Some(id) = crate::notes::link_id(target) else {
                return Ok(None);
            };
            let masked = || crate::wikilink::masked_target(kind, id);
            Ok(self.link_denied(source, id)?.then(masked))
        })
    }

    /// The bytes to store for `content`: hidden links get back the target they have in `previous`,
    /// the stored text being replaced. A link that `previous` lacks must be one every reader of
    /// `source` may follow.
    pub(crate) fn unmask_links(
        &self,
        source: &PhysicalPath,
        content: &str,
        previous: impl FnOnce() -> Option<String>,
    ) -> Result<String, MuninnError> {
        if self.audience(source).is_none() {
            return Ok(content.to_owned());
        }
        let previous = std::cell::LazyCell::new(|| {
            let mut targets = std::collections::HashMap::new();
            let _ = crate::wikilink::rewrite_links_and_code(
                &previous().unwrap_or_default(),
                |kind, t| {
                    if let Some(id) = crate::notes::link_id(t) {
                        let key = crate::wikilink::masked_target(kind, id);
                        targets.entry(key).or_insert_with(|| t.to_owned());
                    }
                    Ok(None)
                },
            );
            targets
        });
        crate::wikilink::rewrite_links_and_code(content, |kind, target| {
            let key = if crate::notes::masked_id(target).is_some() {
                target.to_owned()
            } else {
                match crate::notes::link_id(target) {
                    Some(id) if self.link_denied(source, id)? => {
                        crate::wikilink::masked_target(kind, id)
                    }
                    _ => return Ok(None),
                }
            };
            match previous.get(&key) {
                Some(stored) => Ok(Some(stored.clone())),
                None => Err(MuninnError::PathNotPermitted { virtual_path: key }),
            }
        })
    }

    pub(crate) fn link_path(&self, scope: &str, id: &str) -> Option<String> {
        let key = self
            .with_catalog(|c| Ok(c.path(id).map(Utf8Path::to_owned)))
            .ok()??;
        if let Ok(rel) = key.strip_prefix(self.agents_dir.join(format!("@{scope}"))) {
            return Some(self.private_dir().join(rel).to_string());
        }
        if let Some(Region::Channel(channel)) = self.channels.region_of(&key)
            && (scope.is_empty()
                || self
                    .channels
                    .access(&self.scheme.decode_scope(scope)?)
                    .can_read(channel))
        {
            return Some(key.to_string());
        }
        None
    }

    /// Whether a note in `from` may keep `target`, a link whose ID no file in the vault has.
    pub(crate) fn keeps_missing_link(&self, scope: &str, from: Region, target: &str) -> bool {
        let missing = crate::notes::link_id(target).is_some_and(|id| {
            self.with_catalog(|c| Ok(!c.contains_id(id)))
                .unwrap_or(false)
        });
        if !missing || target.starts_with('/') {
            return false;
        }
        let path = Utf8Path::new(target);
        if !path.starts_with(&self.agents_dir) {
            return true;
        }
        if path.starts_with(self.agents_dir.join(format!("@{scope}"))) {
            return from == Region::InsideAgentsFolder;
        }
        // Accepting a channel the caller cannot read would reveal that it exists.
        match self.channels.region_of(path) {
            Some(to @ Region::Channel(channel)) => {
                self.can_link(from, to)
                    && self
                        .scheme
                        .decode_scope(scope)
                        .is_some_and(|map| self.channels.access(&map).can_read(channel))
            }
            _ => false,
        }
    }

    pub fn new(
        vault_root: std::path::PathBuf,
        agents_dir: Utf8PathBuf,
        scheme: Scheme,
    ) -> PathResolver {
        PathResolver {
            vault_root,
            channels: ChannelSet::empty(agents_dir.clone()),
            agents_dir,
            scheme,
            catalog: None,
        }
    }

    pub fn with_channels(mut self, channels: ChannelSet) -> PathResolver {
        self.channels = channels;
        self
    }

    pub fn channels(&self) -> &ChannelSet {
        &self.channels
    }

    pub fn vault_root(&self) -> &std::path::Path {
        &self.vault_root
    }

    pub fn agents_dir(&self) -> &Utf8Path {
        &self.agents_dir
    }

    /// A prefix without the managed folder name is relative to the private channel.
    pub fn prefix_filter(&self, prefix: &str) -> String {
        let prefix = prefix.trim_end_matches('/');
        if Utf8Path::new(prefix).starts_with(&self.agents_dir) {
            prefix.to_string()
        } else {
            format!("{}/{prefix}", self.private_dir())
        }
    }

    pub fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    pub fn detect_region(&self, vpath: &VirtualPath) -> Region {
        if vpath.0.starts_with(self.private_dir()) {
            return Region::InsideAgentsFolder;
        }
        self.channels
            .region_of(&vpath.0)
            .unwrap_or(Region::OutsideAgentsFolder)
    }

    pub fn is_agents_root_level(&self, vpath: &VirtualPath) -> bool {
        vpath.0.parent() == Some(self.private_dir().as_path())
    }

    pub fn resolve(
        &self,
        rendered_scope: &str,
        vpath: &VirtualPath,
    ) -> Result<PhysicalPath, MuninnError> {
        let region = self.detect_region(vpath);

        let rel = if region == Region::OutsideAgentsFolder {
            vpath.0.clone()
        } else {
            let key = self.key(rendered_scope, vpath)?;
            match &self.catalog {
                #[cfg(feature = "distributed")]
                Some(CatalogView::Generation(c)) => c.resolve_read_only(&key)?,
                _ => self.with_mut_catalog(|c| c.resolve(&key))?,
            }
        };
        let physical = self.vault_root.join(rel);
        self.assert_same_channel_space(&physical, vpath)?;
        Ok(PhysicalPath(physical))
    }

    pub fn strip_suffix(
        &self,
        physical: &std::path::Path,
        rendered_scope: &str,
    ) -> Option<VirtualPath> {
        let rel_std = physical.strip_prefix(&self.vault_root).ok()?;
        let rel = Utf8Path::from_path(rel_std)?;

        let tail = rel
            .strip_prefix(self.agents_dir.join(format!("@{rendered_scope}")))
            .ok()?;
        VirtualPath::new(&self.channel_path(&self.private_dir().join(tail))?).ok()
    }

    /// Stop pruning at the vault, agents folder, and private or shared channel roots.
    pub fn is_prune_boundary(&self, dir: &std::path::Path, rendered_scope: &str) -> bool {
        let Ok(rel_std) = dir.strip_prefix(&self.vault_root) else {
            return true;
        };
        let Some(rel) = Utf8Path::from_path(rel_std) else {
            return true;
        };
        if rel.as_str().is_empty() || rel == self.agents_dir {
            return true;
        }
        if !self.channels.is_disabled()
            && (rel == self.channels.dir() || self.channels.id_for_path(rel.as_str()).is_some())
        {
            return true;
        }
        rel == self.agents_dir.join(format!("@{rendered_scope}"))
    }

    /// The clean virtual path of a physical directory, with the caller's
    /// per-scope segment removed inside the agents folder. `None` for a
    /// directory outside the vault or belonging to another scope.
    pub fn clean_dir_path(
        &self,
        dir: &std::path::Path,
        rendered_scope: &str,
    ) -> Option<VirtualPath> {
        let rel = Utf8Path::from_path(dir.strip_prefix(&self.vault_root).ok()?)?;
        if rel.as_str().is_empty() {
            return None;
        }
        if let Ok(tail) = rel.strip_prefix(self.agents_dir.join(format!("@{rendered_scope}"))) {
            return VirtualPath::new(self.private_dir().join(tail).as_str()).ok();
        }
        VirtualPath::new(rel.as_str()).ok()
    }

    fn assert_same_channel_space(
        &self,
        physical: &std::path::Path,
        vpath: &VirtualPath,
    ) -> Result<(), MuninnError> {
        let escapes = || MuninnError::PathEscapesRoot {
            virtual_path: vpath.as_str().to_string(),
        };
        let mut probe = physical;
        let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
        let real = loop {
            match probe.canonicalize() {
                Ok(real) => break real,
                Err(_) => match (probe.parent(), probe.file_name()) {
                    (Some(parent), Some(name)) => {
                        tail.push(name);
                        probe = parent;
                    }
                    _ => return Err(escapes()),
                },
            }
        };
        let mut real = real;
        real.extend(tail.iter().rev());
        if real == physical
            || (self.detect_region(vpath) == Region::OutsideAgentsFolder
                && real
                    .strip_prefix(&self.vault_root)
                    .ok()
                    .and_then(Utf8Path::from_path)
                    .is_some_and(|rel| self.channels.region_of(rel).is_none()))
        {
            Ok(())
        } else {
            Err(escapes())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_fs::prelude::*;

    fn resolver(root: &std::path::Path, agents: &str, scheme: &str) -> PathResolver {
        PathResolver::new(
            root.canonicalize().unwrap(),
            Utf8PathBuf::from(agents),
            Scheme::parse(scheme).unwrap(),
        )
    }

    #[test]
    fn rejects_empty_absolute_and_traversal() {
        assert!(matches!(
            VirtualPath::new(""),
            Err(MuninnError::InvalidArgument { .. })
        ));
        assert!(matches!(
            VirtualPath::new("/etc/passwd"),
            Err(MuninnError::PathEscapesRoot { .. })
        ));
        assert!(matches!(
            VirtualPath::new("../../etc/passwd"),
            Err(MuninnError::PathEscapesRoot { .. })
        ));
        assert!(matches!(
            VirtualPath::new("a/../../b"),
            Err(MuninnError::PathEscapesRoot { .. })
        ));
        assert!(matches!(
            VirtualPath::new("a\0b"),
            Err(MuninnError::InvalidArgument { .. })
        ));
    }

    #[test]
    fn current_dir_components_are_dropped() {
        assert_eq!(VirtualPath::new("./a/./b.md").unwrap().as_str(), "a/b.md");
    }

    #[test]
    fn private_scope_and_shared_paths() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let r = resolver(tmp.path(), "Agents", "<agent>.<user>");
        let vp = VirtualPath::new("Agents/@/topics/a.b.md").unwrap();
        let physical = r.resolve("jarvis.tony", &vp).unwrap();
        assert_eq!(r.strip_suffix(physical.as_path(), "jarvis.tony"), Some(vp));
        assert_eq!(r.strip_suffix(physical.as_path(), "other.tony"), None);
        for path in [
            "Agents/topics/plan.md",
            "Agents/@other.tony/topics/plan.md",
            "Agents/plan.md",
        ] {
            assert!(
                r.resolve("jarvis.tony", &VirtualPath::new(path).unwrap())
                    .is_err()
            );
        }
        assert!(r.is_agents_root_level(&VirtualPath::new("Agents/@/MEMORY.md").unwrap()));
        assert!(r.is_prune_boundary(&tmp.path().join("Agents/@jarvis.tony"), "jarvis.tony"));
        assert_eq!(r.prefix_filter("docs"), "Agents/@/docs");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_cross_channels() {
        let tmp = assert_fs::TempDir::new().unwrap();
        tmp.child("Agents/@a.b").create_dir_all().unwrap();
        tmp.child("Agents/@a.c").create_dir_all().unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("Agents/@a.c"),
            tmp.path().join("Agents/@a.b/link"),
        )
        .unwrap();
        let r = resolver(tmp.path(), "Agents", "<agent>.<user>");
        for path in ["Agents/@/link/plan.md", "Agents/@/../../other.md"] {
            assert!(
                VirtualPath::new(path)
                    .and_then(|p| r.resolve("a.b", &p))
                    .is_err()
            );
        }
    }
}
