#!/usr/bin/env bash
# Prepare and run a same-host, text-only Model Router.
set +x
set -euo pipefail
exec python3 - "$@" <<'PY'
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import time
import urllib.error
import urllib.request

parser = argparse.ArgumentParser(description="Start a new loopback-only Model Router and verify one one-token completion.")
parser.add_argument("--upstream", required=True, help="existing http://127.0.0.1:PORT/v1 model server")
parser.add_argument("--model", required=True, help="exact upstream model ID")
parser.add_argument("--context", required=True, type=int, help="tested context limit of that model")
parser.add_argument("--state", required=True, type=Path, help="new private directory; parent must exist")
parser.add_argument("--port", default=4011, type=int)
parser.add_argument("--binary", default="soulsteads-router")
parser.add_argument("--check", action="store_true", help="stop after the first successful completion")
args = parser.parse_args()

address = re.fullmatch(r"http://127\.0\.0\.1:([0-9]{1,5})/v1/?", args.upstream)
if not address or not 1 <= int(address[1]) <= 65535:
    parser.error("--upstream must be http://127.0.0.1:PORT/v1")
if args.port in (4001, int(address[1])) or not 1024 <= args.port <= 65535:
    parser.error("--port must be an unreserved port from 1024 to 65535, distinct from upstream")
if not args.model.strip() or args.context < 256:
    parser.error("provide a model ID and a tested context limit of at least 256")
binary = shutil.which(args.binary)
if not binary:
    parser.error("install the official Model Router release binary or pass --binary")
state = args.state.absolute()
if state.exists() or state.is_symlink():
    parser.error("--state already exists; use a new directory or restart its existing policy directly")

class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *unused, **kwargs):
        return None

opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
os.umask(0o077)
state.mkdir(mode=0o700)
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
request = urllib.request.Request(base + "/chat/completions", data=body, headers={
    "Authorization": "Bearer " + key, "Content-Type": "application/json",
})
child = subprocess.Popen([binary, str(policy)], cwd=state)
try:
    deadline = time.monotonic() + 90
    while True:
        if child.poll() is not None:
            raise SystemExit("Router stopped before verification; see the preceding logs.")
        try:
            with opener.open(request, timeout=10) as response:
                payload = json.load(response)
            content = payload["choices"][0]["message"].get("content")
            if payload.get("model") != "local-chat" or not isinstance(content, str) or not content.strip():
                raise SystemExit("Router returned no usable text on the local-chat alias.")
            break
        except urllib.error.HTTPError as error:
            if error.code != 503:
                raise SystemExit(f"Router completion returned HTTP {error.code}.") from None
        except urllib.error.URLError as error:
            if not isinstance(error.reason, ConnectionRefusedError):
                raise SystemExit(f"Router completion could not connect: {error.reason}") from None
        if time.monotonic() >= deadline:
            raise SystemExit("No eligible route after 90 seconds; check the upstream model ID and logs.")
        time.sleep(1)
    print(f"Verified one completion on local-chat at {base}.", flush=True)
    print(f"Private client key file: {key_path}", flush=True)
    if not args.check:
        print("Press Ctrl-C to stop the foreground router.", flush=True)
        raise SystemExit(child.wait())
except KeyboardInterrupt:
    pass
finally:
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
PY
