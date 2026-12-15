# Optional Rust SRS server

`srs-server` is an optional, wire-compatible SRS server written in Rust. It is **not** required by the desktop client (which speaks to any SRS 2.4.1.0-compatible server, stock or this one). This document tracks the phased implementation; upstream behaviour references are `ServerSync.cs` / `SRSClientSession.cs` at pinned `d01f540c` in [PROTOCOL.md](PROTOCOL.md).

## Running (phase A: control plane)

```sh
cargo run -p srs-server -- [--bind <ip>] [--port <n>] [--eam|--no-eam]
    [--blue-password <pw>] [--red-password <pw>] [--version <srs-version>]
```

Defaults match upstream server-setting defaults: bind `0.0.0.0`, port `5002`, External AWACS Mode disabled, declared version `2.4.1.0`. SRS traffic is plaintext JSON/UDP — coalition passwords are join secrets, not transport encryption. Bind loopback (`--bind 127.0.0.1`) for tests.

## Phase A behaviour (control plane)

- First-message registration with upstream's minimum-version gate (`1.9.0.0`): unversioned clients are disconnected; older versions receive `VERSION_MISMATCH` (flushed before close) and are disconnected. At most 1024 registered clients.
- `SYNC` replies carry the full roster (stored client JSON verbatim-curated like upstream), the settings dictionary (upstream defaults with this server's port/EAM overrides), and the declared version; the joining client's state is rebroadcast to everyone.
- `UPDATE` metadata merges and `RADIO_UPDATE` merges follow upstream change detection (metadata fields; radio equality with upstream's 500 Hz frequency tolerance, name excluded) with the 175 s forced-refresh suppression window (`CLIENT_UPDATE_INTERVAL_LIMIT - 5`).
- EAM passwords map to coalitions exactly like upstream (Blue `2`, Red `1`, anything else `0`/spectator); replies carry coalition only, then an `UPDATE` broadcast. EAM disconnect resets coalition/name and broadcasts empty radios to everyone except the sender.
- TCP disconnect removes the client and broadcasts `CLIENT_DISCONNECT`; `SERVER_SETTINGS` requests from clients rebroadcast the dictionary to all.
- Frames are bounded at 1 MiB (oversized disconnects — a deliberate fail-closed divergence; upstream has no cap but drops malformed lines, which we also do). Each session has a bounded 256-frame outbox; a slow consumer is evicted instead of upstream's 50 MB pending-buffer rule.

Deliberate divergences (documented in the crate docs): gateway message types are ignored; coalition passwords and the HTTP API key are sent empty in the settings dictionary rather than broadcast to every connecting client; duplicate-guid connections register only once (their meta/radio updates no-op, as upstream).

## Evidence

`srs-server` integration tests drive the real `srs-client` Session against it on loopback: SYNC/version, wrong-password rejection with spectator retry, Blue/Red authentication, cross-client radio observation through SYNC and live updates (frequency/guard/key fields), EAM leave/reset, disconnect removal, old-version rejection, and disabled-EAM behaviour. UDP voice relay, routing/policy parity (coalition security, LOS/distance, encryption strictness), administration, and packaging are later phases (S01 in TASKS.md).
