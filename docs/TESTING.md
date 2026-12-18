# Testing and acceptance

## Checks available today

```sh
python3 scripts/check.py
python3 scripts/check.py --docs-only
```

Use `py -3` on Windows. Full checks validate relative Markdown file targets, workspace and fuzz-target formatting, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked`.

The link check validates file existence only, not remote URLs or heading anchors. The protocol suite tests upstream UDP vectors, control JSON, enum values, unknown fields, TCP fragmentation/coalescing, size limits, invalid input, and single-byte packet mutations. The session suite uses loopback TCP to test login, radio updates, metadata retention, revocation, cancellation, deadlines, and cumulative resource limits. CI runs these checks on Linux, Windows, and macOS hosts. Linux also compiles fuzz targets (a weekly scheduled workflow additionally runs bounded 60-second fuzz campaigns per target, seeded from committed fixtures), checks fixtures with unchanged upstream C# sources, runs isolated stock-server control/generated-voice tests, and verifies bidirectional Opus exchange with original C# wrappers. The additional UDP/codec tests cover registration loss/retry, heartbeat expiry, packet identity/size, PTT invalidation, TCP-to-UDP liveness, frame duration, PLC, and generated-signal decoding. Receive tests add 46 original C# matcher cases, deterministic loss/reorder/duplicate schedules, bounded concealment, stale-frame drops, timer drift, capacity, and policy-revoked playout. Device tests also verify bounded callback queues, zero callback heap allocations/deallocations, lease/stop/stall behavior, sample-format conversion, anti-alias filtering, and 40 ms captured-frame timestamp spacing at every supported device rate with fragmented callbacks. Linux exercises native CPAL through a process-local ALSA null PCM. CI does not test physical audio hardware or build mobile apps yet.

For independent local verification, follow the [fixture guide](../crates/srs-protocol/tests/fixtures/README.md). It requires .NET SDK 10 and a clean pinned reference. The Rust round-trip example and C# oracle open no sockets or audio devices. For fuzzing, see [the target instructions](../fuzz/README.md).

## Test layers to implement

| Layer | Required evidence |
|---|---|
| Core rules | Radio eligibility, state transitions, explicit PTT release, server settings, invalid input |
| Protocol/control (implemented) | Independent vectors, framing, bounded session state, and control/version/EAM behavior against stock SRS 2.4.1.0; broad release compatibility remains pending |
| Audio simulation | Generated signals, loss/reorder/duplication/jitter, bounded buffering, sample-rate conversion, clipping |
| Stock SRS interoperability | Both voice directions and server policy with pinned unmodified reference versions |
| Native desktop | Device selection/hotplug, keyboard and HID PTT, X11/Wayland, sleep/resume, CPU contention |
| Android device | User-started service, locked screen, interruptions, permissions, Bluetooth, network transitions, battery |
| iOS device | Audio session activation, foreground/background distinction, system PTT, wake-up path, first-audio buffering |
| UI | Touch and keyboard, screen reader, text scaling, visible TX/RX, error recovery, narrow and tablet layouts |

## Harnesses

Session tests use loopback sockets on ephemeral ports, scripted peers, and Tokio virtual time for refresh scheduling. The stock-server runner uses a fresh private Linux network namespace and temporary synthetic configuration. Run `python3 scripts/test_stock_server.py`; [SESSION.md](SESSION.md) records the pinned release hash, prerequisites, exact checks, and limits. Both enabled and disabled EAM are tested. This runner downloads a server binary and opens isolated local sockets, and uses process-local null audio for the console/desktop checks, never physical audio devices.

Generated-tone probes now report local encode-start-to-PCM-playout timing, spacing variation, frame delivery, and codec durations. [VOICE.md](VOICE.md) gives the commands and measurement limits. The [receive guide](RECEIVE.md) documents jitter/impairment simulations and the offline 16-speaker `jitter_probe` CPU/memory workload. Keep test configurations isolated from user profiles. Bind local test services to loopback by default and use distinct ports for parallel sessions.

The [desktop preview and integration harness](DESKTOP.md) uses a visibly marked synthetic window on a private Xvfb display. It exercises GUI callbacks through stock-server/null-audio transmission, UI-stall release, queued-input rejection, pointer cancellation, radio edits, hold expiry, saved servers/presets in a temporary config directory, offline preparation, reconnect with prepared radios, live preset application during TX, receive level/routing persistence, per-radio RX and worker cleanup. Unit tests also cover freshness/re-arm behavior and authoritative server-policy radio updates, all-or-nothing preset rejection, device-ID restoration without fallback, atomic file replacement, corrupt/future/oversized files and cross-instance save conflicts, strict v1/v2/v3 settings migration, stereo routing/mixing/mono fallback/flush, allocation-free stereo callbacks, hostname parsing/resolution, sanitized/limited roster and policy projection, radio-only import/export bounds and conflicts, configurable key persistence, menu/rebind release, device refresh, per-radio gain arithmetic/deduplication, muted RX and partial-playback flush on monitor changes. Physical input, screen readers and Wayland remain pending.

See [device validation](DEVICES.md) for local tone/capture/loopback commands and physical headset checks.

## Voice and PTT acceptance

- A release event, capture failure, lost input owner, interrupted session, or disconnected transport ends transmission.
- Reconnect does not resume a stale transmit action.
- Audio queues remain bounded and stale audio is not replayed after a long pause.
- Independent receivers observe the expected radio/coalition behavior; the local TX light alone is insufficient evidence.
- A human checks intelligibility, clipping, sidetone/feedback, simultaneous receptions, and routing on the actual hardware.
- Unsupported Bluetooth control behavior is reported as unsupported, not silently treated as a working PTT button.

## Performance reports

Record source revision, OS/device, input/output device and sample rate, frame size, codec settings, network RTT/jitter/loss, queue depth, underruns, CPU, and memory. Measure end-to-end latency with a defined method; distinguish it from codec-frame duration or network ping. Report percentiles and worst observed dropouts during multi-hour sessions. For mobile, include idle listening power, active TX/RX, locked-screen duration, and network handover.

Numeric release thresholds will be set from measured baseline results before beta; no latency or battery guarantee exists today.

## Evidence and privacy

Use generated audio and synthetic identities for automated captures. Store logs/screenshots locally in `.scratch/`, review and redact before sharing, and never publish coalition credentials, APNs tokens, private server addresses, personal paths, or other users' voices. Note exactly which checks were run and which still require a person or device. Follow [bug reporting](BUG_REPORTING.md).

The integrated [TOC console checks](TOC_CONSOLE.md) add generated callback-to-network tests, mono mix/saturation, input expiry and ownership loss, and session/device cancellation. `test_stock_server.py` also runs the synthetic session audio probe and an actual native null-PCM console session in its private network namespace. The runner also tests [foreground keyboard PTT](KEYBOARD.md) with a private PTY, generated release/focus events, a child-process pause/resume and exact terminal restoration. Physical listening and physical foreground-key validation remain pending; desktop global/HID adapters are implemented separately, with their physical validation also pending.

## Desktop input, diagnostics and resilience

See [BACKGROUND_PTT.md](BACKGROUND_PTT.md) and [VOICE_VALIDATION.md](VOICE_VALIDATION.md). CI runs the virtual SDL joystick on each host, private X11/shortcut-portal and real rfd transport with a simulated file portal on Linux, native null diagnostics and a 15-second impaired stock-server session. `test_stock_server.py --soak-seconds 120` retains both sessions for a longer local sample; up to 3600 seconds can be requested. Queues, output consumption and per-turn counts are bounded and checked; short automation is not multi-hour or physical listening evidence. `test_wayland_preview.py` optionally renders under a private headless KWin when installed; it never takes over the logged-in desktop. It is manual-only evidence, not a CI gate.
