use std::{fs, process::Command};
use tempfile::tempdir;

#[test]
fn offline_migration_is_non_destructive_and_preserves_link_identity() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("Agents/a.b.c/docs")).unwrap();
    fs::create_dir_all(root.join("Channels/team")).unwrap();
    fs::write(root.join("Agents/a.b.c/docs/Plan.a.b.c.md"), "private").unwrap();
    fs::write(root.join("Channels/team/Plan.md"), "shared").unwrap();
    fs::write(root.join("Plan.md"), "personal").unwrap();
    let source = root.join("Agents/a.b.c/MEMORY.a.b.c.md");
    let original = "[[Plan.a.b.c#todo|tasks]] [[Channels/team/Plan]] [see](Agents/a.b.c/docs/Plan.a.b.c.md) [[Plan]]";
    fs::write(&source, original).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_muninn"));
    cmd.arg("migrate").arg("--root-dir").arg(root);
    assert!(!cmd.output().unwrap().status.success());
    cmd.args(["--scope-map", r#"{"a.b.c":{"agent":"a","user":"b.c"}}"#]);
    assert!(cmd.status().unwrap().success());
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    let out = root.join("staged");
    cmd.arg("--output").arg(&out);
    assert!(cmd.status().unwrap().success());
    let only = |dir: &str, name: &str| {
        fs::read_dir(out.join(dir))
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_str().unwrap().starts_with(name))
            .unwrap()
            .path()
    };
    let own = only("Agents/@a.b~2ec/docs", "Plan.");
    let team = only("Agents/team", "Plan.");
    assert_ne!(own.file_name(), team.file_name());
    let body = fs::read_to_string(only("Agents/@a.b~2ec", "MEMORY.")).unwrap();
    assert_eq!(
        body,
        format!(
            "[[{}#todo|tasks]] [[{}|Plan]] [see]({}) [[Plan]]",
            own.file_stem().unwrap().to_str().unwrap(),
            team.file_stem().unwrap().to_str().unwrap(),
            own.strip_prefix(&out).unwrap().to_str().unwrap()
        )
    );
    assert!(!cmd.output().unwrap().status.success());
    assert_eq!(fs::read_to_string(source).unwrap(), original);
    assert_eq!(
        fs::read_to_string(root.join("Plan.md")).unwrap(),
        "personal"
    );
}

#[test]
fn acl_conversion_preserves_permissions_and_blocks_unreadable_links() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let acl = root.join("input.json");
    let out = root.join("output.json");
    let original = serde_json::json!({"channels":[{"path":"Channels/team","read":[{"agent":"a","user":"*"}],"write":[{"agent":"a","user":"x"}]}]});
    fs::write(&acl, original.to_string()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_muninn"));
    command
        .args(["migrate-acl", "--input"])
        .arg(&acl)
        .arg("--output")
        .arg(&out);
    assert!(command.status().unwrap().success());
    assert!(!command.output().unwrap().status.success());
    let mut expected = original.clone();
    expected["channels"][0]["path"] = "Agents/team".into();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&out).unwrap()).unwrap(),
        expected
    );
    fs::create_dir_all(root.join("Agents/b.x")).unwrap();
    fs::create_dir_all(root.join("Channels/team")).unwrap();
    fs::write(
        root.join("Agents/b.x/MEMORY.b.x.md"),
        "[[Channels/team/work]]",
    )
    .unwrap();
    fs::write(root.join("Channels/team/work.md"), "team").unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_muninn"))
        .args(["migrate", "--root-dir"])
        .arg(root)
        .arg("--channels-file")
        .arg(&acl)
        .output()
        .unwrap();
    assert!(run.status.success());
    assert!(
        String::from_utf8(run.stdout)
            .unwrap()
            .contains("unreadable")
    );
}

#[test]
fn invalid_inputs_never_publish_a_manifest() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("Agents/user.work")).unwrap();
    fs::write(root.join("Agents/user.work/wrong.md"), "wrong").unwrap();
    let out = root.join("output");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_muninn"));
    cmd.arg("migrate")
        .arg("--root-dir")
        .arg(root)
        .arg("--output")
        .arg(&out);
    assert!(!cmd.output().unwrap().status.success());
    assert!(!out.exists());
    assert_eq!(
        fs::read_to_string(root.join("Agents/user.work/wrong.md")).unwrap(),
        "wrong"
    );
}
