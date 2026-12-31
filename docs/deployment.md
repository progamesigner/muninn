# Deploy and upgrade Muninn

For a new container, start with the image below. For an existing vault, check
[writer coordination](deployment.md#write-locks-and-upgrades) first. If the vault uses the
v1.7 layout, [migrate it offline](#upgrading-from-v170) before starting v1.8.

## Container image

A minimal multi-arch image (`linux/amd64`, `linux/arm64`) is published to the GitHub Container Registry after checks pass on `main`. It is a statically linked binary on `scratch` (no shell or OS userland) running as a non-root user.

```sh
docker pull ghcr.io/progamesigner/muninn:latest
```

Pushes to `main` publish `muninn`, `muninn-api`, `muninn-vault` and `muninn-search`
with only the `:sha-<short>` tag (7 characters). Use the same commit for all
[distributed roles](distributed.md). A tag such as
`v1.8.2` must exactly match `Cargo.toml` and a successful `main` publish for the
same commit. The release promotes the existing digest after verifying its full
OCI revision. Stable releases update full, minor, major (except 0), and `latest`
tags without a `v` prefix; prereleases update only their full version.
The GitHub release includes five binaries per platform for Linux, macOS and Windows.
Each platform gets both standalone builds (default and `recall-tantivy`) and one
binary for each distributed role. Tags do not repeat the checks or image builds.

The published image is built with the [tantivy recall backend](search.md#recall) and defaults `MUNINN_RECALL_BACKEND=tantivy`, so BM25 recall works out of the box; set `MUNINN_RECALL_BACKEND=simple` (or `off`) to opt out. The lightweight `simple` backend is not published as an image — build it from source (`cargo build`) or use a [release binary](../README.md#install).

Run a single writer with a vault mounted at `/vault` (the image sets `MUNINN_ROOT_DIR=/vault`, provides `/run/muninn/locks` as its lock volume, and binds the HTTP transport to `0.0.0.0:8000`):

```sh
# The mounted vault must be writable by the image's non-root UID (65532).
export MUNINN_HTTP_BEARER="${MUNINN_HTTP_BEARER:?Export a bearer token first}"
docker run --rm -p 127.0.0.1:8000:8000 \
  -e MUNINN_HTTP_BEARER \
  -v "$PWD/vault:/vault" \
  ghcr.io/progamesigner/muninn:latest
```

Set `MUNINN_HTTP_BEARER` for any deployment reachable off-host — the endpoint is otherwise unauthenticated (a startup `WARN` is logged). Override any [configuration variable](configuration.md#configuration) with `-e`.

**Per-tenant scoped tokens.** When one server is shared by several agents, mount a tokens file and set `MUNINN_HTTP_TOKENS_FILE` so each client's bearer is confined to its own scopes (see [docs/security.md](security.md) for the grant model):

```sh
# tokens.json: { "tokens": [ { "token": "…", "scopes": { "agent": "jarvis", "user": "*" } } ] }
docker run --rm -p 127.0.0.1:8000:8000 \
  -e MUNINN_HTTP_TOKENS_FILE=/run/secrets/tokens.json \
  -v "$PWD/tokens.json:/run/secrets/tokens.json:ro" \
  -v "$PWD/vault:/vault" \
  ghcr.io/progamesigner/muninn:latest
```

**Reachable by hostname (Kubernetes, ingress).** The http transport applies DNS-rebinding protection and, by default, only accepts the loopback hosts `localhost`, `127.0.0.1`, and `::1` in the inbound `Host` header. When clients reach the server through a Kubernetes Service DNS name or an ingress hostname, set `MUNINN_HTTP_ALLOWED_HOSTS` to those hostnames or every request is rejected with `403`:

```sh
export MUNINN_HTTP_BEARER="${MUNINN_HTTP_BEARER:?Export a bearer token first}"
docker run --rm -p 8000:8000 \
  -e MUNINN_HTTP_BEARER \
  -e MUNINN_HTTP_ALLOWED_HOSTS=muninn.default.svc.cluster.local,muninn.example.com \
  -v "$PWD/vault:/vault" \
  ghcr.io/progamesigner/muninn:latest
```

A bare hostname matches any port; add `:port` to pin one. The single value `*` disables `Host` validation entirely — only appropriate when an upstream proxy or ingress already enforces `Host` trust.

**Health checks.** The image has no shell, so probe the HTTP routes from your orchestrator. Both routes work without a bearer token. `GET /healthz` succeeds as soon as the process is up. `GET /readyz` returns `503` during the initial recall build and while a [failed index update](search.md#persistent-recall-index) needs a retry. It returns `200` when every region is ready or recall is disabled.

```yaml
# Kubernetes — the kubelet probes over HTTP, nothing runs inside the container.
livenessProbe:
  httpGet: { path: /healthz, port: 8000 }
readinessProbe:
  httpGet: { path: /readyz, port: 8000 }
# A long cold build over a large vault fits a startupProbe with a high
# failureThreshold, after which liveness/readiness take over. To make restarts
# cheap instead of merely survivable, persist the index — see
# "Persistent recall index".
startupProbe:
  httpGet: { path: /readyz, port: 8000 }
  failureThreshold: 60
  periodSeconds: 5
```

A Docker Compose `healthcheck:` runs its command *inside* the container and so cannot work against this image (no shell, no `wget`/`curl`). Probe `/healthz` from outside instead — the orchestrator, a sidecar, or an external monitor.

Every published image carries the full set of dynamic OCI labels (`org.opencontainers.image.{created,revision,version,title,description,source,url,authors,documentation,vendor}`):

```sh
docker inspect ghcr.io/progamesigner/muninn:latest -f '{{json .Config.Labels}}'
```

## Write locks and upgrades

MCP calls take a shared lock on `notes.lock` for reads and an exclusive lock for
mutations. This keeps path lookup and ID allocation consistent across processes.
Each call scans managed filenames to detect moves made in Obsidian. Changing the
set of managed paths invalidates indexed link targets, so the next reconciliation
rechecks note bodies. Unchanged vaults can reuse persisted indexes after restart.

Each file mutation also uses a process-local mutex and an OS advisory file lock for the
same stripe: CAS, full writes, append, edit, properties, delete, rename and batch
writes. The stripe is FNV-1a 64-bit over the UTF-8 **actual vault-relative path**
(including rendered scope, with `/` separators), modulo `MUNINN_LOCK_STRIPES`. Different paths may
collide and serialize. Multi-file operations acquire unique stripe IDs in ascending
order. A rename checks its source and referrer snapshots under that lock set and
returns `conflict` if another writer changed them during planning. Batch calls
and rename remain nontransactional across files; a crash or a failed write can
leave a completed prefix. A crash never leaves two copies of a managed note, unless its folders are
on different mounts. Each file still uses temp-file, fsync and atomic
rename, followed by an fsync of its folder.

The container image uses `/run/muninn/locks`. Native Linux builds default to
`$XDG_RUNTIME_DIR/muninn/locks/<id>` when the runtime path is absolute.
Otherwise Linux and macOS use `muninn-<uid>/locks/<id>` under the system
temporary directory. Windows uses `muninn/locks/<id>` there. The ID is the
SHA-256 digest of the canonical vault path. If writers use different accounts,
runtime directories, containers or mount paths, set `MUNINN_LOCK_DIR` explicitly
to the same shared storage. Exclude active locks from temporary file cleanup.

The lock directory contains at most one file per stripe, plus `layout`,
`layout.lock`, `notes.lock` and `notes.queue`. Initialization can additionally leave one `layout.pending` after
a crash, which the next initializer replaces. The default is at most 260 steady
files, regardless of note count. Each lock manager has exactly 256 mutexes by
default and at most one open stripe descriptor per mutex; descriptors close when
the operation returns, errors or unwinds. Initialization holds at most three
additional descriptors. The layout records the hash protocol and stripe count,
and concurrent initializers serialize before publishing it atomically.

A rename also opens up to 512 notes at a time, however many notes link to the
renamed one. With the default stripes, allow at least 1,024 open files
(`ulimit -n`). A rename that reaches a lower limit fails before it changes a note.

Keep the lock directory writable only by trusted operators and Muninn. Do not
remove or replace lock files, change the directory, or change the stripe count
while any writer is running. To upgrade, **stop every old writer first**, configure
one shared lock directory, then start the new writers. The per-note `.cas-lock`
protocol has been removed completely; old and new writers cannot safely overlap.
Old sidecars are ignored and may be removed only while all writers are stopped.
To change stripe count later, stop all writers and use a fresh lock directory.
No automatic sidecar cleanup touches vault data.

For a single Kubernetes Pod, use a `Recreate` Deployment with a memory-backed
lock volume. This fragment assumes the vault PVC already exists:

```yaml
spec:
  replicas: 1
  strategy:
    type: Recreate
  template:
    spec:
      securityContext:
        runAsUser: 65532
        runAsGroup: 65532
        fsGroup: 65532
      containers:
        - name: muninn
          image: ghcr.io/progamesigner/muninn:latest
          env:
            - { name: MUNINN_ROOT_DIR, value: /vault }
            - { name: MUNINN_LOCK_DIR, value: /run/muninn/locks }
            - { name: MUNINN_LOCK_STRIPES, value: "256" }
          volumeMounts:
            - { name: vault, mountPath: /vault }
            - { name: locks, mountPath: /run/muninn/locks }
      volumes:
        - name: vault
          persistentVolumeClaim:
            claimName: muninn-vault
        - name: locks
          emptyDir:
            medium: Memory
            sizeLimit: 4Mi
```

The 4 MiB example is for 256 stripes; higher counts need more inode and directory
metadata capacity. A Pod-local `emptyDir` or Docker anonymous volume is safe only
when it covers **all** writers of that vault. Multiple Pods, containers, stdio
sidecars or host processes must mount the **same lock files** with the same rules;
sharing only the vault does not coordinate writes. Give each vault its own lock
directory. Use a case-sensitive, Unicode-normalization-sensitive vault filesystem with
cross-client advisory locks and atomic rename. Case-insensitive or Unicode-normalizing
mounts can alias different path keys and are outside this protocol’s guarantees.
Test the filesystem semantics on the actual shared mount before deployment.
Locking does not coordinate editors that ignore the protocol. Ordinary full writes
still replace earlier content in lock acquisition order; read-modify-write calls
preserve concurrent updates. Memory-backed locks avoid persistent lock I/O but
note temp files and fsync still use the vault filesystem.

A previous Linux comparison of stripe locks alone over 32,768 distinct paths reduced retained
lock files from 32,768 to 258 (about 127× fewer) and mutexes from 32,768 to 256.
Cold acquisition took 4,103 ms with per-target files versus 363 ms with stripes;
warm acquisition took 359 ms versus 323 ms. These are single-machine synthetic
results, excluding note writes and fsync; they do not establish an end-to-end
throughput gain on a vault or shared filesystem.

## Upgrading from v1.7.0

Stop all writers, including sync clients, and back up the vault. **Files left in
the old `Channels/` directory fall under the outside policy and may become
readable by other scopes.** Keep the old server stopped until you either finish
the cutover or restore both source trees.

Run the offline commands with the same VFS scheme as the server. The first
command previews the conversion without creating any files. The other commands
require fresh output paths. Keep the output and the report outside the live vault.

```sh
muninn migrate --root-dir /vault --channels-file /config/channels.json
muninn migrate --root-dir /vault --channels-file /config/channels.json --output /staging/new
muninn migrate-acl --input /config/channels.json --output /staging/channels.json
```

The converter reads Markdown under `Agents/` and `Channels/`, allocates an ID
for each note, then rewrites links and verifies the staged files. It checks
personal filenames for collisions without changing personal notes. Symlinks,
unsupported files, ambiguous scope folders and duplicate destinations stop
the conversion. For an old folder such as `jarvis.tony.work`, supply
`--scope-map '{"jarvis.tony.work":{"agent":"jarvis","user":"tony.work"}}'`.
An explicit mapping accepts unsuffixed Markdown and can include a `prefix`
such as `legacy/import` under the selected private channel.

Review `migration.json` in the staging directory. It maps old paths to new
paths and lists unresolved references by source. Ambiguous, missing or
inaccessible managed targets stay unchanged. Use the deployed ACL for the
access checks. The ACL converter preserves grants and updates channel paths.
Protect both outputs as private information.

Verify the file counts, IDs, links and permissions. Move the original trees
outside the vault, install the staged `Agents/` tree and the updated ACL,
then start v1.8.0. Keep the report and backup outside the vault. To roll back
before accepting writes, stop the server and restore the original trees, ACL
and binary together. The server has no compatibility mode.
