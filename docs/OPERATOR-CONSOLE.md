# Operator console

**[Model Router](../README.md)**  /  [All guides](README.md)

The operator console listens on loopback, separately from the inference API. Running it is optional. Set `SOULSTEADS_ROUTER_DASHBOARD_PORT` and `SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR` together. Choose a **nonexistent** state directory under a trusted, writable parent for first run. The service creates the private directory and a one-time `setup-code` file; it does not initialize an existing empty directory. If initialized state is damaged, restore it from backup rather than trying to reinitialize it.

## Choose the sign-in method

Set `SOULSTEADS_ROUTER_DASHBOARD_AUTH` to `key`, `password`, or `both` (default). Key onboarding is the default choice in the browser. In `both` mode the browser also lets you create a password, or both credentials at once. Password-only installations remain compatible. The setting controls which methods may be used; it doesn't create credentials for an existing account. Keep at least one of the account's configured methods enabled.

## Browser onboarding

Open `/dashboard` at the console's configured origin, enter the one-time setup code, and complete setup. If you choose key onboarding, the browser generates the key locally. Save it in your password manager, then select **I saved my key**. Only then does the browser send a verifier to the router. If you leave before confirming, you can start again with the same setup code. If the response is lost after confirmation, reload the page: if setup completed, sign in with your saved key. The router never receives the plaintext key during setup. The setup code cannot sign in, and the operator key cannot authorize inference. Sign in with the key or configured username/password to receive a browser session. The key can also authenticate a read-only request to the console listener's `/dashboard/status` using an `Authorization: Bearer` header.

## Design a route without changing live traffic

Open **Routing policies → Build a routing policy**. Give the new virtual alias a
unique name and add optional rules in priority order. For example, route tool
requests to a capable local alias, then choose **Ask a local decision model**
for unmatched requests. Select a managed local chat alias as the decision model,
check the local and cloud candidates, and describe when the extra cost of cloud
is justified. Alternatively, select a fixed default or reject unmatched requests.
Shadow mode serves the default for every request and never calls a decision model.

The map highlights the simulated path for a new request. It does not send a
prompt, predict the model's choice, check grants, or reserve capacity. A private
text match can be indeterminate. The editor creates **new** policies over existing
aliases; it does not edit physical servers or reconstruct redacted text rules.
The draft survives a status refresh in this tab, not sign-out or page reload.

**Download YAML** includes your guidance. Keep it private. Merge the alias into
`routing_policies` in a candidate configuration (do not duplicate the top-level
key). Check [routing permissions and limits](ROUTING.md): a workload needs the
virtual alias, judge, targets and routes, and cloud requires separate opt-in.
Run `soulsteads-router --check-config candidate.yaml` and review the result
before a controlled restart. The dashboard cannot grant access or apply a draft.

## CLI onboarding without a browser

On the router host, run the command as the user that owns the console state, while the console is running:

```sh
soulsteads-router dashboard onboard PORT STATE_DIR/setup-code NEW_KEY_FILE
```

Replace `PORT`, `STATE_DIR`, and `NEW_KEY_FILE` with your values. The command requires `key` or `both` mode and uses the same one-time setup state as the browser. It creates a new mode-0600 key file in a directory you own that is not group- or world-writable. It does not overwrite a file or print the key. It makes the output durable before submitting the verifier, so retain the private file if the HTTP outcome is uncertain. Verify it against the operator console before retrying. Transfer the key to your approved password manager; never put it in Git or chat.

## Private HTTPS or SSH access

For a private TLS reverse proxy, set `SOULSTEADS_ROUTER_DASHBOARD_ORIGIN` to its exact canonical HTTPS origin (for example `https://router.example.internal`, without a trailing slash). Use the same setting for the host-local onboarding CLI. The console stays on loopback, validates the actual `Host` and, for writes, `Origin` headers, and issues `Secure`, `HttpOnly`, `SameSite=Strict` cookies. Do not expose this listener directly or enable access from public networks.

Restrict access at the proxy to the intended private network. Preserve the configured `Host` and forward the **client's** `Origin` unchanged; do not synthesize it from the proxy configuration. Forward only the console routes (`/`, `/dashboard`, `/dashboard/auth-options`, `/dashboard/setup`, `/dashboard/setup/key`, `/dashboard/login`, `/dashboard/login/key`, `/dashboard/logout`, `/dashboard/status`) and its dashboard CSS, JavaScript, and favicon. Do not proxy inference routes to the console or leave alternate static versions of its login assets in front of it. Disable caching and do not log credential headers, bodies, or setup responses. The inference listener and the legacy inference registry are not changed by these settings.

Without a private HTTPS proxy, leave the origin unset and use SSH local port forwarding instead:

```sh
ssh -o ExitOnForwardFailure=yes -N -L 4012:127.0.0.1:4012 router-host
```

Visit `http://127.0.0.1:4012/dashboard`. If the console uses a different port, use that port on both sides of the tunnel so the host check matches.
