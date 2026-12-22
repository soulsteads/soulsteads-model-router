"""Exercise durable setup, owner registration, and unchanged inference auth."""

import argparse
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
from dashboard_http import MODEL, fixture_backend

ORIGIN = "http://127.0.0.1:4012"
FORM = "/dashboard/setup/endpoints"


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


def run(binary, parent, ports):
    state = parent / "browser-router"
    endpoint = {"alias": "local-chat", "base_url": f"http://127.0.0.1:{ports[0]}/v1",
                "model": MODEL, "context_limit": 8192}
    second = endpoint | {"alias": "second-chat", "base_url": f"http://127.0.0.1:{ports[1]}/v1"}
    draft = {"expected_revision": 0, "endpoint": endpoint}
    account = {"username": "router-owner", "password": "test-only router owner password"}
    cli = lambda *args: subprocess.run([binary, "setup", *map(str, args)], check=True,
                                       capture_output=True, timeout=10)
    cli("init", state)
    initial_policy = (state / "policy.json").read_bytes()
    key_file = state / "client.key"
    key = key_file.read_text().strip()
    assert key_file.stat().st_mode & 0o777 == 0o600
    assert state.stat().st_mode & 0o777 == 0o700
    registration = state / "endpoints.json"
    with start(binary, state):
        reload = subprocess.run([binary, "reload", str(state / "policy.json")],
                                capture_output=True, timeout=10)
        assert reload.returncode != 0, "managed setup must reject generic policy reload"
        assert catalog(key) == []
        assert request(4011, "/v1/models")[0] == 401
        assert request(4011, FORM, "POST", draft)[0] == 404
        assert manage(FORM, draft)[0] == 401
        assert not registration.exists()
        code = (state / "dashboard" / "setup-code").read_text().strip()
        status, headers, _ = manage("/dashboard/setup", account | {"code": code})
        assert status == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]
        h = {"Cookie": cookie}
        assert b"data-first-endpoint" in request(4012, "/dashboard", headers=h)[2]
        assert json.loads(request(4012, FORM, headers=h)[2]) == {"revision": 0, "saved_count": 0, "active_count": 0}
        assert request(4012, FORM, "POST", draft, h | {"Origin": "https://other.invalid"})[0] == 403
        assert request(4012, FORM, "POST", draft, {
            "Origin": ORIGIN, "Authorization": f"Bearer {key}",
        })[0] == 401
        assert manage(FORM, draft | {"endpoint": endpoint | {"base_url": "http://outside.example:8080/v1"}}, cookie)[0] == 400
        assert not registration.exists()
        result, _, reply = manage(FORM, draft, cookie)
        assert result == 201 and json.loads(reply) == {"revision": 1, "restart_required": True}
        saved = registration.read_bytes()
        assert manage(FORM, {"expected_revision": 0, "endpoint": second}, cookie)[0] == 409
        assert registration.read_bytes() == saved
        assert manage(FORM, {"expected_revision": 1, "endpoint": endpoint}, cookie)[0] == 409
        assert registration.read_bytes() == saved
        assert manage(FORM, {"expected_revision": 1, "endpoint": second}, cookie)[0] == 201
        assert catalog(key) == []
        assert registration.stat().st_mode & 0o777 == 0o600
    assert (state / "policy.json").read_bytes() == initial_policy
    with start(binary, state):
        assert not (state / "dashboard" / "setup-code").exists()
        assert key_file.read_text().strip() == key
        assert catalog(key) == ["local-chat", "second-chat"]
        for alias in ("local-chat", "second-chat"):
            for _ in range(50):
                status, _, body = request(4011, "/v1/chat/completions", "POST",
                    {"model": alias, "max_tokens": 1, "messages":[{"role":"user","content":"Hi"}]},
                    {"Authorization": f"Bearer {key}"})
                if status == 200:
                    break
                assert status in (429, 503), (status, body)
                time.sleep(0.1)
            else:
                raise AssertionError("registered route never became ready")
            assert json.loads(body)["choices"][0]["message"]["content"] == "ok"
        status, headers, _ = manage("/dashboard/login", account)
        assert status == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]
        assert json.loads(request(4012, FORM, headers={"Cookie": cookie})[2]) == {
            "revision": 2, "saved_count": 2, "active_count": 2,
        }

    state = parent / "cli-router"
    cli("init", state)
    cli("add-endpoint", state, "cli-chat", endpoint["base_url"], endpoint["model"], 8192)
    cli("add-endpoint", state, "cli-second", second["base_url"], second["model"], 8192)
    with start(binary, state):
        assert catalog((state / "client.key").read_text().strip()) == ["cli-chat", "cli-second"]
    print("PASS: zero-endpoint startup, owner-only registration, real restart, and CLI registration")


def run_browser(binary, parent, port):
    state = parent / "chromium-router"
    subprocess.run([binary, "setup", "init", str(state)], check=True, capture_output=True, timeout=10)
    browser_tmp = parent / "t"
    browser_tmp.mkdir(mode=0o700)
    env = dict(os.environ, TMPDIR="/proc/self/cwd/t" if sys.platform == "linux" else str(browser_tmp))
    if module := env.get("SOULSTEADS_PLAYWRIGHT_MODULE"):
        env["SOULSTEADS_PLAYWRIGHT_MODULE"] = str(Path(module).resolve())
    driver = Path(__file__).resolve().with_name("first_endpoint_browser.mjs")
    endpoint = {"alias": "browser-chat", "base_url": f"http://127.0.0.1:{port}/v1",
                "model": MODEL, "context_limit": 8192}
    account = {"username": "fixture-owner", "password": "fixture-only-browser-passphrase"}

    def browser(phase, payload):
        subprocess.run(["node", str(driver), ORIGIN, phase], input=json.dumps(payload),
                       text=True, env=env, cwd=parent, check=True, timeout=40)

    key = (state / "client.key").read_text().strip()
    with start(binary, state):
        code = (state / "dashboard" / "setup-code").read_text().strip()
        browser("save", account | {"code": code, "endpoint": endpoint})
        assert catalog(key) == []
    with start(binary, state):
        browser("active", account)
        assert catalog(key) == [endpoint["alias"]]
    print("PASS: Chromium saved an endpoint, showed restart required, and showed it active after restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", default="target/debug/soulsteads-router")
    parser.add_argument("--browser", action="store_true", help="also run the first-run Chromium form")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve())
    with (
        tempfile.TemporaryDirectory(prefix="router-first-endpoint-") as directory,
        fixture_backend(complete_chat=True) as first,
        fixture_backend(complete_chat=True) as second,
    ):
        run(binary, Path(directory), (first, second))
        if args.browser:
            run_browser(binary, Path(directory), first)
