"""Exercise the compiled router dashboard over an isolated loopback listener."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import socket
import subprocess

from tempfile import TemporaryDirectory
import time
import urllib.error
import urllib.request


ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("SOULSTEADS_ROUTER_TEST_BINARY", ROOT / "target/debug/soulsteads-router")).resolve()
KEY = "dashboard-synthetic-operator-key-1234567890"
CLIENT_KEY = "dashboard-synthetic-client-key-1234567890"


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
    with TemporaryDirectory(prefix="router-dashboard-", dir=os.environ.get("TMPDIR")) as raw_dir:
        directory = Path(raw_dir)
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
                    "credentials:",
                    f"  - {{name: operator, key_file: {key_path}, aliases: [local-chat], class: test, operator: true}}",
                    f"  - {{name: fixture-client, key_file: {client_path}, aliases: [local-chat], class: test}}",
                    "routes:",
                    "  - {name: local, kind: local, base_url: 'http://127.0.0.1:9/v1', model: fixture, safe_concurrency: 1, context_limit: 1024, adapter_version: fixture, capabilities: [text], enabled: true}",
                    "aliases:",
                    "  local-chat: {context_limit: 1024, capabilities: [text], routes: [{route: local, priority: 1}]}",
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
            assert '<link rel="icon" type="image/svg+xml" href="/favicon.svg">' in text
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
            payload = json.loads(body)
            assert set(("routes", "requests_total", "rejects_total", "upstream_errors_total")) <= set(payload)

            if browser:
                browser_tmp = directory / "t"
                browser_tmp.mkdir(mode=0o700)
                module = os.environ.get("SOULSTEADS_PLAYWRIGHT_MODULE")
                browser_env = dict(os.environ, TMPDIR="/proc/self/cwd/t")
                if module:
                    browser_env["SOULSTEADS_PLAYWRIGHT_MODULE"] = str(Path(module).resolve())
                subprocess.run(
                    ["node", str(ROOT / "tests" / "dashboard_browser.mjs"), base, KEY, CLIENT_KEY],
                    cwd=directory,
                    env=browser_env,
                    check=True,
                    timeout=60,
                )
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
    print("dashboard HTTP and Chromium browser journey passed" if browser else "dashboard HTTP passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", action="store_true", help="also run the Chromium journey")
    main(parser.parse_args().browser)
