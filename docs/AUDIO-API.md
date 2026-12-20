# Speech and transcription routes

**[Model Router](../README.md)**  /  [All guides](README.md)

These routes are separate from audio embeddings and chat. They are opt in: configure one `endpoint: speech` alias and one `endpoint: transcriptions` alias, then explicitly authorize those aliases and their routes for the caller. Each alias points to one managed local, loopback upstream. The router forwards to the upstream's `/v1/audio/...` endpoint using the configured provider model ID, not the client's alias. Do not point an audio alias at the router itself.

Use [the separate listener example](../config/audio.loopback.example.yaml) with an OpenAI-compatible backend such as [Speaches](https://speaches.ai/). The provider must have the configured model IDs available; replace the example IDs if necessary. Set `key_file` to a dedicated private, mode-0600 workload key file for this test listener, or follow the deployment's existing verifier-backed credential provisioning policy. Do not include client or upstream credentials in the example. Run the router with `--check-config` before starting the separate listener. No production listener changes are required for a trial.

## Client contract

- `POST /v1/audio/speech`: JSON with `model`, `input`, and `voice`; optionally `response_format`, `speed`, `instructions`, and `stream_format: audio`. Returns audio bytes with the backend's audio content type. Text is limited to 4,096 characters; the JSON body is limited to 64 KiB. SSE output is not supported.
- `POST /v1/audio/transcriptions`: multipart form with `model` and `file`; optionally `language`, `prompt`, `response_format`, `temperature`, and `stream: false`. Uploads must have a supported audio filename extension. The total multipart body is limited to 25 MiB. The backend picks the actual supported response formats and interprets audio content; the router does not transcode or fetch URLs. Streaming transcription, timestamp-granularity fields, and diarization-specific fields are not supported.
- Both endpoints require bearer authorization. They buffer responses up to 25 MiB; connect and request deadlines apply. No cloud fallback is configured.

```bash
curl --fail-with-body "$ROUTER_URL/v1/audio/speech" \
  -H "Authorization: Bearer $ROUTER_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"local-tts","voice":"af_heart","input":"The local audio router is working.","response_format":"wav"}' \
  --output speech.wav

curl --fail-with-body "$ROUTER_URL/v1/audio/transcriptions" \
  -H "Authorization: Bearer $ROUTER_KEY" \
  -F model=local-stt -F file=@speech.wav -F response_format=json
```
