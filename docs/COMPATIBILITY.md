# Compatibility and limits

**[Model Router](../README.md)**  /  [All guides](README.md)

Soulsteads Model Router exposes an OpenAI-compatible subset, not every OpenAI
feature. Capabilities belong to the exact backend model, server version, and
endpoint you have tested. A shared model-family name or a successful
`/v1/models` request does not prove tools, structured output, or image support.

This page describes **managed routing**. Opt-in
[passthrough](full-passthrough.md) bypasses many of these checks and limits.

## Platform and network

- The implementation uses Unix control sockets and Unix file permissions;
  the setup guide targets Linux.
- The default listener must bind an explicit, assigned Tailnet IPv4 address in
  `100.64.0.0/10`. Explicit `listener_mode: loopback` permits numeric IPv4/IPv6
  loopback for same-host clients with the same authentication requirements. LAN
  and wildcard binds remain rejected.
- Optional `listener_mode: tailscale` on Linux checks that the running host
  Tailscale client owns the configured IPv4 address and binds to `tailscale0`.
  It retains the same bearer authentication and works with the host-client
  architecture for either controller; see [setup](SETUP.md#verify-an-existing-tailscale-or-headscale-node-on-linux).
- Port `4001` is reserved by the current validator.
- Local upstreams use literal loopback or private IPv4 addresses, not DNS names.
- The gateway serves HTTP without built-in TLS. Keep it on a protected network;
  it is not an internet-facing authentication or TLS termination service.

These are current implementation constraints, not requirements to replace your
existing gateway or change your network. Models run in separately managed
inference servers; Soulsteads Router does not load/unload models or control their KV cache.

## HTTP endpoints

Every supported endpoint listed below requires a bearer credential, with one exception: the unsupported `GET /v1/responses` stub returns `501` before any authentication. Inference and catalog access are
filtered by that credential's policy. Operator access is additionally required
for `/healthz`, `/status`, and `/metrics`.

- `GET /v1/models`: authorized configured aliases. Local aliases carry context metadata; routing-policy aliases and native Copilot/Codex entries carry only `model_info` without context limits. Decision aliases advertise OpenAI chat and Responses support and carry `model_info.max_request_bytes`.
- `POST /v1/chat/completions`: managed chat and eligible inline-image requests.
- `POST /v1/responses`: bounded text Responses requests.
- `POST /v1/embeddings`: separate embedding-mode aliases.
- Both OpenAI text endpoints accept [decision aliases](ROUTING.md#external-decision-models) with text input, a yes-or-no answer or strict structured output, and optional streaming of the validated decision.
- `POST /v1/systemone`: [native decision access](ROUTING.md#native-system-one-access) for provider-formatted answers.
- `GET /healthz`, `/status`, `/metrics`: operator health, state, and metrics.

`GET /v1/responses` (the Responses WebSocket upgrade) returns `501
unsupported_endpoint` without requiring a credential; there is no WebSocket transport and no `/v1/messages`
(Anthropic Messages) endpoint. Router-generated HTTP error bodies use one shape,
`{"error":{"message","type","code"}}`, with a stable `code`; `type` is always
`invalid_request_error`, including for authentication, rate-limit and server
errors, so clients must branch on HTTP status and `code`. `429` and `503` carry
`Retry-After: 2`. Check whether your client supports these transport and error
contracts before switching endpoints.

The alias is the client-facing model name. Managed chat, Responses, and
embeddings normalize model identity to that alias. OpenAI decision responses
use the alias in `model`. The native System One endpoint returns it in the
`X-Soulsteads-Router-Model` header. When a provider reports a model, it
must match the configured upstream ID.
Caller authorization is never forwarded; upstream credentials are separate
private route configuration.

## Supported request shapes

### Chat Completions

Text, bounded function tools, tool-result continuation, and streamed tool calls
are supported on capable routes. Structured output supports `json_schema` and
`json_object` only when declared on the alias and selected route.
Managed non-streaming Chat preserves a nonempty assistant `refusal` when
`content` is omitted or `null`. Clients can send that message back as assistant
history without adding text content.

Managed Chat accepts `reasoning` as an alias for `reasoning_content` on
assistant messages. The value must be a string or `null`. If both fields are
present, their values must match. Only `reasoning_content` is forwarded.
Non-null reasoning remains continuation state for virtual aliases, regardless
of which spelling the client sends.

Chat model arguments can appear at the top level or inside `extra_body`, which
is flattened before forwarding. Bounded extra model arguments are left for the
upstream to interpret; forwarding is not a guarantee it supports them. Requests
cannot choose an upstream URL, credential, provider, or backend override.

### Responses

Bounded text input, function tools, stateless function-call/result continuation,
and streaming are supported on capable routes. Structured Responses output
requires the endpoint-specific `responses_json_schema` or
`responses_json_object` capability; chat format support alone is insufficient.

Stateful continuation with `previous_response_id` or `conversation` is rejected.
Responses image input, audio, and video are not supported by the managed path.
Codex CLI bookkeeping (`client_metadata`, `prompt_cache_key`, encrypted-reasoning `include`), opaque reasoning items and freeform custom tools are handled on local routes as described in [routing](ROUTING.md#local-responses-compatibility-for-codex-cli); developer `additional_tools` catalogs and one namespace level are supported. Shell/MCP execution-history items and other unsupported hosted items are refused with `unsupported_input_item`.

### Images

Only Chat Completions on explicitly image-capable routes accepts images:

- inline PNG, JPEG, or WebP `data:*;base64,` URLs;
- at most four images per request and 1 MiB decoded per image;
- 16,384 context tokens reserved per image.

Remote image URLs are rejected to prevent backend fetches. Soulsteads Router preserves
accepted content parts and never falls back from an image request to a text-only
route. Verify image behavior on each exact backend before declaring it capable.

### Embeddings

Embedding aliases declare `endpoint: embedding` and use `/v1/embeddings`, not the
chat endpoint. `float` and `base64` output formats are supported when the
selected backend can serve them. The response must have one unique index per
input and consistent, nonempty, finite vectors.

For valid upstream replies, Router fills in missing `object` tags (`list` for
the response and `embedding` for each result). Incorrect tags still count as an
invalid reply and can trigger failover.

Router preserves omitted `usage` rather than inventing token counts. If your
OpenAI Python client reads `usage` or enables strict response validation, choose
an embedding backend that returns both `usage.prompt_tokens` and
`usage.total_tokens` as nonnegative integers. Malformed `usage` can trigger
failover, but omitted `usage` does not.

## Context, capacity, and failure behavior

- Configure total context ceilings for both alias and route. Admission accounts
  for the prompt and completion reserve. Chat can use a checksum-pinned tokenizer;
  unverified templates use a conservative byte-based fallback.
- Embedding context uses a byte-based estimate, not a verified embedding-model
  tokenizer contract. Do not treat the configured estimate as proof that an
  upstream token limit cannot be exceeded.
- Managed inference request bodies are limited to 8 MiB. Nonstream upstream
  JSON reads are capped at 16 MiB, and parsed SSE events at 1 MiB.
- Physical capacity is shared across a direct route and its declared adapter.
  Alias priorities and advisory affinity leases do not create more slots.
  Admission and leases are process-local: another gateway instance or direct
  backend traffic does not share these counters. Coordinate those limits
  separately rather than treating one process's view as a global GPU cap.
- Retry eligibility is rechecked for each distinct attempted route. Retryable
  upstream failures may fail over before response exposure. Client errors and
  exposed stream failures are not replayed.
- A valid terminal closes the upstream and releases admission. A failure after
  SSE handoff closes the body with an error; the committed HTTP status cannot
  change. A client must handle incomplete streams, even after HTTP 200.
- Expiry of an affinity lease does not cancel requests, release their permits,
  unload a model, or guarantee cache retention.

The default retry policy is at most eight attempts over 1,800 total seconds;
route and class deadlines can shorten this. Choose client deadlines with those
budgets in mind. See [operations](OPERATIONS.md#request-deadlines).

### Managed context-budget errors

When a managed Chat Completions or Responses request fails the serving alias's
context check, the router returns HTTP 400 with
`error.type: invalid_request_error` and `error.code: context_length_exceeded`.
The error includes the following fields:

- `model`: the configured alias whose budget was checked.
- `context_limit`: that alias's total context limit, in tokens.
- `reserved_output_tokens`: the requested or default output reserve.
- `estimated_input_tokens`: the input charge used by the router, including
  any applicable framing and modality allowances. This is not upstream usage.
- `count_method`: `tokenizer_estimate` or `conservative_bytes`. Both are estimates;
  neither guarantees that the upstream applies the same template or token count.
- `reason`: `input_and_output_exceed_limit`, `output_reserve_exceeds_limit`, or
  `zero_output_reserve`. The last two are reserve checks. They return `null` for
  `estimated_input_tokens` and `count_method` because no input was counted.

For a combined overflow, shorten or compact the conversation or lower the
requested output reserve before retrying. If the reserve alone exceeds the
limit, lower the reserve; shortening the conversation alone cannot help. The
router does not change the conversation or the requested output reserve to make
it fit. This contract does not cover virtual routing policies that fail to
select a target, passthrough, or upstream-generated errors. For operator
correlation, use the [request audit](request-audit.md) and the response's
`x-request-id`.

See [observed client/backend qualification](QUALIFICATION.md) for actual tested
versions and failures; supported schema does not imply native-client compatibility.

## Validate your deployment

Start with the text-only [example policy](../config/soulsteads-router.example.yaml) and
[setup guide](SETUP.md). Add capabilities only after testing the exact request
shapes your clients use, including streaming, tools, schema handling, deadlines,
and cancellation. Do not silently move unrelated cloud-provider traffic or
fallback chains to this local-model endpoint.

`src/config.rs`, `src/request_validation.rs`, `src/validation.rs`, and
`src/embedding_context.rs` define the current schema and validation boundaries.
The [development guide](DEVELOPMENT.md) lists isolated tests and known limits;
passing mocks alone does not qualify every backend version or sustained workload.
