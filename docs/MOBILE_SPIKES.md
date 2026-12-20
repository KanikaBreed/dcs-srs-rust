# Mobile spike checklists (M01 / M02)

Preparation for the Android (M01) and iPhone (M02) physical-device
spikes. These checklists do not claim any device result: no Android
or iOS application exists yet, and `crates/srs-mobile` is a
platform-neutral policy state machine only (see [MOBILE.md](MOBILE.md)).
Run them only with a real device, an authorized SRS server, and
headphones. Keep credentials, recordings and APNs keys out of Git and
public reports.

## Cross-compile preparation (checked 2026-12-20)

`rustup target add aarch64-linux-android aarch64-apple-ios`, then
`cargo check -p <crate> --target <target> --locked` from a clean
`aa8d94f` checkout on Linux:

| Crate | `aarch64-linux-android` | `aarch64-apple-ios` |
|---|---|---|
| `srs-mobile` | pass | pass |
| `srs-core` | pass | pass |
| `srs-protocol` | pass | pass |
| `srs-audio` | blocked: `opusic-sys` needs `aarch64-linux-android-clang` (Android NDK) | blocked: `opusic-sys` needs `xcrun` (Xcode) |
| `srs-client` | blocked: same `opusic-sys` build (via `srs-audio`) | blocked: same `opusic-sys` build |

The pure crates cross-compile with no changes. The codec crates are
blocked only by missing native toolchains (NDK for Android, Xcode for
iOS), not by Rust code. Re-run this table when the toolchains are
available; do not treat a host build as mobile evidence.

## Shared spike rules

- Record device model, OS version, Rust/Cargo versions, source
  revision, build hash and SRS server version for every result.
- Start every session from an explicit user action. No test may
  claim success if audio or PTT resumed without a fresh user action
  after an interruption.
- Map every platform event into `srs_mobile::Event` and drive
  `MobileSession`; the adapter must not reimplement lifecycle policy.
  Late PTT input must be rejected by the session generation.
- Use generated audio / loopback first, then a real microphone and
  headset for listening checks. A compile or unit-test pass is not
  a device pass.

## M01 — Android spike

Tooling: Android Studio, Android NDK (for `opusic-sys`), a physical
phone/tablet (emulator does not validate microphone, routing, calls
or background execution).

| Check | Steps and expected result | Evidence |
|---|---|---|
| Permission | Deny microphone, then grant. Denied: session refuses to start (`PermissionRequired`) and no audio opens. Grant: explicit Start begins playback only. | Pending |
| Foreground service | Start from a user interaction; confirm the microphone foreground-service type and persistent visible Stop/PTT controls. Activity alone must not own the audio engine. | Pending |
| Locked-screen RX/TX | Lock the screen with a session running. Receive continues; touch PTT stays off unless explicitly enabled, and enabling it releases on suspension. | Pending |
| Headset routing | Switch wired/Bluetooth headset and unplug mid-transmission. Route change must silence capture/playback and require an explicit resume; no stale PTT. | Pending |
| Calls / interruptions | Take a call during TX and during RX. Audio focus loss silences everything; regaining focus never implicitly resumes audio or PTT. | Pending |
| Network handover | Wi-Fi → cellular and offline/online transitions. Network change silences audio and requires an explicit resume. | Pending |
| Battery / soak | 30-minute background session: record battery drain, CPU and whether the service was killed. | Pending |

## M02 — iPhone spike

Tooling: macOS, Xcode, a physical iPhone/iPad, Apple Developer
signing. No signing assets or APNs credentials belong in Git.

| Check | Steps and expected result | Evidence |
|---|---|---|
| Audio session | `AVAudioSession` activation, interruption, and route changes map to `srs_mobile::Event`. Interruption silences audio and requires an explicit resume. | Pending |
| System PTT | System Push to Talk maps to session PTT only while the session is running; suspension always releases it. | Pending |
| Background / suspension | Backgrounding keeps receive only if the session allows it; suspension silences everything and a fresh resume is required. | Pending |
| Wake-up / buffering | With the app suspended, determine whether an incoming transmission can wake it (APNs Push to Talk) and measure first-syllable loss. This decides whether a gateway is a product dependency; record hosting, credential, privacy, reliability and cost findings before building one. | Pending |
| Foreground / reconnect | Foreground start, network handover and reconnect after suspension: no resumed PTT, fresh user action required. | Pending |

## What these spikes decide

- M01 decides the Android foreground-service shape, routing handling
  and whether locked-screen TX is viable.
- M02 decides whether iOS needs a gateway at all, and its buffering
  budget. Do not build the gateway (T07) before the wake-up row
  above has evidence.
