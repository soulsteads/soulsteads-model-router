# Operator console

The account-based dashboard listens only on `127.0.0.1`, on a separate port from inference. It shows router status and does not manage inference API keys or routing policy. An operator account is not an inference credential.

## Enable and set up

Set these environment variables for the router process, then start it with its usual configuration:

```sh
export SOULSTEADS_ROUTER_DASHBOARD_PORT=8081
export SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR="$HOME/.local/state/soulsteads-router-console"
```

The state directory must be a dedicated absolute path. Its parent must already exist and be trusted; the router creates the final directory itself with mode `0700`. Use a different port and state directory for each router instance. For a service, use a path owned by the service account and writable under its sandbox.

1. Open `http://127.0.0.1:8081/dashboard` in a current browser. Use `127.0.0.1` and the configured port exactly, not `localhost`.
2. As the router's service user, read the private `setup-code` file in the state directory. Do not put the code in a URL or logs.
3. Enter the code, choose a username and a password of at least 12 characters, and create the operator account. The router consumes the code and signs you in.

## Access from another Tailscale device

Keep the dashboard bound to loopback. From another device on your tailnet, open an SSH tunnel to the router host's Tailscale name or IP. Your tailnet policy must allow SSH to the host, and its SSH server must allow local forwarding.

```sh
ssh -o ExitOnForwardFailure=yes -N \
  -L 127.0.0.1:8081:127.0.0.1:8081 user@router-tailnet-name
```

With the tunnel open, visit `http://127.0.0.1:8081/dashboard` on your device and sign in as usual. Substitute your dashboard port on both sides of `-L` and in the browser URL. The console checks the browser origin, so a direct tailnet URL or a reverse proxy does not work with this configuration. Do not publish the dashboard through Tailscale Funnel or a public reverse proxy. Use a trusted local browser and host; cookies are not isolated by port on the same hostname.

## Sign-in and state

The router stores the username and an Argon2id password verifier in `operator.sqlite3`. It supports one operator account. Sessions expire after eight hours, end when you sign out, and are discarded on restart. Keep the password in a password manager and protect backups of the state directory. There is no self-service password reset in this version. A missing database in an existing state directory blocks startup; restore the state instead of creating an empty file.

When enabled, the dashboard is served only on the console port. Existing bearer-key access to `/status`, `/metrics`, and the inference routes is unchanged. When both environment variables are unset, only loopback-bound inference listeners serve the legacy bearer-key dashboard. Tailnet-bound inference listeners never serve the dashboard. Setting only one variable is a configuration error.
