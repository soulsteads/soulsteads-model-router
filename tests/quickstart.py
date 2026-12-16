"""Run the public quickstart with a real Router and local fixture model."""
from pathlib import Path
import stat
import subprocess
from tempfile import TemporaryDirectory
import time

from dashboard_http import BINARY, MODEL, ROOT, fixture_backend, reserve_port


with fixture_backend() as backend, TemporaryDirectory(prefix="rq-") as directory:
    start = time.monotonic()
    state = Path(directory) / "state"
    command = [
        "bash", str(ROOT / "scripts/quickstart.sh"), "--binary", str(BINARY),
        "--upstream", f"http://127.0.0.1:{backend}/v1", "--model", MODEL,
        "--context", "4096", "--state", str(state), "--port", str(reserve_port()), "--check",
    ]
    first = subprocess.run(command, check=True, capture_output=True, text=True, timeout=125)
    elapsed = time.monotonic() - start
    key_file = state / "client.key"
    key = key_file.read_text().strip()
    assert stat.S_IMODE(key_file.stat().st_mode) == 0o600
    assert "Verified one completion" in first.stdout, first.stdout
    assert key not in first.stdout and key not in first.stderr
    second = subprocess.run(command, capture_output=True, text=True, timeout=10)
    assert second.returncode != 0 and "already exists" in second.stderr
    assert key_file.read_text().strip() == key
    print(f"Verified standalone quickstart and non-destructive rerun in {elapsed:.2f}s")
