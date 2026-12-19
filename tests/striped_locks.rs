//! Real subprocesses exercise advisory locks independently of process-local mutexes.
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::Utf8PathBuf;
use muninn::path::{PathResolver, VirtualPath};
use muninn::scheme::Scheme;
use muninn::storage::{ExpectedState, Storage};
use muninn::write_locks::WriteLocks;

struct Worker(Child);

impl std::ops::Deref for Worker {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Worker {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn storage(base: &Path, stripes: usize) -> Storage {
    let root = base.join("vault");
    std::fs::create_dir_all(&root).unwrap();
    let resolver = PathResolver::new(
        root,
        Utf8PathBuf::from("Managed"),
        Scheme::parse("").unwrap(),
    );
    let locks = Arc::new(WriteLocks::new(&base.join("locks"), stripes).unwrap());
    Storage::new(resolver, true, false, &[], locks)
}

fn note(storage: &Storage, name: &str) -> muninn::path::PhysicalPath {
    storage
        .resolver()
        .resolve("", &VirtualPath::new(name).unwrap())
        .unwrap()
}

fn wait_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("child timed out (possible deadlock)");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn spawn(base: &Path, mode: &str, id: &str) -> Worker {
    Worker(
        Command::new(std::env::current_exe().unwrap())
            .args(["striped_child", "--exact"])
            .env("MUNINN_STRIPED_TEST_BASE", base)
            .env("MUNINN_STRIPED_TEST_MODE", mode)
            .env("MUNINN_STRIPED_TEST_ID", id)
            .spawn()
            .unwrap(),
    )
}

#[test]
fn striped_child() {
    let Ok(base) = std::env::var("MUNINN_STRIPED_TEST_BASE") else {
        return;
    };
    let base = Path::new(&base);
    let mode = std::env::var("MUNINN_STRIPED_TEST_MODE").unwrap();
    let id = std::env::var("MUNINN_STRIPED_TEST_ID").unwrap();
    let storage = storage(base, 3);
    let target = note(&storage, "Agents/deep/note.md");
    std::fs::write(base.join(format!("ready-{id}")), "").unwrap();
    match mode.as_str() {
        "append" => {
            wait_file(&base.join("start"));
            for i in 0..8 {
                storage
                    .read_modify_write(&target, |current| {
                        std::thread::sleep(Duration::from_millis(1));
                        Ok(format!("{}{id}:{i}\n", current.unwrap_or_default()))
                    })
                    .unwrap();
            }
        }
        "crash" => {
            storage
                .read_modify_write(&target, |_| {
                    std::fs::write(base.join("held"), "").unwrap();
                    loop {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                })
                .unwrap();
        }
        "write" => {
            storage.write_atomic(&target, "new").unwrap();
        }
        "edit" => {
            storage.edit_search_replace(&target, "old", "new").unwrap();
        }
        "edit_with" => {
            storage.edit_with(&target, |_| Ok("new".into())).unwrap();
        }
        "delete" => {
            storage.delete(&target).unwrap();
        }
        "cas" => {
            storage
                .write_conditional(
                    &target,
                    "new",
                    ExpectedState::Version(&muninn::storage::content_version(b"old")),
                )
                .unwrap();
        }
        "batch" => {
            storage
                .write_atomic_many(&[(&target, "new")], |_| {})
                .unwrap();
        }
        "rename" => {
            let dest = note(&storage, "Agents/moved.md");
            storage
                .rename_many(&target, "old", &[(&dest, "new", None)], |_| {})
                .unwrap();
        }
        _ => panic!("unknown test mode"),
    }
}

#[test]
fn conditional_write_leaves_no_sidecars_and_empty_directories_can_be_pruned() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = storage(tmp.path(), 3);
    let target = note(&storage, "Agents/deep/note.md");
    storage
        .write_conditional(&target, "hello", ExpectedState::Absent)
        .unwrap();
    assert_eq!(
        std::fs::read_dir(target.as_path().parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    storage.delete(&target).unwrap();
    storage.prune_empty_parents(&target, "");
    assert!(!tmp.path().join("vault/Agents/deep").exists());
}

#[test]
fn subprocess_appends_and_simultaneous_layout_initialization_lose_no_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let mut children: Vec<_> = (0..4)
        .map(|i| spawn(tmp.path(), "append", &i.to_string()))
        .collect();
    for i in 0..4 {
        wait_file(&tmp.path().join(format!("ready-{i}")));
    }
    std::fs::write(tmp.path().join("start"), "").unwrap();
    for child in &mut children {
        assert!(wait(child).success());
    }
    let content = std::fs::read_to_string(tmp.path().join("vault/Agents/deep/note.md")).unwrap();
    let lines: std::collections::BTreeSet<_> = content.lines().collect();
    assert_eq!(lines.len(), 32);
    assert_eq!(content.lines().count(), 32);
}

#[test]
fn every_mutation_waits_for_the_same_cross_process_stripe() {
    for mode in [
        "write",
        "edit",
        "edit_with",
        "delete",
        "cas",
        "batch",
        "rename",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let storage = storage(tmp.path(), 3);
        let target = note(&storage, "Agents/deep/note.md");
        storage.write_atomic(&target, "old").unwrap();
        let locks = WriteLocks::new(&tmp.path().join("locks"), 3).unwrap();
        let held = locks
            .acquire(["Agents/deep/note.md", "Agents/moved.md"])
            .unwrap();
        let mut child = spawn(tmp.path(), mode, "worker");
        wait_file(&tmp.path().join("ready-worker"));
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            child.try_wait().unwrap().is_none(),
            "{mode} bypassed stripe lock"
        );
        assert_eq!(storage.read(&target).unwrap(), "old");
        drop(held);
        assert!(wait(&mut child).success(), "{mode} failed");
    }
}

#[test]
fn killed_writer_releases_lock_and_preserves_original_note() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = storage(tmp.path(), 3);
    let target = note(&storage, "Agents/deep/note.md");
    storage.write_atomic(&target, "old").unwrap();
    let mut child = spawn(tmp.path(), "crash", "worker");
    wait_file(&tmp.path().join("held"));
    child.kill().unwrap();
    assert!(!wait(&mut child).success());
    assert_eq!(storage.read(&target).unwrap(), "old");
    storage
        .read_modify_write(&target, |old| Ok(format!("{} recovered", old.unwrap())))
        .unwrap();
    assert_eq!(storage.read(&target).unwrap(), "old recovered");
    assert_eq!(
        std::fs::read_dir(target.as_path().parent().unwrap())
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn collisions_duplicates_and_opposite_order_batches_do_not_deadlock() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Arc::new(storage(tmp.path(), 1));
    let b = Arc::new(storage(tmp.path(), 1));
    let (tx, rx) = std::sync::mpsc::channel();
    let workers: Vec<_> = [a, b]
        .into_iter()
        .enumerate()
        .map(|(i, storage)| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let x = note(&storage, "Agents/a.md");
                let y = note(&storage, "Agents/b.md");
                for _ in 0..4 {
                    let files = if i == 0 {
                        vec![(&x, "a"), (&y, "b"), (&x, "last")]
                    } else {
                        vec![(&y, "b"), (&x, "last")]
                    };
                    storage.write_atomic_many(&files, |_| {}).unwrap();
                }
                tx.send(()).unwrap();
            })
        })
        .collect();
    for _ in 0..2 {
        rx.recv_timeout(Duration::from_secs(60))
            .expect("possible deadlock");
    }
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("vault/Agents/a.md")).unwrap(),
        "last"
    );
}

#[test]
fn stale_rename_snapshots_never_overwrite_or_delete_concurrent_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = storage(tmp.path(), 1);
    let source = note(&storage, "Agents/source.md");
    let dest = note(&storage, "Agents/dest.md");
    let referrer = note(&storage, "Agents/ref.md");
    storage.write_atomic(&source, "source").unwrap();
    storage.write_atomic(&referrer, "new referrer").unwrap();
    assert!(
        storage
            .rename_many(
                &source,
                "source",
                &[
                    (&dest, "moved", None),
                    (&referrer, "rewritten", Some("old referrer"))
                ],
                |_| {}
            )
            .is_err()
    );
    assert_eq!(storage.read(&referrer).unwrap(), "new referrer");
    assert!(!dest.as_path().exists());
    storage.write_atomic(&source, "new source").unwrap();
    assert!(
        storage
            .rename_many(&source, "source", &[(&dest, "moved", None)], |_| {})
            .is_err()
    );
    assert_eq!(storage.read(&source).unwrap(), "new source");
    storage.write_atomic(&dest, "existing").unwrap();
    assert!(
        storage
            .rename_many(&source, "new source", &[(&dest, "moved", None)], |_| {})
            .is_err()
    );
    assert_eq!(storage.read(&dest).unwrap(), "existing");
}

#[test]
fn layout_rejects_inconsistent_rules_and_bounds_files_by_stripe_count() {
    let tmp = tempfile::tempdir().unwrap();
    let locks = WriteLocks::new(tmp.path(), 3).unwrap();
    for i in 0..10_000 {
        drop(
            locks
                .acquire([format!("Agents/note-{i}.md").as_str()])
                .unwrap(),
        );
    }
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 5);
    assert!(WriteLocks::new(tmp.path(), 4).is_err());
    for invalid in [0, 65_537, usize::MAX] {
        assert!(WriteLocks::new(tmp.path(), invalid).is_err());
    }
    assert!(WriteLocks::new(Path::new("relative"), 256).is_err());
    let other = tempfile::tempdir().unwrap();
    let restarted = WriteLocks::new(tmp.path(), 3).unwrap();
    let independent = WriteLocks::new(other.path(), 3).unwrap();
    assert_eq!(locks.stripe("Agents/a.md"), restarted.stripe("Agents/a.md"));
    assert_eq!(
        locks.stripe("Agents/a.md"),
        independent.stripe("Agents/a.md")
    );
    std::fs::write(tmp.path().join("layout"), "unknown scheme").unwrap();
    assert!(WriteLocks::new(tmp.path(), 3).is_err());
}

#[test]
fn interrupted_layout_initialization_recovers_with_bounded_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("layout.pending"), "partial").unwrap();
    WriteLocks::new(tmp.path(), 3).unwrap();
    assert!(!tmp.path().join("layout.pending").exists());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn symlinked_layout_and_stripes_are_rejected() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    let locks = WriteLocks::new(tmp.path(), 1).unwrap();
    symlink(outside.path(), tmp.path().join("stripe-00000.lock")).unwrap();
    assert!(locks.acquire(["note.md"]).is_err());
    let other = tempfile::tempdir().unwrap();
    symlink(outside.path(), other.path().join("layout")).unwrap();
    assert!(WriteLocks::new(other.path(), 1).is_err());
    assert_eq!(std::fs::metadata(outside.path()).unwrap().len(), 0);
}

#[test]
fn stripe_hash_protocol_has_stable_utf8_vectors() {
    let tmp = tempfile::tempdir().unwrap();
    let locks = WriteLocks::new(tmp.path(), 257).unwrap();
    assert_eq!(locks.stripe("Agents/a.md"), 4);
    assert_eq!(locks.stripe("Agents/翰翰/note.md"), 233);
    assert_eq!(locks.stripe("Agents/jarvis.tony/n.jarvis.tony.md"), 157);
}

#[test]
fn errors_and_panics_release_both_locks() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = storage(tmp.path(), 1);
    let target = note(&storage, "Agents/note.md");
    storage.write_atomic(&target, "old").unwrap();
    assert!(
        storage
            .read_modify_write(&target, |_| Err(muninn::MuninnError::Conflict))
            .is_err()
    );
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = storage.read_modify_write(&target, |_| panic!("injected panic"));
    }));
    assert!(unwind.is_err());
    storage
        .read_modify_write(&target, |old| Ok(format!("{} recovered", old.unwrap())))
        .unwrap();
    assert_eq!(storage.read(&target).unwrap(), "old recovered");
}

#[cfg(target_os = "linux")]
#[test]
fn descriptors_are_bounded_and_close_after_each_operation() {
    let tmp = tempfile::tempdir().unwrap();
    let locks = WriteLocks::new(tmp.path(), 3).unwrap();
    let count = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .filter(|path| path.starts_with(tmp.path()))
            .count()
    };
    assert_eq!(count(), 0);
    {
        let keys: Vec<_> = (0..100).map(|i| format!("{i}.md")).collect();
        let _guard = locks.acquire(keys.iter().map(String::as_str)).unwrap();
        assert_eq!(count(), 3);
    }
    assert_eq!(count(), 0);
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 5);
}

#[cfg(unix)]
#[test]
fn directory_aliases_and_rendered_scopes_use_the_actual_vault_relative_key() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    std::fs::create_dir_all(root.join("Agents/real")).unwrap();
    std::os::unix::fs::symlink("real", root.join("Agents/alias")).unwrap();
    let locks = Arc::new(WriteLocks::new(&tmp.path().join("locks"), 257).unwrap());
    let resolver = PathResolver::new(
        root.clone(),
        Utf8PathBuf::from("Managed"),
        Scheme::parse("").unwrap(),
    );
    let storage = Storage::new(resolver, true, false, &[], locks.clone());
    let alias = note(&storage, "Agents/alias/new/n.md");
    storage.write_atomic(&alias, "through alias").unwrap();
    let id = locks.stripe("Agents/real/new/n.md");
    assert!(
        tmp.path()
            .join(format!("locks/stripe-{id:05}.lock"))
            .exists()
    );
    assert_eq!(
        std::fs::read_dir(tmp.path().join("locks")).unwrap().count(),
        3
    );
    assert_eq!(
        std::fs::read_to_string(root.join("Agents/real/new/n.md")).unwrap(),
        "through alias"
    );
    let resolver = PathResolver::new(
        root,
        Utf8PathBuf::from("Agents"),
        Scheme::parse("<agent>.<user>").unwrap(),
    );
    let storage = Storage::new(resolver, true, false, &[], locks.clone());
    let target = storage
        .resolver()
        .resolve("jarvis.tony", &VirtualPath::new("Agents/@/n.md").unwrap())
        .unwrap();
    storage.write_atomic(&target, "scoped").unwrap();
    let id = locks.stripe(
        target
            .as_path()
            .strip_prefix(tmp.path().join("vault"))
            .unwrap()
            .to_str()
            .unwrap(),
    );
    assert!(
        tmp.path()
            .join(format!("locks/stripe-{id:05}.lock"))
            .exists()
    );
}
