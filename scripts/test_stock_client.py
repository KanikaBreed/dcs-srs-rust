#!/usr/bin/env python3
"""Stock-wire client interop against the Rust server (S01, loopback only).

Builds the C# stock-client probe (tools/stock-client-probe), which links the
upstream SRS client's actual TCP/UDP networking handlers unchanged from the
pinned reference checkout, starts the Rust srs-server on 127.0.0.1 with EAM
enabled, and drives the full exchange through it:

- stock handlers: SYNC/version+settings, EAM Blue authentication, radio
  update, UDP registration, 3 marker voice packets out, 3 back in (decoded
  with the upstream UDPVoicePacket decoder);
- Rust peer (crates/srs-client/examples/stock_interop_peer.rs): observes the
  stock client's roster/radio state through its own Session and verifies the
  marker packets, then replies.

No audio devices are opened and no traffic leaves loopback. The stock WPF
application itself is not run; coverage is the upstream Common networking
layer the application uses (TCPClientHandler/UDPVoiceHandler at d01f540c).
"""

import argparse
import os
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REVISION = "d01f540ce5e363e9ac841775c8f7e2253138cd81"
STOCK_GUID = "STOCKCLIENTPROBE000001"
PEER_GUID = "RUSTINTEROPPEER0000001"
BLUE_PASSWORD = "fixture-blue"
RED_PASSWORD = "fixture-red"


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
    raise RuntimeError("srs-server did not listen within 10 seconds")


def verify_reference(reference: Path) -> None:
    revision = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=reference, text=True).strip()
    if revision != REVISION:
        raise SystemExit(f"Expected upstream {REVISION}, got {revision}")
    dirty = subprocess.check_output(
        ["git", "status", "--porcelain", "--untracked-files=no"],
        cwd=reference, text=True)
    if dirty:
        raise SystemExit("Reference has tracked changes; use a clean checkout")


def tail(path: Path, lines: int = 40) -> str:
    try:
        return "\n".join(path.read_text(errors="replace").splitlines()[-lines:])
    except OSError:
        return "<no log>"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", type=Path,
                        help="clean pinned upstream checkout "
                             "(default: $SRS_REFERENCE_ROOT or a sibling DCS-SRS-reference)")
    parser.add_argument("--compatibility-mode", choices=["stock", "mixed", "modern-only"],
                        default="stock", help="server compatibility policy to test")
    parser.add_argument("--client-assembly-version", default="2.4.1.0",
                        help="assembly version declared by the stock client probe")
    parser.add_argument("--expect-rejection", action="store_true",
                        help="expect the legacy client to be rejected with VERSION_MISMATCH")
    args = parser.parse_args()
    if args.reference is None:
        candidates = [os.environ.get("SRS_REFERENCE_ROOT"),
                      ROOT.parent / "DCS-SRS-reference",
                      ROOT.parent.parent.parent / "DCS-SRS-reference"]
        args.reference = next(
            (Path(c) for c in candidates if c and
             (Path(c) / "Common/Network/Client/TCPClientHandler.cs").exists()),
            ROOT.parent / "DCS-SRS-reference")
    reference = args.reference.resolve()
    if not (reference / "Common/Network/Client/TCPClientHandler.cs").exists():
        raise SystemExit(f"upstream TCPClientHandler.cs not found under {reference} "
                         "(pass --reference <pinned checkout>)")
    verify_reference(reference)

    scratch = ROOT / ".scratch" / "stock-client-probe"
    scratch.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_NOLOGO="1")

    subprocess.run(["cargo", "build", "--locked", "-p", "srs-server",
                    "-p", "srs-client", "--bins", "--examples"],
                   cwd=ROOT, check=True)
    project = ROOT / "tools/stock-client-probe/StockClientProbe.csproj"
    subprocess.run(["dotnet", "build", str(project),
                    f"-p:SrsReferenceRoot={reference}",
                    f"-p:AssemblyVersion={args.client_assembly_version}"],
                   cwd=ROOT, env=env, check=True)
    probe_dll = ROOT / "tools/stock-client-probe/bin/Debug/net10.0/StockClientProbe.dll"
    if not probe_dll.exists():
        raise SystemExit(f"stock probe build produced no {probe_dll}")

    port = free_port()
    logs = {name: scratch / f"{name}.log" for name in ("server", "peer", "stock")}
    handles = {name: open(logs[name], "wb") for name in logs}
    processes = []
    try:
        server = subprocess.Popen(
            [str(ROOT / "target/debug/srs-server"), "--bind", "127.0.0.1",
             "--port", str(port), "--eam",
             "--compatibility-mode", args.compatibility_mode,
             "--blue-password", BLUE_PASSWORD,
             "--red-password", RED_PASSWORD,
             "--coalition-security"],
            cwd=ROOT, stdout=handles["server"], stderr=subprocess.STDOUT)
        processes.append(server)
        wait_connectable(port, server, logs["server"])

        peer = None
        if not args.expect_rejection:
            peer = subprocess.Popen(
                [str(ROOT / "target/debug/examples/stock_interop_peer"),
                 f"127.0.0.1:{port}", STOCK_GUID, BLUE_PASSWORD],
                cwd=ROOT, stdout=handles["peer"], stderr=subprocess.STDOUT)
            processes.append(peer)
        stock = subprocess.Popen(
            ["dotnet", str(probe_dll), f"127.0.0.1:{port}", STOCK_GUID,
             "StockProbe", BLUE_PASSWORD, PEER_GUID],
            cwd=ROOT, env=env, stdout=handles["stock"], stderr=subprocess.STDOUT)
        processes.append(stock)

        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            stock_done = stock.poll() is not None
            peer_done = True if args.expect_rejection else peer.poll() is not None
            if peer_done and stock_done:
                break
            if server.poll() is not None:
                raise RuntimeError("srs-server exited during the probe:\n" + tail(logs["server"]))
            time.sleep(0.1)
        else:
            raise RuntimeError("probe timed out after 90 seconds")

        if args.expect_rejection:
            if stock.returncode == 0:
                raise RuntimeError("legacy client unexpectedly connected")
            stock_log = logs["stock"].read_text(errors="replace")
            if "version mismatch" not in stock_log.lower():
                raise RuntimeError("legacy client failed without VERSION_MISMATCH:\n" + tail(logs["stock"]))
            print(f"PASS: legacy client {args.client_assembly_version} rejected by {args.compatibility_mode} server with VERSION_MISMATCH.")
            return

        for name, proc in (("stock", stock), ("peer", peer)):
            if proc.returncode != 0:
                raise RuntimeError(
                    f"{name} probe exited {proc.returncode}:\n--- {name} log (tail) ---\n{tail(logs[name])}")
        if "PASS: stock TCP/UDP handlers" not in logs["stock"].read_text(errors="replace"):
            raise RuntimeError("stock probe exited 0 without its PASS marker:\n" + tail(logs["stock"]))
        if "PASS: Rust peer observed stock" not in logs["peer"].read_text(errors="replace"):
            raise RuntimeError("Rust peer exited 0 without its PASS marker:\n" + tail(logs["peer"]))
        print("PASS: upstream stock-wire handlers <-> Rust srs-server <-> Rust srs-client peer "
              "(SYNC/EAM/radio/UDP voice both directions, loopback).")
        print(f"Logs: {scratch}")
    finally:
        for proc in processes:
            if proc.poll() is None:
                proc.terminate()
        for proc in processes:
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        for handle in handles.values():
            handle.close()


if __name__ == "__main__":
    main()
