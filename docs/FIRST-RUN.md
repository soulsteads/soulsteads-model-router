# Connect your first model server

This guide requires a build with `soulsteads-router setup`. The published
Bash installer currently pins v0.4.0, which does not have this command.
If you already run a model server, use the
[release quickstart](SETUP.md#quickstart-with-a-release-binary) instead.

To start with an empty model catalog today, [build Router from its current
source checkout](SETUP.md#1-build), then use the compiled binary:

```bash
export PATH="$PWD/target/release:$PATH"
soulsteads-router setup --help
```

Router does not download or run models. You can open its console now, but
inference only works after you register and start a compatible model server.

## Create a normal Router config

The [published installer](../README.md#install-model-router) installs the
binary only, and the current pinned release cannot initialize an empty Router.
With the source build on PATH as described above, run:

```bash
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
state="$config_home/soulsteads-router"
mkdir -p -- "$config_home"
soulsteads-router setup init "$state"
```

This creates a new private directory with an ordinary `config.yaml` and a
private `client.key`. It refuses to replace an existing directory. Don't run
`setup init` again on restart. The initial model catalog is empty.

## Use the web console

Start the Router with its ordinary config command and opt into first-endpoint
onboarding on the local console:

```bash
export SOULSTEADS_ROUTER_DASHBOARD_PORT=4012
export SOULSTEADS_ROUTER_DASHBOARD_STATE_DIR="$state/dashboard"
SOULSTEADS_ROUTER_FIRST_ENDPOINT=1 soulsteads-router "$state/config.yaml"
```

Open [the local console](http://127.0.0.1:4012/dashboard). Read
`$state/dashboard/setup-code` from a second terminal and enter it as the **One-time enrollment code** to create your
operator account. On later sign-ins use your operator credential, not that
code or the inference key.

In **Model endpoints**, choose **Local / Tailnet server** or **OpenAI cloud**,
then use **Check live models**. Local chat discovery requires a healthy
`GET /health` and a model advertised by `GET /v1/models`. Choose a model,
confirm the discovered context limit (or enter a limit you have tested if the
server does not advertise one), and set its public alias and concurrent lanes.
Use up to 58 lowercase letters, digits, hyphens or underscores for the alias;
start it with a letter or digit. If you change
the server URL, provider, or API key, check live models again before saving.
Before saving a local endpoint, Router rechecks `/health` and confirms that
`/v1/models` still advertises the exact selected model.
For OpenAI, enter your API key before checking live models;
Router verifies the key and model against `GET https://api.openai.com/v1/models`
before saving. The key is stored in a private `openai-<alias>.key` file beside
`config.yaml`, never in the config, status, or telemetry. The managed client
grant gains `cloud_allowed: true` only when an OpenAI endpoint is present, and
a credential reaches a cloud route only when it has `cloud_allowed` and lists
that route in `allowed_routes`; an empty `allowed_routes` never includes one.
The optional `auto` alias leaves cloud routes out. OpenAI use is billed by
OpenAI. Router checks a cloud route with the authenticated model listing only,
but **Probe capabilities** sends four small test requests that OpenAI bills.
Probes describe the upstream model; they do not configure the alias. Local
aliases created here support non-streaming text chat only. The form writes routes and scoped client grants to
`config.yaml` only if that file still matches a generated managed config. It
does not restart Router. The form is only available on the local console for
initial setup, not behind an HTTPS proxy, with Manager launch, or with browser
routing reload enabled.

## Or use the local CLI

```bash
soulsteads-router setup add-endpoint "$state" local-chat http://127.0.0.1:8000/v1 YOUR_MODEL_ID 8192
```

The CLI path supports a text-chat route at a numeric loopback or Tailnet IPv4
HTTP URL with an explicit port and `/v1`, without upstream credentials.
OpenAI cloud registration is currently through the web console.
Router sends inference only after the server passes its health check. The
default is `GET /health` on the same server, outside `/v1`. If your server uses
a different readiness path (for example, `/ready`), save the endpoint first,
then set `health_path` on its entry under `routes` in `config.yaml` before
starting Router. The CLI does not probe the server; use it to register a
local chat server whose health check is not `/health`.

To add more routes or configure credentials or tools, edit a
[normal Router config](SETUP.md#prerequisites).

## Apply and check

Stop any foreground Router with **Ctrl+C**. Validate and start the same file:

```bash
soulsteads-router --check-config "$state/config.yaml"
SOULSTEADS_ROUTER_FIRST_ENDPOINT=1 soulsteads-router "$state/config.yaml"
```

If you exported the console settings above, **Model endpoints** shows whether
the saved configuration matches the running Router. Check **Routes** separately
to see whether a loaded endpoint is ready to serve. Point your client at `http://127.0.0.1:4011/v1`,
select the alias you configured, and use `$state/client.key`. The key grants
only that route and cannot sign into the operator console.

To run in the background, stop the foreground process and follow the existing
[Linux or macOS user service instructions](SETUP.md#5-optional-background-service).
The installer uses the same `config.yaml` at the configured XDG location. Back up
the private directory, including the console state if you initialized it.
