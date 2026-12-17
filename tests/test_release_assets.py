"""Exercise the release workflow's publisher without contacting GitHub."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest


ARCHIVE = "soulsteads-model-router-linux-x86_64.tar.gz"
TAG = "v0.3.0"
MAC_ARCHIVE = f"soulsteads-model-router-{TAG}-macos-arm64.tar.gz"
MANIFEST = "SHA256SUMS"
ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github/workflows/release.yml"
BUILD_SCRIPT = ROOT / "scripts/build-release-bundle.sh"


def publisher_script():
    # The publisher is an inline YAML literal block. Run that block, not a copy.
    step = WORKFLOW.read_text(encoding="utf-8").split(
        "      - name: Verify and upload assets without replacing existing files\n", 1
    )[1]
    block = re.search(r"^        run: \|\n((?: {10}[^\n]*\n|\n)+)", step, re.MULTILINE)
    if block is None:
        raise AssertionError("Couldn't find the publisher's inline run block")
    return textwrap.dedent(block[1])


@unittest.skipUnless(WORKFLOW.is_file(), "requires the source checkout's release workflow")
class ReleaseAssetTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.dist = root / "dist"
        self.dist.mkdir()
        linux = self.dist / "linux"
        macos = self.dist / "macos"
        linux.mkdir()
        macos.mkdir()
        self.archive = linux / ARCHIVE
        self.mac_archive = macos / MAC_ARCHIVE
        self.manifest = linux / MANIFEST
        self.mac_manifest = macos / MANIFEST
        self.archive.write_bytes(b"synthetic Linux archive contents")
        self.mac_archive.write_bytes(b"synthetic Mac archive contents")
        self.entry = self.checksum_entry(self.archive)
        self.mac_entry = self.checksum_entry(self.mac_archive)
        self.manifest.write_bytes(self.entry)
        self.mac_manifest.write_bytes(self.mac_entry)

        self.uploads = root / "uploads"
        self.uploads.touch()
        stubs = root / "bin"
        stubs.mkdir()
        self.env = {
            "PATH": f"{stubs}{os.pathsep}{os.defpath}",
            "HOME": str(root),
            "LC_ALL": "C",
            "RELEASE_ID": "1",
            "RELEASE_TAG": TAG,
            "GITHUB_REPOSITORY": "example/router",
            "GITHUB_SHA": "a" * 40,
            "UPLOAD_LOG": str(self.uploads),
            "STUB_RELEASE": json.dumps({"tag_name": TAG, "draft": False}),
            "STUB_ASSETS": "[[]]",
        }
        self.stub(stubs / "gh", """
            case "$*" in
              'api repos/example/router/releases/1')
                printf '%s\\n' "$STUB_RELEASE" ;;
              'api --paginate --slurp repos/example/router/releases/1/assets?per_page=100')
                printf '%s\\n' "$STUB_ASSETS" ;;
              *) exit 2 ;;
            esac
        """)
        self.stub(stubs / "git", """
            [[ "$1" == ls-remote ]]
            printf '%s\\trefs/tags/%s\\n' "$GITHUB_SHA" "$RELEASE_TAG"
        """)
        self.stub(stubs / "curl", """
            name=${!#}
            name=${name##*?name=}
            printf '%s\\n' "$name" >> "$UPLOAD_LOG"
            digest=$(sha256sum -- "$name" | cut -d ' ' -f 1)
            jq -n --arg name "$name" --arg digest "sha256:$digest" \\
                '{name:$name,digest:$digest,state:"uploaded"}'
        """)

    @staticmethod
    def checksum_entry(path):
        return f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n".encode()

    @staticmethod
    def stub(path, script):
        path.write_text("#!/bin/bash\nset -euo pipefail\n" + textwrap.dedent(script))
        path.chmod(0o700)

    def publish(self):
        result = subprocess.run(
            ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", publisher_script()],
            cwd=self.dist,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        return result, self.uploads.read_text().splitlines()

    def assert_no_uploads(self):
        result, uploads = self.publish()
        self.assertEqual(uploads, [], result.stderr)
        self.assertNotEqual(result.returncode, 0)

    def test_builds_and_installs_the_renamed_production_executable(self):
        self.assertIn("scripts/build-linux-bundle.sh", WORKFLOW.read_text(encoding="utf-8"))
        workflow = BUILD_SCRIPT.read_text(encoding="utf-8")
        self.assertIn("--bin soulsteads-router", workflow)
        self.assertIn('install -m 0755 "$binary" "$RUNNER_TEMP/$bundle/soulsteads-router"', workflow)
        self.assertIn('"$RUNNER_TEMP/$bundle/soulsteads-router" --check-config', workflow)

    def test_release_build_smoke_tests_the_service_installer(self):
        workflow = BUILD_SCRIPT.read_text(encoding="utf-8")
        self.assertIn("tests/service_install_validation.py --binary", workflow)
        self.assertIn('$CARGO_TARGET_DIR/$target/release/soulsteads-router', workflow)

    def test_intel_macos_qualification_is_build_only_and_separate(self):
        workflow = WORKFLOW.read_text(encoding="utf-8")
        build = workflow.split("  build-macos-intel:", 1)[1].split("\n  publish:", 1)[0]
        self.assertIn("runs-on: macos-15-intel", build)
        self.assertIn("x86_64-apple-darwin", build)
        self.assertIn('lipo "$RUNNER_TEMP/$bundle/soulsteads-router" -verify_arch x86_64', build)
        self.assertIn("if: github.event_name == 'pull_request' || github.event_name == 'workflow_dispatch'", build)
        self.assertNotIn("actions/upload-artifact", build)
        self.assertIn('"$extracted/$bundle/soulsteads-router"', build)
        publisher = workflow.split("  publish:", 1)[1]
        self.assertIn("needs: [build, build-macos]", publisher)
        self.assertNotIn("macos-x86_64-release-assets", publisher)

    def test_release_bundle_supports_native_intel_macos_target(self):
        builder = BUILD_SCRIPT.read_text(encoding="utf-8")
        self.assertIn("x86_64-apple-darwin", builder)
        self.assertIn('[[ $(uname -s) == Darwin && $(uname -m) == x86_64 ]]', builder)
        self.assertIn('bundle="soulsteads-model-router-v${version}-macos-x86_64"', builder)

    def test_uploads_only_the_archive_and_checksum_manifest(self):
        result, uploads = self.publish()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(uploads, [ARCHIVE, MAC_ARCHIVE, MANIFEST])
        self.assertEqual((self.dist / MANIFEST).read_bytes(), self.entry + self.mac_entry)

    def test_resumes_after_an_identical_mac_archive_was_uploaded(self):
        self.env["STUB_ASSETS"] = json.dumps([[
            {"name": MAC_ARCHIVE, "state": "uploaded",
             "digest": f"sha256:{hashlib.sha256(self.mac_archive.read_bytes()).hexdigest()}"}
        ]])
        result, uploads = self.publish()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(uploads, [ARCHIVE, MANIFEST])

    def test_existing_mac_archive_with_different_bytes_prevents_all_uploads(self):
        self.env["STUB_ASSETS"] = json.dumps([[
            {"name": MAC_ARCHIVE, "state": "uploaded", "digest": "sha256:" + "0" * 64}
        ]])
        self.assert_no_uploads()

    def test_immutable_release_prevents_all_uploads(self):
        self.env["STUB_RELEASE"] = json.dumps({"tag_name": TAG, "draft": False, "immutable": True})
        self.assert_no_uploads()

    def test_unlisted_file_prevents_every_upload(self):
        (self.archive.parent / "unexpected.txt").write_bytes(b"not a release asset")
        self.assert_no_uploads()

    def test_hidden_file_prevents_every_upload(self):
        (self.mac_archive.parent / ".unexpected").touch()
        self.assert_no_uploads()

    def test_missing_archive_prevents_every_upload(self):
        self.archive.unlink()
        self.assert_no_uploads()

    def test_symlink_manifest_prevents_every_upload(self):
        original = self.manifest.rename(self.dist.parent / MANIFEST)
        self.manifest.symlink_to(original)
        self.assert_no_uploads()

    def test_duplicate_manifest_entry_prevents_every_upload(self):
        self.manifest.write_bytes(self.entry * 2)
        self.assert_no_uploads()

    def test_manifest_must_name_the_archive(self):
        self.manifest.write_bytes(self.entry.replace(ARCHIVE.encode(), b"./" + ARCHIVE.encode()))
        self.assert_no_uploads()

    def test_checksum_mismatch_prevents_every_upload(self):
        self.archive.write_bytes(b"different contents")
        self.assert_no_uploads()


    def test_missing_mac_archive_prevents_every_upload(self):
        self.mac_archive.unlink()
        self.assert_no_uploads()

    def test_mac_checksum_mismatch_prevents_every_upload(self):
        self.mac_archive.write_bytes(b"different Mac contents")
        self.assert_no_uploads()

    def test_other_version_of_mac_archive_prevents_every_upload(self):
        wrong = self.mac_archive.with_name(MAC_ARCHIVE.replace(TAG, "v9.0.0"))
        self.mac_archive.rename(wrong)
        self.mac_manifest.write_bytes(self.checksum_entry(wrong))
        self.assert_no_uploads()

    def test_tag_moved_since_publication_prevents_upload(self):
        self.stub(Path(self.env["PATH"].split(os.pathsep)[0]) / "git", """
            printf '%s\\trefs/tags/%s\\n' 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' "$RELEASE_TAG"
        """)
        self.assert_no_uploads()


if __name__ == "__main__":
    unittest.main()
