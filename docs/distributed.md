# Distributed roles

This experimental build keeps Markdown on one Vault and serves searches from independent local copies. Existing standalone installations can keep running `muninn` with the same settings.

## Run locally

Build from a checkout with `cargo build --locked --features distributed --bins`. Set a shared random `MUNINN_RPC_TOKEN` in all four shells. Run each command in a separate shell from the checkout. Start with a disposable test vault.

```sh
mkdir -p target/demo/vault

MUNINN_HTTP_BIND=127.0.0.1:8101 MUNINN_ROOT_DIR="$PWD/target/demo/vault" \
  target/debug/muninn-vault

MUNINN_HTTP_BIND=127.0.0.1:8102 MUNINN_SEARCH_DIR="$PWD/target/demo/indexer" \
  MUNINN_VAULT_URL=http://127.0.0.1:8101 target/debug/muninn-search

MUNINN_HTTP_BIND=127.0.0.1:8103 MUNINN_SEARCH_DIR="$PWD/target/demo/reader" \
  MUNINN_INDEXER_URL=http://127.0.0.1:8102 target/debug/muninn-search

MUNINN_HTTP_BIND=127.0.0.1:8100 MUNINN_SEARCH_URL=http://127.0.0.1:8103 \
  MUNINN_VAULT_URL=http://127.0.0.1:8101 target/debug/muninn-api
```

Connect the MCP client to `http://127.0.0.1:8100/mcp`. Each process exposes HTTP `/healthz` and `/readyz`. Search becomes ready after opening a complete local view. Vault starts its watcher before serving requests and builds the first manifest on demand. API readiness reports whether it can accept requests. It stays ready when either backend is offline.

Run `cargo test --locked --features distributed --test distributed` to exercise the four processes, external edits, fallback reads, failed writes and restart recovery.

## Deploy

Each release build produces a binary and a GHCR image under `ghcr.io/progamesigner/` with the same name. The standalone image retains the name `muninn`. Use `docker build --build-arg MUNINN_BINARY=muninn-search .` to build a role locally.

| Workload | Instances | Storage and connections |
| --- | --- | --- |
| `muninn-api` | Deployment, two or more | No Vault mount. Use the Vault and Search Service URLs. Allow a writable temporary directory. |
| `muninn-vault` | One active Pod | Mount the Markdown PVC and run Obsidian Sync and any WebDAV writer in this Pod. Keep the Obsidian database outside the watched root. |
| `muninn-search` publisher | One fixed instance | Set `MUNINN_VAULT_URL`. Give it a private, persistent `MUNINN_SEARCH_DIR`. |
| `muninn-search` followers | One or more replicas | Set `MUNINN_INDEXER_URL` to the publisher alone. Give each replica a separate search directory. |

Each Search instance rebuilds its view at most once per `MUNINN_SEARCH_SYNC_INTERVAL_MS` (default `30000`, 30 seconds). Writes that arrive within that interval go into the next view together. Set it to `0` to sync as soon as each burst settles, at the cost of rewriting a view for every burst.

Use a dedicated RBD volume per persistent instance. Keep the publisher behind a separate Service from the read pool. The presence of `MUNINN_INDEXER_URL` selects follower mode. These examples use a fixed publisher. For automatic failover use the settings below. Keep at least one ready reader available across rollouts. A follower with an empty disk needs a running publisher to start. A reader with a valid saved generation can restart without either upstream.

Only expose API to clients. Configure its usual HTTP host allowlist and bearer or token grants. Use matching versions, channel definitions, scheme, policy, timezone and visibility settings across the roles. Mount custom external templates at the same paths on Search replicas.

## Automatic Search failover

Give each Search StatefulSet Pod a stable, unique address via a headless Service. Put the exact URLs in a comma-separated `MUNINN_SEARCH_PEERS` on Vault. On each candidate, set `MUNINN_ADVERTISE_URL` to its own URL and `MUNINN_VAULT_URL` to Vault. Leave `MUNINN_INDEXER_URL` unset. For example, two candidates can advertise `https://muninn-search-0.muninn-search.default.svc:8443` and `https://muninn-search-1.muninn-search.default.svc:8443`. Register new candidate addresses before scaling out.

Vault assigns publication to the first connected candidate and promotes the next on disconnect or after ten seconds without a heartbeat. Each candidate sends a heartbeat every two seconds. The publisher and followers check the assignment with Vault before committing snapshots to their private disks. After a Vault restart, candidates register again and reconcile a new journal epoch. Readers continue serving their last complete generation during recovery. Only Search publication fails over. Vault remains the sole writer and election coordinator.

API reuses one HTTP/2 channel per configured endpoint. Set `MUNINN_SEARCH_URL` to a comma-separated list of reader URLs for round-robin requests and failover on gRPC Unavailable. A single Kubernetes Service address can pin a long-lived connection to one Pod. Search requests have a 30-second total budget. Direct reads allow Vault five seconds before fallback. Writes allow 30 seconds after dispatch.

## Internal RPC credentials

Set distinct random `MUNINN_RPC_API_TOKEN` and `MUNINN_RPC_SEARCH_TOKEN` on Vault and Search. API needs only the API token. The API token permits Execute and the Vault write probe. The Search token permits subscriptions, election, journal reads and snapshot transfer. For compatibility, a shared `MUNINN_RPC_TOKEN` grants both permissions when neither scoped token is set. Treat both servers as trusted because they verify both credentials and hold raw documents. Restrict access with network policies.

For optional mutual TLS, adapt [the cert-manager example](muninn-mtls.yaml) to the namespace and DNS names. Mount each role's own Secret and set `MUNINN_RPC_TLS_CA`, `MUNINN_RPC_TLS_CERT` and `MUNINN_RPC_TLS_KEY` to the paths of `ca.crt`, `tls.crt` and `tls.key`. Set `MUNINN_RPC_TLS_BIND=0.0.0.0:8443` on Vault and Search. Use HTTPS URLs for all peers. Only probes remain on the original HTTP port of these two roles. The public MCP listener still needs its own ingress configuration. Restart the processes after certificate rotation. Without TLS the internal RPCs use plaintext HTTP/2, including their tokens.

Run `python3 tests/mtls.py` with OpenSSL and the debug binaries to check certificate validation and method permissions.

## Consistency and failure modes

- Vault handles mutations and direct reads, including version checks and rename planning with its local backlink engine. API retries connection establishment for writes for up to five seconds. A `vault_unavailable` result means the write was never dispatched. If a response was lost, `write_outcome_unknown` asks the caller to inspect the note before retrying. Multi-file operations retain standalone's partial-completion semantics.
- If Vault cannot answer a direct read, API tries Search and marks the response as potentially stale. A successful Vault response, including a domain error such as a missing note, takes precedence. Search handles listing, recall, context, prompts and resources. These can lag behind writes. Remove stale readers from service before relying on a sensitive deletion or access change.
- Vault watches the local tree through notify (inotify on Linux). It tracks the last 10,000 changes in RAM. A new epoch, an expired cursor or an overflow causes a manifest comparison or rescan. A gRPC subscription wakes the publisher on changes. Followers subscribe to the publisher. Each subscription starts with a catch-up check, coalesces events for 40 ms and checks again after 30 minutes of silence. Vault audits the tree every 30 minutes when handling changes. The log tracks final file state. Intermediate edits can coalesce.
- Search mirrors lowercase `.md` files and the three ignore files. It skips symlinks, `.git`, `.trash` and `.obsidian`. A replica contains raw documents, including files hidden from tool results. Protect every replica as carefully as the Vault. Keep credentials outside the root.
- Search publishes a versioned manifest and content-addressed chunks on its own disk. Followers fetch missing chunks over gRPC, verify them and switch views after staging. The old view remains usable during transfer. Staging hard-links unchanged documents where possible and replaces edited files atomically. Index files remain private. Each generation still walks local metadata and warms the indexes before switching. Allow room for current and previous chunks on the Search PVC. Mount a writable Pod-local temporary volume at `/tmp` (or set `TMPDIR`) for both active and staging trees. These temporary files can be discarded on Pod replacement. Individual gRPC messages are limited to 128 MiB, including manifests and individual Vault documents.
- A publisher outage pauses new generations. If a local snapshot is corrupt, preserve that directory for diagnosis and restart the affected Search with a fresh private directory and its upstream available. Markdown and Obsidian state require independent backups. Search storage is disposable.

## Measure the effect of a new diary entry

Run the following after building the debug binaries. Allow space for the source vault, the live views and temporary staging trees.

```sh
python3 benches/distributed.py --bin-dir target/debug --sizes 2883 --shared 7156 \
  --create-diary --ready-timeout 300 --propagation-timeout 300 --output target/mixed.json
```

The 10,040 initial files include one persona. The benchmark creates a diary file directly on disk and queries an existing term through API until the follower can find the new marker. Check both failure counts and the longest existing query, separately from the delay before the new marker appears. This loopback test excludes ingress and Obsidian Sync.

### Sample results

These are single debug runs on a shared Linux host. The RBD run started before the final TCP_NODELAY change and overlapped compilation. The Docker run used the final debug binaries on tmpfs. The RBD run put all temporary trees and snapshots on one volume. Use these numbers to distinguish query availability from indexing delay. They do not isolate the effect of the storage medium.

| 10,040 initial files | Existing recalls | Errors | p95 | Slowest | Diary visible after |
| --- | ---: | ---: | ---: | ---: | ---: |
| Docker, tmpfs | 283 | 0 | 50.3 ms | 114.5 ms | 14.0 s |
| Host, RBD | 640 | 0 | 77.9 ms | 108.5 ms | 48.3 s |

On RBD, starting all four processes in sequence took 285 seconds from empty storage and 17.7 seconds with retained snapshots. Keep a ready reader online during rollouts. Use a separate fast Pod-local volume for temporary Search trees and allow the startup probe enough time for a cold rebuild.

A smaller run used 100 managed topic notes plus a persona, 20 reads, 20 recalls and three edits on tmpfs. Compared with the earlier distributed prototype, median read latency went from 50.8 to 5.4 ms, median recall from 57.1 to 5.8 ms, and median time from edit to visibility from 2.13 to 0.59 seconds. Warm startup increased from 112 to 377 ms because Search now warms its indexes before becoming ready.
