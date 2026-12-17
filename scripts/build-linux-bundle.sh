#!/usr/bin/env bash
# Keep the Linux packaging entry point used by the Debian build.
set -euo pipefail
if (( $# != 1 )); then
  echo "Usage: $0 EXISTING_SCRATCH_DIRECTORY" >&2
  exit 2
fi
exec "$(dirname -- "${BASH_SOURCE[0]}")/build-release-bundle.sh" "$1" x86_64-unknown-linux-gnu
