#!/usr/bin/env python3
"""Check local Markdown file links and the Rust workspace."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parent.parent
IGNORED = {".git", "target", ".scratch", ".venv", "__pycache__", "graphify-out"}
LINK = re.compile(r"\[[^\]\n]*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")


def check_docs():
    errors = []
    count = 0
    for directory, children, filenames in os.walk(ROOT):
        children[:] = sorted(child for child in children if child not in IGNORED)
        for filename in sorted(filenames):
            if not filename.endswith(".md"):
                continue
            source = Path(directory) / filename
            count += 1
            try:
                lines = source.read_text(encoding="utf-8").splitlines()
            except UnicodeDecodeError as error:
                errors.append(
                    f"{source.relative_to(ROOT)}:{error.start}: invalid UTF-8 ({error.reason})")
                continue
            fence = None
            for number, line in enumerate(lines, 1):
                stripped = line.lstrip()
                if fence is None and stripped.startswith(("```", "~~~")):
                    fence = stripped[:3]
                    continue
                if fence is not None and stripped.startswith(fence):
                    fence = None
                    continue
                if fence is not None:
                    continue
                for match in LINK.finditer(line):
                    link = match.group(1).strip("<>")
                    parsed = urlsplit(link)
                    if parsed.scheme or parsed.netloc or not parsed.path:
                        continue
                    target = (source.parent / unquote(parsed.path)).resolve()
                    if not target.is_relative_to(ROOT) or not target.exists():
                        errors.append(f"{source.relative_to(ROOT)}:{number}: invalid local target {link}")
    errors.extend(check_pins())
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return False
    print(f"Checked local file targets in {count} Markdown files (not anchors or remote URLs).", flush=True)
    return True


def check_pins():
    """The upstream revision and stock-server digest are duplicated across
    scripts, CI and docs; fail if a future bump touches only some copies."""
    errors = []
    revisions = set()
    for relative in ("scripts/reference_fixtures.py", "scripts/test_reference_codec.py", "scripts/test_stock_client.py"):
        text = (ROOT / relative).read_text(encoding="utf-8")
        revisions.update(re.findall(r'REVISION\s*=\s*"([0-9a-f]{40})"', text))
    if len(revisions) != 1:
        errors.append(f"upstream SRS revision pins disagree or are missing: {sorted(revisions)}")
    else:
        pin = next(iter(revisions))
        for relative in (".github/workflows/ci.yml", "docs/PROTOCOL.md"):
            if pin not in (ROOT / relative).read_text(encoding="utf-8"):
                errors.append(f"{relative}: upstream revision pin {pin} is missing")
    digests = set(re.findall(
        r'SHA256\s*=\s*"([0-9a-f]{64})"',
        (ROOT / "scripts/test_stock_server.py").read_text(encoding="utf-8")))
    if len(digests) != 1:
        errors.append(f"stock-server SHA-256 pin missing or ambiguous: {sorted(digests)}")
    elif next(iter(digests)) not in (ROOT / "docs/SESSION.md").read_text(encoding="utf-8"):
        errors.append("docs/SESSION.md: stock-server SHA-256 pin is missing")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--docs-only", action="store_true", help="skip Rust build checks")
    args = parser.parse_args()
    if not check_docs():
        return 1
    if args.docs_only:
        return 0
    commands = [
        ["cargo", "fmt", "--all", "--", "--check"],
        ["cargo", "fmt", "--manifest-path", "fuzz/Cargo.toml", "--all", "--", "--check"],
        ["cargo", "clippy", "--workspace", "--all-targets", "--locked", "--", "-D", "warnings"],
        ["cargo", "test", "--workspace", "--locked"],
    ]
    for command in commands:
        print("Running: " + " ".join(command), flush=True)
        try:
            subprocess.run(command, cwd=ROOT, check=True)
        except FileNotFoundError:
            print("Cargo was not found. Install Rust through rustup and reopen your terminal.", file=sys.stderr)
            return 1
        except subprocess.CalledProcessError as error:
            return error.returncode
    return 0


if __name__ == "__main__":
    sys.exit(main())
