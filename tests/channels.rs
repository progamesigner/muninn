//! Channels end to end: cross-agent folders gated by a per-scope ACL, driven
//! through the [`Toolbox`] the same way the MCP `call_tool` handler drives it.
//!
//! Fixture ACL (`<agent>.<user>` scheme):
//! - `Agents/team`: read `jarvis.tony` and `friday.pepper`; write `jarvis.tony`.
//! - `Agents/ops`: read and write `friday.pepper`.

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
    {"path":"Agents/team",
     "read":[{"agent":"jarvis","user":"tony"},{"agent":"friday","user":"pepper"}],
     "write":[{"agent":"jarvis","user":"tony"}]},
    {"path":"Agents/ops",
     "read":[{"agent":"friday","user":"pepper"}],
     "write":[{"agent":"friday","user":"pepper"}]}
]}"#;

const TONY: (&str, &str) = ("jarvis", "tony");
const PEPPER: (&str, &str) = ("friday", "pepper");
const STRANGER: (&str, &str) = ("ultron", "x");

fn resolver(tmp: &TempDir) -> PathResolver {
    let scheme = Scheme::parse("<agent>.<user>").unwrap();
    let channels = ChannelSet::parse(ACL, &scheme, Utf8Path::new("Agents")).unwrap();
    PathResolver::new(
        tmp.path().canonicalize().unwrap(),
        Utf8PathBuf::from("Agents"),
        scheme,
    )
    .with_channels(channels)
}

fn toolbox(tmp: &TempDir, policy: Policy) -> Toolbox {
    with_resolver(tmp, policy, resolver)
}

fn with_resolver(tmp: &TempDir, policy: Policy, resolver: fn(&TempDir) -> PathResolver) -> Toolbox {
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
                muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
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
                muninn::write_locks::WriteLocks::new(&tmp.path().join(".test-locks"), 256).unwrap(),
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
    let mut path = tmp.path().join(rel);
    if rel.starts_with("Agents/") {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        rel.hash(&mut h);
        path.set_extension(format!("{:016x}.md", h.finish()));
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

#[test]
fn acl_gates_reads_and_writes_per_scope() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);

    write(&tb, TONY, "Agents/team/plan.md", "ship it").unwrap();
    // Stored once, without a scope suffix, so every reader sees the same file.
    assert!(only_note(&tmp, "Agents/team").is_file());

    assert_eq!(
        read(&tb, PEPPER, "Agents/team/plan.md").unwrap()["content"],
        "ship it"
    );
    assert_eq!(
        code(write(&tb, PEPPER, "Agents/team/plan.md", "no")),
        "write_denied"
    );
    assert_eq!(
        code(read(&tb, STRANGER, "Agents/team/plan.md")),
        "path_not_permitted"
    );
    // An unreadable channel answers like a missing path, write included.
    assert_eq!(
        code(write(&tb, STRANGER, "Agents/team/plan.md", "x")),
        "path_not_permitted"
    );
    assert_eq!(
        code(write(&tb, TONY, "Agents/ops/x.md", "x")),
        "path_not_permitted"
    );
}

#[test]
fn unconfigured_channel_space_is_denied_and_hidden() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    seed(&tmp, "Agents/loose/draft.md", "unshared");
    seed(&tmp, "Agents/root.md", "unshared");

    for path in ["Agents/loose/draft.md", "Agents/root.md"] {
        assert_eq!(code(read(&tb, TONY, path)), "path_not_permitted");
        assert_eq!(code(write(&tb, TONY, path, "x")), "path_not_permitted");
    }
    let items = list(&tb, TONY, json!({}));
    assert!(
        items.iter().all(|p| !p.starts_with("Agents/loose")),
        "{items:?}"
    );
    assert!(!items.contains(&"Agents/root.md".to_string()));
}

#[test]
fn listing_shows_only_readable_channels_and_takes_a_channel_prefix() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    seed(&tmp, "Agents/team/plan.md", "a");
    seed(&tmp, "Agents/ops/runbook.md", "b");
    seed(&tmp, "Actions/release.md", "c");

    let tony = list(&tb, TONY, json!({}));
    assert!(tony.contains(&"Agents/team/plan.md".to_string()));
    assert!(tony.contains(&"Actions/release.md".to_string()));
    assert!(!tony.contains(&"Agents/ops/runbook.md".to_string()));

    let pepper = list(&tb, PEPPER, json!({"path_prefix": "Agents"}));
    assert_eq!(pepper, vec!["Agents/ops/runbook.md", "Agents/team/plan.md"]);

    assert!(list(&tb, STRANGER, json!({"path_prefix": "Agents"})).is_empty());
}

#[test]
fn readonly_policy_suppresses_channel_writes() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readonly);
    seed(&tmp, "Agents/team/plan.md", "a");

    assert_eq!(
        read(&tb, TONY, "Agents/team/plan.md").unwrap()["content"],
        "a"
    );
    assert_eq!(
        code(write(&tb, TONY, "Agents/team/plan.md", "b")),
        "write_denied"
    );
}

#[test]
fn scoped_policy_still_opens_granted_channels_but_not_the_shared_region() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Scoped);
    seed(&tmp, "Actions/release.md", "shared");

    write(&tb, TONY, "Agents/team/plan.md", "a").unwrap();
    assert_eq!(
        read(&tb, PEPPER, "Agents/team/plan.md").unwrap()["content"],
        "a"
    );
    assert_eq!(
        code(read(&tb, TONY, "Actions/release.md")),
        "path_not_permitted"
    );
    let items = list(&tb, TONY, json!({}));
    assert_eq!(items, vec!["Agents/team/plan.md"]);
}

#[test]
fn recall_searches_only_readable_channels() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    seed(&tmp, "Agents/team/plan.md", "needle in team");
    seed(&tmp, "Agents/ops/runbook.md", "needle in ops");
    seed(&tmp, "Agents/loose/draft.md", "needle loose");
    seed(&tmp, "Actions/release.md", "needle shared");

    let mut tony = recall(&tb, TONY, json!({"query": "needle", "filters": []}));
    tony.sort();
    assert_eq!(tony, vec!["Actions/release.md", "Agents/team/plan.md"]);

    let pepper = recall(
        &tb,
        PEPPER,
        json!({"query": "needle", "filters": [], "path_prefix": "Agents/ops"}),
    );
    assert_eq!(pepper, vec!["Agents/ops/runbook.md"]);

    let stranger = recall(&tb, STRANGER, json!({"query": "needle", "filters": []}));
    assert_eq!(stranger, vec!["Actions/release.md"]);
}

#[test]
fn recall_sees_a_channel_write_right_away() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/team/plan.md", "fresh haystack").unwrap();

    let pepper = recall(&tb, PEPPER, json!({"query": "haystack", "filters": []}));
    assert_eq!(pepper, vec!["Agents/team/plan.md"]);
}

#[test]
fn links_may_only_widen_the_reader_set() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, TONY, "Agents/@/notes/secret.md", "private").unwrap();
    write(&tb, TONY, "Agents/team/plan.md", "plan").unwrap();
    write(&tb, PEPPER, "Agents/ops/runbook.md", "ops").unwrap();
    write(&tb, TONY, "Actions/release.md", "shared").unwrap();

    // Private → channel and channel → shared are fine.
    write(
        &tb,
        TONY,
        "Agents/@/notes/todo.md",
        "see [[Agents/team/plan]]",
    )
    .unwrap();
    write(
        &tb,
        TONY,
        "Agents/team/notes.md",
        "see [[/Actions/release]]",
    )
    .unwrap();
    // Channel → private, channel → other channel, shared → channel are refused.
    assert_eq!(
        code(write(
            &tb,
            TONY,
            "Agents/team/leak.md",
            "see [[Agents/@/notes/secret]]"
        )),
        "write_denied"
    );
    write(
        &tb,
        PEPPER,
        "Agents/ops/allowed.md",
        "see [[Agents/team/plan]]",
    )
    .unwrap();
    assert_eq!(
        code(write(
            &tb,
            TONY,
            "Agents/team/leak.md",
            "see [[Agents/ops/runbook]]"
        )),
        "path_not_permitted"
    );
    assert_eq!(
        code(write(
            &tb,
            TONY,
            "Actions/leak.md",
            "see [[Agents/team/plan]]"
        )),
        "write_denied"
    );
}

#[test]
fn backlinks_into_a_channel_note_respect_each_readers_view() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/team/plan.md", "plan").unwrap();
    write(&tb, TONY, "Agents/team/notes.md", "see [[plan]]").unwrap();
    write(
        &tb,
        TONY,
        "Agents/@/notes/todo.md",
        "see [[Agents/team/plan]]",
    )
    .unwrap();

    let backlinks = |who| {
        let res = call(
            &tb,
            who,
            "read_memory_note",
            json!({"path": "Agents/team/plan.md", "backlinks": true}),
        )
        .unwrap();
        strings(&res.structured_content.unwrap()["backlinks"])
    };
    assert_eq!(
        backlinks(TONY),
        vec!["Agents/@/notes/todo.md", "Agents/team/notes.md"]
    );
    // Pepper reads the channel but never Tony's private note.
    assert_eq!(backlinks(PEPPER), vec!["Agents/team/notes.md"]);
}

#[test]
fn rename_keeps_channel_links_inside_the_reader_order() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/@/notes/draft.md", "draft").unwrap();
    write(&tb, TONY, "Agents/@/notes/todo.md", "see [[draft]]").unwrap();

    // Publishing a private note into a channel keeps private referrers valid.
    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path": "Agents/@/notes/draft.md", "new_path": "Agents/team/draft.md"}),
    )
    .unwrap();
    assert!(only_note(&tmp, "Agents/team").is_file());
    let res = call(
        &tb,
        TONY,
        "read_memory_note",
        json!({"path": "Agents/team/draft.md", "backlinks": true}),
    )
    .unwrap();
    let backlinks = strings(&res.structured_content.unwrap()["backlinks"]);
    assert_eq!(backlinks, vec!["Agents/@/notes/todo.md"]);

    // Pulling it back while a channel note links to it would leak a private path.
    write(&tb, TONY, "Agents/team/notes.md", "see [[draft]]").unwrap();
    assert_eq!(
        code(call(
            &tb,
            TONY,
            "rename_memory_note",
            json!({"path": "Agents/team/draft.md", "new_path": "Agents/@/notes/draft.md"}),
        )),
        "write_denied"
    );
}

#[test]
fn a_link_resolves_to_a_target_its_note_may_link_to() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, TONY, "Notes/plan.md", "shared plan").unwrap();
    write(&tb, TONY, "Agents/team/plan.md", "team plan").unwrap();
    write(&tb, TONY, "Agents/@/notes/plan.md", "private plan").unwrap();

    // Shared and channel notes skip candidates they could not link to.
    write(&tb, TONY, "Notes/todo.md", "see [[plan]]").unwrap();
    write(&tb, TONY, "Agents/team/todo.md", "see [[plan]]").unwrap();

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
        backlinks("Agents/team/plan.md"),
        vec!["Agents/team/todo.md"]
    );
    // With only a private candidate the guard still reports the leak.
    write(&tb, TONY, "Agents/@/notes/solo.md", "solo").unwrap();
    assert_eq!(
        code(write(
            &tb,
            TONY,
            "Notes/x.md",
            "see [[Agents/@/notes/solo]]"
        )),
        "write_denied"
    );
}

#[test]
fn removing_the_last_note_keeps_the_channel_folder() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/team/sub/plan.md", "plan").unwrap();

    call(
        &tb,
        TONY,
        "delete_memory_note",
        json!({"path": "Agents/team/sub/plan.md"}),
    )
    .unwrap();
    // Empty folders inside the channel go; the channel and its parent stay.
    assert!(!tmp.path().join("Agents/team/sub").exists());
    assert!(tmp.path().join("Agents/team").is_dir());
}

#[test]
fn rename_needs_write_access_to_every_channel_referrer() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Readwrite);
    write(&tb, PEPPER, "Notes/spec.md", "spec").unwrap();
    write(&tb, TONY, "Agents/team/plan.md", "see [[/Notes/spec]]").unwrap();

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
    write(&tb, TONY, "Agents/@/notes/plan.md", "see [[plan]]").unwrap();
    write(&tb, TONY, "Notes/plan.md", "an unrelated plan").unwrap();

    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path": "Agents/@/notes/plan.md", "new_path": "Agents/team/plan.md"}),
    )
    .unwrap();
    let moved = read(&tb, TONY, "Agents/team/plan.md").unwrap();
    assert_eq!(moved["content"], "see [[Agents/team/plan|plan]]");
}

fn unified(tmp: &TempDir) -> Toolbox {
    toolbox(tmp, Policy::Namespaced)
}
#[test]
fn unified_scope_and_note_identity() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let p = "Agents/@/topics/Node.js.md";
    for (who, body) in [(("a.b", "c"), "first"), (("a", "b.c"), "second")] {
        write(&tb, who, p, body).unwrap();
    }
    assert_eq!(read(&tb, ("a.b", "c"), p).unwrap()["content"], "first");
    assert_eq!(read(&tb, ("a", "b.c"), p).unwrap()["content"], "second");
    let dir = tmp.path().join("Agents/@a.b~2ec/topics");
    let f = std::fs::read_dir(dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = f
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("Node.js.")
        .unwrap()
        .strip_suffix(".md")
        .unwrap();
    assert_eq!(id.len(), 16);
    assert!(read(&tb, TONY, "Agents/@a.b~2ec/topics/Node.js.md").is_err());
}

fn only_note(tmp: &TempDir, dir: &str) -> std::path::PathBuf {
    let mut files = std::fs::read_dir(tmp.path().join(dir)).unwrap();
    let path = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    path
}

#[test]
fn unified_links_moves_and_acl() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let private = "Agents/@/topics/Rust.md";
    let team = "Agents/team/Rust.md";
    let src = "Agents/@/refs/test.md";
    std::fs::write(tmp.path().join("Rust.md"), "owner").unwrap();
    write(&tb, TONY, private, "secret").unwrap();
    write(&tb, TONY, team, "needle").unwrap();
    write(
        &tb,
        TONY,
        src,
        "[[Rust]] ![[Agents/team/Rust#Hello|public]]",
    )
    .unwrap();
    assert_eq!(
        read(&tb, TONY, src).unwrap()["content"],
        "[[Agents/@/topics/Rust|Rust]] ![[Agents/team/Rust#Hello|public]]"
    );
    assert_eq!(read(&tb, PEPPER, team).unwrap()["content"], "needle");
    assert!(read(&tb, STRANGER, team).is_err());
    assert!(write(&tb, TONY, "Agents/team/bad.md", "[[Agents/@/topics/Rust]]").is_err());
    assert_eq!(
        recall(&tb, PEPPER, json!({"query":"needle","filters":[]})),
        vec![team]
    );
    let result = call(
        &tb,
        TONY,
        "read_memory_note",
        json!({"path":team,"backlinks":true}),
    )
    .unwrap();
    assert_eq!(
        strings(&result.structured_content.unwrap()["backlinks"]),
        vec![src]
    );
    let path = only_note(&tmp, "Agents/team");
    let new = "Agents/team/sub/Plan.md";
    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path":team,"new_path":new}),
    )
    .unwrap();
    let renamed = only_note(&tmp, "Agents/team/sub");
    assert_eq!(
        path.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("Rust."),
        renamed
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("Plan.")
    );
    assert!(
        read(&tb, TONY, src).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Agents/team/sub/Plan#Hello|public")
    );
    std::fs::rename(
        &renamed,
        tmp.path()
            .join("Agents/@jarvis.tony/topics")
            .join(renamed.file_name().unwrap()),
    )
    .unwrap();
    assert!(read(&tb, PEPPER, new).is_err());
    assert!(recall(&tb, PEPPER, json!({"query":"needle","filters":[]})).is_empty());
    assert!(
        read(&tb, TONY, src).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Agents/@/topics/Plan#Hello|public")
    );
}

#[test]
fn unified_duplicates_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let path = "Agents/team/Plan.md";
    write(&tb, TONY, path, "a").unwrap();
    let f = only_note(&tmp, "Agents/team");
    std::fs::copy(&f, f.with_file_name("Plan.0123456789abcdef.md")).unwrap();
    let error = read(&tb, TONY, path).unwrap_err();
    assert_eq!(error.code().as_str(), "duplicate_virtual_path");
    assert!(error.to_string().contains("vault"), "{error}");
    std::fs::rename(
        f.with_file_name("Plan.0123456789abcdef.md"),
        f.with_file_name(
            f.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .replace("Plan", "Copy"),
        ),
    )
    .unwrap();
    assert_eq!(code(read(&tb, TONY, path)), "duplicate_note_id");
}

#[test]
fn unified_session_versions_and_duplicates() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let who = ("bot", "tony.stark");
    write(&tb, who, "Agents/@/MEMORY.md", "only mine").unwrap();
    let session = call(
        &tb,
        who,
        "load_session_context",
        json!({"include_layout":true}),
    )
    .unwrap()
    .structured_content
    .unwrap();
    let text = session["rendered"].as_str().unwrap();
    assert!(text.contains("only mine") && text.contains("Agents/@/"));
    let note = "Agents/@/docs/Plan.md";
    write(&tb, who, note, "same").unwrap();
    let token = call(
        &tb,
        who,
        "read_memory_note",
        json!({"path":note,"include_version":true}),
    )
    .unwrap()
    .structured_content
    .unwrap()["version"]
        .clone();
    call(&tb, who, "delete_memory_note", json!({"path":note})).unwrap();
    write(&tb, who, note, "same").unwrap();
    assert_eq!(
        code(call(
            &tb,
            who,
            "write_memory_note",
            json!({"path":note,"content":"wrong","expected_version":token})
        )),
        "conflict"
    );
    write(&tb, who, "Agents/@/more/Plan.md", "other").unwrap();
    let error = write(&tb, who, "Agents/@/docs/test.md", "[[Plan]]").unwrap_err();
    assert_eq!(error.code().as_str(), "ambiguous_link");
    assert!(error.to_string().contains("[[folder/name]]"), "{error}");
    assert_eq!(list(&tb, who, json!({"path_prefix":"docs"})), vec![note]);
}

#[test]
fn unified_quarantines_shared_referrers_after_manual_move() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    write(&tb, TONY, "Agents/team/docs/Plan.md", "share").unwrap();
    write(&tb, TONY, "Agents/team/Todo.md", "needle [[Plan]]").unwrap();
    assert_eq!(
        recall(&tb, PEPPER, json!({"query":"needle","filters":[]})),
        vec!["Agents/team/Todo.md"]
    );
    let f = only_note(&tmp, "Agents/team/docs");
    let dst = tmp.path().join("Agents/@jarvis.tony/topics");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::rename(&f, dst.join(f.file_name().unwrap())).unwrap();
    for who in [TONY, PEPPER] {
        let todo = read(&tb, who, "Agents/team/Todo.md").unwrap();
        assert_hidden(todo["content"].as_str().unwrap(), "needle [[", "|Plan]]");
    }
    // Search finds the note by its own words, never by where the link leads.
    let hits = |q: &str| recall(&tb, PEPPER, json!({"query":q,"filters":[]}));
    assert_eq!(hits("needle"), vec!["Agents/team/Todo.md"]);
    assert!(hits("topics").is_empty());
}

/// A link target shown as `unavailable:<id>` between `before` and `after`, and nothing else.
fn assert_hidden(content: &str, before: &str, after: &str) {
    let id = content
        .strip_prefix(before)
        .and_then(|s| s.strip_suffix(after))
        .and_then(|s| s.strip_prefix("unavailable:"));
    assert!(id.is_some_and(|id| id.len() == 16), "{content}");
}

#[test]
fn a_rename_into_a_private_folder_leaves_other_scopes_notes_readable() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    write(&tb, TONY, "Agents/team/Plan.md", "plan").unwrap();
    write(
        &tb,
        PEPPER,
        "Agents/@/notes/index.md",
        "see [[Agents/team/Plan|Plan]]",
    )
    .unwrap();
    let args = json!({"path": "Agents/team/Plan.md", "new_path": "Agents/@/topics/Hidden.md"});
    call(&tb, TONY, "rename_memory_note", args).unwrap();
    let index = read(&tb, PEPPER, "Agents/@/notes/index.md").unwrap();
    assert_hidden(index["content"].as_str().unwrap(), "see [[", "|Plan]]");
}

/// Another scope can move a shared note into its own folder without seeing who links to it.
#[test]
fn a_link_the_reader_lost_access_to_hides_only_itself() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let (shared, taken) = ("Agents/ops/Plan.md", "Agents/@/topics/Hidden.md");
    let (a, b) = ("Agents/@/notes/a.md", "Agents/@/notes/b.md");
    write(&tb, PEPPER, shared, "plan").unwrap();
    // A private note of Pepper's with every kind of link, seen by the owner who loses access.
    let body = "---\nup: '[[Agents/ops/Plan|Up]]'\n---\nneedle [[Agents/ops/Plan#Part|P]] ![[Agents/ops/Plan]] [md](Agents/ops/Plan.md)\nend";
    write(&tb, PEPPER, a, body).unwrap();
    let stored = |dir: &str| std::fs::read_to_string(only_note(&tmp, dir)).unwrap();
    let mine = "Agents/@friday.pepper/notes";
    let before = stored(mine);
    let shown = read(&tb, PEPPER, a).unwrap()["content"].clone();

    // Another user's private folder takes the file.
    let file = only_note(&tmp, "Agents/ops");
    let theirs = tmp.path().join("Agents/@ultron.x/topics");
    std::fs::create_dir_all(&theirs).unwrap();
    let id = file
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("Plan.")
        .unwrap()
        .to_owned();
    let moved = theirs.join(format!("Hidden.{id}"));
    std::fs::rename(&file, &moved).unwrap();
    assert_eq!(read(&tb, STRANGER, taken).unwrap()["content"], "plan");

    let args = json!({"path": a, "include_version": true});
    let seen = call(&tb, PEPPER, "read_memory_note", args)
        .unwrap()
        .structured_content
        .unwrap();
    let hidden = seen["content"].as_str().unwrap().to_owned();
    let id = id.strip_suffix(".md").unwrap();
    let mask = format!("unavailable:{id}");
    assert_eq!(
        hidden,
        shown.as_str().unwrap().replace("Agents/ops/Plan", &mask)
    );
    let hits = recall(&tb, PEPPER, json!({"query":"needle","filters":[]}));
    assert_eq!(hits, vec![a]);

    // Every way to save the note keeps the stored links, byte for byte.
    let edit = json!({"path": a, "search_string": "end", "replace_string": "END",
        "expected_version": seen["version"]});
    call(&tb, PEPPER, "edit_memory_note", edit).unwrap();
    assert_eq!(stored(mine), before.replace("end", "END"));
    // An edit across a hidden link works on the text the reader saw.
    let across = json!({"path": a, "search_string": "|P]] !", "replace_string": "|Q]] !"});
    call(&tb, PEPPER, "edit_memory_note", across).unwrap();
    let expected = before.replace("end", "END").replace("|P]]", "|Q]]");
    assert_eq!(stored(mine), expected);
    write(&tb, PEPPER, a, &hidden).unwrap();
    assert_eq!(stored(mine), before);
    let append = json!({"path": a, "content": "more", "append": true});
    call(&tb, PEPPER, "write_memory_note", append).unwrap();
    assert_eq!(stored(mine), format!("{before}more"));
    write(&tb, PEPPER, a, &hidden).unwrap();
    let props = json!({"path": a, "properties_json": "{\"done\":true}"});
    call(&tb, PEPPER, "update_note_properties", props).unwrap();
    let after = stored(mine);
    let body_of = |s: &str| s.rsplit_once("---").unwrap().1.to_owned();
    assert_eq!(body_of(&after), body_of(&before));
    assert!(!after.contains("unavailable:"), "{after}");
    let rename = |new: &str| {
        call(
            &tb,
            PEPPER,
            "rename_memory_note",
            json!({"path": a, "new_path": new}),
        )
    };

    // The link cannot be copied to a note that lacks it, nor carried to other readers.
    for copy in [format!("[[{mask}]]"), format!("[[x.{id}]]")] {
        let error = write(&tb, PEPPER, b, &copy).unwrap_err();
        assert_eq!(error.code().as_str(), "path_not_permitted");
        assert!(error.to_string().contains(&mask), "{error}");
        assert!(!error.to_string().contains("Hidden"), "{error}");
    }
    assert_eq!(code(rename("Agents/ops/a.md")), "path_not_permitted");
    assert_eq!(stored(mine), after);

    // A move within the private folder keeps it, and access brings the link back.
    rename("Agents/@/moved/a.md").unwrap();
    assert_eq!(stored("Agents/@friday.pepper/moved"), after);
    std::fs::rename(&moved, &file).unwrap();
    let back = read(&tb, PEPPER, "Agents/@/moved/a.md").unwrap();
    let back = back["content"].as_str().unwrap();
    assert_eq!(body_of(back), body_of(shown.as_str().unwrap()));
    let links = json!({"path": shared, "backlinks": true});
    let plan = call(&tb, PEPPER, "read_memory_note", links)
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(strings(&plan["backlinks"]), vec!["Agents/@/moved/a.md"]);
}

#[test]
fn unified_forward_links_bind_on_creation_and_self_links_survive_moves() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    std::fs::write(tmp.path().join("Plan.md"), "personal").unwrap();
    write(&tb, TONY, "Agents/team/source.md", "[[Plan]] and [[/Plan]]").unwrap();
    let src = only_note(&tmp, "Agents/team");
    assert_eq!(
        std::fs::read_to_string(&src).unwrap(),
        "[[Agents/team/Plan]] and [[Plan]]"
    );
    write(&tb, TONY, "Agents/team/Plan.md", "[[Plan#Intro|go]]").unwrap();
    let stored = std::fs::read_to_string(&src).unwrap();
    assert!(
        stored.starts_with("[[Plan.") && stored.ends_with("|Plan]] and [[Plan]]"),
        "{stored}"
    );
    call(
        &tb,
        TONY,
        "rename_memory_note",
        json!({"path":"Agents/team/Plan.md","new_path":"Agents/team/Draft.md"}),
    )
    .unwrap();
    assert_eq!(
        read(&tb, TONY, "Agents/team/Draft.md").unwrap()["content"],
        "[[Agents/team/Draft#Intro|go]]"
    );
    assert_eq!(
        read(&tb, TONY, "Agents/team/source.md").unwrap()["content"],
        "[[Agents/team/Draft|Plan]] and [[/Plan]]"
    );
}

#[test]
fn unified_concurrent_creates_have_one_winner() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let results = std::thread::scope(|s| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    call(
                        &tb,
                        TONY,
                        "write_memory_note",
                        json!({"path":"Agents/team/one.md","content":"a","expected_absent":true}),
                    )
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(
        results
            .into_iter()
            .filter(Result::is_err)
            .all(|r| code(r) == "conflict")
    );
    only_note(&tmp, "Agents/team");
}

#[test]
fn deleting_a_target_does_not_hide_the_referrer_or_rebind_a_namesake() {
    let tmp = TempDir::new().unwrap();
    let tb = unified(&tmp);
    let plan = "Agents/team/Plan.md";
    let memo = "Agents/team/Todo.md";
    write(&tb, TONY, plan, "original").unwrap();
    write(&tb, TONY, memo, "keep this [[Plan]]").unwrap();
    call(&tb, TONY, "delete_memory_note", json!({"path":plan})).unwrap();
    write(&tb, TONY, plan, "different note").unwrap();
    let text = read(&tb, PEPPER, memo).unwrap();
    let text = text["content"].as_str().unwrap();
    assert!(text.starts_with("keep this "));
    assert!(!text.contains("[[Agents/team/Plan"));
}

#[test]
fn old_filenames_are_ignored_and_never_imported() {
    let tmp = TempDir::new().unwrap();
    for path in [
        "Agents/jarvis.tony/topics/a.jarvis.tony.md",
        "Agents/team/plan.md",
    ] {
        let file = tmp.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "old content").unwrap();
    }
    let tb = unified(&tmp);
    assert!(list(&tb, TONY, json!({})).is_empty());
    assert!(read(&tb, TONY, "Agents/team/plan.md").is_err());
    assert!(read(&tb, TONY, "Agents/@/topics/a.md").is_err());
    assert!(recall(&tb, TONY, json!({"query":"old","filters":[]})).is_empty());
}

/// Moves and rewrites must leave a link to a missing file alone, so it works again
/// when a sync client brings the file back.
#[test]
fn a_link_to_a_missing_note_survives_moves_and_rewrites() {
    let body = "---\nup: '[[gone]]'\n---\n[[gone]] [[gone|Alias]] [[gone#Part|P]] ![[gone]] [md](gone.md) [[here]]";
    for (gone, source, stops) in [
        (
            "Agents/@/topics/gone.md",
            "Agents/@/notes/a.md",
            ["Agents/@/other/b.md", "Agents/@/notes/c.md"],
        ),
        (
            "Agents/team/topics/gone.md",
            "Agents/team/a.md",
            ["Agents/team/x/b.md", "Agents/team/c.md"],
        ),
        (
            "Agents/team/topics/gone.md",
            "Agents/@/notes/a.md",
            ["Agents/team/x/b.md", "Agents/team/c.md"],
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let tb = toolbox(&tmp, Policy::Namespaced);
        let dir = gone.rsplit_once('/').unwrap().0;
        let target = gone.strip_suffix(".md").unwrap();
        let here = format!("{dir}/here");
        write(&tb, TONY, gone, "gone").unwrap();
        write(&tb, TONY, &format!("{here}.md"), "here").unwrap();
        let body = body
            .replace("(gone.md)", &format!("({target}.md)"))
            .replace("[[gone", &format!("[[{target}"))
            .replace("[[here", &format!("[[{here}"));
        write(&tb, TONY, source, &body).unwrap();
        let before = read(&tb, TONY, source).unwrap()["content"].clone();

        // The file vanishes behind the server's back.
        let real = dir.replace("@", "@jarvis.tony");
        let file = std::fs::read_dir(tmp.path().join(&real))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("gone.")
            })
            .unwrap();
        let away = tmp.path().join("away.md");
        std::fs::rename(&file, &away).unwrap();
        let missing = read(&tb, TONY, source).unwrap()["content"].clone();

        let mut at = source;
        for next in stops {
            call(
                &tb,
                TONY,
                "rename_memory_note",
                json!({"path": at, "new_path": next}),
            )
            .unwrap();
            at = next;
            assert_eq!(read(&tb, TONY, at).unwrap()["content"], missing, "{at}");
        }
        // Writing back exactly what was read changes nothing either.
        write(&tb, TONY, at, missing.as_str().unwrap()).unwrap();
        assert_eq!(read(&tb, TONY, at).unwrap()["content"], missing, "{at}");

        std::fs::rename(&away, &file).unwrap();
        assert_eq!(read(&tb, TONY, at).unwrap()["content"], before, "{at}");
    }
}

/// A made-up ID must not turn the link check into a test for channels or private notes.
#[test]
fn a_link_to_a_missing_id_reveals_no_channel_and_no_private_path() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    let refused = |source: &str, link: &str| {
        let error = write(&tb, TONY, source, link).unwrap_err();
        assert_eq!(error.code().as_str(), "path_not_permitted", "{link}");
        error.to_string()
    };
    let id = "0000000000000000";
    let hidden = refused("Agents/@/notes/a.md", &format!("[[Agents/ops/x.{id}]]"));
    let absent = refused("Agents/@/notes/a.md", &format!("[[Agents/nope/x.{id}]]"));
    assert_eq!(hidden.replace("ops", "nope"), absent);
    for private in ["@jarvis.tony", "@friday.pepper"] {
        refused(
            "Agents/team/a.md",
            &format!("[x](Agents/{private}/x.{id}.md)"),
        );
    }
    refused(
        "Agents/@/notes/a.md",
        &format!("[x](Agents/@friday.pepper/x.{id}.md)"),
    );
}

/// Swapping a placeholder for the real note: moving either note leaves the stale link readable as is.
#[test]
fn a_note_renamed_onto_a_deleted_path_does_not_take_over_its_links() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    let rename = |path: &str, new_path: &str| {
        let args = json!({"path": path, "new_path": new_path});
        call(&tb, TONY, "rename_memory_note", args).unwrap()
    };
    write(&tb, TONY, "Agents/team/INDEX.md", "placeholder").unwrap();
    write(&tb, TONY, "Agents/@/set/INDEX.md", "real").unwrap();
    write(&tb, TONY, "Agents/@/set/one.md", "[[Agents/team/INDEX|Up]]").unwrap();
    call(
        &tb,
        TONY,
        "delete_memory_note",
        json!({"path": "Agents/team/INDEX.md"}),
    )
    .unwrap();
    let stale = read(&tb, TONY, "Agents/@/set/one.md").unwrap()["content"].clone();
    rename("Agents/@/set/INDEX.md", "Agents/team/INDEX.md");
    rename("Agents/@/set/one.md", "Agents/team/one.md");
    assert_eq!(
        read(&tb, TONY, "Agents/team/one.md").unwrap()["content"],
        stale
    );
    assert!(stale.as_str().unwrap().starts_with("[[INDEX."), "{stale}");
}

/// Markdown tables need `\\|` inside a link, because a bare `|` would start a new cell.
#[test]
fn a_link_in_a_table_keeps_its_escaped_separator() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    let note = "Agents/@/notes/table.md";
    write(&tb, TONY, "Agents/team/Plan.md", "plan").unwrap();
    let row = |target: &str| {
        format!("| [[{target}\\|The plan]] | ![[{target}#Part\\|P]] | [[{target}\\|100]] |")
    };
    write(&tb, TONY, note, &row("Agents/team/Plan")).unwrap();
    let shown = |path: &str| {
        let args = json!({"path": path, "backlinks": true});
        let result = call(&tb, TONY, "read_memory_note", args).unwrap();
        result.structured_content.unwrap()
    };
    assert_eq!(shown(note)["content"], row("Agents/team/Plan"));
    assert_eq!(
        strings(&shown("Agents/team/Plan.md")["backlinks"]),
        vec![note]
    );
    let stored = std::fs::read_to_string(only_note(&tmp, "Agents/@jarvis.tony/notes")).unwrap();
    let file = only_note(&tmp, "Agents/team");
    let stem = file.file_stem().unwrap().to_str().unwrap().to_owned();
    assert_eq!(stored, row(&stem));

    // Moving the target and then the note rewrites the path and nothing else.
    for (from, to) in [
        ("Agents/team/Plan.md", "Agents/team/sub/Goal.md"),
        (note, "Agents/@/other/table.md"),
    ] {
        let args = json!({"path": from, "new_path": to});
        call(&tb, TONY, "rename_memory_note", args).unwrap();
    }
    let moved = shown("Agents/@/other/table.md");
    assert_eq!(moved["content"], row("Agents/team/sub/Goal"));
    // Saving what was read changes nothing.
    write(
        &tb,
        TONY,
        "Agents/@/other/table.md",
        moved["content"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(
        shown("Agents/@/other/table.md")["content"],
        moved["content"]
    );
}

/// No note can be outside the vault, so such a link is only text and must not block a save or a move.
#[test]
fn a_link_that_leaves_the_vault_never_blocks_the_note() {
    let body = "[a](../out.md) [b](/../out.md) [[../out|c]] [[x/../../out]] [d](Agents/../../out.md) [[/]]";
    for (dir, new) in [
        ("Agents/@jarvis.tony/notes", "Agents/@/other/n.md"),
        ("Agents/@jarvis.tony/notes", "Agents/team/n.md"),
        ("Agents/team/notes", "Agents/team/other/n.md"),
    ] {
        let tmp = TempDir::new().unwrap();
        let tb = toolbox(&tmp, Policy::Namespaced);
        // Written by an editor, not through the server.
        seed(&tmp, &format!("{dir}/n.md"), body);
        let path = format!("{}/n.md", dir.replace("@jarvis.tony", "@"));
        let shown = read(&tb, TONY, &path).unwrap()["content"].clone();
        let args = json!({"path": path, "new_path": new});
        call(&tb, TONY, "rename_memory_note", args).unwrap();
        assert_eq!(read(&tb, TONY, new).unwrap()["content"], shown);
        write(&tb, TONY, new, shown.as_str().unwrap()).unwrap();
        assert_eq!(read(&tb, TONY, new).unwrap()["content"], shown);
    }
}

/// The name Muninn adds to a link without an alias must not start a new table cell.
#[test]
fn an_added_alias_is_escaped_in_a_table_row() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    let note = "Agents/@/notes/table.md";
    write(&tb, TONY, "Agents/@/topics/plan.md", "plan").unwrap();
    let text =
        "[[plan]]\n| a | b |\n|---|---|\n| [[plan]] | [[plan#Part]] |\n> | [[plan]] | x |\ncell";
    write(&tb, TONY, note, text).unwrap();
    let link = "[[Agents/@/topics/plan";
    let expected = format!(
        "{link}|plan]]\n| a | b |\n|---|---|\n| {link}\\|plan]] | {link}#Part\\|plan]] |\n> | {link}\\|plan]] | x |\ncell"
    );
    let content = || {
        read(&tb, TONY, note).unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(content(), expected);

    // An edit sees only part of the row, or only the text after it.
    let edit = |search: &str, replace: &str| {
        let args = json!({"path": note, "search_string": search, "replace_string": replace});
        call(&tb, TONY, "edit_memory_note", args).unwrap();
    };
    edit(" x |", " [[plan]] |");
    edit("cell", "[[plan]]");
    let expected = expected
        .replace(" x |", &format!(" {link}\\|plan]] |"))
        .replace("cell", &format!("{link}|plan]]"));
    assert_eq!(content(), expected);

    // A link written before its target exists gets its alias when the target is created.
    write(
        &tb,
        TONY,
        "Agents/@/notes/early.md",
        "| [[Agents/@/topics/late]] |",
    )
    .unwrap();
    write(&tb, TONY, "Agents/@/topics/late.md", "late").unwrap();
    assert_eq!(
        read(&tb, TONY, "Agents/@/notes/early.md").unwrap()["content"],
        "| [[Agents/@/topics/late\\|late]] |"
    );
}

fn stored(tmp: &TempDir, dir: &str) -> String {
    let mut files = std::fs::read_dir(tmp.path().join(dir)).unwrap();
    std::fs::read_to_string(files.next().unwrap().unwrap().path()).unwrap()
}

/// `[[bin]]` in a TOML example is not a link, on disk or in what a caller reads.
#[test]
fn links_in_code_are_kept_as_written() {
    let body = "[[plan|p]]\n\n```toml\n[[bin]]\n[a](plan.md)\n```\n\n~~~\n[[plan]]\n~~~\n\n> ```\n> [[plan]]\n> ```\n\n\
        - item\n  ```\n  [[tool.zz.overrides]]\n  ```\n\n    more [[plan|p]]\n\ntext `[[foo.bar]]` ``a ` [[plan]]`` [[plan|p]]\n\n    [[indented]]\n";
    for (dir, shown) in [
        ("Agents/@jarvis.tony/code", "Agents/@"),
        ("Agents/team/code", "Agents/team"),
    ] {
        let tmp = TempDir::new().unwrap();
        let tb = toolbox(&tmp, Policy::Namespaced);
        let note = format!("{shown}/code/n.md");
        write(&tb, TONY, &format!("{shown}/topics/plan.md"), "plan").unwrap();
        write(&tb, TONY, &note, body).unwrap();
        let view = body.replace("[[plan|p]]", &format!("[[{shown}/topics/plan|p]]"));
        let content = |path: &str| {
            read(&tb, TONY, path).unwrap()["content"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(content(&note), view);
        let disk = stored(&tmp, dir);
        assert_eq!(disk.matches("[[plan.").count(), 3, "{disk}");
        assert!(disk.contains("\n[[bin]]\n[a](plan.md)\n"), "{disk}");

        // Appended text can be inside a block that the note already opened; an edit can too.
        let args = json!({"path": note, "content": "\n```\n[[one]]\n"});
        let append = |args: &Value| {
            let mut args = args.clone();
            args["append"] = json!(true);
            call(&tb, TONY, "write_memory_note", args).unwrap();
        };
        append(&args);
        append(&json!({"path": note, "content": "[[two]]\n"}));
        let entry =
            json!({"path": note, "content": "[[three]]\n```\n[[plan|p]]\n", "append": true});
        call(&tb, TONY, "write_memory_notes", json!({"notes": [entry]})).unwrap();
        let edit = json!({"path": note, "search_string": "[[bin]]", "replace_string": "[[lib]]"});
        call(&tb, TONY, "edit_memory_note", edit).unwrap();
        let view = format!(
            "{}\n```\n[[one]]\n[[two]]\n[[three]]\n```\n[[{shown}/topics/plan|p]]\n",
            view.replace("[[bin]]", "[[lib]]")
        );
        assert_eq!(content(&note), view);

        // A rename changes neither the examples in the moved note nor those that name it.
        let moved = format!("{shown}/moved/n.md");
        let args = json!({"path": note, "new_path": moved});
        call(&tb, TONY, "rename_memory_note", args).unwrap();
        assert_eq!(content(&moved), view);
        write(&tb, TONY, &format!("{shown}/code/lib.md"), "lib").unwrap();
        assert_eq!(content(&moved), view);
    }
}

/// A link stored by an older version inside code still must not name a note the reader cannot open.
#[test]
fn a_stored_link_in_code_stays_hidden_and_counts_as_no_backlink() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/@/topics/secret.md", "x").unwrap();
    let secret = std::fs::read_dir(tmp.path().join("Agents/@jarvis.tony/topics")).unwrap();
    let file = secret
        .last()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    let target = file.strip_suffix(".md").unwrap();
    seed(&tmp, "Agents/team/n.md", &format!("`[[{target}|s]]`"));
    seed(
        &tmp,
        "Agents/@jarvis.tony/notes/n.md",
        &format!("`[[{target}|s]]`"),
    );
    let team = read(&tb, TONY, "Agents/team/n.md").unwrap();
    assert!(
        !team["content"].as_str().unwrap().contains("secret"),
        "{team}"
    );
    let own = read(&tb, TONY, "Agents/@/notes/n.md").unwrap();
    assert_eq!(own["content"], "`[[Agents/@/topics/secret|s]]`");
    let args = json!({"path": "Agents/@/topics/secret.md", "backlinks": true});
    let note = call(&tb, TONY, "read_memory_note", args)
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(note["backlinks"], json!([]));
}

/// The `|` of a link example also separates cells, which must not hide that it is in code.
#[test]
fn links_in_code_in_a_table_are_kept_as_written() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    write(&tb, TONY, "Agents/@/topics/plan.md", "plan").unwrap();
    let p = "[[Agents/@/topics/plan";
    let code = "`[[a|b]]` | `x` ``[[c|d]] ` [[e]]``";
    let body = |bar: &str| {
        format!(
            "| {code} | {p}{bar}p]] |\n|---|---|\n| {p}{bar}`f` p]] | {code} {p}{bar}p]] |\n\n\
             > | a |\n> |---|\n> | {code} {p}{bar}p]] |\n\na | b\n--|--\n{code} | {p}{bar}p]]\n"
        )
    };
    write(&tb, TONY, "Agents/@/notes/n.md", &body("|")).unwrap();
    let note = read(&tb, TONY, "Agents/@/notes/n.md").unwrap();
    assert_eq!(note["content"], body("\\|"));
}

/// Text that opens `[[` without closing it must not swallow a later example.
#[test]
fn an_unclosed_bracket_does_not_reach_into_code() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    let body =
        "use [[ in bash\n\n```\n[[bin]]\n```\n\nor [[ as in `[[ -f x ]]`, `[[` and [[/real]]\n";
    write(&tb, TONY, "Agents/@/notes/n.md", body).unwrap();
    assert_eq!(
        read(&tb, TONY, "Agents/@/notes/n.md").unwrap()["content"],
        body
    );
}

/// An unescaped `|` splits the cell, so Muninn escapes it in every link of a table it writes.
#[test]
fn a_written_alias_is_escaped_in_a_table() {
    let tmp = TempDir::new().unwrap();
    let tb = toolbox(&tmp, Policy::Namespaced);
    let note = "Agents/@/notes/table.md";
    write(&tb, TONY, "Agents/@/topics/plan.md", "plan").unwrap();
    let p = "[[Agents/@/topics/plan";
    let content = |path: &str| {
        read(&tb, TONY, path).unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let text = [
        format!("{p}|a]]\n| no table {p}|a]] |\n"),
        format!("| {p}|a]] | b |\n|:--|--:|\n"),
        format!("| {p}|`f` 的事]] | {p}#H|a]] `[[x|y]]` |\n| {p}\\|a]] | ![[/pic.png|a|100]] |\n"),
        format!("> | a | b |\n> |---|---|\n> | {p}|a]] | [[/gone|a]] |\n"),
        format!("a | b\n--- | ---\n{p}|a]] | c\n\n{p}|a]]\n"),
        format!("```\n| a |\n|---|\n| {p}|a]] |\n```\n"),
    ];
    write(&tb, TONY, note, &text.join("\n")).unwrap();
    let expected = [
        text[0].clone(),
        format!("| {p}\\|a]] | b |\n|:--|--:|\n"),
        format!(
            "| {p}\\|`f` 的事]] | {p}#H\\|a]] `[[x|y]]` |\n| {p}\\|a]] | ![[/pic.png\\|a\\|100]] |\n"
        ),
        format!("> | a | b |\n> |---|---|\n> | {p}\\|a]] | [[/gone\\|a]] |\n"),
        format!("a | b\n--- | ---\n{p}\\|a]] | c\n\n{p}|a]]\n"),
        text[5].clone(),
    ];
    // The third part has no header of its own, so it is only a table when it follows the second.
    let joined = |parts: &[String]| parts.join("\n");
    let mut parts = expected.to_vec();
    parts[2] = text[2].clone();
    assert_eq!(content(note), joined(&parts));

    // Rows that arrive on their own belong to the table that is already there.
    let grow = "Agents/@/notes/grow.md";
    write(&tb, TONY, grow, "| a | b |\n|---|---|\n| old | c |\n").unwrap();
    let row = |n: &str| format!("| {p}|{n}]] | c |\n");
    let args = json!({"path": grow, "content": row("one"), "append": true});
    call(&tb, TONY, "write_memory_note", args).unwrap();
    let entry = json!({"path": grow, "content": row("two"), "append": true});
    call(&tb, TONY, "write_memory_notes", json!({"notes": [entry]})).unwrap();
    let args =
        json!({"path": grow, "search_string": "old", "replace_string": format!("{p}|new]]")});
    call(&tb, TONY, "edit_memory_note", args).unwrap();
    let rows: String = ["new", "one", "two"]
        .iter()
        .map(|n| format!("| {p}\\|{n}]] | c |\n"))
        .collect();
    assert_eq!(content(grow), format!("| a | b |\n|---|---|\n{rows}"));

    // What a caller reads is what an edit must search for.
    let args =
        json!({"path": grow, "search_string": format!("{p}\\|one]]"), "replace_string": "x"});
    call(&tb, TONY, "edit_memory_note", args).unwrap();

    // The diary has its own path to disk.
    let args = json!({"content": format!("| a |\n|---|\n| {p}|a]] |")});
    call(&tb, TONY, "append_diary_entry", args).unwrap();
    assert!(stored(&tmp, "Agents/@jarvis.tony/diary").contains("\\|a]] |"));
}
