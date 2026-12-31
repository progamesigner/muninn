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

Connect the MCP client to `http://127.0.0.1:8100/mcp`. Each process exposes HTTP `/healthz` and `/readyz`. Search becomes ready after opening a complete view that reaches its startup target. Vault starts its watcher before serving requests and builds the first manifest on demand. API readiness reports whether it can accept requests. It stays ready when either backend is offline.

Run `cargo test --locked --features distributed --test distributed` to exercise the four processes, external edits, fallback reads, failed writes and restart recovery.

## Deploy

Each release build produces a binary and a GHCR image under `ghcr.io/progamesigner/` with the same name. The standalone image retains the name `muninn`. Use `docker build --build-arg MUNINN_BINARY=muninn-search .` to build a role locally.

| Workload | Instances | Storage and connections |
| --- | --- | --- |
| `muninn-api` | Deployment, two or more | No Vault mount. Use the Vault and Search Service URLs. Allow a writable temporary directory. |
| `muninn-vault` | One active Pod | Mount the Markdown PVC and run Obsidian Sync and any WebDAV writer in this Pod. Keep the Obsidian database outside the watched root. |
| `muninn-search` publisher | One fixed instance | Set `MUNINN_VAULT_URL`. Give it a private, persistent `MUNINN_SEARCH_DIR`. |
| `muninn-search` followers | One or more replicas | Set `MUNINN_INDEXER_URL` to the publisher alone. Give each replica a separate search directory. |

By default each Search instance rebuilds its view as soon as a burst of writes settles. On slow or wear-sensitive disks, set `MUNINN_SEARCH_SYNC_INTERVAL_MS` (for example `30000`) so each instance rebuilds at most once per interval and writes within it go into the next view together. Each Search hop adds up to one interval of delay, so a follower can lag Vault by two intervals.

Use a dedicated RBD volume per persistent instance. Keep the publisher behind a separate Service from the read pool. The presence of `MUNINN_INDEXER_URL` selects follower mode. These examples use a fixed publisher. For automatic failover use the settings below. Keep at least one ready reader available across rollouts. Upgrade Vault first so that it can answer the new Search-only `Head` RPC. In fixed mode, upgrade the publisher before its followers. A fixed follower asks the publisher to relay its startup check to Vault.

Only expose API to clients. Configure its usual HTTP host allowlist and bearer or token grants. Use matching versions, channel definitions, scheme, policy, timezone and visibility settings across the roles. Mount custom external templates at the same paths on Search replicas.

## Startup and peer recovery

Vault processes pending file events and reports its journal epoch and sequence. Search takes that sequence as a fixed minimum for its first query. Later edits do not move the target. If Vault restarts while Search is warming, Search obtains a new target for the new epoch. Until the target is met, `/healthz` stays available, `/readyz` returns 503 and query RPCs return `Unavailable`. Election and replication can proceed during warmup. The first StatefulSet Pod can start with Vault alone.

With automatic election, Vault lists connected candidates whose addresses it has approved. On startup or promotion, a Search with an outdated or missing checkpoint probes the other candidates in parallel. It tries the newest available view in the current epoch first, fetches missing chunks and verifies their digests. If a peer is unavailable or its view changes during transfer, Search can try another peer or resume normal replication. A publisher can use a snapshot below the startup target as a private base for Vault changes. A follower waits for a view that meets the target.

If a document changes during transfer, Search retries with a fresh manifest or delta. On that retry Vault saves the exact bytes of conflicting files and other changes it finds during refresh. It keeps those paths protected across consecutive conflicts so a busy note can no longer restart every transfer. A later sync picks up newer edits. Vault releases the saved copies on the next Changes request and spills the batch to a temporary file above 2 MiB. Give Vault a private, writable temporary directory with room for the changed documents.

Search gives each replication unary RPC 120 seconds to finish, including the response body and trailers. A timeout discards that attempt and retries while retaining the last complete view. The limit applies separately to each head, assignment verification, delta, document batch, snapshot or chunk request. It does not bound the whole recovery, disk work or idle subscription streams.

Keep at least one ready replica online during maintenance. Existing replicas can serve their last view during a Vault outage. A restarting replica needs Vault to confirm its target even if its local checkpoint is intact. The startup check does not guarantee read-after-write consistency across replicas once they are serving traffic.

## Automatic Search failover

Give each Search StatefulSet Pod a stable, unique address via a headless Service. Put the exact URLs in a comma-separated `MUNINN_SEARCH_PEERS` on Vault. On each candidate, set `MUNINN_ADVERTISE_URL` to its own URL and `MUNINN_VAULT_URL` to Vault. Leave `MUNINN_INDEXER_URL` unset. For example, two candidates can advertise `https://muninn-search-0.muninn-search.default.svc:8443` and `https://muninn-search-1.muninn-search.default.svc:8443`. Register new candidate addresses before scaling out.

Vault holds an election whenever there is no publisher. It picks the candidate that opened its latest view fastest. Candidates that are not serving a view yet come last, in the order they connected. After Vault starts, the first election waits until every address in `MUNINN_SEARCH_PEERS` has connected, or for three seconds after the first one does. The publisher keeps its role until it disconnects or sends no heartbeat for ten seconds. A faster candidate that joins later does not replace it. Each candidate sends a heartbeat every two seconds, including how long its latest view took to open. The publisher and followers check the assignment with Vault before serving a new view. After a Vault restart, candidates register again and reconcile a new journal epoch. Readers continue serving their last complete generation during recovery. Only Search publication fails over. Vault remains the sole writer and election coordinator.

API reuses one HTTP/2 channel per configured endpoint. Set `MUNINN_SEARCH_URL` to a comma-separated list of reader URLs for round-robin requests and failover on gRPC Unavailable. A single Kubernetes Service address can pin a long-lived connection to one Pod. Search requests have a 30-second total budget. Direct reads allow Vault five seconds before fallback. Writes allow 30 seconds after dispatch.

## Internal RPC credentials

Set distinct random `MUNINN_RPC_API_TOKEN` and `MUNINN_RPC_SEARCH_TOKEN` on Vault and Search. API needs only the API token. The API token permits Execute and the Vault write probe. The Search token permits subscriptions, election, journal reads and snapshot transfer. For compatibility, a shared `MUNINN_RPC_TOKEN` grants both permissions when neither scoped token is set. Treat both servers as trusted because they verify both credentials and hold raw documents. Restrict access with network policies.

For optional mutual TLS, adapt [the cert-manager example](muninn-mtls.yaml) to the namespace and DNS names. Mount each role's own Secret and set `MUNINN_RPC_TLS_CA`, `MUNINN_RPC_TLS_CERT` and `MUNINN_RPC_TLS_KEY` to the paths of `ca.crt`, `tls.crt` and `tls.key`. Set `MUNINN_RPC_TLS_BIND=0.0.0.0:8443` on Vault and Search. Use HTTPS URLs for all peers. Only probes remain on the original HTTP port of these two roles. The public MCP listener still needs its own ingress configuration. Restart the processes after certificate rotation. Without TLS the internal RPCs use plaintext HTTP/2, including their tokens.

Run `python3 tests/mtls.py` with OpenSSL and the debug binaries to check certificate validation and method permissions.

## Consistency and failure modes

- Vault handles mutations and direct reads, including version checks and rename planning with its local backlink engine. Vault builds the backlink indexes in the background after it starts. A request that needs one sooner builds only its own scope. API retries connection establishment for writes for up to five seconds. Vault refuses a write that has waited more than 25 seconds behind other requests. A `vault_unavailable` result means the write changed nothing and never will, so it is safe to retry. A write that did start holds the catalog lock until it finishes, so a direct read from Vault afterwards shows its final result. If a response was lost, `write_outcome_unknown` asks the caller to inspect the note before retrying. Multi-file operations retain standalone's partial-completion semantics.
- Once a request has waited 10 seconds behind others, Vault answers `/readyz` with 503 and API returns `vault_unavailable` for new writes. Kubernetes then removes Vault from its Service, so set `publishNotReadyAddresses: true` there to keep Search connected. After 5 minutes `/healthz` answers 503 as well, but never while a rename is running. Give Vault a `terminationGracePeriodSeconds` longer than its slowest rename.
- If Vault cannot answer a direct read, API tries Search and marks the response as potentially stale. A successful Vault response, including a domain error such as a missing note, takes precedence. Search builds the backlink index of a scope the first time such a fallback read asks for backlinks, so that read takes longer. Search handles listing, recall, context, prompts and resources. These can lag behind writes. Remove stale readers from service before relying on a sensitive deletion or access change.
- Vault watches the local tree through notify (inotify on Linux). It tracks the last 10,000 changes in RAM. A new epoch, an expired cursor or an overflow causes a manifest comparison or rescan. A gRPC subscription wakes the publisher on changes. Followers subscribe to the publisher. Each subscription starts with a catch-up check, coalesces events for 40 ms and checks again after 30 minutes of silence. Vault audits the tree every 30 minutes when handling changes. The log tracks final file state. Intermediate edits can coalesce.
- Search mirrors lowercase `.md` files and the three ignore files. It skips symlinks, `.git`, `.trash` and `.obsidian`. It also skips paths that Vault has no permission to read, and Vault logs each one as a warning. If Vault cannot read an ignore file, Search keeps its last snapshot until it can. A replica contains raw documents, including files hidden from tool results. Protect every replica as carefully as the Vault. Keep credentials outside the root.
- Search switches queries and the snapshot RPC to the same complete view. Followers fetch missing chunks over gRPC, verify them and open the index before switching. Existing queries can finish on the old view. Individual RPC messages, including manifests and individual Vault documents, must fit within 128 MiB.
- Each Search runs one background writer. It finishes the checkpoint in progress and then saves the newest pending view. If a write fails, it retries after one second. Queries and replication continue while the checkpoint volume is unavailable, provided the temporary volume remains usable.
- A restart can discard uncheckpointed Search data. Search recovers from its last complete checkpoint, a peer or Vault before accepting queries. Startup still needs access to the Search directory and its exclusive lock. Vault write acknowledgements are unchanged.
- Allow room on the Search PVC for the current and previous checkpoints plus an incoming checkpoint. Mount a writable Pod-local volume at `/tmp` or set `TMPDIR`. Size it for the active and staging trees, temporary chunks for two generations and any older views held by readers or the checkpoint writer. Staging can hard-link unchanged documents. Index files stay private. The temporary volume can be discarded on Pod replacement.
- A publisher outage pauses new generations. If a local snapshot is corrupt, preserve that directory for diagnosis and restart the affected Search with a fresh private directory and its upstream available. Markdown and Obsidian state require independent backups. Search storage is disposable.

## Incremental indexing

Search records the managed note IDs each document references, including unresolved links. The next build compares their previous targets with the new catalog. Adding a note updates that note and any referrers whose links now resolve. Renaming or deleting a note updates the affected links. An older index without this information can still open. Its first catalog change triggers a conservative scan to collect the missing references.

The publisher waits for Tantivy writers and merges to finish, then serves the same readers it prepared for publication. Temporary index files under `TMPDIR` are disposable. The snapshot store compares small index files with their previous bytes and reuses unchanged chunks. The background writer syncs new chunks, the chunk directory and the temporary manifest before replacing `CURRENT`. Standalone indexes keep their usual disk sync behavior.

Search can reuse one retired document tree once its last reader releases it. This avoids recreating unchanged hard links when the set of paths stays the same. If the paths differ or a reader still holds the previous view, Search starts with a fresh tree. Each replica still checks file metadata and opens the index. Large vaults and slow temporary storage can delay visibility even when only one document needs indexing. Check `ingested` and `elapsed` in the `prepared Search view` log line. They give the documents read for indexing in that generation and the time taken to open it. Search snapshots do not contain backlink indexes. During an upgrade, a follower still running 1.10.1 or earlier rebuilds them for each view it receives from an upgraded publisher and lags until it is upgraded too.

## Monitor replication

Vault sends one notification per pending batch. Search keeps reading the subscription while it builds an index and checks for more changes after each build. Campaign heartbeats use a separate HTTP/2 connection. A follower keeps its current view if a newly elected publisher is behind in the same Vault epoch.

Each role serves Prometheus text at `GET /metrics`. API applies the same authentication as `/mcp`. Vault and Search serve metrics on their internal HTTP probe ports even when gRPC uses mTLS. Restrict access to those ports. Counters reset on restart. Each process exports the same names and leaves unrelated metrics at zero.

| Role | Metric | Meaning |
| --- | --- | --- |
| Vault | `muninn_publisher_elections_total` | Initial elections and promotions in automatic mode |
| Search | `muninn_search_publisher` | 1 on the publisher, 0 on followers |
| Search | `muninn_campaign_disconnects_total` | Campaign exits, including failed connection attempts |
| Search | `muninn_revision_conflicts_total` | Sync attempts that found a newer document revision during transfer. Search keeps the subscription open and requests the updated batch. |
| Search | `muninn_subscription_retries_total` | Subscription retries, including errors while applying changes |
| Vault, Search | `muninn_sequence` | Last computed journal sequence on Vault or installed sequence on Search. Compare only within a Vault epoch. |
| Vault | `muninn_lock_wait_seconds` | How long the oldest waiting request has waited for the note catalog. Above 10 Vault takes no new writes. |
| Vault | `muninn_duplicate_note_ids` | IDs that more than one file uses, as of startup or the last request. Those notes cannot be opened. |
| Search | `muninn_peer_recoveries_total` | Peer snapshots accepted on startup or promotion, including private bases for catch-up |
| Search | `muninn_checkpoint_sequence` | Sequence of the last successful checkpoint or recovery. Sequences can repeat across Vault epochs. |
| Search | `muninn_checkpoint_pending` | 1 while the live view awaits a successful checkpoint, including retries. Use this gauge across epoch changes. |
| Search | `muninn_checkpoint_failures_total` | Failed checkpoint attempts, counted separately from subscription retries |
| Search | `muninn_snapshot_installs_total` | Complete views installed, including local recovery |
| Search | `muninn_sync_attempts_total`, `muninn_sync_seconds_total` | Attempts and cumulative time in sync, including failures and checks with no changes |
| Search | `muninn_view_open_seconds` | Time spent opening the latest view. Vault compares this between candidates in an election. |
| Search | `muninn_last_sync_seconds` | Time from the latest local notification to a successful sync, or the duration of a periodic check. This excludes upstream delay. |
| API | `muninn_stale_reads_total` | Reads served from Search after Vault became unavailable |
| API | `muninn_unknown_writes_total` | Writes whose outcome API could not confirm |
| API | `muninn_refused_writes_total` | Writes answered `vault_unavailable` with nothing changed, because Vault was busy or unreachable |

Run `python3 -B benches/soak.py --bin-dir target/debug` to test three Search replicas with automatic election. The test spends 30 minutes idle and 30 minutes writing in bursts. It checks all three replicas for each marker, stops the publisher, tests the promoted replica and checks that all three sequences match after the old publisher rejoins. Use `--seconds 100` for a shorter run per phase.

To measure visibility on all three replicas with 10,040 Markdown files, run the following shortened test.

```sh
python3 -B benches/soak.py --bin-dir target/debug --seconds 15 --notes 2883 \
  --shared 7156 --edit-samples 3 --timeout 360
```

`all_replicas_edit_ms` starts before the API write and ends when each of three APIs pinned to different Search replicas has found the marker. The checks run sequentially and include polling delay. `failover_ms` includes the time to find a new marker after stopping the publisher.

For an optimized build, run `cargo build --release --locked --features distributed --bins` and change `--bin-dir` to `target/release`. These short runs used the same workload on a shared RBD host. Each run sampled three API edits, three bursts and one publisher failover.

| Checkpoint timing | All replicas, median edit (range) | Median burst | Failover |
| --- | --- | --- | --- |
| Before serving the view (`bb585fa`) | 5.40 s (5.22–7.24 s) | 6.23 s | 7.18 s |
| In the background | 4.07 s (3.56–4.28 s) | 5.03 s | 6.35 s |

All three replicas caught up to the same Vault sequence after rejoin in both runs. These samples measure visibility under this workload. Use the full soak duration to check stability.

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

### Replication changes in 1.10.0-dev

For a smaller comparison, run the same workload on both checkouts after building debug binaries.

```sh
python3 benches/distributed.py --bin-dir target/debug --sizes 200 --shared 500 \
  --create-diary --repeats 3 --warmup 2 --read-samples 15 --recall-samples 15 \
  --edit-samples 3 --propagation-timeout 90
```

These debug runs used 701 initial files on a shared Linux RBD host. The first two runs overlapped other jobs. For the last run, the three repeats ran separately from the test suite. Each build served every existing query during diary creation.

| Median | 1.9.0 | 1.10.0-dev before incremental changes | With incremental changes |
| --- | ---: | ---: | ---: |
| Cold start, all four processes | 35.95 s | 20.51 s | 7.63 s |
| Cold start, publisher alone | 31.26 s | 16.46 s | 3.88 s |
| Warm restart, all four processes | 3.38 s | 3.66 s | 3.46 s |
| Diary creation to follower visibility | 7.81 s | 6.32 s | 2.74 s |
| API edit to follower visibility | 8.39 s | 8.38 s | 3.48 s |

Over nine edits, the 95th percentile for visibility on the follower fell from 11.33 to 4.55 seconds. During the three diary additions, all 489 existing recall requests succeeded. The slowest took 15.9 ms. These measurements cover loopback calls and local disk activity. They exclude Obsidian Sync and cluster networking.
