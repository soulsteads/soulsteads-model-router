"""Run the public quickstart with a real Router and local fixture model."""
from pathlib import Path
import shlex
import stat
import sys
import subprocess
from tempfile import TemporaryDirectory
import time

from dashboard_http import BINARY, MODEL, ROOT, fixture_backend, reserve_port


release = sys.argv[1:] == ["--release"]
script = (ROOT / "install.sh").read_text()


def record_quickstart_call(body):
    if any(message.get("content") == "Reply with one short greeting."
           for message in body.get("messages", [])):
        quickstart_calls.append(True)

quickstart_calls = []
with fixture_backend(complete_chat=True, on_chat=record_quickstart_call) as backend, TemporaryDirectory(prefix="rq-") as directory:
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
    assert len(quickstart_calls) == 1
    second = subprocess.run(command, input=script, capture_output=True, text=True, timeout=10)
    assert second.returncode != 0 and "already exists" in second.stderr
    assert key_file.read_text().strip() == key
    if release:
        version = subprocess.check_output([state / "soulsteads-router", "--version"], text=True, timeout=5)
        assert version.strip() == "soulsteads-router 0.4.0", version
        assert "Verified and extracted Model Router v0.4.0" in first.stdout
    else:
        # The same real Router can serve, but its private logs cannot attest
        # the connection. The script must not dispatch the completion.
        wrapped = Path(directory) / "quiet-router"
        wrapped.write_text(f"#!/bin/sh\nRUST_LOG=off exec {shlex.quote(str(BINARY))} \"$@\"\n")
        wrapped.chmod(0o700)
        negative = command.copy()
        negative[negative.index("--binary") + 1] = str(wrapped)
        negative[negative.index("--state") + 1] = str(Path(directory) / "quiet")
        negative[negative.index("--port") + 1] = str(reserve_port())
        result = subprocess.run(negative, input=script, capture_output=True, text=True, timeout=15)
        assert result.returncode != 0, "quickstart reported success without child-owned log proof"
        assert "owns the connection" in result.stderr
        assert "Verified one completion" not in result.stdout
        assert len(quickstart_calls) == 1, "another completion reached the provider"
    assert elapsed < 300, elapsed
    print(f"Verified standalone quickstart and non-destructive rerun in {elapsed:.2f}s")
