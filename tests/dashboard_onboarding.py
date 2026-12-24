"""Account-console HTTP acceptance checks using the dashboard fixture policy."""

import contextlib
import http.client
import json
import os
import socket
import sqlite3
import subprocess
import sys
import time
from pathlib import Path


def check_onboarding(binary, directory, inference_port, dashboard_port, operator_key, browser=False):
    state = directory / "operator-state"
    authority = f"127.0.0.1:{dashboard_port}"
    origin = f"http://{authority}"
    env = os.environ | {
        "SOULSTEADS_ROUTER_DASHBOARD_PORT": str(dashboard_port),
        "SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR": str(state),
    }

    env.pop("SOULSTEADS_ROUTER_DASHBOARD_ROUTING_RELOAD", None)

    def call(path, *, port=dashboard_port, method="GET", data=None, headers=None):
        headers = dict(headers or {})
        payload = None if data is None else json.dumps(data)
        if payload is not None:
            headers["Content-Type"] = "application/json"
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=5)) as conn:
            conn.request(method, path, payload, headers)
            response = conn.getresponse()
            return response.status, response.headers, response.read()

    def post(path, data=None, cookie=None):
        headers = {"Origin": origin}
        if cookie:
            headers["Cookie"] = cookie
        for _ in range(20):
            response = call(path, method="POST", data=data, headers=headers)
            if response[0] != 429:
                return response
            time.sleep(0.1)
        raise AssertionError("unexpected sustained operator rate limit")

    def start():
        return subprocess.Popen([str(binary), "./policy.yaml"], cwd=directory, env=env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

    @contextlib.contextmanager
    def running():
        with start() as child:
            try:
                for _ in range(100):
                    if child.poll() is not None:
                        assert child.stderr is not None
                        raise AssertionError(f"console exited at startup: {child.stderr.read().decode()}")
                    try:
                        if call("/dashboard")[0] == 200:
                            break
                    except ConnectionRefusedError:
                        pass
                    time.sleep(0.05)
                else:
                    raise AssertionError("operator console did not start")
                yield
            finally:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)

    username = "fixture-operator"
    password = "fixture password only – 1234"
    creds = {"username": username, "password": password}
    status_path = "/dashboard/status"
    code_file = state / "setup-code"
    path = directory / "policy.yaml"
    source = path.read_text()
    revised = source.replace("classify the request", "private replacement").replace("2026-12-01", "studio-v2")
    reload_path = "/dashboard/routing/reload"
    preview = {"action": "preview"}

    scoped = source.replace("[local-chat, smart-chat, smart-large], class: test}",
                            "[local-chat, smart-chat, smart-large], allowed_routes: [local], class: test}")
    assert scoped != source
    path.write_text(scoped)
    with running():
        _, _, login_page = call("/dashboard")
        assert b"data-first-run" in login_page
        assert b'<link rel="icon" href="/favicon.png" type="image/png">' in login_page
        assert b'<img src="/favicon.png" width="32" height="32" alt="">' in login_page
        icon_status, icon_headers, icon_bytes = call("/favicon.png")
        assert icon_status == 200 and icon_headers["Content-Type"] == "image/png"
        assert icon_bytes.startswith(b"\x89PNG\r\n\x1a\n")
        assert call("/favicon.png", port=inference_port)[0] == 404
        assert state.stat().st_mode & 0o777 == 0o700
        assert code_file.stat().st_mode & 0o777 == 0o600
        code = code_file.read_text().strip()
        setup = creds | {"code": code}
        assert call(status_path)[0] == 401
        assert call(status_path, headers={"Authorization": f"Bearer {operator_key}"})[0] == 401
        assert call("/dashboard", headers={"Host": "not-the-console.invalid"})[0] == 403
        assert call("/dashboard/setup", method="POST", data=setup)[0] == 403
        assert call("/dashboard/setup", method="POST", data=setup,
                    headers={"Origin": "http://127.0.0.1:1"})[0] == 403
        assert post("/dashboard/setup", setup | {"code": "X" * 43})[0] == 401
        result, headers, _ = post("/dashboard/setup", setup)
        assert result == 204, result
        assert headers["Cache-Control"] == "no-store"
        raw_cookie = headers["Set-Cookie"]
        assert all(attr in raw_cookie for attr in ("Secure", "HttpOnly", "SameSite=Strict", "Path=/dashboard"))
        cookie = raw_cookie.split(";", 1)[0]
        assert not code_file.exists()
        assert post(reload_path, preview, cookie)[0] == 403
        assert b"data-operator-session" in call("/dashboard", headers={"Cookie": cookie})[2]
        result, headers, body = call(status_path, headers={"Cookie": cookie})
        assert result == 200 and headers["Cache-Control"] == "no-store" and isinstance(json.loads(body), dict)
        assert call("/dashboard", port=inference_port)[0] == 404
        assert call("/v1/models", headers={"Cookie": cookie})[0] == 404
        assert call("/status", port=inference_port, headers={"Cookie": cookie})[0] == 401
        bearer = {"Authorization": f"Bearer {operator_key}"}
        for _ in range(40):
            result, _, body = call(status_path, headers={"Cookie": cookie})
            assert result == 200, result
            if json.loads(body)["routes"]["local"]["state"] == "serving":
                break
            time.sleep(0.1)
        else:
            raise AssertionError("synthetic receipt route did not qualify")
        result, headers, completed = call("/v1/chat/completions", port=inference_port, method="POST", headers=bearer, data={
            "model": "local-chat", "max_tokens": 1,
            "messages": [{"role": "user", "content": "fixture-receipt-prompt"}],
        })
        assert result == 200 and json.loads(completed)["choices"][0]["message"]["content"] == "ok", (result, completed)
        request_id = headers["X-Request-Id"]
        result, headers, body = call(status_path, headers={"Cookie": cookie})
        assert result == 200 and headers["Cache-Control"] == "no-store", result
        receipt = json.loads(body)["routes"]["local"]["recent_request"]
        assert receipt["request_id"] == request_id and receipt["selected_alias"] == "local-chat", receipt
        assert b"fixture-receipt-prompt" not in body
        result, headers, bearer_body = call("/status", port=inference_port, headers=bearer)
        assert result == 200 and headers["Cache-Control"] == "no-store", result
        bearer_receipt = json.loads(bearer_body)["routes"]["local"]["recent_request"]
        assert receipt.keys() == bearer_receipt.keys()
        assert {k: v for k, v in receipt.items() if k != "age_seconds"} == {
            k: v for k, v in bearer_receipt.items() if k != "age_seconds"
        }
        cli = subprocess.run([str(binary), "status", "./policy.yaml", "--json"], cwd=directory,
                             check=True, capture_output=True, timeout=10)
        assert all("recent_request" not in route for route in json.loads(cli.stdout)["routes"].values()), (
            "policy-control status must not include HTTP routing receipts"
        )
        print("routing_receipts_are_http_only: bearer and browser session retained; CLI omitted")
        draft_path = "/dashboard/routing/validate"
        original_policy = (directory / "policy.yaml").read_bytes()
        original_status = json.loads(body)
        catalog_path = "/dashboard/catalog/validate"
        catalog_base = {"policy_sha256": original_status["audit"]["policy_sha256"],
                        "generation": original_status["audit"]["policy_generation"]}
        add_backend = {"op": "add_backend", "route": {
            "name": "draft-local", "kind": "local", "base_url": "http://127.0.0.1:1/v1",
            "model": "draft-model", "context_limit": 2048, "safe_concurrency": 1,
            "adapter_version": "v1", "health_path": "/health", "capabilities": ["text"],
            "streaming": True, "enabled": True,
        }}
        add_mapping = {"op": "add_mapping", "alias": "local-chat", "mapping": {
            "route": "draft-local", "priority": 10, "fallback_only": True, "enabled": True,
        }}
        catalog = catalog_base | {"changes": [add_backend, add_mapping]}
        # The validator must work with no policy or legacy key files at their
        # configured locations and must not contact the draft backend.
        with socket.socket() as witness, contextlib.ExitStack() as restore:
            witness.bind(("127.0.0.1", 0))
            witness.listen()
            witness.setblocking(False)
            add_backend["route"]["base_url"] = f"http://127.0.0.1:{witness.getsockname()[1]}/v1"
            for original in (path, directory / "client.key", directory / "operator.key"):
                hidden = original.with_suffix(".hidden")
                original.rename(hidden)
                restore.callback(hidden.rename, original)
            result, headers, validated = post(catalog_path, catalog, cookie)
            try:
                connection, _ = witness.accept()
            except BlockingIOError:
                pass
            else:
                connection.close()
                raise AssertionError("catalog validation contacted the draft backend")
        assert result == 200 and headers["Cache-Control"] == "no-store", (result, validated)
        assert json.loads(validated) == catalog_base | {"valid": True}
        assert post(catalog_path, catalog)[0] == 401
        assert call(catalog_path, method="POST", data=catalog,
                    headers=bearer | {"Origin": origin})[0] == 401
        assert call(catalog_path, method="POST", data=catalog, headers={"Cookie": cookie})[0] == 403
        assert call(catalog_path, method="POST", data=catalog, port=inference_port)[0] == 404
        assert post(catalog_path, catalog | {"generation": catalog_base["generation"] + 1}, cookie)[0] == 409
        assert post(catalog_path, catalog | {"policy_sha256": "0" * 64}, cookie)[0] == 409
        remove_backend = {"op": "remove_backend", "name": "draft-local"}
        remove_mapping = {"op": "remove_mapping", "alias": "local-chat", "route": "draft-local"}
        rollback = catalog_base | {"changes": [add_backend, add_mapping, remove_mapping, remove_backend]}
        assert post(catalog_path, rollback, cookie)[0] == 200
        assert post(catalog_path, catalog_base | {"changes": [remove_backend]}, cookie)[0] == 422
        assert post(catalog_path, catalog_base | {"changes": [remove_backend | {"name": "local"}]}, cookie)[0] == 422
        assert post(catalog_path, catalog_base | {"changes": [remove_mapping | {"route": "local"}]}, cookie)[0] == 422
        # Keep the alias valid but make it unreachable to the route-scoped
        # client. This is rejected by the credential graph, not alias shape.
        replace_mapping = [add_backend, add_mapping, remove_mapping | {"route": "local"}]
        result, _, rejected = post(catalog_path, catalog_base | {"changes": replace_mapping}, cookie)
        assert result == 422 and b"configured credential" in rejected, (result, rejected)
        replace_mapping[1] = add_mapping | {"alias": "unassigned-chat"}
        replace_mapping[2] = remove_mapping | {"alias": "unassigned-chat", "route": "local"}
        assert post(catalog_path, catalog_base | {"changes": replace_mapping}, cookie)[0] == 200
        assert post(catalog_path, catalog | {"changes": [add_backend, add_mapping | {"alias": "new-chat"}]}, cookie)[0] == 422
        secret_field = add_backend | {"route": add_backend["route"] | {"credential_file": "/must-not-read"}}
        result, _, rejected = post(catalog_path, catalog | {"changes": [secret_field]}, cookie)
        assert result == 422 and b"/must-not-read" not in rejected, (result, rejected)
        assert post(catalog_path, catalog | {"changes": [add_backend] * 33}, cookie)[0] == 422
        oversized = add_backend | {"route": add_backend["route"] | {"model": "x" * (32 * 1024)}}
        assert post(catalog_path, catalog | {"changes": [oversized]}, cookie)[0] == 413
        catalog_status = json.loads(call(status_path, headers={"Cookie": cookie})[2])
        assert catalog_status["audit"]["policy_sha256"] == catalog_base["policy_sha256"]
        assert catalog_status["audit"]["policy_generation"] == catalog_base["generation"]
        assert catalog_status["alias_catalog"] == original_status["alias_catalog"]
        assert catalog_status["routes"].keys() == original_status["routes"].keys()
        assert path.read_bytes() == original_policy
        print("catalog draft validation passed: session boundary, add/remove, stale and no mutation")
        draft = {"intent": "create", "alias": "draft-policy", "policy": {"default_target": "local-chat"}}
        result, _, _ = post(draft_path, draft)
        assert result == 401, f"draft validation requires a browser session, got {result}"
        assert call(draft_path, method="POST", data=draft, headers={"Cookie": cookie})[0] == 403
        assert call(draft_path, method="POST", data=draft, port=inference_port)[0] == 404
        collision = draft | {"alias": "smart-chat"}
        result, _, rejected = post(draft_path, collision, cookie)
        assert result == 422 and b"replacement draft" in rejected, (result, rejected)
        result, headers, validated = post(draft_path, draft, cookie)
        assert result == 200 and headers["Cache-Control"] == "no-store", (result, validated)
        assert json.loads(validated) == {"valid": True, "policy_sha256": original_status["audit"]["policy_sha256"]}
        assert post(draft_path, collision | {"intent": "replace"}, cookie)[0] == 200
        assert post(draft_path, draft | {"intent": "replace"}, cookie)[0] == 422
        assert original_status["routing_authoring"]["targets"] == {
            "fixture-cloud": "codex", "local-chat": "local", "smart-large": "local",
            "smart-small": "local", "unassigned-chat": "local",
        }
        assert post(draft_path, draft | {"alias": "local-chat"}, cookie)[0] == 422
        assert post(draft_path, draft | {"policy": {"default_target": "smart-chat"}}, cookie)[0] == 422
        decision = {"decision_model": "local-chat", "decision_targets": ["smart-small", "fixture-cloud"],
                    "decision_prompt": "private draft guidance"}
        assert post(draft_path, draft | {"policy": decision}, cookie)[0] == 200
        assert post(draft_path, draft | {"policy": decision | {"decision_model": "fixture-cloud"}}, cookie)[0] == 422
        assert post(draft_path, draft | {"policy": decision | {"decision_prompt": "x" * (256 * 1024)}}, cookie)[0] == 413
        malformed = {"rules": [{"id": "invalid", "target": "local-chat", "when": {"user_text": {"regex": "["}}}]}
        result, _, rejected = post(draft_path, draft | {"policy": malformed}, cookie)
        assert result == 422 and b"regex" in rejected, (result, rejected)
        assert post(draft_path, draft | {"cloud_allowed": True}, cookie)[0] == 422
        updated_status = json.loads(call(status_path, headers={"Cookie": cookie})[2])
        assert updated_status["routing_policies"] == original_status["routing_policies"]
        assert "private draft guidance" not in json.dumps(updated_status)
        assert (directory / "policy.yaml").read_bytes() == original_policy
        assert post("/dashboard/setup", setup)[0] == 409
        assert post("/dashboard/login", creds | {"password": "wrong fixture password"})[0] == 401
        assert call("/dashboard/logout", method="POST", headers={"Cookie": cookie})[0] == 403
        assert call(status_path, headers={"Cookie": cookie})[0] == 200
        result, headers, _ = post("/dashboard/logout", cookie=cookie)
        assert result == 204 and "Max-Age=0" in headers["Set-Cookie"]
        assert call(status_path, headers={"Cookie": cookie})[0] == 401
        result, headers, _ = post("/dashboard/login", creds)
        assert result == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]

    path.write_text(source)
    database = state / "operator.sqlite3"
    assert database.stat().st_mode & 0o777 == 0o600
    with contextlib.closing(sqlite3.connect(database)) as conn:
        row = conn.execute("SELECT username, password_hash, code_hash FROM operator").fetchone()
        assert row[0] == username and row[1].startswith("$argon2id$") and row[2] is None
        assert password not in row[1]

    env["SOULSTEADS_ROUTER_DASHBOARD_ROUTING_RELOAD"] = "1"
    with running():
        assert b"data-first-run" not in call("/dashboard")[2]
        assert call(status_path, headers={"Cookie": cookie})[0] == 401
        result, headers, _ = post("/dashboard/login", creds)
        assert result == 204
        cookie = headers["Set-Cookie"].split(";", 1)[0]

        def snapshot():
            return json.loads(call(status_path, headers={"Cookie": cookie})[2])

        before = snapshot()
        assert before["routing_reload_enabled"] is True
        assert call(reload_path, port=inference_port, method="POST", data=preview)[0] == 404
        assert call(reload_path, method="POST", data=preview, headers={"Cookie": cookie})[0] == 403
        assert call(reload_path, method="POST", data=preview, headers={
            "Origin": origin, "Authorization": f"Bearer {operator_key}"})[0] == 401
        assert post(reload_path, preview | {"path": "ignored"}, cookie)[0] == 422
        for bad in (source, source.replace("context_limit: 512", "context_limit: 768"),
                    revised.replace("safe_concurrency: 1", "safe_concurrency: 2"), "bad: ["):
            path.write_text(bad)
            assert post(reload_path, preview, cookie)[0] == 409
        path.write_text(revised)

        def review():
            result, headers, body = post(reload_path, preview, cookie)
            assert result == 200 and headers["Cache-Control"] == "no-store", result
            assert all(marker not in body for marker in (b"private replacement", b"fixture-keyword-marker", b"fixture-regex-marker"))
            data = json.loads(body)
            assert data["changes"]["smart-chat"]["projection"]["version"] == "studio-v2"
            return {"action": "activate", "ticket": data["ticket"]}

        activation = review()
        other = post("/dashboard/login", creds)[1]["Set-Cookie"].split(";", 1)[0]
        assert post(reload_path, activation, other)[0] == 409
        assert post(reload_path, activation, cookie=None)[0] == 401
        path.write_text(revised.replace("private replacement", "different replacement"))
        assert post(reload_path, activation, cookie)[0] == 409
        assert snapshot()["audit"]["policy_generation"] == before["audit"]["policy_generation"]
        path.write_text(revised)
        activation = review()
        path.write_text(source.replace("2026-12-01", "cli-v2"))
        subprocess.run([str(binary), "reload", "./policy.yaml"], cwd=directory, check=True, capture_output=True, timeout=10)
        path.write_text(revised)
        assert post(reload_path, activation, cookie)[0] == 409
        activation = review()
        assert post(reload_path, activation, cookie)[0] == 200
        assert post(reload_path, activation, cookie)[0] == 409
        after = snapshot()
        assert after["audit"]["policy_generation"] == before["audit"]["policy_generation"] + 2
        assert after["routing_policies"]["smart-chat"]["projection"]["version"] == "studio-v2"
        assert path.read_text() == revised
        path.write_text(source)
        rollback = json.loads(post(reload_path, preview, cookie)[2])
        assert post("/dashboard/logout", cookie=cookie)[0] == 204
        assert post(reload_path, {"action": "activate", "ticket": rollback["ticket"]}, cookie)[0] == 401

    database.rename(state / "retained.sqlite3")
    with start() as child:
        try:
            assert child.wait(timeout=5) != 0
        except subprocess.TimeoutExpired:
            child.kill()
            raise AssertionError("missing account database did not stop startup") from None
    assert not database.exists() and not code_file.exists()
    print("dashboard account onboarding, session isolation, logout, restart and fail-closed state passed")

    if browser:
        browser_state = directory / "browser-operator-state"
        env["SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR"] = str(browser_state)
        script = Path(__file__).with_name("dashboard_onboarding_browser.mjs").resolve()
        browser_tmp = directory / "t"
        browser_tmp.mkdir(mode=0o700, exist_ok=True)
        browser_env = dict(os.environ, TMPDIR="/proc/self/cwd/t" if sys.platform == "linux" else str(browser_tmp))
        if module := browser_env.get("SOULSTEADS_PLAYWRIGHT_MODULE"):
            browser_env["SOULSTEADS_PLAYWRIGHT_MODULE"] = str(Path(module).resolve())
        with running():
            code = (browser_state / "setup-code").read_text().strip()
            subprocess.run(["node", str(script), origin], cwd=directory, env=browser_env,
                           input=json.dumps(creds | {"code": code}), text=True, check=True, timeout=60)
            fragment = (directory / "verified-draft.yaml").read_text()
            assert fragment.startswith("routing_policies:\n")
            original = (directory / "policy.yaml").read_text()
            candidate = directory / "draft-candidate.yaml"
            before, key, rest = original.partition("\nrouting_policies:\n")
            assert key
            candidate.write_text(before + key + fragment.removeprefix("routing_policies:\n") + rest)
            subprocess.run([str(binary), "--check-config", "./draft-candidate.yaml"],
                           cwd=directory, check=True, capture_output=True, timeout=10)
            assert path.read_text() == original

            def read_live():
                result = subprocess.run([str(binary), "status", "./policy.yaml", "--json"],
                                        cwd=directory, check=True, capture_output=True, timeout=10)
                return json.loads(result.stdout)

            before_export_reload = read_live()
            assert "draft-policy" not in before_export_reload["routing_policies"]
            try:
                path.write_bytes(candidate.read_bytes())
                subprocess.run([str(binary), "reload", "./policy.yaml"], cwd=directory,
                               check=True, capture_output=True, timeout=10)
                published = read_live()
                assert published["audit"]["policy_generation"] == before_export_reload["audit"]["policy_generation"] + 1
                draft_grants = published["routing_policies"]["draft-policy"]["credential_grants"]
                assert draft_grants == before_export_reload["routing_policies"]["smart-chat"]["credential_grants"]
                assert all("draft-policy" not in aliases for aliases in draft_grants.values())
            finally:
                path.write_text(original)
            subprocess.run([str(binary), "reload", "./policy.yaml"], cwd=directory,
                           check=True, capture_output=True, timeout=10)
            restored = read_live()
            assert restored["routing_policies"] == before_export_reload["routing_policies"]
            assert restored["audit"]["policy_sha256"] == before_export_reload["audit"]["policy_sha256"]
