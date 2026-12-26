# Soulsteads Router key manager

For a new Linux system service, put the mutable verifier store under
`/var/lib/soulsteads/router/` and reference its absolute path from the
`/etc/soulsteads/router/config.yaml` policy. The examples below are for a user installation.

**[Model Router](../README.md)**  /  [All guides](README.md)

`soulsteads-router keys` is a local administrator CLI. It has no HTTP route. A Soulsteads Router
policy can set `key_store: /absolute/path/to/keys.sqlite3` and omit
`credentials` to authenticate inference requests against an in-memory
verifier snapshot. File-backed credentials remain supported; choose one mode.

The CLI requires a mode `0600` SQLite store. A running store-backed service
also requires its parent directory to be mode `0700`; it binds a mode `0600`
`keys.sqlite3.control.sock` there. The store records immutable credential policy and Argon2id
verifiers, never raw keys. `issue` and `rotate` print a raw key once; direct
that output to the client's protected secret file. `list` shows only policy,
status, lifecycle times, and a non-secret key prefix. Successful lifecycle
audit events record the kernel effective UID, credential ID, action,
timestamp, and result.

```sh
# Use an existing private directory; commands below are lifecycle examples,
# not a sequence to run blindly. The binary must be on PATH.
umask 077
STORE="$HOME/.soulsteads/router/keys.sqlite3"
soulsteads-router keys init "$STORE"
soulsteads-router keys issue "$STORE" policy.json > client.key
soulsteads-router keys list "$STORE"
soulsteads-router keys verify "$STORE" < client.key
soulsteads-router keys rotate "$STORE" example-client 600 > replacement.key
# Replace KEY_PREFIX with the nonsecret prefix returned by `keys list`.
soulsteads-router keys revoke-key "$STORE" KEY_PREFIX
soulsteads-router keys revoke-credential "$STORE" example-client
soulsteads-router keys backup "$STORE" "${STORE}.backup"
soulsteads-router keys restore "${STORE}.backup" "${STORE}.restored"
```

`policy.json` contains non-secret policy, for example:

```json
{
  "id": "example-client",
  "aliases": ["local-chat"],
  "class": "interactive",
  "requests_per_minute": 120,
  "burst": 12,
  "max_in_flight": 8,
  "agent_affinity": true,
  "allowed_routes": [],
  "operator": false
}
```

Rotation caps old active key versions to the requested overlap, at most one
hour. Explicitly revoke an old prefix after client migration. `backup` and
`restore` create new files and refuse to overwrite an existing store. The
inference request path performs bounded Argon2 verification on blocking
workers and never reads SQLite. The process reloads verifier snapshots every
second and immediately on a CLI lifecycle change. The CLI receives `ok` only
after the running service swaps the authorization state, so issue, rotation,
and revocation are effective when a successful command returns. The swap also
allocates rate and class capacity for a newly issued policy. When the listener
is running, `issue` validates the proposed store against its active routing
policy before committing. A rejected policy changes neither the store nor
existing access. Offline issuance checks policy shape and expiry; startup
still checks compatibility against the configured routes. A corrupt store or
an independently written invalid policy still closes authentication.

A missing control socket blocks issuance while the listener owns the store.
If the listener cannot acknowledge a submitted operation, the transaction may
already have committed. Inspect the store and service state before retrying.
The listener safely reclaims an owned stale socket after an unclean stop.

## Give one workload access to one model

Use a **new non-operator credential**, not a broader grant on a shared key.
Choose the public alias that clients should send as `model` (`local-chat`
below), not the upstream model ID. Confirm the alias exists in the active
policy. For the denied check, choose a different *existing* alias that has
not been granted to this client. The verifier store must already be
configured; see [setup](SETUP.md#2-prepare-a-private-policy-and-credential)
if the listener currently uses file-backed credentials.

Before choosing a class or concurrency limit, inspect the active store locally:

```sh
STORE="$HOME/.soulsteads/router/keys.sqlite3"
soulsteads-router keys list "$STORE"
```

The JSON rows contain `id`, `enabled`, `policy.class`, and
`policy.max_in_flight`, among other non-secret fields. One credential can
appear in several rows if it has multiple key versions. Keep this output
on the router host; never read or print the raw key files to discover limits.

All active credentials sharing a class must use the **same** `max_in_flight`
limit. If the class already exists, match its current limit; it is a shared
class budget, not an additional per-key grant. Otherwise choose a new class
name with a deliberately bounded budget appropriate for the workload. If
historical rows or your deployment policy leave the active limit unclear,
resolve that locally before issuing. Do not increase another credential's
scope or capacity just to provision this client.

Save this as `report-summarizer.json` in a private working directory. Choose
a unique credential ID and a class appropriate for the workload; the numeric
limits below are illustrative, not a default for existing classes.

```json
{
  "id": "report-summarizer",
  "aliases": ["local-chat"],
  "class": "report-summarizer",
  "requests_per_minute": 30,
  "burst": 4,
  "max_in_flight": 2,
  "agent_affinity": false,
  "allowed_routes": [],
  "operator": false
}
```

Issue the key locally on the router host. Use a fresh destination path; the
subshell refuses to overwrite an existing file. Keep the key in a protected
file or approved secret manager, not Git, chat, command arguments, or logs.

```sh
# Run from a private directory; set STORE to the active verifier database.
STORE="$HOME/.soulsteads/router/keys.sqlite3"
(umask 077; set -C; soulsteads-router keys issue "$STORE" report-summarizer.json > report-summarizer.key)
```

Check that issuance succeeded before using the file. The running listener
rejects a policy whose class has an inconsistent in-flight limit without
creating a credential or changing existing grants. A failed command may
leave an empty, newly created output file; check the exit status and
`keys list`, and do not treat the file as a usable key.

If the command failed after submitting an operation or lost its
acknowledgement, inspect `keys list` and service state before attempting
again; this is distinct from a confirmed policy rejection. When issuing
against a stopped store, the offline shape check does not replace validation
against the active routing policy when the listener starts.

In an OpenAI-compatible client set the base URL to your router's trusted
endpoint including `/v1`, set the model to the alias, and supply the key via
the client's secret setting. To verify the same contract independently, run
this Python 3 smoke check on a trusted connection (HTTPS, local loopback,
or your private Tailnet). It prints status and assertions only, not the key,
prompt response, or client headers.

```sh
export ROUTER_API_BASE='http://127.0.0.1:4011/v1' # Replace with your actual trusted endpoint.
export ROUTER_KEY_FILE="$PWD/report-summarizer.key"
export ROUTER_ALLOWED_MODEL='local-chat'
export ROUTER_DENIED_MODEL='another-existing-alias'
python3 - <<'PYCODE'
import json
import os
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None

base = os.environ["ROUTER_API_BASE"].rstrip("/")
key = Path(os.environ["ROUTER_KEY_FILE"]).read_text().strip()
allowed = os.environ["ROUTER_ALLOWED_MODEL"]
denied = os.environ["ROUTER_DENIED_MODEL"]
if allowed == denied:
    raise SystemExit("Choose a different existing alias for the denied check.")
opener = build_opener(ProxyHandler({}), NoRedirect())

def call(path, body=None):
    req = Request(base + path, None if body is None else json.dumps(body).encode(),
                  {"Authorization": "Bearer " + key, "Content-Type": "application/json"})
    try:
        with opener.open(req, timeout=60) as result:
            return result.status, json.load(result)
    except HTTPError as error:
        with error:
            return error.code, None

status, catalog = call("/models")
if status != 200 or {model["id"] for model in catalog["data"]} != {allowed}:
    raise SystemExit(f"Scoped model listing did not match (HTTP {status}).")
print("Scoped catalog: HTTP 200, only the requested alias")

for alias, expected in [(allowed, 200), (denied, 403)]:
    status, _ = call("/chat/completions", {
        "model": alias,
        "messages": [{"role": "user", "content": "Reply with a short greeting."}],
        "max_tokens": 16,
    })
    if status != expected:
        raise SystemExit(f"Expected HTTP {expected}, got HTTP {status}.")
    print(f"Completion check: HTTP {status}")
PYCODE
```

After the workload is retired, invalidate **all versions** of its credential:

```sh
soulsteads-router keys revoke-credential "$STORE" report-summarizer
```

With the service running, successful acknowledgement means new requests use
the updated authorization state. Repeat the model-list call with the retired
key and expect `401`; check that an unrelated workload key still works. Remove
the retired secret from the client after verification. A lost acknowledgement
is not proof the operation failed; inspect the store and service before retrying.

## Route-policy reload is separate

The key-control socket is not the route-policy control socket. With `key_store`,
`soulsteads-router reload CONFIG.yaml` uses `<key_store>.policy.sock` in the private store
directory. File-key policies use `CONFIG.yaml.policy.sock` and require a private,
writable policy directory. Neither socket is an HTTP API.

Reload validates and atomically publishes a candidate generation. It rejects
changes to listener/credential authority and every ordered route declaration,
including endpoint, capacity, capabilities, enablement, and upstream credentials.
Reload virtual routing policies separately from local-Qwen catalog edits. A
routing-only reload requires the same verifier snapshot as live authentication;
it cannot issue, refresh or revoke keys. See [operations](OPERATIONS.md#reload-policy-or-restart-safely) before
changing a running gateway; key lifecycle acknowledgment does not authorize a
backend or policy migration.
