# Operator console

**[Model Router](../README.md)**  /  [All guides](README.md)

The operator console listens on loopback, separately from the inference API. Running it is optional. Set `SOULSTEADS_ROUTER_DASHBOARD_PORT` and `SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR` together. Choose a **nonexistent** state directory under a trusted, writable parent for first run. The service creates the private directory and a one-time `setup-code` file; it does not initialize an existing empty directory. If initialized state is damaged, restore it from backup rather than trying to reinitialize it.

## Choose the sign-in method

Set `SOULSTEADS_ROUTER_DASHBOARD_AUTH` to `key`, `password`, or `both` (default). Key onboarding is the default choice in the browser. In `both` mode the browser also lets you create a password, or both credentials at once. Password-only installations remain compatible. The setting controls which methods may be used; it doesn't create credentials for an existing account. Keep at least one of the account's configured methods enabled.

## Browser onboarding

Open `/dashboard` at the console's configured origin, enter the **One-time enrollment code**, and complete setup. If you choose key onboarding, the browser generates the key locally. Save it in your password manager, then select **I saved my key**. Only then does the browser send a verifier to the router. If you leave before confirming, you can start again with the same enrollment code. If the response is lost after confirmation, reload the page: if setup completed, sign in with your saved key. The router never receives the plaintext key during setup. The enrollment code cannot sign in, and the operator key cannot authorize inference. Sign in with the key or configured username/password to receive a browser session. The key can also authenticate a read-only request to the console listener's `/dashboard/status` using an `Authorization: Bearer` header.

## CLI onboarding without a browser

On the router host, run the command as the user that owns the console state, while the console is running:

```sh
soulsteads-router dashboard onboard PORT STATE_DIR/setup-code NEW_KEY_FILE
```

Replace `PORT`, `STATE_DIR`, and `NEW_KEY_FILE` with your values. The command requires `key` or `both` mode and uses the same one-time setup state as the browser. It creates a new mode-0600 key file in a directory you own that is not group- or world-writable. It does not overwrite a file or print the key. It makes the output durable before submitting the verifier, so retain the private file if the HTTP outcome is uncertain. Verify it against the operator console before retrying. Transfer the key to your approved password manager; never put it in Git or chat.

### Open from a local Agent Manager

Set `SOULSTEADS_ROUTER_DASHBOARD_MANAGER_ORIGIN=http://127.0.0.1:PORT` to the
exact Agent Manager origin on the same trusted machine. Keep the Router
console on its own canonical loopback origin and enable console key login.
Store the **Router console operator key**, not an inference key or the
legacy status key, in Manager's Vault and bind it to this dashboard.
The integration is off by default. Router issues tickets only on `launch.sock`
inside its dashboard state directory. Configure that absolute socket path in
Manager. Run both products as the same trusted OS user; the state directory
must be private, and its ancestors must be real directories protected from
replacement by other users. A root-owned sticky directory is allowed. Choose
a short state path within the platform's Unix socket path limit.
Only redemption uses the browser's loopback connection. Do not reverse-proxy
it. Upgrade both products before enabling the integration.

A launch uses the operator key server-side to mint a 20-second, single-use
ticket. Only the configured Manager origin can redeem it for the normal
Router session cookie. No key or ticket goes in a URL. Signing out of Router
ends its session; locking Manager's Vault prevents new launches and does not
sign out an existing Router session.


## Find the backend behind a model alias

Open **Model aliases & endpoints** to see the configured local mappings: client-facing alias → router route → upstream model ID and physical API base URL. Search by alias, route, model ID, or address. Each route shows its priority and whether it is primary, fallback-only, or disabled for that alias. All routes for a matching alias remain visible so you can compare them. For a proxied route, the proxy endpoint is distinct from its configured physical route and endpoint. **Inspect route** shows the same mapping alongside the route's current health and probe results.

These addresses are operator-only configuration, not client grants or proof that a request used an endpoint. Redacted diagnostics still omit them. Native cloud provider targets are shown by provider in routing policies; they do not resolve through this local route catalog.

A previously serving route appears as **stale** when its latest health check or serving qualification expires. For a proxied route, its physical route must also have current serving evidence. The route table and preview use the same health snapshot. The route table shows available capacity separately from health, and **Inspect route** shows the age of the last check and the latest successful qualification.

In **Inspect route**, expand **Why this model?** to see the latest routed managed request that ended on that route in the past five minutes. The receipt shows the actual route decision, health at dispatch, terminal result, timings and reported tokens when available. The configured first hop describes the router's immediate connection. A relay can place the physical backend elsewhere. Use the request ID to correlate the receipt with the request audit. Refresh to read the current snapshot. Receipts are operator-only, held in memory for the active policy generation and omitted from redacted diagnostics.

## Draft changes to backends and model mappings

In a signed-in console, open **Model aliases & endpoints** and choose **Draft model route changes**. Queue an addition or removal, then **Validate route draft** to check the changes together. You can add a basic local chat or embedding backend, attach it to an existing alias, or remove mappings and backend connections. To replace a backend, queue the replacement and its mappings before removing the old ones. The draft does not edit credentials, create aliases, or remove dependencies automatically. Resolve dependencies the validator reports before trying again.

Copy **Validated route changes** and follow the ordered edits on a private copy of your configuration. Run `soulsteads-router --check-config CONFIG.yaml` on the resulting file. Review which backends existing client grants can reach after the change. Use the host's normal activation process: backend changes require a controlled restart; eligible mapping-only changes can use local reload. Draft validation neither contacts the proposed model server nor writes the service configuration. Changing the active policy invalidates the draft; closing the page discards it.

## Visualize and draft routing policies

Open **Routing policies** to compare rules in order, with separate columns for each rule, its match conditions, and its target. Active policies show ordered rules, local judging (if enabled), and the default. Shadow policies serve the default and show rule matches only as advice. Local and cloud decision candidates appear in separate groups. These are configuration paths, not evidence that an individual credential can use a target or that a particular request ran there.

The routing flow is shown first. Expand **Detailed selection order** for the rule table and candidate details. Expand **Preview a request** to change the sample request's credential class, endpoint, size, and features. The preview highlights the configured path for that shape, or the serving baseline in shadow mode. It does not run a model or evaluate private text matches. When a private text condition makes an active path indeterminate, no path is highlighted. Expand **Access & policy details** to see the policy identity and which credentials have the virtual-alias grant. These are not target grants.

In a signed-in operator console session, choose **New routing policy draft**. The visual editor shows the request, ordered rules, model targets and decision/default branch as you work. Change routing mode and default target, add, remove or reorder rules, and choose each destination directly on the diagram. Select **Edit conditions** to reach the detailed rule fields. You can also configure a managed local decision model, its candidate aliases, timeout, and guidance. Switching to Shadow keeps these settings in the export but never calls the model. To remove them, clear **Configure local decision model**. A draft does not create backend connections or credentials.

For an existing policy, **Edit visual draft** pre-fills the current configuration only when the displayed projection can be copied without losing any fields. When the policy uses private matchers, hidden judge guidance or conditions the form cannot represent, **Start replacement draft** instead starts with only the alias. Re-enter everything you want to retain. If a copied policy changes while the draft is open, discard it and open a fresh one before validating.

A new draft cannot replace an existing virtual alias. Use the draft action beside that alias instead. A configuration change invalidates earlier validation. If a selected alias changes provider, review the new provider and confirm it before validating again.

Use **Preview draft** to inspect the draft's rule order and test a request shape without sending it to the router. **Validate draft** checks the definition against the current router configuration. It does not run a judge or a provider, prove reachability or model quality, or change the router. After validation, copy the JSON fragment or select **Download YAML**. Merge the single entry into `routing_policies` in your YAML policy rather than adding a second key or replacing the whole mapping. Review the [routing and cloud grant rules](ROUTING.md), run `soulsteads-router --check-config CONFIG.yaml`, and use [local reload](OPERATIONS.md#reload-policy-or-restart-safely) for routing-only changes, or a controlled restart for changes outside reload limits. Drafts are kept only in the current page; save the fragment before closing or reloading it. Treat it as private if you entered private matchers or guidance.

## Review and activate staged routing changes

The service owner can enable `SOULSTEADS_ROUTER_DASHBOARD_ROUTING_RELOAD=1`
when starting the account console. Leave it unset or `0` for read-only operation.
This grants **every signed-in account session** the ability to activate already
staged routing changes. Use only on a trusted operator origin. Status bearer
requests and the legacy inference dashboard cannot do this.

1. Keep a private copy of the current file. Stage the validated change at the
   service's existing config path (regular file, not a symlink, up to 4 MiB).
   The disk file is also the next startup configuration, even if you never
   activate it. Avoid concurrent file edits. Do not stage unreviewed changes.
2. In **Routing policies**, select **Review staged changes**. Compare the active
   and staged maps. Review private text rules and decision guidance in the file;
   these stay redacted. This validates configuration, not backend readiness,
   per-request authorization or model quality. No inference request is sent.
3. Choose **Activate reviewed changes** within two minutes. Only the latest
   review is valid, in the same session, for the reviewed file bytes, live
   generation and authentication state. The page checks the new generation and
   policy hash against fresh status. On an uncertain result, refresh and check
   before retrying. No automatic retry or service restart occurs.
4. For rollback, stage the backup and repeat review and activation, subject to
   the [same reload limits](OPERATIONS.md#reload-policy-or-restart-safely).
   Dismissing a review or a failed reload does **not** restore the file.

## Private HTTPS or SSH access

For a private TLS reverse proxy, set `SOULSTEADS_ROUTER_DASHBOARD_ORIGIN` to its exact canonical HTTPS origin (for example `https://router.example.internal`, without a trailing slash). Use the same setting for the host-local onboarding CLI. The console stays on loopback, validates the actual `Host` and, for writes, `Origin` headers, and issues `Secure`, `HttpOnly`, `SameSite=Strict` cookies. Do not expose this listener directly or enable access from public networks.

Restrict access at the proxy to the intended private network. Preserve the configured `Host` and forward the **client's** `Origin` unchanged; do not synthesize it from the proxy configuration. Forward only the console routes (`/`, `/dashboard`, `/dashboard/auth-options`, `/dashboard/setup`, `/dashboard/setup/key`, `/dashboard/login`, `/dashboard/login/key`, `/dashboard/logout`, `/dashboard/status`, `/dashboard/routing/validate`) and its dashboard CSS, JavaScript, and favicon. Do not proxy inference routes to the console or leave alternate static versions of its login assets in front of it. Disable caching and do not log credential headers, bodies, or setup responses. The inference listener and the legacy inference registry are not changed by these settings.

**Optional routing reload:** Only if `SOULSTEADS_ROUTER_DASHBOARD_ROUTING_RELOAD=1` is enabled and remote activation is intended, also forward exactly `POST /dashboard/routing/reload` for both review and activation. Preserve the session cookie, `Host` and original `Origin` as above. Do not log request or response bodies, retry activation automatically, or allow a wildcard under `/dashboard/routing/`. Otherwise keep this endpoint blocked.

**Model route drafts:** To allow validation through the proxy, forward exactly `POST /dashboard/catalog/validate` with the session cookie, `Host` and original `Origin`. It does not stage or activate changes. Do not log draft request or response bodies.

Without a private HTTPS proxy, leave the origin unset and use SSH local port forwarding instead:

```sh
ssh -o ExitOnForwardFailure=yes -N -L 4012:127.0.0.1:4012 router-host
```

Visit `http://127.0.0.1:4012/dashboard`. If the console uses a different port, use that port on both sides of the tunnel so the host check matches.
