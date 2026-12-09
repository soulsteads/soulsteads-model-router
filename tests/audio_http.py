#!/usr/bin/env python3
"""Exercise speech and transcription through the real router and a loopback upstream."""

import argparse
import contextlib
import email.policy
import email.parser
import http.client
import io
import json
import os
from pathlib import Path
import queue
import re
import signal
import socket
import subprocess
import tempfile
import threading
import time
import unittest
import wave
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/debug/soulsteads-router"
CLIENT = "audio-fixture-client-not-a-secret"
LIMITED = "audio-fixture-speech-only-not-a-secret"
UPSTREAM = "fixture-asr-key-not-a-secret"
BOUNDARY = "fixture-audio-boundary"
SPEECH = "/v1/audio/speech"
TRANSCRIBE = "/v1/audio/transcriptions"
SPEECH_MODEL = "speaches-ai/Kokoro-82M-v1.0-ONNX"
TRANSCRIBE_MODEL = "Systran/faster-whisper-small"


def wav_bytes():
    out = io.BytesIO()
    with wave.open(out, "wb") as audio:
        audio.setparams((1, 2, 16000, 4, "NONE", "not compressed"))
        audio.writeframes(b"\x00\x00\x08\x10\r\n\x00\xff")
    return out.getvalue()


WAV = wav_bytes()


def transcription_body(alias, language="en"):
    body = bytearray()
    for field, val in (("model", alias), ("language", language)):
        body += (f"--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n"
                 f"{val}\r\n").encode()
    body += (f"--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.wav\"\r\n"
             "Content-Type: audio/wav\r\n\r\n").encode()
    body += WAV + f"\r\n--{BOUNDARY}--\r\n".encode()
    return bytes(body)


class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, mime, data):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply(200, "application/json", json.dumps({"data": [{"id": SPEECH_MODEL}, {"id": TRANSCRIBE_MODEL}]}).encode())

    def do_POST(self):
        self.connection.settimeout(3)
        data = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path in (SPEECH, TRANSCRIBE):
            self.server.calls.put((self.path, self.headers["Content-Type"], self.headers.get("Authorization"), data))
        if self.path == SPEECH:
            invalid = json.loads(data)["input"] == "bad upstream"
            self.reply(200, "application/json" if invalid else "audio/wav", b'{}' if invalid else WAV)
        elif self.path == TRANSCRIBE:
            malformed = b"invalid-language" in data
            self.reply(200, "application/json", b'{"text":17}' if malformed else b'{"text":"fixture transcript"}')
        else:
            self.reply(404, "application/json", b"{}")


class AudioHTTP(unittest.TestCase):
    def request(self, path, *, kind=None, data=None, key=None):
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)) as conn:
            headers = {}
            if key is not None:
                headers["Authorization"] = f"Bearer {key}"
            if kind:
                headers["Content-Type"] = kind
            conn.request("POST" if data is not None else "GET", path, data, headers)
            response = conn.getresponse()
            return response.status, response.getheader("Content-Type"), response.read()

    def test_audio_through_router(self):
        with (tempfile.TemporaryDirectory(prefix="router-audio-http-") as tmp,
              ThreadingHTTPServer(("127.0.0.1", 0), Upstream) as upstream):
            here = Path(tmp)
            upstream.calls = queue.Queue()
            for name, value in (("client", CLIENT), ("limited", LIMITED), ("asr-upstream", UPSTREAM)):
                target = here / name
                target.write_text(value + "\n")
                target.chmod(0o600)
            with socket.socket() as reserve:
                reserve.bind(("127.0.0.1", 0))
                self.port = reserve.getsockname()[1]
            config = (ROOT / "config/audio.loopback.example.yaml").read_text()
            config = config.replace("port: 14821", f"port: {self.port}")
            config = config.replace(":14822/v1", f":{upstream.server_port}/v1")
            config = config.replace("/absolute/private/path/to/voice-client.key", json.dumps(str(here / "client")))
            aliases = re.findall(r"(?m)^  ([\w-]+):\n    endpoint: (speech|transcriptions)$", config)
            speech_alias, stt_alias = ({v: k for k, v in aliases}[role] for role in ("speech", "transcriptions"))
            limited = (f"  - name: audio-fixture-limited\n    key_file: {json.dumps(str(here / 'limited'))}\n"
                       f"    aliases: [{speech_alias}]\n    class: test\n")
            config = config.replace("routes:\n", limited + "routes:\n", 1)
            config = config.replace(f"    model: {TRANSCRIBE_MODEL}\n", f"    model: {TRANSCRIBE_MODEL}\n"
                                    f"    credential_file: {json.dumps(str(here / 'asr-upstream'))}\n")
            policy = here / "policy.yaml"
            policy.write_text(config)
            worker = threading.Thread(target=upstream.serve_forever, daemon=True)
            worker.start()
            with (here / "router.log").open("wb") as log:
                env = {k: v for k, v in os.environ.items() if not k.startswith("SOULSTEADS_ROUTER_DASHBOARD_")}
                child = subprocess.Popen([str(BINARY), "./policy.yaml"], cwd=here, env=env, stdout=log, stderr=log)
                try:
                    self.wait_for_router(child, here / "router.log")
                    self.check_routes(upstream.calls, speech_alias, stt_alias)
                finally:
                    if child.poll() is None:
                        child.send_signal(signal.SIGINT)
                        try:
                            child.wait(5)
                        except subprocess.TimeoutExpired:
                            child.kill()
                            child.wait(5)
                    upstream.shutdown()
                    worker.join(timeout=5)

    def wait_for_router(self, child, log):
        until = time.monotonic() + 10
        while time.monotonic() < until and child.poll() is None:
            try:
                if self.request("/v1/models", key=CLIENT)[0] == 200:
                    return
            except OSError:
                pass
            time.sleep(0.05)
        self.fail(f"Router did not start correctly:\n{log.read_text(errors='replace')}")

    def check_routes(self, calls, speech_alias, stt_alias):
        def speech_payload(text):
            return json.dumps({"model": speech_alias, "input": text, "voice": "af_sky", "response_format": "wav"}).encode()

        speech_kind = "application/json"
        stt_kind = f"multipart/form-data; boundary={BOUNDARY}"
        stt = transcription_body(stt_alias)
        for path, kind, data in ((SPEECH, speech_kind, speech_payload("test fixture")), (TRANSCRIBE, stt_kind, stt)):
            for key in (None, "not-an-allowed-key"):
                self.assertEqual(self.request(path, kind=kind, data=data, key=key)[0], 401)
        self.assertEqual(self.request(TRANSCRIBE, kind=stt_kind, data=stt, key=LIMITED)[0], 403)
        self.assertTrue(calls.empty(), "Unauthorized POST arrived at the audio upstream")

        self.assertEqual(self.request(SPEECH, kind=speech_kind, data=speech_payload("test fixture"), key=CLIENT), (200, "audio/wav", WAV))
        path, mime, auth, data = calls.get_nowait()
        self.assertEqual((path, mime, auth), (SPEECH, "application/json", None))
        self.assertEqual(json.loads(data), {"model": SPEECH_MODEL, "input": "test fixture", "voice": "af_sky", "response_format": "wav"})

        status, _, body = self.request(TRANSCRIBE, kind=stt_kind, data=stt, key=CLIENT)
        self.assertEqual((status, json.loads(body)), (200, {"text": "fixture transcript"}))
        path, mime, auth, data = calls.get_nowait()
        self.assertEqual((path, auth), (TRANSCRIBE, f"Bearer {UPSTREAM}"))
        parts = email.parser.BytesParser(policy=email.policy.default).parsebytes(f"Content-Type: {mime}\r\n\r\n".encode() + data)
        values = {p.get_param("name", header="content-disposition"): p.get_payload(decode=True) for p in parts.iter_parts()}
        self.assertEqual(values, {"model": TRANSCRIBE_MODEL.encode(), "language": b"en", "file": WAV})

        self.assertEqual(self.request(SPEECH, kind=speech_kind, data=speech_payload("bad upstream"), key=CLIENT)[0], 502)
        self.assertEqual(self.request(TRANSCRIBE, kind=stt_kind, data=transcription_body(stt_alias, "invalid-language"), key=CLIENT)[0], 502)
        self.assertEqual([calls.get_nowait()[0], calls.get_nowait()[0]], [SPEECH, TRANSCRIBE])
        self.assertTrue(calls.empty())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--router", type=Path, default=BINARY)
    BINARY = parser.parse_args().router.resolve(strict=True)
    unittest.main(argv=[__file__], verbosity=2)
