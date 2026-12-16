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
    http_port = free_port()
    log = ROOT / ".scratch" / "srs-server.log"
    with open(log, "wb") as log_file:
        server = subprocess.Popen(
            [str(binary), "--bind", "127.0.0.1", "--port", str(port), "--eam",
             "--blue-password", "fixture-blue", "--red-password", "fixture-red",
             "--coalition-security",
             "--http", "--http-bind", "127.0.0.1", "--http-port", str(http_port),
             "--http-api-key", "fixture-admin-key",
             "--banned-file", str(ROOT / ".scratch" / "banned.txt")],
            cwd=ROOT, stdout=log_file, stderr=subprocess.STDOUT)
        try:
            wait_connectable(port, server, log)
            wait_connectable(http_port, server, log)
            # HTTP administration CLI path: unauthenticated is 401,
            # the fixture key exports the (still empty) roster.
            def http_get(key):
                with socket.create_connection(("127.0.0.1", http_port), timeout=5) as conn:
                    headers = "".join(
                        f"X-API-KEY: {value}\r\n" for value in [key] if value)
                    conn.sendall(
                        f"GET /clients HTTP/1.1\r\nHost: 127.0.0.1\r\n{headers}\r\n".encode())
                    response = b""
                    while chunk := conn.recv(4096):
                        response += chunk
                head, _, body = response.partition(b"\r\n\r\n")
                return int(head.split()[1]), body.decode()
            assert http_get(None)[0] == 401, "unauthenticated /clients must be 401"
            status, body = http_get("fixture-admin-key")
            assert status == 200 and '"Clients":[]' in body, body
            verify_desktop(f"127.0.0.1:{port}", test_binary)
            print("PASS: desktop smoke against Rust srs-server (control + voice relay).")
        finally:
            server.terminate()
            server.wait(timeout=5)


if __name__ == "__main__":
    main()
