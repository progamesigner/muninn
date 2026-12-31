//! Exercise recovery with separate Vault, indexing Search, follower Search, and API processes.
#![cfg(feature = "distributed")]

mod common;

use std::net::TcpListener;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::time::sleep;

const PERSONA: &str = "Agents/@/PERSONA.md";

#[test]
fn role_info_works_without_runtime_configuration() {
    for bin in [
        env!("CARGO_BIN_EXE_muninn"),
        env!("CARGO_BIN_EXE_muninn-api"),
        env!("CARGO_BIN_EXE_muninn-vault"),
        env!("CARGO_BIN_EXE_muninn-search"),
    ] {
        for flag in ["--version", "--help"] {
            let output = std::process::Command::new(bin)
                .env_remove("MUNINN_SEARCH_DIR")
                .arg(flag)
                .output()
                .unwrap();
            assert!(output.status.success(), "{bin} {flag}: {output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains(if flag == "--version" {
                env!("CARGO_PKG_VERSION")
            } else {
                "Usage:"
            }));
        }
    }
}

struct Role {
    command: Command,
    url: String,
}

impl Role {
    fn new(bin: &str, root: &std::path::Path) -> Self {
        let bind = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut command = Command::new(bin);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("MUNINN_") {
                command.env_remove(name);
            }
        }
        command
            .kill_on_drop(true)
            .env(
                "MUNINN_LOCK_DIR",
                root.join(format!("locks-{}", bind.port())),
            )
            .env("MUNINN_RPC_TOKEN", "test-service-token")
            .env("MUNINN_HTTP_BIND", bind.to_string());
        Self {
            command,
            url: format!("http://{bind}"),
        }
    }

    async fn start(&mut self, http: &Client) -> Child {
        let mut child = self.command.spawn().unwrap();
        self.wait_ready(http, &mut child).await;
        child
    }

    async fn wait_ready(&self, http: &Client, child: &mut Child) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            assert_eq!(child.try_wait().unwrap(), None, "{} exited", self.url);
            if let Ok(response) = http.get(format!("{}/readyz", self.url)).send().await
                && response.status().is_success()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} did not become ready",
                self.url
            );
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn call(&self, http: &Client, name: &str, mut args: Value) -> Value {
        args["agent"] = json!("jarvis");
        args["user"] = json!("tony");
        let body: Value = http
            .post(format!("{}/mcp", self.url))
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(body["result"].is_object(), "{body}");
        body["result"].clone()
    }

    async fn metric(&self, http: &Client, name: &str) -> u64 {
        let body = http
            .get(format!("{}/metrics", self.url))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        body.lines()
            .find_map(|l| l.strip_prefix(&format!("muninn_{name} ")))
            .unwrap()
            .parse()
            .unwrap()
    }

    async fn wait_for_hit(&self, http: &Client, word: &str) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let result = self
                .call(
                    http,
                    "recall_memory_notes",
                    json!({"query":word,"filters":[]}),
                )
                .await;
            if result["structuredContent"]["hits"][0]["path"] == PERSONA {
                break;
            }
            assert!(Instant::now() < deadline, "missing {word}: {result}");
            sleep(Duration::from_millis(100)).await;
        }
    }
}

#[tokio::test]
async fn follower_serves_during_outages_and_catches_up_after_vault_epoch_change() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("vault");
    std::fs::create_dir(&data).unwrap();
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(40))
        .build()
        .unwrap();

    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), root);
    vault.command.env("MUNINN_ROOT_DIR", &data);
    let mut writer = vault.start(&http).await;

    let mut indexer = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    indexer
        .command
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_DIR", root.join("indexer"));
    let mut publisher = indexer.start(&http).await;

    let mut reader = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    reader
        .command
        .env("MUNINN_INDEXER_URL", &indexer.url)
        .env("MUNINN_SEARCH_DIR", root.join("reader"));
    let mut follower = reader.start(&http).await;

    let mut api = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    api.command
        .env("MUNINN_SEARCH_URL", &reader.url)
        .env("MUNINN_VAULT_URL", &vault.url);
    let _server = api.start(&http).await;

    let write = api
        .call(
            &http,
            "write_memory_note",
            json!({"path":PERSONA,"content":"albatross"}),
        )
        .await;
    assert_ne!(write["isError"], true, "{write}");
    let read = api
        .call(&http, "read_memory_note", json!({"path":PERSONA}))
        .await;
    assert_eq!(read["structuredContent"]["content"], "albatross", "{read}");
    api.wait_for_hit(&http, "albatross").await;

    let note = data
        .join("Agents/@jarvis.tony")
        .join(format!("{}.md", common::stem(&data, "PERSONA")));
    let dirs = [
        root.join("indexer/snapshots"),
        root.join("reader/snapshots"),
    ];
    let deadline = Instant::now() + Duration::from_secs(60);
    let first = reader.metric(&http, "sequence").await;
    for (role, dir) in [&indexer, &reader].into_iter().zip(&dirs) {
        loop {
            if role.metric(&http, "checkpoint_pending").await == 0
                && role.metric(&http, "checkpoint_sequence").await == first
                && let Ok(bytes) = std::fs::read(dir.join("CURRENT"))
                && serde_json::from_slice::<Value>(&bytes).unwrap()["cursor"]["sequence"] == first
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "initial checkpoint did not finish"
            );
            sleep(Duration::from_millis(100)).await;
        }
        std::fs::rename(dir.join("chunks"), dir.join("saved")).unwrap();
        std::fs::write(
            dir.join("chunks"),
            "simulate unavailable checkpoint storage",
        )
        .unwrap();
    }
    let stem = common::stem(&data, "PERSONA");
    std::fs::write(
        note.with_file_name("log.0123456789abcdef.md"),
        format!("[[{stem}]]"),
    )
    .unwrap();
    for marker in ["petrel", "cormorant"] {
        std::fs::write(&note, marker).unwrap();
        tokio::time::timeout(Duration::from_secs(20), api.wait_for_hit(&http, marker))
            .await
            .expect("replication blocked on checkpoint storage");
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let latest = reader.metric(&http, "sequence").await;
    assert!(latest > first);
    for role in [&reader, &indexer] {
        assert_eq!(role.metric(&http, "sequence").await, latest);
        while role.metric(&http, "checkpoint_failures_total").await == 0 {
            assert!(Instant::now() < deadline, "checkpoint failure not observed");
            sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(role.metric(&http, "checkpoint_pending").await, 1);
        assert_eq!(role.metric(&http, "checkpoint_sequence").await, first);
        assert_eq!(role.metric(&http, "subscription_retries_total").await, 0);
    }
    for dir in &dirs {
        std::fs::remove_file(dir.join("chunks")).unwrap();
        std::fs::rename(dir.join("saved"), dir.join("chunks")).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    for role in [&reader, &indexer] {
        while role.metric(&http, "checkpoint_pending").await != 0 {
            assert!(Instant::now() < deadline, "checkpoint retry stalled");
            sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(role.metric(&http, "checkpoint_sequence").await, latest);
        assert!(role.metric(&http, "checkpoint_failures_total").await > 0);
    }

    writer.kill().await.unwrap();
    publisher.kill().await.unwrap();
    let fallback = api
        .call(
            &http,
            "read_memory_note",
            json!({"path":PERSONA,"backlinks":true}),
        )
        .await;
    assert_eq!(
        fallback["structuredContent"]["content"], "cormorant",
        "{fallback}"
    );
    // Search builds this index only now, when it first stands in for Vault.
    assert_eq!(
        fallback["structuredContent"]["backlinks"],
        json!(["Agents/@/log.md"])
    );
    assert_eq!(fallback["structuredContent"]["stale"], true);
    let context = api.call(&http, "load_session_context", json!({})).await;
    assert!(
        context["structuredContent"]["rendered"]
            .as_str()
            .unwrap()
            .contains("cormorant")
    );

    let http_context = http
        .get(format!("{}/v1/context?agent=jarvis&user=tony", api.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(http_context.contains("cormorant"), "{http_context}");

    // A fresh API can serve an authorized scope while both upstream writers are offline.
    let grants = root.join("grants.json");
    std::fs::write(
        &grants,
        json!({"tokens":[{"token":"scoped-test","scopes":{"agent":"jarvis","user":"tony"}}]})
            .to_string(),
    )
    .unwrap();
    let mut extra = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    extra
        .command
        .env("MUNINN_SEARCH_URL", &reader.url)
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_HTTP_TOKENS_FILE", grants);
    let _second = extra.start(&http).await;
    let metrics = format!("{}/metrics", extra.url);
    assert_eq!(http.get(&metrics).send().await.unwrap().status(), 401);
    let body = http
        .get(metrics)
        .bearer_auth("scoped-test")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.lines().any(|l| l == "muninn_unknown_writes_total 0"));
    for (user, status) in [("tony", 200), ("other", 403)] {
        let result = http
            .get(format!("{}/v1/context?agent=jarvis&user={user}", extra.url))
            .bearer_auth("scoped-test")
            .send()
            .await
            .unwrap();
        assert_eq!(result.status().as_u16(), status);
        let text = result.text().await.unwrap();
        assert_eq!(text.contains("cormorant"), status == 200);
    }

    let start = Instant::now();
    let error = api
        .call(
            &http,
            "write_memory_note",
            json!({"path":PERSONA,"content":"forbidden"}),
        )
        .await;
    assert_eq!(error["isError"], true, "{error}");
    assert_eq!(
        error["structuredContent"]["code"], "vault_unavailable",
        "{error}"
    );
    assert_eq!(error["structuredContent"]["retryable"], true);
    assert!(start.elapsed() >= Duration::from_secs(4));
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "cormorant");

    // Warming nodes can exchange RPCs but must not serve their old checkpoints.
    follower.kill().await.unwrap();
    let mut restored_reader = reader.command.spawn().unwrap();
    let mut restored_indexer = indexer.command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    for role in [&reader, &indexer] {
        loop {
            if http
                .get(format!("{}/healthz", role.url))
                .send()
                .await
                .is_ok()
                && role.metric(&http, "checkpoint_sequence").await == latest
            {
                break;
            }
            assert!(Instant::now() < deadline);
            sleep(Duration::from_millis(50)).await;
        }
        sleep(Duration::from_millis(500)).await;
        assert_eq!(
            http.get(format!("{}/readyz", role.url))
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        let mut rpc = wire::cluster_client::ClusterClient::connect(role.url.clone())
            .await
            .unwrap();
        let err = rpc
            .execute(authorized(wire::Call::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
    }
    std::fs::write(&note, "kingfisher").unwrap();
    let _restored_vault = vault.start(&http).await;
    indexer.wait_ready(&http, &mut restored_indexer).await;
    reader.wait_ready(&http, &mut restored_reader).await;
    assert_eq!(reader.metric(&http, "sequence").await, 2);
    api.wait_for_hit(&http, "kingfisher").await;
    let stale = api
        .call(
            &http,
            "recall_memory_notes",
            json!({"query":"cormorant","filters":[]}),
        )
        .await;
    assert_eq!(stale["structuredContent"]["hits"], json!([]));
}

#[tokio::test]
async fn publisher_failover_and_rejoin() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("vault");
    std::fs::create_dir(&data).unwrap();
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(35))
        .build()
        .unwrap();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), root);
    let mut first = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    let mut second = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    vault.command.env("MUNINN_ROOT_DIR", &data).env(
        "MUNINN_SEARCH_PEERS",
        format!("{},{}", first.url, second.url),
    );
    for (role, dir) in [(&mut first, "one"), (&mut second, "two")] {
        role.command
            .env("MUNINN_ADVERTISE_URL", &role.url)
            .env("MUNINN_VAULT_URL", &vault.url)
            .env("MUNINN_SEARCH_DIR", root.join(dir));
    }
    let writer = vault.start(&http).await;
    let mut leader = first.start(&http).await;
    let follower = second.start(&http).await;
    let mut api = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    api.command
        .env("MUNINN_SEARCH_URL", &second.url)
        .env("MUNINN_VAULT_URL", &vault.url);
    let _api = api.start(&http).await;
    for word in ["starling", "tern"] {
        if word == "tern" {
            let deadline = Instant::now() + Duration::from_secs(60);
            while first.metric(&http, "checkpoint_pending").await != 0 {
                assert!(Instant::now() < deadline);
                sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(first.metric(&http, "checkpoint_sequence").await, 1);
            leader.kill().await.unwrap();
        }
        let result = api
            .call(
                &http,
                "write_memory_note",
                json!({"path":PERSONA,"content":word}),
            )
            .await;
        assert_ne!(result["isError"], true, "{result}");
        api.wait_for_hit(&http, word).await;
    }
    let _rejoined = first.start(&http).await;
    assert_eq!(
        first.metric(&http, "sequence").await,
        second.metric(&http, "sequence").await
    );
    assert_eq!(first.metric(&http, "sequence").await, 2);
    let mut observe = Role::new(env!("CARGO_BIN_EXE_muninn-api"), root);
    observe
        .command
        .env("MUNINN_SEARCH_URL", &first.url)
        .env("MUNINN_VAULT_URL", &vault.url);
    let _observe = observe.start(&http).await;
    observe.wait_for_hit(&http, "tern").await;
    let result = api
        .call(
            &http,
            "write_memory_note",
            json!({"path":PERSONA,"content":"pelican"}),
        )
        .await;
    assert_ne!(result["isError"], true, "{result}");
    observe.wait_for_hit(&http, "pelican").await;
    let stats = http
        .get(format!("{}/metrics", vault.url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        stats
            .lines()
            .any(|l| l == "muninn_publisher_elections_total 2"),
        "{stats}"
    );
    // Open subscriptions must not keep the publisher, then Vault, running after SIGTERM.
    #[cfg(unix)]
    for (name, mut child) in [("publisher", follower), ("Vault", writer)] {
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
        let exit = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        assert!(exit.expect(name).unwrap().success());
    }
}

mod wire {
    tonic::include_proto!("muninn.v1");
}

/// A write that waits too long for another one must be refused for good, not applied later.
#[tokio::test]
async fn a_write_answered_while_queued_never_lands_later() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    std::fs::create_dir(&root).unwrap();
    let http = Client::new();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), dir.path());
    let locks = dir.path().join("vault-locks");
    vault
        .command
        .env("MUNINN_ROOT_DIR", &root)
        .env("MUNINN_LOCK_DIR", &locks);
    let _vault = vault.start(&http).await;
    let mut api = Role::new(env!("CARGO_BIN_EXE_muninn-api"), dir.path());
    api.command
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_URL", "http://127.0.0.1:1");
    let _api = api.start(&http).await;

    // Stands in for any long operation of another writer.
    let busy = std::fs::File::create(locks.join("notes.lock")).unwrap();
    busy.lock().unwrap();
    let write = json!({"path": "Agents/@/notes/log.md", "content": "ONCE", "append": true});
    let started = Instant::now();
    let answer = api.call(&http, "write_memory_note", write.clone()).await;
    assert!(started.elapsed() < Duration::from_secs(40));
    busy.unlock().unwrap();
    sleep(Duration::from_secs(1)).await;
    let read = json!({"path": "Agents/@/notes/log.md"});
    let note = api.call(&http, "read_memory_note", read.clone()).await;
    assert_eq!(
        note["structuredContent"]["code"], "not_found",
        "answered {answer}, then applied"
    );
    assert_eq!(answer["structuredContent"]["code"], "vault_unavailable");
    assert_eq!(answer["structuredContent"]["retryable"], true);
    assert_eq!(api.metric(&http, "refused_writes_total").await, 1);

    api.call(&http, "write_memory_note", write).await;
    let note = api.call(&http, "read_memory_note", read).await;
    assert_eq!(note["structuredContent"]["content"], "ONCE");
}

/// Health checks once stayed green for ten minutes while every request waited for one writer.
#[tokio::test]
async fn health_checks_notice_requests_stuck_behind_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    std::fs::create_dir(&root).unwrap();
    let http = Client::new();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), dir.path());
    let locks = dir.path().join("vault-locks");
    vault
        .command
        .env("MUNINN_ROOT_DIR", &root)
        .env("MUNINN_LOCK_DIR", &locks);
    let _vault = vault.start(&http).await;
    let mut api = Role::new(env!("CARGO_BIN_EXE_muninn-api"), dir.path());
    api.command
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_URL", "http://127.0.0.1:1");
    let _api = api.start(&http).await;
    let status = async |path: &str| {
        let url = format!("{}/{path}", vault.url);
        http.get(url).send().await.unwrap().status().as_u16()
    };
    let write = |name: &str| json!({"path": format!("Agents/@/notes/{name}.md"), "content": "x"});

    let busy = std::fs::File::create(locks.join("notes.lock")).unwrap();
    busy.lock().unwrap();
    let queued = api.call(&http, "write_memory_note", write("queued"));
    let watch = async {
        let started = Instant::now();
        while status("readyz").await == 200 {
            assert!(started.elapsed() < Duration::from_secs(20), "still ready");
            sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(status("healthz").await, 200);
        let next = api.call(&http, "write_memory_note", write("next")).await;
        assert_eq!(next["structuredContent"]["code"], "vault_unavailable");
        assert!(started.elapsed() < Duration::from_secs(24), "{next}");
        busy.unlock().unwrap();
    };
    let (queued, ()) = tokio::join!(queued, watch);
    assert_eq!(queued["isError"], false, "{queued}");
    assert_eq!(api.metric(&http, "refused_writes_total").await, 1);
    assert_eq!(status("readyz").await, 200);
    let next = api.call(&http, "write_memory_note", write("next")).await;
    assert_eq!(next["isError"], false, "{next}");
}

/// A restart is when someone looks for the leftovers of an interrupted rename.
#[tokio::test]
async fn duplicate_ids_are_counted_before_the_first_request() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    let notes = root.join("Agents/@jarvis.tony/notes");
    std::fs::create_dir_all(&notes).unwrap();
    for name in ["old", "new"] {
        std::fs::write(notes.join(format!("{name}.0000000000000001.md")), "x").unwrap();
    }
    let http = Client::new();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), dir.path());
    vault.command.env("MUNINN_ROOT_DIR", &root);
    let _vault = vault.start(&http).await;
    let started = Instant::now();
    while vault.metric(&http, "duplicate_note_ids").await != 1 {
        assert!(started.elapsed() < Duration::from_secs(20), "not counted");
        sleep(Duration::from_millis(100)).await;
    }
}

fn authorized<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert("x-muninn-token", "test-service-token".parse().unwrap());
    request
}

#[tokio::test]
async fn indexer_restart_under_writes_resumes_replication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("vault");
    std::fs::create_dir(&data).unwrap();
    for i in 0..32 {
        std::fs::write(data.join(format!("bird-{i}.md")), "swift").unwrap();
    }
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), root);
    vault.command.env("MUNINN_ROOT_DIR", &data);
    let _vault = vault.start(&http).await;
    let mut indexer = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    indexer
        .command
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_DIR", root.join("indexer"));
    let mut publisher = indexer.start(&http).await;
    let mut reader = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    reader
        .command
        .env("MUNINN_INDEXER_URL", &indexer.url)
        .env("MUNINN_SEARCH_DIR", root.join("reader"));
    let _reader = reader.start(&http).await;
    for turn in 0..3 {
        publisher.kill().await.unwrap();
        std::fs::write(data.join("changed.md"), format!("turn {turn}")).unwrap();
        let dir = data.clone();
        let writes = tokio::spawn(async move {
            for i in 0..32 {
                std::fs::write(
                    dir.join(format!("bird-{}.md", i % 32)),
                    format!("revision {turn} {i}"),
                )
                .unwrap();
                sleep(Duration::from_millis(10)).await;
            }
        });
        publisher = tokio::time::timeout(Duration::from_secs(30), indexer.start(&http))
            .await
            .expect("restarted indexer hung before readiness");
        writes.await.unwrap();
        let target = wire::cluster_client::ClusterClient::connect(vault.url.clone())
            .await
            .unwrap()
            .head(authorized(wire::HeadRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .sequence;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if indexer.metric(&http, "sequence").await >= target
                && reader.metric(&http, "sequence").await >= target
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "replication hung after indexer restart"
            );
            sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn cold_reader_uses_another_peer_when_the_publisher_is_unreachable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("vault");
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("bird.md"), "swift").unwrap();
    let http = Client::new();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), root);
    let mut donor = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    let mut reader = Role::new(env!("CARGO_BIN_EXE_muninn-search"), root);
    let stalled = TcpListener::bind("127.0.0.1:0").unwrap();
    let leader = format!("http://{}", stalled.local_addr().unwrap());
    vault.command.env("MUNINN_ROOT_DIR", &data).env(
        "MUNINN_SEARCH_PEERS",
        format!("{leader},{},{}", donor.url, reader.url),
    );
    let _vault = vault.start(&http).await;
    donor
        .command
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_DIR", root.join("donor"));
    let _donor = donor.start(&http).await;
    // Keep the election alive independently of the stalled publisher's data connection.
    let mut client = wire::cluster_client::ClusterClient::connect(vault.url.clone())
        .await
        .unwrap();
    let mut campaigns = Vec::new();
    for url in [leader.clone(), donor.url.clone()] {
        let heartbeat = tokio_stream::StreamExt::map(
            tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(
                Duration::from_secs(1),
            )),
            move |_| wire::Candidate {
                url: url.clone(),
                open_micros: None,
            },
        );
        let mut stream = client
            .campaign(authorized(heartbeat))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(stream.message().await.unwrap().unwrap().url, leader);
        campaigns.push(stream);
    }
    reader
        .command
        .env("MUNINN_ADVERTISE_URL", &reader.url)
        .env("MUNINN_VAULT_URL", &vault.url)
        .env("MUNINN_SEARCH_DIR", root.join("reader"));
    let _reader = tokio::time::timeout(Duration::from_secs(30), reader.start(&http))
        .await
        .unwrap();
    assert_eq!(reader.metric(&http, "peer_recoveries_total").await, 1);
    assert_eq!(reader.metric(&http, "sequence").await, 1);
    assert_eq!(reader.metric(&http, "search_publisher").await, 0);
    assert_eq!(vault.metric(&http, "publisher_elections_total").await, 1);
}

#[tokio::test]
async fn slow_subscriber_does_not_revoke_publisher_during_a_write_burst() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("vault");
    std::fs::create_dir(&data).unwrap();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), tmp.path());
    let url = "http://search.test:8000";
    vault
        .command
        .env("MUNINN_ROOT_DIR", &data)
        .env("MUNINN_SEARCH_PEERS", url);
    let _vault = vault.start(&Client::new()).await;
    let channel = tonic::transport::Endpoint::from_shared(vault.url)
        .unwrap()
        .initial_connection_window_size(65535)
        .connect()
        .await
        .unwrap();
    let mut client = wire::cluster_client::ClusterClient::new(channel);
    let beat = tokio_stream::StreamExt::map(
        tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_millis(
            200,
        ))),
        move |_| wire::Candidate {
            url: url.into(),
            open_micros: None,
        },
    );
    let mut campaign = client
        .campaign(authorized(beat))
        .await
        .unwrap()
        .into_inner();
    let leader = campaign.message().await.unwrap().unwrap();
    let mut events = client
        .subscribe(authorized(wire::Empty {}))
        .await
        .unwrap()
        .into_inner();
    events.message().await.unwrap().unwrap();
    // Index construction keeps the subscriber from polling while the watcher receives edits.
    use std::io::Write;
    let mut note = std::fs::File::create(data.join("burst.md")).unwrap();
    for _ in 0..400 {
        note.write_all(b"x").unwrap();
        sleep(Duration::from_millis(4)).await;
    }
    drop(note);
    sleep(Duration::from_millis(100)).await;
    if let Err(err) = client.verify(authorized(leader)).await {
        panic!(
            "verify: {err}, campaign: {:?}",
            tokio::time::timeout(Duration::from_secs(2), campaign.message()).await
        );
    }
    tokio::time::timeout(Duration::from_secs(3), events.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), events.message())
            .await
            .is_err()
    );
    let delta = client
        .changes(authorized(wire::Payload {
            data: b"null".to_vec(),
        }))
        .await
        .unwrap()
        .into_inner();
    let value: Value = serde_json::from_slice(&delta.data).unwrap();
    assert_eq!(value["files"][0]["path"], "burst.md");
    std::fs::write(data.join("next.md"), "second batch").unwrap();
    tokio::time::timeout(Duration::from_secs(3), events.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let stale = wire::DocumentRequest {
        path: "burst.md".into(),
        revision: value["files"][0]["revision"].as_str().unwrap().to_owned(),
    };
    std::fs::write(data.join("burst.md"), "edited during fetch").unwrap();
    let error = client
        .documents(authorized(wire::DocumentBatch {
            documents: vec![stale],
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Aborted);
}

fn heartbeats(
    beats: tokio::sync::watch::Receiver<()>,
    candidate: wire::Candidate,
) -> impl tokio_stream::Stream<Item = wire::Candidate> {
    use tokio_stream::{StreamExt, wrappers::IntervalStream};
    IntervalStream::new(tokio::time::interval(Duration::from_millis(200)))
        .take_while(move |_| beats.has_changed().is_ok())
        .map(move |_| candidate.clone())
}

#[tokio::test]
async fn a_restarted_vault_elects_the_fastest_ready_peer_not_the_first() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("vault");
    std::fs::create_dir(&data).unwrap();
    let mut vault = Role::new(env!("CARGO_BIN_EXE_muninn-vault"), tmp.path());
    let urls = ["warming", "slow", "fast", "absent"].map(|n| format!("http://{n}.test:8000"));
    vault
        .command
        .env("MUNINN_ROOT_DIR", &data)
        .env("MUNINN_SEARCH_PEERS", urls.join(","));
    let mut running = vault.start(&Client::new()).await;
    let mut campaigns = Vec::new();
    for (url, open_micros) in urls.iter().zip([None, Some(41_000_000), Some(7_000_000)]) {
        let mut client = wire::cluster_client::ClusterClient::connect(vault.url.clone())
            .await
            .unwrap();
        let candidate = wire::Candidate {
            url: url.clone(),
            open_micros,
        };
        // Dropping the handle ends the heartbeat, as a stopped Search would.
        let (alive, beats) = tokio::sync::watch::channel(());
        let beat = heartbeats(beats, candidate);
        let stream = client.campaign(authorized(beat)).await.unwrap();
        campaigns.push((stream.into_inner(), alive));
    }
    for (campaign, _) in &mut campaigns {
        let leader = tokio::time::timeout(Duration::from_secs(8), campaign.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(leader.url, urls[2]);
    }
    // The next vacancy goes to the slower ready peer ahead of the one still warming.
    drop(campaigns.pop());
    let next = tokio::time::timeout(Duration::from_secs(8), campaigns[0].0.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(next.url, urls[1]);
    // SIGTERM must also end a campaign that is still waiting for its first candidate.
    #[cfg(unix)]
    {
        let mut client = wire::cluster_client::ClusterClient::connect(vault.url.clone())
            .await
            .unwrap();
        let (send, beats) = tokio::sync::mpsc::channel(1);
        let beats = tokio_stream::wrappers::ReceiverStream::new(beats);
        let late = tokio::spawn(async move { client.campaign(authorized(beats)).await });
        sleep(Duration::from_millis(500)).await;
        unsafe { libc::kill(running.id().unwrap() as i32, libc::SIGTERM) };
        let url = urls[3].clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(500)).await;
            let open_micros = None;
            while send
                .send(wire::Candidate {
                    url: url.clone(),
                    open_micros,
                })
                .await
                .is_ok()
            {
                sleep(Duration::from_millis(200)).await;
            }
        });
        let exit = tokio::time::timeout(Duration::from_secs(10), running.wait()).await;
        assert!(exit.expect("Vault still runs").unwrap().success());
        drop(late);
    }
}
