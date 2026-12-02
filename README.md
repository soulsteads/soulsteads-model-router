<p align="center">
  <img src="assets/banner.svg" alt="Soulsteads Model Router" width="800" />
</p>

<p align="center">
  <strong>One API. Multiple inference servers. Capacity-aware routing.</strong><br/>
  Route OpenAI-compatible requests across your inference servers within the capacity limits configured for this router.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue" alt="License: Apache 2.0" /></a>
  <img src="https://img.shields.io/badge/rust-2024-informational?logo=rust" alt="Rust 2024" />
  <img src="https://img.shields.io/badge/status-early%20release-yellow" alt="Status: early release" />
</p>

[![CI](https://github.com/soulsteads/soulsteads-model-router/actions/workflows/rust.yml/badge.svg)](https://github.com/soulsteads/soulsteads-model-router/actions/workflows/rust.yml) · [Release v0.3.0](https://github.com/soulsteads/soulsteads-model-router/releases/tag/v0.3.0)

[Quickstart](#get-started) · [Documentation](docs/COMPATIBILITY.md) · [Architecture](docs/ARCHITECTURE.md) · [Ecosystem](https://soulsteads.github.io/soulsteads/#model-router)

**[See one alias route concurrent requests to two loopback endpoints](https://github.com/soulsteads/soulsteads/blob/main/examples/adoption/README.md#model-router-route-two-requests-through-one-alias)**. The released router is real. The model endpoints are scripted, not a throughput or model-quality test.

## Why this router?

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

## Get started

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
The [Linux x86-64 release archive](https://github.com/soulsteads/soulsteads-model-router/releases/tag/v0.3.0) provides the router executable and checksums; it does not contain a model server.

## Documentation

- [Architecture](docs/ARCHITECTURE.md): public component boundaries and request paths.
- [Setup](docs/SETUP.md): build, configuration, first request, and service installer.
- [Compatibility](docs/COMPATIBILITY.md): endpoints, supported request shapes, limits.
- [Operations](docs/OPERATIONS.md): status, health, deadlines, reload, safe updates.
- [Keys](KEYS.md): verifier store, credential lifecycle, backup, and restore.
- [Development](docs/DEVELOPMENT.md): tests, known fixture limitations, release checks.
- [Migration](MIGRATION.md): move an existing client safely, with rollback.
- [All documentation](docs/README.md): observability, advanced modes, and integrations.

## Debian package

Build an amd64 `.deb` from a Git checkout on Debian 13 or Ubuntu 24.04. Install
`build-essential`, `binutils`, `pkg-config`, `cmake`, `libssl-dev`, `dpkg`,
`python3` (3.11 or newer), and Rust 1.100.0 via `rustup`.
Router packaging also needs `jq`, `openssl`, and `systemd-analyze` for offline checks.

```sh
scripts/build-deb.sh dist/debian
```

The package installs `soulsteads-router` under `/usr/bin` and preserves the release
license and dependency notices. Install it with `sudo apt install ./dist/debian/*.deb`
from the checkout. Installation does not create or start a service. A build
reflects the build host’s library ABI; use one of the stated distributions for
portable artifacts. The release workflow also builds a downloadable test `.deb`
on pull requests or manual runs, without attaching it to a GitHub Release.

## License and release status

Licensed under the [Apache License 2.0](LICENSE).

This is an early release with source and a Linux x86-64 archive. Run the model
server separately. Review the [compatibility limits](docs/COMPATIBILITY.md) and
verify your client, model, and route before migrating existing workloads.

## Ecosystem and contributions

Use this project on its own, or combine it with a compatible standalone agent or Agent Harness as a client. Inference servers run separately.
See the [Soulsteads lineup](https://soulsteads.github.io/soulsteads/) for other components.

For planned or in-review changes, see the [issue tracker](https://github.com/soulsteads/soulsteads-model-router/issues) and [open pull requests](https://github.com/soulsteads/soulsteads-model-router/pulls). Test changes with disposable state and include the version, platform, and a minimal reproduction. Do not include private logs, credentials, or agent files.
