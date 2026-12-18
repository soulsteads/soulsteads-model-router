# Architecture

**[Model Router](../README.md)**  /  [All guides](README.md)

Soulsteads Model Router is an authenticated OpenAI-compatible gateway in front of separately operated inference servers. It exposes configured aliases, evaluates requests against the selected alias and credential, and forwards eligible work to configured upstream routes. It does not host models, load them, or own the underlying inference servers and their global capacity.

## Dispatch modes and configuration authority

The policy loaded by [`config.rs`](../src/config.rs) describes credentials, aliases, routes, capability declarations, limits, and optional routing policies. An alias is the client-facing model name; a route is a configured upstream mapping. The router uses this configuration to decide what a caller may request and where an eligible managed request may go. It does not let request bodies choose arbitrary upstream URLs or credentials.

```mermaid
flowchart TD
    C[OpenAI-compatible client] --> G[HTTP service and authentication]
    G --> A[Authenticate and check requested alias]
    A --> M[Managed handlers]
    M --> R[Validation, admission, and route selection]
    R --> U[Configured inference upstream]
    A --> P[Explicit passthrough alias]
    P -->|authorized route only| U
    A --> N[Optional provider-specific adapters]
    M -->|policy-selected provider| N
    N --> X[Configured Codex or Copilot service]
    O[Operator policy and status controls] --> G
```

The managed path is implemented by [`handlers.rs`](../src/handlers.rs), [`validation.rs`](../src/validation.rs), and [`request_validation.rs`](../src/request_validation.rs). It authenticates, applies workload-class capacity, authorizes the alias, validates the endpoint and request shape, computes required capabilities/context, and invokes [`routing.rs`](../src/routing.rs). Routes are eligible only when enabled, authorized, compatible with the request, and ready under their health, qualification, cooldown, and available-capacity state. [`state.rs`](../src/state.rs) holds process-local observations and admission structures. A physical route's capacity is shared with declared adapters inside this process; it is not a claim about other router instances or direct traffic to the backend.

Permissions, routing, admission, and affinity are distinct. A credential's alias and allowed-route grants determine which models and routes it can request. The Codex and Copilot adapters additionally require explicit cloud permission and their own provider eligibility checks. Routing policies may choose among already authorized concrete aliases; they do not grant access or prove backend support. Admission obtains class and physical-route permits. Advisory affinity can preserve a route preference, but does not reserve GPU capacity, extend a permit, or create additional slots. See [routing policies](ROUTING.md), [compatibility limits](COMPATIBILITY.md), and the source boundaries in [development](DEVELOPMENT.md).

## Managed request and stream lifecycle

For a managed Chat Completions or Responses request, the HTTP entry point authenticates the bearer credential and checks the requested alias. The managed handler applies its rate and workload-class limits. If a virtual alias was requested, its policy selects an authorized concrete alias. On the managed inference path, the handler then validates the request for that alias, and the selector ranks eligible routes and obtains a route permit. [`upstream.rs`](../src/upstream.rs) sends to the configured backend under the managed retry and deadline rules. Optional [Codex](CODEX.md) and [Copilot](COPILOT.md) adapters have their own endpoint and access rules; they are not automatic fallbacks.

```mermaid
flowchart TD
    Q[Request] --> K[Authenticate credential]
    K --> L[Authorize alias and route grants]
    L --> C[Apply rate and workload-class limits]
    C --> T[Optional policy selects concrete alias]
    T --> V[Validate request for concrete alias]
    V --> E[Select an eligible authorized route]
    E --> P[Acquire physical route permit]
    P --> U[Configured upstream attempt]
    U -->|JSON completion| N[Normalize response and release permits]
    U -->|SSE stream| S[Validate and relay stream]
    S --> Z[Terminal, failure, or disconnect releases permits]
```

Streaming retains the owned permits while the validated SSE body is relayed; terminal completion, stream failure, or client disconnect releases them. Retry eligibility is reconsidered for each candidate before response exposure. Once a stream has been handed to the client, the router cannot replace a committed HTTP response with another attempt. The [operations guide](OPERATIONS.md) details status, retry budgets, health, and reload behavior; [`sse.rs`](../src/sse.rs) and [`upstream.rs`](../src/upstream.rs) contain the stream and upstream lifecycle mechanics.

Full passthrough is deliberately a different branch, not relaxed managed routing. An alias must explicitly name one `passthrough_route`. The router still authenticates the caller, checks alias/route and endpoint authorization, rewrites the configured backend model, separates credentials, and filters transport-sensitive headers. It then forwards the response without interpreting it. As documented in [full passthrough](full-passthrough.md), this branch bypasses managed body/context/capability checks, workload and physical admission, qualification/cooldown gating, gateway deadlines, retries, and response validation. It should not be read as a general tunnel or evidence that the backend can safely handle a request.

The service remains a control point rather than an inference owner. [`main.rs`](../src/main.rs) wires HTTP routes; [`config.rs`](../src/config.rs) constrains what may be configured; [`passthrough.rs`](../src/passthrough.rs) owns the entry-point dispatch and opt-in forwarding contract; and the [request audit guide](request-audit.md) explains the observability boundary. For route and backend behavior, consult the policy and the separately managed upstream—not the router alone.