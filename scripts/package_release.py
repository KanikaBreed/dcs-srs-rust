#!/usr/bin/env python3
"""Stage release binaries into a versioned archive with a sha256 sidecar.

Used by .github/workflows/release.yml; also runnable locally against
existing `cargo build --release` outputs. Archives are deterministic:
entry timestamps are pinned (tar mtime 0, zip epoch date), so the
same inputs produce byte-identical archives.
"""

import argparse
import hashlib
import sys
import tarfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BINARIES = ("srs-server", "srs-desktop")
TEXTS = ("LICENSE", "NOTICE.md")


def find_binary(bin_dir: Path, name: str) -> Path:
    for candidate in (bin_dir / name, bin_dir / f"{name}.exe"):
        if candidate.is_file():
            return candidate
    raise SystemExit(f"missing binary {name} in {bin_dir} (build --release first)")


def sha256_hex(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="application version, e.g. 0.1.0")
    parser.add_argument("--target", required=True, help="target triple, e.g. x86_64-unknown-linux-gnu")
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target" / "release")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist")
    parser.add_argument("--format", choices=("auto", "tar.gz", "zip"), default="auto")
    args = parser.parse_args()

    fmt = args.format
    if fmt == "auto":
        fmt = "zip" if sys.platform.startswith("win") else "tar.gz"
    stage_name = f"dcs-srs-rust-{args.version}-{args.target}"
    archive_name = f"{stage_name}.{fmt}"
    args.out_dir.mkdir(parents=True, exist_ok=True)
    archive_path = args.out_dir / archive_name

    files: dict[str, Path] = {}
    for name in BINARIES:
        files[name] = find_binary(args.bin_dir, name)
    for text in TEXTS:
        source = ROOT / text
        if not source.is_file():
            raise SystemExit(f"missing required license text {source}")
        files[text] = source
    licenses_dir = ROOT / "licenses"
    if licenses_dir.is_dir():
        for path in sorted(licenses_dir.rglob("*")):
            if path.is_file():
                files[str(path.relative_to(ROOT))] = path

    if fmt == "tar.gz":
        import gzip

        with open(archive_path, "wb") as raw:
            with gzip.GzipFile(filename="", mode="wb", compresslevel=6, mtime=0, fileobj=raw) as gz:
                with tarfile.open(fileobj=gz, mode="w", format=tarfile.PAX_FORMAT) as tar:
                    for arcname, source in files.items():
                        info = tar.gettarinfo(str(source), arcname=f"{stage_name}/{arcname}")
                        info.mtime = 0
                        with source.open("rb") as handle:
                            tar.addfile(info, handle)
    else:
        with zipfile.ZipFile(archive_path, "w", zipfile.ZIP_DEFLATED) as zf:
            for arcname, source in files.items():
                info = zipfile.ZipInfo(f"{stage_name}/{arcname}", date_time=(1980, 1, 1, 0, 0, 0))
                info.external_attr = 0o755 << 16 if source.suffix != ".md" else 0o644 << 16
                zf.writestr(info, source.read_bytes())

    digest = sha256_hex(archive_path)
    sidecar = archive_path.with_name(f"{archive_name}.sha256")
    sidecar.write_text(f"{digest}  {archive_name}\n", encoding="utf-8")
    print(f"{archive_path} ({archive_path.stat().st_size} bytes)")
    print(f"{sidecar} sha256={digest}")
    for arcname in files:
        print(f"  {stage_name}/{arcname}")


if __name__ == "__main__":
    main()
