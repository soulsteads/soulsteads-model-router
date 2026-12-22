#!/usr/bin/env bash
# Build the native production executable and its release notices in scratch.
set -euo pipefail
if (( $# != 2 )); then
  echo "Usage: $0 EXISTING_SCRATCH_DIRECTORY TARGET" >&2
  exit 2
fi
RUNNER_TEMP=$(cd -- "$1" && pwd -P)
target=$2
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.+-]+)?$ ]]
case "$target" in
  x86_64-unknown-linux-gnu)
    system=Linux machine=x86_64 bundle=soulsteads-model-router-linux-x86_64 ;;
  aarch64-unknown-linux-gnu)
    system=Linux machine=aarch64 bundle=soulsteads-model-router-linux-aarch64 ;;
  aarch64-apple-darwin)
    system=Darwin machine=arm64 bundle="soulsteads-model-router-v${version}-macos-arm64" ;;
  x86_64-apple-darwin)
    system=Darwin machine=x86_64 bundle="soulsteads-model-router-v${version}-macos-x86_64" ;;
  *)
    printf 'Unsupported release target: %s\n' "$target" >&2
    exit 2 ;;
esac
if [[ $(uname -s) != "$system" || $(uname -m) != "$machine" ]]; then
  printf 'Release target %s needs a native %s %s runner.\n' "$target" "$system" "$machine" >&2
  exit 1
fi
mkdir "$RUNNER_TEMP/$bundle"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$RUNNER_TEMP/release-target}"
export CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=debuginfo
# Ship only the locked production executable.
cargo +1.100.0 build --release --locked --target "$target" --bin soulsteads-router
binary="$CARGO_TARGET_DIR/$target/release/soulsteads-router"
install -m 0755 "$binary" "$RUNNER_TEMP/$bundle/soulsteads-router"
# Exercise native service setup without starting a service or contacting a provider.
PYTHONDONTWRITEBYTECODE=1 python3 tests/service_install_validation.py --binary "$RUNNER_TEMP/$bundle/soulsteads-router" >&2
install -m 0644 LICENSE NOTICE "$RUNNER_TEMP/$bundle/"
install -m 0644 third_party/LiteLLM-LICENSE.txt "$RUNNER_TEMP/$bundle/"
[[ $("$RUNNER_TEMP/$bundle/soulsteads-router" --version) == "soulsteads-router $version" ]]
# Validate a disposable configuration without starting the service.
(
  umask 077
  smoke=$(mktemp -d "$RUNNER_TEMP/soulsteads-router-smoke.XXXXXXXX")
  trap 'find "$smoke" -xdev -depth -delete' EXIT
  openssl rand -hex 32 > "$smoke/smoke.key"
  key_path=$(jq -Rn --arg path "$smoke/smoke.key" '$path')
  cat > "$smoke/smoke.yaml" <<YAML
listener_mode: loopback
bind: 127.0.0.1
port: 4011
credentials:
  - {name: fixture, key_file: $key_path, aliases: [fixture], class: interactive, requests_per_minute: 100, burst: 20, max_in_flight: 2}
routes:
  - {name: fixture, kind: local, base_url: 'http://127.0.0.1:18121/v1', model: fixture, safe_concurrency: 1, context_limit: 2000, adapter_version: fixture, capabilities: [text], timeout_seconds: 1, enabled: true}
aliases:
  fixture: {context_limit: 2000, capabilities: [text], routes: [{route: fixture, priority: 10}]}
YAML
  # The private smoke directory is already canonical and owned by this runner.
  # Use a relative config pathname so its derived Unix socket name is short,
  # regardless of the CI runner's absolute scratch-directory length.
  cd -- "$smoke"
  "$RUNNER_TEMP/$bundle/soulsteads-router" --check-config ./smoke.yaml >&2
)
cargo +1.100.0 metadata --format-version 1 --locked --filter-platform "$target" > "$RUNNER_TEMP/cargo-metadata.json"
python3 - "$RUNNER_TEMP/cargo-metadata.json" "$RUNNER_TEMP/$bundle" <<'PY'
import json
from pathlib import Path
import re

import sys

metadata = json.loads(Path(sys.argv[1]).read_text())
bundle = Path(sys.argv[2])
notices = bundle / 'dependency-notices'
notices.mkdir()
resolve = metadata['resolve']
nodes = {node['id']: node for node in resolve['nodes']}
packages = {pkg['id']: pkg for pkg in metadata['packages']}
root = resolve['root']
selected = set()
pending = [root]
while pending:
    package = pending.pop()
    if package in selected:
        continue
    selected.add(package)
    pending.extend(dep['pkg'] for dep in nodes[package]['deps']
                   if any(kind['kind'] != 'dev' for kind in dep['dep_kinds']))

rows = []
legal = re.compile(r'(license|licence|copying|copyright|notice|patents|unlicense)(?:$|[._-])', re.I)
for package in sorted(selected - {root}):
    pkg = packages[package]
    source = Path(pkg['manifest_path']).parent.resolve()
    target = notices / (pkg['name'] + '-' + pkg['version'])
    files = {path for path in source.rglob('*')
             if path.is_file() and legal.match(path.name) and path.suffix != '.rs'}
    if pkg['license_file']:
        files.add(source / pkg['license_file'])
    copied = []
    for path in sorted(files):
        relative = path.relative_to(source)
        if '..' in relative.parts or not path.resolve().is_relative_to(source):
            raise SystemExit(f'License file outside crate: {target.name}')
        content = path.read_bytes()
        if not content.strip():
            continue
        dest = target / relative
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(content)
        copied.append(relative.as_posix())
    if not copied:
        raise SystemExit(f'No nonempty license or notice files for {target.name}')
    rows.append(f"{target.name}\t{pkg['license'] or 'See packaged license file'}\t{', '.join(copied)}\n")
(notices / 'INDEX.tsv').write_text('Crate\tDeclared license\tFiles supplied by the crate\n' + ''.join(rows))
PY
printf "%s\n" "$bundle"
