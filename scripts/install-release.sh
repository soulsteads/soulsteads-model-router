#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Keep this top-level block intact: a truncated stream cannot start the install.
{
set -euo pipefail
die() { printf 'install: %s\n' "$*" >&2; exit 1; }
product='router'
tag='v0.4.0'
executables='soulsteads-router'
setup='https://github.com/soulsteads/soulsteads-model-router/blob/main/docs/SETUP.md'
base='https://github.com/soulsteads/soulsteads-model-router'
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) platform=linux-x86_64;;
  Linux:aarch64|Linux:arm64) platform=linux-aarch64;;
  Darwin:x86_64) platform=macos-x86_64;;
  Darwin:arm64) platform=macos-arm64;;
  *) die "No prebuilt binary for this platform. See $setup";;
esac
case "$platform" in
  linux-x86_64) asset='soulsteads-model-router-linux-x86_64.tar.gz'; digest='4ae3759de6bf6fbe5d66047978ea5d9508adbf86e270042d8dc62b013d2aef4c'; min_glibc='2.34'; member='soulsteads-model-router-linux-x86_64/soulsteads-router';;
  linux-aarch64) asset='soulsteads-model-router-linux-aarch64.tar.gz'; digest='129e8bc2813c964291686e69a2beb70d079284d90b8a148a7f6096b596545e07'; min_glibc='2.34'; member='soulsteads-model-router-linux-aarch64/soulsteads-router';;
  macos-arm64) asset='soulsteads-model-router-v0.4.0-macos-arm64.tar.gz'; digest='9e9a6b4bb8ec0af9916a16dd50522efd1f71052d02aabd773bfd728431627cc0'; min_glibc='-'; member='soulsteads-model-router-v0.4.0-macos-arm64/soulsteads-router';;
  macos-x86_64) asset='soulsteads-model-router-v0.4.0-macos-x86_64.tar.gz'; digest='9d0f00b501187939585d8c5f8f18cce51ccb49548d87bb62404c174b849cb8c2'; min_glibc='-'; member='soulsteads-model-router-v0.4.0-macos-x86_64/soulsteads-router';;
esac
url="$base/releases/download/$tag/$asset"
case "${1-}" in
  --dry-run)
    [[ $# -eq 1 ]] || die 'Use --dry-run by itself.'
    printf '%s %s (%s)\nDownload: %s\nSHA-256: %s\n' "$product" "$tag" "$platform" "$url" "$digest"
    exit 0;;
  "") [[ $# -eq 0 ]] || die 'Pass no args to install.';;
  *) die 'Pass no args to install, or --dry-run to inspect the release.';;
esac
[[ ${HOME:-} == /* ]] || die 'HOME must be an absolute path.'
bin_dir=${SOULSTEADS_BIN_DIR:-$HOME/.soulsteads/bin}
bin_dir=${bin_dir%/}
[[ $bin_dir == /* && $bin_dir != / ]] || die 'SOULSTEADS_BIN_DIR must be absolute and user-owned.'

require() { command -v "$1" >/dev/null || die "Missing $1. Setup guide: $setup"; }

[[ $EUID != 0 ]] || die 'Run as your normal user, not root or sudo.'
require stat
if stat -c '%u %a %d:%i' / >/dev/null 2>&1; then
  stat_args=(-c '%u %a %d:%i')
else
  stat_args=(-f '%u %Lp %d:%i')
fi

# Trust only this user and root in the install path. No other account may
# replace a path component. This is not isolation from the installing UID.
install_directory() {
  local path=$1 action=${2:-check} rest part next parent=/ owner=0 mode metadata identity
  local error="Unsafe install directory: $path. Use an absolute user-owned path without symlink or group/world-writable components."
  if [[ $action == temp ]]; then
    error="Unsafe temporary directory: $path. Set TMPDIR to a private directory you own or use the system temporary directory."
  fi
  [[ $path == /* && $path != */ && $path != *//* && $path != *$'\n'* && $path != *$'\r'* ]] || die "$error"
  rest=${path#/}
  while [[ -n $rest ]]; do
    part=${rest%%/*}
    if [[ $rest == */* ]]; then rest=${rest#*/}; else rest=; fi
    [[ $part != . && $part != .. ]] || die "$error"
    next=${parent%/}/$part
    [[ ! -L $next ]] || die "$error"
    if [[ ! -e $next ]]; then
      [[ $owner == "$EUID" && $action != existing && $action != temp ]] || die "$error"
      if [[ $action == create ]]; then
        # Concurrent installs may have made the same directory. Check it below.
        mkdir -m 700 -- "$next" 2>/dev/null || [[ -d $next ]] || die "Cannot create install directory: $next"
      else
        parent=$next
        continue
      fi
    fi
    [[ -d $next && ! -L $next ]] || die "$error"
    metadata=$(stat "${stat_args[@]}" "$next") || die "$error"
    read -r owner mode identity <<< "$metadata"
    [[ $mode =~ ^[0-7]{1,4}$ && ( $owner == 0 || $owner == "$EUID" ) ]] || die "$error"
    # Only the download scratch parent may be a root-owned sticky directory.
    if [[ $action == temp && -z $rest && $owner == 0 ]] && (( (8#$mode & 01000) != 0 )); then return; fi
    (( (8#$mode & 0022) == 0 )) || die "$error"
    parent=$next
  done
  [[ $owner == "$EUID" ]] || die "$error"
  if [[ $action == create || $action == existing ]]; then printf '%s\n' "$identity"; fi
}

install_directory "$bin_dir"
require curl
if command -v sha256sum >/dev/null; then
  hash_command=(sha256sum)
else
  require shasum
  hash_command=(shasum -a 256)
fi

  if [[ $platform == linux-* ]]; then
    requirement="The selected $platform binary requires glibc $min_glibc or newer. Setup guide: $setup"
    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null) || die "$requirement"
    [[ $glibc =~ ^glibc\ ([0-9]{1,2})\.([0-9]{1,3})(\.[0-9]+)?$ ]] || die "$requirement"
    major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]}
    required_major=${min_glibc%.*} required_minor=${min_glibc#*.}
    (( 10#$major > 10#$required_major || (10#$major == 10#$required_major && 10#$minor >= 10#$required_minor) )) || die "$requirement"
  fi
require tar
umask 077
temp_dir=${TMPDIR:-/tmp}
[[ $temp_dir == /* ]] || die 'TMPDIR must be an absolute path.'
# macOS spells its system temp paths through /var or /tmp symlinks. Resolve
# this one path and then use only the validated physical directory.
temp_dir=$(cd -P -- "$temp_dir" && pwd -P) || die 'Could not resolve TMPDIR.'
install_directory "$temp_dir" temp
work=$(mktemp -d "$temp_dir/soulsteads-install.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'Downloading %s %s…\n' "$product" "$tag" >&2
curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
  --connect-timeout 15 --max-time 300 --max-filesize 268435456 --output "$work/$asset" "$url" \
  || die "Download failed: $url"
actual=$("${hash_command[@]}" < "$work/$asset")
[[ ${actual%% *} == "$digest" ]] || die "SHA-256 mismatch for $asset; nothing installed."

# Stage in the destination directory's filesystem, then publish with a hard
# link to the directory, not to a replaceable destination pathname.
publish_file() (
  source=$1 directory=$2 mode=$3
  name=${source##*/}
  destination=$directory/$name
  identity=$(install_directory "$directory" create)
  cd -P -- "$directory"
  [[ $(stat "${stat_args[@]}" .) == *" $identity" ]] || die "Install directory changed: $directory"
  stage=$(mktemp -d ./.soulsteads-install.XXXXXXXX)
  trap 'rm -rf -- "$stage"' EXIT
  install -m "$mode" -- "$source" "$stage/$name"
  [[ $(install_directory "$directory" existing) == "$identity" ]] || die "Install directory changed: $directory"
  if ln -- "$stage/$name" . 2>/dev/null; then
    [[ ! -L $name && $name -ef $stage/$name && $(install_directory "$directory" existing) == "$identity" ]] \
      || die "Could not verify publication: $destination"
    return
  fi
  if [[ -f $name && ! -L $name && ( $mode != 0755 || -x $name ) ]] &&
    cmp -s -- "$source" "./$name" && [[ $(install_directory "$directory" existing) == "$identity" ]]; then
    return
  fi
  if [[ -e $name || -L $name ]]; then
    die "Refusing to overwrite $destination. Move the existing entry aside and retry if you want this release."
  fi
  die "Could not publish $destination. Check the destination permissions and filesystem."
)


(unset TAR_OPTIONS; tar -xOzf "$work/$asset" -- "$member") > "$work/$executables" \
  || die "Could not extract $executables from $asset."
[[ -s $work/$executables ]] || die "Missing executable $executables in $asset."
publish_file "$work/$executables" "$bin_dir" 0755

printf 'Installed %s %s: %s/%s\n' "$product" "$tag" "$bin_dir" "$executables"
case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) printf 'For this terminal: export PATH=%q:"$PATH"\n' "$bin_dir";;
esac
printf 'No service was started. The pinned %s does not include empty-start setup.\n' "$tag"
printf 'With an existing model server, follow the release quickstart: %s#quickstart-with-a-release-binary\n' "$setup"
printf 'To start without endpoints, use a current source build: %s/blob/main/docs/FIRST-RUN.md\n' "$base"
}
