# Audio embeddings prototype

The opt-in `embeddinggemma-2` alias accepts one inline WAV clip or the existing text input shapes at `POST /v1/embeddings`. This is for creating vectors for audio search, not transcription, speech synthesis, or audio in chat. Other managed embedding aliases keep their existing text API.

```json
{
  "model": "embeddinggemma-2",
  "input": {
    "type": "input_audio",
    "input_audio": {"format": "wav", "data": "<base64 of the WAV file>"}
  }
}
```

The router accepts only canonical PCM WAV: one channel, 16 kHz, signed 16-bit little-endian samples, a 44-byte header, and at most 30 seconds. Send raw base64, not a `data:` URL. Remote URLs, extra WAV chunks, and audio batches are not supported. Convert other formats on the caller side. For example, produce raw PCM with `ffmpeg -i in.wav -ac 1 -ar 16000 -f s16le out.pcm` and write it to a WAV using Python's `wave` module with `setparams((1, 2, 16000, 0, "NONE", "not compressed"))` before writing the frames.

Use [the loopback example](../config/embeddinggemma2.loopback.example.yaml) as a separate config. Provide its dedicated private key file and grant only the prototype alias. Start [the prototype backend](../deploy/embeddinggemma2_sidecar.py) with the local checkpoint directory and `--port 14812`, then start the router with the separate config. No production config changes are needed.

The backend was tested on Python 3.14 with CPU builds of PyTorch 2.12.1 and torchvision 0.27.1, Sentence Transformers 6.3.0, and Transformers 5.27.0. Use the [pinned EmbeddingGemma 2 checkpoint](https://huggingface.co/google/embeddinggemma-2/tree/f9972ac22e696a105c482202646979e33e4b5a1e). The checkpoint's combined processor needs torchvision at startup even when embedding only text and audio.

The router requires one managed, loopback embedding route per audio alias. There is no fallback to a different model. Keep these 768-dimensional vectors in a separate index keyed to the checkpoint revision, preprocessing, and output dimension. Do not mix them with existing Qwen or Hindsight embeddings.

## Verify the local launch

With the sidecar dependencies installed and the verified snapshot available locally, run this from the repository root:

```sh
cargo build --locked
python -B tests/embeddinggemma2_http.py /path/to/verified/snapshot
```

The smoke test starts both listeners on loopback, uses a temporary fixture key, and disables model downloads. It checks that text and canonical PCM WAV each return 768 finite values, and that malformed audio returns HTTP 400. It does not run in CI or download model weights. Pass `--router` to use an existing router binary.
