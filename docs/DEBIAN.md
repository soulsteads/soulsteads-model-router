# Debian package

**[Model Router](../README.md)**  /  [All guides](README.md)

Build an amd64 or arm64 `.deb` from a native Git checkout on Debian 13 or Ubuntu 24.04. Install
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
portable artifacts. The release workflow builds both architectures. The reviewed main artifacts
are staged on the GitHub draft and included in the published checksums.

After installation, follow the [setup guide](SETUP.md) to configure the router and make your first request.

For source builds with the new directory layout, a Linux system service
created explicitly with `service install --system --run-as USER` uses
`/etc/soulsteads/router/config.yaml`. The package does not provision a policy,
start the service, or put mutable runtime data under /etc. See [service setup](SETUP.md#5-optional-background-service).
