#!/usr/bin/env bash
main() {
# Prepare and run a same-host, text-only Model Router.
set +x
set -euo pipefail
exec python3 - "$@" <<'PY'
import argparse
from collections import deque
from contextlib import closing
import hashlib
from http.client import HTTPConnection, HTTPException
import platform
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
from threading import Condition, Thread
import time
import urllib.request

parser = argparse.ArgumentParser(prog="install.sh", description="Start a new loopback-only Model Router and verify one one-token completion.")
parser.add_argument("--upstream", required=True, help="existing http://127.0.0.1:PORT/v1 model server")
parser.add_argument("--model", required=True, help="exact upstream model ID")
parser.add_argument("--context", required=True, type=int, help="tested context limit of that model")
parser.add_argument("--state", required=True, type=Path, help="new private directory; parent must exist")
parser.add_argument("--port", default=4011, type=int)
source = parser.add_mutually_exclusive_group()
source.add_argument("--binary", help="use this installed executable; do not download")
source.add_argument("--download", action="store_true", help="use the pinned Linux x86-64 binary (glibc 2.34+)")
parser.add_argument("--check", action="store_true", help="stop after the first successful completion")
args = parser.parse_args()

address = re.fullmatch(r"http://127\.0\.0\.1:([0-9]{1,5})/v1/?", args.upstream)
if not address or not 1 <= int(address[1]) <= 65535:
    parser.error("--upstream must be http://127.0.0.1:PORT/v1")
if args.port in (4001, int(address[1])) or not 1024 <= args.port <= 65535:
    parser.error("--port must be an unreserved port from 1024 to 65535, distinct from upstream")
if not args.model.strip() or args.context < 256:
    parser.error("provide a model ID and a tested context limit of at least 256")
binary = None if args.download else shutil.which(args.binary or "soulsteads-router")
if args.binary and not binary:
    parser.error("--binary is not executable; no download attempted")
if not binary:
    if platform.system() != "Linux" or platform.machine() not in ("x86_64", "AMD64"):
        parser.error("automatic download is Linux x86-64 only; install a binary and pass --binary")
    try:
        libc = os.confstr("CS_GNU_LIBC_VERSION")
    except (OSError, ValueError):
        libc = None
    glibc = re.fullmatch(r"glibc ([0-9]+)\.([0-9]+)(?:\.[0-9]+)?", libc or "")
    if not glibc or tuple(map(int, glibc.groups())) < (2, 34):
        parser.error("automatic download requires glibc 2.34 or newer; use a compatible binary and pass --binary")
state = args.state.absolute()
if state.exists() or state.is_symlink():
    parser.error("--state already exists; use a new directory or restart its existing policy directly")
# Router uses a pathname Unix socket at policy.yaml.policy.sock. Check the
# exact absolute path passed to the binary before downloading or writing keys.
# sun_path includes the terminating NUL: Linux 108 bytes, Darwin 104 bytes.
socket_path = state / "policy.yaml.policy.sock"
socket_limit = 103 if platform.system() == "Darwin" else 107
if len(os.fsencode(socket_path)) > socket_limit:
    parser.error("Router control socket path is too long; choose a shorter private --state directory (path limit includes policy.yaml.policy.sock)")
try:
    with socket.socket() as reservation:
        reservation.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        reservation.bind(("127.0.0.1", args.port))
except OSError:
    parser.error("Router port is unavailable; choose a free --port")
os.umask(0o077)
# Stage and verify the archive before creating configuration or credentials.
release = "https://github.com/soulsteads/soulsteads-model-router/releases/download/v0.4.0/soulsteads-model-router-linux-x86_64.tar.gz"
digest = "4ae3759de6bf6fbe5d66047978ea5d9508adbf86e270042d8dc62b013d2aef4c"
with tempfile.TemporaryDirectory(prefix="router-download-", dir=state.parent) as temporary:
    extracted = None
    if not binary:
        archive = Path(temporary) / "release.tar.gz"
        checksum = hashlib.sha256()
        received = 0
        deadline = time.monotonic() + 90
        with urllib.request.urlopen(release, timeout=15) as response, archive.open("xb") as output:
            while chunk := response.read(65536):
                received += len(chunk)
                if received > 16 * 1024 * 1024 or time.monotonic() > deadline:
                    raise SystemExit("Router release download exceeded its time or size limit.")
                checksum.update(chunk)
                output.write(chunk)
        if checksum.hexdigest() != digest:
            raise SystemExit("Router release SHA-256 did not match; nothing was installed.")
        with tarfile.open(archive, "r:gz") as bundle:
            member = bundle.getmember("soulsteads-model-router-linux-x86_64/soulsteads-router")
            if not member.isfile() or not 0 < member.size <= 64 * 1024 * 1024:
                raise SystemExit("Router archive did not contain the expected regular executable.")
            extracted = Path(temporary) / "router"
            with bundle.extractfile(member) as source, extracted.open("xb") as output:
                shutil.copyfileobj(source, output)
    state.mkdir(mode=0o700)
    if extracted is not None:
        binary = str(state / "soulsteads-router")
        with extracted.open("rb") as source, open(binary, "xb") as output:
            shutil.copyfileobj(source, output)
        os.chmod(binary, 0o700)
        print("Verified and extracted Model Router v0.4.0 into the private state directory.", flush=True)
key = secrets.token_urlsafe(32)
key_path = state / "client.key"
policy = state / "policy.yaml"
with key_path.open("x") as output:
    output.write(key + "\n")
config = {
    "listener_mode": "loopback", "bind": "127.0.0.1", "port": args.port,
    "refresh_seconds": 30, "affinity_lease_seconds": 60,
    "credentials": [{"name": "quickstart-client", "key_file": str(key_path),
                     "aliases": ["local-chat"], "class": "interactive", "operator": False}],
    "routes": [{"name": "local-a", "kind": "local", "base_url": args.upstream.rstrip("/"),
                "model": args.model, "safe_concurrency": 1, "context_limit": args.context,
                "adapter_version": "quickstart-local", "capabilities": ["text"],
                "streaming": False, "enabled": True}],
    "aliases": {"local-chat": {"context_limit": args.context, "capabilities": ["text"],
                              "streaming": False, "routes": [{"route": "local-a", "priority": 10}]}},
}
with policy.open("x") as output:
    json.dump(config, output)
binary = str(Path(binary).resolve())
subprocess.run([binary, "--check-config", str(policy)], cwd=state, check=True, timeout=15)
base = f"http://127.0.0.1:{args.port}/v1"
body = json.dumps({"model": "local-chat", "messages": [
    {"role": "user", "content": "Reply with one short greeting."}], "max_tokens": 1,
}).encode()
rejections = deque(maxlen=32)
log_changed = Condition()

def forward_logs(output):
    with output:
        for line in output:
            try:
                record = json.loads(line)
            except ValueError:
                record = None
            if isinstance(record, dict):
                fields = record.get("fields", {})
                span = record.get("span", {})
                if (isinstance(fields, dict) and isinstance(span, dict)
                        and fields.get("message") == "request rejected or failed"
                        and fields.get("status") == 401):
                    with log_changed:
                        rejections.append(span.get("request_id"))
                        log_changed.notify_all()
            sys.stdout.write(line)
            sys.stdout.flush()

def verified_completion(connection, deadline):
    # A port check cannot authenticate the peer. Correlate a no-key request
    # with this child's private log pipe, then reuse the same TCP connection.
    established = connection.sock
    connection.auto_open = False  # Never reconnect with the key in flight.
    connection.request("GET", "/v1/models")
    with connection.getresponse() as response:
        request_id = response.getheader("X-Request-ID", "")
        if response.status != 401 or not re.fullmatch(r"[0-9a-f]{32}", request_id):
            raise SystemExit("Could not verify that the launched Router owns the connection.")
        if len(response.read(4097)) > 4096:
            raise SystemExit("Router readiness reply exceeded its size limit.")
    with log_changed:
        confirmed = log_changed.wait_for(lambda: request_id in rejections,
                                         timeout=max(0, min(2, deadline - time.monotonic())))
    if (not confirmed or connection.sock is not established
            or child.poll() is not None or time.monotonic() >= deadline):
        raise SystemExit("Could not verify that the launched Router owns the connection.")
    connection.request("POST", "/v1/chat/completions", body, {
        "Authorization": "Bearer " + key, "Content-Type": "application/json",
    })
    with connection.getresponse() as response:
        if response.status == 503:
            return None
        if response.status != 200:
            raise SystemExit(f"Router completion returned HTTP {response.status}.")
        raw = response.read(65537)
        if len(raw) > 65536:
            raise SystemExit("Router completion reply exceeded its size limit.")
        payload = json.loads(raw)
        if not isinstance(payload, dict):
            raise ValueError("Expected a completion object")
        return payload

# Require request-ID evidence even if the installed binary's default filter
# or the caller's ambient logging filter would suppress it.
child = subprocess.Popen([binary, str(policy)], cwd=state, stdout=subprocess.PIPE,
                         stderr=subprocess.STDOUT, text=True, encoding="utf-8", errors="replace",
                         env={**os.environ, "RUST_LOG": "soulsteads_router=info"})
log_reader = Thread(target=forward_logs, args=(child.stdout,), daemon=True)
verified = False
try:
    log_reader.start()
    deadline = time.monotonic() + 90
    while True:
        if child.poll() is not None:
            raise SystemExit("Router stopped before verification; see the preceding logs.")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise SystemExit("No eligible route after 90 seconds; check the upstream model ID and logs.")
        with closing(HTTPConnection("127.0.0.1", args.port, timeout=min(10, remaining))) as connection:
            try:
                connection.connect()
            except ConnectionRefusedError:
                time.sleep(min(0.2, remaining))
                continue
            try:
                payload = verified_completion(connection, deadline)
            except (HTTPException, OSError, ValueError):
                raise SystemExit("Router verification could not complete on the checked connection.") from None
            if payload is not None:
                try:
                    content = payload["choices"][0]["message"]["content"]
                    model = payload["model"]
                except (IndexError, KeyError, TypeError):
                    raise SystemExit("Router returned no usable text on the local-chat alias.") from None
                if model != "local-chat" or not isinstance(content, str) or not content.strip():
                    raise SystemExit("Router returned no usable text on the local-chat alias.")
                break
        time.sleep(min(1, max(0, deadline - time.monotonic())))
    print(f"Verified one completion on local-chat at {base}.", flush=True)
    verified = True
    print(f"Private client key file: {key_path}", flush=True)
    print(f"Restart with executable {binary} and policy {policy}.", flush=True)
    if not args.check:
        print("Press Ctrl-C to stop the foreground router.", flush=True)
        raise SystemExit(child.wait())
except KeyboardInterrupt:
    if not verified:
        raise SystemExit(130) from None
finally:
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
    if log_reader.ident is not None:
        log_reader.join(timeout=2)
PY
}

main "$@"
