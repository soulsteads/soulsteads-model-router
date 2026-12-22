# Set up a new Router with no endpoints

This setup is for builds that provide the `soulsteads-router setup`
commands. They are not in the v0.4.0 release. For that release, use the
[existing model-server setup](SETUP.md#quickstart-with-a-release-binary).

## Create the installation

Install the released package using the [README command](../README.md#install-model-router),
then, once the installed version supports `setup`, run:

```bash
export PATH="$HOME/.local/bin:$PATH"
state="$HOME/.soulsteads-router"
soulsteads-router setup init "$state"
soulsteads-router setup start "$state"
```

This creates a private directory for your policy, client key, endpoint, and
operator account. It refuses to replace an existing directory. On later starts,
use **only** `setup start` with that same directory.

The inference API starts at `http://127.0.0.1:4011/v1` with an empty model
catalog. The operator console is at [http://127.0.0.1:4012/dashboard](http://127.0.0.1:4012/dashboard).
To create your operator account on first start, read the private
`$state/dashboard/setup-code` file in another terminal and enter the code in
the console. On later sign-ins use your chosen operator credential, not the
setup code or inference key.

## Register a model server

Start your own model server separately. Router does not download or run models.
You can enter its URL, model ID, public alias, and tested context limit in
**Connect a model server** in the operator console, or use the local
CLI:

```bash
soulsteads-router setup add-endpoint "$state" local-chat http://127.0.0.1:8000/v1 YOUR_MODEL_ID 8192
```

Use the actual model and limit for your server. This setup supports up to 16
distinct text chat aliases at numeric loopback or Tailnet IPv4 HTTP
addresses with explicit ports and `/v1`, without upstream credentials. Repeat
with a distinct alias and server URL to register another endpoint. Registration is
append-only: it refuses duplicate aliases and URLs and does not edit other policies.
For credentials, tools, or more advanced routing use a
[reviewed policy](SETUP.md#prerequisites).

Once saved, stop the foreground process with **Ctrl+C** and repeat
`soulsteads-router setup start "$state"`. Check route health in the console,
then point a client at `http://127.0.0.1:4011/v1` using the alias and
`$state/client.key`. The client key grants the aliases registered in this setup and
cannot sign into the operator console. Registration validates configuration;
it does not prove the server is reachable.

## Run as a user service

Stop the foreground process before starting the service. As your usual user,
review and install the unit for the same private state. No sudo is required.

```bash
soulsteads-router service install --user --setup-dir "$state" --dry-run
soulsteads-router service install --user --setup-dir "$state"
```

On Linux, run `systemctl --user daemon-reload` and
`systemctl --user enable --now soulsteads-router.service`. To apply the
saved endpoints while running as a user service, run
`systemctl --user restart soulsteads-router.service`.
On macOS, bootstrap `~/Library/LaunchAgents/org.soulsteads.router.plist`
from your logged-in session using the [LaunchAgent instructions](SETUP.md#5-optional-background-service).
On Linux, use `systemctl --user disable --now soulsteads-router.service` to stop and disable it. On macOS, use the [LaunchAgent stop instructions](SETUP.md#5-optional-background-service).

The installer does not overwrite an existing unit. Keep the state directory
private and back it up together; it carries the operator account and model
binding across restarts.
