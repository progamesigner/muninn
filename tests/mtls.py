#!/usr/bin/env python3
"""End-to-end mTLS check for the distributed roles, using only the stdlib and the openssl CLI.

Build first: cargo build --features distributed --bins
Run:         python3 tests/mtls.py [--bin-dir target/debug] [--keep]

Starts Vault, a publishing Search, a follower Search and API from the debug binaries with
ephemeral certificates. Every internal gRPC URL is https://localhost:<MUNINN_RPC_TLS_BIND port>.
Vault and Search know both role tokens; API only knows its own.
"""

import argparse
import fcntl
import hashlib
import json
import os
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
PERSONA = "Agents/@/PERSONA.md"
API_TOKEN = "mtls-api-token"
SEARCH_TOKEN = "mtls-search-token"
VAULT_NAME = "muninn-vault.default.svc"
SEARCH_NAME = "muninn-search-0.muninn-search.default.svc"

# Expected access matrix: which caller token each gRPC method admits on each server role.
ACCESS = {
    "vault": {"Probe": "api", "Execute": "api", "Head": "search", "Changes": "search", "Document": "search",
              "Documents": "search", "Subscribe": "search"},
    "search": {"Execute": "api", "Head": "search", "Snapshot": "search", "Chunk": "search", "Subscribe": "search"},
}
TOKENS = {"api": API_TOKEN, "search": SEARCH_TOKEN}

HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))
failures = []


def check(ok, label, detail=""):
    print(("PASS " if ok else "FAIL ") + label + ("" if ok else f": {detail}"), flush=True)
    if not ok:
        failures.append(label)


# ---------- certificates ----------


def openssl(*args, cwd):
    subprocess.run(["openssl", *args], cwd=cwd, check=True, capture_output=True)


def make_ca(dir, name):
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", f"{name}.key", "-out", f"{name}.crt", "-days", "1", "-subj", f"/CN={name}",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign", cwd=dir)
    return dir / f"{name}.crt"


def make_leaf(dir, ca, name, dns, client_only=False):
    usage = "clientAuth" if client_only else "serverAuth,clientAuth"
    sans = ",".join([f"DNS:{d}" for d in dns] + ([] if client_only else ["IP:127.0.0.1"]))
    (dir / f"{name}.ext").write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature\n"
        f"extendedKeyUsage={usage}\n"
        f"subjectAltName={sans}\n"
    )
    openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
            "-keyout", f"{name}.key", "-out", f"{name}.csr", "-subj", f"/CN={name}", cwd=dir)
    openssl("x509", "-req", "-in", f"{name}.csr", "-CA", f"{ca}.crt", "-CAkey", f"{ca}.key",
            "-CAcreateserial", "-days", "1", "-sha256", "-extfile", f"{name}.ext",
            "-out", f"{name}.crt", cwd=dir)
    return dir / f"{name}.crt", dir / f"{name}.key"


# ---------- processes ----------


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Proc:
    def __init__(self, label, binary, root, env):
        self.label, self.binary, self.root = label, binary, root
        self.http = free_port()
        self.url = f"http://127.0.0.1:{self.http}"
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("MUNINN_")}
        self.env.update(MUNINN_HTTP_BIND=f"127.0.0.1:{self.http}",
                        MUNINN_LOCK_DIR=str(root / f"locks-{self.http}"), **env)
        self.log = root / f"{label}.log"
        self.child = None

    def start(self, timeout=90):
        with open(self.log, "ab") as log:
            self.child = subprocess.Popen([str(self.binary)], env=self.env, stdout=log,
                                          stderr=subprocess.STDOUT, start_new_session=True)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.child.poll() is not None:
                raise RuntimeError(f"{self.label} exited with {self.child.returncode}")
            if get(f"{self.url}/readyz")[0] == 200:
                return
            time.sleep(0.1)
        raise RuntimeError(f"{self.label} did not become ready")

    def stop(self):
        if self.child and self.child.poll() is None:
            os.killpg(self.child.pid, signal.SIGKILL)
            self.child.wait()

    def tail(self, lines=40):
        text = self.log.read_text(errors="replace").splitlines() if self.log.exists() else []
        return "\n".join(text[-lines:])


def get(url):
    try:
        with HTTP.open(url, timeout=5) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode(errors="replace")
    except OSError as e:
        return None, str(e)


def mcp(api, name, args):
    args = {**args, "agent": "jarvis", "user": "tony"}
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": {"name": name, "arguments": args}}).encode()
    req = urllib.request.Request(f"{api.url}/mcp", data=body, method="POST", headers={
        "Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    with HTTP.open(req, timeout=40) as r:
        text = r.read().decode()
    if not text.lstrip().startswith("{"):
        text = next(line[5:] for line in text.splitlines() if line.startswith("data:") and
                    line[5:].strip())
    reply = json.loads(text)
    assert isinstance(reply.get("result"), dict), reply
    return reply["result"]


def wait_for_hit(api, word, timeout=90):
    deadline = time.monotonic() + timeout
    while True:
        result = mcp(api, "recall_memory_notes", {"query": word, "filters": []})
        hits = result.get("structuredContent", {}).get("hits") or []
        if hits and hits[0].get("path") == PERSONA:
            return True
        if time.monotonic() > deadline:
            return False
        time.sleep(0.2)


# ---------- minimal gRPC over HTTP/2 ----------


def frame(kind, flags, stream, payload=b""):
    return struct.pack(">I", len(payload))[1:] + bytes([kind, flags]) + struct.pack(">I", stream) + payload


def hpack_int(value, bits):
    top = (1 << bits) - 1
    if value < top:
        return bytes([value])
    out, value = [top], value - top
    while value >= 128:
        out.append((value & 127) | 128)
        value >>= 7
    return bytes(out + [value])


def hpack(headers):
    block = b""
    for name, value in headers:
        n, v = name.encode(), value.encode()
        block += b"\x00" + hpack_int(len(n), 7) + n + hpack_int(len(v), 7) + v
    return block


def varint(n):
    out = b""
    while n >= 128:
        out += bytes([(n & 127) | 128])
        n >>= 7
    return out + bytes([n])


def proto(*fields):
    return b"".join(varint(num << 3 | 2) + varint(len(v)) + v for num, v in fields if v)


class Rpc:
    def __init__(self, error=None, frames=0, data=b""):
        self.error, self.frames, self.data = error, frames, data

    @property
    def accepted(self):
        """A gRPC reply message arrived; rejections end the stream without one."""
        return len(self.data) >= 5 and self.data[0] == 0

    @property
    def tls_rejected(self):
        return self.error is not None or self.frames == 0

    def __repr__(self):
        return f"Rpc(error={self.error!r}, frames={self.frames}, data={len(self.data)}B)"


def recv_exact(sock, n):
    buf = b""
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("connection closed")
        buf += chunk
    return buf


def grpc(port, method, message, token=None, cert=None, ca=None, server_name="localhost", tls=True):
    """One unary call; returns what the server sent back on stream 1."""
    result = Rpc()
    try:
        raw = socket.create_connection(("127.0.0.1", port), timeout=10)
        if tls:
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            ctx.load_verify_locations(ca)
            if cert:
                ctx.load_cert_chain(*cert)
            ctx.set_alpn_protocols(["h2"])
            sock = ctx.wrap_socket(raw, server_hostname=server_name)
        else:
            sock = raw
        with sock:
            headers = [(":method", "POST"), (":scheme", "https" if tls else "http"),
                       (":path", f"/muninn.v1.Cluster/{method}"), (":authority", server_name),
                       ("content-type", "application/grpc"), ("te", "trailers")]
            if token is not None:
                headers.append(("x-muninn-token", token))
            body = b"\x00" + struct.pack(">I", len(message)) + message
            sock.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"
                         + frame(4, 0, 0, struct.pack(">HI", 4, 1 << 30))
                         + frame(8, 0, 0, struct.pack(">I", 1 << 30))
                         + frame(1, 0x4, 1, hpack(headers))
                         + frame(0, 0x1, 1, body))
            while True:
                head = recv_exact(sock, 9)
                length = int.from_bytes(head[:3], "big")
                kind, flags = head[3], head[4]
                stream = int.from_bytes(head[5:9], "big") & 0x7FFFFFFF
                payload = recv_exact(sock, length)
                result.frames += 1
                if kind == 4 and not flags & 1:
                    sock.sendall(frame(4, 1, 0))
                elif kind == 6 and not flags & 1:
                    sock.sendall(frame(6, 1, 0, payload))
                elif kind == 7 or (kind == 3 and stream == 1):
                    break
                elif stream == 1 and kind == 0:
                    pad = payload[0] if flags & 0x8 else 0
                    result.data += payload[1 if flags & 0x8 else 0:len(payload) - pad]
                if method == "Subscribe" and result.accepted:
                    break
                if stream == 1 and kind in (0, 1) and flags & 1:
                    break
    except (OSError, EOFError) as e:
        result.error = f"{type(e).__name__}: {e}"
    return result


def reply_bytes(rpc):
    """Field 1 of the reply message (Payload.data or Reply.result)."""
    msg, i = rpc.data[5:], 0
    while i < len(msg):
        tag = msg[i]
        i += 1
        size = shift = 0
        while True:
            b = msg[i]
            i += 1
            size |= (b & 127) << shift
            shift += 7
            if b < 128:
                break
        if tag == 0x0A:
            return msg[i:i + size]
        i += size
    return b""


# ---------- scenario ----------


def requests():
    args = json.dumps({"path": PERSONA, "agent": "jarvis", "user": "tony"}).encode()
    return {
        "Execute": proto((1, b"read_memory_note"), (2, args), (3, b'"AllScopes"')),
        "Changes": proto((1, b"null")),
        "Snapshot": proto((1, b"null")),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--bin-dir", type=Path, default=REPO / "target" / "debug")
    parser.add_argument("--keep", action="store_true", help="keep the temporary directory")
    opts = parser.parse_args()
    bins = {r: opts.bin_dir.resolve() / f"muninn-{r}" for r in ("vault", "search", "api")}
    missing = [str(p) for p in bins.values() if not p.is_file()]
    if missing:
        sys.exit(f"missing binaries: {', '.join(missing)} (cargo build --features distributed --bins)")
    if not shutil.which("openssl"):
        sys.exit("openssl not found on PATH")

    tmp = Path(tempfile.mkdtemp(prefix="muninn-mtls-"))
    certs = tmp / "certs"
    certs.mkdir()
    ca = make_ca(certs, "ca")
    vault_pair = make_leaf(certs, "ca", "vault", [VAULT_NAME, "muninn-vault", "localhost"])
    search_pair = make_leaf(certs, "ca", "search",
                            [SEARCH_NAME, "muninn-search.default.svc", "localhost"])
    api_pair = make_leaf(certs, "ca", "api", ["muninn-api.default.svc"], client_only=True)
    make_ca(certs, "rogue-ca")
    rogue_pair = make_leaf(certs, "rogue-ca", "rogue", ["localhost"])

    def tls_env(pair, bind=True):
        env = {"MUNINN_RPC_TLS_CA": str(ca), "MUNINN_RPC_TLS_CERT": str(pair[0]),
               "MUNINN_RPC_TLS_KEY": str(pair[1])}
        if bind:
            port = free_port()
            env["MUNINN_RPC_TLS_BIND"] = f"127.0.0.1:{port}"
        return env

    both = {"MUNINN_RPC_API_TOKEN": API_TOKEN, "MUNINN_RPC_SEARCH_TOKEN": SEARCH_TOKEN}
    data = tmp / "vault"
    data.mkdir()

    def tls_port(proc):
        return int(proc.env["MUNINN_RPC_TLS_BIND"].rsplit(":", 1)[1])

    def https(proc):
        return f"https://localhost:{tls_port(proc)}"

    vault = Proc("vault", bins["vault"], tmp,
                 {**both, **tls_env(vault_pair), "MUNINN_ROOT_DIR": str(data)})
    indexer = Proc("indexer", bins["search"], tmp,
                   {**both, **tls_env(search_pair), "MUNINN_VAULT_URL": https(vault),
                    "MUNINN_SEARCH_DIR": str(tmp / "indexer")})
    reader = Proc("reader", bins["search"], tmp,
                  {**both, **tls_env(search_pair), "MUNINN_VAULT_URL": https(vault),
                   "MUNINN_SEARCH_DIR": str(tmp / "reader")})
    vault.env["MUNINN_SEARCH_PEERS"] = f"{https(indexer)},{https(reader)}"
    for peer in (indexer, reader):
        peer.env["MUNINN_ADVERTISE_URL"] = https(peer)
    api = Proc("api", bins["api"], tmp,
               {"MUNINN_RPC_API_TOKEN": API_TOKEN, **tls_env(api_pair, bind=False),
                "MUNINN_VAULT_URL": https(vault), "MUNINN_SEARCH_URL": https(reader)})
    procs = [vault, indexer, reader, api]
    print(f"work dir: {tmp}", flush=True)

    try:
        for proc in procs:
            proc.start()
        print("all roles ready", flush=True)

        for proc in procs:
            for path in ("/healthz", "/readyz"):
                status, body = get(proc.url + path)
                check(status == 200, f"{proc.label} HTTP {path}", f"{status} {body[:200]}")

        # Client-facing flow through API, which reaches Vault and Search only over mTLS.
        write = mcp(api, "write_memory_note", {"path": PERSONA, "content": "albatross"})
        check(write.get("isError") is not True, "API write through Vault", write)
        read = mcp(api, "read_memory_note", {"path": PERSONA})
        check(read.get("structuredContent", {}).get("content") == "albatross",
              "API read from Vault", read)
        check(read.get("structuredContent", {}).get("stale") is not True, "read is not stale", read)
        check(wait_for_hit(api, "albatross"), "recall via follower after replication")
        note = next((data / "Agents" / "@jarvis.tony").glob("*.md"), None)
        check(note is not None, "note written to Vault disk")
        if note:
            note.write_text("cormorant")
            check(wait_for_hit(api, "cormorant"), "external edit reaches follower over mTLS")
        status, body = get(f"{api.url}/v1/context?agent=jarvis&user=tony")
        check(status == 200 and "cormorant" in body, "API HTTP /v1/context", f"{status} {body[:200]}")

        reqs = requests()
        reqs["Probe"] = reqs["Subscribe"] = b""
        reqs["Document"] = proto((1, note.relative_to(data).as_posix().encode()),
                                 (2, hashlib.sha256(note.read_bytes()).hexdigest().encode()))
        reqs["Documents"] = proto((1, reqs["Document"]))
        deadline = time.monotonic() + 60
        while "muninn_checkpoint_pending 0" not in get(indexer.url + "/metrics")[1].splitlines():
            if time.monotonic() > deadline:
                raise TimeoutError("indexer checkpoint did not finish")
            time.sleep(0.1)
        manifest = json.loads((tmp / "indexer" / "snapshots" / "CURRENT").read_bytes())
        chunk = next(h for rec in manifest["files"].values() for h in rec["chunks"])
        reqs["Chunk"] = proto((1, chunk.encode()))
        cert_for = {"vault": search_pair, "search": search_pair}

        # Token matrix over a valid mTLS session; a reply message means the token was admitted.
        for role, proc in (("vault", vault), ("search", indexer)):
            port = tls_port(proc)
            reqs["Head"] = b"\x08\x01" if role == "search" else b""
            for method, allowed in ACCESS[role].items():
                for caller, token in TOKENS.items():
                    rpc = grpc(port, method, reqs[method], token, cert_for[role], ca)
                    want = caller == allowed
                    check(rpc.accepted == want,
                          f"{role} {method} {'admits' if want else 'rejects'} {caller} token", rpc)
                good = TOKENS[allowed]
                for label, token in (("no token", None), ("bogus token", good + "x"),
                                     ("short token", "x")):
                    rpc = grpc(port, method, reqs[method], token, cert_for[role], ca)
                    check(not rpc.accepted, f"{role} {method} rejects {label}", rpc)

        execute = grpc(tls_port(vault), "Execute", reqs["Execute"], API_TOKEN, api_pair, ca)
        result = json.loads(reply_bytes(execute) or b"{}")
        check(result.get("structuredContent", {}).get("content") == "cormorant",
              "API client cert + API token executes on Vault", result)

        # Transport-level rejections on every TLS listener.
        for proc, name in ((vault, VAULT_NAME), (indexer, SEARCH_NAME), (reader, SEARCH_NAME)):
            port, label = tls_port(proc), proc.label
            ok = grpc(port, "Snapshot" if label != "vault" else "Changes", reqs["Changes"],
                      SEARCH_TOKEN, search_pair, ca, server_name=name)
            check(ok.accepted, f"{label} accepts verified mTLS as {name}", ok)
            rpc = grpc(port, "Changes", reqs["Changes"], SEARCH_TOKEN, None, ca)
            check(not rpc.accepted and rpc.tls_rejected, f"{label} rejects no client certificate", rpc)
            rpc = grpc(port, "Changes", reqs["Changes"], SEARCH_TOKEN, rogue_pair, ca)
            check(not rpc.accepted and rpc.tls_rejected, f"{label} rejects foreign-CA client cert", rpc)
            rpc = grpc(port, "Changes", reqs["Changes"], SEARCH_TOKEN, tls=False)
            check(not rpc.accepted, f"{label} rejects plaintext HTTP/2 on TLS port", rpc)
        rpc = grpc(tls_port(vault), "Changes", reqs["Changes"], SEARCH_TOKEN, search_pair, ca,
                   server_name=SEARCH_NAME)
        check(rpc.error is not None and "CERTIFICATE_VERIFY_FAILED" in rpc.error,
              "Vault certificate does not verify as the Search name", rpc)
        rpc = grpc(vault.http, "Changes", reqs["Changes"], SEARCH_TOKEN, tls=False,
                   server_name="127.0.0.1")
        check(not rpc.accepted, "Vault HTTP port does not serve plaintext gRPC", rpc)

        # SIGTERM while a write waits for its file lock: Vault must still answer it.
        locks = [open(f, "r+") for f in Path(vault.env["MUNINN_LOCK_DIR"]).rglob("*") if f.is_file()]
        for lock in locks:
            fcntl.flock(lock, fcntl.LOCK_EX)
        with ThreadPoolExecutor() as pool:
            write = pool.submit(mcp, api, "write_memory_note", {"path": PERSONA, "content": "heron"})
            time.sleep(1)
            check(not write.done(), "write waits for its lock")
            vault.child.terminate()
            time.sleep(1)
            for lock in locks:
                lock.close()
            check(write.result().get("isError") is not True, "Vault answers a write after SIGTERM",
                  write.result())
        check(vault.child.wait(10) == 0, "Vault exits after SIGTERM")
    except Exception as e:
        check(False, "scenario", f"{type(e).__name__}: {e}")
    finally:
        for proc in procs:
            proc.stop()
        if failures:
            for proc in procs:
                print(f"\n--- {proc.label} log tail ---\n{proc.tail()}")
        if opts.keep or failures:
            print(f"\nkept {tmp}")
        else:
            shutil.rmtree(tmp, ignore_errors=True)

    print(f"\n{len(failures)} failure(s)" if failures else "\nall checks passed")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
