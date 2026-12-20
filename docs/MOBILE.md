# Mobile preparation

This document records the first mobile engineering slice. It is preparation, not a mobile application release or a device-validation claim.

## Implemented boundary

`crates/srs-mobile` is a dependency-free, platform-neutral lifecycle state machine. Native adapters can translate platform events into `Event` values and use `MobileSession` to enforce these rules:

- A session starts only after an explicit user action and microphone permission grant.
- Background entry releases PTT and capture but may retain receive playback.
- Background touch PTT is off by default and must be enabled explicitly. Suspension always releases it.
- Suspension, permission loss, audio-focus loss, network changes, and device loss silence audio and require an explicit resume or fresh user start.
- Regaining permission, focus, network, or a device never implicitly restores audio or PTT.
- PTT presses, releases, and audio-stopping interruptions advance a generation counter so a native adapter can reject late input.

The state machine opens no microphone, speaker, Bluetooth route, socket, or native service. It does not implement Android foreground-service code, iOS `AVAudioSession`, Apple Push to Talk, a mobile UI, or a gateway. Those remain separate adapter/application work.

## Native adapter responsibilities

### Android

Map activity/service lifecycle, microphone permission results, audio-focus changes, calls/interruptions, headset routing changes, and network transitions into the shared events. Start the session from an allowed user interaction and provide persistent visible Stop/PTT controls. A microphone foreground service must use the appropriate service type and permissions; background-start restrictions apply. Do not let an activity alone own a long-running audio engine.

Reference: [Android foreground service types](https://developer.android.com/develop/background-work/services/fgs/service-types).

### iOS/iPadOS

Map `AVAudioSession` activation/interruption, foreground/suspended transitions, system Push to Talk, and route changes into the shared events. Apple Push to Talk supplies system interaction and an incoming-audio wake-up mechanism using APNs; the application still supplies encoding and transport. A stock SRS deployment does not automatically provide the application's APNs service.

The wake-up hypothesis remains a design question: a small gateway might maintain SRS presence and buffer initial audio while a suspended client wakes. Validate the hypothesis, radio-to-system-PTT mapping, foreground behavior, reconnect, and first-syllable loss before making a gateway a product dependency. Document hosting, credentials, privacy, reliability, and costs. No signing assets or APNs credentials belong in Git.

Reference: [Creating a Push to Talk app](https://developer.apple.com/documentation/pushtotalk/creating-a-push-to-talk-app).

## Cross-compile preparation

Checked 2026-12-20 from `aa8d94f`: `srs-mobile`, `srs-core` and
`srs-protocol` pass `cargo check` for both `aarch64-linux-android`
and `aarch64-apple-ios`. `srs-audio`/`srs-client` are blocked only by
missing native toolchains (`opusic-sys` needs the Android NDK clang
or Xcode `xcrun`), not by Rust code. See
[MOBILE_SPIKES.md](MOBILE_SPIKES.md) for the M01/M02 device checklists.

## Validation still required

No Android/iOS application or physical-device result is claimed by this slice. The following remain device and maintainer gates:

| Area | Required evidence |
|---|---|
| Android service | Actual phone/tablet, permission dialog, user-started service, locked-screen RX/TX, calls, headset routing, interruptions, network handover, battery use |
| iOS lifecycle | Actual iPhone/iPad, `AVAudioSession`, system PTT, foreground/background suspension, wake-up/buffering, first-audio continuity |
| Distribution | macOS/Xcode build and signing where applicable, GPL distribution route, store/submission approval |
| Shared engine | Loopback generated-audio tests through a native adapter; physical listening and PTT release checks |

See [PLATFORMS.md](PLATFORMS.md) for the platform sequence and [TESTING.md](TESTING.md) for the general validation policy.
