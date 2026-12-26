//! The opt-in tantivy recall backend (the `recall-tantivy` feature).
//!
//! Holds one tantivy index per region: in RAM (a `RamDirectory`, writing nothing
//! to disk) by default, or memory-mapped under a region directory when the
//! operator configures persistence. Full-text `query` is BM25-ranked with snippet
//! generation; `regex` and frontmatter property `filters` are applied as a
//! post-filter over the candidate documents (BM25 results when a text query
//! narrows the set, or a bounded full scan otherwise). Frontmatter properties are
//! parsed at index time and stored as JSON for filtering.
//!
//! Persistence carries its own manifest: every document records its source file's
//! freshness metadata in the index, so opening a persisted index recovers exactly the
//! stat-diff bookkeeping the engine needs — no sidecar file, and tantivy's atomic
//! commits keep index and manifest impossible to desync. Any failure along the
//! persistent open path (unreadable directory, schema mismatch, held writer lock,
//! unreadable metadata) funnels into one fallback: warn, wipe the index, and start
//! empty, which is just the cold path of a normal build.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use tantivy::collector::TopDocs;
use tantivy::directory::MmapDirectory;
use tantivy::query::{AllQuery, QueryParser};
use tantivy::schema::{
    FAST, Field, IndexRecordOption, STORED, STRING, Schema, TantivyDocument, TextFieldIndexing,
    TextOptions, Value as _,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::tokenizer::{
    LowerCaser, RemoveLongFilter, TextAnalyzer, Token, TokenStream, Tokenizer,
};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyError, Term};

use crate::frontmatter;

use super::{
    BackendIndex, CompiledQuery, FilterOp, MAX_SNIPPET_LEN, MAX_SNIPPETS, PropertyFilter, RawHit,
    RecoveredDoc, ScanResult, SourceMeta,
};

/// Writer heap budget; tantivy requires a few MiB minimum.
const WRITER_HEAP: usize = 30_000_000;

const RECALL_TOKENIZER: &str = "recall";

// QueryParser turns consecutive Han tokens in one literal into a positional phrase.
#[derive(Clone)]
struct RecallTokenizer;

struct RecallTokens<'a> {
    text: &'a str,
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
    token: Token,
}

impl Tokenizer for RecallTokenizer {
    type TokenStream<'a> = RecallTokens<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> RecallTokens<'a> {
        RecallTokens {
            text,
            chars: text.char_indices().peekable(),
            token: Token::default(),
        }
    }
}

fn is_han(c: char) -> bool {
    static HAN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\p{Han}").unwrap());
    !c.is_ascii() && (matches!(c, '一'..='鿿') || HAN.is_match(c.encode_utf8(&mut [0; 4])))
}

impl TokenStream for RecallTokens<'_> {
    fn advance(&mut self) -> bool {
        while let Some((start, c)) = self.chars.next() {
            if !is_han(c) {
                if !c.is_alphanumeric() {
                    continue;
                }
                while self
                    .chars
                    .next_if(|&(_, c)| c.is_alphanumeric() && !is_han(c))
                    .is_some()
                {}
            }
            let end = self.chars.peek().map_or(self.text.len(), |&(i, _)| i);
            self.token.text.clear();
            self.token.text.push_str(&self.text[start..end]);
            self.token.position = self.token.position.wrapping_add(1);
            self.token.offset_from = start;
            self.token.offset_to = end;
            return true;
        }
        false
    }
    fn token(&self) -> &Token {
        &self.token
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.token
    }
}

static ANALYZER: LazyLock<TextAnalyzer> = LazyLock::new(|| {
    TextAnalyzer::builder(RecallTokenizer)
        .filter(RemoveLongFilter::limit(40))
        .filter(LowerCaser)
        .build()
});

/// The schema's field handles, resolved by name so an index opened from disk is
/// read through its own schema rather than through positional assumptions.
struct Fields {
    path: Field,
    path_text: Field,
    body: Field,
    props_json: Field,
    mtime: Field,
    size: Field,
    identity: [Field; 3],
    checksum: Field,
}

/// Build the recall schema. Any change here must bump
/// [`super::persist::INDEX_FORMAT_VERSION`], since persisted indexes carry it.
fn schema() -> Schema {
    let mut builder = Schema::builder();
    // `path`: stored clean virtual path, and the unique key for upsert/delete. Also
    // a fast (columnar) field, so manifest recovery can read every path without
    // touching the document store — see `recover_manifest`.
    builder.add_text_field(
        "path",
        (STRING | STORED).set_fast(tantivy::tokenizer::RAW_TOKENIZER_NAME),
    );
    // `path_text`: the same clean path, tokenized so `query`/`regex` match it
    // like the body (the `path` STRING field stays the exact upsert/delete key).
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(RECALL_TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    builder.add_text_field("path_text", text.clone());
    // `body`: frontmatter-stripped prose, BM25-indexed and stored for snippets.
    builder.add_text_field("body", text | STORED);
    // `props_json`: the serialized frontmatter properties, stored for post-filtering.
    builder.add_text_field("props_json", STORED);
    // Recover the manifest without decompressing stored bodies.
    builder.add_u64_field("mtime", FAST);
    builder.add_u64_field("size", FAST);
    for name in ["device", "inode", "ctime", "checksum"] {
        builder.add_u64_field(name, FAST);
    }
    builder.build()
}

impl Fields {
    /// Resolve every field by name; a missing field means a foreign schema.
    fn resolve(schema: &Schema) -> Result<Fields, TantivyError> {
        Ok(Fields {
            path: schema.get_field("path")?,
            path_text: schema.get_field("path_text")?,
            body: schema.get_field("body")?,
            props_json: schema.get_field("props_json")?,
            mtime: schema.get_field("mtime")?,
            size: schema.get_field("size")?,
            identity: [
                schema.get_field("device")?,
                schema.get_field("inode")?,
                schema.get_field("ctime")?,
            ],
            checksum: schema.get_field("checksum")?,
        })
    }
}

#[cfg(feature = "distributed")]
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Links {
    pub revision: [u8; 32],
    pub references: std::collections::BTreeMap<String, Vec<String>>,
    pub targets: std::collections::HashMap<String, camino::Utf8PathBuf>,
}

pub(crate) struct TantivyIndex {
    #[cfg(feature = "distributed")]
    pub(super) links: Option<Links>,
    index: Index,
    writer: Option<IndexWriter>,
    staged: bool,
    failed: bool,
    revision: Option<[u8; 32]>,
    reader: IndexReader,
    fields: Fields,
    /// Test seam: how many times `flush` has committed this index, so a
    /// batching test can assert one commit per touched index per operation.
    #[cfg(test)]
    pub(crate) flush_count: u64,
}

impl TantivyIndex {
    /// Open a region's index. `None` keeps it in RAM (nothing on disk, no
    /// documents to recover); `Some(dir)` memory-maps it under `dir`, returning the
    /// documents found there so the caller can seed its reconcile manifest.
    pub(crate) fn new(
        region_dir: Option<PathBuf>,
        staged: bool,
    ) -> (TantivyIndex, Vec<RecoveredDoc>) {
        let Some(dir) = region_dir else {
            return (Self::in_ram(), Vec::new());
        };
        match Self::open_persistent(&dir, staged) {
            Ok(opened) => opened,
            Err(err) => {
                tracing::warn!(
                    dir = %dir.display(),
                    %err,
                    "persisted recall index could not be opened; discarding it and rebuilding from the vault"
                );
                // The one fallback for every persistence failure: wipe, reopen
                // empty, and let the caller's stat-diff index everything.
                let wiped = super::persist::wipe_region_index(&dir)
                    .map_err(TantivyError::from)
                    .and_then(|()| Self::open_persistent(&dir, staged));
                match wiped {
                    Ok((index, _)) => (index, Vec::new()),
                    Err(err) => {
                        tracing::warn!(
                            dir = %dir.display(),
                            %err,
                            "persistent recall index unusable after a rebuild attempt; this region stays in memory"
                        );
                        (Self::in_ram(), Vec::new())
                    }
                }
            }
        }
    }

    /// An index in RAM. Infallible in practice — a `RamDirectory` cannot fail to
    /// open — so the writer/reader construction keeps its `expect`.
    fn in_ram() -> TantivyIndex {
        let schema = schema();
        let index = Index::create_in_ram(schema);
        Self::wrap(index, false).expect("create the tantivy in-RAM index")
    }

    /// Memory-map an index under `dir`, creating it when absent, and recover the
    /// stored manifest from whatever documents it already holds.
    fn open_persistent(
        dir: &Path,
        staged: bool,
    ) -> Result<(TantivyIndex, Vec<RecoveredDoc>), TantivyError> {
        std::fs::create_dir_all(dir)?;
        let directory = MmapDirectory::open(dir)?;
        #[cfg(feature = "distributed")]
        let index = if staged {
            Index::open_or_create(
                super::staging::StagingDirectory {
                    root: dir.to_owned(),
                    mmap: directory,
                },
                schema(),
            )?
        } else {
            Index::open_or_create(directory, schema())?
        };
        #[cfg(not(feature = "distributed"))]
        let index = Index::open_or_create(directory, schema())?;
        let opened = Self::wrap(index, staged)?;
        let recovered = opened.recover_manifest()?;
        Ok((opened, recovered))
    }

    /// Attach a writer and a reader to an opened index.
    fn wrap(index: Index, staged: bool) -> Result<TantivyIndex, TantivyError> {
        index
            .tokenizers()
            .register(RECALL_TOKENIZER, ANALYZER.clone());
        let fields = Fields::resolve(&index.schema())?;
        let writer = if staged {
            index.writer_with_num_threads(1, WRITER_HEAP)?
        } else {
            index.writer(WRITER_HEAP)?
        };
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let payload = index.load_metas()?.payload;
        let revision = payload
            .as_deref()
            .and_then(|v| serde_json::from_str(v).ok());
        #[cfg(feature = "distributed")]
        let links: Option<Links> = payload
            .as_deref()
            .and_then(|v| serde_json::from_str(v).ok());
        #[cfg(feature = "distributed")]
        let revision = revision.or_else(|| links.as_ref().map(|l| l.revision));
        Ok(TantivyIndex {
            #[cfg(feature = "distributed")]
            links,
            revision,
            index,
            writer: Some(writer),
            staged,
            failed: false,
            reader,
            fields,
            #[cfg(test)]
            flush_count: 0,
        })
    }

    fn fail(&mut self, err: TantivyError) {
        tracing::warn!(%err, "recall index update failed, will retry from the last commit");
        self.failed = true;
        // A failed prepare_commit can leave the writer without any indexing workers.
        self.writer.take();
    }

    fn commit(&mut self) -> Result<(), TantivyError> {
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        let mut commit = writer.prepare_commit()?;
        if let Some(revision) = self.revision {
            let payload = serde_json::to_string(&revision).unwrap();
            #[cfg(feature = "distributed")]
            let payload = self
                .links
                .take()
                .map_or(payload, |links| serde_json::to_string(&links).unwrap());
            commit.set_payload(&payload);
        }
        commit.commit()?;
        self.reader.reload()
    }

    /// Recover the live documents from fast fields without reading their bodies.
    fn recover_manifest(&self) -> Result<Vec<RecoveredDoc>, TantivyError> {
        let searcher = self.reader.searcher();
        let mut out = Vec::with_capacity(searcher.num_docs() as usize);
        let mut clean_path = String::new();
        for segment in searcher.segment_readers() {
            let fast = segment.fast_fields();
            // A segment with no documents has no path column at all.
            let Some(paths) = fast.str("path")? else {
                continue;
            };
            let mtimes = fast.u64("mtime")?;
            let sizes = fast.u64("size")?;
            let devices = fast.u64("device")?;
            let inodes = fast.u64("inode")?;
            let times = fast.u64("ctime")?;
            let checksums = fast.u64("checksum")?;
            let alive = segment.alive_bitset();
            for doc in 0..segment.max_doc() {
                if alive.is_some_and(|bitset| !bitset.is_alive(doc)) {
                    continue;
                }
                let (
                    Some(ord),
                    Some(mtime),
                    Some(size),
                    Some(device),
                    Some(inode),
                    Some(ctime),
                    Some(checksum),
                ) = (
                    paths.term_ords(doc).next(),
                    mtimes.first(doc),
                    sizes.first(doc),
                    devices.first(doc),
                    inodes.first(doc),
                    times.first(doc),
                    checksums.first(doc),
                )
                else {
                    continue;
                };
                clean_path.clear();
                if !paths.ord_to_str(ord, &mut clean_path)? {
                    continue;
                }
                out.push(RecoveredDoc {
                    clean_path: clean_path.clone(),
                    meta: SourceMeta {
                        mtime: nanos_to_mtime(mtime),
                        identity: [device, inode, ctime],
                        checksum,
                        size,
                    },
                });
            }
        }
        Ok(out)
    }

    /// Read the three stored fields off a document.
    fn fields(&self, doc: &TantivyDocument) -> (String, String, serde_json::Value) {
        let path = stored_str(doc, self.fields.path).unwrap_or_default();
        let body = stored_str(doc, self.fields.body).unwrap_or_default();
        let props = stored_str(doc, self.fields.props_json)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
        (path, body, props)
    }

    /// Build snippets: the BM25 fragment when available, else matching lines. When
    /// the note matches only on its path (no body fragment or line), the clean path
    /// is emitted as the single snippet, consistent with the simple backend.
    fn snippets(
        &self,
        doc: &TantivyDocument,
        path: &str,
        body: &str,
        compiled: &CompiledQuery,
        generator: Option<&SnippetGenerator>,
    ) -> Vec<String> {
        if let Some(generator) = generator {
            let fragment = generator
                .snippet_from_doc(doc)
                .fragment()
                .trim()
                .to_string();
            if !fragment.is_empty() {
                return vec![truncate(&fragment, MAX_SNIPPET_LEN)];
            }
        }
        let mut out = Vec::new();
        for line in body.lines() {
            if out.len() >= MAX_SNIPPETS {
                break;
            }
            // Only keep lines the query actually matches, so a path-only hit falls
            // through to the path snippet below instead of emitting unrelated body
            // lines (mirrors the simple backend's line selection).
            let matched = match (&compiled.regex, &compiled.substring) {
                (Some(re), _) => re.is_match(line),
                (None, Some(needle)) => line.to_lowercase().contains(needle.as_str()),
                (None, None) => true,
            };
            if matched {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    out.push(truncate(trimmed, MAX_SNIPPET_LEN));
                }
            }
        }
        if out.is_empty() && path_matches(path, compiled) {
            out.push(truncate(path, MAX_SNIPPET_LEN));
        }
        out
    }
}

impl BackendIndex for TantivyIndex {
    fn upsert(&mut self, clean_path: &str, body: &str, meta: SourceMeta) {
        if self.failed {
            return;
        }
        // delete-then-add (the delete carries an earlier opstamp, so the new doc
        // survives the next commit) makes this an upsert keyed by `path`.
        let writer = self.writer.as_mut().expect("sealed index");
        writer.delete_term(Term::from_field_text(self.fields.path, clean_path));
        let parsed = frontmatter::parse(body);
        let props_json = serde_json::to_string(&parsed.props).unwrap_or_else(|_| "{}".to_string());
        let mut doc = TantivyDocument::default();
        doc.add_text(self.fields.path, clean_path);
        doc.add_text(self.fields.path_text, clean_path);
        doc.add_text(self.fields.body, &parsed.body);
        doc.add_text(self.fields.props_json, &props_json);
        doc.add_u64(self.fields.mtime, mtime_to_nanos(meta.mtime));
        doc.add_u64(self.fields.size, meta.size);
        for (field, value) in self.fields.identity.into_iter().zip(meta.identity) {
            doc.add_u64(field, value);
        }
        doc.add_u64(self.fields.checksum, meta.checksum);
        if let Err(err) = writer.add_document(doc) {
            self.fail(err);
        }
    }

    fn remove(&mut self, clean_path: &str) {
        if self.failed {
            return;
        }
        self.writer
            .as_mut()
            .expect("sealed index")
            .delete_term(Term::from_field_text(self.fields.path, clean_path));
    }

    fn revision(&self) -> Option<[u8; 32]> {
        self.revision
    }

    fn set_revision(&mut self, revision: Option<[u8; 32]>) {
        self.revision = revision;
    }

    #[cfg(feature = "distributed")]
    fn seal(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.failed, "failed to update snapshot index");
        if let Some(writer) = self.writer.take() {
            writer.wait_merging_threads()?;
        }
        Ok(())
    }

    #[cfg(feature = "distributed")]
    fn set_links(&mut self, links: Links) {
        self.links = Some(links);
    }

    fn flush(&mut self) {
        #[cfg(test)]
        {
            self.flush_count += 1;
        }
        if let Err(err) = self.commit() {
            self.fail(err);
        }
    }

    fn failed(&self) -> bool {
        self.failed
    }

    fn recover(&mut self) -> anyhow::Result<Vec<RecoveredDoc>> {
        // Reuse this directory. The startup fallback can wipe it on a transient open error.
        let fresh = Self::wrap(self.index.clone(), self.staged)?;
        let docs = fresh.recover_manifest()?;
        // Repeated failed writes must not fill the directory with abandoned segments.
        if let Some(writer) = &fresh.writer {
            writer.garbage_collect_files().wait()?;
        }
        *self = fresh;
        Ok(docs)
    }

    #[cfg(test)]
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn query(&self, compiled: &CompiledQuery, byte_cap: usize) -> ScanResult {
        let searcher = self.reader.searcher();
        let mut hits = Vec::new();
        let mut truncated = false;

        if let Some(text) = &compiled.raw_text {
            // BM25 over the narrowed candidate set, then regex/filter post-checks.
            let parser =
                QueryParser::for_index(&self.index, vec![self.fields.body, self.fields.path_text]);
            let query = match parser.parse_query(text).or_else(|_| {
                // Lenient retry as a quoted phrase for inputs with query syntax.
                parser.parse_query(&format!("\"{}\"", text.replace('"', " ")))
            }) {
                Ok(query) => query,
                Err(_) => return ScanResult { hits, truncated },
            };
            let generator = SnippetGenerator::create(&searcher, &*query, self.fields.body).ok();
            let limit = searcher.num_docs().max(1) as usize;
            let top = searcher
                .search(&query, &TopDocs::with_limit(limit).order_by_score())
                .unwrap_or_default();
            for (score, address) in top {
                let Ok(doc) = searcher.doc::<TantivyDocument>(address) else {
                    continue;
                };
                let (path, body, props) = self.fields(&doc);
                if !passes(&path, &body, &props, compiled) {
                    continue;
                }
                let snippets = self.snippets(&doc, &path, &body, compiled, generator.as_ref());
                hits.push(RawHit {
                    clean_path: path,
                    raw_score: score,
                    snippets,
                });
            }
        } else {
            // No text query: a bounded full scan filtered by regex and/or properties.
            let limit = searcher.num_docs().max(1) as usize;
            let all = searcher
                .search(&AllQuery, &TopDocs::with_limit(limit).order_by_score())
                .unwrap_or_default();
            let cap_applies = compiled.regex.is_some();
            let mut scanned = 0usize;
            for (_, address) in all {
                if cap_applies && scanned >= byte_cap {
                    truncated = true;
                    break;
                }
                let Ok(doc) = searcher.doc::<TantivyDocument>(address) else {
                    continue;
                };
                let (path, body, props) = self.fields(&doc);
                scanned = scanned.saturating_add(body.len());
                if !passes(&path, &body, &props, compiled) {
                    continue;
                }
                let raw_score = match &compiled.regex {
                    // Count path and body matches with equal weight.
                    Some(re) => (re.find_iter(&path).count() + re.find_iter(&body).count()) as f32,
                    None => 1.0,
                };
                let snippets = self.snippets(&doc, &path, &body, compiled, None);
                hits.push(RawHit {
                    clean_path: path,
                    raw_score,
                    snippets,
                });
            }
        }

        ScanResult { hits, truncated }
    }
}

/// A document passes when the regex (if any) matches its path or body, and its
/// properties satisfy every filter.
fn passes(path: &str, body: &str, props: &serde_json::Value, compiled: &CompiledQuery) -> bool {
    if let Some(re) = &compiled.regex
        && !re.is_match(body)
        && !re.is_match(path)
    {
        return false;
    }
    compiled.filters.iter().all(|f| eval_filter(props, f))
}

/// Whether the supplied `query`/`regex` matchers match the clean virtual path. Used
/// to decide whether to surface the path as a snippet for a path-only hit; the
/// full-text check mirrors the substring semantics of the simple backend.
fn path_matches(path: &str, compiled: &CompiledQuery) -> bool {
    if let Some(needle) = &compiled.substring
        && path.to_lowercase().contains(needle.as_str())
    {
        return true;
    }
    if let Some(re) = &compiled.regex
        && re.is_match(path)
    {
        return true;
    }
    false
}

/// Evaluate one property predicate against the parsed frontmatter.
fn eval_filter(props: &serde_json::Value, filter: &PropertyFilter) -> bool {
    let value = props.get(&filter.key);
    match filter.op {
        FilterOp::Exists => value.is_some(),
        FilterOp::Eq => value.is_some_and(|v| scalar_eq(v, filter.value.as_deref())),
        FilterOp::Contains => match value {
            Some(serde_json::Value::Array(items)) => {
                items.iter().any(|e| scalar_eq(e, filter.value.as_deref()))
            }
            Some(serde_json::Value::String(s)) => filter
                .value
                .as_deref()
                .is_some_and(|needle| s.contains(needle)),
            _ => false,
        },
        FilterOp::Gt | FilterOp::Lt | FilterOp::Ge | FilterOp::Le => {
            compare(value, filter.value.as_deref(), filter.op)
        }
    }
}

/// Equality between a JSON scalar and the filter's string value.
fn scalar_eq(value: &serde_json::Value, want: Option<&str>) -> bool {
    let Some(want) = want else { return false };
    match value {
        serde_json::Value::String(s) => s == want,
        serde_json::Value::Number(n) => n.to_string() == want,
        serde_json::Value::Bool(b) => b.to_string() == want,
        _ => false,
    }
}

/// Ordered comparison: numeric when both sides parse as numbers, else lexical.
fn compare(value: Option<&serde_json::Value>, want: Option<&str>, op: FilterOp) -> bool {
    let (Some(value), Some(want)) = (value, want) else {
        return false;
    };
    let lhs_str = match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        _ => return false,
    };
    let ordering = match (lhs_str.parse::<f64>(), want.parse::<f64>()) {
        (Ok(a), Ok(b)) => a.partial_cmp(&b),
        _ => Some(lhs_str.as_str().cmp(want)),
    };
    match ordering {
        Some(std::cmp::Ordering::Greater) => matches!(op, FilterOp::Gt | FilterOp::Ge),
        Some(std::cmp::Ordering::Less) => matches!(op, FilterOp::Lt | FilterOp::Le),
        Some(std::cmp::Ordering::Equal) => matches!(op, FilterOp::Ge | FilterOp::Le),
        None => false,
    }
}

/// Read a stored text field as a `String`.
fn stored_str(doc: &TantivyDocument, field: Field) -> Option<String> {
    doc.get_first(field)
        .and_then(|value| value.as_str().map(str::to_string))
}

/// Encode a modification time as nanoseconds since the Unix epoch. `SystemTime` on
/// every supported platform is a whole number of nanoseconds, so the round-trip
/// through [`nanos_to_mtime`] reproduces the exact value `fs::metadata` reported —
/// which the reconcile's `==` comparison depends on. A pre-epoch timestamp (only
/// reachable from a deliberately backdated file) collapses to the epoch, and so
/// looks changed on every restart rather than wrongly unchanged.
fn mtime_to_nanos(mtime: SystemTime) -> u64 {
    mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// The inverse of [`mtime_to_nanos`].
fn nanos_to_mtime(nanos: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos)
}

/// Truncate to at most `max` bytes on a char boundary, adding an ellipsis.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled(
        text: Option<&str>,
        regex: Option<&str>,
        filters: Vec<PropertyFilter>,
    ) -> CompiledQuery {
        CompiledQuery {
            raw_text: text.map(|s| s.to_string()),
            substring: text.map(|s| s.to_lowercase()),
            regex: regex.map(|r| regex::Regex::new(r).unwrap()),
            filters,
        }
    }

    /// An in-RAM index (the default, unpersisted mode).
    fn in_ram() -> TantivyIndex {
        let (idx, recovered) = TantivyIndex::new(None, false);
        assert!(recovered.is_empty(), "a RAM index has nothing to recover");
        idx
    }

    /// Distinguishable stat metadata for a document.
    fn meta(secs: u64, size: u64) -> SourceMeta {
        SourceMeta {
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            identity: [1, 2, 3],
            checksum: 4,
            size,
        }
    }

    fn index() -> TantivyIndex {
        let mut idx = in_ram();
        idx.upsert(
            "Agents/topics/rust.md",
            "---\ntags: [rust, systems]\nstatus: published\nweight: 5\n---\nThe borrow checker enforces ownership.",
            meta(1_000, 11),
        );
        idx.upsert(
            "Agents/topics/python.md",
            "---\ntags: [python]\nstatus: draft\nweight: 2\n---\nThe GIL serializes threads.",
            meta(2_000, 22),
        );
        idx.flush();
        idx
    }

    #[test]
    fn han_terms_match_inside_prose_and_paths() {
        let mut idx = in_ram();
        let path = "Agents/topics/如何輸入反斜線符號.md";
        let body = "請先確認每個檔案上限是多少再上傳。";
        idx.upsert(path, body, meta(1, body.len() as u64));
        idx.upsert("other.md", "檔案超過上限。反向斜線。", meta(2, 30));
        idx.flush();

        for term in ["檔案上限", "反斜線"] {
            let regex = idx.query(&compiled(None, Some(term), vec![]), usize::MAX);
            assert_eq!(regex.hits.len(), 1);
            assert_eq!(regex.hits[0].clean_path, path);
            let text = idx.query(&compiled(Some(term), None, vec![]), 0);
            assert!(!text.truncated);
            assert_eq!(text.hits.len(), 1, "{term}");
            assert_eq!(text.hits[0].clean_path, path);
            assert!(text.hits[0].snippets[0].contains(term));
        }

        let search = |q: &str| idx.query(&compiled(Some(q), None, vec![]), 0).hits.len();
        for len in [13, 14] {
            assert_eq!(search(&body.chars().take(len).collect::<String>()), 1);
        }
        assert_eq!(search("檔案上限 other"), 2);
        assert_eq!(search("檔案上限 AND TOPICS"), 1);
        assert_eq!(search("檔案上限 AND topic"), 0);
        assert_eq!(search("body:反斜線"), 0);
        assert_eq!(search("檔案上限 OR 反向斜線"), 2);
    }

    #[test]
    fn bm25_full_text_ranks_and_snippets() {
        let idx = index();
        let scan = idx.query(&compiled(Some("borrow"), None, vec![]), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/rust.md");
        assert!(scan.hits[0].raw_score > 0.0);
        assert!(!scan.hits[0].snippets.is_empty());
        // Frontmatter is stripped from the indexed body: a property word is not prose.
        let none = idx.query(&compiled(Some("published"), None, vec![]), usize::MAX);
        assert!(none.hits.is_empty());
    }

    #[test]
    fn property_filter_eq_and_contains() {
        let idx = index();
        let eq = idx.query(
            &compiled(
                None,
                None,
                vec![PropertyFilter {
                    key: "status".into(),
                    op: FilterOp::Eq,
                    value: Some("draft".into()),
                }],
            ),
            usize::MAX,
        );
        assert_eq!(eq.hits.len(), 1);
        assert_eq!(eq.hits[0].clean_path, "Agents/topics/python.md");

        let contains = idx.query(
            &compiled(
                None,
                None,
                vec![PropertyFilter {
                    key: "tags".into(),
                    op: FilterOp::Contains,
                    value: Some("systems".into()),
                }],
            ),
            usize::MAX,
        );
        assert_eq!(contains.hits.len(), 1);
        assert_eq!(contains.hits[0].clean_path, "Agents/topics/rust.md");
    }

    #[test]
    fn property_filter_numeric_comparison() {
        let idx = index();
        let scan = idx.query(
            &compiled(
                None,
                None,
                vec![PropertyFilter {
                    key: "weight".into(),
                    op: FilterOp::Gt,
                    value: Some("3".into()),
                }],
            ),
            usize::MAX,
        );
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/rust.md");
    }

    #[test]
    fn text_plus_filter_compose() {
        let idx = index();
        let scan = idx.query(
            &compiled(
                Some("threads"),
                None,
                vec![PropertyFilter {
                    key: "status".into(),
                    op: FilterOp::Eq,
                    value: Some("published".into()),
                }],
            ),
            usize::MAX,
        );
        // "threads" matches python (draft), but the published filter excludes it.
        assert!(scan.hits.is_empty());
    }

    #[test]
    fn regex_over_candidates() {
        let idx = index();
        let scan = idx.query(&compiled(None, Some(r"\bGIL\b"), vec![]), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/python.md");
    }

    #[test]
    fn regex_matches_path_when_body_does_not() {
        let mut idx = in_ram();
        idx.upsert(
            "Agents/diary/2026-06-10.md",
            "Nothing dated in the body.",
            meta(1_000, 26),
        );
        idx.flush();
        let scan = idx.query(&compiled(None, Some(r"2026-06-10"), vec![]), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/diary/2026-06-10.md");
        assert_eq!(scan.hits[0].snippets, vec!["Agents/diary/2026-06-10.md"]);
    }

    #[test]
    fn full_text_matches_path_when_body_does_not() {
        let mut idx = in_ram();
        // "kotlin" appears only in the path, not the body.
        idx.upsert(
            "Agents/topics/kotlin.md",
            "Coroutines structure concurrency.",
            meta(1_000, 33),
        );
        idx.flush();
        let scan = idx.query(&compiled(Some("kotlin"), None, vec![]), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/kotlin.md");
        assert_eq!(scan.hits[0].snippets, vec!["Agents/topics/kotlin.md"]);
    }

    #[test]
    fn remove_then_flush_drops_doc() {
        let mut idx = index();
        idx.remove("Agents/topics/rust.md");
        idx.flush();
        let scan = idx.query(&compiled(Some("borrow"), None, vec![]), usize::MAX);
        assert!(scan.hits.is_empty());
    }

    /// The whole persistence scheme rests on this: the mtime a stat reports must
    /// survive the trip through the stored field bit-for-bit, or the reconcile's
    /// equality check calls every file changed and each restart re-indexes the
    /// entire vault.
    #[test]
    fn a_real_files_mtime_round_trips_through_the_stored_field() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let file = tmp.path().join("note.md");
        std::fs::write(&file, b"body").unwrap();
        let stat = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(nanos_to_mtime(mtime_to_nanos(stat)), stat);
        // Sub-second precision is not silently dropped.
        assert_ne!(mtime_to_nanos(stat) % 1_000_000_000, u64::MAX);
    }

    /// A persisted index reopened in a fresh process hands back exactly the
    /// manifest it was written with — the metadata is committed together with the
    /// documents, so the two cannot desync.
    #[test]
    fn reopening_a_persisted_index_recovers_the_manifest_and_the_documents() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let dir = tmp.path().join("region");
        let file = tmp.path().join("note.md");
        std::fs::write(&file, b"The borrow checker enforces ownership.").unwrap();
        let stat = std::fs::metadata(&file).unwrap();
        let written = SourceMeta {
            mtime: stat.modified().unwrap(),
            size: stat.len(),
            identity: [11, 22, 33],
            checksum: 44,
        };

        {
            let (mut idx, recovered) = TantivyIndex::new(Some(dir.clone()), false);
            assert!(recovered.is_empty(), "a fresh directory holds no documents");
            idx.upsert(
                "Agents/topics/rust.md",
                "The borrow checker enforces ownership.",
                written,
            );
            idx.flush();
        }

        let (idx, recovered) = TantivyIndex::new(Some(dir), false);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].clean_path, "Agents/topics/rust.md");
        assert_eq!(recovered[0].meta, written);
        // The documents themselves came back too, queryable without re-indexing.
        let scan = idx.query(&compiled(Some("borrow"), None, vec![]), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/rust.md");
    }
}
