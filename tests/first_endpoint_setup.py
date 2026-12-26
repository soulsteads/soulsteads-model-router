"""Exercise durable setup, owner registration, and unchanged inference auth."""

import argparse
import contextlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
from threading import Thread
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
def start(binary, directory, *, onboarding=True):
    env = dict(os.environ)
    env.pop("SOULSTEADS_ROUTER_DASHBOARD_AUTH", None)
    env.update(SOULSTEADS_ROUTER_DASHBOARD_PORT="4012",
               SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR=str(directory / "dashboard"),
               SOULSTEADS_ROUTER_FIRST_ENDPOINT="1" if onboarding else "0")
    with subprocess.Popen(
        [binary, "./config.yaml"], cwd=directory, env=env, stderr=subprocess.PIPE,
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


def discovery_readiness(cookie):
    attempted = []
    with fixture_backend(health_status=503, on_post=attempted.append) as unready:
        code, _, body = manage(FORM + "/discover", {
            "base_url": f"http://127.0.0.1:{unready}/v1", "model": MODEL, "probe": True,
        }, cookie)
        assert code == 200
        result = json.loads(body)
        assert (result, attempted) == ({"healthy": False, "live": False, "models": [],
                                        "capabilities": None}, [])
    with fixture_backend(advertise=False) as empty:
        code, _, body = manage(FORM + "/discover", {
            "base_url": f"http://127.0.0.1:{empty}/v1",
        }, cookie)
        assert code == 200
        assert json.loads(body) == {"healthy": True, "live": False, "models": [],
                                    "capabilities": None}


def local_save_rechecks_live_model(cookie, config, endpoint):
    health, model = 200, MODEL
    calls = []

    class Backend(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def do_GET(self):
            calls.append(self.path)
            if self.path == "/health":
                self.send_response(health)
                self.end_headers()
            elif self.path == "/v1/models":
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps({"data": [{"id": model}]}).encode())
            else:
                self.send_error(404)

        def do_POST(self):
            calls.append(self.path)
            self.send_error(500)

    outcomes = {}
    with ThreadingHTTPServer(("127.0.0.1", 0), Backend) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/v1"
            for drift, status, advertised in [
                ("unready", 503, MODEL), ("stale-model", 200, MODEL + "-replacement"),
            ]:
                health, model = 200, MODEL
                code, _, body = manage(FORM + "/discover", {"base_url": url}, cookie)
                assert code == 200 and json.loads(body) == {
                    "healthy": True, "live": True, "capabilities": None,
                    "models": [{"id": MODEL, "context_limit": None}],
                }
                health, model = status, advertised
                calls.clear()
                before = config.read_bytes()
                code, _, _ = manage(FORM, endpoint | {"alias": drift, "base_url": url}, cookie)
                outcomes[drift] = (code, config.read_bytes() == before, calls[:])
        finally:
            server.shutdown()
            worker.join(timeout=5)
    assert outcomes == {
        "unready": (400, True, ["/health"]),
        "stale-model": (400, True, ["/health", "/v1/models"]),
    }, outcomes


def run(binary, parent, port):
    state = parent / "browser-router"
    endpoint = {"alias": "local-chat", "base_url": f"http://127.0.0.1:{port}/v1",
                "model": MODEL, "context_limit": 8192}
    account = {"username": "router-owner", "password": "test-only router owner password"}
    cli = lambda *args: subprocess.run([binary, "setup", *map(str, args)], check=True,
                                       capture_output=True, timeout=10)
    long_state = parent / ("nested-" + "x" * 110)
    refusal = subprocess.run([binary, "setup", "init", str(long_state)],
                             capture_output=True, text=True, timeout=10)
    assert refusal.returncode != 0 and "control socket path is too long" in refusal.stderr
    assert not long_state.exists(), "setup must reject a long path before creating credentials"
    cli("init", state)
    config = state / "config.yaml"
    assert config.is_file(), "setup init must generate the normal config.yaml"
    initial_policy = config.read_bytes()
    key_file = state / "client.key"
    key = key_file.read_text().strip()
    assert key_file.stat().st_mode & 0o777 == 0o600
    assert state.stat().st_mode & 0o777 == 0o700
    def check(command):
        return subprocess.run([binary, command, "./config.yaml"], cwd=state,
                              capture_output=True, timeout=10)

    assert check("--check-config").returncode == 0
    # A manually prepared policy must get the same diagnostic before startup.
    long_config = state / ("policy-" + "x" * 110 + ".yaml")
    long_config.write_bytes(initial_policy)
    for command in (["--check-config"], []):
        refusal = subprocess.run([binary, *command, str(long_config)],
                                 capture_output=True, text=True, timeout=10)
        assert refusal.returncode != 0 and "control socket path is too long" in refusal.stderr
        assert "policy activated" not in refusal.stdout
    assert long_config.read_bytes() == initial_policy
    with start(binary, state, onboarding=False):
        assert manage(FORM, endpoint)[0] == 404
    with start(binary, state):
        assert catalog(key) == []
        assert request(4011, "/v1/models")[0] == 401
        assert request(4011, FORM, "POST", endpoint)[0] == 404
        assert manage(FORM, endpoint)[0] == 401
        code = (state / "dashboard" / "setup-code").read_text().strip()
        status, headers, _ = manage("/dashboard/setup", account | {"code": code})
        assert status == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]
        discovery_readiness(cookie)
        h = {"Cookie": cookie}
        assert b"data-first-endpoint" in request(4012, "/dashboard", headers=h)[2]
        assert json.loads(request(4012, FORM, headers=h)[2]) == {"can_save": True, "endpoints": [], "pending_restart": False}
        assert request(4012, FORM, "POST", endpoint, h | {"Origin": "https://other.invalid"})[0] == 403
        assert request(4012, FORM, "POST", endpoint, {
            "Origin": ORIGIN, "Authorization": f"Bearer {key}",
        })[0] == 401
        assert manage(FORM, endpoint | {"base_url": "http://outside.example:8080/v1"}, cookie)[0] == 400
        assert config.read_bytes() == initial_policy
        edited = initial_policy + b"\n# operator edit\n"
        config.write_bytes(edited)
        assert manage(FORM, endpoint, cookie)[0] == 409
        assert config.read_bytes() == edited
        config.write_bytes(initial_policy)
        assert manage(FORM, endpoint | {"alias": "x" * 59}, cookie)[0] == 400
        assert config.read_bytes() == initial_policy
        assert manage(FORM, endpoint, cookie)[0] == 201
        saved = config.read_bytes()
        assert saved != initial_policy and config.stat().st_mode & 0o777 == 0o600
        assert check("--check-config").returncode == 0
        assert check("reload").returncode != 0, "route and credential changes still require restart"
        assert json.loads(request(4012, FORM, headers={"Cookie": cookie})[2])["pending_restart"] is True
        assert manage(FORM, endpoint, cookie)[0] == 409, "duplicate alias"
        assert config.read_bytes() == saved
        longest_alias = "x" * 58
        assert manage(FORM, endpoint | {"alias": longest_alias}, cookie)[0] == 201
        assert check("--check-config").returncode == 0
        owner = {"Cookie": cookie, "Origin": ORIGIN}
        assert request(4012, FORM, "DELETE", {"alias": longest_alias}, owner)[0] == 204
        assert config.read_bytes() == saved, "removal restores the previous managed config"
        local_save_rechecks_live_model(cookie, config, endpoint)
        assert catalog(key) == []
    assert not (state / "endpoints.json").exists()
    with start(binary, state):
        assert not (state / "dashboard" / "setup-code").exists()
        assert key_file.read_text().strip() == key
        assert catalog(key) == [endpoint["alias"]]
        for _ in range(50):
            status, _, body = request(4011, "/v1/chat/completions", "POST",
                {"model": endpoint["alias"], "max_tokens": 1, "messages":[{"role":"user","content":"Hi"}]},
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
        assert b"data-first-endpoint" in request(4012, "/dashboard", headers={"Cookie": cookie})[2]
        setup = json.loads(request(4012, FORM, headers={"Cookie": cookie})[2])
        assert setup["pending_restart"] is False
        assert [item["alias"] for item in setup["endpoints"]] == [endpoint["alias"]]
        assert manage(FORM, endpoint, cookie)[0] == 409
        assert request(4012, FORM, "DELETE", {"alias": endpoint["alias"]}, {"Cookie": cookie, "Origin": ORIGIN})[0] == 204
        setup = json.loads(request(4012, FORM, headers={"Cookie": cookie})[2])
        assert setup["pending_restart"] is True and setup["endpoints"] == []
        assert catalog(key) == [endpoint["alias"]], "removal is not active until restart"
    with start(binary, state):
        assert catalog(key) == []

    state = parent / "soulsteads-router"
    cli("init", state)
    config = state / "config.yaml"
    before = config.read_bytes()
    with contextlib.ExitStack() as stack:
        # Reserve a loopback port without listening: the CLI must work offline.
        offline = stack.enter_context(socket.socket())
        offline.bind(("127.0.0.1", 0))
        args = [binary, "setup", "add-endpoint", str(state), "cli-chat",
                f"http://127.0.0.1:{offline.getsockname()[1]}/v1", endpoint["model"], "8192"]
        original = parent / "original.yaml"
        config.rename(original)
        for link in (config.symlink_to, lambda p: os.link(p, config)):
            link(original)
            assert subprocess.run(args, capture_output=True, timeout=10).returncode != 0
            assert original.read_bytes() == before
            config.unlink()
        original.rename(config)
        writers = [stack.enter_context(subprocess.Popen(args, stdout=subprocess.DEVNULL,
                                                        stderr=subprocess.DEVNULL)) for _ in range(2)]
        try:
            assert sorted(p.wait(timeout=10) == 0 for p in writers) == [False, True]
        finally:
            for writer in writers:
                if writer.poll() is None:
                    writer.kill()
                    writer.wait(timeout=5)
    preview = subprocess.run([binary, "service", "install", "--user", "--dry-run"],
                             env=dict(os.environ, XDG_CONFIG_HOME=str(parent)),
                             capture_output=True, text=True, timeout=10, check=True).stdout
    assert str(state / "config.yaml") in preview and "setup start" not in preview
    with start(binary, state):
        assert catalog((state / "client.key").read_text().strip()) == ["cli-chat"]
    print("PASS: owner-only save, readiness and model rechecks, unchanged refused writes, restart, and offline CLI")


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
        assert catalog(key) == [endpoint["alias"]]
        for _ in range(50):
            status, headers, _ = request(4011, "/v1/chat/completions", "POST",
                {"model": endpoint["alias"], "max_tokens": 1, "messages": [{"role": "user", "content": "Hi"}]},
                {"Authorization": f"Bearer {key}"})
            if status == 200:
                break
            assert status in (429, 503), status
            time.sleep(0.1)
        else:
            raise AssertionError("browser fixture never served a chat request")
        browser("active", account | {"endpoint": endpoint, "request_id": headers["x-request-id"]})
    print("PASS: Chromium saved an endpoint, showed restart required, and showed it active after restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", nargs="?", default="target/debug/soulsteads-router")
    parser.add_argument("--browser", action="store_true", help="also run the first-run Chromium form")
    args = parser.parse_args()
    binary = str(Path(args.binary).resolve())
    with (
        # Router setup needs a short canonical path for its Unix sockets.
        tempfile.TemporaryDirectory(prefix="rfe-", dir="/tmp") as directory,
        fixture_backend(complete_chat=True) as first,
    ):
        parent = Path(directory).resolve()
        run(binary, parent, first)
        if args.browser:
            run_browser(binary, parent, first)
