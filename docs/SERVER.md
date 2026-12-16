# Optional Rust SRS server

`srs-server` is an optional, wire-compatible SRS server written in Rust. It is **not** required by the desktop client (which speaks to any SRS 2.4.1.0-compatible server, stock or this one). This document tracks the phased implementation; upstream behaviour references are `ServerSync.cs` / `SRSClientSession.cs` at pinned `d01f540c` in [PROTOCOL.md](PROTOCOL.md).

## Running

```sh
cargo run -p srs-server -- [--bind <ip>] [--port <n>] [--eam|--no-eam]
    [--blue-password <pw>] [--red-password <pw>] [--version <srs-version>]
```

Defaults match upstream server-setting defaults: bind `0.0.0.0`, port `5002`, External AWACS Mode disabled, declared version `2.4.1.0`. SRS traffic is plaintext JSON/UDP — coalition passwords are join secrets, not transport encryption. Bind loopback (`--bind 127.0.0.1`) for tests.

`--config <server.cfg>` additionally loads a stock-format config file (`[section]` headers, `KEY = value`, `;`/`#` comments — the same sections/keys the stock runner writes). Typed keys (`SERVER_PORT`, `SERVER_IP`, `EXTERNAL_AWACS_MODE`, coalition passwords, `TEST_FREQUENCIES`, `GLOBAL_LOBBY_FREQUENCIES`, `RETRANSMISSION_NODE_LIMIT`, `COALITION_AUDIO_SECURITY`, `STRICT_RADIO_ENCRYPTION`, `SPECTATORS_AUDIO_DISABLED`) map to server fields; every other key is passed through verbatim in the settings dictionary (secret keys are never broadcast). CLI flags override file values; malformed lines or bad typed values fail startup with the line identified. When `--config` is used, the file is also watched (mtime/size poll every 2 s): edits are re-parsed onto the live config (parse failures keep the previous config and log to stderr), swapped in, and rebroadcast as `SERVER_SETTINGS` — live listeners never rebind.

## Control-plane behaviour (phase A)

- First-message registration with upstream's minimum-version gate (`1.9.0.0`): unversioned clients are disconnected; older versions receive `VERSION_MISMATCH` (flushed before close) and are disconnected. At most 1024 registered clients.
- `SYNC` replies carry the full roster (stored client JSON verbatim-curated like upstream), the settings dictionary (upstream defaults with this server's port/EAM overrides), and the declared version; the joining client's state is rebroadcast to everyone.
- `UPDATE` metadata merges and `RADIO_UPDATE` merges follow upstream change detection (metadata fields; radio equality with upstream's 500 Hz frequency tolerance, name excluded) with the 175 s forced-refresh suppression window (`CLIENT_UPDATE_INTERVAL_LIMIT - 5`).
- EAM passwords map to coalitions exactly like upstream (Blue `2`, Red `1`, anything else `0`/spectator); replies carry coalition only, then an `UPDATE` broadcast. EAM disconnect resets coalition/name and broadcasts empty radios to everyone except the sender.
- TCP disconnect removes the client and broadcasts `CLIENT_DISCONNECT`; `SERVER_SETTINGS` requests from clients rebroadcast the dictionary to all.
- Frames are bounded at 1 MiB (oversized disconnects — a deliberate fail-closed divergence; upstream has no cap but drops malformed lines, which we also do). Each session has a bounded 256-frame outbox; a slow consumer is evicted instead of upstream's 50 MB pending-buffer rule.

Deliberate divergences (documented in the crate docs): gateway message types are ignored; coalition passwords and the HTTP API key are sent empty in the settings dictionary rather than broadcast to every connecting client; duplicate-guid connections register only once (their meta/radio updates no-op, as upstream).

## Voice relay (phase B)

UDP shares the control port number. 22-byte identity datagrams register the sender's voice endpoint (for registered clients) and are always echoed; voice packets from registered clients are forwarded verbatim to endpoints whose stored radios can hear any carried segment, with upstream's rules: test frequencies loop back to the sender, global-lobby frequencies reach everyone, gateway-flagged clients receive everything, coalition security optionally restricts by coalition, spectator/muted senders can be dropped, and packets whose retransmission count exceeds the node limit are dropped. Eligibility ports upstream `CanHearTransmission` (500 Hz match, guard frequencies, intercom unit matching, decryptable-or-not matches both forward — receiving clients render undecryptable audio as noise). Extra CLI flags: `--test-frequencies/--global-frequencies <csv MHz>`, `--retransmission-node-limit <n>`, `--coalition-security`, `--strict-encryption`, `--spectators-audio-disabled`.

## Evidence

`srs-server` integration tests drive the real `srs-client` Session/VoiceConnection against it on loopback: SYNC/version, wrong-password rejection with spectator retry, Blue/Red authentication, cross-client radio observation through SYNC and live updates (frequency/guard/key fields), EAM leave/reset, disconnect removal, old-version rejection, disabled-EAM behaviour, voice relay to a tuned peer (cross-coalition by default), test-frequency loopback, retransmission hop-limit drops, coalition-security blocking, and untuned-peer silence. `scripts/test_rust_server.py` additionally runs the full desktop session smoke (control, voice, DCS fake-Lua phase) against the built server binary. Stock-wire client interop is covered by `scripts/test_stock_client.py`: the C# probe in `tools/stock-client-probe` links upstream's actual `TCPClientHandler`/`UDPVoiceHandler` (plus wire models/serializers) unchanged from the pinned `d01f540c` checkout and drives SYNC/version+settings, EAM Blue authentication, a radio update, UDP registration and 3+3 marker voice packets (decoded upstream-bound) through this server against a real `srs-client` peer, loopback only, no devices. The stock WPF application itself is not run. Remaining S01 phases: routing/policy parity beyond the above (LOS/distance/encryption-strictness effects are client-side already; server-side attenuation is not implemented upstream either), runtime administration, and packaging. Stock-format config files are supported (`--config`, phase C); parser/typed-field/override tests and a live CLI smoke cover it. A bounded loopback load probe (`crates/srs-server/examples/load_probe.rs`, phase D) connects N synthetic clients that authenticate, tune and transmit; at 25 clients × 25 frames on loopback, client 0 received 600/600 frames from all 24 peers (~1.3 s), and at 100 clients × 10 frames it heard all 99 peers (frame total is a lower bound — the listener stops once every sender has been heard). These are loopback smoke numbers, not capacity claims.
