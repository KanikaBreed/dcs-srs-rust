# Release and update policy

There is no updater yet, and no application release has been published. Repository initialization is not a release. Publish releases or submit to an app store only when requested by a maintainer.

## Release artifacts workflow

`.github/workflows/release.yml` builds unsigned release archives from the committed lockfile on macOS, Windows, and Linux:

- **Manual dispatch** (`workflow_dispatch`): builds `srs-server` + `srs-desktop` (`cargo build --locked --release`), packages them with `LICENSE`, `NOTICE.md`, and the `licenses/` texts via `scripts/package_release.py` into deterministic `dcs-srs-rust-<version>-<target>.tar.gz` (zip on Windows) archives with `.sha256` sidecars (`sha256sum -c` compatible), and uploads them as workflow artifacts. The version is the workspace version with a `-dev.<short-sha>` suffix.
- **Tag push** (`v*`): same archives (plain version), additionally attached to a GitHub release created for the tag with generated notes. Tagging is the maintainer's publish decision; deleting a tag does not delete a published release.

Artifacts are unsigned (sha256 sidecars only) and there is no installer, auto-update, or store pipeline yet (see the future checklist below). The proposed update-service design (signed manifest, deliberate download, staging, rollback) is in [UPDATE.md](UPDATE.md) — proposal only, not implemented. Verify a download with `sha256sum -c <archive>.sha256` before running it. Archive contents are deterministic (pinned entry timestamps), so identical inputs produce identical archives.

## Future release checklist

1. Select an explicit version and reviewed source commit; distinguish app version from SRS compatibility version.
2. Verify relevant CI for that commit and actual device/interoperability evidence.
3. Build platform artifacts from that source with the committed dependency lockfile.
4. Record supported OS/device combinations, tested SRS versions, known limitations, and upgrade behavior.
5. Verify redistribution notices, source availability, native dependencies, and signing ownership.
6. Check artifact hashes, executable version reporting, installation, rollback, and configuration preservation.
7. Publish accurate notes and source references; update README and tasks.

Use semantic versions for application releases. Keep prereleases clearly labeled. Update signatures, installers, a store pipeline, and a task-archive script are future work, not assumed infrastructure.

## Platform distribution

Desktop packaging must preserve user configuration and avoid overwriting an upstream SRS installation. Android distribution needs proper signing and runtime-permission behavior. iOS distribution requires a verified licensing and signing route. Signing keys, store credentials, and APNs credentials stay in appropriate private infrastructure, never in Git.

An eventual updater must authenticate downloaded artifacts and handle interrupted updates/rollback; the design proposal for that reviewed feature is [UPDATE.md](UPDATE.md). There is no automatic update behavior in the scaffold.

Local validation builds can be prepared with `python3 scripts/build_desktop.py`; [DESKTOP_VALIDATION.md](DESKTOP_VALIDATION.md) records the manifest and human checks. This helper does not sign, install, upload or publish packages.
