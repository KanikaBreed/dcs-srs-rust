#!/usr/bin/env python3
"""Desktop smoke against the Rust server (srs-server, loopback only).

Builds srs-server and the desktop test binary, starts the server on
127.0.0.1 with the same fixture passwords/EAM settings the stock
harness uses, then runs the identical desktop session smoke
(scripts/test_desktop.py) against it. Unlike the stock runner no
network namespace is needed: our server binds loopback explicitly.
"""
import json
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_desktop import verify_desktop  # noqa: E402


def free_port() -> int:
    with socket.socket() as reserve:
        reserve.bind(("127.0.0.1", 0))
        return reserve.getsockname()[1]


def wait_connectable(port: int, proc: subprocess.Popen, log: Path) -> None:
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"srs-server exited early:\n{log.read_text(errors='replace')}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"srs-server did not listen:\n{log.read_text(errors='replace')}")


def main() -> None:
    (ROOT / ".scratch").mkdir(exist_ok=True)
    subprocess.run(["cargo", "build", "--locked", "-p", "srs-server"], cwd=ROOT, check=True)
    binary = ROOT / "target" / "debug" / "srs-server"
    build = subprocess.run(
        ["cargo", "test", "--locked", "-p", "srs-desktop", "--lib", "--no-run",
         "--message-format=json"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True)
    artifacts = [json.loads(line) for line in build.stdout.splitlines()]
    test_binary = next(Path(item["executable"]) for item in artifacts
                       if item.get("reason") == "compiler-artifact" and item.get("executable")
                       and item["target"]["name"] == "srs_desktop")
    port = free_port()
    log = ROOT / ".scratch" / "srs-server.log"
    with open(log, "wb") as log_file:
        server = subprocess.Popen(
            [str(binary), "--bind", "127.0.0.1", "--port", str(port), "--eam",
             "--blue-password", "fixture-blue", "--red-password", "fixture-red",
             "--coalition-security"],
            cwd=ROOT, stdout=log_file, stderr=subprocess.STDOUT)
        try:
            wait_connectable(port, server, log)
            verify_desktop(f"127.0.0.1:{port}", test_binary)
            print("PASS: desktop smoke against Rust srs-server (control + voice relay).")
        finally:
            server.terminate()
            server.wait(timeout=5)


if __name__ == "__main__":
    main()
