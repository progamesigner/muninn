//! Channels end to end: cross-agent folders gated by a per-scope ACL, driven
//! through the [`Toolbox`] the same way the MCP `call_tool` handler drives it.
//!
//! Fixture ACL (`<agent>.<user>` scheme):
//! - `Channels/team`: read `jarvis.tony` and `friday.pepper`; write `jarvis.tony`.
//! - `Channels/ops`: read and write `friday.pepper`.

use std::sync::Arc;
use std::time::Duration;

use assert_fs::TempDir;
use camino::{Utf8Path, Utf8PathBuf};
use chrono_tz::Tz;
use muninn::MuninnError;
use muninn::backlink::BacklinkEngine;
use muninn::channels::ChannelSet;
use muninn::config::{Grant, RecallBackendKind, RecallConfig};
use muninn::path::PathResolver;
use muninn::policy::Policy;
use muninn::recall::RecallEngine;
use muninn::scheme::Scheme;
use muninn::storage::Storage;
use muninn::tools::{TemplatePaths, Toolbox};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

const ACL: &str = r#"{"channels":[
    {"path":"Channels/team",
     "read":[{"agent":"jarvis","user":"tony"},{"agent":"friday","user":"pepper"}],
     "write":[{"agent":"jarvis","user":"tony"}]},
    {"path":"Channels/ops",
     "read":[{"agent":"friday","user":"pepper"}],
     "write":[{"agent":"friday","user":"pepper"}]}
]}"#;

const TONY: (&str, &str) = ("jarvis", "tony");
const PEPPER: (&str, &str) = ("friday", "pepper");
const STRANGER: (&str, &str) = ("ultron", "x");

fn resolver(tmp: &TempDir) -> PathResolver {
    let scheme = Scheme::parse("<agent>.<user>").unwrap();
    let channels = ChannelSet::parse(ACL, "Channels", &scheme, Utf8Path::new("Agents")).unwrap();
    PathResolver::new(
        tmp.path().canonicalize().unwrap(),
        Utf8PathBuf::from("Agents"),
        scheme,
    )
    .with_channels(channels)
}

fn toolbox(tmp: &TempDir, policy: Policy) -> Toolbox {
    let config = RecallConfig {
        backend: RecallBackendKind::Simple,
        watch_debounce: Duration::ZERO,
        regex_scan_byte_cap: usize::MAX,
        max_resident_scopes: 256,
        freshness: Duration::ZERO,
        index_dir: None,
    };
    let engine_storage = || {
        Arc::new({
            let resolver = resolver(tmp);
            let locks = std::sync::Arc::new(
                muninn::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        })
    };
    let recall = RecallEngine::new(engine_storage(), config.clone()).map(Arc::new);
    let backlinks = Arc::new(BacklinkEngine::new(
        engine_storage(),
        policy.list_visible_regions(false),
        &config,
    ));
    Toolbox::new(
        {
            let resolver = resolver(tmp);
            let locks = std::sync::Arc::new(
                muninn::write_locks::WriteLocks::new(
                    &std::env::temp_dir().join(format!("muninn-test-locks-{}", std::process::id())),
                    256,
                )
                .unwrap(),
            );
            Storage::new(resolver, true, false, &[], locks)
        },
        policy,
        Tz::UTC,
        TemplatePaths {
            session_context: tmp.path().join("AGENT_SESSION_CONTEXT.md"),
            session_bootstrap: tmp.path().join("AGENT_SESSION_BOOTSTRAP.md"),
            memory_layout: tmp.path().join("AGENT_MEMORY_LAYOUT.md"),
            memory_conventions: tmp.path().join("AGENT_MEMORY_CONVENTIONS.md"),
        },
        recall,
        backlinks,
    )
}

fn call(
    tb: &Toolbox,
    who: (&str, &str),
    name: &str,
    mut args: Value,
) -> Result<CallToolResult, MuninnError> {
    let obj = args.as_object_mut().unwrap();
    obj.insert("agent".into(), who.0.into());
    obj.insert("user".into(), who.1.into());
    tb.call(name, obj, &Grant::AllScopes)
        .expect("tool name must be known")
}

fn write(tb: &Toolbox, who: (&str, &str), path: &str, content: &str) -> Result<(), MuninnError> {
    call(
        tb,
        who,
        "write_memory_note",
        json!({"path": path, "content": content}),
    )
    .map(|_| ())
}

fn read(tb: &Toolbox, who: (&str, &str), path: &str) -> Result<Value, MuninnError> {
    call(tb, who, "read_memory_note", json!({"path": path})).map(|r| r.structured_content.unwrap())
}

fn code<T: std::fmt::Debug>(res: Result<T, MuninnError>) -> String {
    res.expect_err("expected an error")
        .code()
        .as_str()
        .to_string()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

fn list(tb: &Toolbox, who: (&str, &str), args: Value) -> Vec<String> {
    let res = call(tb, who, "list_memory_notes", args).unwrap();
    strings(&res.structured_content.unwrap()["items"])
}

fn recall(tb: &Toolbox, who: (&str, &str), args: Value) -> Vec<String> {
    let res = call(tb, who, "recall_memory_notes", args).unwrap();
    res.structured_content.unwrap()["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap().to_string())
        .collect()
}

fn seed(tmp: &TempDir, rel: &str, content: &str) {
    let path = tmp.path().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[test]
fn acl_gates_reads_and_writes_per_scope() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);

    write(&tb, TONY, "Channels/team/plan.md", "ship it").unwrap();
    // Stored once, without a scope suffix, so every reader sees the same file.
    assert!(tmp.path().join("Channels/team/plan.md").is_file());

    assert_eq!(
        read(&tb, PEPPER, "Channels/team/plan.md").unwrap()["content"],
        "ship it"
    );
    assert_eq!(
        code(write(&tb, PEPPER, "Channels/team/plan.md", "no")),
        "write_denied"
    );
    assert_eq!(
        code(read(&tb, STRANGER, "Channels/team/plan.md")),
        "path_not_permitted"
    );
    // An unreadable channel answers like a missing path, write included.
    assert_eq!(
        code(write(&tb, STRANGER, "Channels/team/plan.md", "x")),
        "path_not_permitted"
    );
    assert_eq!(
        code(write(&tb, TONY, "Channels/ops/x.md", "x")),
        "path_not_permitted"
    );
}

#[test]
fn unconfigured_channel_space_is_denied_and_hidden() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    seed(&tmp, "Channels/loose/draft.md", "unshared");
    seed(&tmp, "Channels/root.md", "unshared");

    for path in ["Channels/loose/draft.md", "Channels/root.md"] {
        assert_eq!(code(read(&tb, TONY, path)), "path_not_permitted");
        assert_eq!(code(write(&tb, TONY, path, "x")), "path_not_permitted");
    }
    let items = list(&tb, TONY, json!({}));
    assert!(
        items.iter().all(|p| !p.starts_with("Channels/loose")),
        "{items:?}"
    );
    assert!(!items.contains(&"Channels/root.md".to_string()));
}

#[test]
fn listing_shows_only_readable_channels_and_takes_a_channel_prefix() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    seed(&tmp, "Channels/team/plan.md", "a");
    seed(&tmp, "Channels/ops/runbook.md", "b");
    seed(&tmp, "Actions/release.md", "c");

    let tony = list(&tb, TONY, json!({}));
    assert!(tony.contains(&"Channels/team/plan.md".to_string()));
    assert!(tony.contains(&"Actions/release.md".to_string()));
    assert!(!tony.contains(&"Channels/ops/runbook.md".to_string()));

    let pepper = list(&tb, PEPPER, json!({"path_prefix": "Channels"}));
    assert_eq!(
        pepper,
        vec!["Channels/ops/runbook.md", "Channels/team/plan.md"]
    );

    assert!(list(&tb, STRANGER, json!({"path_prefix": "Channels"})).is_empty());
}

#[test]
fn readonly_policy_suppresses_channel_writes() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readonly);
    seed(&tmp, "Channels/team/plan.md", "a");

    assert_eq!(
        read(&tb, TONY, "Channels/team/plan.md").unwrap()["content"],
        "a"
    );
    assert_eq!(
        code(write(&tb, TONY, "Channels/team/plan.md", "b")),
        "write_denied"
    );
}

#[test]
fn scoped_policy_still_opens_granted_channels_but_not_the_shared_region() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Scoped);
    seed(&tmp, "Actions/release.md", "shared");

    write(&tb, TONY, "Channels/team/plan.md", "a").unwrap();
    assert_eq!(
        read(&tb, PEPPER, "Channels/team/plan.md").unwrap()["content"],
        "a"
    );
    assert_eq!(
        code(read(&tb, TONY, "Actions/release.md")),
        "path_not_permitted"
    );
    let items = list(&tb, TONY, json!({}));
    assert_eq!(items, vec!["Channels/team/plan.md"]);
}

#[test]
fn recall_searches_only_readable_channels() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    seed(&tmp, "Channels/team/plan.md", "needle in team");
    seed(&tmp, "Channels/ops/runbook.md", "needle in ops");
    seed(&tmp, "Channels/loose/draft.md", "needle loose");
    seed(&tmp, "Actions/release.md", "needle shared");

    let mut tony = recall(&tb, TONY, json!({"query": "needle", "filters": []}));
    tony.sort();
    assert_eq!(tony, vec!["Actions/release.md", "Channels/team/plan.md"]);

    let pepper = recall(
        &tb,
        PEPPER,
        json!({"query": "needle", "filters": [], "path_prefix": "Channels/ops"}),
    );
    assert_eq!(pepper, vec!["Channels/ops/runbook.md"]);

    let stranger = recall(&tb, STRANGER, json!({"query": "needle", "filters": []}));
    assert_eq!(stranger, vec!["Actions/release.md"]);
}

#[test]
fn recall_sees_a_channel_write_right_away() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Channels/team/plan.md", "fresh haystack").unwrap();

    let pepper = recall(&tb, PEPPER, json!({"query": "haystack", "filters": []}));
    assert_eq!(pepper, vec!["Channels/team/plan.md"]);
}

#[test]
fn links_may_only_widen_the_reader_set() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, TONY, "Agents/notes/secret.md", "private").unwrap();
    write(&tb, TONY, "Channels/team/plan.md", "plan").unwrap();
    write(&tb, PEPPER, "Channels/ops/runbook.md", "ops").unwrap();
    write(&tb, TONY, "Actions/release.md", "shared").unwrap();

    // Private → channel and channel → shared are fine.
    write(
        &tb,
        TONY,
        "Agents/notes/todo.md",
        "see [[Channels/team/plan]]",
    )
    .unwrap();
    write(
        &tb,
        TONY,
        "Channels/team/notes.md",
        "see [[Actions/release]]",
    )
    .unwrap();
    // Channel → private, channel → other channel, shared → channel are refused.
    assert_eq!(
        code(write(&tb, TONY, "Channels/team/leak.md", "see [[secret]]")),
        "write_denied"
    );
    assert_eq!(
        code(write(
            &tb,
            PEPPER,
            "Channels/ops/leak.md",
            "see [[Channels/team/plan]]"
        )),
        "write_denied"
    );
    assert_eq!(
        code(write(
            &tb,
            TONY,
            "Actions/leak.md",
            "see [[Channels/team/plan]]"
        )),
        "write_denied"
    );
}

#[test]
fn backlinks_into_a_channel_note_respect_each_readers_view() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Channels/team/plan.md", "plan").unwrap();
    write(&tb, TONY, "Channels/team/notes.md", "see [[plan]]").unwrap();
    write(
        &tb,
        TONY,
        "Agents/notes/todo.md",
        "see [[Channels/team/plan]]",
    )
    .unwrap();

    let backlinks = |who| {
        let res = call(
            &tb,
            who,
            "read_memory_note",
            json!({"path": "Channels/team/plan.md", "backlinks": true}),
        )
        .unwrap();
        strings(&res.structured_content.unwrap()["backlinks"])
    };
    assert_eq!(
        backlinks(TONY),
        vec!["Agents/notes/todo.md", "Channels/team/notes.md"]
    );
    // Pepper reads the channel but never Tony's private note.
    assert_eq!(backlinks(PEPPER), vec!["Channels/team/notes.md"]);
}

#[test]
fn rename_keeps_channel_links_inside_the_reader_order() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/notes/draft.md", "draft").unwrap();
    write(&tb, TONY, "Agents/notes/todo.md", "see [[draft]]").unwrap();

    // Publishing a private note into a channel keeps private referrers valid.
    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path": "Agents/notes/draft.md", "new_path": "Channels/team/draft.md"}),
    )
    .unwrap();
    assert!(tmp.path().join("Channels/team/draft.md").is_file());
    let res = call(
        &tb,
        TONY,
        "read_memory_note",
        json!({"path": "Channels/team/draft.md", "backlinks": true}),
    )
    .unwrap();
    let backlinks = strings(&res.structured_content.unwrap()["backlinks"]);
    assert_eq!(backlinks, vec!["Agents/notes/todo.md"]);

    // Pulling it back while a channel note links to it would leak a private path.
    write(&tb, TONY, "Channels/team/notes.md", "see [[draft]]").unwrap();
    assert_eq!(
        code(call(
            &tb,
            TONY,
            "rename_memory_note",
            json!({"path": "Channels/team/draft.md", "new_path": "Agents/notes/draft.md"}),
        )),
        "write_denied"
    );
}

#[test]
fn a_link_resolves_to_a_target_its_note_may_link_to() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, TONY, "Notes/plan.md", "shared plan").unwrap();
    write(&tb, TONY, "Channels/team/plan.md", "team plan").unwrap();
    write(&tb, TONY, "Agents/notes/plan.md", "private plan").unwrap();

    // Shared and channel notes skip candidates they could not link to.
    write(&tb, TONY, "Notes/todo.md", "see [[plan]]").unwrap();
    write(&tb, TONY, "Channels/team/todo.md", "see [[plan]]").unwrap();

    let backlinks = |path: &str| {
        let res = call(
            &tb,
            TONY,
            "read_memory_note",
            json!({"path": path, "backlinks": true}),
        )
        .unwrap();
        strings(&res.structured_content.unwrap()["backlinks"])
    };
    assert_eq!(backlinks("Notes/plan.md"), vec!["Notes/todo.md"]);
    assert_eq!(
        backlinks("Channels/team/plan.md"),
        vec!["Channels/team/todo.md"]
    );
    // With only a private candidate the guard still reports the leak.
    write(&tb, TONY, "Agents/notes/solo.md", "solo").unwrap();
    assert_eq!(
        code(write(&tb, TONY, "Notes/x.md", "see [[solo]]")),
        "write_denied"
    );
}

#[test]
fn removing_the_last_note_keeps_the_channel_folder() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Channels/team/sub/plan.md", "plan").unwrap();

    call(
        &tb,
        TONY,
        "delete_memory_note",
        json!({"path": "Channels/team/sub/plan.md"}),
    )
    .unwrap();
    // Empty folders inside the channel go; the channel and its parent stay.
    assert!(!tmp.path().join("Channels/team/sub").exists());
    assert!(tmp.path().join("Channels/team").is_dir());
}

#[test]
fn rename_needs_write_access_to_every_channel_referrer() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, PEPPER, "Notes/spec.md", "spec").unwrap();
    write(&tb, TONY, "Channels/team/plan.md", "see [[Notes/spec]]").unwrap();

    // Pepper reads the channel but cannot rewrite its link, so the rename stops.
    assert_eq!(
        code(call(
            &tb,
            PEPPER,
            "rename_memory_note",
            json!({"path": "Notes/spec.md", "new_path": "Notes/spec-v2.md"}),
        )),
        "write_denied"
    );
    assert!(tmp.path().join("Notes/spec.md").is_file());
    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path": "Notes/spec.md", "new_path": "Notes/spec-v2.md"}),
    )
    .unwrap();
}

#[test]
fn a_moved_note_keeps_its_link_to_itself() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, TONY, "Agents/notes/plan.md", "see [[plan]]").unwrap();
    write(&tb, TONY, "Notes/plan.md", "an unrelated plan").unwrap();

    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path": "Agents/notes/plan.md", "new_path": "Projects/plan.md"}),
    )
    .unwrap();
    let moved = read(&tb, TONY, "Projects/plan.md").unwrap();
    assert_eq!(moved["content"], "see [[Projects/plan]]");
}
