# Operate the gateway

**[Model Router](../README.md)**  /  [All guides](README.md)

Use this guide after the [setup walkthrough](SETUP.md) succeeds. Commands assume
`soulsteads-router` is on `PATH`; otherwise use `target/release/soulsteads-router` from the checkout.
Set `CONFIG` to the policy used by the **running** listener, not an example or an
old deployment copy.

```sh
CONFIG="$HOME/.soulsteads/router/config.yaml"
```

## Inspect live status

```sh
soulsteads-router status "$CONFIG"
soulsteads-router status "$CONFIG" --json
```

The local CLI reads the running gateway through an owner-only Unix control
socket. It does not need a bearer key, but it must run as an account able to
access that socket and load the policy. File-backed policies require their
policy directory to be private and writable. Verifier-store policies put the
socket in the private store directory.

Without an explicit policy path, `soulsteads-router status` uses `SOULSTEADS_ROUTER_CONFIG`, then
`~/.soulsteads/router/config.yaml` in source builds with the new default.
For a Linux system service use `soulsteads-router status /etc/soulsteads/router/config.yaml`
with the service account (or an administrator authorized to inspect it).
Remote clients can use operator-authenticated HTTP `/status` instead. See the
[setup request example](SETUP.md#4-check-from-another-terminal) for reading a key
from disk without putting its value into command-line arguments.

Status includes route readiness, admission counts, configured credential access,
eligible alias mappings, advisory affinity leases, and upstream attempt shares.
It is operational metadata: do not publish snapshots containing private endpoint
addresses or identifying credential/route names.

### Read-only browser dashboard

For first-run setup, username/password sign-in, and remote access using SSH over
Tailscale, see [Operator console](OPERATOR-CONSOLE.md). The account console runs
on a separate loopback port. The Tailnet inference listener does not serve a web
UI. If the account console is disabled, a loopback-bound inference listener still
serves the legacy dashboard, which reads `/status` with an operator bearer key.

The dashboard is read-only by default. Refresh always fetches status only. A
separately enabled [operator session](OPERATOR-CONSOLE.md#review-and-activate-staged-routing-changes)
can activate routing changes already staged on the host. Route triage
adds search by route/model/state, eligibility filters, per-route capacity and
probe drill-down, and a **Download redacted diagnostics** action. Search **Model
aliases** to see a static alias's endpoint, context limit, route priorities, and
fallback-only routes. This is the active policy catalog, not a client's grants.
Route details show available native backend telemetry separately from the router's
admission limits. Partial and stale samples are labelled; stale measurements are
not presented as current capacity. The eligibility
filter is a snapshot estimate: it treats an enabled route with `state=serving`, a
present model, and `active < limit` as eligible, and marks `active >= limit` as at
capacity. It does not reserve a slot, account for every affinity/physical-backend
interaction, or guarantee that the next request will select that route.

**Endpoint routing policies** render the active routing-policy catalog: per-policy
mode, version, and policy identity; ordered rules with their predicates in evaluation
order; the decision model, its bounded targets and timeout, and the default target.
Each target is expanded to the concrete endpoints it can actually reach — entries
enabled in both the alias and the route catalog — and health dots are joined from
the same status snapshot. A per-credential table shows which credentials hold the
policy alias, so visibility stays distinct from authority. The **Preview rule
evaluation** control evaluates only the deterministic predicates locally in the page:
the router is not contacted, and a user-text predicate is reported as decided
server-side (only keyword counts or regex presence are shown, never the pattern).
Decision prompts are exposed only as their SHA-256 identity. The redacted
diagnostics download is unchanged and still omits all policy content.

The download is built from an explicit allowlist: generic route labels, health and
eligibility states, model-presence booleans, active/limit counts, and bounded probe
stage/outcome/status/latency/age values. It omits route names, model names, endpoint
URLs, physical-route identifiers, credential details, aliases, policy identities,
server telemetry, and usage counters. The raw authenticated `/status` response is
more sensitive than this projection: `src/status.rs::status_payload` includes
endpoint/route metadata, credential identities and aliases, policy identity, and
other operator context. Do not share the raw response. Review even the redacted
download before external sharing because health, capacity, and probe timings remain
operational data. Authentication or refresh failure clears the in-memory key and
loaded status; signing out does the same.

Route attempt counters and traffic shares remain attempts rather than unique client
requests; unavailable source fields remain unavailable rather than being displayed
as zero. Use a trusted same-origin router URL and sign out before leaving a shared
workstation.

### Dashboard and host responsibilities

The legacy dashboard uses operator-authenticated `GET /status`. A status bearer
cannot reload policies or reach the key store. On the account console, only an
opted-in operator session can preview and activate staged routing changes via
`POST /dashboard/routing/reload`. This is not a proxy for either CLI socket.
There is no file upload, credential editor or service restart endpoint.

| Operator domain | Readable contract and dashboard scope | Existing management path and boundary |
| --- | --- | --- |
| Routing and alias policy | The dashboard shows the static alias catalog, a routing-policy summary with hashed decision prompts and counts or presence flags instead of text predicates, and alias grants from the active credentials. The local request-shape preview reports private text predicates as indeterminate and shows shadow defaults separately from advisory rule matches. Neither alias grants nor the preview establish effective endpoint reachability or dispatch (`src/status.rs::status_payload`). | Use the local routing diagnostics to inspect selection. Use the [local reload procedure](#reload-policy-or-restart-safely) for routing policies or, separately, reviewed local-Qwen catalog edits. The status bearer cannot invoke reload. |
| Backend health and slots | `/status` supplies route state, model presence, recent/failed probe fields, and active/limit counts; it also carries `server_metrics` (`src/status.rs::status_payload`). The dashboard drills into health/probes/capacity and deliberately leaves raw endpoint and telemetry fields out of the shareable export. Backend sampling is display-only, not routing evidence or a write path (`src/backend_telemetry.rs`, `docs/OPERATIONS.md#backend-telemetry`). | The router exposes no dashboard writer for backend health, model loading, slots, or backend configuration. Backend-specific administration and any service restart are separate, locally authorized operations; a route-status bearer does not grant them. |
| Live config and reload | The account console can optionally review a redacted diff against the active generation. `soulsteads-router --check-config "$CONFIG"` validates a candidate; it does not activate it (`src/main.rs`, `docs/OPERATIONS.md#reload-policy-or-restart-safely`). | `soulsteads-router reload "$CONFIG"` is the existing narrow local writer. It is not an HTTP endpoint and is not a generic backend-swap facility. Changes outside its documented scope need the owning service's reviewed restart/rollback procedure. |
| Usage | `/status` includes aggregate request/reject/upstream-error counters and per-route lifetime/5-minute attempt counts and shares; `/metrics` serves Prometheus measurements (`src/status.rs`). The page shows status counters and route-attempt shares, not per-client usage or billing. | Read-only only: there is no router writer to change, reset, or delete these counters. Attempts are not unique requests and process-lifetime counters reset at restart. |
| Keys and roles | The authenticated status snapshot contains credential identity/class/operator/alias metadata, but not raw keys (`src/status.rs::status_payload`). The dashboard does not render the credential map or key-store contents. A non-operator client credential is rejected by the status handler. | `soulsteads-router keys` is the separate local lifecycle CLI; the key store/control socket is not an HTTP API (`src/main.rs`, `KEYS.md`). Issue/rotate/revoke/backup/restore operations require that local authority. The dashboard status credential cannot reach them; do not expose the store or return raw key material in a UI. |

To verify a reviewed policy change, note the current generation in the dashboard.
Validate and reload on the service host. Then select **Refresh** and compare the
generation and affected alias entries. A rejected reload leaves the active
generation unchanged, even if the file on disk differs. Do not proxy the local
policy or key-store control sockets through the dashboard.

## Interpret health and traffic

- A backend advertising a model is not yet a serving backend. Soulsteads Router also
  checks readiness and successful serving qualification. Capability declarations
  still require your own exact-backend testing.
- Only eligible managed routes receive new work. Busy or unhealthy backends can
  cause `503`; the configured catalog alone does not prove available capacity.
- A scheduled health check can renew serving qualification early if waiting for
  the next check would leave too little time for discovery, readiness and serving
  before qualification expires at 15 minutes. The configured refresh interval
  still applies. An interval at or above 15 minutes can leave a healthy backend
  ineligible between checks. Occupied backends can also miss renewal.
- Physical admission is shared across adapters for one backend. Passthrough is
  an exception: its requests bypass admission and do not appear as active slots.
- Traffic share means **upstream attempts**, not unique requests, token share,
  or successful completions. The five-minute view is bounded by a 10,000-entry
  recent-attempt buffer; process-lifetime counters reset on restart.
- Affinity is a capacity-tie preference. A lease does not reserve a slot,
  guarantee a warm KV cache, or load/unload a model.

Probe diagnostics show discovery/readiness/serving stage, outcome, age, duration,
and HTTP status when available. They retain the most recent failed observation
even after a successful check and reset on process restart. These checks do not
automatically discover and requalify every modality after a backend upgrade.

## Backend telemetry

Enabled direct local routes are sampled alongside the health poll. Soulsteads Router reads
backend `/metrics` with a five-second timeout and a 1 MiB response cap; adapters
are not scraped again. These measurements are **display-only**, not routing
weights, health evidence, qualification, or additional capacity.

- vLLM and Halogen can provide aggregate prompt/generation counter rates and
  speculative acceptance when suitable series exist. Halogen's draft counters
  can combine draft-head and prompt-lookup proposals; do not label them MTP-only.
- Server-reported throughput is distinct from gateway-computed counter rates
  and is not per-request speed.
- If llama.cpp returns HTTP 501 for `/metrics`, `/slots` can supply slot/activity
  data, not token throughput or speculative acceptance.
- Missing/invalid/reset counters produce unavailable values, not guessed zeros.
  The first sample after restart or scrape failure has no interval rate. With
  no proposed drafts, acceptance is unavailable even in an idle window.
- Samples become stale after three poll intervals. JSON uses `null` for
  unavailable current values; Prometheus omits those values while retaining
  availability/support gauges.

Counters cannot reliably detect every backend restart: if there is no exported
epoch and new counters exceed the prior sample, the restart may be invisible.
There is no persistent telemetry history store. See `src/backend_telemetry.rs`
for supported series and the [request audit](request-audit.md) for per-request
measurement semantics.

## Request deadlines

Managed requests have attempt and total budgets. The default route timeout is
120 seconds; `retry_policy` defaults to `max_attempts: 8` and
`total_seconds: 1800`. Accepted retry bounds are 1–16 attempts and 1–1800 seconds.
Each eligible route is attempted at most once.

`class_timeout_budgets` overrides the attempt and total budget for an
**authenticated credential class**. This example requires a credential whose
class is `interactive`; it is a policy fragment, not a complete configuration:

```yaml
class_timeout_budgets:
  interactive:
    attempt_seconds: 300
    total_seconds: 390
    min_retry_seconds: 120
    first_output_seconds: 120
    stream_idle_seconds: 60
```

Attempt/total limits are hard caps and include response-body consumption. The
optional retry floor stops later attempts when too little total time remains;
it defaults to zero and cannot exceed the attempt budget. Total budget must be
at least the attempt budget and no more than 1800 seconds.

First-output and idle timers are opt-in, positive, and no larger than the attempt
budget. Omitted/null fields disable them. First-output timing begins with the
attempt, including header waiting. Idle timing begins only after validated,
nonempty generated text, reasoning, refusal, or tool-argument progress.
Heartbeats, partial framing, role/name/usage-only events, and empty events are
not progress. Valid terminals can still finish without nonempty output.

Progress timers pause while the downstream consumer suspends delivery; hard
limits do not. Enforcement is pull-driven: a hard deadline reached during
suspension is noticed on the next poll, not by an independent slow-client
watchdog. Before SSE handoff, eligible failures may retry under the remaining
budget. After handoff, failure closes the body with an error, never replays the
request, and cannot change committed HTTP 200 headers. Nonstream requests and
[passthrough aliases](full-passthrough.md) do not use these progress timers.

Choose thresholds from your measured workload. A longer deadline does not make
generation faster. Set client deadlines deliberately, validate configuration,
and use an authorized safe update rather than copying another deployment's
workload budgets.

### Capacity after an unconfirmed transport failure

For managed local Chat and Responses routes, if a request's transport fails
after it may have reached the backend, the router keeps the physical slot
unavailable. A hard timeout ends the HTTP exchange; it does not confirm that
generation stopped. A failure to establish the connection does not hold a slot.
This does not reserve the workload's class permit, so that workload can still
use another backend when routing policy allows it.

The operator status includes a `quarantined` count in each route's status.
Routes that share a physical backend report the same count. It is part of
`active`, not additional capacity, and survives policy reloads. A successful
health probe
does not prove that the abandoned request ended and does not clear the count.
Before restarting the router to clear quarantined slots, verify that the
affected backends have no running or queued work (or stop that work with a
backend-supported operation), and drain the router normally. A process restart
does not cancel work already running on a backend.

## Reload policy or restart safely

```sh
soulsteads-router --check-config "$CONFIG"
soulsteads-router reload "$CONFIG"
```

`--check-config` validates policy and credential material, not live inference.
`reload` asks the running gateway to validate and atomically activate a candidate;
an invalid candidate leaves its active generation unchanged. In-flight requests
retain their policy snapshot and share the same physical admission pool with
new requests.

Use the same config path the service opened. The daemon rereads **its own file**,
not a candidate supplied by the CLI. Keep a private backup before replacing it.
After reload, verify the generation and policy hash in status. If rejected, restore
the file before a future restart. To undo an accepted change, restore the previous
file, check and reload it, then confirm the old hash at a **new** generation.

Make only one kind of change per reload:

- **Virtual routing policies:** edit only `routing_policies`, including rule order,
  defaults, text conditions, versions and local decision-model settings. This works
  with unchanged non-Qwen and cloud catalogs too. A new alias grants no access;
  remove grants separately before deleting an alias. Policy reload cannot pick up
  changes to the live verifier set or enable cloud access for a credential.
- **Local Qwen catalog:** keep routing policies unchanged for reviewed alias,
  priority and matcher edits.

Active [session pins](ROUTING.md#session-pins-memory-only) survive reload. If a
pinned target is no longer eligible, the router refuses the session with HTTP 409
instead of moving it. Shadow mode does not use pins. Switching an existing active
policy to shadow or changing a shadow baseline requires a drained restart, even
for rollback. Promoting shadow to active is allowed; start fresh sessions because
stateful continuations without pins will be refused.

Listener address/port, credential authority, every ordered route declaration,
provider configuration and upstream credential bytes must stay unchanged. Reload cannot add, remove, resize, reorder, enable, disable, or
retarget physical routes. It is not a general-purpose backend swap command.
Credential lifecycle changes use the separate [key manager](KEYS.md).

For changes outside that scope:

1. Preserve the exact policy and binary needed for rollback outside Git.
2. Validate the new policy and check the affected client/backend contract.
3. Drain active work, or get explicit authority for an interrupting restart.
   Do not use a zero slot count as evidence of no passthrough traffic.
4. Replace/restart only the owning service. For the setup guide's optional unit,
   use `systemctl --user restart soulsteads-router.service`.
5. Verify the intended binary/policy, authenticated catalog, route health, and a
   real completion. Verify the restore procedure before migrating more clients.

For the installed user service, inspect `systemctl --user status soulsteads-router.service`
and `journalctl --user -u soulsteads-router.service`. These commands do not establish the
identity or health of an independently installed service with another name.
