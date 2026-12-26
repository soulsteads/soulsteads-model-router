#!/usr/bin/env python3
"""Exercise service installation without loading a service or contacting a provider."""

import argparse
import os
from pathlib import Path
import plistlib
import pwd
import subprocess
import sys
import tempfile


def invoke(binary: Path, env: dict[str, str], *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(binary), "service", "install", *args],
        env=env,
        text=True,
        capture_output=True,
        timeout=15,
        check=False,
    )


def check_install(binary: Path, env: dict[str, str], unit: Path, victim: Path) -> bytes:
    first = invoke(binary, env, "--user")
    if first.returncode:
        raise SystemExit(f"user install failed: {first.stderr}")
    initial = unit.read_bytes()
    second = invoke(binary, env, "--user")
    if second.returncode == 0 or not unit.is_file() or unit.read_bytes() != initial:
        raise SystemExit("second user install did not preserve the existing unit")

    unit.unlink()
    victim.write_text("unchanged", encoding="utf-8")
    unit.symlink_to(victim)
    symlinked = invoke(binary, env, "--user")
    if symlinked.returncode == 0 or not unit.is_symlink() or unit.readlink() != victim:
        raise SystemExit("user install did not preserve the symlinked unit")
    if victim.read_text(encoding="utf-8") != "unchanged":
        raise SystemExit("user install changed the symlink target")
    return initial


def check_launch_agent(binary: Path, root: Path) -> None:
    home = root / "home"
    xdg = root / "xdg config & < >"
    env = dict(os.environ, HOME=str(home), XDG_CONFIG_HOME=str(xdg))
    env.pop("SOULSTEADS_ROUTER_CONFIG", None)
    label = "org.soulsteads.router"
    unit = home / "Library" / "LaunchAgents" / f"{label}.plist"

    preview = invoke(binary, env, "--user", "--dry-run")
    if preview.returncode:
        raise SystemExit(f"user preview failed: {preview.stderr}")
    if preview.stdout.splitlines()[0:1] != [f"Would install {unit}"]:
        raise SystemExit("user preview did not target the LaunchAgents directory")
    if any(root.iterdir()):
        raise SystemExit("user --dry-run unexpectedly wrote to the fixture")

    plist = plistlib.loads(check_install(binary, env, unit, root / "victim"))
    if plist["Label"] != label or plist["RunAtLoad"] is not True:
        raise SystemExit("unexpected LaunchAgent label or login behavior")
    if plist["ProgramArguments"] != [str(binary), str(home / ".soulsteads" / "router" / "config.yaml")]:
        raise SystemExit("LaunchAgent did not preserve the executable and new product policy paths")
    if plist["EnvironmentVariables"]["XDG_CONFIG_HOME"] != str(xdg):
        raise SystemExit("LaunchAgent did not preserve XDG_CONFIG_HOME")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", required=True, type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file():
        raise SystemExit(f"binary is not a regular file: {binary}")
    if os.getuid() == 0:
        raise SystemExit("fixture requires a non-root invoking account")

    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary).resolve()
        if sys.platform == "darwin":
            check_launch_agent(binary, root)
            return

        account = pwd.getpwuid(os.getuid()).pw_name
        xdg = root / "xdg config $percent%"
        env = dict(os.environ, HOME=str(root / "home"), XDG_CONFIG_HOME=str(xdg))
        env.pop("SOULSTEADS_ROUTER_CONFIG", None)
        expected_config = root / "home" / ".soulsteads" / "router" / "config.yaml"

        user_preview = invoke(binary, env, "--user", "--dry-run")
        if user_preview.returncode:
            raise SystemExit(f"user preview failed: {user_preview.stderr}")
        serialized_config = str(expected_config).replace("$", "$$").replace("%", "%%")
        if serialized_config not in user_preview.stdout:
            raise SystemExit("user preview did not use the absolute Soulsteads policy path")
        if "Environment=\"XDG_CONFIG_HOME=" not in user_preview.stdout:
            raise SystemExit("user preview did not quote the environment assignment")
        explicit = root / "policy $percent%" / "config.yaml"
        explicit_env = dict(env, SOULSTEADS_ROUTER_CONFIG=str(explicit))
        explicit_preview = invoke(binary, explicit_env, "--user", "--dry-run")
        if explicit_preview.returncode or str(explicit).replace("$", "$$").replace("%", "%%") not in explicit_preview.stdout:
            raise SystemExit("user preview did not safely serialize literal ExecStart arguments")
        for directive in ("ProtectSystem=", "ProtectHome=", "ReadWritePaths=", "PrivateTmp="):
            if directive in user_preview.stdout:
                raise SystemExit(f"user preview contains namespace-dependent sandboxing: {directive}")
        if "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX" not in user_preview.stdout:
            raise SystemExit("user preview did not retain supported IPv4, IPv6, and Unix sockets")
        if "WantedBy=default.target" not in user_preview.stdout:
            raise SystemExit("user preview did not target the user default target")
        if (xdg / "systemd").exists():
            raise SystemExit("user --dry-run unexpectedly wrote a unit")

        system_preview = invoke(binary, env, "--system", "--run-as", account, "--dry-run")
        if system_preview.returncode:
            raise SystemExit(f"system preview failed: {system_preview.stderr}")
        if "/etc/systemd/system/soulsteads-router.service" not in system_preview.stdout:
            raise SystemExit("system preview did not use the fixed unit directory")
        if f"User={account}" not in system_preview.stdout:
            raise SystemExit("system preview did not set the requested non-root account")
        for directive in ("ProtectSystem=strict", "ProtectHome=read-only", "ReadWritePaths=", "PrivateTmp=yes",
                          "/etc/soulsteads/router/config.yaml", "RuntimeDirectory=soulsteads-router",
                          "RuntimeDirectoryMode=0700", "StateDirectory=soulsteads/router", "StateDirectoryMode=0700"):
            if directive not in system_preview.stdout:
                raise SystemExit(f"system preview omitted system sandboxing: {directive}")
        if "WantedBy=multi-user.target" not in system_preview.stdout:
            raise SystemExit("system preview did not target multi-user.target")

        unit = xdg / "systemd" / "user" / "soulsteads-router.service"
        check_install(binary, env, unit, root / "victim")


if __name__ == "__main__":
    main()
