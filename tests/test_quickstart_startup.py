"""Exercise quickstart refusal and interruption without a live model."""

import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import time
import unittest


INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"


class QuickstartStartupTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="rs-", dir="/tmp")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.state = self.root / "state"
        self.stub = self.root / "fixture-router"

    def command(self, port):
        upstream = 8000 if port != 8000 else 8001
        return [
            "bash", str(INSTALLER), "--binary", str(self.stub),
            "--upstream", f"http://127.0.0.1:{upstream}/v1", "--model", "fixture",
            "--context", "4096", "--state", str(self.state), "--port", str(port), "--check",
        ]

    def make_child(self, script):
        self.stub.write_text("#!/bin/sh\n[ \"$1\" = --check-config ] && exit 0\n" + script)
        self.stub.chmod(0o700)

    def test_busy_port_refusal_creates_no_state(self):
        self.make_child("exit 1\n")
        with socket.socket() as reserved:
            reserved.bind(("127.0.0.1", 0))
            result = subprocess.run(self.command(reserved.getsockname()[1]),
                                    capture_output=True, text=True, timeout=8)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.state.exists(), "occupied port must be refused before writing state")
        self.assertIn("Router port is unavailable", result.stderr)

    def test_long_socket_path_is_refused_before_writing_state(self):
        self.state = self.root / ("nested-" + "x" * 100)
        self.make_child("exit 1\n")
        with socket.socket() as reserve:
            reserve.bind(("127.0.0.1", 0))
            port = reserve.getsockname()[1]
        result = subprocess.run(self.command(port), capture_output=True, text=True, timeout=8)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.state.exists(), "long path must be refused before writing state")
        self.assertIn("Router control socket path is too long", result.stderr)

    def test_interrupt_before_verified_completion_fails_and_reaps_child(self):
        self.make_child("printf '%s\\n' \"$$\" > child.started\nexec sleep 30\n")
        with socket.socket() as reserve:
            reserve.bind(("127.0.0.1", 0))
            port = reserve.getsockname()[1]
        marker = self.state / "child.started"
        with subprocess.Popen(self.command(port), stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as installer:
            try:
                deadline = time.monotonic() + 5
                while not marker.exists() and installer.poll() is None and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertTrue(marker.exists(), "fixture child never started")
                child_pid = int(marker.read_text())
                installer.send_signal(signal.SIGINT)
                out, err = installer.communicate(timeout=8)
            finally:
                if installer.poll() is None:
                    installer.kill()
                    installer.communicate(timeout=5)
            self.assertNotIn("Verified one completion", out)
            self.assertEqual(installer.returncode, 130, (out, err))
        with self.assertRaises(ProcessLookupError):
            os.kill(child_pid, 0)


if __name__ == "__main__":
    unittest.main()
