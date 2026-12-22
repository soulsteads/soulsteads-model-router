"""Exercise the exact README command when the outer download fails."""

from pathlib import Path
import subprocess
import unittest


class ReleaseBootstrapTest(unittest.TestCase):
    def test_failed_download_is_not_a_successful_install(self):
        readme = Path(__file__).resolve().parents[1] / "README.md"
        section = readme.read_text().split("## Install Model Router\n", 1)[1]
        command = section.split("```bash\n", 1)[1].split("\n```", 1)[0]
        result = subprocess.run(
            ["bash", "--noprofile", "--norc", "-c",
             'set +o pipefail; curl() { printf "fixture download failed\\n" >&2; return 22; }; eval "$1"',
             "bash", command],
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(result.stderr, "fixture download failed\n")
        self.assertEqual(result.returncode, 22, "an empty failed download must not report success")


if __name__ == "__main__":
    unittest.main()
