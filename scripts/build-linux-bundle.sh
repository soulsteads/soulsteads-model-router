#!/usr/bin/env bash
# Keep the Linux packaging entry point used by the Debian build.
set -euo pipefail
if (( $# != 1 )); then
  echo "Usage: $0 EXISTING_SCRATCH_DIRECTORY" >&2
  exit 2
fi
[[ $(uname -s) == Linux ]] || { echo 'Use a native Linux builder.' >&2; exit 2; }
case "$(uname -m)" in
  x86_64) target=x86_64-unknown-linux-gnu ;;
  aarch64) target=aarch64-unknown-linux-gnu ;;
  *) echo 'Unsupported Linux architecture.' >&2; exit 2 ;;
esac
exec "$(dirname -- "${BASH_SOURCE[0]}")/build-release-bundle.sh" "$1" "$target"
