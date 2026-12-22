"""Exercise durable setup, owner registration, and unchanged inference auth."""

import contextlib
import http.client
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

ORIGIN = "http://127.0.0.1:4012"
FORM = "/dashboard/first-endpoint"


def request(port, path, method="GET", data=None, headers=None):
    headers = dict(headers or {})
    body = json.dumps(data) if data is not None else None
    if body is not None:
        headers["Content-Type"] = "application/json"
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as conn:
        conn.request(method, path, body, headers)
        result = conn.getresponse()
        return result.status, result.headers, result.read()


def manage(path, payload, cookie=None):
    headers = {"Origin": ORIGIN}
    if cookie:
        headers["Cookie"] = cookie
    for _ in range(25):
        response = request(4012, path, "POST", payload, headers)
        if response[0] != 429:
            return response
        time.sleep(0.1)
    raise AssertionError("unexpected login rate limit")


@contextlib.contextmanager
def start(binary, directory):
    env = dict(os.environ)
    env.pop("SOULSTEADS_ROUTER_DASHBOARD_AUTH", None)
    with subprocess.Popen(
        [binary, "setup", "start", str(directory)], env=env, stderr=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
    ) as child:
        try:
            for _ in range(100):
                if child.poll() is not None:
                    raise AssertionError(child.stderr.read().decode())
                try:
                    if request(4012, "/dashboard")[0] == 200:
                        break
                except (ConnectionRefusedError, ConnectionResetError):
                    pass
                time.sleep(0.05)
            else:
                raise AssertionError("Router did not start")
            yield
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGINT)
                try:
                    child.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)


def catalog(key):
    status, _, data = request(4011, "/v1/models", headers={"Authorization": f"Bearer {key}"})
    assert status == 200
    return [item["id"] for item in json.loads(data)["data"]]


def run(binary, parent):
    state = parent / "browser-router"
    endpoint = {"alias": "local-chat", "base_url": "http://127.0.0.1:19800/v1",
                "model": "configured-model", "context_limit": 8192}
    account = {"username": "router-owner", "password": "test-only router owner password"}
    cli = lambda *args: subprocess.run([binary, "setup", *map(str, args)], check=True,
                                       capture_output=True, timeout=10)
    cli("init", state)
    initial_policy = (state / "policy.json").read_bytes()
    key_file = state / "client.key"
    key = key_file.read_text().strip()
    assert key_file.stat().st_mode & 0o777 == 0o600
    assert state.stat().st_mode & 0o777 == 0o700
    registration = state / "first-endpoint.json"
    with start(binary, state):
        assert catalog(key) == []
        assert request(4011, "/v1/models")[0] == 401
        assert request(4011, FORM, "POST", endpoint)[0] == 404
        assert manage(FORM, endpoint)[0] == 401
        assert not registration.exists()
        code = (state / "dashboard" / "setup-code").read_text().strip()
        status, headers, _ = manage("/dashboard/setup", account | {"code": code})
        assert status == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]
        h = {"Cookie": cookie}
        assert b"data-first-endpoint" in request(4012, "/dashboard", headers=h)[2]
        assert json.loads(request(4012, FORM, headers=h)[2]) == {"saved": False, "active": False}
        assert request(4012, FORM, "POST", endpoint, h | {"Origin": "https://other.invalid"})[0] == 403
        assert request(4012, FORM, "POST", endpoint, {
            "Origin": ORIGIN, "Authorization": f"Bearer {key}",
        })[0] == 401
        assert manage(FORM, endpoint | {"base_url": "http://outside.example:8080/v1"}, cookie)[0] == 400
        assert not registration.exists()
        result, _, reply = manage(FORM, endpoint, cookie)
        assert result == 201 and json.loads(reply)["restart_required"] is True
        assert manage(FORM, endpoint | {"alias": "different"}, cookie)[0] == 409
        assert catalog(key) == []
        assert registration.stat().st_mode & 0o777 == 0o600
    assert (state / "policy.json").read_bytes() == initial_policy
    with start(binary, state):
        assert not (state / "dashboard" / "setup-code").exists()
        assert key_file.read_text().strip() == key
        assert catalog(key) == ["local-chat"]
        status, headers, _ = manage("/dashboard/login", account)
        assert status == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]
        assert json.loads(request(4012, FORM, headers={"Cookie": cookie})[2]) == {
            "saved": True, "active": True,
        }

    state = parent / "cli-router"
    cli("init", state)
    cli("add-endpoint", state, "cli-chat", endpoint["base_url"], endpoint["model"], 8192)
    with start(binary, state):
        assert catalog((state / "client.key").read_text().strip()) == ["cli-chat"]
    print("PASS: zero-endpoint startup, owner-only registration, real restart, and CLI registration")


if __name__ == "__main__":
    binary = str(Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/soulsteads-router").resolve())
    with tempfile.TemporaryDirectory(prefix="router-first-endpoint-") as directory:
        run(binary, Path(directory))
