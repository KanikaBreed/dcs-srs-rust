# License inventory and distribution review

`scripts/license_inventory.py` reads the locked Cargo metadata and prints package names, versions, and license expressions. It does not change dependencies, fetch credentials, or approve redistribution.

```sh
python3 scripts/license_inventory.py
python3 scripts/license_inventory.py --transitive
```

The default report covers direct dependencies of workspace packages. `--transitive` walks the locked dependency graph, including other-platform and optional packages; those are not necessarily linked into a particular build. Packages without a license expression are labeled `UNKNOWN` and must be reviewed before distribution.

This inventory supports, but does not complete, `L01`. A maintainer still needs to review applicable license texts, source-availability obligations, native system libraries, trademark limits, and the iOS/App Store distribution route. No store submission or release is authorized by this script.

## Review snapshot (2026-12-20, `aa8d94f`)

- Direct inventory: 34 packages, **0 without a license expression**.
  Transitive inventory: ~610 packages, also **0 without a license
  expression**.
- Copyleft surface is contained: the workspace is `GPL-3.0-only`;
  the only `GPL-3.0-only` third-party dependency is `sori-mp3-enc`
  (same license). Slint 1.19.0 components carry
  `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR
  LicenseRef-Slint-Software-3.0`; this project distributes under the
  **GPL-3.0-only** option (recorded in [NOTICE.md](../NOTICE.md)),
  so the royalty-free/Slint-Software alternatives are not used.
  Everything else is MIT/Apache-2.0/BSD/Zlib/ISC/Unlicense/BSL-1.0
  or a permissive `OR` expression.
- Native/system libraries are not in Cargo metadata and must be
  reviewed separately: libopus 1.6.1 (bundled by `opusic-sys`,
  BSD-style; `licenses/opus-COPYING.txt` retained), SDL 3.4.22
  (bundled by `sdl3-sys`, Zlib; `licenses/SDL3-*.txt` retained),
  RNNoise via `nnnoiseless` (BSD-3-Clause). ALSA, X11/XCB,
  fontconfig, libudev and D-Bus are host-supplied on Linux; WASAPI
  and CoreAudio are platform APIs. `scripts/package_release.py`
  copies `LICENSE`, `NOTICE.md` and `licenses/` into release
  archives, but a full corresponding-source offer and per-platform
  notice bundle are still packaging gates (T06).
- Trademark: [NOTICE.md](../NOTICE.md) records that DCS/SRS/Aurora
  names identify references only and that this project claims no
  endorsement; no trademark licence is sought or assumed.
- **Still open for L01**: maintainer review of the actual license
  texts (this snapshot is expression-level only), source-availability
  mechanics for binary releases, and the iOS/App Store route — GPL
  source-distribution obligations versus App Store terms remain an
  unresolved decision, not a finding that either route works.

`crates/srs-mobile` is original, dependency-free lifecycle-preparation code. It adds no third-party mobile SDK or asset. Native Android/iOS adapter and asset reviews remain separate work.
