#!/usr/bin/env python3
"""Loopback-only EmbeddingGemma 2 text/PCM audio prototype."""

import argparse
import base64
import binascii
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import struct
from typing import cast

import numpy as np
from sentence_transformers import SentenceTransformer
import torch

MODEL = "google/embeddinggemma-2"
DIMENSIONS = 768
RATE = 16_000
MAX_PCM = 30 * RATE * 2
MAX_BODY = 2 * 1024 * 1024
PCM_HEADER = b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\x00\x7d\0\0\x02\0\x10\0data"


def audio_sample(value):
    if set(value) != {"type", "input_audio"} or value["type"] != "input_audio":
        raise ValueError
    part = value["input_audio"]
    if not isinstance(part, dict) or set(part) != {"format", "data"} or part["format"] != "wav":
        raise ValueError
    encoded = part["data"]
    if not isinstance(encoded, str) or len(encoded) > ((44 + MAX_PCM + 2) // 3) * 4:
        raise ValueError
    raw = base64.b64decode(encoded, validate=True)
    size = len(raw) - 44
    if (not 2 <= size <= MAX_PCM or size % 2 or raw[:4] != b"RIFF"
            or raw[8:40] != PCM_HEADER or struct.unpack_from("<I", raw, 4)[0] != size + 36
            or struct.unpack_from("<I", raw, 40)[0] != size):
        raise ValueError
    waveform = np.frombuffer(raw, dtype="<i2", offset=44).astype(np.float32) / 32768
    return {"audio": {"array": waveform, "sampling_rate": RATE}}


def parse_request(data):
    if not isinstance(data, dict) or data.get("model") != MODEL:
        raise ValueError
    value = data.get("input")
    encoding = data.get("encoding_format", "float")
    if encoding not in ("float", "base64"):
        raise ValueError
    if isinstance(value, dict):
        return [audio_sample(value)], encoding, None
    texts = [value] if isinstance(value, str) else value
    if not isinstance(texts, list) or not 1 <= len(texts) <= 128 or not all(isinstance(s, str) for s in texts):
        raise ValueError
    return texts, encoding, "SearchQuery"


class EmbeddingServer(HTTPServer):
    def __init__(self, port, model):
        self.model = model
        super().__init__(("127.0.0.1", port), Handler)


class Handler(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(10)
        super().setup()

    def log_message(self, format, *args):
        pass

    def reply(self, code, body):
        raw = json.dumps(body, allow_nan=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if self.path == "/healthz":
            self.reply(200, {"status": "ok"})
        elif self.path == "/v1/models":
            self.reply(200, {"object": "list", "data": [{"id": MODEL, "object": "model"}]})
        else:
            self.reply(404, {})

    def do_POST(self):
        if self.path != "/v1/embeddings":
            self.reply(404, {})
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= MAX_BODY:
                raise ValueError
            values, encoding, prompt = parse_request(json.loads(self.rfile.read(size)))
        except (ValueError, binascii.Error, TypeError, TimeoutError):
            self.reply(400, {"error": {"message": "Invalid embedding input"}})
            return
        try:
            vectors = cast(EmbeddingServer, self.server).model.encode(
                values, prompt_name=prompt, normalize_embeddings=True
            )
            if vectors.shape != (len(values), DIMENSIONS) or not np.isfinite(vectors).all():
                raise ValueError
        except Exception as exc:
            # Log no request bodies or model exception messages, which may include input.
            print(f"Embedding inference failed: {type(exc).__name__}", flush=True)
            self.reply(500, {"error": {"message": "Embedding inference failed"}})
            return
        self.reply(200, {"object": "list", "model": MODEL, "data": [
            {"object": "embedding", "index": index, "embedding": (
                base64.b64encode(vector.astype("<f4").tobytes()).decode()
                if encoding == "base64" else vector.tolist())}
            for index, vector in enumerate(vectors)
        ]})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path, help="local, verified EmbeddingGemma 2 snapshot")
    parser.add_argument("--port", type=int, required=True)
    args = parser.parse_args()
    if not (args.snapshot / "model.safetensors").is_file():
        parser.error("snapshot must contain model.safetensors")
    torch.set_num_threads(2)
    torch.set_num_interop_threads(1)
    model = SentenceTransformer(str(args.snapshot.resolve()), device="cpu", local_files_only=True)
    with EmbeddingServer(args.port, model) as server:
        print(f"Embedding sidecar listening on {server.server_address[1]}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
