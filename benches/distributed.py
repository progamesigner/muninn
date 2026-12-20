#!/usr/bin/env python3
"""Reproducible benchmark harness for Muninn distributed roles.

Launches prepared `muninn-vault`, `muninn-search` (indexer + follower), and
`muninn-api` binaries in isolated temporary directories with synthetic managed
Markdown notes, then measures:
  - Cold startup latency per role and total
  - API `read_memory_note` and `recall_memory_notes` latency (p50/p95/p99)
  - Single-edit propagation latency from API write to follower recall visibility
  - Per-process filesystem IO via `/proc/<pid>/io`
  - Warm restart latency with retained search snapshots

Uses Python stdlib only and never invokes Cargo or live external services.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import http.client
import json
import math
import os
import platform
import random
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

AGENT = "jarvis"
USER = "tony"
SCOPE = f"{AGENT}.{USER}"
PERSONA_VIRTUAL = "Agents/@/PERSONA.md"
PERSONA_ID = "0000000000000000"
DEFAULT_RPC_TOKEN = "test-service-token"


@dataclasses.dataclass(frozen=True)
class Binaries:
    vault: Path
    search: Path
    api: Path


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def resolve_binaries(
    bin_dir: str | None,
    vault_bin: str | None,
    search_bin: str | None,
    api_bin: str | None,
) -> Binaries:
    candidates: list[Path] = []
    if bin_dir is not None:
        candidates.append(Path(bin_dir).expanduser().resolve())
    else:
        root = repo_root()
        candidates.append(root / "target" / "release")
        candidates.append(root / "target" / "debug")

    def locate(explicit: str | None, name: str) -> Path:
        if explicit is not None:
            path = Path(explicit).expanduser().resolve()
            if not (path.is_file() and os.access(path, os.X_OK)):
                raise FileNotFoundError(f"Executable not found: {path}")
            return path
        for directory in candidates:
            path = directory / name
            if path.is_file() and os.access(path, os.X_OK):
                return path
        searched = ", ".join(str(d) for d in candidates)
        raise FileNotFoundError(
            f"Prepared binary '{name}' not found in [{searched}]. "
            "Build with --features distributed or pass --bin-dir."
        )

    return Binaries(
        vault=locate(vault_bin, "muninn-vault"),
        search=locate(search_bin, "muninn-search"),
        api=locate(api_bin, "muninn-api"),
    )


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def read_proc_io(pid: int) -> dict[str, int] | None:
    io_path = Path(f"/proc/{pid}/io")
    try:
        raw = io_path.read_text(encoding="utf-8")
    except OSError:
        return None
    stats: dict[str, int] = {}
    for line in raw.splitlines():
        if ":" not in line:
            continue
        key, value = line.split(":", 1)
        try:
            stats[key.strip()] = int(value.strip())
        except ValueError:
            continue
    return stats


def diff_proc_io(
    before: dict[str, int] | None, after: dict[str, int] | None
) -> dict[str, int] | None:
    if before is None or after is None:
        return None
    return {k: after[k] - before.get(k, 0) for k in after}


def percentile(sorted_values: list[float], pct: float) -> float:
    if not sorted_values:
        return 0.0
    if len(sorted_values) == 1:
        return sorted_values[0]
    rank = (pct / 100.0) * (len(sorted_values) - 1)
    low = math.floor(rank)
    high = math.ceil(rank)
    if low == high:
        return sorted_values[low]
    weight = rank - low
    return sorted_values[low] * (1.0 - weight) + sorted_values[high] * weight


def summarize_ms(samples: list[float]) -> dict[str, Any]:
    if not samples:
        return {
            "count": 0,
            "min": 0.0,
            "mean": 0.0,
            "p50": 0.0,
            "p95": 0.0,
            "p99": 0.0,
            "max": 0.0,
        }
    ordered = sorted(samples)
    return {
        "count": len(ordered),
        "min": round(ordered[0], 3),
        "mean": round(sum(ordered) / len(ordered), 3),
        "p50": round(percentile(ordered, 50.0), 3),
        "p95": round(percentile(ordered, 95.0), 3),
        "p99": round(percentile(ordered, 99.0), 3),
        "max": round(ordered[-1], 3),
    }


def note_body(index: int) -> str:
    keyword = "borrow" if index % 10 == 0 else "lend"
    topic = f"topic-{index % 16:02d}"
    return (
        "---\n"
        f"title: Synthetic Note {index:06d}\n"
        f"topic: {topic}\n"
        f"tags:\n"
        f"  - bench\n"
        f"  - {keyword}\n"
        "---\n\n"
        f"# Note {index:06d}\n\n"
        f"Token: note-token-{index:06d}.\n"
        f"The {keyword} checker verifies ownership across module boundaries "
        f"in synthetic benchmark record {index:06d} for {SCOPE}.\n"
    )


def shared_note_body(index: int) -> str:
    group = f"personal-{index % 16:02d}"
    return (
        "---\n"
        f"title: Personal Note {index:06d}\n"
        f"category: {group}\n"
        "tags:\n"
        "  - personal\n"
        "---\n\n"
        f"# Personal Note {index:06d}\n\n"
        f"Reference: shared-token-{index:06d}.\n"
        f"Unmanaged personal archive entry {index:06d} stored outside Agents.\n"
    )


def seed_vault(
    vault_dir: Path, note_count: int, shared_count: int = 0
) -> list[str]:
    scope_dir = vault_dir / "Agents" / f"@{SCOPE}"
    topics_dir = scope_dir / "topics"
    topics_dir.mkdir(parents=True, exist_ok=True)

    persona_path = scope_dir / f"PERSONA.{PERSONA_ID}.md"
    persona_path.write_text(
        "---\ntitle: Persona\n---\n\nInitial persona baseline albatross.\n",
        encoding="utf-8",
    )

    virtual_paths: list[str] = []
    for i in range(note_count):
        # 16-char lowercase hex is a valid Crockford base32 managed note ID.
        note_id = f"{i + 1:016x}"
        name = f"note-{i:06d}"
        file_path = topics_dir / f"{name}.{note_id}.md"
        file_path.write_text(note_body(i), encoding="utf-8")
        virtual_paths.append(f"Agents/@/topics/{name}.md")

    if shared_count > 0:
        personal_root = vault_dir / "Personal"
        group_dirs = [personal_root / f"group-{g:02d}" for g in range(16)]
        for group_dir in group_dirs:
            group_dir.mkdir(parents=True, exist_ok=True)
        for i in range(shared_count):
            file_path = group_dirs[i % 16] / f"shared-{i:06d}.md"
            file_path.write_text(shared_note_body(i), encoding="utf-8")

    return virtual_paths


def clean_child_env(
    root: Path, port: int, rpc_token: str, extra: dict[str, str]
) -> dict[str, str]:
    # Match tests/distributed.rs: strip inherited MUNINN_* env vars first.
    env = {k: v for k, v in os.environ.items() if not k.startswith("MUNINN_")}
    env.update(
        {
            "MUNINN_LOCK_DIR": str(root / f"locks-{port}"),
            "MUNINN_RPC_TOKEN": rpc_token,
            "MUNINN_HTTP_BIND": f"127.0.0.1:{port}",
        }
    )
    env.update(extra)
    return env


class RoleProcess:
    def __init__(
        self,
        name: str,
        binary: Path,
        root: Path,
        rpc_token: str,
        extra_env: dict[str, str],
        log_dir: Path,
    ) -> None:
        self.name = name
        self.binary = binary
        self.port = pick_free_port()
        self.url = f"http://127.0.0.1:{self.port}"
        self.env = clean_child_env(root, self.port, rpc_token, extra_env)
        self.log_path = log_dir / f"{name}-{self.port}.log"
        self._log_file: Any = None
        self.proc: subprocess.Popen[bytes] | None = None

    def start(self, ready_timeout_s: float, poll_interval_s: float) -> float:
        self._log_file = self.log_path.open("wb")
        t0 = time.perf_counter()
        self.proc = subprocess.Popen(
            [str(self.binary)],
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
        )
        deadline = t0 + ready_timeout_s
        while True:
            rc = self.proc.poll()
            if rc is not None:
                raise RuntimeError(
                    f"Role '{self.name}' exited early with code {rc}.\n"
                    f"{self._tail_log()}"
                )
            if self._is_ready():
                return (time.perf_counter() - t0) * 1000.0
            if time.perf_counter() >= deadline:
                raise TimeoutError(
                    f"Role '{self.name}' ({self.url}) did not become ready within "
                    f"{ready_timeout_s:.1f}s.\n{self._tail_log()}"
                )
            time.sleep(poll_interval_s)

    def _is_ready(self) -> bool:
        conn: http.client.HTTPConnection | None = None
        try:
            conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=2.0)
            conn.request("GET", "/readyz")
            resp = conn.getresponse()
            resp.read()
            return 200 <= resp.status < 300
        except OSError:
            return False
        finally:
            if conn is not None:
                conn.close()

    def io_stats(self) -> dict[str, int] | None:
        if self.proc is None:
            return None
        return read_proc_io(self.proc.pid)

    def _tail_log(self, max_bytes: int = 4096) -> str:
        try:
            data = self.log_path.read_bytes()
            return data[-max_bytes:].decode("utf-8", errors="replace")
        except OSError:
            return "<no log available>"

    def stop(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            try:
                self.proc.send_signal(signal.SIGTERM)
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5.0)
            except OSError:
                pass
        self.proc = None
        if self._log_file is not None:
            try:
                self._log_file.close()
            except OSError:
                pass
            self._log_file = None


class McpClient:
    """Minimal stdlib JSON-RPC client for muninn-api `/mcp` over loopback."""

    def __init__(self, port: int, timeout_s: float = 40.0) -> None:
        self.port = port
        self.timeout_s = timeout_s
        self._conn: http.client.HTTPConnection | None = None
        self._req_id = 0

    def _connect(self) -> http.client.HTTPConnection:
        if self._conn is None:
            self._conn = http.client.HTTPConnection(
                "127.0.0.1", self.port, timeout=self.timeout_s
            )
        return self._conn

    def close(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            except OSError:
                pass
            self._conn = None

    def call_tool(
        self, name: str, arguments: dict[str, Any], *, retries: int = 2
    ) -> dict[str, Any]:
        self._req_id += 1
        args = dict(arguments)
        args["agent"] = AGENT
        args["user"] = USER
        payload = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": self._req_id,
                "method": "tools/call",
                "params": {"name": name, "arguments": args},
            }
        ).encode("utf-8")
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }

        last_err: Exception | None = None
        for _ in range(max(1, retries)):
            try:
                conn = self._connect()
                conn.request("POST", "/mcp", body=payload, headers=headers)
                resp = conn.getresponse()
                raw = resp.read()
                content_type = resp.getheader("Content-Type", "")
                if resp.status < 200 or resp.status >= 300:
                    raise RuntimeError(
                        f"MCP call '{name}' failed with HTTP {resp.status}: "
                        f"{raw.decode('utf-8', errors='replace')}"
                    )
                body = self._decode_response(raw, content_type)
                result = body.get("result")
                if not isinstance(result, dict):
                    raise RuntimeError(f"Unexpected MCP response for '{name}': {body}")
                if result.get("isError") is True:
                    raise RuntimeError(f"MCP tool '{name}' returned error: {result}")
                return result
            except (http.client.HTTPException, OSError) as exc:
                last_err = exc
                self.close()
        raise RuntimeError(f"MCP call '{name}' failed: {last_err}") from last_err

    @staticmethod
    def _decode_response(raw: bytes, content_type: str) -> dict[str, Any]:
        text = raw.decode("utf-8")
        if "text/event-stream" in content_type:
            for line in text.splitlines():
                if line.startswith("data:"):
                    data = line[5:].strip()
                    if data:
                        return json.loads(data)
            raise RuntimeError(f"No JSON event data in SSE response: {text!r}")
        return json.loads(text)


class Cluster:
    def __init__(
        self,
        binaries: Binaries,
        root: Path,
        vault_dir: Path,
        indexer_dir: Path,
        reader_dir: Path,
        log_dir: Path,
        rpc_token: str,
    ) -> None:
        self.binaries = binaries
        self.root = root
        self.vault_dir = vault_dir
        self.indexer_dir = indexer_dir
        self.reader_dir = reader_dir
        self.log_dir = log_dir
        self.rpc_token = rpc_token
        self.roles: dict[str, RoleProcess] = {}

    def start(self, ready_timeout_s: float, poll_interval_s: float) -> dict[str, float]:
        t_total = time.perf_counter()

        vault = RoleProcess(
            "vault",
            self.binaries.vault,
            self.root,
            self.rpc_token,
            {"MUNINN_ROOT_DIR": str(self.vault_dir)},
            self.log_dir,
        )
        self.roles["vault"] = vault
        vault_ms = vault.start(ready_timeout_s, poll_interval_s)

        indexer = RoleProcess(
            "indexer",
            self.binaries.search,
            self.root,
            self.rpc_token,
            {
                "MUNINN_VAULT_URL": vault.url,
                "MUNINN_SEARCH_DIR": str(self.indexer_dir.resolve()),
            },
            self.log_dir,
        )
        self.roles["indexer"] = indexer
        indexer_ms = indexer.start(ready_timeout_s, poll_interval_s)

        follower = RoleProcess(
            "follower",
            self.binaries.search,
            self.root,
            self.rpc_token,
            {
                "MUNINN_INDEXER_URL": indexer.url,
                "MUNINN_SEARCH_DIR": str(self.reader_dir.resolve()),
            },
            self.log_dir,
        )
        self.roles["follower"] = follower
        follower_ms = follower.start(ready_timeout_s, poll_interval_s)

        api = RoleProcess(
            "api",
            self.binaries.api,
            self.root,
            self.rpc_token,
            {
                "MUNINN_SEARCH_URL": follower.url,
                "MUNINN_VAULT_URL": vault.url,
            },
            self.log_dir,
        )
        self.roles["api"] = api
        api_ms = api.start(ready_timeout_s, poll_interval_s)

        total_ms = (time.perf_counter() - t_total) * 1000.0
        return {
            "vault_ms": round(vault_ms, 3),
            "indexer_ms": round(indexer_ms, 3),
            "follower_ms": round(follower_ms, 3),
            "api_ms": round(api_ms, 3),
            "total_ms": round(total_ms, 3),
        }

    def io_snapshot(self) -> dict[str, dict[str, int] | None]:
        return {name: role.io_stats() for name, role in self.roles.items()}

    def stop(self) -> None:
        for name in ("api", "follower", "indexer", "vault"):
            role = self.roles.pop(name, None)
            if role is not None:
                role.stop()


def wait_for_recall_hit(
    client: McpClient,
    query: str,
    expected_path: str,
    timeout_s: float,
    poll_interval_s: float,
) -> float:
    t0 = time.perf_counter()
    deadline = t0 + timeout_s
    while True:
        result = client.call_tool(
            "recall_memory_notes", {"query": query, "filters": []}
        )
        hits = result.get("structuredContent", {}).get("hits", [])
        if any(hit.get("path") == expected_path for hit in hits):
            return (time.perf_counter() - t0) * 1000.0
        if time.perf_counter() >= deadline:
            raise TimeoutError(
                f"Query '{query}' did not match '{expected_path}' within "
                f"{timeout_s:.1f}s (last hits: {hits[:3]})"
            )
        time.sleep(poll_interval_s)


def run_create_diary_probe(
    vault_dir: Path,
    api_port: int,
    note_count: int,
    repeat_index: int,
    rng: random.Random,
    timeout_s: float,
    poll_interval_s: float,
) -> tuple[dict[str, Any], list[float]]:
    """Create a managed diary note on disk while continuously recalling 'albatross'."""
    diary_stem = "2026-12-20"
    diary_id = f"{0xD1A2000000000000 | ((repeat_index + 1) & 0xFFFFFFFF):016x}"
    diary_dir = vault_dir / "Agents" / f"@{SCOPE}" / "diary"
    diary_path = diary_dir / f"{diary_stem}.{diary_id}.md"
    expected_virtual_path = f"Agents/@/diary/{diary_stem}.md"
    marker = f"diary{note_count}r{repeat_index}x{rng.randrange(10**8):08d}"
    existing_query = "albatross"

    existing_recall_samples: list[float] = []
    failure_count = 0
    failure_errors: list[str] = []
    started_event = threading.Event()
    stop_event = threading.Event()
    recall_pause_s = min(poll_interval_s, 0.01)

    def recall_worker() -> None:
        nonlocal failure_count
        recall_client = McpClient(api_port, timeout_s=timeout_s)
        try:
            while not stop_event.is_set():
                t0 = time.perf_counter()
                try:
                    res = recall_client.call_tool(
                        "recall_memory_notes",
                        {"query": existing_query, "filters": []},
                        retries=1,
                    )
                    elapsed_ms = (time.perf_counter() - t0) * 1000.0
                    hits = res.get("structuredContent", {}).get("hits", [])
                    if not hits:
                        raise RuntimeError(
                            f"Expected recall hits for query '{existing_query}'"
                        )
                    existing_recall_samples.append(elapsed_ms)
                except Exception as exc:
                    failure_count += 1
                    if len(failure_errors) < 5:
                        failure_errors.append(str(exc))
                    recall_client.close()
                finally:
                    started_event.set()
                if recall_pause_s > 0.0 and not stop_event.is_set():
                    time.sleep(recall_pause_s)
        finally:
            recall_client.close()

    worker = threading.Thread(target=recall_worker, daemon=True)
    worker.start()
    started_event.wait(timeout=timeout_s)

    poll_client = McpClient(api_port, timeout_s=timeout_s)
    marker_searchable = False
    marker_searchable_ms: float | None = None
    marker_poll_failures = 0
    try:
        diary_dir.mkdir(parents=True, exist_ok=True)
        t_create = time.perf_counter()
        diary_path.write_text(
            (
                "---\n"
                f"title: Diary {diary_stem}\n"
                "---\n\n"
                f"# Diary {diary_stem}\n\n"
                f"Unique diary marker: {marker}.\n"
            ),
            encoding="utf-8",
        )

        deadline = t_create + timeout_s
        while True:
            try:
                res = poll_client.call_tool(
                    "recall_memory_notes",
                    {"query": marker, "filters": []},
                    retries=1,
                )
                hits = res.get("structuredContent", {}).get("hits", [])
                if any(hit.get("path") == expected_virtual_path for hit in hits):
                    marker_searchable = True
                    marker_searchable_ms = (time.perf_counter() - t_create) * 1000.0
                    break
            except Exception:
                marker_poll_failures += 1
                poll_client.close()
            if time.perf_counter() >= deadline:
                break
            time.sleep(poll_interval_s)
    finally:
        stop_event.set()
        worker.join(timeout=timeout_s + 5.0)
        poll_client.close()

    existing_summary = summarize_ms(existing_recall_samples)
    result = {
        "diary_virtual_path": expected_virtual_path,
        "marker": marker,
        "query": existing_query,
        "marker_searchable": marker_searchable,
        "marker_searchable_ms": (
            round(marker_searchable_ms, 3) if marker_searchable_ms is not None else None
        ),
        "marker_poll_failures": marker_poll_failures,
        "existing_recall_ms": existing_summary,
        "existing_recall_max_ms": existing_summary["max"],
        "existing_recall_failures": failure_count,
        "existing_recall_errors": failure_errors,
    }
    return result, existing_recall_samples


def run_repeat(
    note_count: int,
    repeat_index: int,
    binaries: Binaries,
    args: argparse.Namespace,
) -> dict[str, Any]:
    rng = random.Random(args.seed + note_count * 1000 + repeat_index)
    poll_s = args.poll_interval_ms / 1000.0

    with tempfile.TemporaryDirectory(prefix=f"muninn-bench-{note_count}-") as tmp:
        root = Path(tmp).resolve()
        vault_dir = root / "vault"
        indexer_dir = root / "indexer"
        reader_dir = root / "reader"
        log_dir = root / "logs"
        for d in (vault_dir, indexer_dir, reader_dir, log_dir):
            d.mkdir(parents=True, exist_ok=True)

        t_seed = time.perf_counter()
        virtual_paths = seed_vault(vault_dir, note_count, shared_count=args.shared)
        seed_ms = (time.perf_counter() - t_seed) * 1000.0

        cluster = Cluster(
            binaries=binaries,
            root=root,
            vault_dir=vault_dir,
            indexer_dir=indexer_dir,
            reader_dir=reader_dir,
            log_dir=log_dir,
            rpc_token=args.rpc_token,
        )
        client: McpClient | None = None
        try:
            startup_ms = cluster.start(args.ready_timeout, poll_s)
            io_after_startup = cluster.io_snapshot()

            create_diary_result: dict[str, Any] | None = None
            create_diary_recall_samples: list[float] = []
            if args.create_diary:
                create_diary_result, create_diary_recall_samples = (
                    run_create_diary_probe(
                        vault_dir=vault_dir,
                        api_port=cluster.roles["api"].port,
                        note_count=note_count,
                        repeat_index=repeat_index,
                        rng=rng,
                        timeout_s=args.propagation_timeout,
                        poll_interval_s=poll_s,
                    )
                )

            client = McpClient(cluster.roles["api"].port)

            # Warmup reads and recalls before collecting latency distributions.
            read_targets = virtual_paths if virtual_paths else [PERSONA_VIRTUAL]
            for i in range(args.warmup):
                target = read_targets[i % len(read_targets)]
                client.call_tool("read_memory_note", {"path": target})
                client.call_tool(
                    "recall_memory_notes", {"query": "borrow", "filters": []}
                )

            read_samples: list[float] = []
            for _ in range(args.read_samples):
                target = rng.choice(read_targets)
                t0 = time.perf_counter()
                res = client.call_tool("read_memory_note", {"path": target})
                elapsed = (time.perf_counter() - t0) * 1000.0
                content = res.get("structuredContent", {}).get("content", "")
                if not content:
                    raise RuntimeError(f"Empty read content for {target}")
                read_samples.append(elapsed)

            recall_queries = ["borrow", "ownership", "albatross"]
            recall_samples: list[float] = []
            for i in range(args.recall_samples):
                query = recall_queries[i % len(recall_queries)]
                t0 = time.perf_counter()
                res = client.call_tool(
                    "recall_memory_notes", {"query": query, "filters": []}
                )
                elapsed = (time.perf_counter() - t0) * 1000.0
                hits = res.get("structuredContent", {}).get("hits", [])
                if not hits:
                    raise RuntimeError(f"Expected recall hits for query '{query}'")
                recall_samples.append(elapsed)

            edit_write_samples: list[float] = []
            edit_visibility_samples: list[float] = []
            edit_e2e_samples: list[float] = []
            last_marker = "albatross"
            for idx in range(args.edit_samples):
                marker = f"prop{note_count}r{repeat_index}i{idx}x{rng.randrange(10**8):08d}"
                last_marker = marker
                t_start = time.perf_counter()
                client.call_tool(
                    "write_memory_note",
                    {
                        "path": PERSONA_VIRTUAL,
                        "content": (
                            "---\ntitle: Persona\n---\n\n"
                            f"Updated persona marker {marker} albatross.\n"
                        ),
                    },
                )
                t_written = time.perf_counter()
                visibility_ms = wait_for_recall_hit(
                    client,
                    query=marker,
                    expected_path=PERSONA_VIRTUAL,
                    timeout_s=args.propagation_timeout,
                    poll_interval_s=poll_s,
                )
                t_visible = time.perf_counter()
                edit_write_samples.append((t_written - t_start) * 1000.0)
                edit_visibility_samples.append(visibility_ms)
                edit_e2e_samples.append((t_visible - t_start) * 1000.0)

            io_after_workload = cluster.io_snapshot()
            io_workload_delta = {
                role: diff_proc_io(
                    io_after_startup.get(role), io_after_workload.get(role)
                )
                for role in ("vault", "indexer", "follower", "api")
            }

            client.close()
            client = None
            cluster.stop()

            # Warm restart: keep vault data and retained search snapshots intact.
            warm_restart_ms = cluster.start(args.ready_timeout, poll_s)
            client = McpClient(cluster.roles["api"].port)
            verify_ms = wait_for_recall_hit(
                client,
                query=last_marker,
                expected_path=PERSONA_VIRTUAL,
                timeout_s=args.propagation_timeout,
                poll_interval_s=poll_s,
            )
            warm_restart_ms["verify_recall_ms"] = round(verify_ms, 3)
            io_after_warm_restart = cluster.io_snapshot()

            repeat_result: dict[str, Any] = {
                "repeat": repeat_index,
                "seed_ms": round(seed_ms, 3),
                "startup_ms": startup_ms,
                "read_ms": summarize_ms(read_samples),
                "recall_ms": summarize_ms(recall_samples),
                "edit_propagation_ms": {
                    "write_ms": summarize_ms(edit_write_samples),
                    "visibility_ms": summarize_ms(edit_visibility_samples),
                    "end_to_end_ms": summarize_ms(edit_e2e_samples),
                },
                "warm_restart_ms": warm_restart_ms,
                "proc_io": {
                    "after_startup": io_after_startup,
                    "after_workload": io_after_workload,
                    "workload_delta": io_workload_delta,
                    "after_warm_restart": io_after_warm_restart,
                },
                "_raw": {
                    "read": read_samples,
                    "recall": recall_samples,
                    "edit_write": edit_write_samples,
                    "edit_visibility": edit_visibility_samples,
                    "edit_e2e": edit_e2e_samples,
                },
            }
            if create_diary_result is not None:
                repeat_result["create_diary"] = create_diary_result
                repeat_result["_raw"]["create_diary_existing_recall"] = (
                    create_diary_recall_samples
                )
            return repeat_result
        finally:
            if client is not None:
                client.close()
            cluster.stop()


def aggregate_repeats(repeats: list[dict[str, Any]]) -> dict[str, Any]:
    def collect_metric(section: str, key: str) -> dict[str, Any]:
        return summarize_ms([float(r[section][key]) for r in repeats])

    all_reads = [v for r in repeats for v in r["_raw"]["read"]]
    all_recalls = [v for r in repeats for v in r["_raw"]["recall"]]
    all_edit_write = [v for r in repeats for v in r["_raw"]["edit_write"]]
    all_edit_vis = [v for r in repeats for v in r["_raw"]["edit_visibility"]]
    all_edit_e2e = [v for r in repeats for v in r["_raw"]["edit_e2e"]]

    summary: dict[str, Any] = {
        "startup_ms": {
            key: collect_metric("startup_ms", key)
            for key in ("vault_ms", "indexer_ms", "follower_ms", "api_ms", "total_ms")
        },
        "read_ms": summarize_ms(all_reads),
        "recall_ms": summarize_ms(all_recalls),
        "edit_propagation_ms": {
            "write_ms": summarize_ms(all_edit_write),
            "visibility_ms": summarize_ms(all_edit_vis),
            "end_to_end_ms": summarize_ms(all_edit_e2e),
        },
        "warm_restart_ms": {
            key: collect_metric("warm_restart_ms", key)
            for key in (
                "vault_ms",
                "indexer_ms",
                "follower_ms",
                "api_ms",
                "total_ms",
                "verify_recall_ms",
            )
        },
    }
    if repeats and "create_diary" in repeats[0]:
        all_diary_recalls = [
            v
            for r in repeats
            for v in r["_raw"].get("create_diary_existing_recall", [])
        ]
        searchable_times = [
            float(r["create_diary"]["marker_searchable_ms"])
            for r in repeats
            if r["create_diary"]["marker_searchable_ms"] is not None
        ]
        diary_recall_summary = summarize_ms(all_diary_recalls)
        summary["create_diary"] = {
            "marker_searchable_count": len(searchable_times),
            "marker_timeout_count": len(repeats) - len(searchable_times),
            "marker_searchable_ms": summarize_ms(searchable_times),
            "existing_recall_ms": diary_recall_summary,
            "existing_recall_max_ms": diary_recall_summary["max"],
            "existing_recall_failures": sum(
                int(r["create_diary"]["existing_recall_failures"]) for r in repeats
            ),
            "marker_poll_failures": sum(
                int(r["create_diary"]["marker_poll_failures"]) for r in repeats
            ),
        }
    return summary


def parse_sizes(raw_sizes: list[str]) -> list[int]:
    sizes: list[int] = []
    for item in raw_sizes:
        for part in item.split(","):
            part = part.strip()
            if not part:
                continue
            value = int(part)
            if value < 1:
                raise argparse.ArgumentTypeError("sizes must be >= 1")
            sizes.append(value)
    if not sizes:
        raise argparse.ArgumentTypeError("at least one size is required")
    return sizes


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Benchmark Muninn distributed roles with isolated synthetic vaults."
    )
    parser.add_argument(
        "--sizes",
        nargs="+",
        default=["100"],
        help="Note counts to benchmark (space- or comma-separated, default: 100).",
    )
    parser.add_argument(
        "--repeats",
        type=int,
        default=1,
        help="Number of full benchmark repeats per size (default: 1).",
    )
    parser.add_argument(
        "--read-samples",
        type=int,
        default=50,
        help="Measured read_memory_note calls per repeat (default: 50).",
    )
    parser.add_argument(
        "--recall-samples",
        type=int,
        default=50,
        help="Measured recall_memory_notes calls per repeat (default: 50).",
    )
    parser.add_argument(
        "--edit-samples",
        type=int,
        default=3,
        help="Measured single-edit propagation cycles per repeat (default: 3).",
    )
    parser.add_argument(
        "--warmup",
        type=int,
        default=5,
        help="Unmeasured warmup read/recall pairs before timing (default: 5).",
    )
    parser.add_argument(
        "--bin-dir",
        default=None,
        help="Directory containing muninn-vault, muninn-search, and muninn-api.",
    )
    parser.add_argument("--vault-bin", default=None, help="Explicit muninn-vault path.")
    parser.add_argument(
        "--search-bin", default=None, help="Explicit muninn-search path."
    )
    parser.add_argument("--api-bin", default=None, help="Explicit muninn-api path.")
    parser.add_argument(
        "--rpc-token",
        default=DEFAULT_RPC_TOKEN,
        help=f"Shared MUNINN_RPC_TOKEN for cluster roles (default: {DEFAULT_RPC_TOKEN}).",
    )
    parser.add_argument(
        "--ready-timeout",
        type=float,
        default=90.0,
        help="Seconds to wait for each role /readyz (default: 90).",
    )
    parser.add_argument(
        "--propagation-timeout",
        type=float,
        default=30.0,
        help="Seconds to wait for edit propagation to follower (default: 30).",
    )
    parser.add_argument(
        "--poll-interval-ms",
        type=float,
        default=25.0,
        help="Polling interval in milliseconds for readiness and propagation (default: 25).",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=42,
        help="Deterministic RNG seed (default: 42).",
    )
    parser.add_argument(
        "--output",
        default=None,
        help="Write JSON output to this path instead of stdout.",
    )
    parser.add_argument(
        "--shared",
        type=int,
        default=0,
        help=(
            "Number of personal Markdown notes to seed outside managed Agents/ "
            "(default: 0)."
        ),
    )
    parser.add_argument(
        "--create-diary",
        action="store_true",
        help=(
            "After cold start, create a new managed diary note via filesystem "
            "while continuously recalling 'albatross' via API."
        ),
    )
    parser.add_argument(
        "--compact",
        action="store_true",
        help="Emit compact single-line JSON instead of indented JSON.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    sizes = parse_sizes(args.sizes)
    if args.repeats < 1:
        parser.error("--repeats must be >= 1")
    if args.read_samples < 1 or args.recall_samples < 1 or args.edit_samples < 1:
        parser.error("--read-samples, --recall-samples, and --edit-samples must be >= 1")
    if args.warmup < 0:
        parser.error("--warmup must be >= 0")
    if args.shared < 0:
        parser.error("--shared must be >= 0")

    binaries = resolve_binaries(
        args.bin_dir, args.vault_bin, args.search_bin, args.api_bin
    )

    size_results: list[dict[str, Any]] = []
    for note_count in sizes:
        repeats_out: list[dict[str, Any]] = []
        for rep in range(args.repeats):
            repeats_out.append(run_repeat(note_count, rep, binaries, args))
        summary = aggregate_repeats(repeats_out)
        for rep_entry in repeats_out:
            rep_entry.pop("_raw", None)
        size_results.append(
            {
                "note_count": note_count,
                "summary": summary,
                "repeats": repeats_out,
            }
        )

    report = {
        "schema_version": 1,
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "platform": {
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "python": platform.python_version(),
        },
        "binaries": {
            "vault": str(binaries.vault),
            "search": str(binaries.search),
            "api": str(binaries.api),
        },
        "config": {
            "sizes": sizes,
            "shared": args.shared,
            "create_diary": args.create_diary,
            "repeats": args.repeats,
            "read_samples": args.read_samples,
            "recall_samples": args.recall_samples,
            "edit_samples": args.edit_samples,
            "warmup": args.warmup,
            "poll_interval_ms": args.poll_interval_ms,
            "seed": args.seed,
        },
        "results": size_results,
    }

    indent = None if args.compact else 2
    rendered = json.dumps(report, indent=indent) + "\n"
    if args.output:
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
