//! A maintained, per-rendered-scope reverse link index for backlink discovery.
//!
//! `collect_backlinks` (`read_memory_note(backlinks:true)`) and
//! `rename_memory_note` Phase 1 historically discovered a note's referrers by
//! scanning every visible note's content — O(vault) per query. This module keeps
//! the same information incrementally: for each rendered scope, a map from each
//! visible target note (clean path, `.md` stripped) to the visible notes whose
//! links resolve to it under that scope's visible set, using the same
//! resolution rules as the forward link transform ([`crate::wikilink`]).
//! Backlink discovery is then an index lookup proportional to the result set.
//!
//! Resolution is per visible set: a shared referrer's `[[rust]]` resolves to a
//! different target under different scopes (own-scope preferred). The index is
//! therefore per rendered scope — each scope's [`ScopeBacklinks`] indexes the
//! scope's own notes and the shared notes as that scope sees them, so a shared
//! write updates every resident scope.
//!
//! ## Incremental maintenance
//!
//! A backlink edge is a function of the whole visible set, not only the
//! referrer's content: adding or removing a note can re-point *other* notes'
//! links (own-scope-preferred tie-break; dangling links resolving once their
//! target appears). Those shifts are exactly keyed by basename — resolution
//! matches candidates by basename, so a membership change to a note with
//! basename `b` can only alter the resolution of links whose target basename is
//! `b`. Each scope therefore keeps, alongside the reverse map, a per-referrer
//! record of its resolved out-edges and the raw basenames it links, plus an
//! inverted basename → referrers map:
//!
//! - A content-only write recomputes the one note's out-edges — O(its links).
//! - A membership change (create/delete/rename, server-side or external)
//!   additionally recomputes the out-edges of referrers linking `b` —
//!   O(affected referrers), still independent of vault size.
//!
//! ## Lifecycle (mirrors the recall engine)
//!
//! A query builds its own scope's index if nothing has yet; a server also warms
//! every scope in the background at startup. The engine is updated synchronously
//! on the server's own write paths and reconciled against external edits by a
//! stat-diff that a filesystem watcher (and a freshness window) trigger.
//! Resident scopes are bounded by the recall engine's `max_resident_scopes`;
//! the least-recently-accessed scope is evicted after queries. When `MUNINN_RECALL_INDEX_DIR` is set (and the `recall-tantivy`
//! feature is built), each scope's index is serialized under the recall
//! fingerprint layer and reopened on restart — a stat-diff reconcile then
//! replaces a full re-scan. Nothing is written to disk otherwise.
//!
//! A distributed Search opens a new read view per generation but answers backlink
//! queries only while Vault is down. Its views are neither warmed nor persisted, so
//! a generation costs nothing here and an outage pays for the scopes it queries.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
#[cfg(any(test, feature = "recall-tantivy"))]
use std::time::Duration;
use std::time::Instant;
#[cfg(any(test, feature = "recall-tantivy"))]
use std::time::SystemTime;

use crate::config::RecallConfig;
use crate::error::MuninnError;
use crate::path::{PathResolver, PhysicalPath, VirtualPath};
use crate::policy::Region;
use crate::source::SourceMeta;
use crate::storage::{LinkIndex, Storage};
use crate::wikilink;

/// The reverse map of one rendered scope: each visible target note (clean path,
/// `.md` stripped) to the clean virtual paths (extension retained) of the
/// visible notes whose links resolve to that target under the scope.
#[derive(Debug, Default)]
pub struct BacklinkIndex {
    referrers: HashMap<String, BTreeSet<String>>,
}

impl BacklinkIndex {
    /// Record that `referrer` links to `target`.
    pub(crate) fn add_edge(&mut self, target: &str, referrer: &str) {
        self.referrers
            .entry(target.to_string())
            .or_default()
            .insert(referrer.to_string());
    }

    /// Remove the edge `referrer` → `target`, dropping the target's entry when
    /// its referrer set empties.
    pub(crate) fn remove_edge(&mut self, target: &str, referrer: &str) {
        if let Some(set) = self.referrers.get_mut(target) {
            set.remove(referrer);
        }
        if self.referrers.get(target).is_some_and(|set| set.is_empty()) {
            self.referrers.remove(target);
        }
    }

    /// The referrers of `target`, ascending (BTreeSet order — the same order
    /// the scan-based `collect_backlinks` returned).
    pub(crate) fn referrers_of(&self, target: &str) -> Vec<String> {
        self.referrers
            .get(target)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// One referrer's contribution to a scope's index: its resolved out-edge
/// targets and the raw basenames it links (the shift-detection keys).
#[derive(Debug, Default)]
struct ReferrerEdges {
    /// Resolved targets (clean paths, `.md` stripped).
    targets: BTreeSet<String>,
    /// The last-segment basename of every link target the note carries,
    /// computed with `resolve_target`'s own cleaning (strip `.md`, last
    /// segment). Dangling targets count toward basenames: they may resolve
    /// after a membership change.
    basenames: BTreeSet<String>,
}

/// Per-file stat metadata for the stat-diff reconcile.
struct FileMeta {
    /// The note's clean virtual path (extension retained).
    vpath: String,
    source: SourceMeta,
    // None when loaded from an older snapshot that did not store link IDs.
    referenced_ids: Option<Vec<String>>,
}

/// One rendered scope's reverse index plus its reconcile bookkeeping. Indexes
/// the scope's own notes and the shared notes, resolved under the scope's
/// visible set.
struct ScopeBacklinks {
    /// The rendered scope this index serves ("" in single-tenant).
    scope: String,
    /// The regions this index was built over: the policy's visible regions plus
    /// the channels the scope may read. A query naming a different set rebuilds
    /// the index, so it never serves edges from a region the caller cannot read.
    regions: Vec<Region>,
    /// target clean path → referrers (the query-facing map).
    reverse: BacklinkIndex,
    /// referrer vpath → its edges (drives removal and shift detection).
    referrers: HashMap<String, ReferrerEdges>,
    /// raw link-target basename → referrers carrying such a link.
    by_basename: HashMap<String, BTreeSet<String>>,
    /// The scope's forward visible set, for resolving out-edges.
    forward: LinkIndex,
    /// physical path → last-processed stat, for the stat-diff reconcile.
    manifest: BTreeMap<PathBuf, FileMeta>,
    catalog_revision: Option<[u8; 32]>,
    catalog_paths: Option<HashMap<String, camino::Utf8PathBuf>>,
    last_reconcile: Option<Instant>,
    /// The watcher generation this index last reconciled at.
    seen_generation: u64,
    last_access: Instant,
}

impl ScopeBacklinks {
    fn new(scope: &str, regions: &[Region]) -> ScopeBacklinks {
        ScopeBacklinks {
            scope: scope.to_string(),
            regions: regions.to_vec(),
            reverse: BacklinkIndex::default(),
            referrers: HashMap::new(),
            by_basename: HashMap::new(),
            forward: LinkIndex::default(),
            manifest: BTreeMap::new(),
            catalog_revision: None,
            catalog_paths: None,
            last_reconcile: None,
            seen_generation: 0,
            last_access: Instant::now(),
        }
    }

    fn index_note(
        &mut self,
        key: PathBuf,
        vpath: &str,
        source: SourceMeta,
        (edges, ids): (ReferrerEdges, Vec<String>),
    ) {
        self.apply_referrer(vpath, Some(edges));
        self.manifest.insert(
            key,
            FileMeta {
                vpath: vpath.to_owned(),
                source,
                referenced_ids: Some(ids),
            },
        );
    }

    /// Replace one referrer's edges (`Some`) or drop them entirely (`None`),
    /// keeping the reverse map and the basename inversion consistent.
    fn apply_referrer(&mut self, referrer: &str, edges: Option<ReferrerEdges>) {
        if let Some(old) = self.referrers.remove(referrer) {
            for target in &old.targets {
                self.reverse.remove_edge(target, referrer);
            }
            for base in &old.basenames {
                if let Some(set) = self.by_basename.get_mut(base) {
                    set.remove(referrer);
                }
                if self.by_basename.get(base).is_some_and(|set| set.is_empty()) {
                    self.by_basename.remove(base);
                }
            }
        }
        if let Some(edges) = edges {
            for target in &edges.targets {
                self.reverse.add_edge(target, referrer);
            }
            for base in &edges.basenames {
                self.by_basename
                    .entry(base.clone())
                    .or_default()
                    .insert(referrer.to_string());
            }
            self.referrers.insert(referrer.to_string(), edges);
        }
    }
}

/// The resolved out-edge targets of `content` (its stored, on-disk form) under
/// `rendered_scope`'s visible set: every visible note at least one of the
/// content's links resolves to. This is the exact inverse of the forward link
/// transform — computed with the same collector pass and
/// [`wikilink::resolve_target_from`]. Dangling links produce no targets.
///
/// Exercised by this module's unit tests; the engine computes through
/// [`compute_link_edges`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn compute_out_edges(
    content: &str,
    rendered_scope: &str,
    resolver: &PathResolver,
    index: &LinkIndex,
) -> BTreeSet<String> {
    compute_link_edges(
        content,
        rendered_scope,
        Region::InsideAgentsFolder,
        resolver,
        index,
    )
    .0
    .targets
}

/// [`compute_out_edges`] plus the raw target basenames the content links
/// (shift-detection keys — see the module docs).
fn compute_link_edges(
    content: &str,
    rendered_scope: &str,
    from: Region,
    resolver: &PathResolver,
    index: &LinkIndex,
) -> (ReferrerEdges, Vec<String>) {
    let mut edges = ReferrerEdges::default();
    let mut referenced_ids = Vec::new();
    // Collector mode: the callback never rewrites and never errors.
    let _ = wikilink::rewrite_links(content, |kind, target| {
        // A hidden link counts too: it must be read again once its target can be.
        if let Some(id) = crate::notes::link_id(target).or(crate::notes::masked_id(target)) {
            referenced_ids.push(id.to_string());
        }
        let stripped = wikilink::strip_target(kind, target, rendered_scope, resolver);
        let clean = stripped.as_deref().unwrap_or(target);
        edges.basenames.insert(link_target_basename(clean));
        if let Some(entry) = wikilink::resolve_target_from(index, clean, from) {
            edges.targets.insert(entry.clean_path.clone());
        }
        Ok::<_, MuninnError>(None)
    });
    referenced_ids.sort();
    referenced_ids.dedup();
    (edges, referenced_ids)
}

/// The region of a referrer note, by its clean virtual path.
fn referrer_region(resolver: &PathResolver, vpath: &str) -> Region {
    VirtualPath::new(vpath)
        .map(|v| resolver.detect_region(&v))
        .unwrap_or(Region::InsideAgentsFolder)
}

/// The shift-detection key of a link target or note path: its last segment with
/// a literal `.md` stripped — exactly the basename [`wikilink::resolve_target`]
/// matches candidates by.
fn link_target_basename(target: &str) -> String {
    let clean = target.strip_suffix(".md").unwrap_or(target);
    clean
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or(clean)
        .to_string()
}

/// The mutable engine state behind a single lock.
struct EngineState {
    scopes: HashMap<String, ScopeBacklinks>,
}

/// The backlink engine. Holds the per-scope reverse indexes and serves backlink
/// queries; shared behind the `Toolbox`'s `Arc`.
pub struct BacklinkEngine {
    storage: Arc<Storage>,
    /// The regions indexed for every scope at startup — the policy's visible
    /// regions. A query adds the channels its caller may read.
    regions: Vec<Region>,
    /// Reused from the recall configuration: the resident-scope bound and the
    /// reconcile freshness window.
    max_resident_scopes: usize,
    freshness: std::time::Duration,
    state: Mutex<EngineState>,
    /// Runs the eager build of every scope at most once.
    warmed: Once,
    /// Set true once the eager build has completed.
    ready: AtomicBool,
    /// Bumped by the filesystem watcher. A scope index whose `seen_generation`
    /// lags reconciles on its next query, so one scope's query never consumes the
    /// signal another scope still needs.
    generation: Arc<AtomicU64>,
    /// The live watcher; kept alive for the engine's lifetime.
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// How many note bodies have been read for edge computation since
    /// construction. Backs [`BacklinkEngine::ingested_count`].
    ingested: AtomicU64,
    /// The persisted-index root, when the operator configured one and the build
    /// carries the `recall-tantivy` feature (whose fingerprint layer is reused).
    #[cfg(feature = "recall-tantivy")]
    persist: Option<crate::recall::persist::PersistRoot>,
}

impl BacklinkEngine {
    /// Build an engine indexing `regions` for every scope. Tuning knobs
    /// (`max_resident_scopes`, `freshness`, and — with the `recall-tantivy`
    /// feature — `index_dir`) are reused from the recall configuration.
    pub fn new(
        storage: Arc<Storage>,
        regions: Vec<Region>,
        config: &RecallConfig,
    ) -> BacklinkEngine {
        #[cfg(feature = "recall-tantivy")]
        let persist = config
            .index_dir
            .as_ref()
            .map(|dir| crate::recall::persist::PersistRoot::new(dir, &storage));
        #[cfg(feature = "distributed")]
        let persist = persist.filter(|root| {
            let read_view = storage.resolver().is_read_view();
            if read_view {
                root.discard_backlinks();
            }
            !read_view
        });
        BacklinkEngine {
            storage,
            regions,
            max_resident_scopes: config.max_resident_scopes,
            freshness: config.freshness,
            state: Mutex::new(EngineState {
                scopes: HashMap::new(),
            }),
            warmed: Once::new(),
            ready: AtomicBool::new(false),
            generation: Arc::new(AtomicU64::new(0)),
            watcher: Mutex::new(None),
            ingested: AtomicU64::new(0),
            #[cfg(feature = "recall-tantivy")]
            persist,
        }
    }

    /// `true` once the eager startup build has completed.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// The number of per-scope indexes currently resident in memory. Backs the
    /// eviction-bound tests.
    pub fn resident_scope_count(&self) -> usize {
        let state = self.state.lock().expect("backlink state poisoned");
        state.scopes.len()
    }

    /// How many note bodies have been read for edge computation since
    /// construction — the count a persisted index exists to keep near zero
    /// across restarts, and the seam proving queries never scan the vault.
    pub fn ingested_count(&self) -> u64 {
        self.ingested.load(Ordering::Acquire)
    }

    /// Eagerly build every scope's index, then mark ready. Safe to call
    /// repeatedly; the build runs once. Each scope is built outside the lock, so
    /// queries and writes proceed meanwhile.
    pub fn warm(&self) {
        self.warmed.call_once(|| self.build_all(false));
    }

    #[cfg(feature = "distributed")]
    pub(crate) fn warm_vault(&self) {
        self.warmed.call_once(|| self.build_all(true));
    }

    fn build_all(&self, vault: bool) {
        let started = Instant::now();
        tracing::info!("backlink index build started");
        let generation = self.generation.load(Ordering::Acquire);
        let snapshot = self.storage.scan_snapshot();
        let ids = snapshot
            .as_ref()
            .map(|s| s.duplicate_ids())
            .unwrap_or_default();
        if !ids.is_empty() {
            tracing::warn!(
                ?ids,
                "files share a note ID and cannot be opened; repeat the interrupted rename or remove one copy"
            );
        }
        let mut scope_dirs = self.storage.list_scope_dirs();
        // Single-tenant (empty scheme): one index under the empty rendered
        // scope.
        if self.storage.resolver().scheme().is_empty() {
            scope_dirs.push(String::new());
        }
        if vault {
            let result =
                snapshot.and_then(|storage| self.build_vault(&storage, generation, &scope_dirs));
            if let Err(error) = result {
                tracing::warn!(%error, "could not warm Vault backlinks");
            }
        } else {
            let lock = || self.state.lock().expect("backlink state poisoned");
            for scope in &scope_dirs {
                if lock().scopes.contains_key(scope) {
                    continue;
                }
                let sb = self.build_scope(scope, &self.startup_regions(scope));
                let mut state = lock();
                // A query may have built this scope meanwhile, over its caller's regions.
                if !state.scopes.contains_key(scope) {
                    #[cfg(feature = "recall-tantivy")]
                    self.persist_scope(&sb);
                    state.scopes.insert(scope.clone(), sb);
                }
            }
        }
        let state = self.state.lock().expect("backlink state poisoned");
        self.ready.store(true, Ordering::Release);
        tracing::info!(
            scopes = state.scopes.len(),
            elapsed = ?started.elapsed(),
            "backlink index ready"
        );
    }

    // Vault has no persisted indexes. Only the note body is shared across scopes.
    fn build_vault(
        &self,
        storage: &Storage,
        generation: u64,
        scopes: &[String],
    ) -> Result<(), MuninnError> {
        let resolver = storage.resolver();
        let channels = resolver.channels();
        let scopes = &scopes[..scopes.len().min(self.max_resident_scopes.max(1))];
        let mut indexes = Vec::new();
        for scope in scopes {
            // The regions a query from this scope names; any other set rebuilds the index.
            let mut regions = self.regions.clone();
            if let Some(map) = resolver.scheme().decode_scope(scope) {
                regions.extend(channels.access(&map).read_regions());
            }
            let mut sb = ScopeBacklinks::new(scope, &regions);
            sb.seen_generation = generation;
            sb.catalog_revision = resolver.catalog_revision();
            sb.catalog_paths = resolver.catalog_paths();
            indexes.push(sb);
        }
        // Each file belongs to one private index or to every index that reads its region.
        let mut files = Vec::new();
        let regions: Vec<_> = indexes.iter().map(|sb| sb.regions.clone()).collect();
        let mut add = |scope: &str, region, readers: Arc<[usize]>| -> Result<(), MuninnError> {
            if readers.is_empty() {
                return Ok(());
            }
            for path in storage.list_visible(scope, &[region])? {
                if let Ok(physical) = resolver.resolve(scope, &path) {
                    for &i in &*readers {
                        indexes[i].forward.insert(path.as_str(), region);
                    }
                    files.push((physical, path, readers.clone()));
                }
            }
            Ok(())
        };
        let shared = std::iter::once(Region::OutsideAgentsFolder);
        for region in shared.chain(channels.ids().map(Region::Channel)) {
            let readers = regions
                .iter()
                .enumerate()
                .filter(|(_, r)| r.contains(&region));
            add("", region, readers.map(|(i, _)| i).collect())?;
        }
        for (i, scope) in scopes.iter().enumerate() {
            add(scope, Region::InsideAgentsFolder, [i].into())?;
        }
        for sb in &mut indexes {
            sb.forward.sort();
        }
        for batch in files.chunks(256) {
            let notes = crate::storage::in_parallel(batch, 4, |(path, vpath, readers)| {
                let mut source = SourceMeta::stat(storage, path).ok()?;
                let body = storage.read(path).ok()?;
                source.record(&body);
                let from = resolver.detect_region(vpath);
                let links = readers
                    .iter()
                    .map(|&i| &indexes[i])
                    .map(|sb| compute_link_edges(&body, &sb.scope, from, resolver, &sb.forward))
                    .collect::<Vec<_>>();
                Some((source, links))
            });
            for ((path, vpath, readers), note) in batch.iter().zip(notes) {
                let Some((source, links)) = note else {
                    continue;
                };
                self.ingested.fetch_add(1, Ordering::AcqRel);
                for (&i, edges) in readers.iter().zip(links) {
                    indexes[i].index_note(path.as_path().to_owned(), vpath.as_str(), source, edges);
                }
            }
        }
        let mut state = self.state.lock().expect("backlink state poisoned");
        for mut sb in indexes {
            sb.last_reconcile = Some(Instant::now());
            state.scopes.entry(sb.scope.clone()).or_insert(sb);
        }
        Ok(())
    }

    /// Start the filesystem watcher: any change under the vault root marks the
    /// engine dirty, so the next query reconciles. Idempotent.
    pub fn start_watcher(&self) {
        use notify::{RecursiveMode, Watcher};
        let mut guard = self.watcher.lock().expect("backlink watcher poisoned");
        if guard.is_some() {
            return;
        }
        let generation = self.generation.clone();
        let mut watcher = match notify::recommended_watcher(move |res: notify::Result<_>| {
            if res.is_ok() {
                generation.fetch_add(1, Ordering::AcqRel);
            }
        }) {
            Ok(w) => w,
            Err(err) => {
                tracing::warn!(%err, "backlink filesystem watcher unavailable; relying on the freshness reconcile");
                return;
            }
        };
        let root = self.storage.resolver().vault_root().to_path_buf();
        if let Err(err) = watcher.watch(&root, RecursiveMode::Recursive) {
            tracing::warn!(%err, "backlink watcher could not watch the vault root");
            return;
        }
        *guard = Some(watcher);
    }

    /// The clean virtual paths (extension retained, ascending) of every visible
    /// note whose links resolve to `target_clean` under `rendered_scope` — the
    /// same set the scan-based `collect_backlinks` computed, from the
    /// maintained index.
    ///
    /// `regions` is the caller's full visible set (policy regions plus readable
    /// channels). An index resident over a different set is rebuilt first.
    pub fn backlinks_in(
        &self,
        rendered_scope: &str,
        regions: &[Region],
        target_clean: &str,
    ) -> Vec<String> {
        let mut state = self.state.lock().expect("backlink state poisoned");
        self.ensure_scope_resident(&mut state, rendered_scope, regions);
        let out = match state.scopes.get_mut(rendered_scope) {
            Some(sb) => {
                self.refresh(sb);
                sb.last_access = Instant::now();
                sb.reverse.referrers_of(target_clean)
            }
            None => Vec::new(),
        };
        drop(state);
        self.evict_if_needed();
        out
    }

    /// [`BacklinkEngine::backlinks_in`] over the policy's visible regions only
    /// (no channels).
    pub fn backlinks(&self, rendered_scope: &str, target_clean: &str) -> Vec<String> {
        self.backlinks_in(rendered_scope, &self.regions, target_clean)
    }

    /// Incrementally update the index after the server's own write to
    /// `physical`. A no-op when the affected scopes are not resident (their next
    /// build or reconcile picks the change up). A write to the
    /// shared region updates every resident scope: a shared note's edges differ
    /// per scope. A missing file is treated as a delete.
    pub fn on_write(&self, rendered_scope: &str, region: Region, physical: &PhysicalPath) {
        self.on_writes(rendered_scope, &[(region, physical)]);
    }

    /// [`BacklinkEngine::on_write`] for every file of one operation, scanning the catalog once.
    pub(crate) fn on_writes(&self, rendered_scope: &str, files: &[(Region, &PhysicalPath)]) {
        if files.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("backlink state poisoned");
        if !self.is_ready() {
            // The warm-up may have read this note already; reconcile its result.
            self.mark_dirty();
        }
        // Without a snapshot, every managed path and link would scan the whole catalog.
        let Ok(storage) = self.storage.scan_snapshot() else {
            self.mark_dirty();
            return;
        };
        for &(region, physical) in files {
            match region {
                Region::InsideAgentsFolder => {
                    if let Some(sb) = state.scopes.get_mut(rendered_scope) {
                        self.apply_path(&storage, sb, Region::InsideAgentsFolder, physical);
                    }
                }
                // A shared or channel note's edges differ per scope: update every
                // resident scope that indexes the region.
                Region::OutsideAgentsFolder | Region::Channel(_) => {
                    for sb in state.scopes.values_mut() {
                        if sb.regions.contains(&region) {
                            self.apply_path(&storage, sb, region, physical);
                        }
                    }
                }
                Region::UnconfiguredChannel => {}
            }
        }
    }

    /// Incrementally update the index after the server's own delete of
    /// `physical`. Same affected-scope rules as [`BacklinkEngine::on_write`].
    pub fn on_delete(&self, rendered_scope: &str, region: Region, physical: &PhysicalPath) {
        // The stat check inside apply_path treats the now-missing file as a
        // delete; both hooks share the one code path, exactly like recall's.
        self.on_write(rendered_scope, region, physical);
    }

    // --- index construction / reconciliation ---

    /// Build one scope's index: reopen its persisted snapshot when configured
    /// and valid, then reconcile against the vault (a stat-diff; a fresh index
    /// reads every visible note).
    fn build_scope(&self, scope: &str, regions: &[Region]) -> ScopeBacklinks {
        let mut sb = ScopeBacklinks::new(scope, regions);
        #[cfg(feature = "recall-tantivy")]
        self.load_persisted(&mut sb);
        self.reconcile_scope(&mut sb);
        sb
    }

    /// The regions to build `scope` over at startup. The scope map behind a
    /// rendered scope is unknown until a query names it, so reuse the region set
    /// of the scope's snapshot when every region in it still exists; a query with
    /// a different set rebuilds anyway.
    fn startup_regions(&self, scope: &str) -> Vec<Region> {
        #[cfg(feature = "recall-tantivy")]
        if let Some(regions) = self.persisted_regions(scope) {
            return regions;
        }
        let _ = scope;
        self.regions.clone()
    }

    /// Force resident scope indexes to reconcile on their next query.
    pub(crate) fn mark_dirty(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Build a scope index on demand when it was never built or was evicted.
    fn ensure_scope_resident(
        &self,
        state: &mut EngineState,
        rendered_scope: &str,
        regions: &[Region],
    ) {
        if state
            .scopes
            .get(rendered_scope)
            .is_some_and(|sb| sb.regions == regions)
        {
            return;
        }
        let sb = self.build_scope(rendered_scope, regions);
        #[cfg(feature = "recall-tantivy")]
        self.persist_scope(&sb);
        state.scopes.insert(rendered_scope.to_string(), sb);
    }

    /// Reconcile if the index is stale or the watcher fired since its last one.
    fn refresh(&self, sb: &mut ScopeBacklinks) {
        if sb
            .last_reconcile
            .is_none_or(|t| t.elapsed() >= self.freshness)
            || sb.seen_generation < self.generation.load(Ordering::Acquire)
        {
            self.reconcile_scope(sb);
            #[cfg(feature = "recall-tantivy")]
            self.persist_scope(sb);
        }
    }

    /// Evict the least-recently-accessed scope indexes beyond the resident cap,
    /// persisting each victim first so a later re-residence reopens the
    /// snapshot instead of recomputing from the vault.
    fn evict_if_needed(&self) {
        let cap = self.max_resident_scopes.max(1);
        let mut state = self.state.lock().expect("backlink state poisoned");
        while state.scopes.len() > cap {
            let victim = state
                .scopes
                .iter()
                .min_by_key(|(_, sb)| sb.last_access)
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    if let Some(sb) = state.scopes.remove(&k) {
                        #[cfg(feature = "recall-tantivy")]
                        self.persist_scope(&sb);
                        #[cfg(not(feature = "recall-tantivy"))]
                        drop(sb);
                    }
                }
                None => break,
            }
        }
    }
}

impl BacklinkEngine {
    /// Stat-diff reconcile of one scope against the vault: recompute the edges
    /// of new and changed files, drop the edges of vanished ones, and route the
    /// basenames of membership changes through the shift recompute so other
    /// notes' re-pointed links converge within the reconcile window.
    fn reconcile_scope(&self, sb: &mut ScopeBacklinks) {
        // Read first: an event during the reconcile must trigger another one.
        sb.seen_generation = self.generation.load(Ordering::Acquire);
        let scan = self
            .storage
            .scan_snapshot()
            .and_then(|s| Ok((s.list_visible(&sb.scope, &sb.regions)?, s)));
        let Ok((current, storage)) = &scan else {
            // A folder vanished during the scan. Keep the old edges and scan again next time.
            sb.last_reconcile = None;
            return;
        };
        let revision = storage.resolver().catalog_revision();
        let new_paths = storage.resolver().catalog_paths();
        let revision_changed = revision != sb.catalog_revision;
        let catalog_diff = if revision_changed {
            sb.catalog_paths
                .as_ref()
                .zip(new_paths.as_ref())
                .map(|(old, new)| crate::notes::CatalogDiff::between(old, new))
        } else {
            None
        };
        let full_rescan = revision_changed && catalog_diff.is_none();
        sb.catalog_revision = revision;
        if let Some(paths) = new_paths {
            sb.catalog_paths = Some(paths);
        }
        let resolver = storage.resolver();

        // The current visible set as the scope's fresh forward index (paths
        // only — no content reads).
        let mut forward = LinkIndex::default();
        let mut current_entries: Vec<(PhysicalPath, String)> = Vec::with_capacity(current.len());
        for vpath in current {
            let Ok(physical) = resolver.resolve(&sb.scope, vpath) else {
                continue;
            };
            forward.insert(vpath.as_str(), resolver.detect_region(vpath));
            current_entries.push((physical, vpath.as_str().to_string()));
        }
        forward.sort();

        // Membership diff against the previously indexed visible set; each
        // added/removed basename keys the links whose resolution can shift.
        let mut shift_basenames: BTreeSet<String> = BTreeSet::new();
        {
            let old: BTreeSet<&str> = sb
                .forward
                .all_entries()
                .map(|e| e.clean_path.as_str())
                .collect();
            let new: BTreeSet<&str> = forward
                .all_entries()
                .map(|e| e.clean_path.as_str())
                .collect();
            for path in new.difference(&old) {
                shift_basenames.insert(link_target_basename(path));
            }
            for path in old.difference(&new) {
                shift_basenames.insert(link_target_basename(path));
            }
        }
        sb.forward = forward;

        let mut seen: BTreeMap<PathBuf, ()> = BTreeMap::new();
        let mut processed: HashSet<String> = HashSet::new();
        for (physical, vpath) in &current_entries {
            let key = physical.as_path().to_path_buf();
            seen.insert(key.clone(), ());
            let Ok(mut source) = SourceMeta::stat(storage, physical) else {
                continue;
            };
            let mut prev = sb.manifest.get_mut(&key);
            let unchanged = prev.as_deref_mut().is_some_and(|p| {
                p.vpath == *vpath && p.source.unchanged(source, storage, physical)
            });
            let affected = full_rescan
                || catalog_diff
                    .as_ref()
                    .is_some_and(|d| d.affects(prev.and_then(|p| p.referenced_ids.as_deref())));
            if unchanged && !affected {
                continue;
            }
            if let Ok(body) = storage.read(physical) {
                source.record(&body);
                self.ingested.fetch_add(1, Ordering::AcqRel);
                let from = referrer_region(resolver, vpath);
                let links = compute_link_edges(&body, &sb.scope, from, resolver, &sb.forward);
                sb.index_note(key, vpath, source, links);
                processed.insert(vpath.clone());
            } else {
                seen.remove(&key);
            }
            // A legacy read failure keeps any previous edges, mirroring recall's
            // retention of the last good ingestion.
        }

        // Drop files that vanished.
        let removed: Vec<PathBuf> = sb
            .manifest
            .keys()
            .filter(|k| !seen.contains_key(*k))
            .cloned()
            .collect();
        for key in removed {
            if let Some(meta) = sb.manifest.remove(&key)
                && !processed.contains(&meta.vpath)
            {
                sb.apply_referrer(&meta.vpath, None);
            }
        }

        // Membership shifts: recompute the not-just-processed referrers whose
        // links named an added/removed basename — their targets may resolve
        // differently now.
        self.recompute_shifts(storage, sb, &shift_basenames, &processed);

        sb.last_reconcile = Some(Instant::now());
    }

    /// Recompute the edges of every referrer linking one of `basenames`,
    /// skipping referrers already recomputed from fresh content in this pass.
    /// A referrer that cannot be read keeps its previous edges (as the
    /// reconcile's read-failure path does).
    fn recompute_shifts(
        &self,
        storage: &Storage,
        sb: &mut ScopeBacklinks,
        basenames: &BTreeSet<String>,
        skip: &HashSet<String>,
    ) {
        let resolver = storage.resolver();
        let mut affected: BTreeSet<String> = BTreeSet::new();
        for base in basenames {
            if let Some(set) = sb.by_basename.get(base) {
                for referrer in set {
                    if !skip.contains(referrer) {
                        affected.insert(referrer.clone());
                    }
                }
            }
        }
        for referrer in affected {
            let Ok(vpath) = VirtualPath::new(&referrer) else {
                continue;
            };
            let Ok(physical) = resolver.resolve(&sb.scope, &vpath) else {
                continue;
            };
            if let Ok(body) = storage.read(&physical) {
                self.ingested.fetch_add(1, Ordering::AcqRel);
                let from = resolver.detect_region(&vpath);
                let (edges, ids) =
                    compute_link_edges(&body, &sb.scope, from, resolver, &sb.forward);
                sb.apply_referrer(&referrer, Some(edges));
                if let Some(meta) = sb.manifest.get_mut(physical.as_path()) {
                    meta.referenced_ids = Some(ids);
                }
            }
        }
    }

    /// Upsert or remove a single physical path in one scope's index (the
    /// synchronous own-write/delete path). A membership change additionally
    /// recomputes the referrers linking the note's basename: adding or removing
    /// a note can re-point their existing links.
    fn apply_path(
        &self,
        storage: &Storage,
        sb: &mut ScopeBacklinks,
        region: Region,
        physical: &PhysicalPath,
    ) {
        let resolver = storage.resolver();
        let key = physical.as_path().to_path_buf();
        let vpath: Option<String> = match region {
            Region::InsideAgentsFolder => resolver
                .strip_suffix(physical.as_path(), &sb.scope)
                .map(|v| v.as_str().to_string()),
            Region::Channel(_) => physical
                .as_path()
                .strip_prefix(resolver.vault_root())
                .ok()
                .and_then(camino::Utf8Path::from_path)
                .and_then(|p| resolver.channel_path(p)),
            Region::OutsideAgentsFolder => physical
                .as_path()
                .strip_prefix(resolver.vault_root())
                .ok()
                .and_then(camino::Utf8Path::from_path)
                .map(|p| p.as_str().to_string()),
            Region::UnconfiguredChannel => None,
        };
        let Some(vpath) = vpath else {
            // Not part of this scope's region (e.g. another scope's file).
            return;
        };
        let clean = vpath.strip_suffix(".md").unwrap_or(&vpath).to_string();
        match SourceMeta::stat(storage, physical) {
            Ok(mut source) => {
                let is_new = !sb.forward.contains(&clean);
                if is_new {
                    sb.forward.insert(&vpath, region);
                }
                if let Ok(body) = storage.read(physical) {
                    source.record(&body);
                    self.ingested.fetch_add(1, Ordering::AcqRel);
                    let links = compute_link_edges(&body, &sb.scope, region, resolver, &sb.forward);
                    sb.index_note(key, &vpath, source, links);
                }
                // A new note can re-point existing links carrying its basename
                // (own-scope-preferred tie-break, dangling-link activation).
                if is_new {
                    let skip = HashSet::from([vpath.clone()]);
                    self.recompute_shifts(
                        storage,
                        sb,
                        &BTreeSet::from([link_target_basename(&vpath)]),
                        &skip,
                    );
                }
            }
            Err(_) => {
                let was_indexed = sb.forward.contains(&clean);
                sb.forward.remove(&vpath);
                sb.apply_referrer(&vpath, None);
                sb.manifest.remove(&key);
                // A removal can re-point the links that used to resolve to it.
                if was_indexed {
                    let skip = HashSet::from([vpath.clone()]);
                    self.recompute_shifts(
                        storage,
                        sb,
                        &BTreeSet::from([link_target_basename(&vpath)]),
                        &skip,
                    );
                }
            }
        }
    }
}

// --- persistence (MUNINN_RECALL_INDEX_DIR, recall-tantivy builds) ---

/// The backlink snapshot format version. Bump on any change to the serialized
/// layout or to how stored edges are resolved; snapshots carrying another version
/// are discarded and rebuilt.
#[cfg(feature = "recall-tantivy")]
const SNAPSHOT_VERSION: u32 = 8;

/// The snapshot file inside a scope's persisted directory.
#[cfg(feature = "recall-tantivy")]
const SNAPSHOT_FILE: &str = "index.json";

/// The serialized form of one scope's reverse index —
/// `<fingerprint>/backlinks/scope-<hash>/index.json`. The fingerprint layer and
/// the identity-checked directory come from the recall persistence layout.
#[cfg(feature = "recall-tantivy")]
#[derive(serde::Serialize, serde::Deserialize)]
struct ScopeSnapshot {
    catalog_revision: Option<[u8; 32]>,
    version: u32,
    scope: String,
    /// The regions the snapshot was built over, by stable name (a channel by its
    /// path). A snapshot over another region set is discarded, so edges into a
    /// channel the scope can no longer read are never reloaded.
    regions: Vec<String>,
    notes: Vec<NoteRecord>,
}

#[cfg(feature = "recall-tantivy")]
#[derive(serde::Serialize, serde::Deserialize)]
struct NoteRecord {
    /// The note's clean virtual path (extension retained).
    vpath: String,
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    identity: [u64; 3],
    checksum: u64,
    /// Resolved out-edge targets (clean paths, `.md` stripped).
    targets: Vec<String>,
    /// Raw link-target basenames (shift-detection keys).
    basenames: Vec<String>,
    #[serde(default)]
    referenced_ids: Option<Vec<String>>,
}

#[cfg(feature = "recall-tantivy")]
impl BacklinkEngine {
    /// Stable names for a region set, for the snapshot's identity check.
    fn region_names(&self, regions: &[Region]) -> Vec<String> {
        let channels = self.storage.resolver().channels();
        regions
            .iter()
            .map(|region| match region {
                Region::InsideAgentsFolder => "agents".to_string(),
                Region::OutsideAgentsFolder => "shared".to_string(),
                Region::Channel(id) => format!("channel:{}", channels.path(*id)),
                Region::UnconfiguredChannel => "unconfigured".to_string(),
            })
            .collect()
    }

    /// The region set a scope's snapshot was taken over, mapped back to the
    /// current configuration; `None` when there is no usable snapshot or it names
    /// a channel that is no longer configured.
    fn persisted_regions(&self, scope: &str) -> Option<Vec<Region>> {
        #[derive(serde::Deserialize)]
        struct Header {
            version: u32,
            scope: String,
            regions: Vec<String>,
        }
        let dir = self.persist.as_ref()?.backlink_scope_dir(scope)?;
        let bytes = std::fs::read(dir.join(SNAPSHOT_FILE)).ok()?;
        let header: Header = serde_json::from_slice(&bytes).ok()?;
        if header.version != SNAPSHOT_VERSION || header.scope != scope {
            return None;
        }
        let channels = self.storage.resolver().channels();
        let regions: Vec<Region> = header
            .regions
            .iter()
            .map(|name| match name.as_str() {
                "agents" => Some(Region::InsideAgentsFolder),
                "shared" => Some(Region::OutsideAgentsFolder),
                other => channels
                    .id_for_path(other.strip_prefix("channel:")?)
                    .map(Region::Channel),
            })
            .collect::<Option<_>>()?;
        // The policy part must still match: only the channel part is per scope.
        let policy_part: Vec<Region> = regions
            .iter()
            .copied()
            .filter(|r| !matches!(r, Region::Channel(_)))
            .collect();
        (policy_part == self.regions).then_some(regions)
    }

    /// Seed a scope's index from its persisted snapshot. A missing snapshot
    /// leaves the scope cold; an outdated (INFO) or corrupt (WARN) one is discarded and rebuilt
    /// from the vault (the reconcile that follows re-reads everything).
    fn load_persisted(&self, sb: &mut ScopeBacklinks) {
        let Some(persist) = &self.persist else {
            return;
        };
        let Some(dir) = persist.backlink_scope_dir(&sb.scope) else {
            return;
        };
        let Ok(bytes) = std::fs::read(dir.join(SNAPSHOT_FILE)) else {
            return; // no snapshot yet: cold build
        };
        #[derive(serde::Deserialize)]
        struct Header {
            version: u32,
        }
        // An older format or another region set (policy, ACL) is outdated, not corrupt.
        if let Ok(header) = serde_json::from_slice::<Header>(&bytes)
            && header.version != SNAPSHOT_VERSION
        {
            tracing::info!(dir = %dir.display(), "rebuilding a backlink index saved by an older format");
            let _ = crate::recall::persist::wipe_region_index(&dir);
            return;
        }
        match serde_json::from_slice::<ScopeSnapshot>(&bytes) {
            Ok(snap)
                if snap.scope == sb.scope && snap.regions != self.region_names(&sb.regions) =>
            {
                tracing::info!(
                    dir = %dir.display(),
                    "rebuilding a backlink index saved over another set of readable regions"
                );
                let _ = crate::recall::persist::wipe_region_index(&dir);
            }
            Ok(snap) if snap.version == SNAPSHOT_VERSION && snap.scope == sb.scope => {
                let snapshot = self.storage.scan_snapshot();
                let resolver = snapshot.as_ref().unwrap_or(&self.storage).resolver();
                sb.catalog_revision = snap.catalog_revision;
                for rec in snap.notes {
                    let Ok(vpath) = VirtualPath::new(&rec.vpath) else {
                        continue;
                    };
                    let Ok(physical) = resolver.resolve(&sb.scope, &vpath) else {
                        continue;
                    };
                    sb.forward
                        .insert(&rec.vpath, resolver.detect_region(&vpath));
                    sb.apply_referrer(
                        &rec.vpath,
                        Some(ReferrerEdges {
                            targets: rec.targets.into_iter().collect(),
                            basenames: rec.basenames.into_iter().collect(),
                        }),
                    );
                    sb.manifest.insert(
                        physical.as_path().to_path_buf(),
                        FileMeta {
                            vpath: rec.vpath,
                            source: SourceMeta {
                                mtime: SystemTime::UNIX_EPOCH
                                    + Duration::new(rec.mtime_secs, rec.mtime_nanos),
                                size: rec.size,
                                identity: rec.identity,
                                checksum: rec.checksum,
                            },
                            referenced_ids: rec.referenced_ids,
                        },
                    );
                }
                sb.forward.sort();
            }
            _ => {
                tracing::warn!(
                    dir = %dir.display(),
                    "discarding a corrupt persisted backlink index and rebuilding from the vault"
                );
                let _ = crate::recall::persist::wipe_region_index(&dir);
            }
        }
    }

    /// Serialize a scope's index under the recall fingerprint layer. Snapshots
    /// refresh at build, reconcile, and eviction boundaries — never on the
    /// write path, so writes stay proportional to the changed note; the startup
    /// stat-diff reconcile closes any gap left by writes since the last
    /// snapshot.
    fn persist_scope(&self, sb: &ScopeBacklinks) {
        let Some(persist) = &self.persist else {
            return;
        };
        let Some(dir) = persist.backlink_scope_dir(&sb.scope) else {
            return;
        };
        let mut notes = Vec::with_capacity(sb.manifest.len());
        for meta in sb.manifest.values() {
            let Some(edges) = sb.referrers.get(&meta.vpath) else {
                continue;
            };
            let (mtime_secs, mtime_nanos) = meta
                .source
                .mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            notes.push(NoteRecord {
                vpath: meta.vpath.clone(),
                mtime_secs,
                mtime_nanos,
                size: meta.source.size,
                identity: meta.source.identity,
                checksum: meta.source.checksum,
                targets: edges.targets.iter().cloned().collect(),
                basenames: edges.basenames.iter().cloned().collect(),
                referenced_ids: meta.referenced_ids.clone(),
            });
        }
        let snap = ScopeSnapshot {
            catalog_revision: sb.catalog_revision,
            version: SNAPSHOT_VERSION,
            scope: sb.scope.clone(),
            regions: self.region_names(&sb.regions),
            notes,
        };
        let Ok(bytes) = serde_json::to_vec(&snap) else {
            return;
        };
        if std::fs::read(dir.join(SNAPSHOT_FILE)).is_ok_and(|old| old == bytes) {
            return;
        }
        // Temp file + rename, so a crash mid-write cannot leave a torn snapshot.
        let tmp = dir.join(format!("{SNAPSHOT_FILE}.tmp"));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(SNAPSHOT_FILE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RecallBackendKind;
    use crate::scheme::Scheme;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;

    const BOTH: &[Region] = &[Region::InsideAgentsFolder, Region::OutsideAgentsFolder];

    fn bare_index(entries: &[(&str, Region)]) -> LinkIndex {
        let mut idx = LinkIndex::default();
        for (path, region) in entries {
            idx.insert(path, *region);
        }
        idx.sort();
        idx
    }

    fn test_resolver(root: &std::path::Path) -> PathResolver {
        PathResolver::new(
            root.canonicalize().unwrap(),
            camino::Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>.<user>").unwrap(),
        )
    }

    fn engine_over(tmp: &TempDir, freshness: Duration, max_resident: usize) -> BacklinkEngine {
        engine_with(test_resolver(tmp.path()), freshness, max_resident)
    }

    fn engine_with(
        resolver: PathResolver,
        freshness: Duration,
        max_resident: usize,
    ) -> BacklinkEngine {
        let storage = Arc::new({
            let locks = std::sync::Arc::new(
                crate::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        });
        let config = RecallConfig {
            backend: RecallBackendKind::Simple,
            watch_debounce: Duration::ZERO,
            regex_scan_byte_cap: usize::MAX,
            max_resident_scopes: max_resident,
            freshness,
            index_dir: None,
        };
        BacklinkEngine::new(storage, BOTH.to_vec(), &config)
    }

    /// A two-scope fixture vault with shared notes, exercising own-scope and
    /// shared referrers, ambiguous basenames, markdown forms, and dangles.
    fn fixture_vault() -> TempDir {
        let tmp = TempDir::new().unwrap();
        tmp.child("Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md")
            .write_str("The Rust note.")
            .unwrap();
        tmp.child("Agents/@jarvis.tony/notes/memo.8dcec29384d554a8.md")
            .write_str("see [[rust.fb38eb5891dde5f0]] and [[Lang/rust]]")
            .unwrap();
        tmp.child("Agents/@jarvis.tony/notes/md.4627206139274686.md")
            .write_str("[doc](Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md)")
            .unwrap();
        tmp.child("Agents/@jarvis.tony/notes/dangle.f7ab0b9bea9c6639.md")
            .write_str("[[ghost]]")
            .unwrap();
        tmp.child("Agents/@jarvis.tony/notes/plain.c40ab8fd4093e52e.md")
            .write_str("unrelated")
            .unwrap();
        tmp.child("Agents/@jarvis.sam/notes/smemo.da1aa2222b987e45.md")
            .write_str("[[rust]]")
            .unwrap();
        tmp.child("Lang/rust.md")
            .write_str("The shared rust note.")
            .unwrap();
        tmp.child("Actions/release.md")
            .write_str("tracks [[topics/rust]], see [[rust]]")
            .unwrap();
        tmp
    }

    /// An instant `secs` after the Unix epoch.
    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn set_mtime(path: &std::path::Path, secs: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t(secs))
            .unwrap();
    }

    // --- 1.1: reverse index data model ---

    #[test]
    fn backlink_index_edge_insert_remove_lookup() {
        let mut idx = BacklinkIndex::default();
        assert!(idx.referrers_of("Agents/@/topics/rust").is_empty());

        idx.add_edge("Agents/@/topics/rust", "Agents/@/notes/memo.md");
        idx.add_edge("Agents/@/topics/rust", "Actions/release.md");
        // A duplicate insert is idempotent (a referrer lists once).
        idx.add_edge("Agents/@/topics/rust", "Agents/@/notes/memo.md");
        idx.add_edge("Lang/rust", "Agents/@/notes/memo.md");
        assert_eq!(
            idx.referrers_of("Agents/@/topics/rust"),
            vec!["Actions/release.md", "Agents/@/notes/memo.md"]
        );

        idx.remove_edge("Agents/@/topics/rust", "Actions/release.md");
        assert_eq!(
            idx.referrers_of("Agents/@/topics/rust"),
            vec!["Agents/@/notes/memo.md"]
        );
        // Removing the last referrer drops the target entry entirely.
        idx.remove_edge("Agents/@/topics/rust", "Agents/@/notes/memo.md");
        assert!(idx.referrers_of("Agents/@/topics/rust").is_empty());
        // Removing an unknown edge is a no-op.
        idx.remove_edge("Agents/@/topics/rust", "Agents/@/notes/memo.md");
        assert_eq!(
            idx.referrers_of("Lang/rust"),
            vec!["Agents/@/notes/memo.md"]
        );
    }

    #[test]
    fn apply_referrer_replaces_and_removes_edges() {
        let edges = |targets: &[&str], bases: &[&str]| ReferrerEdges {
            targets: targets.iter().map(|s| s.to_string()).collect(),
            basenames: bases.iter().map(|s| s.to_string()).collect(),
        };
        let mut sb = ScopeBacklinks::new("jarvis.tony", BOTH);
        sb.apply_referrer(
            "Agents/@/notes/memo.md",
            Some(edges(&["Agents/@/topics/rust"], &["rust"])),
        );
        sb.apply_referrer(
            "Actions/release.md",
            Some(edges(&["Agents/@/topics/rust"], &["rust"])),
        );
        assert_eq!(
            sb.reverse.referrers_of("Agents/@/topics/rust"),
            vec!["Actions/release.md", "Agents/@/notes/memo.md"]
        );
        assert_eq!(
            sb.by_basename["rust"].iter().cloned().collect::<Vec<_>>(),
            vec!["Actions/release.md", "Agents/@/notes/memo.md"]
        );

        // Replacement drops the old target and keeps the basename inversion.
        sb.apply_referrer(
            "Agents/@/notes/memo.md",
            Some(edges(&["Lang/rust"], &["rust"])),
        );
        assert_eq!(
            sb.reverse.referrers_of("Agents/@/topics/rust"),
            vec!["Actions/release.md"]
        );
        assert_eq!(
            sb.reverse.referrers_of("Lang/rust"),
            vec!["Agents/@/notes/memo.md"]
        );

        // Removal cleans up both maps; emptied basename entries disappear.
        sb.apply_referrer("Agents/@/notes/memo.md", None);
        assert!(sb.reverse.referrers_of("Lang/rust").is_empty());
        assert_eq!(
            sb.by_basename["rust"].iter().cloned().collect::<Vec<_>>(),
            vec!["Actions/release.md"]
        );
        sb.apply_referrer("Actions/release.md", None);
        assert!(!sb.by_basename.contains_key("rust"));
        assert!(sb.referrers.is_empty());
    }

    // --- 1.2: compute_out_edges mirrors references_to ---

    /// Whether any link in `content` resolves to `target_clean_path`, one target at a time.
    fn references_to(
        content: &str,
        target_clean_path: &str,
        rendered_scope: &str,
        from: Region,
        resolver: &PathResolver,
        index: &LinkIndex,
    ) -> bool {
        let mut found = false;
        let _ = wikilink::rewrite_links(content, |kind, target| {
            let stripped = wikilink::strip_target(kind, target, rendered_scope, resolver);
            let clean = stripped.as_deref().unwrap_or(target);
            found |= wikilink::resolve_target_from(index, clean, from)
                .is_some_and(|entry| entry.clean_path == target_clean_path);
            Ok::<_, MuninnError>(None)
        });
        found
    }

    /// For every scenario content, the out-edge set must contain exactly the
    /// targets `references_to` confirms, for every candidate target.
    fn assert_edges_match(
        content: &str,
        idx: &LinkIndex,
        resolver: &PathResolver,
        scope: &str,
        candidates: &[&str],
    ) {
        let edges = compute_out_edges(content, scope, resolver, idx);
        for target in candidates {
            assert_eq!(
                edges.contains(*target),
                references_to(
                    content,
                    target,
                    scope,
                    Region::InsideAgentsFolder,
                    resolver,
                    idx
                ),
                "target {target} in {content:?}"
            );
        }
    }

    #[test]
    fn compute_out_edges_matches_references_to_on_every_link_form() {
        let tmp = fixture_vault();
        let r = test_resolver(tmp.path());
        let idx = bare_index(&[
            ("Agents/@/topics/rust.md", Region::InsideAgentsFolder),
            ("Actions/release.md", Region::OutsideAgentsFolder),
        ]);
        let candidates = [
            "Agents/@/topics/rust",
            "Actions/release",
            "Lang/rust",
            "Agents/@/topics/other",
        ];
        for content in [
            "see [[rust.fb38eb5891dde5f0]]",
            "see [[rust]]",
            "see [[rust.fb38eb5891dde5f0|the Rust note]] and [[rust.fb38eb5891dde5f0#install]]",
            "embed ![[rust.fb38eb5891dde5f0]]",
            "[doc](Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md)",
            "shared markdown [r](Actions/release.md)",
            "[[rust.md]] and ![[rust.md#install]] and [[rust.md|alias]]",
            // A frontmatter-style property line: the byte scan finds links
            // anywhere in the file, properties included.
            "---\nrelated: \"[[rust.fb38eb5891dde5f0]]\"\n---\nno body links",
            "no links here",
            "[[ghost]] and [g](ghost.md)",
        ] {
            assert_edges_match(content, &idx, &r, "jarvis.tony", &candidates);
        }
        assert!(
            compute_out_edges("see [[rust.fb38eb5891dde5f0]]", "jarvis.tony", &r, &idx)
                .contains("Agents/@/topics/rust")
        );
        assert!(compute_out_edges("no links here", "jarvis.tony", &r, &idx).is_empty());
    }

    #[test]
    fn stored_bare_names_stay_in_the_personal_vault() {
        let tmp = TempDir::new().unwrap();
        let r = test_resolver(tmp.path());
        let idx = bare_index(&[
            ("Agents/@/topics/rust.md", Region::InsideAgentsFolder),
            ("Lang/rust.md", Region::OutsideAgentsFolder),
        ]);
        let edges = compute_out_edges("[[rust]]", "jarvis.tony", &r, &idx);
        assert!(!edges.contains("Agents/@/topics/rust"));
        assert!(edges.contains("Lang/rust"));
        // A qualified link selects the shared entry.
        let edges = compute_out_edges("[[Lang/rust]]", "jarvis.tony", &r, &idx);
        assert!(edges.contains("Lang/rust"));
        assert!(!edges.contains("Agents/@/topics/rust"));
    }

    #[test]
    fn compute_out_edges_dangling_produces_nothing_but_keys_the_basename() {
        let tmp = TempDir::new().unwrap();
        let r = test_resolver(tmp.path());
        let idx = bare_index(&[("Agents/@/topics/rust.md", Region::InsideAgentsFolder)]);
        assert!(
            compute_out_edges("[[ghost]] and [g](ghost.md)", "jarvis.tony", &r, &idx).is_empty()
        );
        // ...but the dangling basename is still a shift key, so a later
        // membership change recomputes this note.
        let (edges, _) = compute_link_edges(
            "[[ghost]]",
            "jarvis.tony",
            Region::InsideAgentsFolder,
            &r,
            &idx,
        );
        assert!(edges.basenames.contains("ghost"));
    }

    // --- 2.1/2.2: eager build, query seam ---

    /// The pre-index computation: a full content scan per target, as the
    /// correctness oracle.
    fn scan_backlinks(storage: &Storage, scope: &str, target_clean: &str) -> Vec<String> {
        let resolver = storage.resolver();
        let index = storage.build_link_index(scope, BOTH).unwrap();
        let mut out = BTreeSet::new();
        for referrer in storage.list_visible(scope, BOTH).unwrap() {
            let Ok(physical) = resolver.resolve(scope, &referrer) else {
                continue;
            };
            let Ok(content) = storage.read(&physical) else {
                continue;
            };
            let from = resolver.detect_region(&referrer);
            if references_to(&content, target_clean, scope, from, resolver, &index) {
                out.insert(referrer.as_str().to_string());
            }
        }
        out.into_iter().collect()
    }

    #[test]
    fn build_matches_scan_on_fixture_vault() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        engine.warm();
        let storage = {
            let resolver = test_resolver(tmp.path());
            let locks = std::sync::Arc::new(
                crate::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        };
        for scope in ["jarvis.tony", "jarvis.sam"] {
            // Every visible note as a target, plus a non-target.
            let mut targets: Vec<String> = storage
                .list_visible(scope, BOTH)
                .unwrap()
                .iter()
                .map(|p| {
                    p.as_str()
                        .strip_suffix(".md")
                        .unwrap_or(p.as_str())
                        .to_string()
                })
                .collect();
            targets.push("Agents/@/topics/missing".to_string());
            for target in targets {
                assert_eq!(
                    engine.backlinks(scope, &target),
                    scan_backlinks(&storage, scope, &target),
                    "scope {scope} target {target}"
                );
            }
        }

        // The spec scenarios, explicitly.
        assert_eq!(
            engine.backlinks("jarvis.tony", "Agents/@/topics/rust"),
            vec!["Agents/@/notes/md.md", "Agents/@/notes/memo.md"]
        );
        // Under sam (no own-scope rust) the shared referrer resolves to
        // Lang/rust instead.
        assert_eq!(
            engine.backlinks("jarvis.sam", "Lang/rust"),
            vec!["Actions/release.md", "Agents/@/notes/smemo.md"]
        );
        // Dangling links contribute nothing.
        assert!(
            engine
                .backlinks("jarvis.tony", "Agents/@/notes/ghost")
                .is_empty()
        );
    }

    #[cfg(feature = "distributed")]
    #[test]
    fn vault_warmup_reads_shared_notes_once_and_resolves_links_per_scope() {
        let tmp = fixture_vault();
        tmp.child("Agents/team/plan.0123456789abcdef.md")
            .write_str("see [[Lang/rust]]")
            .unwrap();
        let channels = crate::channels::ChannelSet::parse(
            r#"{"channels":[{"path":"Agents/team","read":[{"agent":"jarvis","user":"tony"}]}]}"#,
            &Scheme::parse("<agent>.<user>").unwrap(),
            camino::Utf8Path::new("Agents"),
        )
        .unwrap();
        let team = Region::Channel(channels.ids().next().unwrap());
        let resolver = test_resolver(tmp.path()).with_channels(channels);
        let engine = engine_with(resolver, Duration::from_secs(3600), 256);
        engine.warm_vault();
        assert!(engine.is_ready());
        let tony = [BOTH, &[team]].concat();
        for (scope, regions) in [("jarvis.tony", tony.as_slice()), ("jarvis.sam", BOTH)] {
            for target in ["Lang/rust", "Agents/@/topics/rust"] {
                let mut expected = scan_backlinks(&engine.storage, scope, target);
                if regions.contains(&team) && target == "Lang/rust" {
                    expected.push("Agents/team/plan.md".to_string());
                }
                assert_eq!(engine.backlinks_in(scope, regions, target), expected);
            }
        }
        assert_eq!(engine.ingested_count(), 9);
    }

    #[cfg(feature = "distributed")]
    #[test]
    fn vault_warmup_stays_within_the_resident_cap() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 1);
        engine.warm_vault();
        assert_eq!(engine.resident_scope_count(), 1);
        for scope in ["jarvis.sam", "jarvis.tony"] {
            let expected = scan_backlinks(&engine.storage, scope, "Lang/rust");
            assert_eq!(engine.backlinks(scope, "Lang/rust"), expected);
        }
    }

    #[cfg(feature = "distributed")]
    #[test]
    fn failed_vault_warmup_leaves_scopes_to_build_on_demand() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        crate::notes::FAIL_SCANS.set(true);
        engine.warm_vault();
        crate::notes::FAIL_SCANS.set(false);

        let links = || engine.backlinks("jarvis.tony", "Lang/rust");
        assert_eq!(links(), ["Actions/release.md", "Agents/@/notes/memo.md"]);
        let generation = engine.generation.load(Ordering::Acquire);
        let path = test_resolver(tmp.path())
            .resolve("", &VirtualPath::new("Actions/release.md").unwrap())
            .unwrap();
        std::fs::write(path.as_path(), "no links").unwrap();
        engine.on_write("", Region::OutsideAgentsFolder, &path);
        assert_eq!(links(), ["Agents/@/notes/memo.md"]);
        assert_eq!(engine.generation.load(Ordering::Acquire), generation);
        assert!(engine.is_ready());
    }

    #[test]
    fn eager_build_then_first_query_reads_nothing() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        assert!(!engine.is_ready());
        engine.warm();
        assert!(engine.is_ready());
        // tony sees 5 own + 2 shared notes; sam sees 1 own + 2 shared.
        assert_eq!(engine.ingested_count(), 10);
        assert_eq!(engine.resident_scope_count(), 2);

        // The first backlink query is served from the index: no note content
        // is read again, and the result is the full referrer set.
        assert_eq!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .len(),
            2
        );
        assert_eq!(engine.ingested_count(), 10);
        assert_eq!(engine.backlinks("jarvis.sam", "Lang/rust").len(), 2);
        assert_eq!(engine.ingested_count(), 10);

        // A repeated warm stays silent and builds nothing twice.
        engine.warm();
        assert_eq!(engine.ingested_count(), 10);
    }

    #[test]
    fn a_query_before_the_warm_up_builds_only_its_own_scope() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        assert_eq!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .len(),
            2
        );
        assert_eq!(engine.resident_scope_count(), 1);
        assert_eq!(engine.ingested_count(), 7);
        // The warm-up adds the rest without rebuilding what a query already built.
        engine.warm();
        assert_eq!(engine.resident_scope_count(), 2);
        assert_eq!(engine.ingested_count(), 10);
    }

    #[test]
    fn a_write_while_its_scope_is_being_built_is_not_lost() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        let built = engine.build_scope("jarvis.tony", BOTH);
        let resolver = test_resolver(tmp.path());
        let physical = resolver
            .resolve("", &VirtualPath::new("Actions/late.md").unwrap())
            .unwrap();
        std::fs::write(physical.as_path(), "see [[Lang/rust]]").unwrap();
        engine.on_write("", Region::OutsideAgentsFolder, &physical);
        engine
            .state
            .lock()
            .unwrap()
            .scopes
            .insert("jarvis.tony".into(), built);
        assert!(
            engine
                .backlinks("jarvis.tony", "Lang/rust")
                .contains(&"Actions/late.md".to_string())
        );
    }

    #[test]
    fn one_scope_build_serves_private_queries() {
        let tmp = TempDir::new().unwrap();
        tmp.child("Agents/@bot/topics/rust.fb38eb5891dde5f0.md")
            .write_str("the rust note")
            .unwrap();
        tmp.child("Agents/@bot/notes/memo.1234567890abcdef.md")
            .write_str("see [[rust.fb38eb5891dde5f0]]")
            .unwrap();
        let resolver = PathResolver::new(
            tmp.path().canonicalize().unwrap(),
            camino::Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>").unwrap(),
        );
        let storage = Arc::new({
            let locks = std::sync::Arc::new(
                crate::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        });
        let config = RecallConfig {
            backend: RecallBackendKind::Simple,
            watch_debounce: Duration::ZERO,
            regex_scan_byte_cap: usize::MAX,
            max_resident_scopes: 256,
            freshness: Duration::from_secs(3600),
            index_dir: None,
        };
        let engine = BacklinkEngine::new(storage, BOTH.to_vec(), &config);
        engine.warm();
        assert_eq!(
            engine.backlinks("bot", "Agents/@/topics/rust"),
            vec!["Agents/@/notes/memo.md"]
        );
    }

    // --- 2.3: own-write/delete hooks and reconcile ---

    #[test]
    fn own_write_is_reflected_immediately_without_reconcile() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        engine.warm();
        let after_build = engine.ingested_count();

        // A new own-scope note linking the existing target, notified
        // synchronously (as the toolbox does on every write path).
        tmp.child("Agents/@jarvis.tony/notes/fresh.8aafa9abafc050c2.md")
            .write_str("see [[rust.fb38eb5891dde5f0]]")
            .unwrap();
        let resolver = test_resolver(tmp.path());
        let vpath = VirtualPath::new("Agents/@/notes/fresh.md").unwrap();
        let physical = resolver.resolve("jarvis.tony", &vpath).unwrap();
        engine.on_write("jarvis.tony", Region::InsideAgentsFolder, &physical);

        assert_eq!(engine.ingested_count(), after_build + 1);
        let backlinks = engine.backlinks("jarvis.tony", "Agents/@/topics/rust");
        assert!(backlinks.contains(&"Agents/@/notes/fresh.md".to_string()));
    }

    /// Only a qualified pending link follows a managed note when it appears.
    #[test]
    fn membership_shift_repoints_existing_links() {
        let tmp = TempDir::new().unwrap();
        tmp.child("Actions/release.md")
            .write_str("tracks [[rust]]")
            .unwrap();
        tmp.child("Lang/rust.md").write_str("shared rust").unwrap();
        tmp.child("Agents/@jarvis.tony/notes/memo.8dcec29384d554a8.md")
            .write_str("see [[Agents/@/topics/rust]]")
            .unwrap();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        engine.warm();

        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Actions/release.md"]
        );

        tmp.child("Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md")
            .write_str("own rust")
            .unwrap();
        let resolver = test_resolver(tmp.path());
        let physical = resolver
            .resolve(
                "jarvis.tony",
                &VirtualPath::new("Agents/@/topics/rust.md").unwrap(),
            )
            .unwrap();
        engine.on_write("jarvis.tony", Region::InsideAgentsFolder, &physical);
        assert_eq!(
            engine.backlinks("jarvis.tony", "Agents/@/topics/rust"),
            vec!["Agents/@/notes/memo.md"]
        );
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Actions/release.md"]
        );

        std::fs::remove_file(physical.as_path()).unwrap();
        engine.on_delete("jarvis.tony", Region::InsideAgentsFolder, &physical);
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Actions/release.md"]
        );
        assert!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .is_empty()
        );
    }

    /// A shared write updates every resident scope, each resolving the shared
    /// note's links under its own visible set.
    #[test]
    fn shared_write_updates_every_resident_scope() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        engine.warm();
        // Rewrite the shared note to link sam's own note and Lang/rust.
        tmp.child("Actions/release.md")
            .write_str("tracks [[smemo.da1aa2222b987e45]] and [[Lang/rust]]")
            .unwrap();
        let resolver = test_resolver(tmp.path());
        let physical = resolver
            .resolve("", &VirtualPath::new("Actions/release.md").unwrap())
            .unwrap();
        engine.on_write("jarvis.sam", Region::OutsideAgentsFolder, &physical);

        assert!(
            engine
                .backlinks("jarvis.sam", "Agents/@/notes/smemo")
                .is_empty()
        );
        // Under sam, Lang/rust keeps its existing own referrer too.
        assert_eq!(
            engine.backlinks("jarvis.sam", "Lang/rust"),
            vec!["Actions/release.md", "Agents/@/notes/smemo.md"]
        );
        // Under tony, `[[smemo.da1aa2222b987e45]]` is not sam's note: it dangles (the
        // suffix does not match tony's scope), so only the Lang/rust edge lands.
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Actions/release.md", "Agents/@/notes/memo.md"]
        );
    }

    #[test]
    fn external_edit_is_picked_up_by_the_stat_diff_reconcile() {
        let tmp = fixture_vault();
        // Freshness zero: every query reconciles by stat-diff (no watcher).
        let engine = engine_over(&tmp, Duration::ZERO, 256);
        engine.warm();
        assert!(
            !engine
                .backlinks("jarvis.tony", "Lang/rust")
                .contains(&"Agents/@/notes/plain.md".to_string())
        );

        // An external edit adds a link (as Obsidian would).
        let edited = tmp
            .path()
            .join("Agents/@jarvis.tony/notes/plain.c40ab8fd4093e52e.md");
        std::fs::write(&edited, "now links [[Lang/rust]]").unwrap();
        set_mtime(&edited, 9_000);

        // A shared note may not link into a scope, so the release note's
        // [[rust]] resolves to Lang/rust under tony as well.
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec![
                "Actions/release.md",
                "Agents/@/notes/memo.md",
                "Agents/@/notes/plain.md"
            ]
        );
    }

    #[test]
    fn external_delete_is_picked_up_by_the_stat_diff_reconcile() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::ZERO, 256);
        engine.warm();
        assert_eq!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .len(),
            2
        );

        std::fs::remove_file(
            tmp.path()
                .join("Agents/@jarvis.tony/notes/memo.8dcec29384d554a8.md"),
        )
        .unwrap();
        assert_eq!(
            engine.backlinks("jarvis.tony", "Agents/@/topics/rust"),
            vec!["Agents/@/notes/md.md"]
        );
        // And the memo's edge to Lang/rust is gone too.
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Actions/release.md"]
        );
    }

    /// An external membership change shifts resolution the same way a
    /// server-side one does, within the reconcile window.
    #[test]
    fn external_creation_does_not_capture_personal_links() {
        let tmp = TempDir::new().unwrap();
        tmp.child("Agents/@jarvis.tony/notes/memo.8dcec29384d554a8.md")
            .write_str("tracks [[rust]]")
            .unwrap();
        tmp.child("Lang/rust.md").write_str("shared rust").unwrap();
        let engine = engine_over(&tmp, Duration::ZERO, 256);
        engine.warm();
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Agents/@/notes/memo.md"]
        );

        tmp.child("Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md")
            .write_str("own rust")
            .unwrap();
        assert!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .is_empty()
        );
        assert_eq!(
            engine.backlinks("jarvis.tony", "Lang/rust"),
            vec!["Agents/@/notes/memo.md"]
        );
    }

    /// A watcher event must reach every scope index, not just the one the next
    /// query happens to touch.
    #[test]
    fn a_watcher_event_is_not_consumed_by_another_scopes_query() {
        let tmp = fixture_vault();
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        engine.warm();
        assert!(
            engine
                .backlinks("jarvis.sam", "Agents/@/notes/smemo")
                .is_empty()
        );

        let note = tmp
            .path()
            .join("Agents/@jarvis.sam/notes/new.dc89e6e0d3578386.md");
        std::fs::write(&note, "see [[smemo.da1aa2222b987e45]]").unwrap();
        engine.mark_dirty();
        engine.backlinks("jarvis.tony", "Agents/@/topics/rust");
        assert_eq!(
            engine.backlinks("jarvis.sam", "Agents/@/notes/smemo"),
            vec!["Agents/@/notes/new.md"]
        );
    }

    #[test]
    fn watcher_marks_the_engine_dirty_for_the_next_query() {
        let tmp = TempDir::new().unwrap();
        tmp.child("Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md")
            .write_str("rust")
            .unwrap();
        tmp.child("Agents/@jarvis.tony/notes/watcher.33c96b2ae7d41910.md")
            .write_str("no links yet")
            .unwrap();
        // Long freshness: only the watcher's dirty flag can force a reconcile.
        let engine = engine_over(&tmp, Duration::from_secs(3600), 256);
        engine.start_watcher();
        engine.warm();
        assert!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .is_empty()
        );

        // An external edit (as Obsidian would) adds a link.
        std::fs::write(
            tmp.path()
                .join("Agents/@jarvis.tony/notes/watcher.33c96b2ae7d41910.md"),
            "now links [[rust.fb38eb5891dde5f0]]",
        )
        .unwrap();

        // The watcher fires asynchronously; poll within the reconcile window.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let got = engine.backlinks("jarvis.tony", "Agents/@/topics/rust");
            if got == vec!["Agents/@/notes/watcher.md".to_string()] {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watcher-driven reconcile did not pick up the external edit: {got:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // --- 2.4: residency / eviction ---

    #[test]
    fn resident_scopes_never_exceed_the_cap() {
        let tmp = TempDir::new().unwrap();
        const SCOPES: usize = 4;
        const MAX_RESIDENT: usize = 2;
        for s in 0..SCOPES {
            let scope = format!("jarvis.user{s}");
            tmp.child(format!("Agents/@{scope}/topics/target.0{s:015x}.md"))
                .write_str("the target")
                .unwrap();
            tmp.child(format!("Agents/@{scope}/notes/ref.1{s:015x}.md"))
                .write_str(&format!("links [[target.0{s:015x}]]"))
                .unwrap();
        }
        let engine = engine_over(&tmp, Duration::from_secs(3600), MAX_RESIDENT);
        engine.warm();

        for s in 0..SCOPES {
            let scope = format!("jarvis.user{s}");
            assert_eq!(
                engine.backlinks(&scope, "Agents/@/topics/target"),
                vec!["Agents/@/notes/ref.md".to_string()],
                "scope {scope} must see exactly its own referrer"
            );
            assert!(
                engine.resident_scope_count() <= MAX_RESIDENT,
                "resident scopes {} exceed the cap {MAX_RESIDENT} after querying {scope}",
                engine.resident_scope_count()
            );
        }
    }

    // --- 4.1: persistent index (MUNINN_RECALL_INDEX_DIR) ---

    /// Every regular file under `root`, recursively, sorted.
    fn walk_files(root: &std::path::Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    /// An engine over `vault`, optionally persisting under `index_dir`. The
    /// freshness window is an hour and no watcher runs, so the only reconciles
    /// are the ones a test triggers — which makes `ingested_count` an exact
    /// count of the note bodies the engine chose to read.
    #[cfg(feature = "recall-tantivy")]
    fn persisted_engine(
        vault: &std::path::Path,
        index_dir: Option<&std::path::Path>,
        max_resident: usize,
        scheme: &str,
    ) -> BacklinkEngine {
        persisted_engine_as(vault, index_dir, max_resident, scheme, false)
    }

    /// `persisted_engine`, optionally over a catalog read view as Search opens.
    #[cfg(feature = "recall-tantivy")]
    fn persisted_engine_as(
        vault: &std::path::Path,
        index_dir: Option<&std::path::Path>,
        max_resident: usize,
        scheme: &str,
        _read_view: bool,
    ) -> BacklinkEngine {
        let resolver = PathResolver::new(
            vault.canonicalize().unwrap(),
            camino::Utf8PathBuf::from("Agents"),
            Scheme::parse(scheme).unwrap(),
        );
        #[cfg(feature = "distributed")]
        let resolver = if _read_view {
            resolver.into_read_view().unwrap()
        } else {
            resolver
        };
        let storage = Arc::new({
            let locks = std::sync::Arc::new(
                crate::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        });
        let config = RecallConfig {
            backend: RecallBackendKind::Simple,
            watch_debounce: Duration::from_secs(3600),
            regex_scan_byte_cap: usize::MAX,
            max_resident_scopes: max_resident,
            freshness: Duration::from_secs(3600),
            index_dir: index_dir.map(|p| p.to_path_buf()),
        };
        BacklinkEngine::new(storage, BOTH.to_vec(), &config)
    }

    /// The fingerprint directories currently present under an index dir.
    #[cfg(feature = "recall-tantivy")]
    fn fingerprint_dirs(index_dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(index_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn restart_over_an_unchanged_vault_reindexes_nothing() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();

        let cold = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        cold.warm();
        assert_eq!(cold.ingested_count(), 10, "the cold build reads every note");
        let before = cold.backlinks("jarvis.tony", "Agents/@/topics/rust");
        drop(cold);

        let warm = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        warm.warm();
        assert_eq!(
            warm.ingested_count(),
            0,
            "a restart over an unchanged vault must not reindex any note"
        );
        let after = warm.backlinks("jarvis.tony", "Agents/@/topics/rust");
        assert_eq!(before, after);
        assert_eq!(after.len(), 2);
        // Cross-scope isolation survives persistence.
        assert!(
            warm.backlinks("jarvis.tony", "Agents/@/notes/smemo")
                .is_empty()
        );
    }

    /// Reopening an unchanged vault must not rewrite any snapshot file: needless
    /// rewrites wear out SD cards.
    #[cfg(all(unix, feature = "recall-tantivy"))]
    #[test]
    fn reopening_an_unchanged_vault_rewrites_no_snapshot() {
        use std::os::unix::fs::MetadataExt;
        let vault = fixture_vault();
        // Several ID links in one note would expose an unstable record order.
        let mut hub = String::new();
        for n in 1..=6 {
            let id = format!("{n}{}", "0".repeat(15));
            vault
                .child(format!("Agents/@jarvis.tony/topics/t{n}.{id}.md"))
                .write_str("target")
                .unwrap();
            hub.push_str(&format!("[[t{n}.{id}]] "));
        }
        vault
            .child("Agents/@jarvis.tony/notes/hub.c0ffee0000000000.md")
            .write_str(&hub)
            .unwrap();
        let index = TempDir::new().unwrap();
        let identity = |root: &std::path::Path| -> Vec<(PathBuf, u64)> {
            walk_files(root)
                .into_iter()
                .map(|p| {
                    let ino = std::fs::metadata(&p).unwrap().ino();
                    (p, ino)
                })
                .collect()
        };

        persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>").warm();
        let before = identity(index.path());
        assert!(!before.is_empty(), "the cold build persists snapshots");

        persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>").warm();
        assert_eq!(
            identity(index.path()),
            before,
            "an unchanged snapshot is not rewritten"
        );

        // A real edit still reaches disk.
        let note = vault
            .path()
            .join("Agents/@jarvis.tony/notes/plain.c40ab8fd4093e52e.md");
        std::fs::write(&note, "now links [[Lang/go]]").unwrap();
        persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>").warm();
        assert_ne!(
            identity(index.path()),
            before,
            "a changed snapshot is rewritten"
        );
    }

    /// Search reopens every view on each sync but rarely answers a backlink query,
    /// so its views neither inherit nor write backlink snapshots.
    #[cfg(feature = "distributed")]
    #[test]
    fn a_read_view_drops_inherited_snapshots_and_builds_on_demand() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();
        let saved = || {
            walk_files(index.path())
                .iter()
                .any(|p| p.components().any(|c| c.as_os_str() == "backlinks"))
        };
        persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>").warm();
        assert!(saved(), "a standalone index persists its backlinks");

        let view = persisted_engine_as(vault.path(), Some(index.path()), 1, "<agent>.<user>", true);
        assert!(!saved());
        assert_eq!(
            view.backlinks("jarvis.tony", "Agents/@/topics/rust").len(),
            2
        );
        assert_eq!(view.backlinks("jarvis.sam", "Lang/rust").len(), 2);
        assert_eq!(view.resident_scope_count(), 1);
        assert!(!saved(), "neither a build nor an eviction writes to a view");
    }

    /// A scope whose first query adds a readable channel must not rebuild from
    /// scratch on every restart: the eager build reuses the region set its
    /// snapshot was taken over.
    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn restart_reuses_a_snapshot_that_includes_channels() {
        let vault = fixture_vault();
        vault
            .child("Agents/team/plan.0123456789abcdef.md")
            .write_str("see [[Lang/rust]]")
            .unwrap();
        let index = TempDir::new().unwrap();
        let engine = || {
            let scheme = Scheme::parse("<agent>.<user>").unwrap();
            let channels = crate::channels::ChannelSet::parse(
                r#"{"channels":[{"path":"Agents/team","read":[{"agent":"jarvis","user":"tony"}]}]}"#, &scheme,
                camino::Utf8Path::new("Agents"),
            )
            .unwrap();
            let resolver = PathResolver::new(
                vault.path().canonicalize().unwrap(),
                camino::Utf8PathBuf::from("Agents"),
                scheme,
            )
            .with_channels(channels);
            let config = RecallConfig {
                backend: RecallBackendKind::Simple,
                watch_debounce: Duration::from_secs(3600),
                regex_scan_byte_cap: usize::MAX,
                max_resident_scopes: 256,
                freshness: Duration::from_secs(3600),
                index_dir: Some(index.path().to_path_buf()),
            };
            let storage = Arc::new({
                let locks = std::sync::Arc::new(
                    crate::write_locks::WriteLocks::new(
                        &std::env::temp_dir()
                            .join(format!("muninn-test-locks-{}", std::process::id())),
                        256,
                    )
                    .unwrap(),
                );
                Storage::new(resolver, true, false, &[], locks)
            });
            BacklinkEngine::new(storage, BOTH.to_vec(), &config)
        };
        let tony = [
            Region::InsideAgentsFolder,
            Region::OutsideAgentsFolder,
            Region::Channel(crate::channels::ChannelId(0)),
        ];

        let cold = engine();
        cold.warm();
        let before = cold.backlinks_in("jarvis.tony", &tony, "Lang/rust");
        assert!(before.contains(&"Agents/team/plan.md".to_string()));
        drop(cold);

        let warm = engine();
        warm.warm();
        let after = warm.backlinks_in("jarvis.tony", &tony, "Lang/rust");
        assert_eq!(before, after);
        assert_eq!(
            warm.ingested_count(),
            0,
            "a restart must not reindex any note"
        );
    }

    /// Everything that changed while the server was down is reconciled on the
    /// next start, and only that.
    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn membership_changes_while_down_revalidate_links() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();

        let cold = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        cold.warm();
        assert!(
            cold.backlinks("jarvis.tony", "Agents/@/notes/memo")
                .is_empty()
        );
        drop(cold);

        // While "down": one note added (linking memo), one edited, one deleted.
        vault
            .child("Agents/@jarvis.tony/topics/traits.383d24a2011d14ac.md")
            .write_str("Traits describe shared behaviour, see [[memo.8dcec29384d554a8]].")
            .unwrap();
        let edited = vault
            .path()
            .join("Agents/@jarvis.tony/topics/rust.fb38eb5891dde5f0.md");
        std::fs::write(&edited, "The borrow checker now also mentions lifetimes.").unwrap();
        // An explicit mtime so the change is visible even on a coarse clock.
        set_mtime(&edited, 9_000);
        std::fs::remove_file(
            vault
                .path()
                .join("Agents/@jarvis.tony/notes/md.4627206139274686.md"),
        )
        .unwrap();

        let warm = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        warm.warm();
        assert_eq!(
            warm.ingested_count(),
            10,
            "a changed ID map requires rechecking stored links"
        );

        // The addition is visible...
        assert_eq!(
            warm.backlinks("jarvis.tony", "Agents/@/notes/memo"),
            vec!["Agents/@/topics/traits.md"]
        );
        // ...and the deleted referrer is gone.
        let rust = warm.backlinks("jarvis.tony", "Agents/@/topics/rust");
        assert!(!rust.contains(&"Agents/@/notes/md.md".to_string()));
        assert_eq!(rust, vec!["Agents/@/notes/memo.md"]);
    }

    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn old_link_parser_snapshots_are_discarded_even_for_unchanged_files() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();
        let open = || persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        open().warm();
        for file in walk_files(index.path()) {
            if file.file_name().is_some_and(|n| n == SNAPSHOT_FILE) {
                let mut snap: ScopeSnapshot =
                    serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                snap.version = 7;
                for note in &mut snap.notes {
                    note.targets.clear();
                }
                std::fs::write(file, serde_json::to_vec(&snap).unwrap()).unwrap();
            }
        }
        let engine = open();
        engine.warm();
        assert_eq!(engine.ingested_count(), 10);
        assert_eq!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .len(),
            2
        );
    }

    /// A damaged snapshot is discarded rather than trusted or fatal.
    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn a_corrupted_persisted_index_is_wiped_and_rebuilt() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();

        let cold = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        cold.warm();
        let before = cold.backlinks("jarvis.tony", "Agents/@/topics/rust");
        drop(cold);

        // Overwrite every snapshot with garbage.
        let mut corrupted = 0usize;
        for file in walk_files(index.path()) {
            if file.file_name().is_some_and(|n| n == "index.json") {
                std::fs::write(&file, b"not json").unwrap();
                corrupted += 1;
            }
        }
        assert_eq!(corrupted, 2, "one snapshot per scope: {corrupted}");

        let warm = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        warm.warm();
        assert_eq!(
            warm.ingested_count(),
            10,
            "a corrupted index must be rebuilt from the vault in full"
        );
        assert_eq!(
            warm.backlinks("jarvis.tony", "Agents/@/topics/rust"),
            before
        );
        // Every rebuilt directory is still claimed by its own scope.
        let markers = walk_files(index.path())
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "region.id"))
            .count();
        assert_eq!(markers, 2, "one identity marker per scope");
    }

    /// A configuration change that alters what gets indexed lands on a
    /// different fingerprint, so the previous snapshot is neither reused nor
    /// left on disk.
    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn a_changed_scheme_invalidates_and_removes_the_persisted_index() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();

        let first = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<user>");
        first.warm();
        drop(first);
        let before = fingerprint_dirs(index.path());
        assert_eq!(before.len(), 1, "one fingerprint directory: {before:?}");

        // A different scheme shapes the indexed view, so the fingerprint
        // changes and the stale directory is pruned.
        let second = persisted_engine(vault.path(), Some(index.path()), 256, "<agent>.<person>");
        second.warm();
        let after = fingerprint_dirs(index.path());
        assert_eq!(
            after.len(),
            1,
            "the stale fingerprint must be gone: {after:?}"
        );
        assert_ne!(before, after);
        assert!(
            second.ingested_count() > 0,
            "the new fingerprint must be built from the vault"
        );
        assert!(
            second
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .contains(&"Agents/@/notes/memo.md".to_string()),
            "results must be correct under the new fingerprint"
        );
    }

    /// With persistence on, re-residence after eviction is a reopen plus a
    /// stat-diff, not a recompute.
    #[cfg(feature = "recall-tantivy")]
    #[test]
    fn re_resident_scopes_reopen_instead_of_recomputing() {
        let vault = fixture_vault();
        let index = TempDir::new().unwrap();
        // One resident scope, so each cross-scope query evicts the other.
        let engine = persisted_engine(vault.path(), Some(index.path()), 1, "<agent>.<user>");
        engine.warm();
        let after_build = engine.ingested_count();
        assert_eq!(after_build, 10);

        for _ in 0..3 {
            let tony = engine.backlinks("jarvis.tony", "Agents/@/topics/rust");
            assert_eq!(tony.len(), 2, "tony's edges survive the round trip");
            let sam = engine.backlinks("jarvis.sam", "Lang/rust");
            assert_eq!(sam.len(), 2, "sam's edges survive the round trip");
            assert!(engine.resident_scope_count() <= 1);
        }
        assert_eq!(
            engine.ingested_count(),
            after_build,
            "re-residence must reopen the persisted index, not recompute the scope"
        );
    }

    // --- 4.2: nothing is written without a configured directory ---

    /// Persistence is opt-in: with no index directory the engine writes nothing
    /// outside the vault (and nothing inside it either).
    #[test]
    fn without_an_index_dir_nothing_is_written_to_disk() {
        let vault = fixture_vault();
        let scratch = TempDir::new().unwrap();
        let engine = engine_over(&vault, Duration::from_secs(3600), 256);
        engine.warm();
        assert_eq!(
            engine
                .backlinks("jarvis.tony", "Agents/@/topics/rust")
                .len(),
            2
        );
        assert!(
            walk_files(scratch.path()).is_empty(),
            "an unconfigured engine must not write index files anywhere"
        );
        assert_eq!(
            walk_files(vault.path()).len(),
            8,
            "the vault holds exactly its fixture notes — no index artifacts"
        );
    }

    #[test]
    fn adding_a_managed_note_does_not_reparse_unrelated_notes() {
        let vault = fixture_vault();
        let engine = engine_over(&vault, Duration::from_secs(3600), 256);
        engine.warm();
        let before = engine.ingested_count();

        vault
            .child("Agents/@jarvis.tony/diary/2026-12-20.1111222233334444.md")
            .write_str("Fresh diary entry.")
            .unwrap();
        engine.mark_dirty();

        let _ = engine.backlinks("jarvis.tony", "Agents/@/topics/rust");
        assert_eq!(
            engine.ingested_count() - before,
            1,
            "adding one managed note must only parse that note, not the entire vault"
        );
    }

    #[test]
    fn renaming_a_managed_note_only_reparses_its_referrers() {
        let vault = TempDir::new().unwrap();
        vault
            .child("Agents/@jarvis.tony/topics/target.fb38eb5891dde5f0.md")
            .write_str("Target content.")
            .unwrap();
        vault
            .child("Agents/@jarvis.tony/topics/referrer.f6b71d0a9cd8da6d.md")
            .write_str("See [[target.fb38eb5891dde5f0]].")
            .unwrap();
        vault
            .child("Agents/@jarvis.tony/topics/unrelated.d0d6bec94b803d83.md")
            .write_str("No links here.")
            .unwrap();
        vault
            .child("Actions/shared.md")
            .write_str("Personal note outside Agents.")
            .unwrap();

        let engine = engine_over(&vault, Duration::from_secs(3600), 256);
        engine.warm();
        let before = engine.ingested_count();

        std::fs::rename(
            vault
                .path()
                .join("Agents/@jarvis.tony/topics/target.fb38eb5891dde5f0.md"),
            vault
                .path()
                .join("Agents/@jarvis.tony/topics/moved.fb38eb5891dde5f0.md"),
        )
        .unwrap();
        engine.mark_dirty();

        let links = engine.backlinks("jarvis.tony", "Agents/@/topics/moved");
        assert_eq!(links, vec!["Agents/@/topics/referrer.md"]);
        assert_eq!(
            engine.ingested_count() - before,
            2,
            "renaming one managed note must only reparse the moved note and its referrer"
        );
    }
}
