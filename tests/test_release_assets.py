"""Exercise the exact artifact manifest code with local files and read-only stubs."""
from hashlib import sha256
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/release-manifest.py"
exports = runpy.run_path(SCRIPT)
TAG, REPO, COMMIT = "v0.4.0", "soulsteads/soulsteads-model-router", "a"*40


class ReleaseAssets(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.payload = self.root / "dist"
        self.payload.mkdir()
        self.names = exports["expected_names"](TAG)
        for name in self.names:
            (self.payload / name).write_text("Synthetic asset " + name)

    def test_canonical_archive_ignores_ownership_mode_and_mtime(self):
        bundle = self.root / "router"
        bundle.mkdir()
        binary = bundle / "soulsteads-router"
        binary.write_text("fixture binary")
        binary.chmod(0o711)
        a, b = self.root / "a.tar.gz", self.root / "b.tar.gz"
        exports["pack"](bundle, a, 1_725_000_000)
        binary.chmod(0o755)
        exports["pack"](bundle, b, 1_725_000_000)
        self.assertEqual(a.read_bytes(), b.read_bytes())
        with tarfile.open(b) as tar:
            member = tar.getmember("router/soulsteads-router")
            self.assertEqual((member.uid, member.gid, member.mode), (0, 0, 0o755))
        with self.assertRaises(FileExistsError):
            exports["pack"](bundle, a, 1_725_000_000)

    def test_symlink_archive_is_refused_without_partial_output(self):
        bundle = self.root / "router"
        bundle.mkdir()
        (bundle / "unexpected").symlink_to("/tmp")
        output = self.root / "no.tar.gz"
        with self.assertRaises(ValueError):
            exports["pack"](bundle, output, 1_725_000_000)
        self.assertFalse(output.exists())

    def test_manifest_is_exact_and_ordered(self):
        exports["generate_checksums"](TAG, self.payload)
        manifest = (self.payload / "SHA256SUMS").read_text()
        self.assertEqual([row.split()[1] for row in manifest.splitlines()], self.names)
        with self.assertRaises(ValueError):
            exports["generate_checksums"](TAG, self.payload)

    def test_unexpected_file_or_missing_file_is_refused(self):
        (self.payload / ".unverified").touch()
        with self.assertRaises(ValueError):
            exports["generate_checksums"](TAG, self.payload)
        (self.payload / ".unverified").unlink()
        (self.payload / self.names[0]).unlink()
        with self.assertRaises(ValueError):
            exports["generate_checksums"](TAG, self.payload)

    def release_fixtures(self):
        exports["generate_checksums"](TAG, self.payload)
        assets = [
            {"name": path.name, "state": "uploaded", "size": path.stat().st_size,
             "digest": "sha256:" + sha256(path.read_bytes()).hexdigest(),
             "browser_download_url": f"https://github.com/{REPO}/releases/download/{TAG}/{path.name}"}
            for path in self.payload.iterdir()
        ]
        return assets, (self.payload / "SHA256SUMS").read_bytes()

    def verify(self, assets, manifest, target=COMMIT):
        release = {"id": 42, "tag_name": TAG, "draft": False, "prerelease": False, "immutable": True}
        ref = f"refs/tags/{TAG}"
        with patch.dict(exports["verify_published"].__globals__, {"get_json": lambda path: assets if "/assets?" in path else release}):
            with patch("subprocess.check_output", side_effect=[f"{'b'*40}\t{ref}\n{target}\t{ref}^{{}}\n", manifest]) as command:
                exports["verify_published"](TAG, REPO, "42", COMMIT)
        self.assertEqual([call.args[0][0] for call in command.call_args_list], ["git", "curl"])

    def test_accepts_only_existing_exact_bytes_and_tag(self):
        assets, manifest = self.release_fixtures()
        self.verify(assets, manifest)
        with self.assertRaisesRegex(ValueError, "peel"):
            self.verify(assets, manifest, target="c"*40)
        with self.assertRaisesRegex(ValueError, "checksum manifest bytes"):
            self.verify(assets, manifest+b"\n")

    def test_no_missing_extra_or_inconsistent_payloads(self):
        assets, manifest = self.release_fixtures()
        with self.assertRaisesRegex(ValueError, "six release payloads"):
            self.verify(assets[:-1], manifest)
        payload = next(asset for asset in assets if asset["name"] != "SHA256SUMS")
        payload["digest"] = "sha256:" + "f"*64
        with self.assertRaisesRegex(ValueError, "must cover"):
            self.verify(assets, manifest)

    @unittest.skipUnless(shutil.which("openssl") and shutil.which("jq"), "requires native release build tools")
    def test_release_smoke_uses_relative_path_in_private_fixture(self):
        # Execute the actual smoke block with a controlled binary and an
        # intentionally long runner directory. Native package jobs use the
        # real Router binary in the same block.
        scratch = self.root.resolve() / ("runner-" + "x" * 120)
        scratch.mkdir(mode=0o700)
        bundle_name = "fixture-bundle"
        bundle = scratch / bundle_name
        bundle.mkdir(mode=0o700)
        binary = bundle / "soulsteads-router"
        binary.write_text("""#!/usr/bin/env python3
import os
from pathlib import Path
import stat
import sys

root = Path.cwd()
assert sys.argv[1:] == ["--check-config", "./smoke.yaml"]
assert root.parent == Path(os.environ["RUNNER_TEMP"])
assert root.name.startswith("soulsteads-router-smoke.")
assert root.stat().st_uid == os.geteuid()
assert stat.S_IMODE(root.stat().st_mode) == 0o700
assert len(os.fsencode(root / "smoke.yaml.policy.sock")) > 107
assert (root / "smoke.yaml").is_file()
assert stat.S_IMODE((root / "smoke.key").stat().st_mode) == 0o600
""")
        binary.chmod(0o700)
        builder = (ROOT / "scripts/build-release-bundle.sh").read_text()
        block = builder.split("# Validate a disposable configuration without starting the service.\n", 1)[1]
        block = block.split("\ncargo +1.100.0 metadata", 1)[0]
        subprocess.run(["bash", "-c", "set -euo pipefail\n" + block],
                       env=dict(os.environ, RUNNER_TEMP=str(scratch), bundle=bundle_name),
                       check=True, capture_output=True, timeout=15)
        self.assertEqual(list(scratch.iterdir()), [bundle])

    def test_actions_only_packages_before_release(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        for runner in ("ubuntu-24.04", "ubuntu-24.04-arm", "macos-15-intel", "macos-15"):
            self.assertIn(f"runner: {runner},", workflow)
        self.assertIn("scripts/build-linux-bundle.sh", workflow)
        self.assertIn("contents: read", workflow)
        self.assertNotIn("contents: write", workflow)
        self.assertNotIn("release upload", workflow)
        self.assertIn("verify-published", workflow)
        self.assertIn('tests/first_endpoint_setup.py "$binary"', workflow)
        self.assertIn("\"$binary\" setup --help | grep -F 'setup init [DIR]'", workflow)
        self.assertIn("\"$installed\" setup --help | grep -F 'setup init [DIR]'", workflow)
        builder = (ROOT / "scripts/build-release-bundle.sh").read_text()
        self.assertIn("--bin soulsteads-router", builder)
        self.assertIn("tests/service_install_validation.py --binary", builder)
        self.assertIn('soulsteads-router" --check-config', builder)


if __name__ == "__main__":
    unittest.main()
