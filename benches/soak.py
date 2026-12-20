"""Exercise idle election, concurrent edits, failover and rejoin on loopback."""

import argparse
import json
import math
import secrets
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path
from urllib.request import urlopen

from distributed import (
    McpClient,
    RoleProcess,
    resolve_binaries,
    seed_vault,
    summarize_ms,
    wait_for_recall_hit,
)


def metrics(role: RoleProcess) -> dict[str, float]:
    with urlopen(role.url + "/metrics", timeout=5) as response:
        return {
            name: float(value)
            for line in response.read().decode().splitlines()
            if line.startswith("muninn_")
            for name, value in [line.split()]
        }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir")
    parser.add_argument("--seconds", type=float, default=1800, help="Time per phase")
    parser.add_argument("--notes", type=int, default=100)
    parser.add_argument("--shared", type=int, default=0)
    parser.add_argument("--edit-samples", type=int, default=0)
    parser.add_argument("--timeout", type=float, default=180)
    args = parser.parse_args()
    if args.shared < 0 or args.edit_samples < 0:
        parser.error("shared and edit-samples must be nonnegative")
    if args.notes < 1 or not all(
        math.isfinite(v) and v > 0 for v in (args.seconds, args.timeout)
    ):
        parser.error("all numeric arguments must be positive")
    bins = resolve_binaries(args.bin_dir, None, None, None)
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        root = Path(directory).resolve()
        data = root / "vault"
        path = seed_vault(data, args.notes, args.shared)[0]
        note = next(data.rglob("note-000000.*.md"))
        token = secrets.token_hex(32)

        def role(name: str, binary: Path, **env: str) -> RoleProcess:
            proc = RoleProcess(name, binary, root, token, env, root)
            stack.callback(proc.stop)
            return proc

        vault = role("vault", bins.vault, MUNINN_ROOT_DIR=str(data))
        peers = []
        for name in ("first", "second", "third"):
            peer = role(
                name,
                bins.search,
                MUNINN_VAULT_URL=vault.url,
                MUNINN_SEARCH_DIR=str(root / name),
            )
            peer.env["MUNINN_ADVERTISE_URL"] = peer.url
            peers.append(peer)
        first, second, _ = peers
        vault.env["MUNINN_SEARCH_PEERS"] = ",".join(p.url for p in peers)
        vault.start(args.timeout, 0.05)
        clients = []
        for peer in peers:
            peer.start(args.timeout, 0.05)
            api = role("api", bins.api, MUNINN_SEARCH_URL=peer.url, MUNINN_VAULT_URL=vault.url)
            api.start(args.timeout, 0.05)
            client = McpClient(api.port)
            stack.callback(client.close)
            clients.append(client)

        def check(expected: RoleProcess, elections: int) -> None:
            if metrics(vault)["muninn_publisher_elections_total"] != elections:
                raise RuntimeError("unexpected election count")
            for peer in peers:
                stats = metrics(peer)
                if stats["muninn_search_publisher"] != int(peer is expected):
                    raise RuntimeError(f"wrong publisher: {stats}")
                if (
                    stats["muninn_campaign_disconnects_total"]
                    or stats["muninn_subscription_retries_total"]
                ):
                    raise RuntimeError(
                        f"unexpected disconnect on {peer.name}: {stats}\n"
                        f"{peer._tail_log()}\n{vault._tail_log()}"
                    )

        def recall(client: McpClient) -> None:
            result = client.call_tool(
                "recall_memory_notes", {"query": "albatross", "filters": []}, retries=1
            )
            if not result["structuredContent"]["hits"]:
                raise RuntimeError("existing note disappeared")

        check(first, 1)
        time.sleep(args.seconds)
        check(first, 1)
        edits = []
        for _ in range(args.edit_samples):
            marker = "edit" + secrets.token_hex(8)
            start = time.monotonic()
            clients[0].call_tool(
                "write_memory_note", {"path": path, "content": marker}, retries=1
            )
            for client in clients:
                wait_for_recall_hit(client, marker, path, args.timeout, 0.05)
            edits.append((time.monotonic() - start) * 1000)
            check(first, 1)

        samples = []
        end = time.monotonic() + args.seconds
        while time.monotonic() < end or not samples:
            marker = "marker" + secrets.token_hex(8)
            start = time.monotonic()
            with note.open("wb", buffering=0) as output:
                for _ in range(250):
                    output.write(b"edit ")
                    time.sleep(0.004)
                output.write(marker.encode())
            for client in clients:
                recall(client)
                wait_for_recall_hit(client, marker, path, args.timeout, 0.05)
            samples.append((time.monotonic() - start) * 1000)
            check(first, 1)

        start = time.monotonic()
        first.stop()
        for client in clients[1:]:
            recall(client)
        note.write_text("afterpromotion", encoding="utf-8")
        wait_for_recall_hit(clients[1], "afterpromotion", path, args.timeout, 0.05)
        failover_ms = (time.monotonic() - start) * 1000
        first.start(args.timeout, 0.05)
        for client in clients:
            wait_for_recall_hit(client, "afterpromotion", path, args.timeout, 0.05)
        sequence = metrics(vault)["muninn_sequence"]
        for peer in peers:
            stats = metrics(peer)
            if (
                stats["muninn_sequence"] != sequence
                or stats["muninn_search_publisher"] != int(peer is second)
            ):
                raise RuntimeError(f"{peer.name} failed to converge at {sequence}: {stats}")
        if metrics(vault)["muninn_publisher_elections_total"] != 2:
            raise RuntimeError("expected one promotion")
        report = {
            "seconds_per_phase": args.seconds,
            "burst_ms": summarize_ms(samples),
            "failover_ms": failover_ms,
            "sequence": sequence,
            "publisher": metrics(second),
        }
        if edits:
            report["all_replicas_edit_ms"] = summarize_ms(edits)
        print(json.dumps(report))


if __name__ == "__main__":
    main()
