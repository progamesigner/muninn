//! In-process tool-handler tests covering every scenario in
//! `specs/memory-tools/spec.md` (task 8.12).
//!
//! The tests drive [`Toolbox`] directly — the same code path the MCP `call_tool`
//! handler uses — so each scenario exercises scope extraction, path resolution,
//! policy gating, visibility filtering, and storage end to end.

mod common;
use std::sync::Arc;
use std::time::Duration;

use assert_fs::TempDir;
use camino::Utf8PathBuf;
use chrono_tz::Tz;
use muninn::MuninnError;
use muninn::backlink::BacklinkEngine;
use muninn::config::{Grant, RecallBackendKind, RecallConfig};
use muninn::path::PathResolver;
use muninn::policy::Policy;
use muninn::recall::RecallEngine;
use muninn::scheme::Scheme;
use muninn::storage::Storage;
use muninn::tools::{TemplatePaths, Toolbox};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

/// A backlink engine over the same vault, with a configurable freshness.
/// Freshness zero makes every backlink query reconcile by stat-diff, matching
/// the pre-index always-scan behavior for externally-written fixtures.
fn backlink_engine(
    tmp: &TempDir,
    agents: &str,
    scheme: &str,
    policy: Policy,
    freshness: Duration,
) -> Arc<BacklinkEngine> {
    let resolver = PathResolver::new(
        tmp.path().canonicalize().unwrap(),
        Utf8PathBuf::from(agents),
        Scheme::parse(scheme).unwrap(),
    );
    let regions = policy.list_visible_regions(Scheme::parse(scheme).unwrap().is_empty());
    let config = RecallConfig {
        backend: RecallBackendKind::Simple,
        watch_debounce: Duration::ZERO,
        regex_scan_byte_cap: usize::MAX,
        max_resident_scopes: 256,
        freshness,
        index_dir: None,
    };
    Arc::new(BacklinkEngine::new(
        Arc::new({
            let locks = std::sync::Arc::new(
                muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        }),
        regions,
        &config,
    ))
}

/// A toolbox with the `simple` recall backend enabled over the same vault.
fn recall_toolbox(tmp: &TempDir) -> Toolbox {
    recall_toolbox_tz(tmp, Tz::UTC)
}

/// A recall toolbox with a configurable timezone (interprets date-only time bounds).
fn recall_toolbox_tz(tmp: &TempDir, timezone: Tz) -> Toolbox {
    let mk = || {
        PathResolver::new(
            tmp.path().canonicalize().unwrap(),
            Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>.<user>").unwrap(),
        )
    };
    let storage = {
        let resolver = mk();
        let locks = std::sync::Arc::new(
            muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
        );
        Storage::new(resolver, true, false, &[], locks)
    };
    let config = RecallConfig {
        backend: RecallBackendKind::Simple,
        watch_debounce: Duration::ZERO,
        regex_scan_byte_cap: usize::MAX,
        max_resident_scopes: 256,
        freshness: Duration::ZERO,
        index_dir: None,
    };
    let recall = RecallEngine::new(
        Arc::new({
            let resolver = mk();
            let locks = std::sync::Arc::new(
                muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        }),
        config,
    )
    .map(Arc::new);
    Toolbox::new(
        storage,
        Policy::Namespaced,
        timezone,
        TemplatePaths {
            session_context: tmp.path().join("AGENT_SESSION_CONTEXT.md"),
            session_bootstrap: tmp.path().join("AGENT_SESSION_BOOTSTRAP.md"),
            memory_layout: tmp.path().join("AGENT_MEMORY_LAYOUT.md"),
            memory_conventions: tmp.path().join("AGENT_MEMORY_CONVENTIONS.md"),
        },
        recall,
        backlink_engine(
            tmp,
            "Agents",
            "<agent>.<user>",
            Policy::Namespaced,
            Duration::ZERO,
        ),
    )
}

/// A recall toolbox whose index never goes stale on its own (hour-long
/// freshness and debounce, no watcher started): after the first build, only the
/// server's own `recall_on_write` notifications can update it.
fn frozen_recall_toolbox(tmp: &TempDir) -> Toolbox {
    frozen_toolbox(tmp, RecallBackendKind::Simple)
}

/// [`frozen_recall_toolbox`] with a configurable backend.
fn frozen_toolbox(tmp: &TempDir, backend: RecallBackendKind) -> Toolbox {
    frozen_toolbox_policy(tmp, backend, Policy::Namespaced)
}

/// [`frozen_recall_toolbox`] with a configurable backend and write policy.
fn frozen_toolbox_policy(tmp: &TempDir, backend: RecallBackendKind, policy: Policy) -> Toolbox {
    let mk = || {
        PathResolver::new(
            tmp.path().canonicalize().unwrap(),
            Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>.<user>").unwrap(),
        )
    };
    let storage = {
        let resolver = mk();
        let locks = std::sync::Arc::new(
            muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
        );
        Storage::new(resolver, true, false, &[], locks)
    };
    let config = RecallConfig {
        backend,
        watch_debounce: Duration::from_secs(3600),
        regex_scan_byte_cap: usize::MAX,
        max_resident_scopes: 256,
        freshness: Duration::from_secs(3600),
        index_dir: None,
    };
    let recall = RecallEngine::new(
        Arc::new({
            let resolver = mk();
            let locks = std::sync::Arc::new(
                muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        }),
        config,
    )
    .map(Arc::new);
    Toolbox::new(
        storage,
        policy,
        Tz::UTC,
        TemplatePaths {
            session_context: tmp.path().join("AGENT_SESSION_CONTEXT.md"),
            session_bootstrap: tmp.path().join("AGENT_SESSION_BOOTSTRAP.md"),
            memory_layout: tmp.path().join("AGENT_MEMORY_LAYOUT.md"),
            memory_conventions: tmp.path().join("AGENT_MEMORY_CONVENTIONS.md"),
        },
        recall,
        backlink_engine(tmp, "Agents", "<agent>.<user>", policy, Duration::ZERO),
    )
}

fn toolbox(tmp: &TempDir, agents: &str, scheme: &str, policy: Policy) -> Toolbox {
    toolbox_prune(tmp, agents, scheme, policy, true)
}

/// [`toolbox`] with empty-folder cleanup set explicitly.
fn toolbox_prune(
    tmp: &TempDir,
    agents: &str,
    scheme: &str,
    policy: Policy,
    prune: bool,
) -> Toolbox {
    let resolver = PathResolver::new(
        tmp.path().canonicalize().unwrap(),
        Utf8PathBuf::from(agents),
        Scheme::parse(scheme).unwrap(),
    );
    let storage = {
        let locks = std::sync::Arc::new(
            muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
        );
        Storage::new(resolver, true, false, &[], locks)
    }
    .with_prune_empty_dirs(prune);
    Toolbox::new(
        storage,
        policy,
        Tz::UTC,
        TemplatePaths {
            session_context: tmp.path().join("AGENT_SESSION_CONTEXT.md"),
            session_bootstrap: tmp.path().join("AGENT_SESSION_BOOTSTRAP.md"),
            memory_layout: tmp.path().join("AGENT_MEMORY_LAYOUT.md"),
            memory_conventions: tmp.path().join("AGENT_MEMORY_CONVENTIONS.md"),
        },
        None,
        backlink_engine(tmp, agents, scheme, policy, Duration::ZERO),
    )
}

/// Default toolbox: `Agents` folder, `<agent>.<user>` scheme, namespaced.
fn default_tb(tmp: &TempDir) -> Toolbox {
    toolbox(tmp, "Agents", "<agent>.<user>", Policy::Namespaced)
}

fn call(tb: &Toolbox, name: &str, args: Value) -> Result<CallToolResult, MuninnError> {
    let obj = args.as_object().expect("args must be an object").clone();
    tb.call(name, &obj, &Grant::AllScopes)
        .expect("tool name must be known")
}

/// Assert the call failed with the given error code.
fn assert_code(res: Result<CallToolResult, MuninnError>, code: &str) {
    match res {
        Err(e) => assert_eq!(e.code().as_str(), code, "unexpected error variant: {e}"),
        Ok(r) => panic!(
            "expected error {code}, got success: {:?}",
            r.structured_content
        ),
    }
}

fn structured(res: Result<CallToolResult, MuninnError>) -> Value {
    res.expect("expected success")
        .structured_content
        .expect("structured content")
}

fn write_outside(tmp: &TempDir, rel: &str, content: &str) {
    let path = tmp.path().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

// --- list_memory_notes ---

#[test]
fn list_includes_own_scope_and_outside_under_namespaced() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/notes.md","content":"x"}),
    )
    .unwrap();
    write_outside(&tmp, "Actions/release.md", "shared");

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(items.contains(&"Agents/@/topics/notes.md"));
    assert!(items.contains(&"Actions/release.md"));
}

#[test]
fn list_path_prefix_filters_inside_agents_folder() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/other/go.md","content":"x"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","path_prefix":"topics"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items, vec!["Agents/@/topics/rust.md"]);
}

#[test]
fn path_prefix_also_accepts_the_vault_root_form() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_recall_toolbox(&tmp);
    for path in ["Agents/@/topics/rust.md", "Agents/@/other/go.md"] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":"needle"}),
        )
        .unwrap();
    }

    for prefix in ["topics", "topics/", "Agents/@/topics", "Agents/@/topics/"] {
        let body = structured(call(
            &tb,
            "list_memory_notes",
            json!({"agent":"jarvis","user":"tony","path_prefix":prefix}),
        ));
        assert_eq!(
            body["items"],
            json!(["Agents/@/topics/rust.md"]),
            "list prefix {prefix:?}"
        );

        let body = structured(call(
            &tb,
            "recall_memory_notes",
            json!({"agent":"jarvis","user":"tony","query":"needle","path_prefix":prefix}),
        ));
        let paths: Vec<&str> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec!["Agents/@/topics/rust.md"],
            "recall prefix {prefix:?}"
        );
    }
}

#[test]
fn list_glob_filters_by_virtual_path() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/diary/2026-06-10.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","glob":"Agents/@/diary/2026-*"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items, vec!["Agents/@/diary/2026-06-10.md"]);
}

#[test]
fn list_glob_composes_with_path_prefix() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/notes.skip.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/other/go.md","content":"x"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","path_prefix":"topics","glob":"**/rust.md"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items, vec!["Agents/@/topics/rust.md"]);
}

#[test]
fn list_invalid_glob_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "list_memory_notes",
            json!({"agent":"jarvis","user":"tony","glob":"Agents/@/[unterminated"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn list_glob_preserves_ordering_and_pagination() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for name in ["c", "a", "b"] {
        call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/topics/{name}.md"),"content":"x"})).unwrap();
    }
    // A non-matching note that the glob must exclude from every page.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/skip.skip.md","content":"x"}),
    )
    .unwrap();

    let page1 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","glob":"Agents/@/topics/?.md","limit":2}),
    ));
    let items1: Vec<&str> = page1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items1, vec!["Agents/@/topics/a.md", "Agents/@/topics/b.md"]);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("cursor on first page")
        .to_string();

    let page2 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","glob":"Agents/@/topics/?.md","limit":2,"cursor":cursor}),
    ));
    let items2: Vec<&str> = page2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items2, vec!["Agents/@/topics/c.md"]);
    assert!(page2["next_cursor"].is_null());
}

#[test]
fn list_default_order_is_ascending() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for name in ["c", "a", "b"] {
        call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/topics/{name}.md"),"content":"x"})).unwrap();
    }
    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        items,
        vec![
            "Agents/@/topics/a.md",
            "Agents/@/topics/b.md",
            "Agents/@/topics/c.md"
        ]
    );
}

#[test]
fn list_name_desc_returns_descending_order() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for name in ["2026-01-01", "2026-06-10"] {
        call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/diary/{name}.md"),"content":"x"})).unwrap();
    }
    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","order":"name_desc"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        items,
        vec![
            "Agents/@/diary/2026-06-10.md",
            "Agents/@/diary/2026-01-01.md"
        ]
    );
}

#[test]
fn list_invalid_order_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "list_memory_notes",
            json!({"agent":"jarvis","user":"tony","order":"recency_desc"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn list_name_desc_orders_before_pagination() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for name in ["a", "b", "c"] {
        call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/topics/{name}.md"),"content":"x"})).unwrap();
    }
    let page1 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","order":"name_desc","limit":2}),
    ));
    let items1: Vec<&str> = page1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items1, vec!["Agents/@/topics/c.md", "Agents/@/topics/b.md"]);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("cursor on first page")
        .to_string();

    let page2 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","order":"name_desc","limit":2,"cursor":cursor}),
    ));
    let items2: Vec<&str> = page2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items2, vec!["Agents/@/topics/a.md"]);
    assert!(page2["next_cursor"].is_null());
}

#[test]
fn list_default_view_returns_files() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items, vec!["Agents/@/topics/rust.md"]);
}

#[test]
fn list_dirs_view_returns_distinct_directories() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for path in [
        "Agents/@/diary/2026-06-10.md",
        "Agents/@/topics/rust.md",
        "Agents/@/topics/python.md",
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":"x"}),
        )
        .unwrap();
    }

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","view":"dirs"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        items,
        vec!["Agents", "Agents/@", "Agents/@/diary", "Agents/@/topics"]
    );
}

#[test]
fn list_dirs_view_honors_path_prefix() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for path in [
        "Agents/@/topics/sub/rust.md",
        "Agents/@/topics/python.md",
        "Agents/@/diary/2026-06-10.md",
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":"x"}),
        )
        .unwrap();
    }

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","view":"dirs","path_prefix":"topics"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        items,
        vec![
            "Agents",
            "Agents/@",
            "Agents/@/topics",
            "Agents/@/topics/sub"
        ]
    );
}

#[test]
fn list_invalid_view_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "list_memory_notes",
            json!({"agent":"jarvis","user":"tony","view":"tree"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn list_dirs_view_paginates() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for path in ["Agents/@/a/x.md", "Agents/@/b/x.md", "Agents/@/c/x.md"] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":"x"}),
        )
        .unwrap();
    }

    // Directory set is {Agents, Agents/@/a, Agents/@/b, Agents/@/c}; page by 2.
    let page1 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","view":"dirs","limit":3}),
    ));
    let items1: Vec<&str> = page1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items1, vec!["Agents", "Agents/@", "Agents/@/a"]);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("cursor on first page")
        .to_string();

    let page2 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","view":"dirs","limit":2,"cursor":cursor}),
    ));
    let items2: Vec<&str> = page2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items2, vec!["Agents/@/b", "Agents/@/c"]);
    assert!(page2["next_cursor"].is_null());
}

#[test]
fn list_hides_other_scopes() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/notes.md","content":"a"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"sam","path":"Agents/@/topics/notes.md","content":"b"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items, vec!["Agents/@/topics/notes.md"]);
}

#[test]
fn list_scoped_policy_hides_outside() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Scoped);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/notes.md","content":"x"}),
    )
    .unwrap();
    write_outside(&tmp, "Actions/release.md", "shared");

    let body = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let items: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(items, vec!["Agents/@/topics/notes.md"]);
}

#[test]
fn list_paginates_with_limit_and_cursor() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for i in 0..5 {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/topics/n{i}.md"),"content":"x"}),
        )
        .unwrap();
    }
    let page1 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","limit":2}),
    ));
    assert_eq!(page1["items"].as_array().unwrap().len(), 2);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("cursor on first page")
        .to_string();

    let page2 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","limit":2,"cursor":cursor}),
    ));
    assert_eq!(page2["items"].as_array().unwrap().len(), 2);

    let cursor2 = page2["next_cursor"].as_str().unwrap().to_string();
    let page3 = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony","limit":2,"cursor":cursor2}),
    ));
    assert_eq!(page3["items"].as_array().unwrap().len(), 1);
    assert!(page3["next_cursor"].is_null());
}

#[test]
fn list_limit_over_max_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "list_memory_notes",
            json!({"agent":"jarvis","user":"tony","limit":1001}),
        ),
        "invalid_argument",
    );
}

#[test]
fn list_ordering_is_stable() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for name in ["c", "a", "b"] {
        call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/topics/{name}.md"),"content":"x"})).unwrap();
    }
    let a = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let b = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    assert_eq!(a["items"], b["items"]);
}

// --- read_memory_note ---

#[test]
fn read_own_scope_inside() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md","content":"hi"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md"}),
    ));
    assert_eq!(body["content"], "hi");
}

#[test]
fn read_outside_under_namespaced() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "notes");
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Actions/release.md"}),
    ));
    assert_eq!(body["content"], "notes");
}

#[test]
fn read_outside_under_scoped_is_denied() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Scoped);
    write_outside(&tmp, "Actions/release.md", "notes");
    assert_code(
        call(
            &tb,
            "read_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md"}),
        ),
        "path_not_permitted",
    );
}

#[test]
fn read_missing_is_not_found() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let path = "Agents/@/topics/nope.md";
    for (tool, args) in [
        ("read_memory_note", json!({})),
        ("delete_memory_note", json!({})),
        (
            "edit_memory_note",
            json!({"search_string":"a","replace_string":"b"}),
        ),
        (
            "rename_memory_note",
            json!({"new_path":"Agents/@/topics/b.md"}),
        ),
    ] {
        let mut args = args;
        args["agent"] = json!("jarvis");
        args["user"] = json!("tony");
        args["path"] = json!(path);
        let error = call(&tb, tool, args).unwrap_err();
        assert_eq!(error.code().as_str(), "not_found");
        assert_eq!(error.to_string(), format!("not found: '{path}'"), "{tool}");
    }
}

#[test]
fn read_hidden_is_path_not_permitted() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let res = call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/.secret.md"}),
    );
    assert_code(res, "path_not_permitted");
}

// --- read_memory_note backlinks ---

#[test]
fn read_backlinks_for_wikilink_and_markdown_referrers() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for (path, content) in [
        ("Agents/@/topics/rust.md", "the target"),
        ("Agents/@/diary/2026-06-10.md", "worked on [[rust]] today"),
        (
            "Agents/@/notes/memo.md",
            "see [the Rust note](topics/rust.md)",
        ),
        ("Agents/@/notes/unrelated.md", "no links"),
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }

    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true}),
    ));
    assert_eq!(body["content"], "the target");
    assert_eq!(
        body["backlinks"],
        json!(["Agents/@/diary/2026-06-10.md", "Agents/@/notes/memo.md"])
    );
}

#[test]
fn read_backlinks_lists_a_referring_note_once() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md",
               "content":"[[rust]], again [[rust|aliased]], embedded ![[rust]]"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true}),
    ));
    assert_eq!(body["backlinks"], json!(["Agents/@/notes/memo.md"]));
}

#[test]
fn read_backlinks_ordering_is_deterministic() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();
    for name in ["c", "a", "b"] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/notes/{name}.md"),"content":"[[rust]]"}),
        )
        .unwrap();
    }

    let args =
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true});
    let first = structured(call(&tb, "read_memory_note", args.clone()));
    assert_eq!(
        first["backlinks"],
        json!([
            "Agents/@/notes/a.md",
            "Agents/@/notes/b.md",
            "Agents/@/notes/c.md"
        ])
    );
    let second = structured(call(&tb, "read_memory_note", args));
    assert_eq!(first["backlinks"], second["backlinks"]);
}

#[test]
fn read_backlinks_never_scans_other_scopes() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "shared target");
    // Another scope links to the shared note; the caller's own note does too.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"sam","path":"Agents/@/notes/sam.md","content":"[[/Actions/release]]"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/tony.md","content":"[[/Actions/release]]"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Actions/release.md","backlinks":true}),
    ));
    assert_eq!(body["backlinks"], json!(["Agents/@/notes/tony.md"]));
}

#[test]
fn read_backlinks_scoped_policy_excludes_shared_referrers() {
    let tmp = TempDir::new().unwrap();
    // Shared note links to a name only resolvable as the caller's own note.
    write_outside(&tmp, "Actions/pointer.md", "[[rust]]");
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Scoped);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"[[rust]]"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true}),
    ));
    assert_eq!(body["backlinks"], json!(["Agents/@/notes/memo.md"]));
}

#[test]
fn read_without_backlinks_flag_is_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"[[rust]]"}),
    )
    .unwrap();

    let absent = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md"}),
    ));
    assert_eq!(absent, json!({"content": "x"}));

    let explicit_false = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":false}),
    ));
    assert_eq!(explicit_false, json!({"content": "x"}));
}

// --- read_memory_note line ranges ---

/// A note of `lines` numbered lines: `l1\n` through `l<lines>\n`.
fn numbered_note(lines: usize) -> String {
    (1..=lines).map(|i| format!("l{i}\n")).collect()
}

/// The expected slice of [`numbered_note`] from line `from` through `to`.
fn numbered_lines(from: usize, to: usize) -> String {
    (from..=to).map(|i| format!("l{i}\n")).collect()
}

#[test]
fn read_mid_file_range_returns_slice_and_total_lines() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","content":numbered_note(50)}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","offset":11,"limit":10}),
    ));
    assert_eq!(body["content"], numbered_lines(11, 20));
    assert_eq!(body["total_lines"], 50);
}

#[test]
fn read_offset_alone_reads_to_the_end() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","content":numbered_note(50)}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","offset":41}),
    ));
    assert_eq!(body["content"], numbered_lines(41, 50));
    assert_eq!(body["total_lines"], 50);
}

#[test]
fn read_limit_alone_reads_from_the_start() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","content":numbered_note(50)}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","limit":5}),
    ));
    assert_eq!(body["content"], numbered_lines(1, 5));
    assert_eq!(body["total_lines"], 50);
}

#[test]
fn read_offset_past_eof_is_empty_not_an_error() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/short.md","content":numbered_note(10)}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/short.md","offset":11}),
    ));
    assert_eq!(body["content"], "");
    assert_eq!(body["total_lines"], 10);
}

#[test]
fn read_zero_offset_or_limit_is_invalid_argument() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md","content":"x"}),
    )
    .unwrap();
    for args in [
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md","offset":0}),
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md","limit":0}),
    ] {
        assert_code(call(&tb, "read_memory_note", args), "invalid_argument");
    }
}

#[test]
fn read_without_range_carries_no_total_lines() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md","content":"a\nb\n"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/note.md"}),
    ));
    assert_eq!(body, json!({"content": "a\nb\n"}));
}

#[test]
fn read_range_composes_with_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"a\nb\nc\n"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"[[rust]]"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md",
               "offset":2,"limit":1,"backlinks":true}),
    ));
    assert_eq!(body["content"], "b\n");
    assert_eq!(body["total_lines"], 3);
    assert_eq!(body["backlinks"], json!(["Agents/@/notes/memo.md"]));
}

#[test]
fn read_range_slices_the_link_stripped_view() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // The link target must exist for [[Agents/@/topics/rust|rust]] to resolve, expand on write, and
    // be stored in the suffixed on-disk form.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"seed"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md",
               "content":"one\ntwo\nsee [[rust]]\nfour"}),
    )
    .unwrap();
    let stored = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/notes/memo.md",
    ))
    .unwrap();
    assert!(
        stored.contains(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        ),
        "stored: {stored}"
    );

    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","offset":3,"limit":1}),
    ));
    assert_eq!(body["content"], "see [[Agents/@/topics/rust|rust]]\n");
    assert_eq!(body["total_lines"], 4);
    // Line numbers match a whole-note read.
    let whole = read_clean(&tb, "Agents/@/notes/memo.md");
    assert_eq!(
        whole.split_inclusive('\n').nth(2).unwrap(),
        body["content"].as_str().unwrap()
    );
}

// --- read_memory_notes ---

#[test]
fn batch_read_returns_contents_in_request_order() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"own"}),
    )
    .unwrap();
    write_outside(&tmp, "Actions/release.md", "shared");

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":["Agents/@/topics/rust.md","Actions/release.md"]}),
    ));
    assert_eq!(
        body["notes"],
        json!([
            {"path": "Agents/@/topics/rust.md", "content": "own"},
            {"path": "Actions/release.md", "content": "shared"},
        ])
    );
}

#[test]
fn batch_read_strips_links_like_single_read() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // The link target must exist for [[Agents/@/topics/rust|rust]] to resolve, expand on write, and
    // be stored in the suffixed on-disk form.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"seed"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md",
               "content":"see [[rust]]"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony","paths":["Agents/@/notes/memo.md"]}),
    ));
    let batch_content = body["notes"][0]["content"].as_str().unwrap();
    assert_eq!(batch_content, "see [[Agents/@/topics/rust|rust]]");
    assert_eq!(batch_content, read_clean(&tb, "Agents/@/notes/memo.md"));
}

#[test]
fn batch_read_duplicate_paths_answered_positionally() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"x"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":["Agents/@/topics/rust.md","Agents/@/topics/rust.md"]}),
    ));
    assert_eq!(
        body["notes"],
        json!([
            {"path": "Agents/@/topics/rust.md", "content": "x"},
            {"path": "Agents/@/topics/rust.md", "content": "x"},
        ])
    );
}

#[test]
fn batch_read_partial_failure_does_not_void_the_batch() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for (path, content) in [
        ("Agents/@/topics/a.md", "first"),
        ("Agents/@/topics/c.md", "third"),
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":["Agents/@/topics/a.md","Agents/@/topics/missing.md","Agents/@/topics/c.md"]}),
    ));
    let notes = body["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 3);
    assert_eq!(
        notes[0],
        json!({"path": "Agents/@/topics/a.md", "content": "first"})
    );
    assert_eq!(notes[1]["path"], "Agents/@/topics/missing.md");
    assert_eq!(notes[1]["error"]["code"], "not_found");
    assert_eq!(
        notes[1]["error"]["message"],
        "not found: 'Agents/@/topics/missing.md'"
    );
    assert!(notes[1].get("content").is_none());
    assert_eq!(
        notes[2],
        json!({"path": "Agents/@/topics/c.md", "content": "third"})
    );
}

#[test]
fn batch_read_hidden_entry_is_path_not_permitted() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/ok.md","content":"fine"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":["Agents/@/topics/.secret.md","Agents/@/topics/ok.md"]}),
    ));
    let notes = body["notes"].as_array().unwrap();
    assert_eq!(notes[0]["error"]["code"], "path_not_permitted");
    assert_eq!(
        notes[1],
        json!({"path": "Agents/@/topics/ok.md", "content": "fine"})
    );
}

#[test]
fn batch_read_policy_denied_entry_is_path_not_permitted() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Scoped);
    write_outside(&tmp, "Actions/release.md", "notes");
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/ok.md","content":"fine"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":["Actions/release.md","Agents/@/topics/ok.md"]}),
    ));
    let notes = body["notes"].as_array().unwrap();
    assert_eq!(notes[0]["error"]["code"], "path_not_permitted");
    assert_eq!(
        notes[1],
        json!({"path": "Agents/@/topics/ok.md", "content": "fine"})
    );
}

#[test]
fn batch_read_empty_array_is_invalid_argument() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "read_memory_notes",
            json!({"agent":"jarvis","user":"tony","paths":[]}),
        ),
        "invalid_argument",
    );
}

#[test]
fn batch_read_over_twenty_entries_is_invalid_argument() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let paths: Vec<String> = (0..21).map(|i| format!("Agents/@/topics/{i}.md")).collect();
    assert_code(
        call(
            &tb,
            "read_memory_notes",
            json!({"agent":"jarvis","user":"tony","paths":paths}),
        ),
        "invalid_argument",
    );
}

#[test]
fn batch_read_non_string_entry_is_invalid_argument() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "read_memory_notes",
            json!({"agent":"jarvis","user":"tony","paths":["Agents/@/topics/ok.md", 7]}),
        ),
        "invalid_argument",
    );
}

#[test]
fn batch_read_mixed_string_and_ranged_entries() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"own"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/diary/2026-06-10.md","content":numbered_note(10)}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":["Agents/@/topics/rust.md",
                        {"path":"Agents/@/diary/2026-06-10.md","offset":1,"limit":5}]}),
    ));
    assert_eq!(
        body["notes"][0],
        json!({"path": "Agents/@/topics/rust.md", "content": "own"})
    );
    assert_eq!(
        body["notes"][1],
        json!({"path": "Agents/@/diary/2026-06-10.md",
               "content": numbered_lines(1, 5), "total_lines": 10})
    );
}

#[test]
fn batch_read_ranged_entry_past_eof_succeeds() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/short.md","content":numbered_note(3)}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/other.md","content":"fine"}),
    )
    .unwrap();

    let body = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":[{"path":"Agents/@/topics/short.md","offset":9},
                        "Agents/@/topics/other.md"]}),
    ));
    assert_eq!(
        body["notes"][0],
        json!({"path": "Agents/@/topics/short.md", "content": "", "total_lines": 3})
    );
    assert_eq!(
        body["notes"][1],
        json!({"path": "Agents/@/topics/other.md", "content": "fine"})
    );
}

#[test]
fn batch_read_malformed_entry_rejects_the_whole_call() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/ok.md","content":"fine"}),
    )
    .unwrap();
    for entry in [
        json!({"offset": 3}),
        json!({"path": "Agents/@/topics/ok.md", "offset": 0}),
        json!({"path": "Agents/@/topics/ok.md", "limit": 0}),
        json!({"path": "Agents/@/topics/ok.md", "unexpected": true}),
        json!({"path": 7}),
    ] {
        assert_code(
            call(
                &tb,
                "read_memory_notes",
                json!({"agent":"jarvis","user":"tony","paths":["Agents/@/topics/ok.md", entry]}),
            ),
            "invalid_argument",
        );
    }
}

#[test]
fn batch_read_range_parity_with_single_read() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","content":numbered_note(50)}),
    )
    .unwrap();

    let single = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/long.md","offset":11,"limit":10}),
    ));
    let batch = structured(call(
        &tb,
        "read_memory_notes",
        json!({"agent":"jarvis","user":"tony",
               "paths":[{"path":"Agents/@/topics/long.md","offset":11,"limit":10}]}),
    ));
    assert_eq!(batch["notes"][0]["content"], single["content"]);
    assert_eq!(batch["notes"][0]["total_lines"], single["total_lines"]);
}

// --- rename_memory_note ---

/// Read a note's clean content via the tool.
fn read_clean(tb: &Toolbox, path: &str) -> String {
    structured(call(
        tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":path}),
    ))["content"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn angle_markdown_backlinks_follow_rename() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let old = "Agents/@/topics/Plan (月).md";
    let new = "Agents/@/topics/June#draft.md";
    let source = "Agents/@/notes/memo.md";
    let body = |path: &str| {
        let path = path.replace('#', r"\#");
        format!(r"[see](<{path}#part\>one>) [plan](<{path}>) `[code](<{old}>)`")
    };
    for (path, content) in [(old, "target".to_owned()), (source, body(old))] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }
    let backlinks = |path: &str| {
        structured(call(
            &tb,
            "read_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"backlinks":true}),
        ))["backlinks"]
            .clone()
    };
    assert_eq!(backlinks(old), json!([source]));
    assert_eq!(read_clean(&tb, source), body(old));
    #[cfg(unix)]
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony","path":old,"new_path":"Agents/@/topics/June\ndraft.md"}),
        ),
        "invalid_argument",
    );
    assert_eq!(read_clean(&tb, old), "target");
    assert_eq!(read_clean(&tb, source), body(old));
    let result = structured(call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony","path":old,"new_path":new}),
    ));
    assert_eq!(result["notes_rewritten"], 1);
    assert_eq!(read_clean(&tb, source), body(new));
    assert_eq!(backlinks(new), json!([source]));
    let raw = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/notes/memo.md",
    ))
    .unwrap();
    let stem = common::stem(tmp.path(), "topics/June#draft");
    assert_eq!(raw, body(&format!("Agents/@jarvis.tony/topics/{stem}.md")));
}

#[test]
fn angle_markdown_external_edit_adds_backlink() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/topics/rust.md");
    write_note(&tb, "Agents/@/notes/memo.md");
    assert_eq!(rust_backlinks(&tb), json!([]));
    std::fs::write(
        common::note(tmp.path(), "Agents/@jarvis.tony/notes/memo.md"),
        "[link](<Agents/@/topics/rust.md>)",
    )
    .unwrap();
    assert_eq!(rust_backlinks(&tb), json!(["Agents/@/notes/memo.md"]));
}

#[test]
fn rename_rewrites_wikilink_and_markdown_referrers() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for (path, content) in [
        ("Agents/@/topics/rust.md", "the rust note"),
        (
            "Agents/@/diary/2026-06-10.md",
            "worked on [[rust]], [[rust#install|the note]], and ![[rust]]",
        ),
        (
            "Agents/@/notes/memo.md",
            "see [the Rust note](topics/rust.md)",
        ),
        ("Agents/@/notes/unrelated.md", "no links"),
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }

    let body = structured(call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony",
               "path":"Agents/@/topics/rust.md","new_path":"Agents/@/topics/rust-lang.md"}),
    ));
    assert_eq!(
        body,
        json!({
            "renamed": true,
            "path": "Agents/@/topics/rust.md",
            "new_path": "Agents/@/topics/rust-lang.md",
            "notes_rewritten": 2,
            "removed_dirs": [],
        })
    );

    // The destination carries the content; the source is gone.
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/rust-lang.md"),
        "the rust note"
    );
    assert_code(
        call(
            &tb,
            "read_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md"}),
        ),
        "not_found",
    );

    // Referring notes round-trip to the clean new target, decorations preserved.
    assert_eq!(
        read_clean(&tb, "Agents/@/diary/2026-06-10.md"),
        "worked on [[Agents/@/topics/rust-lang|rust]], [[Agents/@/topics/rust-lang#install|the note]], and ![[Agents/@/topics/rust-lang|rust]]"
    );
    assert_eq!(
        read_clean(&tb, "Agents/@/notes/memo.md"),
        "see [the Rust note](Agents/@/topics/rust-lang.md)"
    );
    assert_eq!(read_clean(&tb, "Agents/@/notes/unrelated.md"), "no links");

    // On disk the rewritten links carry the suffixed/physical forms.
    let diary_raw = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/diary/2026-06-10.md",
    ))
    .unwrap();
    assert!(diary_raw.contains(&format!(
        "[[{}|rust]]",
        common::stem(tmp.path(), "topics/rust-lang")
    )));
    let memo_raw = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/notes/memo.md",
    ))
    .unwrap();
    assert!(memo_raw.contains(&format!(
        "(Agents/@jarvis.tony/topics/{}.md)",
        common::stem(tmp.path(), "topics/rust-lang")
    )));
}

#[test]
fn rename_moves_self_references() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // Write once so the note exists, then again so its self-links resolve and
    // are stored in the suffixed on-disk form.
    for content in ["seed", "I am [[rust]] and [me](topics/rust.md)"] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":content}),
        )
        .unwrap();
    }

    let body = structured(call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony",
               "path":"Agents/@/topics/rust.md","new_path":"Agents/@/topics/rust-lang.md"}),
    ));
    assert_eq!(body["notes_rewritten"], 0);

    // The moved note's own links point at the destination — the old name
    // neither dangles nor persists.
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/rust-lang.md"),
        "I am [[Agents/@/topics/rust-lang|rust]] and [me](Agents/@/topics/rust-lang.md)"
    );
}

#[test]
fn rename_onto_existing_note_is_destination_exists() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for (path, content) in [
        ("Agents/@/notes/a.md", "alpha"),
        ("Agents/@/notes/b.md", "beta"),
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }

    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Agents/@/notes/a.md","new_path":"Agents/@/notes/b.md"}),
        ),
        "destination_exists",
    );
    // Neither note was modified.
    assert_eq!(read_clean(&tb, "Agents/@/notes/a.md"), "alpha");
    assert_eq!(read_clean(&tb, "Agents/@/notes/b.md"), "beta");
}

#[test]
fn rename_rejects_root_reserved_paths_on_both_ends() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/a.md","content":"x"}),
    )
    .unwrap();

    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Agents/@/MEMORY.md","new_path":"Agents/@/topics/m.md"}),
        ),
        "path_not_permitted",
    );
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Agents/@/topics/a.md","new_path":"Agents/@/HEARTBEAT.md"}),
        ),
        "path_not_permitted",
    );
    assert_eq!(read_clean(&tb, "Agents/@/topics/a.md"), "x");
}

#[test]
fn rename_outside_agents_folder_denied_under_namespaced() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "shared");
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/a.md","content":"x"}),
    )
    .unwrap();

    // Source outside the agents folder.
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Actions/release.md","new_path":"Actions/new.md"}),
        ),
        "write_denied",
    );
    // Destination outside the agents folder.
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Agents/@/topics/a.md","new_path":"Actions/a.md"}),
        ),
        "write_denied",
    );
    assert!(tmp.path().join("Actions/release.md").exists());
    assert!(!tmp.path().join("Actions/new.md").exists());
    assert_eq!(read_clean(&tb, "Agents/@/topics/a.md"), "x");
}

#[test]
fn rename_missing_source_is_not_found() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Agents/@/topics/ghost.md","new_path":"Agents/@/topics/g.md"}),
        ),
        "not_found",
    );
}

#[test]
fn rename_shared_to_scoped_is_refused_when_shared_referrers_exist() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readwrite);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Actions/release.md","content":"shared target"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Actions/index.md","content":"see [[release]]"}),
    )
    .unwrap();

    // Rewriting the shared referrer would persist the caller's scope suffix in
    // the shared region — the whole rename is refused.
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Actions/release.md","new_path":"Agents/@/topics/release.md"}),
        ),
        "write_denied",
    );
    assert_eq!(read_clean(&tb, "Actions/release.md"), "shared target");
    assert_eq!(
        read_clean(&tb, "Actions/index.md"),
        "see [[/Actions/release]]"
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/release.md").exists());
}

#[test]
fn rename_leak_guard_applies_to_moved_content() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readwrite);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/helper.md","content":"h"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"see [[helper]]"}),
    )
    .unwrap();

    // Moving the note outside would persist a scoped link in the shared region.
    assert_code(
        call(
            &tb,
            "rename_memory_note",
            json!({"agent":"jarvis","user":"tony",
                   "path":"Agents/@/topics/rust.md","new_path":"Actions/rust.md"}),
        ),
        "write_denied",
    );
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/rust.md"),
        "see [[Agents/@/topics/helper|helper]]"
    );
    assert!(!tmp.path().join("Actions/rust.md").exists());
}

#[test]
fn rename_recall_hits_new_path_only_without_watcher() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_recall_toolbox(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"the zyzzyva fact"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"see [[rust]]"}),
    )
    .unwrap();

    let hit_paths = |body: &Value| -> Vec<String> {
        body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap().to_string())
            .collect()
    };

    // First query builds the index; the hit is at the old path.
    let before = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(hit_paths(&before), vec!["Agents/@/topics/rust.md"]);

    call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony",
               "path":"Agents/@/topics/rust.md","new_path":"Agents/@/topics/rust-lang.md"}),
    )
    .unwrap();

    // The frozen index can only have learned of the rename through the
    // server's own synchronous notifications — no watcher, no reconcile.
    let after = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(hit_paths(&after), vec!["Agents/@/topics/rust-lang.md"]);
}

#[test]
fn rename_recall_reflects_every_rewritten_referrer_immediately() {
    let tmp = TempDir::new().unwrap();
    // Readwrite, so the rename spans the caller's scope and the shared region:
    // a shared note is renamed while referrers live in both regions (shared
    // notes cannot link into a scope, but scoped notes can link out).
    let tb = frozen_toolbox_policy(&tmp, RecallBackendKind::Simple, Policy::Readwrite);
    for (path, content) in [
        ("Actions/release.md", "the zyzzyva release"),
        ("Agents/@/notes/a.md", "see [[/Actions/release]]"),
        ("Agents/@/notes/b.md", "again [[/Actions/release]]"),
        ("Agents/@/diary/c.md", "dear diary, [[/Actions/release]]"),
        ("Actions/index.md", "shared sees [[release]]"),
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }

    let hit_paths = |body: &Value| -> Vec<String> {
        body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap().to_string())
            .collect()
    };

    // Build the index before the rename.
    let before = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(hit_paths(&before), vec!["Actions/release.md"]);

    let out = structured(call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony",
               "path":"Actions/release.md","new_path":"Actions/launch.md"}),
    ));
    assert_eq!(out["notes_rewritten"], 4);

    // The renamed note is findable at its new path, and only there.
    let after = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(hit_paths(&after), vec!["Actions/launch.md"]);

    // Every rewritten referrer — own scope and shared alike — is indexed at its
    // new link target, and no stale link to the old name survives anywhere.
    let new_links = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","regex":r"\[\[/?Actions/launch\]\]"}),
    ));
    let mut paths = hit_paths(&new_links);
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "Actions/index.md",
            "Agents/@/diary/c.md",
            "Agents/@/notes/a.md",
            "Agents/@/notes/b.md"
        ]
    );
    let old_links = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","regex":r"\[\[/?Actions/release\]\]"}),
    ));
    assert!(hit_paths(&old_links).is_empty());
}

#[test]
fn rename_write_failure_changes_nothing_and_keeps_recall_consistent() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let tb = frozen_recall_toolbox(&tmp);
    for (path, content) in [
        ("Agents/@/topics/rust.md", "the zyzzyva fact"),
        ("Agents/@/notes/a-first.md", "see [[rust]]"),
        ("Agents/@/notes/mid/blocked.md", "see [[rust]]"),
        ("Agents/@/notes/z-last.md", "see [[rust]]"),
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .unwrap();
    }

    let hit_paths = |body: &Value| -> Vec<String> {
        body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap().to_string())
            .collect()
    };

    // Build the index before the rename.
    let before = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(hit_paths(&before), vec!["Agents/@/topics/rust.md"]);

    // Make one referrer's directory unwritable so its temp file cannot be
    // created. Every temp file is written before any target is replaced.
    let mid_dir = tmp.path().join("Agents/@jarvis.tony/notes/mid");
    std::fs::set_permissions(&mid_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let res = call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony",
               "path":"Agents/@/topics/rust.md","new_path":"Agents/@/topics/rust-lang.md"}),
    );
    // Restore writability so the temp dir can be cleaned up on drop.
    std::fs::set_permissions(&mid_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_code(res, "io");

    // Disk truth: nothing changed. No destination, no rewritten referrer,
    // and the source is still in place.
    assert_code(
        call(
            &tb,
            "read_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust-lang.md"}),
        ),
        "not_found",
    );
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/rust.md"),
        "the zyzzyva fact"
    );
    for path in [
        "Agents/@/notes/a-first.md",
        "Agents/@/notes/mid/blocked.md",
        "Agents/@/notes/z-last.md",
    ] {
        assert_eq!(read_clean(&tb, path), "see [[Agents/@/topics/rust|rust]]");
    }

    // The frozen index matches disk: no phantom entry for any write that
    // never landed.
    let renamed = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(hit_paths(&renamed), vec!["Agents/@/topics/rust.md"]);
    let new_links = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","regex":r"\[\[rust-lang\]\]"}),
    ));
    assert!(hit_paths(&new_links).is_empty());
    let old_links = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","regex":r"\[\[Agents/@/topics/rust\|rust\]\]"}),
    ));
    let mut paths = hit_paths(&old_links);
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "Agents/@/notes/a-first.md",
            "Agents/@/notes/mid/blocked.md",
            "Agents/@/notes/z-last.md"
        ]
    );
}

// --- write_memory_note ---

#[test]
fn write_inside_succeeds_with_byte_count() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let body = structured(call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"hello"}),
    ));
    assert_eq!(body["bytes_written"], 5);
}

#[test]
fn write_outside_under_namespaced_is_denied_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "original");
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md","content":"new"}),
        ),
        "write_denied",
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Actions/release.md")).unwrap(),
        "original"
    );
}

#[test]
fn write_outside_under_readwrite_succeeds_without_suffix() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readwrite);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Scratch/team-notes.md","content":"shared"}),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Scratch/team-notes.md")).unwrap(),
        "shared"
    );
}

#[test]
fn write_under_readonly_is_denied() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readonly);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"x"}),
        ),
        "write_denied",
    );
}

#[test]
fn write_hidden_target_is_path_not_permitted_and_creates_nothing() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/.hidden.md","content":"x"}),
        ),
        "path_not_permitted",
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/.hidden.md").exists());
}

#[test]
fn write_append_extends_existing_note_verbatim() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/log.md","content":"- old fact\n"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/log.md",
               "content":"- new fact\n","append":true}),
    ));
    // No separator inserted; the count is the note's total size after the write.
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/log.md"),
        "- old fact\n- new fact\n"
    );
    assert_eq!(body["bytes_written"], "- old fact\n- new fact\n".len());
}

#[test]
fn write_append_to_missing_note_creates_it() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let body = structured(call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/log.md",
               "content":"- first\n","append":true}),
    ));
    assert_eq!(read_clean(&tb, "Agents/@/topics/log.md"), "- first\n");
    assert_eq!(body["bytes_written"], "- first\n".len());
}

#[test]
fn write_append_round_trips_links() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // The link target must exist for [[Agents/@/topics/rust|rust]] to resolve and expand.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"seed"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/log.md","content":"intro\n"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/log.md",
               "content":"see [[rust]]\n","append":true}),
    )
    .unwrap();
    // The appended fragment persists in the suffixed form and reads back clean.
    let raw = std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/notes/log.md"))
        .unwrap();
    assert!(
        raw.contains(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        ),
        "raw: {raw}"
    );
    assert_eq!(
        read_clean(&tb, "Agents/@/notes/log.md"),
        "intro\nsee [[Agents/@/topics/rust|rust]]\n"
    );
}

#[test]
fn write_append_non_whitelisted_root_is_rejected_and_core_append_enforces_cap() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/INDEX.md",
                   "content":"x","append":true}),
        ),
        "path_not_permitted",
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/INDEX.md").exists());
    // Appending to a capped core file succeeds within cap and fails past cap.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/RULES.md",
               "content":"a\n".repeat(39),"append":true}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/RULES.md",
                   "content":"b\nc\n","append":true}),
        ),
        "invalid_argument",
    );
}

#[test]
fn write_append_outside_under_namespaced_is_denied_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "original");
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md",
                   "content":"new","append":true}),
        ),
        "write_denied",
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Actions/release.md")).unwrap(),
        "original"
    );
}

#[test]
fn write_append_hidden_target_is_path_not_permitted_and_creates_nothing() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/.hidden.md",
                   "content":"x","append":true}),
        ),
        "path_not_permitted",
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/.hidden.md").exists());
}

#[test]
fn write_append_concurrent_appends_are_serialised() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    std::thread::scope(|s| {
        for n in 0..8 {
            let tb = &tb;
            s.spawn(move || {
                call(
                    tb,
                    "write_memory_note",
                    json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/log.md",
                           "content":format!("entry-{n}\n"),"append":true}),
                )
                .unwrap();
            });
        }
    });
    let contents = read_clean(&tb, "Agents/@/topics/log.md");
    // Every fragment landed exactly once; the per-target lock prevents lost updates.
    for n in 0..8 {
        assert_eq!(
            contents.matches(&format!("entry-{n}\n")).count(),
            1,
            "entry-{n} in: {contents}"
        );
    }
}

// --- write_memory_notes ---

#[test]
fn batch_write_lands_entries_in_order_with_byte_counts() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let body = structured(call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/rust/fact.md","content":"a fact"},
            {"path":"Agents/@/topics/rust/INDEX.md","content":"the index\n"},
            {"path":"Agents/@/topics/LOG.md","content":"- added rust\n"},
        ]}),
    ));
    assert_eq!(
        body["results"],
        json!([
            {"path":"Agents/@/topics/rust/fact.md","bytes_written":"a fact".len()},
            {"path":"Agents/@/topics/rust/INDEX.md","bytes_written":"the index\n".len()},
            {"path":"Agents/@/topics/LOG.md","bytes_written":"- added rust\n".len()},
        ])
    );
    assert_eq!(read_clean(&tb, "Agents/@/topics/rust/fact.md"), "a fact");
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/rust/INDEX.md"),
        "the index\n"
    );
    assert_eq!(read_clean(&tb, "Agents/@/topics/LOG.md"), "- added rust\n");
}

#[test]
fn batch_write_is_immediately_recallable_without_watcher() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_recall_toolbox(&tmp);
    // The first query builds the (empty) index; with the watcher off and the
    // index frozen-fresh, only the server's own synchronous notifications can
    // make the batch visible.
    let body = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zyzzyva"}),
    ));
    assert_eq!(body["hits"], json!([]));
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/a.md","content":"the zyzzyva fact"},
            {"path":"Agents/@/topics/b.md","content":"the xylyl fact"},
        ]}),
    )
    .unwrap();
    for (query, path) in [
        ("zyzzyva", "Agents/@/topics/a.md"),
        ("xylyl", "Agents/@/topics/b.md"),
    ] {
        let body = structured(call(
            &tb,
            "recall_memory_notes",
            json!({"agent":"jarvis","user":"tony","query":query}),
        ));
        let paths: Vec<&str> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec![path], "query {query:?}");
    }
}

#[test]
fn batch_write_intra_batch_link_persists_suffixed_form() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/rust/facts.md","content":"the facts"},
            {"path":"Agents/@/topics/rust/INDEX.md","content":"see [[facts]]"},
        ]}),
    )
    .unwrap();
    // On disk the link carries the caller's suffix, exactly as if the notes
    // had been written sequentially.
    let raw = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/topics/rust/INDEX.md",
    ))
    .unwrap();
    assert_eq!(
        raw,
        format!(
            "see [[{}|facts]]",
            common::stem(tmp.path(), "topics/rust/facts")
        )
    );
    assert_eq!(
        read_clean(&tb, "Agents/@/topics/rust/INDEX.md"),
        "see [[Agents/@/topics/rust/facts|facts]]"
    );
}

#[test]
fn batch_write_intra_batch_link_resolution_is_order_independent() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // The linking entry comes first, its target second: the index is seeded
    // with the whole batch before any entry expands.
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/rust/INDEX.md","content":"see [[facts]]"},
            {"path":"Agents/@/topics/rust/facts.md","content":"the facts"},
        ]}),
    )
    .unwrap();
    let raw = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/topics/rust/INDEX.md",
    ))
    .unwrap();
    assert_eq!(
        raw,
        format!(
            "see [[{}|facts]]",
            common::stem(tmp.path(), "topics/rust/facts")
        )
    );
}

#[test]
fn batch_write_non_whitelisted_root_entry_rejects_whole_batch() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let res = call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/a.md","content":"alpha"},
            {"path":"Agents/@/topics/b.md","content":"beta"},
            {"path":"Agents/@/INDEX.md","content":"index"},
        ]}),
    );
    match res {
        Err(e) => {
            assert_eq!(e.code().as_str(), "path_not_permitted");
            let msg = e.to_string();
            assert!(msg.contains("Agents/@/INDEX.md"), "message: {msg}");
            assert!(msg.contains("subfolder"), "message: {msg}");
        }
        Ok(r) => panic!("expected error, got: {:?}", r.structured_content),
    }
    // None of the entries — including the two valid ones — was created.
    for rel in [
        "Agents/@jarvis.tony/topics/a.md",
        "Agents/@jarvis.tony/topics/b.md",
        "Agents/@jarvis.tony/INDEX.md",
    ] {
        assert!(
            !common::note(tmp.path(), rel).exists(),
            "{rel} must not exist"
        );
    }
}

#[test]
fn batch_write_policy_denied_entry_rejects_whole_batch() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "original");
    assert_code(
        call(
            &tb,
            "write_memory_notes",
            json!({"agent":"jarvis","user":"tony","notes":[
                {"path":"Agents/@/topics/a.md","content":"alpha"},
                {"path":"Actions/release.md","content":"hijack"},
            ]}),
        ),
        "write_denied",
    );
    // The vault is byte-identical: the valid entry was not created and the
    // denied target is unchanged.
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/a.md").exists());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Actions/release.md")).unwrap(),
        "original"
    );
}

#[test]
fn batch_write_leak_guard_entry_rejects_whole_batch() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readwrite);
    write_outside(&tmp, "Actions/release.md", "original");
    // The shared entry links to a scoped note created by the same batch:
    // persisting the suffixed form would leak the scope's existence, so the
    // whole call is refused — including the scoped entry itself.
    assert_code(
        call(
            &tb,
            "write_memory_notes",
            json!({"agent":"jarvis","user":"tony","notes":[
                {"path":"Agents/@/topics/rust.md","content":"the rust note"},
                {"path":"Actions/release.md","content":"ship [[Agents/@/topics/rust]]"},
            ]}),
        ),
        "write_denied",
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/rust.md").exists());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Actions/release.md")).unwrap(),
        "original"
    );
}

#[test]
fn batch_write_duplicate_paths_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_notes",
            json!({"agent":"jarvis","user":"tony","notes":[
                {"path":"Agents/@/topics/a.md","content":"first"},
                {"path":"Agents/@/topics/a.md","content":"second","append":true},
            ]}),
        ),
        "invalid_argument",
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/a.md").exists());
}

#[test]
fn batch_write_size_limits() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_notes",
            json!({"agent":"jarvis","user":"tony","notes":[]}),
        ),
        "invalid_argument",
    );
    let notes: Vec<Value> = (0..21)
        .map(|i| json!({"path": format!("Agents/@/topics/n{i}.md"), "content": "x"}))
        .collect();
    assert_code(
        call(
            &tb,
            "write_memory_notes",
            json!({"agent":"jarvis","user":"tony","notes":notes}),
        ),
        "invalid_argument",
    );
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/n0.md").exists());
}

#[test]
fn batch_write_malformed_entry_rejects_the_whole_call() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for notes in [
        json!([{"path":"Agents/@/topics/a.md","content":"x"}, "Agents/@/topics/b.md"]),
        json!([{"path":"Agents/@/topics/a.md","content":"x"}, {"path":"Agents/@/topics/b.md"}]),
        json!([{"path":"Agents/@/topics/a.md","content":"x"}, {"path":"Agents/@/topics/b.md","content":"x","extra":1}]),
        json!([{"path":"Agents/@/topics/a.md","content":"x"}, {"path":"Agents/@/topics/b.md","content":"x","append":"yes"}]),
    ] {
        assert_code(
            call(
                &tb,
                "write_memory_notes",
                json!({"agent":"jarvis","user":"tony","notes":notes}),
            ),
            "invalid_argument",
        );
    }
    // The well-formed first entry never landed.
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/a.md").exists());
}

#[test]
fn batch_write_mixes_append_and_replace() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/LOG.md","content":"- old\n"},
            {"path":"Agents/@/topics/draft.md","content":"draft"},
        ]}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/LOG.md","content":"- new\n","append":true},
            {"path":"Agents/@/topics/draft.md","content":"final"},
            {"path":"Agents/@/topics/fresh.md","content":"- first\n","append":true},
        ]}),
    ));
    // Appends report the note's total size after the write; replaces the
    // content length. An append to a missing note creates it.
    assert_eq!(
        body["results"],
        json!([
            {"path":"Agents/@/topics/LOG.md","bytes_written":"- old\n- new\n".len()},
            {"path":"Agents/@/topics/draft.md","bytes_written":"final".len()},
            {"path":"Agents/@/topics/fresh.md","bytes_written":"- first\n".len()},
        ])
    );
    assert_eq!(read_clean(&tb, "Agents/@/topics/LOG.md"), "- old\n- new\n");
    assert_eq!(read_clean(&tb, "Agents/@/topics/draft.md"), "final");
    assert_eq!(read_clean(&tb, "Agents/@/topics/fresh.md"), "- first\n");
}

/// One entry that cannot be stored must not hide which entries were.
#[test]
fn batch_write_failure_reports_and_finishes_the_applied_prefix() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/ref.md","content":"[[topics/new]]"}),
    )
    .unwrap();
    let long = format!("Agents/@/topics/{}.md", "筆".repeat(80));
    let result = call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/topics/new.md","content":"- one\n","append":true},
            {"path":long,"content":"too long"},
            {"path":"Agents/@/topics/never.md","content":"x"},
        ]}),
    )
    .unwrap();
    assert_eq!(result.is_error, Some(true));
    let body = result.structured_content.unwrap();
    assert_eq!(body["code"], "io");
    assert_eq!(body["path"], long);
    assert_eq!(
        body["results"],
        json!([{"path":"Agents/@/topics/new.md","bytes_written":6}])
    );
    let text = serde_json::to_string(&result.content).unwrap();
    assert!(text.contains("Agents/@/topics/new.md"), "{text}");
    let source = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/topics/ref.md",
    ))
    .unwrap();
    assert!(
        source.contains(&common::stem(tmp.path(), "topics/new")),
        "{source}"
    );
    let never = common::note(tmp.path(), "Agents/@jarvis.tony/topics/never.md");
    assert!(!never.exists());
}

#[test]
fn batch_write_error_codes_match_single_write() {
    // Each failing target must yield the same code from the batch tool as from
    // `write_memory_note`.
    let cases: &[(Policy, &str, &str)] = &[
        (Policy::Namespaced, "Agents/@/topics/.hidden.md", "x"),
        (Policy::Namespaced, "Actions/release.md", "x"),
        (Policy::Readonly, "Agents/@/topics/n.md", "x"),
        (Policy::Namespaced, "Agents/@/INDEX.md", "x"),
        (Policy::Namespaced, "Agents/@/AGENTS.md", "x"),
    ];
    for (policy, path, content) in cases {
        let tmp = TempDir::new().unwrap();
        let tb = toolbox(&tmp, "Agents", "<agent>.<user>", *policy);
        let single = call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":path,"content":content}),
        )
        .expect_err("single write must fail");
        let batch = call(
            &tb,
            "write_memory_notes",
            json!({"agent":"jarvis","user":"tony","notes":[{"path":path,"content":content}]}),
        )
        .expect_err("batch write must fail");
        assert_eq!(
            batch.code().as_str(),
            single.code().as_str(),
            "code parity for {path}"
        );
    }
}

// --- edit_memory_note ---

#[test]
fn edit_unique_succeeds() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"alpha beta gamma"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "edit_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","search_string":"beta","replace_string":"BETA"}),
    ));
    assert_eq!(body["chars_replaced"], 4);
    let read = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(read["content"], "alpha BETA gamma");
}

#[test]
fn edit_read_only_region_is_denied() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "alpha beta");
    assert_code(
        call(
            &tb,
            "edit_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md","search_string":"beta","replace_string":"x"}),
        ),
        "write_denied",
    );
}

#[test]
fn edit_missing_search_is_not_found() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"alpha"}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "edit_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","search_string":"zeta","replace_string":"x"}),
        ),
        "edit_search_not_found",
    );
}

#[test]
fn edit_ambiguous_search_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"dup dup"}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "edit_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","search_string":"dup","replace_string":"x"}),
        ),
        "edit_search_ambiguous",
    );
}

// --- delete_memory_note ---

#[test]
fn delete_own_scope_succeeds() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"x"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "delete_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(body["deleted"], true);
}

#[test]
fn delete_under_readonly_is_denied() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readonly);
    assert_code(
        call(
            &tb,
            "delete_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
        ),
        "write_denied",
    );
}

#[test]
fn delete_outside_under_namespaced_is_denied() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "x");
    assert_code(
        call(
            &tb,
            "delete_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md"}),
        ),
        "write_denied",
    );
}

#[test]
fn delete_outside_under_scoped_is_path_not_permitted() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Scoped);
    write_outside(&tmp, "Actions/release.md", "x");
    assert_code(
        call(
            &tb,
            "delete_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md"}),
        ),
        "path_not_permitted",
    );
}

#[test]
fn delete_missing_is_not_found() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "delete_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/nope.md"}),
        ),
        "not_found",
    );
}

#[test]
fn delete_other_scope_is_unreachable() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // sam owns the file; tony's delete of the same logical name must miss it.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"sam","path":"Agents/@/topics/n.md","content":"sam"}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "delete_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
        ),
        "not_found",
    );
    assert!(common::note(tmp.path(), "Agents/@jarvis.sam/topics/n.md").exists());
}

// --- read_note_properties / update_note_properties ---

/// Seed a note for the property tests and return its physical path on disk.
fn seed_note(tmp: &TempDir, tb: &Toolbox, content: &str) -> std::path::PathBuf {
    call(
        tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":content}),
    )
    .unwrap();
    common::note(tmp.path(), "Agents/@jarvis.tony/topics/n.md")
}

#[test]
fn properties_read_returns_frontmatter_as_json() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    seed_note(
        &tmp,
        &tb,
        "---\ntags: [rust, async]\nstatus: draft\n---\nbody\n",
    );
    let body = structured(call(
        &tb,
        "read_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(
        body["properties"],
        json!({ "tags": ["rust", "async"], "status": "draft" })
    );
}

#[test]
fn properties_read_empty_for_absent_or_malformed_frontmatter() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for content in ["no fence here\n", "---\n: : not valid : :\n---\nbody\n"] {
        seed_note(&tmp, &tb, content);
        let body = structured(call(
            &tb,
            "read_note_properties",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
        ));
        assert_eq!(body["properties"], json!({}), "for {content:?}");
    }
}

#[test]
fn properties_read_gating_matches_read_memory_note() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "read_note_properties",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/nope.md"}),
        ),
        "not_found",
    );
    assert_code(
        call(
            &tb,
            "read_note_properties",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/.secret.md"}),
        ),
        "path_not_permitted",
    );
    let scoped = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Scoped);
    write_outside(&tmp, "Actions/release.md", "shared");
    assert_code(
        call(
            &scoped,
            "read_note_properties",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md"}),
        ),
        "path_not_permitted",
    );
}

#[test]
fn properties_read_root_core_file_is_readable() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/PERSONA.md","content":"soul"}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "read_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/PERSONA.md"}),
    ));
    assert_eq!(body["properties"], json!({}));
}

#[test]
fn properties_update_merges_and_returns_full_set_with_body_untouched() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let physical = seed_note(
        &tmp,
        &tb,
        "---\nstatus: draft\npriority: 2\n---\nThe body.\n",
    );
    let body = structured(call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": json!({ "status": "done", "reviewed": true, "priority": null }).to_string(),
        }),
    ));
    assert_eq!(
        body["properties"],
        json!({ "status": "done", "reviewed": true })
    );
    // Normalized block (sorted keys), body byte-identical.
    assert_eq!(
        std::fs::read_to_string(physical).unwrap(),
        "---\nreviewed: true\nstatus: done\n---\nThe body.\n"
    );
}

#[test]
fn properties_update_round_trips_separators_after_external_edit() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let physical = seed_note(&tmp, &tb, "original body\n");
    let body = "external body\r\n---\n\u{2028}\u{2029}";
    let external = json!({ "external\u{2028}---": ["\n\u{2029}"] });
    let external_yaml = r#"{"external\u2028---": ["\n\u2029"]}"#;
    std::fs::write(&physical, format!("---\n{external_yaml}\n---\n{body}")).unwrap();
    let updates = json!({ "---\u{2029}": "\n\u{2028}", "nested": { "\u{2028}": "---" } });
    let mut expected = external.as_object().unwrap().clone();
    expected.extend(updates.as_object().unwrap().clone());
    let updated = structured(call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": updates.to_string(),
        }),
    ));
    assert_eq!(updated["properties"], json!(expected));
    let read = structured(call(
        &tb,
        "read_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(read["properties"], json!(expected));
    let stored = std::fs::read_to_string(physical).unwrap();
    let parsed = muninn::frontmatter::parse(&stored);
    assert_eq!(parsed.props, json!(expected));
    assert_eq!(parsed.body, body);
}

#[test]
fn properties_update_creates_block_when_absent() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let physical = seed_note(&tmp, &tb, "Just the body.\n");
    call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": json!({ "status": "draft" }).to_string(),
        }),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(physical).unwrap(),
        "---\nstatus: draft\n---\nJust the body.\n"
    );
}

#[test]
fn properties_update_removes_emptied_block() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let physical = seed_note(&tmp, &tb, "---\nstatus: draft\n---\nThe body.\n");
    let body = structured(call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": json!({ "status": null }).to_string(),
        }),
    ));
    assert_eq!(body["properties"], json!({}));
    assert_eq!(std::fs::read_to_string(physical).unwrap(), "The body.\n");
}

#[test]
fn properties_update_malformed_fence_is_invalid_argument_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let content = "---\n: : not valid : :\n---\nbody\n";
    let physical = seed_note(&tmp, &tb, content);
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
                "properties_json": json!({ "status": "done" }).to_string(),
            }),
        ),
        "invalid_argument",
    );
    assert_eq!(std::fs::read_to_string(physical).unwrap(), content);
}

#[test]
fn properties_update_malformed_json_is_invalid_argument_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let content = "---\nstatus: draft\n---\nThe body.\n";
    let physical = seed_note(&tmp, &tb, content);
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
                // Trailing comma: not valid JSON.
                "properties_json": r#"{"status":"done",}"#,
            }),
        ),
        "invalid_argument",
    );
    assert_eq!(std::fs::read_to_string(physical).unwrap(), content);
}

#[test]
fn properties_update_non_object_json_is_invalid_argument_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let content = "---\nstatus: draft\n---\nThe body.\n";
    let physical = seed_note(&tmp, &tb, content);
    for properties_json in [
        json!(["status", "done"]).to_string(),
        json!("done").to_string(),
        json!(42).to_string(),
        json!(null).to_string(),
    ] {
        assert_code(
            call(
                &tb,
                "update_note_properties",
                json!({
                    "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
                    "properties_json": properties_json,
                }),
            ),
            "invalid_argument",
        );
    }
    assert_eq!(std::fs::read_to_string(physical).unwrap(), content);
}

#[test]
fn properties_update_root_core_files_allowed_with_caps_and_non_whitelisted_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for f in ["MEMORY.md", "HEARTBEAT.md"] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/{f}"),"content":"body\n"}),
        )
        .unwrap();
        let body = structured(call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":format!("Agents/@/{f}"),
                "properties_json": json!({ "status": "done" }).to_string(),
            }),
        ));
        assert_eq!(body["properties"], json!({ "status": "done" }));
    }
    // Non-whitelisted root file is still rejected.
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Agents/@/INDEX.md",
                "properties_json": json!({ "status": "done" }).to_string(),
            }),
        ),
        "path_not_permitted",
    );
    // Line cap is enforced when frontmatter pushes a core file over its cap.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/RULES.md","content":"r\n".repeat(39)}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Agents/@/RULES.md",
                "properties_json": json!({ "a": 1, "b": 2 }).to_string(),
            }),
        ),
        "invalid_argument",
    );
}

#[test]
fn properties_update_outside_under_namespaced_is_denied_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "---\nstatus: draft\n---\nx\n");
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Actions/release.md",
                "properties_json": json!({ "status": "done" }).to_string(),
            }),
        ),
        "write_denied",
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Actions/release.md")).unwrap(),
        "---\nstatus: draft\n---\nx\n"
    );
}

#[test]
fn properties_update_hidden_is_path_not_permitted() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Agents/@/topics/.hidden.md",
                "properties_json": json!({ "status": "done" }).to_string(),
            }),
        ),
        "path_not_permitted",
    );
}

#[test]
fn properties_update_missing_is_not_found() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Agents/@/topics/nope.md",
                "properties_json": json!({ "status": "done" }).to_string(),
            }),
        ),
        "not_found",
    );
    // The merge never creates the file.
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/nope.md").exists());
}

/// Create the caller's own-scope note `Agents/@/topics/rust.md` so `[[Agents/@/topics/rust|rust]]`
/// resolves in the property-link tests.
fn seed_rust_target(tb: &Toolbox) {
    call(
        tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"the rust note"}),
    )
    .unwrap();
}

#[test]
fn properties_update_expands_own_scope_link_on_disk_and_round_trips_clean() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    seed_rust_target(&tb);
    let physical = seed_note(&tmp, &tb, "The body.\n");
    let body = structured(call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": json!({ "related": "[[Agents/@/topics/rust|rust]]" }).to_string(),
        }),
    ));
    // The result echoes the clean form the agent supplied...
    assert_eq!(
        body["properties"],
        json!({ "related": "[[Agents/@/topics/rust|rust]]" })
    );
    // ...while the persisted value carries the suffix (Obsidian-resolvable).
    let raw = std::fs::read_to_string(physical).unwrap();
    assert!(
        raw.contains(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        ),
        "persisted: {raw}"
    );
    // Both the property view and the content view read back clean.
    let body = structured(call(
        &tb,
        "read_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(
        body["properties"],
        json!({ "related": "[[Agents/@/topics/rust|rust]]" })
    );
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    let content = body["content"].as_str().unwrap();
    assert!(
        content.contains("[[Agents/@/topics/rust|rust]]"),
        "content: {content}"
    );
    assert!(!content.contains("jarvis.tony"), "content: {content}");
}

#[test]
fn properties_read_strips_suffix_left_by_whole_file_write() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    seed_rust_target(&tb);
    // write_memory_note scans the whole file, so the frontmatter link is
    // persisted suffixed; the property read must still present it clean.
    let physical = seed_note(&tmp, &tb, "---\nrelated: \"[[rust]]\"\n---\nbody\n");
    let raw = std::fs::read_to_string(physical).unwrap();
    assert!(
        raw.contains(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        ),
        "persisted: {raw}"
    );
    let body = structured(call(
        &tb,
        "read_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(
        body["properties"],
        json!({ "related": "[[Agents/@/topics/rust|rust]]" })
    );
}

#[test]
fn properties_update_shared_note_linking_own_scope_is_refused_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readwrite);
    seed_rust_target(&tb);
    let content = "---\nstatus: draft\n---\nx\n";
    write_outside(&tmp, "Actions/release.md", content);
    assert_code(
        call(
            &tb,
            "update_note_properties",
            json!({
                "agent":"jarvis","user":"tony","path":"Actions/release.md",
                "properties_json": json!({ "related": "[[Agents/@/topics/rust|rust]]" }).to_string(),
            }),
        ),
        "write_denied",
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("Actions/release.md")).unwrap(),
        content
    );
}

#[test]
fn properties_update_shared_target_stays_clean_on_disk() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "shared");
    let physical = seed_note(&tmp, &tb, "body\n");
    call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": json!({ "related": "[[/Actions/release]]" }).to_string(),
        }),
    )
    .unwrap();
    let raw = std::fs::read_to_string(physical).unwrap();
    assert!(raw.contains("[[Actions/release]]"), "persisted: {raw}");
    assert!(!raw.contains("jarvis.tony"), "persisted: {raw}");
}

#[test]
fn properties_update_dangling_and_non_string_verbatim_nested_transformed() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    seed_rust_target(&tb);
    let physical = seed_note(&tmp, &tb, "body\n");
    let clean = json!({
        "links": ["[[Agents/@/topics/rust|rust]]", { "see": "[[Agents/@/topics/rust|rust]]" }],
        "ghost": "[[Agents/@/not-yet-created]]",
        "priority": 2,
    });
    let body = structured(call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "properties_json": clean.to_string(),
        }),
    ));
    // The response echoes the clean forms verbatim.
    assert_eq!(body["properties"], clean);
    // Nested string values are transformed on disk; dangling and non-string
    // values are persisted verbatim.
    let raw = std::fs::read_to_string(physical).unwrap();
    assert_eq!(
        raw.matches(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        )
        .count(),
        2,
        "persisted: {raw}"
    );
    assert!(
        raw.contains("[[Agents/@/not-yet-created]]"),
        "persisted: {raw}"
    );
    assert!(raw.contains("priority: 2"), "persisted: {raw}");
    // Reading back presents the same clean nested tree.
    let body = structured(call(
        &tb,
        "read_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
    ));
    assert_eq!(body["properties"], clean);
}

#[cfg(feature = "recall-tantivy")]
#[test]
fn properties_update_is_immediately_recallable_via_filters() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_toolbox(&tmp, RecallBackendKind::Tantivy);
    call(
        &tb,
        "write_memory_note",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/task.md",
            "content":"---\nstatus: draft\n---\nShip the feature.\n",
        }),
    )
    .unwrap();
    let filters = json!([{ "key": "status", "op": "eq", "value": "done" }]);
    // First query builds the index; the draft note does not match.
    let body = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","filters":filters}),
    ));
    assert_eq!(body["hits"], json!([]));
    // With the watcher off and the index frozen-fresh, only the synchronous
    // recall_on_write can make the updated value visible.
    call(
        &tb,
        "update_note_properties",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/task.md",
            "properties_json": json!({ "status": "done" }).to_string(),
        }),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","filters":filters}),
    ));
    let paths: Vec<&str> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["Agents/@/topics/task.md"]);
}

// --- whitelisted root files ---

#[test]
fn non_whitelisted_root_files_are_rejected_while_core_files_are_writable() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for f in ["INDEX.md", "TODO.md", "random.md"] {
        let error = call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/{f}"),"content":"x"}),
        )
        .unwrap_err();
        assert_eq!(error.code().as_str(), "path_not_permitted");
        assert!(error.to_string().contains("under 'Agents/@/'"), "{error}");
        assert!(!common::note(tmp.path(), &format!("Agents/@jarvis.tony/{f}")).exists());
    }
    for f in ["MEMORY.md", "USER.md", "PERSONA.md", "HEARTBEAT.md"] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/{f}"),"content":"ok"}),
        )
        .unwrap();
    }
}

#[test]
fn edit_root_core_file_succeeds_and_enforces_line_caps() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/MEMORY.md","content":"alpha beta"}),
    )
    .unwrap();
    call(
        &tb,
        "edit_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/MEMORY.md","search_string":"beta","replace_string":"BETA"}),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/MEMORY.md")).unwrap(),
        "alpha BETA"
    );
    // Editing RULES.md past its 40-line cap is rejected and leaves the file unchanged.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/RULES.md","content":"rule\n"}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "edit_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/RULES.md","search_string":"rule","replace_string":"r\n".repeat(41)}),
        ),
        "invalid_argument",
    );
    assert_eq!(
        std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/RULES.md")).unwrap(),
        "rule\n"
    );
}

#[test]
fn delete_root_core_file_is_rejected_and_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/PERSONA.md","content":"soul"}),
    )
    .unwrap();
    assert_code(
        call(
            &tb,
            "delete_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/PERSONA.md"}),
        ),
        "path_not_permitted",
    );
    assert!(common::note(tmp.path(), "Agents/@jarvis.tony/PERSONA.md").exists());
}

#[test]
fn subfolder_write_edit_delete_inside_agents_are_allowed() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    // Write under a subfolder succeeds.
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/auth/jwt.md","content":"alpha beta"}),
    )
    .unwrap();
    // Edit succeeds.
    call(
        &tb,
        "edit_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/auth/jwt.md","search_string":"beta","replace_string":"BETA"}),
    )
    .unwrap();
    // Delete succeeds.
    let body = structured(call(
        &tb,
        "delete_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/auth/jwt.md"}),
    ));
    assert_eq!(body["deleted"], true);
}

#[test]
fn outside_region_policy_behavior_is_unaffected_by_root_rule() {
    let tmp = TempDir::new().unwrap();
    // Under namespaced policy, writes outside the agents folder stay write_denied
    // (the root rule only governs inside the agents folder).
    let tb = default_tb(&tmp);
    write_outside(&tmp, "Actions/release.md", "orig");
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Actions/release.md","content":"new"}),
        ),
        "write_denied",
    );
}

// --- load_session_context ---

#[test]
fn load_session_context_all_present() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/PERSONA.md","content":"BODY-persona"},
            {"path":"Agents/@/PROMPT.md","content":"BODY-prompt"},
            {"path":"Agents/@/RULES.md","content":"BODY-rules"},
            {"path":"Agents/@/USER.md","content":"BODY-user"},
            {"path":"Agents/@/MEMORY.md","content":"BODY-memory"},
        ]}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "load_session_context",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let rendered = body["rendered"].as_str().unwrap();
    assert!(rendered.contains("BODY-persona"));
    assert!(rendered.contains("BODY-memory"));
    assert!(!rendered.contains("# Memory Layout"));
    assert_eq!(body["missing"].as_array().unwrap().len(), 0);

    // Optional `include_layout: true` appends the layout document.
    let with_layout = structured(call(
        &tb,
        "load_session_context",
        json!({"agent":"jarvis","user":"tony","include_layout":true}),
    ));
    let rendered_with_layout = with_layout["rendered"].as_str().unwrap();
    assert!(rendered_with_layout.contains("BODY-persona"));
    assert!(rendered_with_layout.contains("# Memory Layout"));
}

#[test]
fn load_session_context_some_missing() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/PERSONA.md","content":"p"},
            {"path":"Agents/@/RULES.md","content":"r"},
        ]}),
    )
    .unwrap();
    let body = structured(call(
        &tb,
        "load_session_context",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    let rendered = body["rendered"].as_str().unwrap();
    // Present file is substituted; absent ones show the missing sentinel.
    assert!(rendered.contains('p'));
    assert!(rendered.contains("(not yet recorded"));
    let missing: Vec<&str> = body["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        missing.contains(&"PROMPT.md")
            && missing.contains(&"USER.md")
            && missing.contains(&"MEMORY.md")
    );
}

#[test]
fn load_session_context_rejects_extra_args() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "load_session_context",
            json!({"agent":"jarvis","user":"tony","path":"x"}),
        ),
        "invalid_argument",
    );
    assert_code(
        call(
            &tb,
            "load_session_context",
            json!({"agent":"jarvis","user":"tony","which":"persona"}),
        ),
        "invalid_argument",
    );
}

// --- core foundational files via generic writes ---

#[test]
fn core_root_writes_each_foundational_file_and_heartbeat() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for file in [
        "PERSONA.md",
        "PROMPT.md",
        "RULES.md",
        "USER.md",
        "MEMORY.md",
        "HEARTBEAT.md",
    ] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/{file}"),"content":file}),
        )
        .unwrap();
        let physical = common::note(tmp.path(), &format!("Agents/@jarvis.tony/{file}"));
        assert_eq!(std::fs::read_to_string(physical).unwrap(), file);
    }
}

#[test]
fn core_root_under_readonly_is_denied() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readonly);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/PERSONA.md","content":"x"}),
        ),
        "write_denied",
    );
}

#[test]
fn core_root_line_caps_are_enforced_and_unchanged_on_error() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for (file, cap) in [("RULES.md", 40), ("USER.md", 100), ("MEMORY.md", 200)] {
        let within = "line\n".repeat(cap);
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/{file}"),"content":within}),
        )
        .unwrap();
        let over = "line\n".repeat(cap + 1);
        let err = call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/{file}"),"content":over}),
        )
        .unwrap_err();
        assert_eq!(err.code().as_str(), "invalid_argument");
        assert!(err.to_string().contains(&cap.to_string()), "got: {err}");
        let physical = common::note(tmp.path(), &format!("Agents/@jarvis.tony/{file}"));
        assert_eq!(std::fs::read_to_string(physical).unwrap(), within);
    }
}

#[test]
fn core_root_batch_over_cap_rejects_whole_batch_unchanged() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let over_cap = "line\n".repeat(41);
    let err = call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/PERSONA.md","content":"soul"},
            {"path":"Agents/@/RULES.md","content":over_cap},
        ]}),
    )
    .unwrap_err();
    assert_eq!(err.code().as_str(), "invalid_argument");
    assert!(err.to_string().contains("40"), "message: {err}");
    for rel in [
        "Agents/@jarvis.tony/PERSONA.md",
        "Agents/@jarvis.tony/RULES.md",
    ] {
        assert!(
            !common::note(tmp.path(), rel).exists(),
            "{rel} must not exist"
        );
    }
}

#[test]
fn core_root_memory_link_persists_suffixed_and_renders_clean() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"seed"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/MEMORY.md","content":"see [[rust]]"}),
    )
    .unwrap();
    let raw =
        std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/MEMORY.md")).unwrap();
    assert_eq!(
        raw,
        "see [[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
    );
    let body = structured(call(
        &tb,
        "load_session_context",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    assert!(
        body["rendered"]
            .as_str()
            .unwrap()
            .contains("see [[Agents/@/topics/rust|rust]]")
    );
}

#[test]
fn write_denied_outside_agents_suggests_agents_prefix() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let err = call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"topics/rust.md","content":"x"}),
    )
    .unwrap_err();
    assert_eq!(err.code().as_str(), "write_denied");
    assert!(
        err.to_string().contains("Agents/@/topics/rust.md"),
        "message should suggest prefix: {err}"
    );
}

// --- append_diary_entry ---

#[test]
fn diary_creates_then_appends() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "append_diary_entry",
        json!({"agent":"jarvis","user":"tony","content":"first"}),
    )
    .unwrap();
    call(
        &tb,
        "append_diary_entry",
        json!({"agent":"jarvis","user":"tony","content":"second"}),
    )
    .unwrap();
    // Find the single diary file under the scope dir.
    let diary_dir = tmp.path().join("Agents/@jarvis.tony/diary");
    let file = std::fs::read_dir(&diary_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = std::fs::read_to_string(file).unwrap();
    // A newly created diary file opens with a `# <YYYY-MM-DD>` H1.
    assert!(contents.starts_with("# "));
    let first_line = contents.lines().next().unwrap();
    assert_eq!(first_line.len(), "# 2026-01-01".len());
    assert!(contents.contains("first"));
    assert!(contents.contains("second"));
    // Two timestamped sections beneath the H1.
    assert_eq!(contents.matches("\n## ").count(), 2);
}

#[test]
fn diary_entry_with_title_uses_em_dash_heading() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "append_diary_entry",
        json!({"agent":"jarvis","user":"tony","content":"body","title":"Task pickup"}),
    )
    .unwrap();
    let diary_dir = tmp.path().join("Agents/@jarvis.tony/diary");
    let file = std::fs::read_dir(&diary_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = std::fs::read_to_string(file).unwrap();
    assert!(contents.contains(" — Task pickup\n"));
}

#[test]
fn diary_title_links_are_stored_like_body_links() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for (tool, args) in [
        (
            "write_memory_note",
            json!({"path":"Agents/@/topics/plan.md","content":"x"}),
        ),
        (
            "append_diary_entry",
            json!({"content":"body","title":"On [[topics/plan]]"}),
        ),
    ] {
        let mut args = args;
        args["agent"] = json!("jarvis");
        args["user"] = json!("tony");
        call(&tb, tool, args).unwrap();
    }
    let read = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/plan.md","backlinks":true}),
    ));
    assert_eq!(read["backlinks"].as_array().unwrap().len(), 1, "{read}");
}

#[test]
fn diary_entry_without_title_uses_bare_time_heading() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "append_diary_entry",
        json!({"agent":"jarvis","user":"tony","content":"body"}),
    )
    .unwrap();
    let diary_dir = tmp.path().join("Agents/@jarvis.tony/diary");
    let file = std::fs::read_dir(&diary_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = std::fs::read_to_string(file).unwrap();
    // No em-dash title separator anywhere; the heading is just `## HH:MM:SS`.
    assert!(!contents.contains(" — "));
}

#[test]
fn diary_concurrent_appends_are_serialised() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    std::thread::scope(|s| {
        for n in 0..8 {
            let tb = &tb;
            s.spawn(move || {
                call(
                    tb,
                    "append_diary_entry",
                    json!({"agent":"jarvis","user":"tony","content":format!("entry-{n}")}),
                )
                .unwrap();
            });
        }
    });
    let diary_dir = tmp.path().join("Agents/@jarvis.tony/diary");
    let file = std::fs::read_dir(&diary_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let contents = std::fs::read_to_string(file).unwrap();
    // All eight entries survive; the per-target lock prevents lost updates.
    for n in 0..8 {
        assert!(
            contents.contains(&format!("entry-{n}")),
            "missing entry-{n}"
        );
    }
}

#[test]
fn diary_rejects_path_arg() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "append_diary_entry",
            json!({"agent":"jarvis","user":"tony","content":"x","path":"y"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn diary_empty_content_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "append_diary_entry",
            json!({"agent":"jarvis","user":"tony","content":""}),
        ),
        "invalid_argument",
    );
}

// --- common tool input contract ---

#[test]
fn missing_scope_key_is_reported_by_name() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    match call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","path":"Agents/@/topics/n.md"}),
    ) {
        Err(MuninnError::MissingScope { key }) => assert_eq!(key, "user"),
        other => panic!("expected missing_scope(user), got {other:?}"),
    }
}

#[test]
fn unexpected_scope_param_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>", Policy::Namespaced);
    assert_code(
        call(
            &tb,
            "read_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn custom_scheme_keys_are_honoured() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(
        &tmp,
        "Agents",
        "<team>.<agent>.<env>.<user>",
        Policy::Namespaced,
    );
    call(&tb, "write_memory_note", json!({"team":"platform","agent":"jarvis","env":"prod","user":"tony","path":"Agents/@/topics/plan.md","content":"x"})).unwrap();
    assert!(
        common::note(
            tmp.path(),
            "Agents/@platform.jarvis.prod.tony/topics/plan.md"
        )
        .exists()
    );
}

#[test]
fn physical_scope_cannot_be_supplied_by_path() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@jarvis.tony/topics/n.md","content":"x"}),
        ),
        "path_not_permitted",
    );
}

// --- recall_memory_notes ---

#[test]
fn recall_finds_a_written_note_by_content() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"the borrow checker enforces ownership"}),
    )
    .unwrap();
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"borrow"}),
    ));
    let hits = out["hits"].as_array().unwrap();
    assert!(hits.iter().any(|h| h["path"] == "Agents/@/topics/rust.md"));
    let top = &hits[0];
    assert!(top["score"].as_f64().unwrap() > 0.0 && top["score"].as_f64().unwrap() <= 1.0);
    assert!(!top["snippets"].as_array().unwrap().is_empty());
    // Ordinary content hits carry the note's mtime as RFC 3339 UTC.
    let modified_at = top["modified_at"].as_str().expect("modified_at");
    assert!(chrono::DateTime::parse_from_rfc3339(modified_at).is_ok());
}

/// Set a note's mtime to the instant named by an RFC 3339 string.
fn set_mtime(tmp: &TempDir, rel: &str, rfc3339: &str) {
    let t: std::time::SystemTime = chrono::DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .into();
    std::fs::OpenOptions::new()
        .write(true)
        .open(common::note(tmp.path(), rel))
        .unwrap()
        .set_modified(t)
        .unwrap();
}

#[test]
fn recall_time_only_returns_recent_notes_in_recency_order() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    for (name, body) in [("old", "alpha"), ("new", "beta")] {
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":format!("Agents/@/topics/{name}.md"),"content":body}),
        )
        .unwrap();
    }
    set_mtime(
        &tmp,
        "Agents/@jarvis.tony/topics/old.md",
        "2026-06-01T00:00:00Z",
    );
    set_mtime(
        &tmp,
        "Agents/@jarvis.tony/topics/new.md",
        "2026-06-02T00:00:00Z",
    );

    // A bound equal to the older mtime is inclusive (half-open interval).
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","modified_after":"2026-06-01T00:00:00Z"}),
    ));
    let hits = out["hits"].as_array().unwrap();
    let paths: Vec<&str> = hits.iter().map(|h| h["path"].as_str().unwrap()).collect();
    assert_eq!(
        paths,
        vec!["Agents/@/topics/new.md", "Agents/@/topics/old.md"]
    );
    for hit in hits {
        assert_eq!(hit["score"], 1.0);
        assert!(hit["snippets"].as_array().unwrap().is_empty());
    }
    assert_eq!(hits[0]["modified_at"], "2026-06-02T00:00:00Z");

    // A `modified_before` equal to the newer mtime excludes it.
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","modified_before":"2026-06-02T00:00:00Z"}),
    ));
    let paths: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["Agents/@/topics/old.md"]);
}

#[test]
fn recall_date_only_bound_respects_configured_timezone() {
    // 20:00 UTC on June 9 is already June 10 in Asia/Taipei (UTC+8).
    let write_note = |tb: &Toolbox| {
        call(
            tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md","content":"x"}),
        )
        .unwrap();
    };
    let query = json!({"agent":"jarvis","user":"tony","modified_after":"2026-06-10"});

    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox_tz(&tmp, Tz::Asia__Taipei);
    write_note(&tb);
    set_mtime(
        &tmp,
        "Agents/@jarvis.tony/topics/n.md",
        "2026-06-09T20:00:00Z",
    );
    let out = structured(call(&tb, "recall_memory_notes", query.clone()));
    assert_eq!(out["hits"].as_array().unwrap().len(), 1);

    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox_tz(&tmp, Tz::UTC);
    write_note(&tb);
    set_mtime(
        &tmp,
        "Agents/@jarvis.tony/topics/n.md",
        "2026-06-09T20:00:00Z",
    );
    let out = structured(call(&tb, "recall_memory_notes", query));
    assert!(out["hits"].as_array().unwrap().is_empty());
}

#[test]
fn recall_invalid_time_bound_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    assert_code(
        call(
            &tb,
            "recall_memory_notes",
            json!({"agent":"jarvis","user":"tony","modified_after":"last tuesday"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn recall_does_not_cross_scope_boundaries() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/a.md","content":"shared keyword zebra"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"sam","path":"Agents/@/topics/b.md","content":"shared keyword zebra"}),
    )
    .unwrap();
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"zebra"}),
    ));
    let hits = out["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["path"], "Agents/@/topics/a.md");
}

#[test]
fn recall_requires_a_content_or_time_predicate() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    assert_code(
        call(
            &tb,
            "recall_memory_notes",
            json!({"agent":"jarvis","user":"tony"}),
        ),
        "invalid_argument",
    );
}

#[test]
fn recall_empty_filters_array_does_not_count_as_a_predicate() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    assert_code(
        call(
            &tb,
            "recall_memory_notes",
            json!({"agent":"jarvis","user":"tony","filters":[]}),
        ),
        "invalid_argument",
    );
}

#[test]
fn recall_property_filters_are_unsupported_on_simple_backend() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    assert_code(
        call(
            &tb,
            "recall_memory_notes",
            json!({
                "agent":"jarvis","user":"tony",
                "filters":[{"key":"tag","op":"eq","value":"rust"}]
            }),
        ),
        "unsupported",
    );
}

#[test]
fn recall_matches_clean_link_form_not_scope_idents() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    seed_rust_target(&tb);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"see [[rust]] for ownership"}),
    )
    .unwrap();
    // The persisted form carries the suffix...
    let raw = std::fs::read_to_string(common::note(
        tmp.path(),
        "Agents/@jarvis.tony/notes/memo.md",
    ))
    .unwrap();
    assert!(
        raw.contains(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        ),
        "persisted: {raw}"
    );
    // ...but recall indexes the clean read view: a regex for the clean form
    // hits, and the snippet carries no scope suffix.
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","regex":r"\[\[Agents/@/topics/rust\|rust\]\]"}),
    ));
    let hits = out["hits"].as_array().unwrap();
    let hit = hits
        .iter()
        .find(|h| h["path"] == "Agents/@/notes/memo.md")
        .expect("clean-form regex hit");
    let snippets: Vec<&str> = hit["snippets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert_eq!(
        snippets,
        vec!["see [[Agents/@/topics/rust|rust]] for ownership"]
    );
    // Scope idents occur only in stored link suffixes and are not content.
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"tony"}),
    ));
    assert_eq!(out["hits"], json!([]));
}

#[cfg(feature = "recall-tantivy")]
#[test]
fn tantivy_recall_matches_clean_forms_after_suffixed_write() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_toolbox(&tmp, RecallBackendKind::Tantivy);
    seed_rust_target(&tb);
    // Build the index before the write, so the note below enters it through
    // the synchronous own-write hook (the index is frozen-fresh otherwise).
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"tony"}),
    ));
    assert_eq!(out["hits"], json!([]));
    call(
        &tb,
        "write_memory_note",
        json!({
            "agent":"jarvis","user":"tony","path":"Agents/@/topics/n.md",
            "content":"---\nrelated: \"[[rust]]\"\n---\nsee [[rust]] for ownership\n",
        }),
    )
    .unwrap();
    // Both the property value and the body link persist suffixed.
    let raw = std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/topics/n.md"))
        .unwrap();
    assert_eq!(
        raw.matches(
            &"[[rust.id|rust]]".replace("rust.id", &common::stem(tmp.path(), "topics/rust"))
        )
        .count(),
        2,
        "persisted: {raw}"
    );
    // A regex for the clean link form hits, with a clean snippet.
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","regex":r"\[\[Agents/@/topics/rust\|rust\]\]"}),
    ));
    let hit = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["path"] == "Agents/@/topics/n.md")
        .expect("clean-form regex hit")
        .clone();
    assert_eq!(
        hit["snippets"],
        json!(["see [[Agents/@/topics/rust|rust]] for ownership"])
    );
    // An `eq` filter on the clean property value matches the suffixed note.
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({
            "agent":"jarvis","user":"tony",
            "filters":[{"key":"related","op":"eq","value":"[[Agents/@/topics/rust|rust]]"}]
        }),
    ));
    let paths: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"Agents/@/topics/n.md"), "paths: {paths:?}");
    // BM25 never tokenizes scope idents out of stored link suffixes.
    let out = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"tony"}),
    ));
    assert_eq!(out["hits"], json!([]));
}

#[test]
fn recall_tool_absent_when_backend_off() {
    // The default `toolbox` helper builds with recall disabled (None).
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    assert!(
        tb.list_tools()
            .iter()
            .all(|t| t.name != "recall_memory_notes")
    );
}

// --- write-path → backlink round trips (index maintenance on server writes) ---

/// A toolbox whose backlink index never goes stale on its own (hour-long
/// freshness, no watcher started): after the initial warm build, only the
/// server's own write notifications can update the reverse index — so a
/// write-then-backlink round trip proves the write path notified the engine.
fn frozen_backlink_toolbox(tmp: &TempDir) -> Toolbox {
    let mk = || {
        PathResolver::new(
            tmp.path().canonicalize().unwrap(),
            Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>.<user>").unwrap(),
        )
    };
    let storage = {
        let resolver = mk();
        let locks = std::sync::Arc::new(
            muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
        );
        Storage::new(resolver, true, false, &[], locks)
    };
    Toolbox::new(
        storage,
        Policy::Namespaced,
        Tz::UTC,
        TemplatePaths {
            session_context: tmp.path().join("AGENT_SESSION_CONTEXT.md"),
            session_bootstrap: tmp.path().join("AGENT_SESSION_BOOTSTRAP.md"),
            memory_layout: tmp.path().join("AGENT_MEMORY_LAYOUT.md"),
            memory_conventions: tmp.path().join("AGENT_MEMORY_CONVENTIONS.md"),
        },
        None,
        backlink_engine(
            tmp,
            "Agents",
            "<agent>.<user>",
            Policy::Namespaced,
            Duration::from_secs(3600),
        ),
    )
}

/// [`frozen_backlink_toolbox`] with a writable shared region.
fn frozen_backlink_toolbox_readwrite(tmp: &TempDir) -> Toolbox {
    let mk = || {
        PathResolver::new(
            tmp.path().canonicalize().unwrap(),
            Utf8PathBuf::from("Agents"),
            Scheme::parse("<agent>.<user>").unwrap(),
        )
    };
    let storage = {
        let resolver = mk();
        let locks = std::sync::Arc::new(
            muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
        );
        Storage::new(resolver, true, false, &[], locks)
    };
    Toolbox::new(
        storage,
        Policy::Readwrite,
        Tz::UTC,
        TemplatePaths {
            session_context: tmp.path().join("AGENT_SESSION_CONTEXT.md"),
            session_bootstrap: tmp.path().join("AGENT_SESSION_BOOTSTRAP.md"),
            memory_layout: tmp.path().join("AGENT_MEMORY_LAYOUT.md"),
            memory_conventions: tmp.path().join("AGENT_MEMORY_CONVENTIONS.md"),
        },
        None,
        backlink_engine(
            tmp,
            "Agents",
            "<agent>.<user>",
            Policy::Readwrite,
            Duration::from_secs(3600),
        ),
    )
}

/// Write the target note, then warm the backlink engine, so only the tested
/// write can have added the link to the index.
fn frozen_tb_with_target(tmp: &TempDir) -> Toolbox {
    let tb = frozen_backlink_toolbox(tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"the rust note"}),
    )
    .unwrap();
    tb.backlink_engine().warm();
    tb
}

/// The backlinks of `Agents/@/topics/rust.md` for jarvis.tony.
fn rust_backlinks(tb: &Toolbox) -> Value {
    structured(call(
        tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true}),
    ))["backlinks"]
        .clone()
}

#[test]
fn write_memory_note_then_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"see [[rust]]"}),
    )
    .unwrap();
    assert_eq!(rust_backlinks(&tb), json!(["Agents/@/notes/memo.md"]));
}

#[test]
fn write_memory_notes_batch_then_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "write_memory_notes",
        json!({"agent":"jarvis","user":"tony","notes":[
            {"path":"Agents/@/notes/a.md","content":"see [[rust]]"},
            {"path":"Agents/@/notes/b.md","content":"see [[a]] and [[rust]]"},
        ]}),
    )
    .unwrap();
    // Both batch entries link the target; b's link to a (created by the same
    // batch) resolved because a's write was indexed before b's was computed.
    assert_eq!(
        rust_backlinks(&tb),
        json!(["Agents/@/notes/a.md", "Agents/@/notes/b.md"])
    );
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/a.md","backlinks":true}),
    ));
    assert_eq!(body["backlinks"], json!(["Agents/@/notes/b.md"]));
}

#[test]
fn edit_memory_note_adds_and_removes_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"no link"}),
    )
    .unwrap();
    tb.backlink_engine().warm();

    // Editing a link in adds the referrer.
    call(
        &tb,
        "edit_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md",
               "search_string":"no link","replace_string":"see [[rust]]"}),
    )
    .unwrap();
    assert_eq!(rust_backlinks(&tb), json!(["Agents/@/notes/memo.md"]));

    // Editing it back out removes the referrer.
    call(
        &tb,
        "edit_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md",
               "search_string":"see [[Agents/@/topics/rust|rust]]","replace_string":"no link"}),
    )
    .unwrap();
    assert_eq!(rust_backlinks(&tb), json!([]));
}

#[test]
fn update_note_properties_link_counts_toward_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"no body links"}),
    )
    .unwrap();
    tb.backlink_engine().warm();
    call(
        &tb,
        "update_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md",
               "properties_json": json!({ "related": "[[Agents/@/topics/rust|rust]]" }).to_string()}),
    )
    .unwrap();
    assert_eq!(rust_backlinks(&tb), json!(["Agents/@/notes/memo.md"]));
}

#[test]
fn append_diary_entry_then_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "append_diary_entry",
        json!({"agent":"jarvis","user":"tony","content":"worked on [[rust]] today"}),
    )
    .unwrap();
    let backlinks = rust_backlinks(&tb);
    let arr = backlinks.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert!(
        arr[0].as_str().unwrap().starts_with("Agents/@/diary/"),
        "expected the diary entry as referrer, got {arr:?}"
    );
}

#[test]
fn rename_memory_note_moves_backlinks_to_the_destination() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"see [[rust]]"}),
    )
    .unwrap();
    tb.backlink_engine().warm();

    call(
        &tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","new_path":"Agents/@/topics/rust-lang.md"}),
    )
    .unwrap();

    // Discovery used the index, the referrer was rewritten, and the index moved
    // the edge to the destination.
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust-lang.md","backlinks":true}),
    ));
    assert_eq!(body["backlinks"], json!(["Agents/@/notes/memo.md"]));
    // The source path no longer exists; its old index entry is gone.
    let err = call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true}),
    );
    assert_code(err, "not_found");
}

#[test]
fn delete_memory_note_removes_the_referrer_from_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_tb_with_target(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md","content":"see [[rust]]"}),
    )
    .unwrap();
    tb.backlink_engine().warm();
    assert_eq!(rust_backlinks(&tb), json!(["Agents/@/notes/memo.md"]));

    call(
        &tb,
        "delete_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/notes/memo.md"}),
    )
    .unwrap();
    assert_eq!(rust_backlinks(&tb), json!([]));
}

#[test]
fn shared_region_write_updates_backlinks() {
    let tmp = TempDir::new().unwrap();
    let tb = frozen_backlink_toolbox_readwrite(&tmp);
    // A shared target: a shared note may link it (shared → shared carries no
    // suffix, so the cross-scope leak guard does not fire).
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Lang/rust.md","content":"the shared rust note"}),
    )
    .unwrap();
    tb.backlink_engine().warm();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Actions/release.md","content":"tracks [[rust]]"}),
    )
    .unwrap();
    // The shared write updated the resident scope's index synchronously.
    let body = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Lang/rust.md","backlinks":true}),
    ));
    assert_eq!(body["backlinks"], json!(["Actions/release.md"]));
}

// --- collaboration brief ---

fn brief_update(
    tb: &Toolbox,
    content: &str,
    version: Option<&str>,
) -> Result<CallToolResult, MuninnError> {
    call(
        tb,
        "write_memory_note",
        json!({"agent":"jarvis", "user":"tony", "path":"Agents/@/AGENTS.md", "content":content, "expected_version":version, "expected_absent":version.is_none()}),
    )
}

#[test]
fn brief_versions_round_trip_and_conflicts_are_structured_errors() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let created = structured(brief_update(&tb, "first\nsecond\n", None));
    assert_eq!(created["bytes_written"], 13);
    let version = created["version"].as_str().unwrap();
    let read = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis", "user":"tony", "path":"Agents/@/AGENTS.md", "include_version":true, "offset":2, "limit":1, "backlinks":true}),
    ));
    assert_eq!(read["content"], "second\n");
    assert_eq!(read["version"], version);
    assert_eq!(read["total_lines"], 2);
    assert_eq!(read["backlinks"], json!([]));
    let normal = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis", "user":"tony", "path":"Agents/@/AGENTS.md"}),
    ));
    assert_eq!(normal, json!({"content":"first\nsecond\n"}));
    let updated = structured(brief_update(&tb, "replacement", Some(version)));
    assert_ne!(updated["version"], version);
    for result in [
        brief_update(&tb, "lost", Some(version)),
        brief_update(&tb, "lost", None),
    ] {
        let error = result.unwrap_err().into_tool_result();
        assert_eq!(error.is_error, Some(true));
        assert_eq!(error.structured_content.unwrap()["code"], "conflict");
    }
    assert_eq!(
        std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/AGENTS.md")).unwrap(),
        "replacement"
    );
}

#[test]
fn brief_preconditions_are_required_and_unambiguous() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    for precondition in [
        json!({}),
        json!({"expected_version":null}),
        json!({"expected_absent":false}),
        json!({"expected_version":""}),
        json!({"expected_version":"  "}),
        json!({"expected_version":"v1", "expected_absent":true}),
        json!({"expected_absent":"true"}),
        json!({"expected_version":7}),
    ] {
        let mut args =
            json!({"agent":"jarvis", "user":"tony", "path":"Agents/@/AGENTS.md", "content":"lost"});
        args.as_object_mut()
            .unwrap()
            .extend(precondition.as_object().unwrap().clone());
        assert_code(call(&tb, "write_memory_note", args), "invalid_argument");
    }
    assert_code(brief_update(&tb, "lost", Some("v1")), "conflict");
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/AGENTS.md").exists());
}

#[test]
fn brief_bounds_count_utf8_and_preserve_the_existing_file() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let created = structured(brief_update(&tb, &"x\n".repeat(200), None));
    let version = created["version"].as_str().unwrap();
    for content in ["x\n".repeat(201), "字".repeat(21846)] {
        assert_code(
            brief_update(&tb, &content, Some(version)),
            "invalid_argument",
        );
    }
    let content = "x".repeat(65536);
    let updated = structured(brief_update(&tb, &content, Some(version)));
    assert_eq!(updated["bytes_written"], 65536);
    assert_eq!(
        std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/AGENTS.md")).unwrap(),
        content
    );
}

#[test]
fn brief_wikilinks_version_the_stored_snapshot_and_update_indexes() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/decision.md","content":"a decision"})).unwrap();
    let created = structured(brief_update(&tb, "confirmed [[decision]]", None));
    let stored =
        std::fs::read_to_string(common::note(tmp.path(), "Agents/@jarvis.tony/AGENTS.md")).unwrap();
    assert!(stored.contains(&common::stem(tmp.path(), "topics/decision")));
    assert_ne!(
        created["version"],
        muninn::storage::content_version(stored.as_bytes())
    );
    let read = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/AGENTS.md","include_version":true}),
    ));
    assert_eq!(
        read["content"],
        "confirmed [[Agents/@/topics/decision|decision]]"
    );
    assert_eq!(read["version"], created["version"]);
    let backlinks = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/decision.md","backlinks":true}),
    ));
    assert_eq!(backlinks["backlinks"], json!(["Agents/@/AGENTS.md"]));
    let recall = structured(call(
        &tb,
        "recall_memory_notes",
        json!({"agent":"jarvis","user":"tony","query":"confirmed", "filters":[]}),
    ));
    assert!(recall.to_string().contains("Agents/@/AGENTS.md"));
    structured(brief_update(&tb, "removed", created["version"].as_str()));
    let backlinks = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/decision.md","backlinks":true}),
    ));
    assert_eq!(backlinks["backlinks"], json!([]));
}

#[test]
fn brief_expanded_byte_cap_is_checked_before_persisting() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/a.md","content":"target"}),
    )
    .unwrap();
    let content = format!("{}[[topics/a]]", "x".repeat(65520));
    assert!(content.len() <= 65536);
    assert_code(brief_update(&tb, &content, None), "invalid_argument");
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/AGENTS.md").exists());
}

#[test]
fn brief_obeys_scope_grants_policy_visibility_and_configured_agents_folder() {
    let tmp = TempDir::new().unwrap();
    let readonly = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readonly);
    assert_code(brief_update(&readonly, "lost", None), "write_denied");
    let tb = default_tb(&tmp);
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis", "path":"Agents/@/AGENTS.md", "content":"lost", "expected_absent":true}),
        ),
        "missing_scope",
    );
    let grant = Grant::Entries(Arc::new(vec![]));
    let args = json!({"agent":"jarvis","user":"tony","path":"Agents/@/AGENTS.md","content":"lost","expected_absent":true});
    assert_code(
        tb.call("write_memory_note", args.as_object().unwrap(), &grant)
            .unwrap(),
        "scope_denied",
    );
    write_outside(&tmp, ".ignore", "Agents/**/AGENTS.*.md\n");
    assert_code(brief_update(&tb, "lost", None), "path_not_permitted");
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Memory", "<agent>.<user>", Policy::Namespaced);
    structured(call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Memory/@/AGENTS.md","content":"root brief","expected_absent":true}),
    ));
    assert_eq!(
        std::fs::read_to_string(common::note(tmp.path(), "Memory/@jarvis.tony/AGENTS.md")).unwrap(),
        "root brief"
    );
}

#[test]
fn brief_unversioned_and_destructive_mutations_are_refused_while_versioned_edit_and_props_succeed()
{
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    call(&tb, "write_memory_note", json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/decision.md","content":"decision"})).unwrap();
    let created = structured(brief_update(&tb, "[[topics/decision]]", None));
    let mut version = created["version"].as_str().unwrap().to_string();

    // Unversioned writes, appends, batch writes, edits, and property updates fail with invalid_argument.
    for (tool, fields) in [
        (
            "write_memory_note",
            json!({"path":"Agents/@/AGENTS.md","content":"lost"}),
        ),
        (
            "write_memory_note",
            json!({"path":"Agents/@/AGENTS.md","content":"lost","append":true}),
        ),
        (
            "write_memory_notes",
            json!({"notes":[{"path":"Agents/@/topics/untouched.md","content":"lost"},{"path":"Agents/@/AGENTS.md","content":"lost"}]}),
        ),
        (
            "edit_memory_note",
            json!({"path":"Agents/@/AGENTS.md","search_string":"decision","replace_string":"lost"}),
        ),
        (
            "update_note_properties",
            json!({"path":"Agents/@/AGENTS.md","properties_json":"{}"}),
        ),
    ] {
        let mut args = json!({"agent":"jarvis","user":"tony"});
        args.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert_code(call(&tb, tool, args), "invalid_argument");
    }

    // Delete, rename, and indirect rename touching AGENTS.md fail with path_not_permitted.
    for (tool, fields) in [
        ("delete_memory_note", json!({"path":"Agents/@/AGENTS.md"})),
        (
            "rename_memory_note",
            json!({"path":"Agents/@/AGENTS.md","new_path":"Agents/@/topics/moved.md"}),
        ),
        (
            "rename_memory_note",
            json!({"path":"Agents/@/topics/decision.md","new_path":"Agents/@/AGENTS.md"}),
        ),
        (
            "rename_memory_note",
            json!({"path":"Agents/@/topics/decision.md","new_path":"Agents/@/topics/moved.md"}),
        ),
    ] {
        let mut args = json!({"agent":"jarvis","user":"tony"});
        args.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert_code(call(&tb, tool, args), "path_not_permitted");
    }

    assert!(common::note(tmp.path(), "Agents/@jarvis.tony/topics/decision.md").is_file());
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/moved.md").exists());
    assert!(!common::note(tmp.path(), "Agents/@jarvis.tony/topics/untouched.md").exists());

    // Versioned edit_memory_note and update_note_properties succeed and advance version.
    let edited = structured(call(
        &tb,
        "edit_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/AGENTS.md","search_string":"[[Agents/@/topics/decision|decision]]","replace_string":"[[decision]] updated","expected_version":version}),
    ));
    version = edited["version"].as_str().unwrap().to_string();
    let props = structured(call(
        &tb,
        "update_note_properties",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/AGENTS.md","properties_json":json!({"owner":"tony"}).to_string(),"expected_version":version}),
    ));
    assert_eq!(props["properties"], json!({"owner":"tony"}));
    assert_ne!(props["version"].as_str().unwrap(), version);
}

#[test]
fn brief_remains_optional_and_scope_isolated() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let args = json!({"agent":"jarvis","user":"tony"});
    let before = structured(call(&tb, "load_session_context", args.clone()));
    structured(brief_update(&tb, "private brief marker", None));
    let after = structured(call(&tb, "load_session_context", args));
    assert_eq!(before, after);
    assert_eq!(after["missing"].as_array().unwrap().len(), 5);
    assert!(
        !after["rendered"]
            .as_str()
            .unwrap()
            .contains("private brief marker")
    );
    assert_code(
        call(
            &tb,
            "read_memory_note",
            json!({"agent":"jarvis","user":"sam","path":"Agents/@/AGENTS.md","include_version":true}),
        ),
        "not_found",
    );
    let listed = structured(call(
        &tb,
        "list_memory_notes",
        json!({"agent":"jarvis","user":"tony"}),
    ));
    assert_eq!(listed["items"], json!(["Agents/@/AGENTS.md"]));
}

#[cfg(unix)]
#[test]
fn brief_directory_alias_cannot_bypass_conditional_updates() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    structured(brief_update(&tb, "protected", None));
    let scope_root = tmp.path().join("Agents/@jarvis.tony");
    std::os::unix::fs::symlink(&scope_root, scope_root.join("alias")).unwrap();
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/alias/AGENTS.md","content":"lost"}),
        ),
        "path_escapes_root",
    );
    assert_code(
        call(
            &tb,
            "write_memory_note",
            json!({"agent":"jarvis","user":"tony","path":"Agents/@/alias/INDEX.md","content":"lost"}),
        ),
        "path_escapes_root",
    );
    assert_eq!(
        std::fs::read_to_string(common::note(&scope_root, "AGENTS.md")).unwrap(),
        "protected"
    );
}

fn write_note(tb: &Toolbox, path: &str) {
    call(
        tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":path,"content":"x"}),
    )
    .unwrap();
}

fn delete_note(tb: &Toolbox, path: &str) -> Value {
    structured(call(
        tb,
        "delete_memory_note",
        json!({"agent":"jarvis","user":"tony","path":path}),
    ))
}

#[test]
fn delete_last_note_removes_emptied_folders() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/projects/old/notes.md");
    let body = delete_note(&tb, "Agents/@/projects/old/notes.md");
    assert_eq!(
        body,
        json!({"deleted": true, "removed_dirs": ["Agents/@/projects/old", "Agents/@/projects"]})
    );
    let scope_root = tmp.path().join("Agents/@jarvis.tony");
    assert!(scope_root.is_dir());
    assert!(!scope_root.join("projects").exists());
}

#[test]
fn delete_cleanup_stops_at_non_empty_ancestor() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/projects/old/notes.md");
    write_note(&tb, "Agents/@/projects/todo.md");
    let body = delete_note(&tb, "Agents/@/projects/old/notes.md");
    assert_eq!(body["removed_dirs"], json!(["Agents/@/projects/old"]));
}

#[test]
fn delete_keeps_folder_with_hidden_or_ignored_leftover() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/projects/notes.md");
    let dir = tmp.path().join("Agents/@jarvis.tony/projects");
    std::fs::write(dir.join(".DS_Store"), b"").unwrap();
    let body = delete_note(&tb, "Agents/@/projects/notes.md");
    assert_eq!(body["removed_dirs"], json!([]));
    assert!(dir.is_dir());

    write_note(&tb, "Agents/@/drafts/notes.md");
    std::fs::write(tmp.path().join(".gitignore"), "*.bak\n").unwrap();
    let drafts = tmp.path().join("Agents/@jarvis.tony/drafts");
    std::fs::write(drafts.join("old.bak"), b"").unwrap();
    let body = delete_note(&tb, "Agents/@/drafts/notes.md");
    assert_eq!(body["removed_dirs"], json!([]));
    assert!(drafts.is_dir());
}

#[test]
fn delete_never_removes_channels_root() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/topics/rust.md");
    structured(call(
        &tb,
        "delete_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md"}),
    ));
    assert!(tmp.path().join("Agents/@jarvis.tony").is_dir());
}

#[test]
fn delete_shared_note_cleanup_stops_at_vault_root() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, "Agents", "<agent>.<user>", Policy::Readwrite);
    write_note(&tb, "Scratch/team/notes.md");
    let body = delete_note(&tb, "Scratch/team/notes.md");
    assert_eq!(body["removed_dirs"], json!(["Scratch/team", "Scratch"]));
    assert!(tmp.path().is_dir());
}

#[test]
fn delete_with_cleanup_disabled_keeps_folders() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox_prune(&tmp, "Agents", "<agent>.<user>", Policy::Namespaced, false);
    write_note(&tb, "Agents/@/projects/notes.md");
    let body = delete_note(&tb, "Agents/@/projects/notes.md");
    assert_eq!(body, json!({"deleted": true, "removed_dirs": []}));
    assert!(tmp.path().join("Agents/@jarvis.tony/projects").is_dir());
}

fn rename_note(tb: &Toolbox, path: &str, new_path: &str) -> Value {
    structured(call(
        tb,
        "rename_memory_note",
        json!({"agent":"jarvis","user":"tony","path":path,"new_path":new_path}),
    ))
}

#[test]
fn rename_last_note_out_of_folder_removes_it() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/inbox/idea.md");
    let body = rename_note(&tb, "Agents/@/inbox/idea.md", "Agents/@/topics/idea.md");
    assert_eq!(body["removed_dirs"], json!(["Agents/@/inbox"]));
    assert!(!tmp.path().join("Agents/@jarvis.tony/inbox").exists());
}

#[test]
fn rename_into_subfolder_of_source_folder_keeps_it() {
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    write_note(&tb, "Agents/@/topics/rust.md");
    let body = rename_note(
        &tb,
        "Agents/@/topics/rust.md",
        "Agents/@/topics/lang/rust.md",
    );
    assert_eq!(body["removed_dirs"], json!([]));
    assert!(tmp.path().join("Agents/@jarvis.tony/topics/lang").is_dir());
}

#[test]
fn delete_that_removes_folders_keeps_recall_and_backlinks_consistent() {
    let tmp = TempDir::new().unwrap();
    let tb = recall_toolbox(&tmp);
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","content":"rust"}),
    )
    .unwrap();
    call(
        &tb,
        "write_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/old/memo.md","content":"the zyzzyva [[rust]]"}),
    )
    .unwrap();
    let query = json!({"agent":"jarvis","user":"tony","query":"zyzzyva"});
    let before = structured(call(&tb, "recall_memory_notes", query.clone()));
    assert_eq!(before["hits"].as_array().unwrap().len(), 1);

    let body = delete_note(&tb, "Agents/@/old/memo.md");
    assert_eq!(body["removed_dirs"], json!(["Agents/@/old"]));

    let after = structured(call(&tb, "recall_memory_notes", query));
    assert_eq!(after["hits"], json!([]));
    let read = structured(call(
        &tb,
        "read_memory_note",
        json!({"agent":"jarvis","user":"tony","path":"Agents/@/topics/rust.md","backlinks":true}),
    ));
    assert_eq!(read["backlinks"], json!([]));
}

#[test]
fn a_scope_value_cannot_walk_into_another_scope() {
    // With the vault root as the agents folder only the vault bound applied to scope values.
    let tmp = TempDir::new().unwrap();
    let tb = default_tb(&tmp);
    let ok =
        json!({"agent": "jarvis", "user": "tony", "path": "Agents/@/notes/ok.md", "content": "x"});
    call(&tb, "write_memory_note", ok).unwrap();
    for user in ["q/../../friday.pepper/notes", "q\\..\\x", "..", "nul\0"] {
        let res = call(
            &tb,
            "write_memory_note",
            json!({"agent": "jarvis", "user": user, "path": "Agents/@/notes/evil.md", "content": "x"}),
        );
        assert_code(res, "invalid_argument");
    }
    assert!(!tmp.path().join("friday.pepper").exists());
}
