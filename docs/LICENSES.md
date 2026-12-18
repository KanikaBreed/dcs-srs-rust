# License inventory and distribution review

`scripts/license_inventory.py` reads the locked Cargo metadata and prints package names, versions, and license expressions. It does not change dependencies, fetch credentials, or approve redistribution.

```sh
python3 scripts/license_inventory.py
python3 scripts/license_inventory.py --transitive
```

The default report covers direct dependencies of workspace packages. `--transitive` walks the locked dependency graph, including other-platform and optional packages; those are not necessarily linked into a particular build. Packages without a license expression are labeled `UNKNOWN` and must be reviewed before distribution.

This inventory supports, but does not complete, `L01`. A maintainer still needs to review applicable license texts, source-availability obligations, native system libraries, trademark limits, and the iOS/App Store distribution route. No store submission or release is authorized by this script.

`crates/srs-mobile` is original, dependency-free lifecycle-preparation code. It adds no third-party mobile SDK or asset. Native Android/iOS adapter and asset reviews remain separate work.
