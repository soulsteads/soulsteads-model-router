#!/usr/bin/env python3
"""Create native release artifacts and validate a prepopulated GitHub Release."""
import argparse
import gzip
from hashlib import file_digest, sha256
import json
from pathlib import Path
import re
import subprocess
import tarfile

PRODUCT = "soulsteads-model-router"
PLATFORMS = {"linux-x86_64": "amd64", "linux-aarch64": "arm64", "macos-arm64": None, "macos-x86_64": None}
SEMVER = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
CHECKSUM = re.compile(r"([0-9a-f]{64})  ([a-zA-Z0-9_+.-]+)")


def payloads(tag, platform):
    version = f"-{tag}" if platform.startswith("macos-") else ""
    names = [f"{PRODUCT}{version}-{platform}.tar.gz"]
    if arch := PLATFORMS[platform]:
        names.append(f"{PRODUCT}_{tag[1:]}-1_{arch}.deb")
    return names


def expected_names(tag, platform=None):
    return sorted(payloads(tag, platform) if platform else
                  [name for item in PLATFORMS for name in payloads(tag, item)])


def pack(bundle, output, epoch):
    if not bundle.is_dir() or bundle.is_symlink():
        raise ValueError("Expected a real release bundle directory.")
    created = False
    try:
        with output.open("xb") as raw:
            created = True
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=epoch) as compressed:
                with tarfile.open(fileobj=compressed, mode="w", format=tarfile.PAX_FORMAT) as tar:
                    for entry in [bundle, *sorted(bundle.rglob("*"))]:
                        if entry.is_symlink() or not (entry.is_dir() or entry.is_file()):
                            raise ValueError(f"Unexpected bundle entry: {entry.name}")
                        info = tar.gettarinfo(str(entry), arcname=entry.relative_to(bundle.parent).as_posix())
                        info.uid = info.gid = 0
                        info.uname = info.gname = "root"
                        info.mode = 0o755 if entry.is_dir() or info.mode & 0o111 else 0o644
                        info.mtime = epoch
                        info.pax_headers = {}
                        if entry.is_file():
                            with entry.open("rb") as content:
                                tar.addfile(info, content)
                        else:
                            tar.addfile(info)
    except Exception:
        if created:
            output.unlink()
        raise


def generate_checksums(tag, directory, platform=None):
    names = expected_names(tag, platform)
    if {path.name for path in directory.iterdir()} != set(names):
        raise ValueError("Unexpected or missing staged release asset.")
    lines = []
    for name in names:
        path = directory / name
        if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
            raise ValueError(f"Expected a nonempty regular file: {name}")
        with path.open("rb") as stream:
            lines.append(f"{file_digest(stream, 'sha256').hexdigest()}  {name}\n")
    with (directory / "SHA256SUMS").open("x", encoding="ascii", newline="\n") as manifest:
        manifest.writelines(lines)


def get_json(path):
    return json.loads(subprocess.check_output(["gh", "api", path], timeout=30))


def verify_published(tag, repo, release_id, commit):
    if (not re.fullmatch(r"[0-9]+", release_id)
            or not re.fullmatch(r"[a-f0-9]{40}", commit)
            or not re.fullmatch(r"[a-zA-Z0-9_.-]+/[a-zA-Z0-9_.-]+", repo)):
        raise ValueError("Invalid release identity.")
    release = get_json(f"repos/{repo}/releases/{release_id}")
    if (str(release["id"]) != release_id or release["tag_name"] != tag
            or release["draft"] or release["prerelease"]):
        raise ValueError("The event does not identify the exact stable release.")
    ref = f"refs/tags/{tag}"
    published = subprocess.check_output(
        ["git", "ls-remote", f"https://github.com/{repo}.git", ref, ref+"^{}"],
        text=True, timeout=25,
    )
    refs = {row.split()[1]: row.split()[0] for row in published.splitlines()}
    if refs.get(ref+"^{}", refs.get(ref)) != commit:
        raise ValueError("The published tag does not peel to the exact tested commit.")
    names = expected_names(tag)
    assets = get_json(f"repos/{repo}/releases/{release_id}/assets?per_page=100")
    if sorted(asset["name"] for asset in assets) != sorted([*names, "SHA256SUMS"]):
        raise ValueError("Expected six release payloads and SHA256SUMS.")
    named = {asset["name"]: asset for asset in assets}
    expected_url = f"https://github.com/{repo}/releases/download/{tag}/"
    for asset in named.values():
        if (asset["state"] != "uploaded" or asset["size"] <= 0
                or not re.fullmatch(r"sha256:[0-9a-f]{64}", asset.get("digest") or "")
                or asset["browser_download_url"] != expected_url + asset["name"]):
            raise ValueError(f"Missing digest or unexpected release download URL for {asset['name']}.")
    manifest = subprocess.check_output(
        ["curl", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
         "--proto-redir", "=https", "--max-time", "25", "--max-filesize", "8192",
         expected_url+"SHA256SUMS"], timeout=30,
    )
    if (not manifest.endswith(b"\n") or len(manifest) != named["SHA256SUMS"]["size"]
            or "sha256:"+sha256(manifest).hexdigest() != named["SHA256SUMS"]["digest"]):
        raise ValueError("The checksum manifest bytes do not match the recorded asset.")
    rows = [CHECKSUM.fullmatch(row) for row in manifest.decode("ascii").splitlines()]
    if (not all(rows) or [row[2] for row in rows] != names
            or any(named[row[2]]["digest"] != "sha256:"+row[1] for row in rows)):
        raise ValueError("The manifest must cover each exact staged asset and match its GitHub digest.")
    print(f"Verified {repo} {tag} at {commit}: six existing assets and SHA256SUMS.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    archive = commands.add_parser("archive")
    archive.add_argument("bundle", type=Path)
    archive.add_argument("output", type=Path)
    archive.add_argument("epoch", type=int)
    sums = commands.add_parser("checksums")
    sums.add_argument("tag")
    sums.add_argument("directory", type=Path)
    sums.add_argument("--platform", choices=PLATFORMS)
    verify = commands.add_parser("verify-published")
    verify.add_argument("tag")
    verify.add_argument("repo")
    verify.add_argument("release_id")
    verify.add_argument("commit")
    args = parser.parse_args()
    if args.command == "archive":
        pack(args.bundle, args.output, args.epoch)
        return
    if not SEMVER.fullmatch(args.tag):
        parser.error("a stable version tag is required")
    if args.command == "checksums":
        generate_checksums(args.tag, args.directory, args.platform)
    else:
        verify_published(args.tag, args.repo, args.release_id, args.commit)


if __name__ == "__main__":
    main()
