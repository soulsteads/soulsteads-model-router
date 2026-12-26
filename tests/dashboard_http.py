"""Exercise the compiled router dashboard over an isolated loopback listener."""

from __future__ import annotations

import argparse
import hashlib
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
from pathlib import Path
from dashboard_onboarding import check_onboarding
import socket
import subprocess
import sys

from tempfile import TemporaryDirectory
from threading import Thread
import time
import urllib.error
import urllib.request


ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("SOULSTEADS_ROUTER_TEST_BINARY", ROOT / "target/debug/soulsteads-router")).resolve()
KEY = "dashboard-synthetic-operator-key-1234567890"
CLIENT_KEY = "dashboard-synthetic-client-key-1234567890"
MODEL = "qwen-fixture"


@contextmanager
def fixture_backend(*, complete_chat=False, on_chat=None, health_status=200,
                    advertise=True, on_post=None):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def reply(self, body, status=200):
            payload = json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self):
            if self.path == "/v1/models":
                self.reply({"data": [{"id": MODEL}] if advertise else []})
            elif self.path == "/health":
                self.reply({}, health_status)
            elif self.path == "/metrics":
                self.reply({}, 501)
            elif self.path == "/slots":
                self.reply([{"id": i, "is_processing": i == 0} for i in range(3)])
            else:
                self.reply({}, 404)

        def do_POST(self):
            if on_post is not None:
                on_post(self.path)
            length = int(self.headers.get("Content-Length", 0))
            if self.path != "/v1/chat/completions" or not 0 < length < 4096:
                self.reply({}, 400)
                return
            data = json.loads(self.rfile.read(length))
            if data.get("model") != MODEL or data.get("max_tokens") != 1:
                self.reply({}, 400)
                return
            if on_chat is not None:
                on_chat(data)
            if complete_chat:
                self.reply({"id": "chatcmpl-quickstart", "object": "chat.completion", "created": 1,
                            "model": MODEL, "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "ok"}}],
                            "usage": {"prompt_tokens": 8, "completion_tokens": 1, "total_tokens": 9}})
            else:
                self.reply({"model": MODEL, "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}}]})

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            worker.join(timeout=5)


def reserve_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def request(url: str, key: str | None = None) -> tuple[int, dict[str, str], bytes]:
    headers = {"Authorization": f"Bearer {key}"} if key else {}
    req = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=1) as response:
            return response.status, dict(response.headers.items()), response.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers.items()), error.read()


def wait_for_dashboard(
    url: str, process: subprocess.Popen[bytes]
) -> tuple[int, dict[str, str], bytes]:
    deadline = time.monotonic() + 10
    while True:
        try:
            return request(url)
        except urllib.error.URLError as error:
            if process.poll() is not None:
                diagnostics = process.stderr.read().decode() if process.stderr else ""
                raise AssertionError(f"router stopped before dashboard startup: {diagnostics}") from error
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.05)


def main(browser: bool) -> None:
    if not BINARY.is_file():
        raise SystemExit(f"missing compiled router binary: {BINARY}")
    port = reserve_port()
    with fixture_backend() as backend_port, TemporaryDirectory(prefix="router-dashboard-", dir=os.environ.get("TMPDIR")) as raw_dir:
        directory = Path(raw_dir).resolve()
        os.chmod(directory, 0o700)
        key_path = directory / "operator.key"
        key_path.write_text(KEY)
        key_path.chmod(0o600)
        client_path = directory / "client.key"
        client_path.write_text(CLIENT_KEY)
        client_path.chmod(0o600)
        policy = directory / "policy.yaml"
        policy.write_text(
            "\n".join(
                [
                    "bind: 127.0.0.1",
                    "listener_mode: loopback",
                    f"port: {port}",
                    "refresh_seconds: 3600",
                    "affinity_lease_seconds: 60",
                    "codex: {enabled: false, alias: fixture-cloud}",
                    "credentials:",
                    f"  - {{name: operator, key_file: {key_path}, aliases: [local-chat, smart-chat, smart-large, smart-small], class: test, operator: true}}",
                    f"  - {{name: fixture-client, key_file: {client_path}, aliases: [local-chat, smart-chat, smart-large], class: test}}",
                    "routes:",
                    "  - {name: local, kind: local, "
                    f"base_url: 'http://127.0.0.1:{backend_port}/v1', model: {MODEL}, "
                    "safe_concurrency: 1, context_limit: 1024, adapter_version: fixture, capabilities: [text], enabled: true}",
                    "aliases:",
                    "  local-chat: {context_limit: 1024, capabilities: [text], routes: [{route: local, priority: 1}]}",
                    "  unassigned-chat: {context_limit: 512, capabilities: [text], routes: [{route: local, priority: 9, fallback_only: true}]}",
                    "  smart-large: {context_limit: 1024, capabilities: [text], routes: [{route: local, priority: 1}]}",
                    "  smart-small: {context_limit: 1024, capabilities: [text], routes: [{route: local, priority: 1}]}",
                    "routing_policies:",
                    "  smart-chat:",
                    "    mode: active",
                    "    version: '2026-12-01'",
                    "    rules:",
                    "      - {id: large-tools, target: smart-large, when: {tools: true, credential_classes: [test]}}",
                    "      - {id: small-simple, target: smart-small, when: {tools: false, stream: false}}",
                    "      - {id: keyword-rule, target: smart-small, when: {user_text: {keywords: [fixture-keyword-marker]}}}",
                    "      - {id: regex-rule, target: smart-small, when: {user_text: {regex: fixture-regex-marker, case_sensitive: true}}}",
                    "    decision_model: local-chat",
                    "    decision_targets: [smart-large, smart-small, fixture-cloud]",
                    "    decision_prompt: classify the request",
                    "  copyable-chat:",
                    "    default_target: local-chat",
                    "    decision_model: local-chat",
                    "    decision_targets: [smart-small]",
                    "    decision_timeout_seconds: 7",
                    "  copyable-shadow:",
                    "    mode: shadow",
                    "    default_target: local-chat",
                    "    decision_model: local-chat",
                    "    decision_targets: [smart-small]",
                    "    decision_timeout_seconds: 7",
                    "",
                ]
            )
        )
        process = subprocess.Popen(
            [str(BINARY), "./policy.yaml"],
            cwd=directory,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        base = f"http://127.0.0.1:{port}"
        try:
            code, headers, page = wait_for_dashboard(f"{base}/dashboard", process)
            assert code == 200, (code, page)
            text = page.decode()
            assert 'type="password"' in text
            assert 'src="/assets/dashboard.js"' in text
            assert 'href="/assets/dashboard.css"' in text
            assert '<link rel="icon" type="image/png" href="/favicon.png">' in text
            assert KEY not in text
            assert "http://" not in text and "https://" not in text
            csp = headers.get("content-security-policy", "")
            assert "default-src 'none'" in csp
            assert "script-src 'self'" in csp
            assert "style-src 'self'" in csp
            assert "'unsafe-inline'" not in csp
            assert "'unsafe-eval'" not in csp
            assert "form-action 'none'" in csp
            assert headers.get("cache-control") == "no-store"

            for path, content_type in [
                ("/assets/dashboard.css", "text/css"),
                ("/assets/dashboard.js", "application/javascript"),
            ]:
                code, headers, body = request(f"{base}{path}")
                assert code == 200, (path, code, body)
                assert content_type in headers.get("content-type", ""), headers
                assert KEY not in body.decode()

            assert '<img src="/favicon.png" width="32" height="32" alt="">' in text
            code, headers, icon = request(f"{base}/favicon.png")
            assert code == 200, code
            assert headers.get("content-type") == "image/png"
            assert headers.get("x-content-type-options") == "nosniff"
            assert icon == (ROOT / "assets" / "favicon.png").read_bytes()

            code, headers, icon = request(f"{base}/favicon.svg")
            assert code == 200, code
            assert headers.get("content-type") == "image/svg+xml"
            assert headers.get("x-content-type-options") == "nosniff"
            assert icon == (ROOT / "assets" / "favicon.svg").read_bytes()

            code, _, _ = request(f"{base}/status")
            assert code == 401, code
            code, _, _ = request(f"{base}/status", CLIENT_KEY)
            assert code == 403, code
            code, headers, body = request(f"{base}/status", KEY)
            assert code == 200, (code, body)
            assert headers.get("cache-control") == "no-store"
            assert b"fixture-keyword-marker" not in body and b"fixture-regex-marker" not in body
            payload = json.loads(body)
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline:
                row = payload["routes"]["local"]
                if row["state"] == "serving" and row["server_metrics"]["status"] == "partial":
                    break
                time.sleep(0.05)
                payload = json.loads(request(f"{base}/status", KEY)[2])
            row = payload["routes"]["local"]
            assert row["state"] == "serving" and row["model_present"] is True, row
            assert (row["active"], row["limit"]) == (0, 1), row
            assert (row["last_probe"]["stage"], row["last_probe"]["outcome"], row["last_probe"]["http_status"]) == ("serving", "success", 200), row
            metrics = row["server_metrics"]
            assert (metrics["status"], metrics["slots_total"], metrics["requests_running"]) == ("partial", 3, 1), metrics
            assert set(("routes", "requests_total", "rejects_total", "upstream_errors_total")) <= set(payload)
            policies = payload["routing_policies"]
            assert set(policies) == {"smart-chat", "copyable-chat", "copyable-shadow"}, policies
            smart = policies["smart-chat"]
            assert smart["projection"] == {
                "mode": "active",
                "version": "2026-12-01",
                "rules": [
                    {"id": "large-tools", "target": "smart-large",
                     "when": {"user_text": None, "credential_classes": ["test"],
                              "endpoints": [], "stream": None, "tools": True,
                              "image": None, "min_input_bytes": None, "max_input_bytes": None}},
                    {"id": "small-simple", "target": "smart-small",
                     "when": {"user_text": None, "credential_classes": [],
                              "endpoints": [], "stream": False, "tools": False,
                              "image": None, "min_input_bytes": None, "max_input_bytes": None}},
                    {"id": "keyword-rule", "target": "smart-small",
                     "when": {"user_text": {"keyword_count": 1, "has_regex": False, "case_sensitive": False},
                              "credential_classes": [], "endpoints": [], "stream": None,
                              "tools": None, "image": None, "min_input_bytes": None, "max_input_bytes": None}},
                    {"id": "regex-rule", "target": "smart-small",
                     "when": {"user_text": {"keyword_count": 0, "has_regex": True, "case_sensitive": True},
                              "credential_classes": [], "endpoints": [], "stream": None,
                              "tools": None, "image": None, "min_input_bytes": None, "max_input_bytes": None}},
                ],
                "decision_model": "local-chat",
                "decision_targets": ["smart-large", "smart-small", "fixture-cloud"],
                "decision_timeout_seconds": 10,
                "decision_prompt_sha256": smart["projection"]["decision_prompt_sha256"],
                "default_target": None,
            }, smart["projection"]
            assert "classify the request" not in json.dumps(policies)
            assert smart["projection"]["decision_prompt_sha256"] == hashlib.sha256(b"classify the request").hexdigest()
            assert re.fullmatch(r"[0-9a-f]{64}", smart["policy_sha256"])
            assert smart["targets"] == {
                "fixture-cloud": {"kind": "codex", "endpoints": None, "routes": []},
                "local-chat": {"kind": "local", "endpoints": ["chat"], "routes": ["local"]},
                "smart-large": {"kind": "local", "endpoints": ["chat"], "routes": ["local"]},
                "smart-small": {"kind": "local", "endpoints": ["chat"], "routes": ["local"]},
            }, smart["targets"]
            assert smart["credential_grants"] == {
                "operator": sorted(["local-chat", "smart-chat", "smart-large", "smart-small"]),
                "fixture-client": sorted(["local-chat", "smart-chat", "smart-large"]),
            }, smart["credential_grants"]
            assert smart["credential_classes"] == ["test"], smart["credential_classes"]
            assert payload["alias_catalog"] == {
                "local-chat": {
                    "endpoint": "chat", "context_limit": 1024,
                    "routes": [{"name": "local", "priority": 1, "fallback_only": False, "enabled": True}],
                },
                "unassigned-chat": {
                    "endpoint": "chat", "context_limit": 512,
                    "routes": [{"name": "local", "priority": 9, "fallback_only": True, "enabled": True}],
                },
                "smart-large": {
                    "endpoint": "chat", "context_limit": 1024,
                    "routes": [{"name": "local", "priority": 1, "fallback_only": False, "enabled": True}],
                },
                "smart-small": {
                    "endpoint": "chat", "context_limit": 1024,
                    "routes": [{"name": "local", "priority": 1, "fallback_only": False, "enabled": True}],
                },
            }

            # The browser reads the active policy, not the candidate on disk.
            source = policy.read_text()
            generation = payload["audit"]["policy_generation"]
            policy.write_text(source.replace("unassigned-chat: {context_limit: 512", "unassigned-chat: {context_limit: 768"))
            subprocess.run([str(BINARY), "--check-config", "./policy.yaml"], cwd=directory, check=True, capture_output=True, timeout=10)
            assert json.loads(request(f"{base}/status", KEY)[2])["alias_catalog"] == payload["alias_catalog"]
            subprocess.run([str(BINARY), "reload", "./policy.yaml"], cwd=directory, check=True, capture_output=True, timeout=10)
            reloaded = json.loads(request(f"{base}/status", KEY)[2])
            assert reloaded["alias_catalog"]["unassigned-chat"]["context_limit"] == 768
            assert reloaded["audit"]["policy_generation"] == generation + 1
            assert reloaded["audit"]["policy_sha256"] != payload["audit"]["policy_sha256"]
            # Exercise the private reload socket, not just the configuration parser.
            # Reload only the routing policy, then roll back without a restart.
            catalog = policy.read_text()

            def reload_snapshot(text, accepted=True):
                policy.write_text(text)
                result = subprocess.run([str(BINARY), "reload", "./policy.yaml"], cwd=directory,
                                        capture_output=True, timeout=10)
                assert (result.returncode == 0) == accepted, result.stderr
                if not accepted:
                    assert b"running generation unchanged" in result.stderr
                assert process.poll() is None
                # Inspect the same running generation over the private socket. Extra
                # HTTP polls would consume the operator's shared rate budget.
                status = subprocess.run([str(BINARY), "status", "./policy.yaml", "--json"],
                                        cwd=directory, check=True, capture_output=True, timeout=10)
                return json.loads(status.stdout)

            revised = catalog.replace("classify the request", "new private guidance").replace(
                "decision_targets: [smart-large, smart-small, fixture-cloud]", "decision_targets: [smart-large, fixture-cloud]")
            activated = reload_snapshot(revised)
            assert activated["audit"]["policy_generation"] == generation + 2
            assert activated["audit"]["policy_sha256"] != reloaded["audit"]["policy_sha256"]
            active = activated["routing_policies"]["smart-chat"]
            assert active["projection"]["decision_targets"] == ["smart-large", "fixture-cloud"]
            assert active["policy_sha256"] != smart["policy_sha256"]
            assert "new private guidance" not in json.dumps(activated)
            assert active["credential_grants"] == smart["credential_grants"]
            rejected = reload_snapshot(source, accepted=False)  # mixing catalog and routing changes
            assert rejected["audit"]["policy_generation"] == generation + 2
            assert rejected["routing_policies"] == activated["routing_policies"]
            restored = reload_snapshot(catalog)
            assert restored["audit"]["policy_generation"] == generation + 3
            assert restored["audit"]["policy_sha256"] == reloaded["audit"]["policy_sha256"]
            assert restored["routing_policies"] == policies
            policy.write_text(source.replace("safe_concurrency: 1", "safe_concurrency: 2"))
            refused = subprocess.run([str(BINARY), "reload", "./policy.yaml"], cwd=directory, capture_output=True, timeout=10)
            assert refused.returncode != 0 and b"running generation unchanged" in refused.stderr, refused.stderr
            unchanged = json.loads(request(f"{base}/status", KEY)[2])
            assert unchanged["audit"]["policy_generation"] == generation + 3
            assert unchanged["alias_catalog"] == reloaded["alias_catalog"]

            if browser:
                browser_tmp = directory / "t"
                browser_tmp.mkdir(mode=0o700)
                module = os.environ.get("SOULSTEADS_PLAYWRIGHT_MODULE")
                browser_env = dict(os.environ, TMPDIR="/proc/self/cwd/t" if sys.platform == "linux" else str(browser_tmp))
                if module:
                    browser_env["SOULSTEADS_PLAYWRIGHT_MODULE"] = str(Path(module).resolve())
                subprocess.run(
                    ["node", str(ROOT / "tests" / "dashboard_login_layout.mjs")],
                    cwd=directory,
                    env=browser_env,
                    check=True,
                    timeout=60,
                )
                subprocess.run(
                    ["node", str(ROOT / "tests" / "dashboard_browser.mjs"), base, KEY, CLIENT_KEY],
                    cwd=directory,
                    env=browser_env,
                    check=True,
                    timeout=60,
                )
            policy.write_text(source)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
        check_onboarding(BINARY, directory, port, reserve_port(), KEY, browser)
    print("dashboard HTTP and Chromium browser journey passed" if browser else "dashboard HTTP checks passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", action="store_true", help="also run the Chromium journey")
    main(parser.parse_args().browser)
