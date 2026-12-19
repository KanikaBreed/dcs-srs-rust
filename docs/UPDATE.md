# Update service — design proposal

**Status:** check-only first scope selected on 2026-12-19, but implementation is deferred because no release public Ed25519 verification key exists. No updater code, manifest signing, automatic download, or new dependencies are implemented. The selected first slice would be manifest fetch + signature verification + user-facing offer only. Maintainer-offline signing-key custody was selected; no key material belongs in Git or chat. [RELEASES.md](RELEASES.md) requires the updater to authenticate artifacts and handle interruption/rollback as a separately reviewed feature.

## Goals

- Let a user learn that a newer signed release exists and download it deliberately, without any silent or automatic replacement.
- Authenticate everything the updater acts on: the release manifest and the archive it names.
- Never lose the user's profile, recordings, custom presets, or channel preset files.
- Recover cleanly from an interrupted download, crash, or a failed new version.

Upstream's updater checks GitHub releases and prompts the user; the role (notify + explicit install) is preserved. Our transport and trust model are different because we publish signed archives ourselves.

## Threat model

- The network, mirror, or release asset list can be tampered with: every action is gated by a signature made with a key that is not on the machine.
- A stale manifest must not be usable to downgrade: the client only offers versions newer than the installed one.
- A partially downloaded or corrupted archive must never be installed: hash + signature check happen before any swap.
- Installation must not require writing into the running executable on Windows: the swap is performed by a separate process at restart.
- User data lives beside the profile, never inside the install directory; an update replaces binaries and license texts only.

## Proposed manifest and signing

A release attaches one manifest per release, for example `update-manifest.json`:

```json
{
  "schema": 1,
  "version": "0.2.0",
  "published": "2026-12-17T00:00:00Z",
  "artifacts": [
    { "target": "x86_64-unknown-linux-gnu", "file": "dcs-srs-rust-0.2.0-x86_64-unknown-linux-gnu.tar.gz", "sha256": "…", "size": 12345678 },
    { "target": "x86_64-pc-windows-msvc", "file": "dcs-srs-rust-0.2.0-x86_64-pc-windows-msvc.zip", "sha256": "…", "size": 12345678 }
  ]
}
```

- The canonical bytes of the manifest (UTF-8, no trailing whitespace) are signed with a detached Ed25519 signature (`update-manifest.json.sig`); the verification key is compiled into the application, not fetched.
- The release workflow produces the manifest and signature from the already-built archives' `.sha256` sidecars; the signing key is an offline/CI secret that exists only in the release environment and is never in Git. A key rotation ships a new verifier build first.
- The verifier rejects unknown schema versions, duplicate/missing targets, non-hex hashes, oversized manifests, and signatures that do not verify. Only after verification is the JSON parsed into update decisions.
- The client compares the manifest version with the running application version using semantic-version ordering (`0.1.0 < 0.2.0`), independent of the SRS compatibility version. Only strictly newer versions are offered.

## Later, separately approved flow (deliberate, never silent)

The download, staging, restart swap, and rollback steps below are not part of the selected check-only first slice.

1. **Check** — user action (Help → Check for updates). One bounded HTTPS request to the pinned release manifest URL. No identifiers, no telemetry. On failure the UI says so and changes nothing.
2. **Offer** — show version, release notes link, and archive size. No download without a second explicit action.
3. **Download** — stream to a temp file beside the install location (bounded by the manifest `size`), computing SHA-256 while writing. Abort/cleanup on error or cancellation. Verify hash and signature before proceeding.
4. **Stage** — extract binaries/license texts into a versioned staging directory (`updates/<version>/`), verify extracted file hashes, and write a small `pending.json` marker (target version, install directory, backup path).
5. **Apply on restart** — a tiny helper process (or the next launch before the UI starts) moves the current binaries to `updates/previous/`, moves the staged binaries into place, and starts the new binary with a `--confirm-update` marker. If the new binary fails to start (watchdog or explicit error), the helper restores `updates/previous/`.
6. **Confirm** — the new version clears `pending.json` and removes the staging directory once the main window is ready.

## Rollback and interruption rules

- Interrupted download: partial temp file is deleted on startup/cancel; no marker, no swap.
- Interrupted swap: the pending marker records the step; next launch finishes or reverts from `updates/previous/`. Swaps are renames on the same filesystem so they are atomic per file; the helper verifies each binary's hash before and after the move.
- Failed new version: restore previous binaries, leave profile untouched, report the failure and keep the old version running.
- Never delete `updates/previous/` until the new version has confirmed a successful start twice (or an explicit cleanup action); this gives a manual rollback path too.
- All files and markers live under the user configuration/data directory (per [DESKTOP.md](DESKTOP.md) path rules); nothing is written to system directories, and no elevation is requested.

## Dependencies and review items

- Manifest verification needs an Ed25519 implementation; the workspace currently has none. Candidate: `ed25519-dalek` (BSD-3-Clause) with `rand_core` only if key generation is kept out of the client; licence review, pinning, and an independent test-vector check are required before adding it.
- HTTPS client inside the desktop app: either reuse a narrow blocking HTTP client in the worker (bounded timeout, size, redirect policy) or keep check/download outside the UI process. This is the main new dependency proposal and needs explicit approval.
- Signing key custody, rotation procedure, and whether the CI release workflow may hold the signing secret (or a maintainer signs manually) are maintainer decisions.
- Desktop-only initially; Android/iOS updates go through platform store mechanisms later.

## Open decisions for the maintainer

1. Provide or approve the release public Ed25519 verification key and the exact Ed25519/HTTPS crate choices, then complete license review before any code lands. Until then, keep the updater design-only.
2. Maintainer-offline signing-key custody was selected. Document the manual signing and rotation procedure before any signed release.
3. Check-only scope was selected: manifest fetch + verify + offer, with no download in the first slice. Implementation is deferred until the release public key exists.
4. Where the check lives in the UI (Help page version line vs Settings).
