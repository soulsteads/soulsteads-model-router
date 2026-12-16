"""Run the public quickstart with a real Router and local fixture model."""
from pathlib import Path
import stat
import sys
import subprocess
from tempfile import TemporaryDirectory
import time

from dashboard_http import BINARY, MODEL, ROOT, fixture_backend, reserve_port


release = sys.argv[1:] == ["--release"]
script = (ROOT / "install.sh").read_text()

with fixture_backend(complete_chat=True) as backend, TemporaryDirectory(prefix="rq-") as directory:
    start = time.monotonic()
    state = Path(directory) / "state"
    command = [
        "bash", "-s", "--", *(["--download"] if release else ["--binary", str(BINARY)]),
        "--upstream", f"http://127.0.0.1:{backend}/v1", "--model", MODEL,
        "--context", "4096", "--state", str(state), "--port", str(reserve_port()), "--check",
    ]
    first = subprocess.run(command, input=script, capture_output=True, text=True, timeout=240)
    elapsed = time.monotonic() - start
    key_file = state / "client.key"
    key = key_file.read_text().strip() if key_file.exists() else ""
    if first.returncode:
        output = first.stdout + first.stderr
        if key:
            output = output.replace(key, "[redacted]")
        raise AssertionError(f"quickstart exited {first.returncode}:\n{output[-4000:]}")
    assert stat.S_IMODE(key_file.stat().st_mode) == 0o600
    assert "Verified one completion" in first.stdout, first.stdout
    assert key not in first.stdout and key not in first.stderr
    second = subprocess.run(command, input=script, capture_output=True, text=True, timeout=10)
    assert second.returncode != 0 and "already exists" in second.stderr
    assert key_file.read_text().strip() == key
    if release:
        assert (state / "soulsteads-router").is_file()
        assert "Verified and extracted Model Router v0.3.0" in first.stdout
    assert elapsed < 300, elapsed
    print(f"Verified standalone quickstart and non-destructive rerun in {elapsed:.2f}s")
