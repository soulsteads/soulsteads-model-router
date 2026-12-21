#!/usr/bin/env python3
"""Exercise shared web/CLI operator onboarding against the real router."""
import hashlib
import http.client
import json
import os
from pathlib import Path
from urllib.parse import urlencode
import secrets
import socket

import stat
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def ports():
    sockets = [socket.socket() for _ in range(3)]
    try:
        for sock in sockets:
            sock.bind(('127.0.0.1', 0))
        return [x.getsockname()[1] for x in sockets]
    finally:
        for sock in sockets:
            sock.close()


def request(port, path, payload=None, *, key=None, origin=None, host=None):
    c = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
    h = {}
    if key:
        h['Authorization'] = 'Bearer ' + key
    if host:
        h['Host'] = host
    if payload is not None:
        h['Origin'] = origin or f'http://127.0.0.1:{port}'
        h['Content-Type'] = 'application/json'
    try:
        c.request('GET' if payload is None else 'POST', path, None if payload is None else json.dumps(payload), h)
        r = c.getresponse()
        return r.status, r.getheaders(), r.read()
    finally:
        c.close()


def manager_request(port, suffix, *, origin=None, token=None, ticket=None, cookie=None,
                    host=None, socket_path=None):
    class LocalConnection(http.client.HTTPConnection):
        def connect(self):
            if socket_path is None:
                return super().connect()
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(self.timeout)
            self.sock.connect(str(socket_path))

    conn = LocalConnection('127.0.0.1', port, timeout=5)
    headers = {}
    if origin is not None:
        headers['Origin'] = origin
    if host is not None:
        headers['Host'] = host
    if token is not None:
        headers['Authorization'] = 'Bearer ' + token
    if cookie is not None:
        headers['Cookie'] = cookie
    data = None
    if ticket is not None:
        headers['Content-Type'] = 'application/x-www-form-urlencoded'
        data = urlencode({'ticket': ticket})
    try:
        conn.request('POST', '/dashboard/login/manager/' + suffix, data, headers)
        response = conn.getresponse()
        return response.status, {k.lower(): v for k, v in response.getheaders()}, response.read()
    finally:
        conn.close()


def manager_launch(port, origin, key, inference_key, path):
    assert path.stat().st_mode & 0o777 == 0o600
    assert manager_request(port, 'issue', token=key)[0] == 403
    issue = lambda **kw: manager_request(port, 'issue', socket_path=path, **kw)
    redeem = lambda **kw: manager_request(port, 'redeem', **kw)
    assert issue(token=key, origin=origin)[0] == 403, 'browser can mint ticket'
    assert issue(token=key, host='invalid.test')[0] == 403
    assert issue(token=inference_key)[0] == 401
    time.sleep(.45)
    status, headers, body = issue(token=key)
    assert status == 200 and headers.get('cache-control') == 'no-store'
    assert key.encode() not in body
    ticket = json.loads(body)['ticket']
    assert len(ticket) == 43 and ticket != key
    assert redeem(ticket=ticket, origin='http://127.0.0.1:1')[0] == 403
    assert redeem(ticket=ticket)[0] == 403
    status, headers, body = redeem(ticket=ticket, origin=origin)
    assert status == 204 and not body
    assert headers.get('access-control-allow-origin') == origin
    assert headers.get('access-control-allow-credentials') == 'true'
    cookie = headers['set-cookie']
    assert all(part in cookie for part in ('HttpOnly', 'Secure', 'SameSite=Strict'))
    assert ticket not in cookie and key not in cookie
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
    try:
        conn.request('GET', '/dashboard/status', headers={'Cookie':cookie.split(';')[0]})
        response = conn.getresponse()
        assert response.status == 200, 'redeemed cookie did not authenticate'
        response.read()
    finally:
        conn.close()
    assert redeem(ticket=ticket, origin=origin)[0] == 401, 'ticket was reusable'



def check(binary, method, mode='both'):
    with tempfile.TemporaryDirectory(prefix='ro-') as temp:
        home = Path(temp).resolve()
        inference, dashboard, fixture = ports()
        mock = home / 'fixture.key'
        mock.write_text('inference-fixture-key-is-not-a-secret\n')
        mock.chmod(0o600)
        state = home / 'd'
        policy = (ROOT / 'config/audio.loopback.example.yaml').read_text()
        policy = policy.replace('14821', str(inference)).replace('14822', str(fixture))
        policy = policy.replace('/absolute/private/path/to/voice-client.key', str(mock))
        (home / 'policy.yaml').write_text(policy)
        env = dict(os.environ, SOULSTEADS_ROUTER_DASHBOARD_PORT=str(dashboard),
                   SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR=str(state), SOULSTEADS_ROUTER_DASHBOARD_AUTH=mode)
        env.pop('SOULSTEADS_ROUTER_DASHBOARD_ORIGIN', None)
        env.pop('SOULSTEADS_ROUTER_DASHBOARD_MANAGER_ORIGIN', None)
        manager_origin = f'http://127.0.0.1:{fixture}'
        if method == 'web':
            env['SOULSTEADS_ROUTER_DASHBOARD_MANAGER_ORIGIN'] = manager_origin
        log = (home / 'router.log').open('wb')

        def start():
            child = subprocess.Popen([binary, './policy.yaml'], cwd=home, env=env, stdout=log, stderr=log)
            for _ in range(100):
                try:
                    if request(dashboard, '/dashboard')[0] == 200:
                        return child
                except OSError:
                    pass
                if child.poll() is not None:
                    break
                time.sleep(.05)
            if child.poll() is None:
                stop(child)
            raise AssertionError('router failed to start')

        def stop(child):
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=5)

        child = start()
        try:
            status, _, body = request(dashboard, '/dashboard/auth-options')
            assert status == 200, f'auth options: HTTP {status}'
            assert json.loads(body)['key'] == (mode != 'password')
            code = (state / 'setup-code').read_text().strip()
            out = home / 'operator.key'
            cli = [binary, 'dashboard', 'onboard', str(dashboard), str(state / 'setup-code'), str(out)]
            if mode == 'password':
                r = subprocess.run(cli, capture_output=True, timeout=10)
                assert r.returncode != 0 and not out.exists()
                assert (state / 'setup-code').is_file()
                return
            assert request(dashboard, '/dashboard/setup/key', {'code': code}, origin='https://invalid.example')[0] == 403
            if method == 'cli':
                out.write_text('fixture must not be overwritten')
                r = subprocess.run(cli, capture_output=True, timeout=10)
                assert r.returncode != 0 and out.read_text() == 'fixture must not be overwritten'
                out.unlink()
                r = subprocess.run(cli, capture_output=True, timeout=10)
                assert r.returncode == 0, r.stderr.decode(errors='replace')[:240]
                key = out.read_text().strip()
                assert key.encode() not in r.stdout + r.stderr
                assert stat.S_IMODE(out.stat().st_mode) == 0o600
            elif method == 'browser':
                r = subprocess.run(['node', str(ROOT / 'tests/operator_key_browser.mjs'),
                                    f'http://127.0.0.1:{dashboard}'], input=code,
                                   capture_output=True, text=True, timeout=60)
                assert r.returncode == 0, r.stderr[:900]
                key = r.stdout.strip()
            else:
                assert request(dashboard, '/dashboard/setup/key', {'code': code})[0] == 400
                assert (state / 'setup-code').is_file()
                time.sleep(.6)
                key = secrets.token_urlsafe(32)
                verifier = list(hashlib.sha256(key.encode()).digest())
                status, headers, body = request(dashboard, '/dashboard/setup/key', {'code': code,
                    'verifier': verifier,
                    'password_login': {'username': 'fixture-operator', 'password': 'fixture passphrase not a secret'}})
                assert status == 201, f'web setup: HTTP {status}'
                assert ('cache-control', 'no-store') in [(k.lower(), v) for k, v in headers]
                assert not body, 'setup returned data instead of an empty receipt'
            assert len(key) >= 40
            assert not (state / 'setup-code').exists()
            assert key.encode() not in (state / 'operator.sqlite3').read_bytes()
            assert request(dashboard, '/dashboard/status', key=key)[0] == 200
            assert request(dashboard, '/dashboard/status', key=key + 'x')[0] == 401
            assert request(inference, '/v1/models', key=key)[0] == 401
            assert request(inference, '/dashboard/status', key=key)[0] in (401, 404)
            time.sleep(.6)
            assert request(dashboard, '/dashboard/setup/key', {'code': code})[0] == 409
            time.sleep(.6)
            status, headers, _ = request(dashboard, '/dashboard/login/key', {'key': key})
            assert status == 204, f'key login: HTTP {status}'
            assert any(k.lower() == 'set-cookie' and 'Secure' in v and 'HttpOnly' in v for k, v in headers)
            if method == 'web':
                time.sleep(.6)
                assert request(dashboard, '/dashboard/login', {'username': 'fixture-operator',
                    'password': 'fixture passphrase not a secret'})[0] == 204
            if method == 'web':
                time.sleep(.45)
                manager_launch(dashboard, manager_origin, key, mock.read_text().strip(), state / 'launch.sock')
            else:
                assert manager_request(dashboard, 'issue', token=key)[0] == 403
                assert not (state / 'launch.sock').exists()
            stop(child)
            child = start()
            assert request(dashboard, '/dashboard/status', key=key)[0] == 200
            assert key.encode() not in (home / 'router.log').read_bytes()
        finally:
            stop(child)
            log.close()


if __name__ == '__main__':
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    check(binary, 'cli', 'key')
    check(binary, 'web')
    check(binary, 'cli', 'password')
    if '--browser' in sys.argv[2:]:
        check(binary, 'browser', 'key')
    print('Operator web/CLI onboarding, shared one-time code, modes, persistence and inference isolation passed')
