//! The agent-facing tool surface: schema generation, scope extraction, and the
//! tool handlers (the memory-note tools plus `recall_memory_notes` when
//! the recall backend is enabled).
//!
//! Each tool's input schema is assembled at startup by merging the
//! scheme-derived scope fields (see [`crate::scheme::Scheme::to_json_schema`])
//! with the tool-specific fields generated from a `schemars`-derived struct. At
//! call time the scope keys are extracted and validated, the virtual path is
//! resolved under the caller's own scope, the policy gate runs before any IO, and
//! visibility filters reject hidden/ignored targets.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{LocalResult, NaiveDate, NaiveTime, Utc};
use chrono_tz::Tz;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::backlink::BacklinkEngine;
use crate::channels::ChannelAccess;
use crate::config::Grant;
use crate::error::MuninnError;
use crate::path::{PhysicalPath, VirtualPath};
use crate::policy::{Policy, PolicyError, Region};
use crate::recall::{FilterOp, PropertyFilter, RecallEngine, RecallQuery};
use crate::scheme::Scheme;
use crate::storage::{Cursor, ExpectedState, LinkEntry, Storage};

/// The default page size for `list_memory_notes`.
const DEFAULT_LIMIT: u64 = 200;
/// The maximum permitted page size.
const MAX_LIMIT: u64 = 1000;
/// The maximum number of paths accepted by `read_memory_notes`.
const MAX_BATCH_READ: usize = 20;
/// The maximum number of entries accepted by `write_memory_notes`.
const MAX_BATCH_WRITE: usize = 20;

/// The set of tool names this server exposes, in advertised order.
pub const TOOL_NAMES: &[&str] = &[
    "list_memory_notes",
    "read_memory_note",
    "read_memory_notes",
    "write_memory_note",
    "write_memory_notes",
    "edit_memory_note",
    "delete_memory_note",
    "rename_memory_note",
    "read_note_properties",
    "update_note_properties",
    "load_session_context",
    "append_diary_entry",
];

/// Policy metadata for one of the seven whitelisted root files inside the agents folder.
#[derive(Clone, Copy)]
struct CoreRootSpec {
    filename: &'static str,
    line_cap: Option<usize>,
    byte_cap: Option<usize>,
    require_cas: bool,
}

/// Look up the root-file policy for a whitelisted core filename.
fn core_root_spec(filename: &str) -> Option<CoreRootSpec> {
    match filename {
        "PERSONA.md" => Some(CoreRootSpec {
            filename: "PERSONA.md",
            line_cap: None,
            byte_cap: None,
            require_cas: false,
        }),
        "PROMPT.md" => Some(CoreRootSpec {
            filename: "PROMPT.md",
            line_cap: None,
            byte_cap: None,
            require_cas: false,
        }),
        "RULES.md" => Some(CoreRootSpec {
            filename: "RULES.md",
            line_cap: Some(40),
            byte_cap: None,
            require_cas: false,
        }),
        "USER.md" => Some(CoreRootSpec {
            filename: "USER.md",
            line_cap: Some(100),
            byte_cap: None,
            require_cas: false,
        }),
        "MEMORY.md" => Some(CoreRootSpec {
            filename: "MEMORY.md",
            line_cap: Some(200),
            byte_cap: None,
            require_cas: false,
        }),
        "HEARTBEAT.md" => Some(CoreRootSpec {
            filename: "HEARTBEAT.md",
            line_cap: None,
            byte_cap: None,
            require_cas: false,
        }),
        "AGENTS.md" => Some(CoreRootSpec {
            filename: "AGENTS.md",
            line_cap: Some(200),
            byte_cap: Some(65536),
            require_cas: true,
        }),
        _ => None,
    }
}

// --- schemars structs (tool-specific fields only; scope fields are merged in) ---

#[derive(JsonSchema, Deserialize)]
#[allow(dead_code)]
struct ListFields {
    /// Optional path prefix (e.g. `topics/rust` or `Agents/@/topics/rust`).
    #[serde(default)]
    path_prefix: Option<String>,
    /// Optional glob matched against vault-root paths (e.g. `Agents/@/diary/2026-*`).
    #[serde(default)]
    glob: Option<String>,
    /// Sort order: `name_asc` (default) or `name_desc`.
    #[serde(default)]
    order: Option<String>,
    /// Page size (default 200, max 1000).
    #[serde(default)]
    limit: Option<u64>,
    /// Opaque pagination cursor from a previous call.
    #[serde(default)]
    cursor: Option<String>,
    /// Return `files` (default) or distinct ancestor `dirs`.
    #[serde(default)]
    view: Option<String>,
}

/// Result ordering for `list_memory_notes`, by clean virtual path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListOrder {
    NameAsc,
    NameDesc,
}

/// What `list_memory_notes` items represent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListView {
    Files,
    Dirs,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct PathFields {
    /// Vault-root-relative virtual path.
    path: String,
}

#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum BatchReadEntry {
    /// Vault-root-relative virtual path (whole note).
    Path(String),
    /// Path with an optional 1-based line range.
    Ranged {
        /// Vault-root-relative virtual path.
        path: String,
        /// 1-based start line.
        #[schemars(range(min = 1))]
        offset: Option<u64>,
        /// Maximum lines to return.
        #[schemars(range(min = 1))]
        limit: Option<u64>,
    },
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct BatchReadFields {
    /// 1 to 20 paths or `{ path, offset?, limit? }` objects.
    paths: Vec<BatchReadEntry>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct ReadFields {
    /// Vault-root-relative virtual path.
    path: String,
    /// Optional 1-based start line (adds `total_lines` to the result).
    #[schemars(range(min = 1))]
    offset: Option<u64>,
    /// Optional maximum lines to return.
    #[schemars(range(min = 1))]
    limit: Option<u64>,
    /// When `true`, also return sorted `backlinks` to this note.
    backlinks: Option<bool>,
    /// When `true`, include an opaque `version` token for CAS writes/edits.
    include_version: Option<bool>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct WriteFields {
    /// Vault-root-relative virtual path.
    path: String,
    /// Full note content, or verbatim bytes to append when `append: true`.
    content: String,
    /// Append verbatim to the existing note instead of replacing it.
    append: Option<bool>,
    /// Expected `version` from a read with `include_version: true` (CAS write; required for `AGENTS.md`).
    expected_version: Option<String>,
    /// Set `true` only when creating a note expected to be absent (CAS create; mutually exclusive with `expected_version`).
    expected_absent: Option<bool>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct BatchWriteEntry {
    /// Vault-root-relative virtual path.
    path: String,
    /// Full note content, or verbatim bytes to append when `append: true`.
    content: String,
    /// Append verbatim instead of replacing.
    append: Option<bool>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct BatchWriteFields {
    /// 1 to 20 `{ path, content, append? }` entries.
    notes: Vec<BatchWriteEntry>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct EditFields {
    /// Vault-root-relative virtual path.
    path: String,
    /// Exact text to replace (must occur once).
    search_string: String,
    /// Replacement text.
    replace_string: String,
    /// Optional `version` from a read with `include_version: true` (required for `AGENTS.md`).
    expected_version: Option<String>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct RenameFields {
    /// Current vault-root-relative virtual path.
    path: String,
    /// Destination vault-root-relative virtual path (must not exist).
    new_path: String,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct PropertiesReadFields {
    /// Vault-root-relative virtual path.
    path: String,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct PropertiesUpdateFields {
    /// Vault-root-relative virtual path (must already exist).
    path: String,
    /// JSON-encoded object of frontmatter keys to upsert (`null` deletes a key), e.g. `{"status":"done","old":null}`.
    properties_json: String,
    /// Optional `version` from a read with `include_version: true` (required for `AGENTS.md`).
    expected_version: Option<String>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct LoadSessionContextFields {
    /// When `true`, also append the vault layout and conventions document.
    include_layout: Option<bool>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct DiaryFields {
    /// Diary entry body.
    content: String,
    /// Optional heading title (`## <HH:MM:SS> — <title>`).
    title: Option<String>,
}

/// The comparison a frontmatter property filter applies.
#[derive(JsonSchema, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)]
enum FilterOpField {
    Exists,
    Eq,
    Contains,
    Gt,
    Lt,
    Ge,
    Le,
}

/// One frontmatter property predicate (tantivy backend only).
#[derive(JsonSchema)]
#[allow(dead_code)]
struct PropertyFilterField {
    /// Frontmatter property key.
    key: String,
    /// Comparison: `exists`, `eq`, `contains`, `gt`, `lt`, `ge`, `le`.
    op: FilterOpField,
    /// Comparison value (omit for `exists`).
    value: Option<String>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct RecallFields {
    /// Full-text query (substring on `simple`, BM25 on `tantivy`, where only `filters` see frontmatter).
    query: Option<String>,
    /// Regular-expression query over note content.
    regex: Option<String>,
    /// Frontmatter property filters (tantivy only); pass `[]` for none.
    filters: Vec<PropertyFilterField>,
    /// Include notes modified at or after this RFC 3339 timestamp or `YYYY-MM-DD` date.
    modified_after: Option<String>,
    /// Include notes modified before this RFC 3339 timestamp or `YYYY-MM-DD` date.
    modified_before: Option<String>,
    /// Optional path prefix (`topics/rust` or `Agents/@/topics/rust`).
    path_prefix: Option<String>,
    /// Page size (default 200, max 1000).
    limit: Option<u64>,
    /// Opaque pagination cursor from a previous call.
    cursor: Option<String>,
}

/// The identity of one request's caller: the rendered scope and the channels its
/// scope map may read and write. Derefs to the rendered scope so scope-only code
/// keeps taking `&str`.
#[derive(Debug)]
struct Caller {
    scope: String,
    access: ChannelAccess,
}

impl std::ops::Deref for Caller {
    type Target = str;

    fn deref(&self) -> &str {
        &self.scope
    }
}

/// The agent-facing toolbox: holds the storage layer, the active policy, and the
/// configured timezone, and answers `tools/list` and `tools/call`.
#[derive(Clone)]
pub struct Toolbox {
    storage: Storage,
    policy: Policy,
    timezone: Tz,
    tools: Vec<Tool>,
    /// The global template files the context/bootstrap/layout renders read.
    templates: TemplatePaths,
    /// The recall engine, present unless `MUNINN_RECALL_BACKEND=off`.
    recall: Option<Arc<RecallEngine>>,
    /// The maintained backlink index: serves `collect_backlinks` and rename
    /// Phase 1 discovery, and is notified synchronously on every write path.
    backlinks: Arc<BacklinkEngine>,
}

/// The absolute paths of the global template files the session-context,
/// session-bootstrap, and memory-layout renders read (each may not exist).
#[derive(Debug, Clone)]
pub struct TemplatePaths {
    /// The global session-context (full) template file.
    pub session_context: PathBuf,
    /// The global session-bootstrap (lean) template file.
    pub session_bootstrap: PathBuf,
    /// The global memory-layout template file.
    pub memory_layout: PathBuf,
    /// The global memory-conventions file appended to the layout.
    pub memory_conventions: PathBuf,
}

impl Toolbox {
    /// Build the toolbox and precompute every tool's input schema for the active
    /// scheme. The `recall_memory_notes` tool is advertised only when `recall` is
    /// `Some` (i.e. the backend is not `off`).
    pub fn new(
        storage: Storage,
        policy: Policy,
        timezone: Tz,
        templates: TemplatePaths,
        recall: Option<Arc<RecallEngine>>,
        backlinks: Arc<BacklinkEngine>,
    ) -> Toolbox {
        let scheme = storage.resolver().scheme().clone();
        let mut tools = build_tools(&scheme, recall.is_some());
        {
            let root = storage.resolver().agents_dir();
            for tool in &mut tools {
                let desc = tool.description.as_deref().unwrap_or_default();
                tool.description = Some(format!(
                    "{desc} Use {root}/@/ for private notes or {root}/<channel>/ for shared notes. \
                     Reuse listed paths without IDs."
                ).into());
            }
        }
        Toolbox {
            storage,
            policy,
            timezone,
            tools,
            templates,
            recall,
            backlinks,
        }
    }

    /// The recall engine handle, for the server's warm-up, watcher start, and the
    /// `GET /readyz` probe.
    pub fn recall_engine(&self) -> Option<Arc<RecallEngine>> {
        self.recall.clone()
    }

    /// The backlink engine handle, for the server's warm-up and watcher start.
    pub fn backlink_engine(&self) -> Arc<BacklinkEngine> {
        self.backlinks.clone()
    }

    /// The advertised tool list for `tools/list`.
    pub fn list_tools(&self) -> Vec<Tool> {
        self.tools.clone()
    }

    /// Dispatch a `tools/call`. Returns `None` when the tool name is unknown so
    /// the caller can map it to a protocol-level "method not found"; `Some(Err)`
    /// carries a domain error to surface as a structured tool result.
    ///
    /// `grant` is the scope grant the transport resolved for this request
    /// ([`Grant::AllScopes`] on stdio or when no authentication is configured);
    /// requested scope keys outside the grant are rejected with `scope_denied`
    /// before the handler runs — before any path resolution or IO.
    pub fn call(
        &self,
        name: &str,
        args: &JsonObject,
        grant: &Grant,
    ) -> Option<Result<CallToolResult, MuninnError>> {
        self.call_if(name, args, grant, || Ok(()))
    }

    /// Ask `may_start` once the call holds the catalog lock, before it reads or changes a note.
    pub(crate) fn call_if(
        &self,
        name: &str,
        args: &JsonObject,
        grant: &Grant,
        may_start: impl FnOnce() -> Result<(), MuninnError>,
    ) -> Option<Result<CallToolResult, MuninnError>> {
        let handler: fn(&Toolbox, &JsonObject) -> Result<CallToolResult, MuninnError> = match name {
            "list_memory_notes" => Toolbox::list_memory_notes,
            "read_memory_note" => Toolbox::read_memory_note,
            "read_memory_notes" => Toolbox::read_memory_notes,
            "write_memory_note" => Toolbox::write_memory_note,
            "write_memory_notes" => Toolbox::write_memory_notes,
            "edit_memory_note" => Toolbox::edit_memory_note,
            "delete_memory_note" => Toolbox::delete_memory_note,
            "rename_memory_note" => Toolbox::rename_memory_note,
            "read_note_properties" => Toolbox::read_note_properties,
            "update_note_properties" => Toolbox::update_note_properties,
            "load_session_context" => Toolbox::load_session_context,
            "append_diary_entry" => Toolbox::append_diary_entry,
            "recall_memory_notes" if self.recall.is_some() => Toolbox::recall_memory_notes,
            _ => return None,
        };
        if let Err(err) = self.check_grant(args, grant) {
            return Some(Err(err));
        }
        {
            let mut request = self.clone();
            let read = matches!(
                name,
                "list_memory_notes"
                    | "read_memory_note"
                    | "read_memory_notes"
                    | "read_note_properties"
                    | "load_session_context"
                    | "recall_memory_notes"
            );
            let _lock = match request.storage.snapshot(read) {
                Ok(lock) => lock,
                Err(e) => return Some(Err(e)),
            };
            Some(may_start().and_then(|()| handler(&request, args)))
        }
    }

    #[cfg(feature = "distributed")]
    pub(crate) fn locks(&self) -> &crate::write_locks::WriteLocks {
        self.storage.locks()
    }

    /// Check the scope keys present in `args` against the per-request grant.
    /// Only well-formed keys are checked here — missing or malformed scope keys
    /// fall through to [`Toolbox::scope_map`]'s own validation and its standard
    /// `missing_scope`/`invalid_argument` errors.
    pub(crate) fn check_grant(&self, args: &JsonObject, grant: &Grant) -> Result<(), MuninnError> {
        if matches!(grant, Grant::AllScopes) {
            return Ok(());
        }
        let placeholders = self.scheme().placeholders();
        let mut scope: BTreeMap<String, String> = BTreeMap::new();
        for ph in &placeholders {
            if let Some(Value::String(s)) = args.get(*ph)
                && !s.is_empty()
            {
                scope.insert((*ph).to_string(), s.clone());
            }
        }
        grant.check(&placeholders, &scope)
    }

    /// Notify the recall engine of the server's own write so its in-memory index
    /// updates synchronously. A no-op when recall is disabled.
    fn recall_on_write(&self, scope: &str, region: Region, physical: &PhysicalPath) {
        if let Some(engine) = &self.recall {
            engine.on_write(scope, region, physical);
        }
    }

    /// Notify the backlink engine of the server's own write (or delete — the
    /// engine treats a missing file as a removal) so its reverse index updates
    /// synchronously.
    fn backlinks_on_write(&self, scope: &str, region: Region, physical: &PhysicalPath) {
        self.backlinks.on_write(scope, region, physical);
    }

    /// Notify both engines of every file one operation wrote or removed, at one scan each.
    fn index_writes(&self, scope: &str, files: &[(Region, &PhysicalPath)]) {
        if let Some(engine) = &self.recall {
            engine.on_writes(scope, files);
        }
        self.backlinks.on_writes(scope, files);
    }

    /// Notify the backlink engine of the server's own delete so the note's
    /// out-edges are removed synchronously.
    fn backlinks_on_delete(&self, scope: &str, region: Region, physical: &PhysicalPath) {
        self.backlinks.on_delete(scope, region, physical);
    }
}

impl Toolbox {
    // --- scope + argument helpers ---

    fn scheme(&self) -> &Scheme {
        self.storage.resolver().scheme()
    }

    /// Extract and validate the scope keys from the arguments, rejecting any
    /// argument key that is neither a scope placeholder nor a known tool field.
    /// Returns the validated scope map (placeholder ident → value).
    fn scope_map(
        &self,
        args: &JsonObject,
        tool_fields: &[&str],
    ) -> Result<BTreeMap<String, String>, MuninnError> {
        let placeholders = self.scheme().placeholders();

        let mut scope: BTreeMap<String, String> = BTreeMap::new();
        for ph in &placeholders {
            match args.get(*ph) {
                Some(Value::String(s)) if !s.is_empty() => {
                    scope.insert((*ph).to_string(), s.clone());
                }
                Some(Value::String(_)) => {
                    return Err(MuninnError::InvalidArgument {
                        message: format!("scope key '{ph}' must not be empty"),
                    });
                }
                Some(_) => {
                    return Err(MuninnError::InvalidArgument {
                        message: format!("scope key '{ph}' must be a string"),
                    });
                }
                None => {
                    return Err(MuninnError::MissingScope {
                        key: (*ph).to_string(),
                    });
                }
            }
        }

        for key in args.keys() {
            let is_scope = placeholders.contains(&key.as_str());
            let is_field = tool_fields.contains(&key.as_str());
            if !is_scope && !is_field {
                return Err(MuninnError::InvalidArgument {
                    message: format!("unexpected parameter '{key}'"),
                });
            }
        }

        Ok(scope)
    }

    /// Extract, validate, and render the scope from the arguments.
    fn resolve_scope(
        &self,
        args: &JsonObject,
        tool_fields: &[&str],
    ) -> Result<Caller, MuninnError> {
        let map = self.scope_map(args, tool_fields)?;
        let scope = self.storage.resolver().render_scope(&map).map_err(|e| {
            MuninnError::InvalidArgument {
                message: e.to_string(),
            }
        })?;
        let access = self.storage.resolver().channels().access(&map);
        Ok(Caller { scope, access })
    }

    /// The regions the caller can see: the policy's regions plus every channel its
    /// ACL lets it read. Every listing, link index, recall and backlink query goes
    /// through this, so a channel outside the set is never even opened.
    fn visible_regions(&self, caller: &Caller) -> Vec<Region> {
        let mut regions = self.policy.list_visible_regions(false);
        regions.extend(caller.access.read_regions());
        regions
    }

    /// Gate a read of `region`: the policy first, then the channel ACL. A channel
    /// the caller cannot read is reported as `path_not_permitted`, the same answer
    /// as a path that does not exist there.
    fn gate_read(
        &self,
        caller: &Caller,
        region: Region,
        vpath: &VirtualPath,
    ) -> Result<(), MuninnError> {
        self.policy
            .gate_read(region)
            .map_err(|e| self.policy_err(e, vpath))?;
        if let Region::Channel(id) = region
            && !caller.access.can_read(id)
        {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        Ok(())
    }

    /// Gate a write to `region`: read access first (so an unreadable channel stays
    /// hidden), then the policy, then the channel's write ACL (`write_denied`).
    fn gate_write(
        &self,
        caller: &Caller,
        region: Region,
        vpath: &VirtualPath,
    ) -> Result<(), MuninnError> {
        if let Region::Channel(id) = region
            && !caller.access.can_read(id)
        {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        self.policy
            .gate_write(region)
            .map_err(|e| self.policy_err(e, vpath))?;
        if let Region::Channel(id) = region
            && !caller.access.can_write(id)
        {
            return Err(MuninnError::WriteDenied {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        Ok(())
    }

    /// The scheme's placeholder idents, in order — the scope keys every surface
    /// (tool, resource, prompt) requires. Used by the MCP server to derive the
    /// resource URI parameters and the prompt arguments.
    pub fn scheme_placeholders(&self) -> Vec<String> {
        self.scheme()
            .placeholders()
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    /// Render the session-context for a pre-built scope map (used by the
    /// `session-context`/`session-bootstrap` resources, the `session-context`
    /// prompt, and `GET /v1/context`/`GET /v1/bootstrap`). `kind` selects the
    /// full `Context` or lean `Bootstrap` render. Validates that `scope` contains
    /// exactly the scheme's placeholder keys, then checks it against the
    /// per-request `grant`, before rendering — an unauthorized scope is rejected
    /// with `scope_denied` before any file IO.
    pub fn render_session_context(
        &self,
        scope: &BTreeMap<String, String>,
        grant: &Grant,
        kind: crate::session_context::RenderKind,
    ) -> Result<crate::session_context::SessionContext, MuninnError> {
        self.check_render_scope(scope, grant)?;
        let template_file = match kind {
            crate::session_context::RenderKind::Context => &self.templates.session_context,
            crate::session_context::RenderKind::Bootstrap => &self.templates.session_bootstrap,
        };
        crate::session_context::render_session_context(&self.storage, template_file, scope, kind)
    }

    /// Render the layout document for a pre-built scope map (used by the
    /// `session-layout` resource and `GET /v1/layout`). Validates and grant-checks
    /// the scope as `render_session_context` does before rendering.
    pub fn render_layout(
        &self,
        scope: &BTreeMap<String, String>,
        grant: &Grant,
    ) -> Result<String, MuninnError> {
        self.check_render_scope(scope, grant)?;
        crate::session_context::render_layout(
            &self.storage,
            &self.templates.memory_layout,
            &self.templates.memory_conventions,
            scope,
            self.channel_writes(),
        )
    }

    /// Whether the policy allows writing to any channel (only `readonly` forbids it).
    fn channel_writes(&self) -> bool {
        self.policy
            .gate_write(Region::Channel(crate::channels::ChannelId(0)))
            .is_ok()
    }

    /// Validate that `scope` carries exactly the scheme's placeholder keys
    /// (non-empty) and is within the per-request `grant`. Shared by the render
    /// surfaces, which reject an unauthorized scope before any file IO.
    pub(crate) fn check_render_scope(
        &self,
        scope: &BTreeMap<String, String>,
        grant: &Grant,
    ) -> Result<(), MuninnError> {
        let placeholders = self.scheme().placeholders();
        for ph in &placeholders {
            match scope.get(*ph) {
                Some(v) if !v.is_empty() => {}
                Some(_) => {
                    return Err(MuninnError::InvalidArgument {
                        message: format!("scope key '{ph}' must not be empty"),
                    });
                }
                None => {
                    return Err(MuninnError::MissingScope {
                        key: (*ph).to_string(),
                    });
                }
            }
        }
        for key in scope.keys() {
            if !placeholders.contains(&key.as_str()) {
                return Err(MuninnError::InvalidArgument {
                    message: format!("unexpected scope key '{key}'"),
                });
            }
        }
        grant.check(&placeholders, scope)?;
        Ok(())
    }

    fn agents_vpath(&self, relative: &str) -> Result<VirtualPath, MuninnError> {
        VirtualPath::new(
            self.storage
                .resolver()
                .private_dir()
                .join(relative)
                .as_str(),
        )
    }

    /// Classify a write/edit/delete/rename target against the agents-folder root
    /// whitelist. Returns `Ok(Some(spec))` for one of the seven whitelisted core
    /// files, `Err(RootPathNotAllowed)` for any other root-level file (including
    /// via symlink aliasing into the agents root directory), and `Ok(None)` for
    /// subfolder paths and paths outside the agents folder.
    fn classify_root_target(
        &self,
        scope: &str,
        vpath: &VirtualPath,
    ) -> Result<Option<CoreRootSpec>, MuninnError> {
        let resolver = self.storage.resolver();
        // Channel space has no core root files. Returning before any resolve keeps
        // this pre-gate step from probing a channel the caller may not read.
        if matches!(
            resolver.detect_region(vpath),
            Region::Channel(_) | Region::UnconfiguredChannel
        ) {
            return Ok(None);
        }
        let is_root = if resolver.is_agents_root_level(vpath) {
            true
        } else {
            // A directory symlink inside the vault must not let a subfolder path
            // reach the agents root directory under a different lexical parent.
            let physical = resolver.resolve(scope, vpath)?;
            let probe = resolver.resolve(scope, &self.agents_vpath("AGENTS.md")?)?;
            physical
                .as_path()
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .zip(probe.as_path().parent().and_then(|p| p.canonicalize().ok()))
                .is_some_and(|(parent, root_dir)| parent == root_dir)
        };
        if !is_root {
            return Ok(None);
        }
        let filename = vpath.as_path().file_name().unwrap_or("");
        match core_root_spec(filename) {
            Some(spec) => Ok(Some(spec)),
            None => Err(MuninnError::RootPathNotAllowed {
                virtual_path: vpath.as_str().to_string(),
                private_dir: resolver.private_dir().into_string(),
            }),
        }
    }

    /// Validate line and byte caps for a whitelisted core root file.
    fn check_core_bounds(
        spec: CoreRootSpec,
        clean_content: &str,
        expanded_content: &str,
    ) -> Result<(), MuninnError> {
        if let Some(cap) = spec.line_cap {
            let lines = clean_content.lines().count();
            if lines > cap {
                return Err(MuninnError::InvalidArgument {
                    message: format!(
                        "{} must not exceed {cap} lines (got {lines}); file left unchanged",
                        spec.filename
                    ),
                });
            }
        }
        if let Some(cap) = spec.byte_cap {
            if clean_content.len() > cap {
                return Err(MuninnError::InvalidArgument {
                    message: format!(
                        "{} must not exceed {cap} UTF-8 bytes; file left unchanged",
                        spec.filename
                    ),
                });
            }
            if expanded_content.len() > cap {
                return Err(MuninnError::InvalidArgument {
                    message: format!(
                        "expanded {} must not exceed {cap} UTF-8 bytes; file left unchanged",
                        spec.filename
                    ),
                });
            }
        }
        Ok(())
    }

    /// Apply the write-side link transform to the text at `written` in `note`, the whole note at
    /// `vpath` as it will be, and return that text.
    fn expand_links_for(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        note: &str,
        written: std::ops::Range<usize>,
    ) -> Result<String, MuninnError> {
        let resolver = self.storage.resolver();
        let region = resolver.detect_region(vpath);
        let regions = self.visible_regions(scope);
        let mut index = self.storage.build_link_index(scope, &regions)?;
        if !index.contains(vpath.as_str().strip_suffix(".md").unwrap_or(vpath.as_str())) {
            index.insert(vpath.as_str(), region)
        }
        crate::wikilink::expand_written(note, written, scope, region, resolver, &index)
    }

    /// `existing` with `content` appended, its links expanded.
    fn append_links_for(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        existing: &str,
        content: &str,
    ) -> Result<String, MuninnError> {
        let note = format!("{existing}{content}");
        let expanded = self.expand_links_for(scope, vpath, &note, existing.len()..note.len())?;
        Ok(format!("{existing}{expanded}"))
    }

    fn strip_links_for(&self, scope: &str, content: &str) -> String {
        crate::wikilink::strip_links(content, scope, self.storage.resolver())
    }

    /// [`Self::expand_links_for`] over every string leaf of a property value
    /// tree destined for the note at `vpath`, recursing into arrays and nested
    /// objects.
    fn expand_value_links_for(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        value: &Value,
    ) -> Result<Value, MuninnError> {
        let resolver = self.storage.resolver();
        let region = resolver.detect_region(vpath);
        let regions = self.visible_regions(scope);
        let index = self.storage.build_link_index(scope, &regions)?;
        crate::wikilink::expand_value_links(value, scope, region, resolver, &index)
    }

    /// [`Self::strip_links_for`] over every string leaf of a property value
    /// tree.
    fn strip_value_links_for(&self, scope: &str, value: &Value) -> Value {
        crate::wikilink::strip_value_links(value, scope, self.storage.resolver())
    }

    /// Map a [`PolicyError`] to the appropriate boundary error for `vpath`.
    fn policy_err(&self, err: PolicyError, vpath: &VirtualPath) -> MuninnError {
        match err {
            PolicyError::NotPermitted => MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            },
            PolicyError::WriteDenied => {
                let resolver = self.storage.resolver();
                let dir = resolver.private_dir();
                let agents_dir = dir.as_str();
                if resolver.detect_region(vpath) == Region::OutsideAgentsFolder
                    && self.policy.gate_write(Region::InsideAgentsFolder).is_ok()
                    && !agents_dir.is_empty()
                {
                    MuninnError::WriteDeniedOutsideAgents {
                        virtual_path: vpath.as_str().to_string(),
                        suggested_path: format!("{agents_dir}/{}", vpath.as_str()),
                    }
                } else {
                    MuninnError::WriteDenied {
                        virtual_path: vpath.as_str().to_string(),
                    }
                }
            }
        }
    }

    // --- handlers ---

    fn list_memory_notes(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(
            args,
            &["path_prefix", "glob", "order", "limit", "cursor", "view"],
        )?;

        let view = match opt_str(args, "view")?.as_deref() {
            None | Some("files") => ListView::Files,
            Some("dirs") => ListView::Dirs,
            Some(other) => {
                return Err(MuninnError::InvalidArgument {
                    message: format!("view must be \"files\" or \"dirs\", got {other:?}"),
                });
            }
        };

        let order = match opt_str(args, "order")?.as_deref() {
            None | Some("name_asc") => ListOrder::NameAsc,
            Some("name_desc") => ListOrder::NameDesc,
            Some(other) => {
                return Err(MuninnError::InvalidArgument {
                    message: format!("order must be \"name_asc\" or \"name_desc\", got {other:?}"),
                });
            }
        };

        let path_prefix = opt_str(args, "path_prefix")?;
        let glob = match opt_str(args, "glob")? {
            Some(pattern) => Some(
                globset::Glob::new(&pattern)
                    .map_err(|e| MuninnError::InvalidArgument {
                        message: format!("invalid glob: {e}"),
                    })?
                    .compile_matcher(),
            ),
            None => None,
        };
        let limit = match opt_u64(args, "limit")? {
            Some(n) if n > MAX_LIMIT => {
                return Err(MuninnError::InvalidArgument {
                    message: format!("limit must not exceed {MAX_LIMIT}"),
                });
            }
            Some(n) => n.max(1),
            None => DEFAULT_LIMIT,
        };
        let offset = match opt_str(args, "cursor")? {
            Some(c) => Cursor::decode(&c)?,
            None => 0,
        };

        let regions = self.visible_regions(&scope);
        let mut items: Vec<String> = self
            .storage
            .list_visible(&scope, &regions)?
            .into_iter()
            .map(|p| p.as_str().to_string())
            .collect();

        if matches!(order, ListOrder::NameDesc) {
            items.reverse();
        }

        if let Some(prefix) = &path_prefix {
            let effective = self.storage.resolver().prefix_filter(prefix);
            let with_sep = format!("{effective}/");
            items.retain(|p| p == &effective || p.starts_with(&with_sep));
        }

        if let Some(matcher) = &glob {
            items.retain(|p| matcher.is_match(p));
        }

        if matches!(view, ListView::Dirs) {
            // Derive every ancestor directory of each visible file. A BTreeSet
            // deduplicates and yields deterministic ascending order; the order
            // selector then reverses it to match the files view.
            let mut dirs: BTreeSet<String> = BTreeSet::new();
            for path in &items {
                let mut end = 0;
                while let Some(idx) = path[end..].find('/') {
                    let cut = end + idx;
                    dirs.insert(path[..cut].to_string());
                    end = cut + 1;
                }
            }
            items = dirs.into_iter().collect();
            if matches!(order, ListOrder::NameDesc) {
                items.reverse();
            }
        }

        let total = items.len() as u64;
        let start = offset.min(total) as usize;
        let end = (offset + limit).min(total) as usize;
        let page: Vec<String> = items[start..end].to_vec();
        let next_cursor = if (end as u64) < total {
            Some(Cursor::encode(end as u64))
        } else {
            None
        };

        Ok(ok_json(json!({
            "items": page,
            "next_cursor": next_cursor,
        })))
    }

    /// Gate and read one note's stored bytes for `scope`: policy gate by region,
    /// ID resolution, visibility check, read — no link transform. Shared by
    /// every reader so their gating cannot drift. Only for the version token:
    /// show callers [`Self::read_raw`], which hides links they may not follow.
    fn read_stored(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
    ) -> Result<(PhysicalPath, String), MuninnError> {
        let resolver = self.storage.resolver();
        let region = resolver.detect_region(vpath);
        self.gate_read(scope, region, vpath)?;
        let physical = resolver.resolve(scope, vpath)?;
        if !self.storage.is_visible(&physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        let stored = self.storage.read_stored(&physical);
        let stored = stored.map_err(|e| e.at(vpath))?;
        Ok((physical, stored))
    }

    /// [`Self::read_stored`] with unavailable links hidden.
    fn read_raw(&self, scope: &Caller, vpath: &VirtualPath) -> Result<String, MuninnError> {
        let (physical, stored) = self.read_stored(scope, vpath)?;
        self.storage.resolver().mask_links(&physical, stored)
    }

    /// Read one note for `scope` with full single-read semantics: [`Self::read_raw`]
    /// plus the virtual link transform. Shared by `read_memory_note` and
    /// `read_memory_notes` so the two cannot drift.
    fn read_one(&self, scope: &Caller, vpath: &VirtualPath) -> Result<String, MuninnError> {
        Ok(self.strip_links_for(scope, &self.read_raw(scope, vpath)?))
    }

    /// [`Self::read_one`] plus the optional line range: the slice is applied to
    /// the agent-facing content (after the link strip), so line numbers match a
    /// whole-note read and a suffix never leaks through a slice boundary.
    /// Returns the content and, only when a range was requested, the full
    /// note's line count. Shared by `read_memory_note` and `read_memory_notes`
    /// so range semantics cannot drift.
    fn read_one_ranged(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        range: Option<LineRange>,
    ) -> Result<(String, Option<u64>), MuninnError> {
        let content = self.read_one(scope, vpath)?;
        Ok(match range {
            Some(range) => {
                let (sliced, total) = slice_lines(&content, range);
                (sliced, Some(total))
            }
            None => (content, None),
        })
    }

    fn read_memory_note(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(
            args,
            &["path", "backlinks", "offset", "limit", "include_version"],
        )?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        let want_backlinks = opt_bool(args, "backlinks")?.unwrap_or(false);
        let range = opt_line_range(args)?;
        let want_version = opt_bool(args, "include_version")?.unwrap_or(false);
        // Read exactly once: the token and transformed/sliced content must identify
        // the same snapshot even when another process replaces the file concurrently.
        let (physical, raw) = self.read_stored(&scope, &vpath)?;
        let version = want_version.then(|| self.storage.version(&physical, raw.as_bytes()));
        let masked = self.storage.resolver().mask_links(&physical, raw)?;
        let clean = self.strip_links_for(&scope, &masked);
        let (content, total_lines) = match range {
            Some(range) => {
                let (content, total) = slice_lines(&clean, range);
                (content, Some(total))
            }
            None => (clean, None),
        };
        let mut structured = json!({ "content": &content });
        if let Some(version) = version {
            structured["version"] = json!(version);
        }
        if let Some(total) = total_lines {
            structured["total_lines"] = json!(total);
        }
        if want_backlinks {
            structured["backlinks"] = json!(self.collect_backlinks(&scope, &vpath)?);
        }
        let mut result = CallToolResult::success(vec![ContentBlock::text(content)]);
        result.structured_content = Some(structured);
        Ok(result)
    }

    fn read_memory_notes(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["paths"])?;
        let entries = match args.get("paths") {
            Some(Value::Array(items)) => items
                .iter()
                .map(parse_batch_entry)
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => {
                return Err(MuninnError::InvalidArgument {
                    message: "argument 'paths' must be an array".to_string(),
                });
            }
            None => {
                return Err(MuninnError::InvalidArgument {
                    message: "missing required argument 'paths'".to_string(),
                });
            }
        };
        if entries.is_empty() {
            return Err(MuninnError::InvalidArgument {
                message: "argument 'paths' must contain at least one path".to_string(),
            });
        }
        if entries.len() > MAX_BATCH_READ {
            return Err(MuninnError::InvalidArgument {
                message: format!("argument 'paths' must not exceed {MAX_BATCH_READ} entries"),
            });
        }
        let notes: Vec<Value> = entries
            .iter()
            .map(|(path, range)| {
                match VirtualPath::new(path)
                    .and_then(|vpath| self.read_one_ranged(&scope, &vpath, *range))
                {
                    Ok((content, Some(total))) => {
                        json!({ "path": path, "content": content, "total_lines": total })
                    }
                    Ok((content, None)) => json!({ "path": path, "content": content }),
                    Err(err) => json!({
                        "path": path,
                        "error": { "code": err.code().as_str(), "message": err.to_string() },
                    }),
                }
            })
            .collect();
        Ok(ok_json(json!({ "notes": notes })))
    }

    /// The clean virtual paths of every visible note containing at least one
    /// link that resolves to `vpath`, deduplicated and sorted ascending — looked
    /// up in the caller's maintained reverse index (proportional to the result
    /// set, not the vault).
    fn collect_backlinks(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
    ) -> Result<Vec<String>, MuninnError> {
        let target_clean = vpath.as_str().strip_suffix(".md").unwrap_or(vpath.as_str());
        let regions = self.visible_regions(scope);
        Ok(self.backlinks.backlinks_in(scope, &regions, target_clean))
    }

    fn write_memory_note(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(
            args,
            &[
                "path",
                "content",
                "append",
                "expected_version",
                "expected_absent",
            ],
        )?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        let raw_content = require_str(args, "content")?;
        let append = opt_bool(args, "append")?.unwrap_or(false);
        let expected_version = opt_str(args, "expected_version")?;
        let expected_absent = opt_bool(args, "expected_absent")?.unwrap_or(false);
        let core_spec = self.classify_root_target(&scope, &vpath)?;

        let cas = match (expected_version.as_deref(), expected_absent) {
            (None, false) => None,
            (None, true) => Some(ExpectedState::Absent),
            (Some(v), false) if !v.trim().is_empty() => Some(ExpectedState::Version(v)),
            (Some(_), true) => {
                return Err(MuninnError::InvalidArgument {
                    message: "provide at most one of expected_version or expected_absent=true"
                        .to_string(),
                });
            }
            (Some(_), false) => {
                return Err(MuninnError::InvalidArgument {
                    message: "expected_version must not be empty".to_string(),
                });
            }
        };
        if cas.is_some() && append {
            return Err(MuninnError::InvalidArgument {
                message: "append cannot be combined with expected_version or expected_absent"
                    .to_string(),
            });
        }
        if let Some(spec) = core_spec
            && spec.require_cas
        {
            if append {
                return Err(MuninnError::InvalidArgument {
                    message: format!(
                        "{} does not support append; provide full content with expected_version or expected_absent=true",
                        spec.filename
                    ),
                });
            }
            if cas.is_none() {
                return Err(MuninnError::InvalidArgument {
                    message: format!(
                        "{} requires expected_version (from include_version=true) or expected_absent=true",
                        spec.filename
                    ),
                });
            }
        }

        // Gate by policy before the link transform so a read-only/denied region
        // reports its policy error rather than a leak-guard `write_denied`.
        let region = self.storage.resolver().detect_region(&vpath);
        self.gate_write(&scope, region, &vpath)?;
        // Appended text is expanded with the note it joins, under the write lock.
        let expanded = if append {
            String::new()
        } else {
            self.expand_links_for(&scope, &vpath, &raw_content, 0..raw_content.len())?
        };
        if let Some(spec) = core_spec
            && !append
        {
            Self::check_core_bounds(spec, &raw_content, &expanded)?;
        }

        if let Some(expected) = cas {
            let mut version_out = String::new();
            let mut result = self.gated_write(&scope, &vpath, |physical, storage| {
                let (written, version) =
                    storage.modify_conditional(physical, expected, |_| Ok(expanded.clone()))?;
                version_out = version;
                Ok(written)
            })?;
            let mut value = result
                .structured_content
                .take()
                .expect("gated write returns structured content");
            value["version"] = json!(version_out);
            return Ok(ok_json(value));
        }

        self.gated_write(&scope, &vpath, |physical, storage| {
            if append {
                storage.read_modify_write(physical, |current| {
                    let existing = current.unwrap_or_default();
                    let combined =
                        self.append_links_for(&scope, &vpath, &existing, &raw_content)?;
                    if let Some(spec) = core_spec {
                        let clean_combined = self.strip_links_for(&scope, &combined);
                        Self::check_core_bounds(spec, &clean_combined, &combined)?;
                    }
                    Ok(combined)
                })
            } else {
                storage.write_atomic(physical, &expanded)
            }
        })
    }

    /// Write up to [`MAX_BATCH_WRITE`] notes in one call, all-or-nothing on
    /// validation. Phase 1 validates every entry with the exact per-entry
    /// semantics of `write_memory_note` — reserved roots, policy gating, link
    /// expansion (against the visible set seeded with the batch's own paths, so
    /// intra-batch links resolve order-independently), and visibility — and
    /// computes the final contents with no writes; phase 2 then applies in
    /// request order. Each applied entry is atomic and indexed synchronously,
    /// but the batch is not transactional across entries: a failure or crash
    /// mid-apply leaves a clean prefix of the batch applied.
    fn write_memory_notes(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["notes"])?;
        let raw_entries = match args.get("notes") {
            Some(Value::Array(items)) => items,
            Some(_) => {
                return Err(MuninnError::InvalidArgument {
                    message: "argument 'notes' must be an array".to_string(),
                });
            }
            None => {
                return Err(MuninnError::InvalidArgument {
                    message: "missing required argument 'notes'".to_string(),
                });
            }
        };
        if raw_entries.is_empty() {
            return Err(MuninnError::InvalidArgument {
                message: "argument 'notes' must contain at least one entry".to_string(),
            });
        }
        if raw_entries.len() > MAX_BATCH_WRITE {
            return Err(MuninnError::InvalidArgument {
                message: format!("argument 'notes' must not exceed {MAX_BATCH_WRITE} entries"),
            });
        }

        let resolver = self.storage.resolver();

        // --- Phase 1: validate and compute; no writes. ---
        let mut entries = Vec::with_capacity(raw_entries.len());
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for raw in raw_entries {
            let (path, content, append) = parse_batch_write_entry(raw)?;
            let vpath = VirtualPath::new(&path)?;
            if !seen.insert(vpath.as_str().to_string()) {
                return Err(MuninnError::InvalidArgument {
                    message: format!("duplicate path '{}' in 'notes'", vpath.as_str()),
                });
            }
            let region = resolver.detect_region(&vpath);
            entries.push((path, vpath, region, content, append));
        }

        // The link index is seeded with the batch's own paths before any entry
        // expands, so an entry can link to a note created by another entry of
        // the same call and resolution is independent of entry order.
        let index = {
            let regions = self.visible_regions(&scope);
            let base = self.storage.build_link_index(&scope, &regions)?;
            let pending: Vec<LinkEntry> = entries
                .iter()
                .map(|(_, vpath, region, _, _)| LinkEntry {
                    clean_path: vpath
                        .as_str()
                        .strip_suffix(".md")
                        .unwrap_or(vpath.as_str())
                        .to_string(),
                    region: *region,
                })
                .collect();
            crate::wikilink::seed_index(&base, &pending)
        };

        let mut prepared = Vec::with_capacity(entries.len());
        for (path, vpath, region, raw_content, append) in entries {
            let core_spec = self.classify_root_target(&scope, &vpath)?;
            if let Some(spec) = core_spec
                && spec.require_cas
            {
                return Err(MuninnError::InvalidArgument {
                    message: format!(
                        "{} requires versioned updates; use write_memory_note or edit_memory_note with expected_version or expected_absent=true",
                        spec.filename
                    ),
                });
            }
            self.gate_write(&scope, region, &vpath)?;
            let physical = resolver.resolve(&scope, &vpath)?;
            if !self.storage.is_visible(&physical) {
                return Err(MuninnError::PathNotPermitted {
                    virtual_path: vpath.as_str().to_string(),
                });
            }
            let existing = match append.then(|| self.storage.read(&physical)).transpose() {
                Err(MuninnError::NotFound { .. }) => None,
                other => other?,
            };
            let before = existing.as_deref().unwrap_or_default();
            let note = format!("{before}{raw_content}");
            let written = before.len()..note.len();
            let content =
                crate::wikilink::expand_written(&note, written, &scope, region, resolver, &index)?;
            // Writing repeats both checks, but failing there would leave earlier entries applied.
            self.storage.unmask(&physical, &physical, &content)?;
            if let Some(spec) = core_spec {
                if append {
                    let combined_clean = match existing {
                        Some(existing) => {
                            format!("{}{raw_content}", self.strip_links_for(&scope, &existing))
                        }
                        None => raw_content.clone(),
                    };
                    Self::check_core_bounds(spec, &combined_clean, &content)?;
                } else {
                    Self::check_core_bounds(spec, &raw_content, &content)?;
                }
            }
            prepared.push((path, region, physical, content, append, core_spec));
        }

        // --- Phase 2: apply in request order. ---
        let mut results = Vec::with_capacity(prepared.len());
        let mut created = Vec::new();
        let mut failed = None;
        for (path, region, physical, content, append, core_spec) in prepared {
            let is_new = !physical.as_path().exists();
            let outcome = if append {
                // The locked read-modify-write, not precomputed bytes: an
                // external edit between the phases must not be lost.
                self.storage.read_modify_write(&physical, |current| {
                    let combined = match current {
                        Some(existing) => format!("{existing}{content}"),
                        None => content.clone(),
                    };
                    if let Some(spec) = core_spec {
                        let clean_combined = self.strip_links_for(&scope, &combined);
                        Self::check_core_bounds(spec, &clean_combined, &combined)?;
                    }
                    Ok(combined)
                })
            } else {
                self.storage.write_atomic(&physical, &content)
            };
            let written = match outcome {
                Ok(written) => written,
                Err(error) => {
                    failed = Some((path, error));
                    break;
                }
            };
            if is_new {
                created.push((results.len(), VirtualPath::new(&path)?, region));
            }
            self.recall_on_write(&scope, region, &physical);
            self.backlinks_on_write(&scope, region, &physical);
            results.push(json!({ "path": path, "bytes_written": written }));
        }
        for (i, path, region) in created {
            if let Err(error) = self.bind_pending(&scope, &path, region) {
                results[i]["pending_links"] = json!(error.code().as_str());
            }
        }
        let Some((path, error)) = failed else {
            return Ok(ok_json(json!({ "results": results })));
        };
        let mut result = ok_json(json!({
            "code": error.code().as_str(),
            "message": format!("{error}; only the entries in `results` were saved, so retry from '{path}'"),
            "path": path,
            "results": results,
        }));
        result.is_error = Some(true);
        Ok(result)
    }

    fn edit_memory_note(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(
            args,
            &[
                "path",
                "search_string",
                "replace_string",
                "expected_version",
            ],
        )?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        let search = require_str(args, "search_string")?;
        let replace = require_str(args, "replace_string")?;
        let expected_version = opt_str(args, "expected_version")?;
        let core_spec = self.classify_root_target(&scope, &vpath)?;

        if let Some(v) = expected_version.as_deref()
            && v.trim().is_empty()
        {
            return Err(MuninnError::InvalidArgument {
                message: "expected_version must not be empty".to_string(),
            });
        }
        if let Some(spec) = core_spec
            && spec.require_cas
            && expected_version.is_none()
        {
            return Err(MuninnError::InvalidArgument {
                message: format!(
                    "{} requires expected_version (from include_version=true)",
                    spec.filename
                ),
            });
        }

        let region = self.storage.resolver().detect_region(&vpath);
        self.gate_write(&scope, region, &vpath)?;
        let resolver = self.storage.resolver();
        let physical = resolver.resolve(&scope, &vpath)?;
        if !self.storage.is_visible(&physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }

        let compute_next = |raw: &str| -> Result<String, MuninnError> {
            let next = crate::wikilink::edit_clean_view(
                raw,
                &scope,
                resolver,
                &search,
                &replace,
                |s, at| self.expand_links_for(&scope, &vpath, s, at),
            )?;
            if let Some(spec) = core_spec {
                let clean_next = self.strip_links_for(&scope, &next);
                Self::check_core_bounds(spec, &clean_next, &next)?;
            }
            Ok(next)
        };

        let version_out = if let Some(version) = expected_version.as_deref() {
            let (_, new_ver) = self.storage.modify_conditional(
                &physical,
                ExpectedState::Version(version),
                |current| {
                    let existing = current.ok_or_else(|| MuninnError::NotFound {
                        virtual_path: vpath.as_str().to_string(),
                    })?;
                    compute_next(&existing)
                },
            )?;
            Some(new_ver)
        } else {
            self.storage
                .edit_with(&physical, compute_next)
                .map_err(|e| e.at(&vpath))?;
            None
        };

        let replaced = search.len();
        self.recall_on_write(&scope, region, &physical);
        self.backlinks_on_write(&scope, region, &physical);
        let mut result = json!({ "chars_replaced": replaced });
        if let Some(ver) = version_out {
            result["version"] = json!(ver);
        }
        Ok(ok_json(result))
    }

    fn delete_memory_note(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["path"])?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        if self.classify_root_target(&scope, &vpath)?.is_some() {
            return Err(MuninnError::CoreFileProtected {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        let resolver = self.storage.resolver();
        let region = resolver.detect_region(&vpath);
        self.gate_write(&scope, region, &vpath)?;
        let physical = resolver.resolve(&scope, &vpath)?;
        if !self.storage.is_visible(&physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        self.storage.delete(&physical).map_err(|e| e.at(&vpath))?;
        self.backlinks_on_delete(&scope, region, &physical);
        let removed_dirs = self.prune_empty_parents(&scope, &physical);
        Ok(ok_json(
            json!({ "deleted": true, "removed_dirs": removed_dirs }),
        ))
    }

    /// Prune the folders a delete left empty and report them as clean virtual paths.
    fn prune_empty_parents(&self, scope: &str, physical: &PhysicalPath) -> Vec<String> {
        let resolver = self.storage.resolver();
        self.storage
            .prune_empty_parents(physical, scope)
            .iter()
            .filter_map(|dir| resolver.clean_dir_path(dir, scope))
            .map(|v| v.as_str().to_string())
            .collect()
    }

    /// Move a note from `path` to `new_path`, rewriting every visible incoming
    /// link to resolve to the new location. Phase 1 validates everything and
    /// computes every rewritten content with no writes; phase 2 then moves the
    /// note and rewrites its referrers. A crash mid-flight leaves one copy that
    /// every referrer still resolves to by ID. Personal files have no ID, so they
    /// go destination → referrers → source and a crash leaves both copies.
    ///
    /// Renames once left two managed copies too. Repeating such a rename finishes it.
    fn rename_memory_note(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["path", "new_path"])?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        let new_vpath = VirtualPath::new(&require_str(args, "new_path")?)?;
        let _renaming = self.storage.locks().start_rename();
        let resolver = self.storage.resolver();
        // Before the checks below, which resolve the source and refuse a shared ID.
        let resuming = resolver.resume_move(&scope, &vpath, &new_vpath);

        // --- Phase 1: validate and compute; no writes. ---
        // Core root files cannot be moved or overwritten via rename; non-whitelisted
        // root paths are rejected by the root whitelist.
        if self.classify_root_target(&scope, &vpath)?.is_some() {
            return Err(MuninnError::CoreFileProtected {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        if self.classify_root_target(&scope, &new_vpath)?.is_some() {
            return Err(MuninnError::CoreFileProtected {
                virtual_path: new_vpath.as_str().to_string(),
            });
        }

        // Both the source's and the destination's region must be policy-writable.
        let src_region = resolver.detect_region(&vpath);
        self.gate_write(&scope, src_region, &vpath)?;
        let dest_region = resolver.detect_region(&new_vpath);
        self.gate_write(&scope, dest_region, &new_vpath)?;

        if (src_region == Region::OutsideAgentsFolder)
            != (dest_region == Region::OutsideAgentsFolder)
        {
            return Err(MuninnError::WriteDenied {
                virtual_path: new_vpath.to_string(),
            });
        }
        let src_physical = resolver.resolve(&scope, &vpath)?;
        if !self.storage.is_visible(&src_physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        let stored = self.storage.read(&src_physical);
        let stored = stored.map_err(|e| e.at(&vpath))?;

        let dest_physical = resolver.resolve(&scope, &new_vpath)?;
        if !self.storage.is_visible(&dest_physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: new_vpath.as_str().to_string(),
            });
        }
        if dest_physical.as_path().exists() {
            return Err(MuninnError::DestinationExists {
                virtual_path: new_vpath.as_str().to_string(),
            });
        }

        let dest_physical = if src_region != Region::OutsideAgentsFolder
            || dest_region != Region::OutsideAgentsFolder
        {
            resolver.prepare_move(&scope, &vpath, &new_vpath)?;
            resolver.resolve(&scope, &new_vpath)?
        } else {
            dest_physical
        };
        let source_clean = vpath.as_str().strip_suffix(".md").unwrap_or(vpath.as_str());
        let dest_entry = LinkEntry {
            clean_path: new_vpath
                .as_str()
                .strip_suffix(".md")
                .unwrap_or(new_vpath.as_str())
                .to_string(),
            region: dest_region,
        };
        let regions = self.visible_regions(&scope);
        let index = self.storage.build_link_index(&scope, &regions)?;

        // The moved note's own content: strip to the clean form, re-point
        // self-references at the destination, then re-expand for the
        // destination's region against the post-rename visible set (the
        // cross-scope leak guard surfaces here, before any mutation).
        let clean_content = self.strip_links_for(&scope, &stored);
        let (retargeted, _) = crate::wikilink::retarget_links(
            &clean_content,
            source_clean,
            &dest_entry,
            &scope,
            dest_region,
            resolver,
        )?;
        let post = crate::wikilink::post_rename_index(&index, source_clean, &dest_entry);
        let dest_content =
            crate::wikilink::expand_links(&retargeted, &scope, dest_region, resolver, &post)?;
        let leftover = if resuming {
            let copy = self.storage.read(&dest_physical)?;
            // A copy that says anything else holds someone's edit; keep both files.
            if self.strip_links_for(&scope, &copy) != self.strip_links_for(&scope, &dest_content) {
                return Err(MuninnError::DuplicateNoteId);
            }
            Some(copy)
        } else {
            None
        };

        // Referrers: discovered by looking the source up in the caller's
        // reverse index (proportional to the referrer set, not the vault). Each
        // must live in a writable region; compute each rewritten content now.
        let mut rewrites: Vec<(Region, PhysicalPath, String, String)> = Vec::new();
        let referrer_regions = self.visible_regions(&scope);
        let referrers = if resuming {
            // The backlink index cannot resolve an ID that two files share, so look for the ID.
            let id = self.storage.note_id(&src_physical).unwrap_or_default();
            let mut found = Vec::new();
            for note in self.storage.list_visible(&scope, &referrer_regions)? {
                let body = resolver
                    .resolve(&scope, &note)
                    .and_then(|p| self.storage.read(&p));
                if body.is_ok_and(|b| b.contains(id)) {
                    found.push(note.to_string());
                }
            }
            found
        } else {
            self.backlinks
                .backlinks_in(&scope, &referrer_regions, source_clean)
        };
        for referrer in referrers {
            let Ok(referrer) = VirtualPath::new(&referrer) else {
                continue;
            };
            if referrer == vpath || (resuming && referrer == new_vpath) {
                continue; // the moved note's own content is handled above
            }
            // Incoming-link rewrites must not bypass CAS on `AGENTS.md`.
            // Refuse before phase 2 so neither source nor destination changes.
            if let Some(spec) = self.classify_root_target(&scope, &referrer)?
                && spec.require_cas
            {
                return Err(MuninnError::CoreFileProtected {
                    virtual_path: referrer.as_str().to_string(),
                });
            }
            let r_physical = resolver.resolve(&scope, &referrer)?;
            let Ok(r_content) = self.storage.read(&r_physical) else {
                continue; // unreadable notes cannot contain resolvable links
            };
            let r_region = resolver.detect_region(&referrer);
            self.gate_write(&scope, r_region, &referrer)?;
            let (rewritten, _) = crate::wikilink::retarget_links(
                &r_content,
                source_clean,
                &dest_entry,
                &scope,
                r_region,
                resolver,
            )?;
            if rewritten != r_content {
                rewrites.push((r_region, r_physical, rewritten, r_content));
            }
        }

        // --- Phase 2: mutate, in the order `Storage::rename_many` explains. All
        // files are fsynced together before the first rename, so the wait does
        // not grow with the referrer count. The indexes then take up exactly the
        // files that landed, even when the rename failed halfway. ---
        let notes_rewritten = rewrites.len();
        let mut targets = vec![(dest_region, &dest_physical)];
        targets.extend(rewrites.iter().map(|(r, p, _, _)| (*r, p)));
        let mut files = vec![(&dest_physical, dest_content.as_str(), leftover.as_deref())];
        files.extend(
            rewrites
                .iter()
                .map(|(_, p, c, old)| (p, c.as_str(), Some(old.as_str()))),
        );
        let mut landed = Vec::with_capacity(targets.len() + 1);
        let outcome = self
            .storage
            .rename_many(&src_physical, &stored, &files, |i| {
                landed.push(targets[i]);
            });
        landed.push((src_region, &src_physical));
        self.index_writes(&scope, &landed);
        if src_region != Region::OutsideAgentsFolder || dest_region != Region::OutsideAgentsFolder {
            if let Some(engine) = &self.recall {
                engine.mark_dirty();
            }
            self.backlinks.mark_dirty();
        }
        // A failed rename may have moved the note already, so the indexes were updated first.
        outcome?;
        let removed_dirs = self.prune_empty_parents(&scope, &src_physical);

        Ok(ok_json(json!({
            "renamed": true,
            "path": vpath.as_str(),
            "new_path": new_vpath.as_str(),
            "notes_rewritten": notes_rewritten,
            "removed_dirs": removed_dirs,
        })))
    }

    fn read_note_properties(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["path"])?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        // Frontmatter links use the same virtual paths as body links.
        let content = self.read_raw(&scope, &vpath)?;
        let props = crate::frontmatter::parse(&content).props;
        Ok(ok_json(
            json!({ "properties": self.strip_value_links_for(&scope, &props) }),
        ))
    }

    fn update_note_properties(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["path", "properties_json", "expected_version"])?;
        let vpath = VirtualPath::new(&require_str(args, "path")?)?;
        let updates = require_json_object(args, "properties_json")?;
        let expected_version = opt_str(args, "expected_version")?;
        let core_spec = self.classify_root_target(&scope, &vpath)?;

        if let Some(v) = expected_version.as_deref()
            && v.trim().is_empty()
        {
            return Err(MuninnError::InvalidArgument {
                message: "expected_version must not be empty".to_string(),
            });
        }
        if let Some(spec) = core_spec
            && spec.require_cas
            && expected_version.is_none()
        {
            return Err(MuninnError::InvalidArgument {
                message: format!(
                    "{} requires expected_version (from include_version=true)",
                    spec.filename
                ),
            });
        }

        let region = self.storage.resolver().detect_region(&vpath);
        self.gate_write(&scope, region, &vpath)?;
        let physical = self.storage.resolver().resolve(&scope, &vpath)?;
        if !self.storage.is_visible(&physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        // The whole merge runs under the per-target lock so concurrent updates
        // to different keys both land. Supplied string values get the
        // write-side link transform (the cross-scope leak guard fires before
        // any mutation); the merge itself stays a pure data operation and the
        // body is untouched.
        let updates = Value::Object(updates);
        let mut merged = Value::Object(Map::new());
        let apply_merge = |current: Option<String>| -> Result<String, MuninnError> {
            let existing = current.ok_or_else(|| MuninnError::NotFound {
                virtual_path: vpath.as_str().to_string(),
            })?;
            let Value::Object(expanded) = self.expand_value_links_for(&scope, &vpath, &updates)?
            else {
                unreachable!("expanding an object yields an object");
            };
            let next = crate::frontmatter::merge(&existing, &expanded).map_err(|e| {
                MuninnError::InvalidArgument {
                    message: e.to_string(),
                }
            })?;
            if let Some(spec) = core_spec {
                let clean_next = self.strip_links_for(&scope, &next);
                Self::check_core_bounds(spec, &clean_next, &next)?;
            }
            merged = crate::frontmatter::parse(&next).props;
            Ok(next)
        };

        let version_out = if let Some(version) = expected_version.as_deref() {
            let (_, new_ver) = self.storage.modify_conditional(
                &physical,
                ExpectedState::Version(version),
                apply_merge,
            )?;
            Some(new_ver)
        } else {
            self.storage.read_modify_write(&physical, apply_merge)?;
            None
        };
        self.recall_on_write(&scope, region, &physical);
        self.backlinks_on_write(&scope, region, &physical);
        // The response is the merged set in the agent-facing clean form, even
        // when untouched existing keys carry suffixed values.
        let mut out = json!({ "properties": self.strip_value_links_for(&scope, &merged) });
        if let Some(ver) = version_out {
            out["version"] = json!(ver);
        }
        Ok(ok_json(out))
    }

    fn load_session_context(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.scope_map(args, &["include_layout"])?;
        let include_layout = opt_bool(args, "include_layout")?.unwrap_or(false);
        let mut sc = crate::session_context::render_session_context(
            &self.storage,
            &self.templates.session_context,
            &scope,
            crate::session_context::RenderKind::Context,
        )?;
        if include_layout {
            let layout = crate::session_context::render_layout(
                &self.storage,
                &self.templates.memory_layout,
                &self.templates.memory_conventions,
                &scope,
                self.channel_writes(),
            )?;
            if !layout.trim().is_empty() {
                sc.rendered = format!("{}\n\n{}", sc.rendered.trim_end(), layout.trim_start());
            }
        }
        Ok(ok_json(
            json!({ "rendered": sc.rendered, "missing": sc.missing }),
        ))
    }

    fn append_diary_entry(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let scope = self.resolve_scope(args, &["content", "title"])?;
        let content = require_str(args, "content")?;
        if content.is_empty() {
            return Err(MuninnError::InvalidArgument {
                message: "content must not be empty".to_string(),
            });
        }
        let title = opt_str(args, "title")?;
        let now = Utc::now().with_timezone(&self.timezone);
        let date = now.format("%Y-%m-%d").to_string();
        let time = now.format("%H:%M:%S").to_string();
        let heading = match title.as_deref() {
            Some(t) if !t.is_empty() => format!("## {time} — {t}"),
            _ => format!("## {time}"),
        };
        let vpath = self.agents_vpath(&format!("diary/{date}.md"))?;

        let region = self.storage.resolver().detect_region(&vpath);
        self.gate_write(&scope, region, &vpath)?;
        let resolver = self.storage.resolver();
        let physical = resolver.resolve(&scope, &vpath)?;
        if !self.storage.is_visible(&physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        let written = self.storage.read_modify_write(&physical, |current| {
            let before = match current {
                Some(existing) => format!("{existing}\n"),
                None => format!("# {date}\n\n"),
            };
            self.append_links_for(&scope, &vpath, &before, &format!("{heading}\n{content}\n"))
        })?;
        self.recall_on_write(&scope, region, &physical);
        self.backlinks_on_write(&scope, region, &physical);
        Ok(ok_json(json!({ "bytes_written": written })))
    }

    // Bind only exact pending paths within this channel. Never overwrite a concurrent edit.
    fn bind_pending(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        region: Region,
    ) -> Result<(), MuninnError> {
        let mut bound = Vec::new();
        let outcome = self.bind_sources(scope, vpath, region, &mut bound);
        let bound: Vec<_> = bound.iter().map(|p| (region, p)).collect();
        self.index_writes(scope, &bound);
        outcome
    }

    /// Rewrite the notes with a pending link to `vpath`, adding each written file to `bound`.
    fn bind_sources(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        region: Region,
        bound: &mut Vec<PhysicalPath>,
    ) -> Result<(), MuninnError> {
        if region == Region::OutsideAgentsFolder {
            return Ok(());
        }
        let resolver = self.storage.resolver();
        let target = vpath.as_str().strip_suffix(".md").unwrap();
        let entry = LinkEntry {
            clean_path: target.to_owned(),
            region,
        };
        for source in self.collect_backlinks(scope, vpath)? {
            let src = VirtualPath::new(&source)?;
            if src == *vpath
                || resolver.detect_region(&src) != region
                || self
                    .classify_root_target(scope, &src)?
                    .is_some_and(|spec| spec.require_cas)
            {
                continue;
            }
            self.gate_write(scope, region, &src)?;
            let physical = resolver.resolve(scope, &src)?;
            // The version below covers the stored bytes.
            let old = self.storage.read_stored(&physical)?;
            let next = crate::wikilink::bind_pending(&old, &entry, scope, resolver)?;
            if next == old {
                continue;
            }
            if let Some(spec) = self.classify_root_target(scope, &src)? {
                Self::check_core_bounds(spec, &self.strip_links_for(scope, &next), &next)?;
            }
            let version = self.storage.version(&physical, old.as_bytes());
            self.storage
                .modify_conditional(&physical, ExpectedState::Version(&version), |_| Ok(next))?;
            bound.push(physical);
        }
        Ok(())
    }

    /// Shared write path: gate by policy, enforce visibility, then run `op`.
    fn gated_write(
        &self,
        scope: &Caller,
        vpath: &VirtualPath,
        op: impl FnOnce(&crate::path::PhysicalPath, &Storage) -> Result<usize, MuninnError>,
    ) -> Result<CallToolResult, MuninnError> {
        let resolver = self.storage.resolver();
        let region = resolver.detect_region(vpath);
        self.gate_write(scope, region, vpath)?;
        let physical = resolver.resolve(scope, vpath)?;
        if !self.storage.is_visible(&physical) {
            return Err(MuninnError::PathNotPermitted {
                virtual_path: vpath.as_str().to_string(),
            });
        }
        let created = !physical.as_path().exists();
        let written = op(&physical, &self.storage)?;
        self.recall_on_write(scope, region, &physical);
        self.backlinks_on_write(scope, region, &physical);
        if created && let Err(error) = self.bind_pending(scope, vpath, region) {
            return Ok(ok_json(
                json!({"bytes_written":written,"pending_links":error.code().as_str()}),
            ));
        }
        Ok(ok_json(json!({ "bytes_written": written })))
    }

    fn recall_memory_notes(&self, args: &JsonObject) -> Result<CallToolResult, MuninnError> {
        let engine = self
            .recall
            .as_ref()
            .expect("recall_memory_notes dispatched only when recall is enabled");
        let scope = self.resolve_scope(
            args,
            &[
                "query",
                "regex",
                "filters",
                "modified_after",
                "modified_before",
                "path_prefix",
                "limit",
                "cursor",
            ],
        )?;

        let text = opt_str(args, "query")?;
        let regex = opt_str(args, "regex")?;
        let filters = parse_filters(args)?;
        let modified_after = opt_time_bound(args, "modified_after", self.timezone)?;
        let modified_before = opt_time_bound(args, "modified_before", self.timezone)?;
        let path_prefix = opt_str(args, "path_prefix")?;
        if text.is_none()
            && regex.is_none()
            && filters.is_empty()
            && modified_after.is_none()
            && modified_before.is_none()
        {
            return Err(MuninnError::InvalidArgument {
                message: "at least one of query, regex, filters, modified_after, or \
                          modified_before is required"
                    .to_string(),
            });
        }
        let limit = match opt_u64(args, "limit")? {
            Some(n) if n > MAX_LIMIT => {
                return Err(MuninnError::InvalidArgument {
                    message: format!("limit must not exceed {MAX_LIMIT}"),
                });
            }
            Some(n) => n.max(1),
            None => DEFAULT_LIMIT,
        };
        let offset = match opt_str(args, "cursor")? {
            Some(c) => Cursor::decode(&c)?,
            None => 0,
        };

        let regions = self.visible_regions(&scope);
        let query = RecallQuery {
            text,
            regex,
            filters,
            path_prefix,
            limit,
            offset,
            modified_after,
            modified_before,
        };
        let results = engine.recall(&scope, &regions, &query)?;

        let hits: Vec<Value> = results
            .hits
            .into_iter()
            .map(|h| {
                let mut hit = json!({ "path": h.path, "score": h.score, "snippets": h.snippets });
                if let Some(modified_at) = h.modified_at {
                    hit["modified_at"] = json!(modified_at);
                }
                hit
            })
            .collect();
        Ok(ok_json(json!({
            "hits": hits,
            "next_cursor": results.next_cursor,
            "truncated": results.truncated,
        })))
    }
}

/// Parse the optional `filters` argument into [`PropertyFilter`]s.
fn parse_filters(args: &JsonObject) -> Result<Vec<PropertyFilter>, MuninnError> {
    let raw = match args.get("filters") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a,
        Some(_) => {
            return Err(MuninnError::InvalidArgument {
                message: "argument 'filters' must be an array".to_string(),
            });
        }
    };
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let obj = item
            .as_object()
            .ok_or_else(|| MuninnError::InvalidArgument {
                message: "each filter must be an object with 'key' and 'op'".to_string(),
            })?;
        let key = match obj.get("key") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => {
                return Err(MuninnError::InvalidArgument {
                    message: "each filter must have a non-empty string 'key'".to_string(),
                });
            }
        };
        let op = match obj.get("op").and_then(Value::as_str) {
            Some("exists") => FilterOp::Exists,
            Some("eq") => FilterOp::Eq,
            Some("contains") => FilterOp::Contains,
            Some("gt") => FilterOp::Gt,
            Some("lt") => FilterOp::Lt,
            Some("ge") => FilterOp::Ge,
            Some("le") => FilterOp::Le,
            _ => {
                return Err(MuninnError::InvalidArgument {
                    message: "filter 'op' must be one of exists|eq|contains|gt|lt|ge|le"
                        .to_string(),
                });
            }
        };
        let value = match obj.get("value") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                return Err(MuninnError::InvalidArgument {
                    message: "filter 'value' must be a string".to_string(),
                });
            }
        };
        out.push(PropertyFilter { key, op, value });
    }
    Ok(out)
}

// --- free helpers ---

/// Build a successful tool result whose text is the JSON form and whose
/// structured content is `value`.
fn ok_json(value: Value) -> CallToolResult {
    let text = serde_json::to_string(&value).unwrap_or_default();
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    result
}

/// Require a string argument, erroring with `invalid_argument` when absent or of
/// the wrong type.
fn require_str(args: &JsonObject, key: &str) -> Result<String, MuninnError> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(MuninnError::InvalidArgument {
            message: format!("argument '{key}' must be a string"),
        }),
        None => Err(MuninnError::InvalidArgument {
            message: format!("missing required argument '{key}'"),
        }),
    }
}

/// Require a string argument whose content is JSON that decodes to an object,
/// erroring with `invalid_argument` when the argument is absent, not a
/// string, not valid JSON, or valid JSON that decodes to something other than
/// an object.
fn require_json_object(args: &JsonObject, key: &str) -> Result<Map<String, Value>, MuninnError> {
    let raw = require_str(args, key)?;
    let value: Value = serde_json::from_str(&raw).map_err(|e| MuninnError::InvalidArgument {
        message: format!("argument '{key}' is not valid JSON: {e}"),
    })?;
    match value {
        Value::Object(map) => Ok(map),
        other => Err(MuninnError::InvalidArgument {
            message: format!(
                "argument '{key}' must decode to a JSON object, got {}",
                match other {
                    Value::Null => "null",
                    Value::Bool(_) => "a boolean",
                    Value::Number(_) => "a number",
                    Value::String(_) => "a string",
                    Value::Array(_) => "an array",
                    Value::Object(_) => unreachable!("matched above"),
                }
            ),
        }),
    }
}

fn opt_str(args: &JsonObject, key: &str) -> Result<Option<String>, MuninnError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(MuninnError::InvalidArgument {
            message: format!("argument '{key}' must be a string"),
        }),
    }
}

fn opt_bool(args: &JsonObject, key: &str) -> Result<Option<bool>, MuninnError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(MuninnError::InvalidArgument {
            message: format!("argument '{key}' must be a boolean"),
        }),
    }
}

/// Parse an optional `modified_after`/`modified_before` argument via
/// [`parse_time_bound`].
fn opt_time_bound(args: &JsonObject, key: &str, tz: Tz) -> Result<Option<SystemTime>, MuninnError> {
    match opt_str(args, key)? {
        Some(raw) => Ok(Some(parse_time_bound(key, &raw, tz)?)),
        None => Ok(None),
    }
}

/// Parse a time bound: an RFC 3339 timestamp, or a bare `YYYY-MM-DD` date
/// resolved to start of day in the configured timezone. Anything else is
/// `invalid_argument`.
fn parse_time_bound(key: &str, raw: &str, tz: Tz) -> Result<SystemTime, MuninnError> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.into());
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let start = date.and_time(NaiveTime::MIN);
        let resolved = match start.and_local_timezone(tz) {
            LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => Some(dt),
            // Midnight falls in a DST gap: the day starts when the clock resumes.
            LocalResult::None => (start + chrono::Duration::hours(1))
                .and_local_timezone(tz)
                .earliest(),
        };
        if let Some(dt) = resolved {
            return Ok(dt.into());
        }
    }
    Err(MuninnError::InvalidArgument {
        message: format!(
            "argument '{key}' must be an RFC 3339 timestamp or a YYYY-MM-DD date, got {raw:?}"
        ),
    })
}

fn opt_u64(args: &JsonObject, key: &str) -> Result<Option<u64>, MuninnError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            n.as_u64()
                .map(Some)
                .ok_or_else(|| MuninnError::InvalidArgument {
                    message: format!("argument '{key}' must be a non-negative integer"),
                })
        }
        Some(_) => Err(MuninnError::InvalidArgument {
            message: format!("argument '{key}' must be an integer"),
        }),
    }
}

/// A requested 1-based line range over a note's agent-facing content.
#[derive(Clone, Copy)]
struct LineRange {
    /// The 1-based line number of the first returned line.
    offset: u64,
    /// The maximum number of lines returned (`None`: all remaining lines).
    limit: Option<u64>,
}

/// Parse an optional positive integer, rejecting `0` with `invalid_argument`
/// (schema-level `minimum` keywords are not enforced server-side for all
/// clients).
fn opt_positive(args: &JsonObject, key: &str) -> Result<Option<u64>, MuninnError> {
    match opt_u64(args, key)? {
        Some(0) => Err(MuninnError::InvalidArgument {
            message: format!("argument '{key}' must be a positive integer"),
        }),
        other => Ok(other),
    }
}

/// Extract the optional `offset`/`limit` line range from `args`. Returns `None`
/// when neither is supplied — the whole-note read, whose response must stay
/// byte-identical to prior behavior.
fn opt_line_range(args: &JsonObject) -> Result<Option<LineRange>, MuninnError> {
    let offset = opt_positive(args, "offset")?;
    let limit = opt_positive(args, "limit")?;
    if offset.is_none() && limit.is_none() {
        return Ok(None);
    }
    Ok(Some(LineRange {
        offset: offset.unwrap_or(1),
        limit,
    }))
}

/// Parse one `read_memory_notes` entry: a bare path string or a
/// `{ path, offset?, limit? }` object. A malformed entry is a call-level
/// `invalid_argument` — per-entry errors are reserved for path resolution and IO.
fn parse_batch_entry(entry: &Value) -> Result<(String, Option<LineRange>), MuninnError> {
    match entry {
        Value::String(path) => Ok((path.clone(), None)),
        Value::Object(fields) => {
            for key in fields.keys() {
                if !matches!(key.as_str(), "path" | "offset" | "limit") {
                    return Err(MuninnError::InvalidArgument {
                        message: format!("unexpected key '{key}' in 'paths' entry"),
                    });
                }
            }
            let Some(Value::String(path)) = fields.get("path") else {
                return Err(MuninnError::InvalidArgument {
                    message: "object entries in 'paths' must carry a string 'path'".to_string(),
                });
            };
            Ok((path.clone(), opt_line_range(fields)?))
        }
        _ => Err(MuninnError::InvalidArgument {
            message:
                "argument 'paths' entries must be strings or { path, offset?, limit? } objects"
                    .to_string(),
        }),
    }
}

/// Parse one `write_memory_notes` entry: a `{ path, content, append? }` object.
/// A malformed entry is a call-level `invalid_argument` — the batch is
/// all-or-nothing, so nothing is validated further once any entry is malformed.
fn parse_batch_write_entry(entry: &Value) -> Result<(String, String, bool), MuninnError> {
    let Value::Object(fields) = entry else {
        return Err(MuninnError::InvalidArgument {
            message: "argument 'notes' entries must be { path, content, append? } objects"
                .to_string(),
        });
    };
    for key in fields.keys() {
        if !matches!(key.as_str(), "path" | "content" | "append") {
            return Err(MuninnError::InvalidArgument {
                message: format!("unexpected key '{key}' in 'notes' entry"),
            });
        }
    }
    let Some(Value::String(path)) = fields.get("path") else {
        return Err(MuninnError::InvalidArgument {
            message: "entries in 'notes' must carry a string 'path'".to_string(),
        });
    };
    let Some(Value::String(content)) = fields.get("content") else {
        return Err(MuninnError::InvalidArgument {
            message: "entries in 'notes' must carry a string 'content'".to_string(),
        });
    };
    let append = match fields.get("append") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(MuninnError::InvalidArgument {
                message: "'append' in a 'notes' entry must be a boolean".to_string(),
            });
        }
    };
    Ok((path.clone(), content.clone(), append))
}

/// Slice `content` to a 1-based line range. Lines are delimited by `\n` with
/// delimiters preserved — `\r\n` content keeps the `\r` inside its line, and a
/// missing final newline still counts as a final line — so concatenating
/// consecutive slices reproduces the content byte-for-byte. Returns the sliced
/// content and the total line count of the full content (`0` for an empty
/// note); an offset past the last line yields empty content.
fn slice_lines(content: &str, range: LineRange) -> (String, u64) {
    let total = content.split_inclusive('\n').count() as u64;
    let lines = content
        .split_inclusive('\n')
        .skip(range.offset as usize - 1);
    let sliced = match range.limit {
        Some(limit) => lines.take(limit as usize).collect(),
        None => lines.collect(),
    };
    (sliced, total)
}

/// Generate the tool-specific field schema fragment via `schemars`, with all
/// subschemas inlined so enums appear directly rather than via `$ref`.
fn fields_schema<T: JsonSchema>() -> JsonObject {
    let mut settings = SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let generator = settings.into_generator();
    let schema = generator.into_root_schema_for::<T>();
    match serde_json::to_value(schema) {
        Ok(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

/// Merge the scheme-derived scope fields (first) with a tool's own field
/// schema into a single object input schema. `required`/`additionalProperties`
/// are filled in uniformly, at every nesting level, by [`normalize_schema`]
/// afterward — not computed here.
fn merge_schema(scheme: &Scheme, fields: JsonObject) -> JsonObject {
    let scope = scheme.to_json_schema();

    let mut properties = Map::new();
    if let Some(Value::Object(sp)) = scope.get("properties") {
        for (k, v) in sp {
            properties.insert(k.clone(), v.clone());
        }
    }
    if let Some(Value::Object(fp)) = fields.get("properties") {
        for (k, v) in fp {
            properties.insert(k.clone(), v.clone());
        }
    }

    let mut out = Map::new();
    out.insert("type".to_string(), json!("object"));
    out.insert("properties".to_string(), Value::Object(properties));
    out
}

/// Recursively close every object subschema (root and nested) by setting
/// `additionalProperties: false` and expanding `required` to every key in
/// that object's `properties` — the shape OpenAI's and Anthropic's
/// `strict: true` tool calling requires. A node with no `properties` key
/// (an intentionally open, arbitrary-shaped object) is left untouched.
/// Also strips the non-standard `format: "uint64"` annotation `schemars`
/// emits on `u64` fields, which no target validator recognizes.
fn normalize_schema_object(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if map.get("format") == Some(&json!("uint64")) {
                map.remove("format");
            }
            // Anthropic's `strict: true` tool use rejects `minimum`/`maximum` on
            // integer fields outright; `multipleOf` is stripped defensively as
            // the same class of numeric-range keyword, though nothing in the
            // fleet emits it today. Range enforcement has always lived in the
            // handlers (`opt_positive`, `MAX_LIMIT`), never in the schema.
            for key in ["minimum", "maximum", "multipleOf"] {
                map.remove(key);
            }
            if let Some(Value::Object(properties)) = map.get("properties") {
                let required: Vec<Value> = properties.keys().map(|k| json!(k)).collect();
                map.insert("required".to_string(), Value::Array(required));
                map.insert("additionalProperties".to_string(), json!(false));
            }
            if let Some(Value::Object(properties)) = map.get_mut("properties") {
                for value in properties.values_mut() {
                    normalize_schema_object(value);
                }
            }
            if let Some(items) = map.get_mut("items") {
                normalize_schema_object(items);
            }
            for key in ["anyOf", "oneOf", "allOf"] {
                if let Some(variants) = map.get_mut(key) {
                    normalize_schema_object(variants);
                }
            }
            if let Some(Value::Object(defs)) = map.get_mut("$defs") {
                for value in defs.values_mut() {
                    normalize_schema_object(value);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                normalize_schema_object(item);
            }
        }
        _ => {}
    }
}

/// [`normalize_schema_object`] over a whole tool input schema.
fn normalize_schema(schema: JsonObject) -> JsonObject {
    let mut value = Value::Object(schema);
    normalize_schema_object(&mut value);
    match value {
        Value::Object(map) => map,
        _ => unreachable!("normalize_schema_object preserves the root's Object variant"),
    }
}

fn tool(name: &'static str, description: &'static str, schema: JsonObject) -> Tool {
    // `Tool` is `#[non_exhaustive]`; use its constructor rather than a struct literal.
    Tool::new(name, description, normalize_schema(schema))
}

/// Assemble the tool list for a given scheme. The `recall_memory_notes` tool is
/// appended only when `recall_enabled`.
fn build_tools(scheme: &Scheme, recall_enabled: bool) -> Vec<Tool> {
    let mut tools = vec![
        tool(
            "list_memory_notes",
            "List visible note paths (`view`: `files` or `dirs`), with `path_prefix`, `glob`, `order`, and pagination.",
            merge_schema(scheme, fields_schema::<ListFields>()),
        ),
        tool(
            "read_memory_note",
            "Read a note by vault-root path. Supports `offset`/`limit` line slicing, `backlinks`, and `include_version` for CAS writes.",
            merge_schema(scheme, fields_schema::<ReadFields>()),
        ),
        tool(
            "read_memory_notes",
            "Read 1 to 20 notes in one call (`paths`: path string or `{ path, offset?, limit? }`). Per-path errors do not fail the call.",
            merge_schema(scheme, fields_schema::<BatchReadFields>()),
        ),
        tool(
            "write_memory_note",
            "Atomically write or append (`append: true`) a note. Supports optional `expected_version` or `expected_absent: true` CAS (required for `AGENTS.md`). In table rows, `|` inside a `[[link]]` is stored as `\\|`, so the note reads back that way.",
            merge_schema(scheme, fields_schema::<WriteFields>()),
        ),
        tool(
            "write_memory_notes",
            "Write 1 to 20 notes in one call, validated all-or-nothing before writes; supports cross-links within the batch. If a write fails, `results` lists the entries already saved. In table rows, `|` inside a `[[link]]` is stored as `\\|`. Cannot target `AGENTS.md`.",
            merge_schema(scheme, fields_schema::<BatchWriteFields>()),
        ),
        tool(
            "edit_memory_note",
            "Atomically replace the unique occurrence of `search_string` in a note. Supports optional `expected_version` CAS (required for `AGENTS.md`). Copy `search_string` from what a read returns: in table rows, `|` inside a `[[link]]` is stored as `\\|`.",
            merge_schema(scheme, fields_schema::<EditFields>()),
        ),
        tool(
            "delete_memory_note",
            "Delete one note and prune empty parent directories. Core root files cannot be deleted.",
            merge_schema(scheme, fields_schema::<PathFields>()),
        ),
        tool(
            "rename_memory_note",
            "Move one note to `new_path` and rewrite all visible incoming links. Core root files cannot be moved.",
            merge_schema(scheme, fields_schema::<RenameFields>()),
        ),
        tool(
            "read_note_properties",
            "Read a note's YAML frontmatter as `{ properties }` (empty object if absent).",
            merge_schema(scheme, fields_schema::<PropertiesReadFields>()),
        ),
        tool(
            "update_note_properties",
            "Merge a JSON object string (`properties_json`) into frontmatter; `null` deletes a key and the body stays untouched. Supports optional `expected_version` (required for `AGENTS.md`).",
            merge_schema(scheme, fields_schema::<PropertiesUpdateFields>()),
        ),
        tool(
            "load_session_context",
            "Render the full session context (`{ rendered, missing }`). Set `include_layout: true` to append vault layout rules.",
            merge_schema(scheme, fields_schema::<LoadSessionContextFields>()),
        ),
        tool(
            "append_diary_entry",
            "Append a timestamped entry to today's `diary/<YYYY-MM-DD>.md` using the server timezone.",
            merge_schema(scheme, fields_schema::<DiaryFields>()),
        ),
    ];
    if recall_enabled {
        tools.push(tool(
            "recall_memory_notes",
            "Search notes by `query`, `regex`, `filters` (required; pass `[]` for none), or `modified_after`/`modified_before`. Returns ranked `{ path, score, snippets, modified_at }`.",
            merge_schema(scheme, fields_schema::<RecallFields>()),
        ));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The instant named by an RFC 3339 string, for comparison.
    fn st(rfc3339: &str) -> SystemTime {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .into()
    }

    #[test]
    fn time_bound_parses_rfc3339_with_any_offset() {
        let offset = parse_time_bound("modified_after", "2026-06-10T12:30:00+02:00", Tz::UTC);
        assert_eq!(offset.unwrap(), st("2026-06-10T10:30:00Z"));
        let zulu = parse_time_bound("modified_after", "2026-06-10T10:30:00Z", Tz::UTC);
        assert_eq!(zulu.unwrap(), st("2026-06-10T10:30:00Z"));
    }

    #[test]
    fn time_bound_resolves_bare_date_in_configured_timezone() {
        let taipei = parse_time_bound("modified_after", "2026-06-10", Tz::Asia__Taipei);
        assert_eq!(taipei.unwrap(), st("2026-06-09T16:00:00Z"));
        let utc = parse_time_bound("modified_after", "2026-06-10", Tz::UTC);
        assert_eq!(utc.unwrap(), st("2026-06-10T00:00:00Z"));
    }

    #[test]
    fn time_bound_rejects_anything_else() {
        for raw in ["last tuesday", "2026-06", "2026-06-10T12:00:00", ""] {
            let err = parse_time_bound("modified_after", raw, Tz::UTC).unwrap_err();
            assert_eq!(
                err.code(),
                crate::error::ErrorCode::InvalidArgument,
                "input {raw:?}"
            );
        }
    }

    /// Shorthand for a `LineRange` with both bounds.
    fn range(offset: u64, limit: Option<u64>) -> LineRange {
        LineRange { offset, limit }
    }

    #[test]
    fn slice_lines_returns_mid_file_range_with_delimiters() {
        let content = "a\nb\nc\nd\n";
        assert_eq!(
            slice_lines(content, range(2, Some(2))),
            ("b\nc\n".into(), 4)
        );
    }

    #[test]
    fn slice_lines_offset_alone_reads_to_the_end() {
        assert_eq!(
            slice_lines("a\nb\nc\n", range(2, None)),
            ("b\nc\n".into(), 3)
        );
    }

    #[test]
    fn slice_lines_empty_note_has_zero_lines() {
        assert_eq!(slice_lines("", range(1, None)), (String::new(), 0));
    }

    #[test]
    fn slice_lines_missing_final_newline_counts_as_a_line() {
        let content = "a\nb";
        assert_eq!(slice_lines(content, range(2, Some(1))), ("b".into(), 2));
        // Concatenating consecutive slices reproduces the content byte-for-byte.
        let (first, _) = slice_lines(content, range(1, Some(1)));
        let (second, _) = slice_lines(content, range(2, Some(1)));
        assert_eq!(format!("{first}{second}"), content);
    }

    #[test]
    fn slice_lines_keeps_crlf_inside_the_line() {
        let content = "a\r\nb\r\nc";
        assert_eq!(slice_lines(content, range(1, Some(1))), ("a\r\n".into(), 3));
        assert_eq!(slice_lines(content, range(3, None)), ("c".into(), 3));
    }

    #[test]
    fn slice_lines_offset_past_eof_is_empty() {
        assert_eq!(slice_lines("a\nb\n", range(5, None)), (String::new(), 2));
    }

    /// Recursively collect every `enum` array found anywhere in a schema
    /// fragment, mirroring the recursion shape of [`normalize_schema_object`].
    fn collect_enums<'a>(schema: &'a Value, out: &mut Vec<&'a Vec<Value>>) {
        let Value::Object(map) = schema else {
            if let Value::Array(items) = schema {
                for item in items {
                    collect_enums(item, out);
                }
            }
            return;
        };
        if let Some(Value::Array(values)) = map.get("enum") {
            out.push(values);
        }
        if let Some(Value::Object(properties)) = map.get("properties") {
            for value in properties.values() {
                collect_enums(value, out);
            }
        }
        if let Some(items) = map.get("items") {
            collect_enums(items, out);
        }
        for key in ["anyOf", "oneOf", "allOf"] {
            if let Some(variants) = map.get(key) {
                collect_enums(variants, out);
            }
        }
        if let Some(Value::Object(defs)) = map.get("$defs") {
            for value in defs.values() {
                collect_enums(value, out);
            }
        }
    }

    /// No tool's schema may contain a literal `null` inside an `enum` array,
    /// at any nesting level — this is the confirmed cause of the
    /// `evolve_core_persona` breakage against a real MCP host (a schema
    /// enum-conversion utility stringifies `null` into the literal string
    /// `"null"`, injecting a bogus enum value). Every optional enum-typed
    /// field must express "no value" some other way (see `EvolveFields.which`,
    /// which is `Option<String>`, not `Option<Which>`, specifically to avoid
    /// this).
    #[test]
    fn no_tool_schema_enum_contains_null() {
        let scheme = Scheme::parse("<team>.<agent>.<env>.<user>").unwrap();
        for tool in build_tools(&scheme, true) {
            let schema = Value::Object((*tool.input_schema).clone());
            let mut enums = Vec::new();
            collect_enums(&schema, &mut enums);
            for values in enums {
                assert!(
                    !values.contains(&Value::Null),
                    "tool {:?} has a null entry in an enum: {values:?}",
                    tool.name
                );
            }
        }
    }

    /// `true` if `key` appears anywhere in `schema`, at any nesting level,
    /// mirroring the recursion shape of [`normalize_schema_object`].
    fn contains_key_anywhere(schema: &Value, key: &str) -> bool {
        match schema {
            Value::Object(map) => {
                if map.contains_key(key) {
                    return true;
                }
                if let Some(Value::Object(properties)) = map.get("properties")
                    && properties.values().any(|v| contains_key_anywhere(v, key))
                {
                    return true;
                }
                if let Some(items) = map.get("items")
                    && contains_key_anywhere(items, key)
                {
                    return true;
                }
                for combinator in ["anyOf", "oneOf", "allOf"] {
                    if let Some(variants) = map.get(combinator)
                        && contains_key_anywhere(variants, key)
                    {
                        return true;
                    }
                }
                if let Some(Value::Object(defs)) = map.get("$defs")
                    && defs.values().any(|v| contains_key_anywhere(v, key))
                {
                    return true;
                }
                false
            }
            Value::Array(items) => items.iter().any(|item| contains_key_anywhere(item, key)),
            _ => false,
        }
    }

    /// No tool's schema may declare `minimum`, `maximum`, or `multipleOf` on
    /// any numeric field, at any nesting level — Anthropic's `strict: true`
    /// tool use rejects `minimum` on integer fields outright (confirmed
    /// against the live API), and range enforcement has always lived in the
    /// handlers, not the schema, so dropping these keywords loses no
    /// validation.
    #[test]
    fn no_tool_schema_has_numeric_range_constraints() {
        let scheme = Scheme::parse("<team>.<agent>.<env>.<user>").unwrap();
        for tool in build_tools(&scheme, true) {
            let schema = Value::Object((*tool.input_schema).clone());
            for key in ["minimum", "maximum", "multipleOf"] {
                assert!(
                    !contains_key_anywhere(&schema, key),
                    "tool {:?} has a {key:?} keyword somewhere in its schema",
                    tool.name
                );
            }
        }
    }

    /// A Vault-like toolbox over the files under `root`: no recall, one channel, zero freshness.
    fn vault_toolbox(root: &std::path::Path) -> (Toolbox, tempfile::TempDir) {
        toolbox(root, crate::config::RecallBackendKind::Off)
    }

    fn toolbox(
        root: &std::path::Path,
        backend: crate::config::RecallBackendKind,
    ) -> (Toolbox, tempfile::TempDir) {
        let agents = camino::Utf8PathBuf::from("Agents");
        let scheme = Scheme::parse("<agent>").unwrap();
        let everyone = r#"[{"agent":"*"}]"#;
        let channels = crate::channels::ChannelSet::parse(
            &format!(
                r#"{{"channels":[{{"path":"Agents/projects","read":{everyone},"write":{everyone}}}]}}"#
            ),
            &scheme,
            &agents,
        )
        .unwrap();
        let resolver = crate::path::PathResolver::new(root.to_path_buf(), agents, scheme)
            .with_channels(channels);
        let locks = tempfile::tempdir().unwrap();
        let storage = Storage::new(
            resolver,
            true,
            false,
            &[],
            Arc::new(crate::write_locks::WriteLocks::new(locks.path(), 4).unwrap()),
        );
        // Vault reconciles on every backlink query.
        let config = crate::config::RecallConfig {
            backend,
            watch_debounce: std::time::Duration::ZERO,
            regex_scan_byte_cap: usize::MAX,
            max_resident_scopes: 16,
            freshness: std::time::Duration::ZERO,
            index_dir: None,
        };
        let shared = Arc::new(storage.clone());
        let recall = RecallEngine::new(shared.clone(), config.clone()).map(Arc::new);
        if let Some(engine) = &recall {
            engine.warm();
        }
        let backlinks = Arc::new(BacklinkEngine::new(
            shared,
            Policy::Namespaced.list_visible_regions(false),
            &config,
        ));
        let none = PathBuf::new();
        let toolbox = Toolbox::new(
            storage,
            Policy::Namespaced,
            Tz::UTC,
            TemplatePaths {
                session_context: none.clone(),
                session_bootstrap: none.clone(),
                memory_layout: none.clone(),
                memory_conventions: none,
            },
            recall,
            backlinks,
        );
        (toolbox, locks)
    }

    /// Catalog scans per tool call when `n` notes link some `INDEX` note, `n` times each.
    fn catalog_scans(
        n: usize,
        backend: crate::config::RecallBackendKind,
    ) -> Vec<(&'static str, usize)> {
        let tmp = assert_fs::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let put = |path: String, body: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let mut links = "[[INDEX.0000000000000000]]\n".to_string();
        put("Agents/@bot/hub/INDEX.0000000000000000.md".into(), "hub");
        for i in 0..n {
            links += &format!("[[n{i}.{i:016}]]\n", i = i + 1);
        }
        links += "[[Agents/@/notes/later]]\n";
        for i in 1..=n {
            put(format!("Agents/@bot/notes/n{i}.{i:016}.md"), &links);
        }
        let (toolbox, _locks) = toolbox(&root, backend);
        let call = |label, tool: &str, mut args: Value| {
            args["agent"] = "bot".into();
            let before = crate::notes::SCANS.get();
            let result = toolbox
                .call(tool, args.as_object().unwrap(), &Grant::AllScopes)
                .unwrap();
            assert!(result.is_ok(), "{label}: {result:?}");
            (label, crate::notes::SCANS.get() - before)
        };
        let hub = json!({"path": "Agents/@/hub/INDEX.md", "backlinks": true});
        let index = "Agents/projects/a/INDEX.md";
        let mut scans = vec![
            call("query", "read_memory_note", hub.clone()),
            call(
                "create",
                "write_memory_note",
                json!({"path": index, "content": "new"}),
            ),
            call(
                "edit",
                "edit_memory_note",
                json!({"path": "Agents/@/notes/n1.md", "search_string": "[[Agents/@/hub/INDEX]]",
                       "replace_string": "edited [[Agents/@/hub/INDEX]]"}),
            ),
            call(
                "properties",
                "update_note_properties",
                json!({"path": "Agents/@/notes/n2.md", "properties_json": "{\"a\":1}"}),
            ),
            call(
                "rename",
                "rename_memory_note",
                json!({"path": index, "new_path": "Agents/projects/b/INDEX.md"}),
            ),
            call(
                "delete",
                "delete_memory_note",
                json!({"path": "Agents/projects/b/INDEX.md"}),
            ),
        ];
        put(
            "Agents/projects/c/INDEX.zzzzzzzzzzzzzzzz.md".into(),
            "synced",
        );
        scans.push(call("query after a sync", "read_memory_note", hub));
        scans.push(call(
            "rename with referrers",
            "rename_memory_note",
            json!({"path": "Agents/@/notes/n1.md", "new_path": "Agents/@/notes/m1.md"}),
        ));
        scans.push(call(
            "create a note others already link",
            "write_memory_note",
            json!({"path": "Agents/@/notes/later.md", "content": "new"}),
        ));
        let bound = std::fs::read_to_string(root.join("Agents/@bot/notes/n2.0000000000000002.md"));
        let bound = bound.unwrap();
        assert!(bound.contains("m1.0000000000000001") && !bound.contains("notes/later]]"));
        scans
    }

    /// Creating one `INDEX.md` once scanned for every link of every note linking any `INDEX`.
    #[test]
    fn catalog_scans_do_not_grow_with_the_links_to_a_name() {
        use crate::config::RecallBackendKind::{Off, Simple};
        for backend in [Off, Simple] {
            assert_eq!(catalog_scans(2, backend), catalog_scans(12, backend));
        }
    }

    const RENAMED: &str = "Agents/@bot/notes/n1.0000000000000001.md";

    fn put(root: &std::path::Path, path: &str, body: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn call(toolbox: &Toolbox, tool: &str, mut args: Value) -> Result<Value, MuninnError> {
        args["agent"] = "bot".into();
        toolbox
            .call(tool, args.as_object().unwrap(), &Grant::AllScopes)
            .unwrap()
            .map(|r| r.structured_content.unwrap())
    }

    /// `n1` links itself; `n2` and `n3` link `n1`.
    fn linked_notes(root: &std::path::Path) {
        put(root, RENAMED, "body [[n1.0000000000000001]]");
        for i in 2..=3 {
            let path = format!("Agents/@bot/notes/n{i}.{i:016}.md");
            put(root, &path, "see [[n1.0000000000000001|it]]");
        }
    }

    fn files_with_id(root: &std::path::Path, id: &str) -> Vec<String> {
        ignore::WalkBuilder::new(root)
            .standard_filters(false)
            .build()
            .flatten()
            .map(|e| e.file_name().to_str().unwrap().to_string())
            .filter(|name| name.contains(id))
            .collect()
    }

    #[test]
    fn a_rename_killed_at_any_step_leaves_one_usable_note() {
        for new_path in ["Agents/@/moved/m1.md", "Agents/projects/m1.md"] {
            for step in 0.. {
                let tmp = assert_fs::TempDir::new().unwrap();
                let root = tmp.path().canonicalize().unwrap();
                linked_notes(&root);
                let args = json!({"path": "Agents/@/notes/n1.md", "new_path": new_path});
                crate::storage::STEPS_LEFT.set(Some(step));
                let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    call(&vault_toolbox(&root).0, "rename_memory_note", args).unwrap()
                }))
                .is_ok();
                crate::storage::STEPS_LEFT.set(None);

                let (restarted, _locks) = vault_toolbox(&root);
                let read = |path| call(&restarted, "read_memory_note", json!({"path": path}));
                let label = format!("{new_path}, killed at step {step}");
                let files = files_with_id(&root, "0000000000000001");
                assert_eq!(files.len(), 1, "{label}: {files:?}");
                let (found, missing) = if files[0].starts_with("n1.") {
                    ("Agents/@/notes/n1.md", new_path)
                } else {
                    (new_path, "Agents/@/notes/n1.md")
                };
                let clean = found.strip_suffix(".md").unwrap();
                let content =
                    read(found).unwrap_or_else(|e| panic!("{label}: {e}"))["content"].clone();
                let content = content.as_str().unwrap();
                assert!(
                    content.starts_with(&format!("body [[{clean}")),
                    "{label}: {content}"
                );
                assert_eq!(
                    read(missing).unwrap_err().code().as_str(),
                    "not_found",
                    "{label}"
                );
                for referrer in ["Agents/@/notes/n2.md", "Agents/@/notes/n3.md"] {
                    let content =
                        read(referrer).unwrap_or_else(|e| panic!("{label}: {e}"))["content"]
                            .clone();
                    assert_eq!(content, format!("see [[{clean}|it]]"), "{label}");
                }
                if finished {
                    assert_eq!(found, new_path);
                    break;
                }
            }
        }
    }

    /// The files a rename before v1.10.4 left when it was killed after the destination and `n2`.
    fn half_renamed(root: &std::path::Path) -> (Toolbox, tempfile::TempDir) {
        linked_notes(root);
        let n3 = root.join("Agents/@bot/notes/n3.0000000000000003.md");
        let (source, referrer) = (
            std::fs::read_to_string(root.join(RENAMED)).unwrap(),
            std::fs::read_to_string(&n3).unwrap(),
        );
        let (toolbox, locks) = vault_toolbox(root);
        call(&toolbox, "rename_memory_note", half_renamed_args()).unwrap();
        put(root, RENAMED, &source);
        std::fs::write(n3, referrer).unwrap();
        let read = call(
            &toolbox,
            "read_memory_note",
            json!({"path": "Agents/@/moved/m1.md"}),
        );
        assert_eq!(read.unwrap_err().code().as_str(), "duplicate_note_id");
        (toolbox, locks)
    }

    fn half_renamed_args() -> Value {
        json!({"path": "Agents/@/notes/n1.md", "new_path": "Agents/@/moved/m1.md"})
    }

    #[test]
    fn retrying_a_rename_finishes_one_that_left_two_copies() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (toolbox, _locks) = half_renamed(&root);
        call(&toolbox, "rename_memory_note", half_renamed_args()).unwrap();
        assert_eq!(
            files_with_id(&root, "0000000000000001"),
            ["m1.0000000000000001.md"]
        );
        let moved = call(
            &toolbox,
            "read_memory_note",
            json!({"path": "Agents/@/moved/m1.md"}),
        );
        assert_eq!(moved.unwrap()["content"], "body [[Agents/@/moved/m1|m1]]");
        for i in 2..=3 {
            let path = root.join(format!("Agents/@bot/notes/n{i}.{i:016}.md"));
            let stored = std::fs::read_to_string(path).unwrap();
            assert!(stored.contains("m1.0000000000000001"), "{stored}");
        }
    }

    #[test]
    fn retrying_a_rename_keeps_both_copies_when_they_differ() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (toolbox, _locks) = half_renamed(&root);
        let copy = root.join("Agents/@bot/moved/m1.0000000000000001.md");
        let edited = std::fs::read_to_string(&copy).unwrap() + "edited in Obsidian";
        std::fs::write(&copy, &edited).unwrap();
        let source = std::fs::read_to_string(root.join(RENAMED)).unwrap();
        let retry = call(&toolbox, "rename_memory_note", half_renamed_args());
        assert_eq!(retry.unwrap_err().code().as_str(), "duplicate_note_id");
        assert_eq!(std::fs::read_to_string(copy).unwrap(), edited);
        assert_eq!(std::fs::read_to_string(root.join(RENAMED)).unwrap(), source);
    }

    #[test]
    fn a_batch_with_an_unusable_entry_changes_nothing() {
        // `held` is damaged, and `new` links a note that lives in another agent's folder.
        let append = json!({"path": "Agents/@/notes/held.md", "content": "more", "append": true});
        let link = json!({"path": "Agents/@/notes/new.md", "content": "[[x.cccccccccccccccc]]"});
        for unusable in [append, link] {
            let tmp = assert_fs::TempDir::new().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            put(&root, "Agents/@bot/notes/log.aaaaaaaaaaaaaaaa.md", "start");
            let held = root.join("Agents/@bot/notes/held.bbbbbbbbbbbbbbbb.md");
            std::fs::write(held, b"\xff").unwrap();
            put(
                &root,
                "Agents/@other/x.cccccccccccccccc.md",
                "moved here in Obsidian",
            );
            let first = json!({"path": "Agents/@/notes/log.md", "content": "ONCE", "append": true});
            let batch = json!({"notes": [first, unusable]});
            let (toolbox, _locks) = vault_toolbox(&root);
            assert!(call(&toolbox, "write_memory_notes", batch).is_err());
            let log = root.join("Agents/@bot/notes/log.aaaaaaaaaaaaaaaa.md");
            assert_eq!(std::fs::read_to_string(log).unwrap(), "start");
        }
    }

    #[test]
    fn a_failed_scan_keeps_the_previous_indexes() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        linked_notes(&root);
        let (toolbox, _locks) = toolbox(&root, crate::config::RecallBackendKind::Simple);
        let found = || {
            let backlinks = toolbox.backlinks.backlinks("bot", "Agents/@/notes/n1");
            let query = crate::recall::RecallQuery {
                text: Some("see".into()),
                regex: None,
                filters: Vec::new(),
                path_prefix: None,
                limit: 10,
                offset: 0,
                modified_after: None,
                modified_before: None,
            };
            let hits = toolbox.recall.as_ref().unwrap();
            let hits = hits
                .recall("bot", &[Region::InsideAgentsFolder], &query)
                .unwrap();
            (backlinks.len(), hits.hits.len())
        };
        let before = found();
        assert_eq!(before, (3, 2));
        crate::notes::FAIL_SCANS.set(true);
        let during = found();
        crate::notes::FAIL_SCANS.set(false);
        assert_eq!(during, before);
        put(
            &root,
            "Agents/@bot/notes/n4.0000000000000004.md",
            "see [[n1.0000000000000001]]",
        );
        assert_eq!(found(), (4, 3), "the next query must scan again");
    }

    #[test]
    fn a_running_rename_is_visible_to_the_health_check() {
        let tmp = assert_fs::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        linked_notes(&root);
        let (toolbox, dir) = vault_toolbox(&root);
        // Another process holds every stripe, so the rename has to wait halfway.
        let other = crate::write_locks::WriteLocks::new(dir.path(), 4).unwrap();
        let names: Vec<_> = (0..64).map(|i| i.to_string()).collect();
        let held = other.acquire(names.iter().map(String::as_str)).unwrap();
        std::thread::scope(|s| {
            let rename = s.spawn(|| call(&toolbox, "rename_memory_note", half_renamed_args()));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !toolbox.storage.locks().renaming() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            drop(held);
            rename.join().unwrap().unwrap();
        });
        assert!(!toolbox.storage.locks().renaming());
    }
}
