"""Check default request logging on a packaged Router with a loopback provider."""

import argparse
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
import time


MODEL = "fixture-model"
CALLER_ID = "fixture-caller-id"


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, value):
        payload = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_GET(self):
        self.respond({"data": [{"id": MODEL}]})

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.respond({
            "model": MODEL,
            "choices": [{"message": {"role": "assistant", "content": "fixture OK"}, "finish_reason": "stop"}],
        })


def request(port, key=None):
    headers = {"Content-Type": "application/json", "X-Request-ID": CALLER_ID}
    if key is not None:
        headers["Authorization"] = f"Bearer {key}"
    client = HTTPConnection("127.0.0.1", port, timeout=1)
    try:
        client.request("POST", "/v1/chat/completions", json.dumps({
            "model": "fixture",
            "messages": [{"role": "user", "content": "fixture prompt"}],
            "max_tokens": 10,
        }), headers)
        response = client.getresponse()
        return response.status, response.getheader("X-Request-ID"), response.read()
    finally:
        client.close()


def wait_for_route(router, port, key, log):
    for _ in range(100):
        if router.poll() is not None:
            raise AssertionError(f"Router exited on startup: {log.read_text()}")
        try:
            status, request_id, body = request(port, key)
            if status == 200:
                assert json.loads(body)["choices"][0]["message"]["content"] == "fixture OK"
                return request_id
        except OSError:
            pass
        time.sleep(0.05)
    raise AssertionError(f"Loopback route did not become ready: {log.read_text()}")


def check_events(log, accepted_id, rejected_id):
    expected = {
        (accepted_id, "request response headers"),
        (accepted_id, "request body completed"),
        (rejected_id, "request rejected or failed"),
    }
    for _ in range(50):
        events = set()
        for line in log.read_text().splitlines():
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue  # The async log writer may be appending this line.
            events.add((event.get("span", {}).get("request_id"), event.get("fields", {}).get("message")))
        if expected <= events:
            assert not any(request_id == CALLER_ID for request_id, _ in events)
            return
        time.sleep(0.05)
    raise AssertionError(f"Missing correlation events with RUST_LOG unset: {expected - events}")


def verify(binary):
    with TemporaryDirectory(prefix="router-release-logging-") as directory, \
            ThreadingHTTPServer(("127.0.0.1", 0), Provider) as upstream:
        root = Path(directory)
        worker = Thread(target=upstream.serve_forever, daemon=True)
        worker.start()
        try:
            with socket.socket() as reservation:
                reservation.bind(("127.0.0.1", 0))
                port = reservation.getsockname()[1]
            key = secrets.token_hex(32)
            key_file = root / "fixture.key"
            key_file.touch(mode=0o600)
            key_file.write_text(key)
            policy = root / "policy.json"
            policy.write_text(json.dumps({
                "bind": "127.0.0.1", "listener_mode": "loopback", "port": port,
                "credentials": [{"name": "fixture", "key_file": str(key_file), "aliases": ["fixture"],
                                 "class": "interactive", "burst": 20}],
                "routes": [{"name": "fixture", "kind": "local", "model": MODEL, "enabled": True,
                            "base_url": f"http://127.0.0.1:{upstream.server_port}/v1",
                            "safe_concurrency": 1, "context_limit": 2000, "adapter_version": "fixture",
                            "capabilities": ["text"], "timeout_seconds": 1}],
                "aliases": {"fixture": {"context_limit": 2000, "capabilities": ["text"],
                                        "routes": [{"route": "fixture", "priority": 1}]}},
            }))
            # Isolate real user settings and exercise the shipped default filter.
            env = {"HOME": str(root), "PATH": os.environ.get("PATH", os.defpath)}
            log = root / "router.log"
            with log.open("wb") as output:
                # The policy control socket is derived from this argument. Use
                # an explicit relative parent to fit Unix socket path limits
                # even when the host's private temporary directory is long.
                router = subprocess.Popen([binary, f"./{policy.name}"], cwd=root, env=env,
                                          stdout=output, stderr=output)
                try:
                    accepted_id = wait_for_route(router, port, key, log)
                    status, rejected_id, _ = request(port)
                    assert status == 401, f"Expected HTTP 401 without a scoped key, got {status}"
                    for request_id in (accepted_id, rejected_id):
                        assert re.fullmatch("[0-9a-f]{32}", request_id or ""), request_id
                    assert accepted_id != rejected_id
                    check_events(log, accepted_id, rejected_id)
                finally:
                    router.terminate()
                    try:
                        router.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        router.kill()
                        router.wait()
        finally:
            upstream.shutdown()
            worker.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=lambda value: str(Path(value).resolve()))
    args = parser.parse_args()
    verify(args.binary)
    print("PASS: default JSON logs correlate successful and rejected requests with their response IDs")
