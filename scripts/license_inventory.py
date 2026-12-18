#!/usr/bin/env python3
"""Print locked Rust dependency license expressions using cargo metadata.

This is an inventory aid, not a legal review or a distribution approval. It
reads only package names, versions, and license fields; it does not modify the
lockfile or fetch credentials.
"""

import argparse
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--transitive",
        action="store_true",
        help="include transitive dependencies instead of only workspace direct dependencies",
    )
    args = parser.parse_args()
    result = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    metadata = json.loads(result.stdout)
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    workspace = set(metadata["workspace_members"])

    if args.transitive:
        selected = set(workspace)
        pending = list(workspace)
        while pending:
            node = nodes.get(pending.pop())
            if node is None:
                continue
            for dependency in node["dependencies"]:
                if dependency not in selected:
                    selected.add(dependency)
                    pending.append(dependency)
    else:
        selected = {
            dependency
            for member in workspace
            for dependency in nodes.get(member, {}).get("dependencies", [])
        }

    rows = []
    for package_id in selected:
        package = packages.get(package_id)
        if package is None:
            continue
        rows.append(
            (
                package["name"],
                package["version"],
                package.get("license") or "UNKNOWN",
                package_id in workspace,
            )
        )
    rows.sort(key=lambda row: (row[0], row[1]))
    for name, version, license_expression, is_workspace in rows:
        kind = "workspace" if is_workspace else "dependency"
        print(f"{name}\t{version}\t{license_expression}\t{kind}")
    unknown = [row for row in rows if row[2] == "UNKNOWN"]
    print(
        f"Inventoried {len(rows)} packages; {len(unknown)} have no license expression.",
        file=sys.stderr,
    )
    if unknown:
        print("Review packages with UNKNOWN before distribution.", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
