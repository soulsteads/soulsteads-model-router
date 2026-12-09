#!/usr/bin/env python3
"""Optional loopback smoke test with a real, verified EmbeddingGemma 2 snapshot."""

import argparse
import base64
from contextlib import ExitStack, contextmanager
import http.client
import io
import json
import math
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import wave

ROOT = Path(__file__).resolve().parents[1]
KEY = "embedding-smoke-fixture-not-a-secret"
MODEL = "embeddinggemma-2"
DIMENSIONS = 768


def reserve_port(stack):
    sock = stack.enter_context(socket.socket())
    sock.bind(("127.0.0.1", 0))
    return sock


@contextmanager
def service(argv, directory, env):
    log_path = directory / f"{Path(argv[0]).name}.log"
    with log_path.open("wb") as log:
        process = subprocess.Popen(argv, cwd=directory, env=env, stdout=log, stderr=log)
        try:
            yield process
        except Exception:
            print(log_path.read_text(errors="replace")[-8000:], file=sys.stderr)
            raise
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(5)


def request(port, path, payload=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=45 if payload else 1)
    try:
        headers = {"Authorization": f"Bearer {KEY}"}
        if payload is not None:
            headers["Content-Type"] = "application/json"
        conn.request("GET" if payload is None else "POST", path,
                     None if payload is None else json.dumps(payload), headers)
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def ready(port, child):
    until = time.monotonic() + 90
    while child.poll() is None and time.monotonic() < until:
        try:
            if request(port, "/v1/models")[0] == 200:
                return
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    raise RuntimeError(f"Listener did not become ready (process status: {child.poll()})")


def audio_input(wav):
    return {"type": "input_audio", "input_audio": {"format": "wav", "data": base64.b64encode(wav).decode()}}


def sample_audio():
    out = io.BytesIO()
    with wave.open(out, "wb") as writer:
        writer.setparams((1, 2, 16000, 0, "NONE", "not compressed"))
        writer.writeframes(b"".join(round(5000 * math.sin(2 * math.pi * 440 * i / 16000)).to_bytes(
            2, "little", signed=True) for i in range(16000)))
    return out.getvalue()


def check(port):
    vectors = {}
    for name, value in (("text", "A local embedding smoke test."), ("WAV", audio_input(sample_audio()))):
        payload = {"model": MODEL, "input": value}
        status, body = request(port, "/v1/embeddings", payload)
        if name == "text":
            # The router can list models while its first upstream qualification is running.
            until = time.monotonic() + 30
            while (status == 503 and json.loads(body)["error"]["code"] == "no_serving_capacity"
                   and time.monotonic() < until):
                time.sleep(0.25)
                status, body = request(port, "/v1/embeddings", payload)
        if status != 200:
            raise AssertionError(f"{name}: HTTP {status} {body[:300]!r}")
        result = json.loads(body)
        [entry] = result["data"]
        vector = entry["embedding"]
        if (result["model"] != MODEL or entry["index"] != 0 or len(vector) != DIMENSIONS
                or not all(math.isfinite(v) for v in vector) or not any(vector)):
            raise AssertionError(f"{name}: unexpected embedding shape or values")
        vectors[name] = vector
        print(f"{name}: HTTP 200, {DIMENSIONS} finite dimensions")
    if vectors["text"] == vectors["WAV"]:
        raise AssertionError("Text and WAV produced identical vectors")
    status, body = request(port, "/v1/embeddings", {"model": MODEL, "input": audio_input(b"not a WAV")})
    if status != 400:
        raise AssertionError(f"Malformed WAV: expected HTTP 400, got {status} {body[:300]!r}")
    print("Malformed WAV: HTTP 400")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("--router", type=Path, default=ROOT / "target/debug/soulsteads-router")
    args = parser.parse_args()
    router = args.router.resolve(strict=True)
    snapshot = args.snapshot.resolve(strict=True)
    env = {key: value for key, value in os.environ.items() if not key.startswith("SOULSTEADS_ROUTER_DASHBOARD_")}
    env.update(HF_HUB_OFFLINE="1", TRANSFORMERS_OFFLINE="1", CUDA_VISIBLE_DEVICES="", OMP_NUM_THREADS="4")
    with tempfile.TemporaryDirectory(prefix="embeddinggemma2-http-") as temp, ExitStack() as stack:
        directory = Path(temp)
        router_socket = reserve_port(stack)
        sidecar_socket = reserve_port(stack)
        port = router_socket.getsockname()[1]
        sidecar_port = sidecar_socket.getsockname()[1]
        key_file = directory / "smoke.key"
        with open(key_file, "x", opener=lambda path, flags: os.open(path, flags, 0o600)) as stream:
            stream.write(KEY + "\n")
        policy = (ROOT / "config/embeddinggemma2.loopback.example.yaml").read_text()
        for old, new in (("port: 14811", f"port: {port}"), (":14812/v1", f":{sidecar_port}/v1"),
                         ("/absolute/private/path/to/embedding-prototype.key", json.dumps(str(key_file)))):
            if policy.count(old) != 1:
                raise RuntimeError(f"Example config no longer has exactly one {old!r}")
            policy = policy.replace(old, new)
        (directory / "policy.yaml").write_text(policy)
        sidecar_socket.close()
        sidecar = stack.enter_context(service([sys.executable, str(ROOT / "deploy/embeddinggemma2_sidecar.py"),
                                               str(snapshot), "--port", str(sidecar_port)], directory, env))
        ready(sidecar_port, sidecar)
        router_socket.close()
        listener = stack.enter_context(service([str(router), "./policy.yaml"], directory, env))
        ready(port, listener)
        check(port)


if __name__ == "__main__":
    main()
