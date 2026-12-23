//! A rename rewrites every linking note, but must not keep a file open for each of them.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::Path;

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::ServiceExt;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::json;
use tokio::process::Command;

const LINKS: usize = 700;

/// Rename INDEX to HOME on a server that may open at most `limit` files.
async fn rename(root: &Path, limit: usize) -> CallToolResult {
    let service = ()
        .serve(
            TokioChildProcess::new(Command::new("sh").configure(|cmd| {
                cmd.args(["-c", "ulimit -n \"$1\" && exec \"$0\""])
                    .arg(env!("CARGO_BIN_EXE_muninn"))
                    .arg(limit.to_string())
                    .env("MUNINN_LOCK_DIR", root.with_extension("locks"))
                    .env("MUNINN_LOCK_STRIPES", "16")
                    .env("MUNINN_ROOT_DIR", root)
                    .env("MUNINN_TRANSPORT", "stdio");
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let args = json!({
        "agent": "jarvis", "user": "tony",
        "path": "Agents/@/projects/INDEX.md", "new_path": "Agents/@/projects/HOME.md"
    });
    let params = CallToolRequestParams::new("rename_memory_note")
        .with_arguments(args.as_object().unwrap().clone());
    let result = service.call_tool(params).await.unwrap();
    service.cancel().await.unwrap();
    result
}

fn contents(dir: &Path) -> BTreeMap<String, String> {
    let entries = std::fs::read_dir(dir).unwrap().flatten();
    entries
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read_to_string(e.path()).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn a_rename_stays_below_the_open_file_limit_or_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    let dir = root.join("Agents/@jarvis.tony/projects");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("INDEX.zzzzzzzzzzzzzzzz.md"), "# Index").unwrap();
    for i in 0..LINKS {
        let note = dir.join(format!("note-{i}.{i:016}.md"));
        std::fs::write(note, "[[INDEX.zzzzzzzzzzzzzzzz|INDEX]]").unwrap();
    }
    let before = contents(&dir);

    let refused = rename(&root, 256).await;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    assert!(
        contents(&dir) == before,
        "a refused rename changed the vault"
    );

    // Fewer than one file per linking note.
    let renamed = rename(&root, 680).await;
    assert_ne!(renamed.is_error, Some(true), "{renamed:?}");
    let after = contents(&dir);
    assert_eq!(after.len(), LINKS + 1);
    assert!(after.contains_key("HOME.zzzzzzzzzzzzzzzz.md"));
    let linked = |c: &&String| c.contains("[[HOME.zzzzzzzzzzzzzzzz|");
    assert_eq!(after.values().filter(linked).count(), LINKS);
}
