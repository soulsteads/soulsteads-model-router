# Soulsteads Model Router

![Model Router — One endpoint for your models.](assets/masthead.svg)

**[Setup](docs/SETUP.md) · [Routing](docs/ROUTING.md) · [All guides](docs/README.md)**

<p>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue" alt="License: Apache 2.0" /></a>
  <a href="https://github.com/soulsteads/soulsteads-model-router/actions/workflows/rust.yml"><img src="https://github.com/soulsteads/soulsteads-model-router/actions/workflows/rust.yml/badge.svg?branch=main" alt="GitHub Actions checks" /></a>
  <a href="https://github.com/soulsteads/soulsteads-model-router/releases/latest"><img src="https://img.shields.io/github/v/release/soulsteads/soulsteads-model-router" alt="Latest GitHub release" /></a>
  <img src="https://img.shields.io/badge/rust-2024-informational?logo=rust" alt="Rust 2024" />
  <img src="https://img.shields.io/badge/status-early%20release-yellow" alt="Status: early release" />
</p>

## What you can do

### Model Router and Gateway have different jobs

The **Soulsteads Model Router** routes OpenAI-compatible inference requests to backends you configure; it does not download, start, or run models. Run your inference backend separately, configure its endpoint in the router config, then validate the config before serving traffic.

The **Soulsteads Gateway** is a separate control surface for use of external service operations. It is not an inference backend, and the Model Router does not provide Gateway operations.

Actionable guides: [first-time setup](docs/README.md), [backend routing](docs/ROUTING.md), [operator console](docs/OPERATOR-CONSOLE.md), and [integrations](docs/INTEGRATIONS.md). The [example router configuration](config/soulsteads-router.example.yaml) shows the configuration starting point.

You have more than one local inference server. Your clients should not need to
know which machine is free, which backend supports a tool call, or how many
requests that GPU can safely handle.

**Soulsteads Model Router** puts stable model aliases in front of your servers.
Its managed routing checks capabilities and available capacity before choosing
a backend. It is written in Rust and ships as the `soulsteads-router` executable.

```text
Agents and OpenAI-compatible clients
                 │
       Soulsteads Model Router
       auth · capabilities · capacity
          ┌──────┼──────┐
       server A server B embeddings
```

- **One catalog:** restrict each client key to the aliases and routes it needs.
- **Capacity-aware routing:** prefer idle backends, then fewer occupied slots
  and more free slots. Adapters for one physical backend share its limit.
- **Capability checks:** route supported tools, structured output, inline images,
  Responses, and embeddings only to eligible backends.
- **Rules and local decision models:** opt-in [routing policies](docs/ROUTING.md)
  choose among explicitly authorized local, Codex and Copilot aliases.
- **External decision models:** use standard OpenAI Chat Completions or Responses
  with a [scoped decision alias](docs/ROUTING.md#external-decision-models).
- **Optional explicit memory:** [connect an existing Hindsight server](docs/HINDSIGHT.md)
  for authorized retain, recall and reflect calls, with no inference memory hooks.
- **Offline outcome scorecards:** [evaluate reviewed results](docs/ADAPTIVE_ROUTING.md)
  by workload and model version without changing live routing.
- **Bounded retries:** retry eligible failures before response exposure, never
  replay a stream after handoff.
- **Private credentials:** use protected key files or an Argon2id verifier store
  with issue, rotation, and revocation.
- **Operator visibility:** inspect health, admission, affinity, telemetry, and
  request timing without logging prompt text by default.

It does **not** host models, manage model loading, or provide cloud subscriptions.
It does not depend on LiteLLM. The optional [passthrough mode](docs/full-passthrough.md)
**bypasses managed capacity and safety checks**; leave it off unless you need and
accept its different contract.

[![Model Router showing a connected local route and its available capacity](docs/images/router-dashboard.png)](docs/images/router-dashboard.png)

*The read-only dashboard connected to a local test backend. See the [operator guide](docs/OPERATOR-CONSOLE.md) for sign-in options.*

## Before you start

> [!IMPORTANT]
> **Early release, not a universal OpenAI drop-in.** You need a Linux/Unix host,
> an existing local inference server, and a Tailnet or explicit loopback listener.
> The default listener requires Tailnet IPv4; explicit `listener_mode: loopback`
> permits same-host deployment. The listener rejects LAN and wildcard binds and
> reserves port `4001`. The gateway serves HTTP, not built-in TLS: use a protected
> network and do not expose it directly to the internet.

Support depends on your exact backend and declared route capabilities. See
[compatibility and limits](docs/COMPATIBILITY.md) before connecting clients.

## Try it

Prefer Docker or Podman? See the [container deployment guide](docs/containers.md).

### Ask your agent

Paste this into an agent that can work in the repository checkout:

```text
Set up Soulsteads Model Router from this repository.

1. Read README.md, docs/SETUP.md, and config/soulsteads-router.example.yaml.
2. Check the prerequisites. Ask which existing local inference server to use.
3. Build with Cargo.lock. Use the backend's exact model ID and tested
   context/concurrency limits. Declare only capabilities we have verified.
4. Generate credentials into a private file, never into chat or Git. Validate
   the configuration before starting the gateway.
5. Ask before installing or starting a service or changing anything outside
   this checkout. Do not replace an existing proxy or migrate clients silently.
6. Verify authentication, the catalog, and a real completion. Report what
   passed and what remains untested.
```

### Set it up yourself

Follow the **[setup guide](docs/SETUP.md)** to build, prepare private credentials,
configure a backend, and make your first request. The
[example policy](config/soulsteads-router.example.yaml) starts with one enabled text route;
it needs your actual bind address, key path, model ID, and verified limits.
Download a prebuilt archive from [GitHub Releases](https://github.com/soulsteads/soulsteads-model-router/releases).
Look for native Intel or ARM archives for Linux and macOS, and use the accompanying `SHA256SUMS`
to verify your download. Run the model server separately.

If you run the [v0.3.0 binary](https://github.com/soulsteads/soulsteads-model-router/releases/tag/v0.3.0),
set `RUST_LOG=soulsteads_router=info` in its environment (the service environment
for managed installs) to restore [request correlation logs](docs/request-correlation.md).
The source default has been fixed, but the v0.3.0 archive is unchanged. See
[release tracking issue #29](https://github.com/soulsteads/soulsteads-model-router/issues/29).

## Guides

- [Architecture](docs/ARCHITECTURE.md): public component boundaries and request paths.
- [Setup](docs/SETUP.md): build, configuration, first request, and service installer.
- [Compatibility](docs/COMPATIBILITY.md): endpoints, supported request shapes, limits.
- [Operations](docs/OPERATIONS.md): status, health, deadlines, reload, safe updates.
- [Keys](docs/KEYS.md): verifier store, credential lifecycle, backup, and restore.
- [Development](docs/DEVELOPMENT.md): tests, known fixture limitations, release checks.
- [Migration](docs/MIGRATION.md): move an existing client safely, with rollback.
- [Debian package](docs/DEBIAN.md): build and install the `.deb`.
- [All documentation](docs/README.md): observability, advanced modes, and integrations.

## License and release status

Licensed under the [Apache License 2.0](LICENSE).

This is an early release. Review the [compatibility limits](docs/COMPATIBILITY.md)
and verify your client, model, and route before migrating existing workloads.
