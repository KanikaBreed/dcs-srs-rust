# Receive eligibility and bounded playout

The receive worker now checks standalone radio eligibility, orders encoded frames, and decodes one 40 ms PCM frame at a time. It opens no speakers. This is the foundation for a device output adapter, not a complete audio engine.

## Calling the worker

Keep the TCP control reader running. Forward `Event::ClientDisconnected(id)` to `voice.forget_speaker(id)` so a peer reconnecting with the same identity can restart its sequence; this clears only that speaker and preserves local PTT. For each UDP `VoiceEvent::Voice(packet)`, call `voice.buffer_voice(&packet)`. `QueueOutcome` distinguishes queued/resynchronized data, duplicates, late frames, ineligible radio/key, stale handoff, and speaker capacity. Poll `voice.poll_audio(&mut pcm)` at `voice.audio_deadline()` while continuing to poll UDP events. The [stock probe](../crates/srs-client/examples/voice_probe.rs) provides a working select loop.

A returned `Playout` identifies the original speaker, radio slot, guard flag, sequence, and decoded/concealed status. PCM is 1920 signed 16-bit mono samples at 48 kHz. No frame or error leaves the output buffer zeroed. Calls may allocate/free buffers and initialize or invoke libopus: they belong on a worker, never in a device callback. Downstream mixing/output queues have their own bounds and must flush on policy/session changes; an already returned frame cannot be recalled by this API.

Each packet carries its receiving connection identity and authorization revision. Retuning, EAM leave/revocation, relevant settings changes, TCP closure/cancellation, or UDP expiry invalidate pending audio before any further output. IRL-radio PTT transitions also clear pending audio, including a press/release between polls. Packets held by the caller for 120 ms or more, or from an older authorization revision, are rejected. Network queues held by the OS do not carry a send timestamp; newly received datagrams are evaluated against current radio policy.

## Compatibility rules

The reference is Ciribob and contributors' GPLv3 revision `d01f540ce5e363e9ac841775c8f7e2253138cd81`. Reviewed files: `Common/Models/Player/PlayerRadioInfoBase.cs`, `RadioBase.cs`, desktop `DCSPlayerRadioInfo.cs`, `UDPClientAudioProcessor.cs`, and `Common/Network/Singletons/SyncedServerSettings.cs`. See [notices](../NOTICE.md).

- Primary frequencies require the same modulation, receive frequency above 10 kHz, and an absolute difference strictly below 500 Hz. Disabled radios never match.
- Guard uses the same tolerance/frequency floor but does not require matching modulation, following the stock client.
- Intercom requires a positive matching unit ID or the receiving radio's instructor intercom override. Matching intercom bypasses simulated key checks.
- Matching keys permit clear audio. With strict encryption disabled, unencrypted transmissions are also clear on keyed receivers. A transmission matched on a radio but failed by simulated-key checks plays as deterministic encryption-failure noise (uniform ±1/8 full scale, upstream's level) on that radio — including the priority-sorter case where no segment is decryptable — and is never decoded into clear speech; decoded and concealed frames of such a stream are noise-filled in both playout paths.
- Global frequencies are parsed from comma-separated MHz settings, with exact Hz membership as in the desktop client. Incoming keys are treated as zero there, but strict receive-key checks still apply. Invalid/nonfinite entries are ignored; more than 64 usable entries closes the control session with a resource-limit error.
- `IRL_RADIO_TX` blocks reception on the held AM/FM/HAVEQUICK/MIDS/SINCGARS transmit radio. The stock post-match exceptions for intercom, MIDS, and global frequencies are retained.
- Coalition/spectator routing remains the connected server's responsibility, preserving its global/test-frequency exceptions. Standalone TOC has no local terrain database; opt-in DCS Lua LOS/distance exchange and scaling are implemented as documented in [DCS_INTEGRATION.md](DCS_INTEGRATION.md), with real-DCS validation pending.

The independent C# harness now emits 46 matcher cases in [radio-matching.json](../crates/srs-protocol/tests/fixtures/radio-matching.json), using the unchanged upstream `PlayerRadioInfoBase.CanHearTransmission`. Its desktop counterpart was inspected for equivalence. Cases cover tolerance boundaries, guards, keys/strictness, disabled radios, intercom, blocked radios, and candidate ordering.

One intentional correction is pinned by a regression case: upstream's fallback guard can inherit an earlier blocked primary radio's `decryptable = true`, even though the guard's key is wrong. Rust recomputes the flag for that guard. The fixture records the original C# result and the test explicitly asserts this single difference.

TOC output emits one copy per original speaker/sequence. When a packet carries several frequency segments (a simultaneous/retransmitted transmission), each segment is matched with the upstream radio search order and the eligible receptions are scored with upstream's `SortRadioReceivingPriorities` weights — decryptable +16, the selected radio +8, nonzero local volume +4 — and the highest score plays (ties keep packet order; upstream's unstable sort leaves equal scores unspecified). Unblocked (or intercom/MIDS/global-exempt) matched receptions are eligible decryptable or not — a clear segment always outranks a wrong-key one (16 > 8+4), and a sole wrong-key winner plays as encryption-failure noise. The selected slot is recorded via `VoiceConnection::set_selected` and starts at radio 1. When the server enables `IRL_RADIO_RX_INTERFERENCE`, every eligible segment is queued instead of only the winner, and the mix plays them together — upstream `ClientEffectsPipeline` semantics at `d01f540c`: FM segments (unless stamped `no_audio_effects` via `RADIO_EFFECT_OVERRIDE` on a global frequency) collapse to the single captured segment with the highest receiving-power loss ratio (upstream stores the loss ratio in its `ReceivingPower` field, so the weakest FM segment wins that comparison; with distance disabled all powers are zero and the first FM segment in priority order is captured), while AM and other segments all mix. Each contributing segment applies its own radio's loss scaling, encryption-noise substitution, recording tap, effects/background/ambient chain and gain/pan, starting from the same decoded frame. The single-frame `poll_audio` path plays only the captured/priority winner. Radios flagged retransmit also act as upstream retransmission nodes (`UDPClientAudioProcessor.RetransmitAudio` at `d01f540c`): a decryptable (or unencrypted) segment received on a non-guard, non-global-close retransmit radio is re-emitted under our identity on every other retransmit radio whose frequency does not close-match a receiving segment, keeping the original packet number and sender with the hop count incremented (wrapping byte, as upstream); own packets and packets past the server `RETRANSMISSION_NODE_LIMIT` never relay, and send failures drop the hop silently. The relay is built during `buffer_voice` routing and drained best-effort by the worker right after. IRL static (`IRL_RADIO_STATIC`) remains unmodeled because upstream marks it unused; recording, client-side DSP effects and local synthesized cue tones are implemented in the TOC worker (see docs/DESKTOP.md).

## Local monitor controls

`VoiceConnection::set_monitor` sets eleven bounded `RadioLevel` values (0–100%, plus independent mute). The default is full volume and unmuted. Both `poll_audio` and `poll_mix` apply the latest levels at playout; queued encoded audio therefore uses the current level. Decoding and deduplication continue while muted. No control/voice wire fields, tuning, authorization revision or PTT state change. Callers must flush their downstream output queue when updating levels; `srs-toc` does so before the next mix.

The fixed mono mixer scales samples by each frame's matched radio, sums up to 16 sources in i32 and saturates once to i16. Maximum weighted accumulation is within i32 bounds. `Mix` reports decoded/concealed speaker count, nonzero-gain speaker count, clipping and a bitmask of radios receiving actual decoded frames. PLC does not count as new RX. `srs-toc::Status::received_frames` counts mix ticks containing decoded voice on each radio (once per radio per tick, regardless of speaker count), so a slower UI poll need not catch a single mix tick; fully muted mixes are consumed without queuing output.

This is new worker code. Upstream `Common/Audio/Utility/VolumeConversionHelper.cs`, `Common/Audio/Providers/RadioMixingProvider.cs` and desktop `UDPClientAudioProcessor.cs` were inspected at the same pinned revision. Its positive 0–1 radio slider produces linear gain; this preview deliberately uses exact zero at 0% or mute, with no boost. The upstream selected/decryptable/nonzero-volume priority sorter is implemented in `Policy::route` across a packet's frequency segments (see above); within one segment, radio choice still follows the first-decryptable-then-fallback search order, and only the winning radio gets audio/RX for that copy. Gain/pan targets slew over ~2 mix frames instead of stepping (see the smooth-ramps entry in TASKS.md); synthesized per-model effects are implemented in the TOC worker, while exact upstream assets and listening checks remain pending.

## Timing, limits, and overflow policy

The Rust scheduler is a new fixed-delay implementation. It does not reproduce upstream's adaptive Speex jitter implementation or its decode-before-buffer order. Encoded frames are reordered before Opus decoding to preserve codec state.

| Bound | Behavior |
|---|---|
| Initial delay | 80 ms; two 40 ms frames of reorder tolerance |
| Packet queue | At most 8 encoded frames per original speaker, each at most 4000 bytes |
| Speakers | At most 16 decoder/queue states; reject newcomers while all slots were active in the last 2 seconds |
| Idle speaker eviction | A new speaker may replace an idle slot; no unbounded identity map |
| Missing frame | Explicit Opus PLC for at most two consecutive 40 ms frames, including burst tails |
| Longer hole | Reset decoder and restart at the earliest queued frame after 80 ms |
| Worker stall | At 120 ms past the scheduled frame, discard the backlog and reset |
| Forward sequence jump | At 8 frames or more beyond expected, discard backlog and restart at the new sequence |
| Silence | Reset codec on a new accepted packet after 400 ms without arrivals |
| Late/duplicate relay | Deduplicate by original identity/sequence before decoding; retain sequence high-water marks for the lifetime of that stream slot |
| Sequence maximum | No wraparound; exhausted sequence stops scheduling |

The encoded payload ceiling is 512,000 bytes across all speakers, plus bounded map entries, codec state, fixed buffers, and receive metadata. Old high-water marks are forgotten when a slot is evicted or authorization resets. SRS has no cryptographic replay protection or explicit talkspurt identifier, so this is bounded real-time deduplication, not persistent replay detection. A sequence reset under the same identity needs its disconnect event forwarded with `forget_speaker`, a new local receive context, or an evicted slot.

Ordinary timer overshoot keeps the original cadence. If a complete frame deadline was missed, the next deadline is rebased so repeated polls cannot drain a catch-up burst. At most one speaker frame is returned per call; poll again for another due speaker. Once the two-frame tail is exhausted, there is no audio wakeup until another packet arrives. Concealment can predict packet numbers never sent during PTT silence. An idle restart retains only observed sequence numbers, so those predictions do not reject the next burst. Very short pauses cannot always be distinguished from late packets without a protocol talkspurt marker. Adaptive delay, skew estimation, adaptive resampling, automatic gain/limiting, and multi-hour WAN soak tests remain pending.

## Reproducible validation

```sh
python3 scripts/check.py
python3 scripts/reference_fixtures.py --reference /path/to/DCS-SRS-reference
python3 scripts/test_stock_server.py
cargo run --locked -p srs-audio --example jitter_probe
```

Unit simulations exercise 100-frame loss/reorder/duplicate schedules, exact decoder-order equivalence, bounded concealment, long pauses, sequence extremes, timer drift, capacity, and invalid inputs. The 10% loss schedule produces 90 decoded and 10 concealed frames at fixed 40 ms spacing. Session tests verify that a strict-encryption update clears queued clear audio without retuning, and malformed policy closes reception.

The stock-server probe uses this worker for 25 generated frames in each direction, guard playout, and wrong-key noise bounds. It prints encode-start-to-PCM-playout latency, spacing error, and worker duration. A local Linux debug run measured p50 80.8–82.1 ms and p95 81.8–82.6 ms with no missing/concealed frames in those bursts. These include the 80 ms software buffer, but exclude capture, device buffers, speakers, and WAN conditions. CI logs provide repeatable results for the exact commit.

`jitter_probe` processes 10,000 frames for each of 16 synthetic speakers, with 10% loss and duplicates. Its clock is simulated: elapsed process time measures offline worker cost, not 400 seconds of real-time device operation. It reports decoded/concealed totals, peak queued packet/payload counts, and wall time. Memory/CPU measurements must name the build profile and host; this probe is not mobile-power or full-application evidence.

A local Linux x86-64 debug run of the load probe produced 144,000 decoded and 16,000 concealed frames, with 48 queued packets/4,992 payload bytes at peak. It used 3.05 seconds wall time, 3.03 seconds user CPU, 0.002 seconds system CPU, and a process peak RSS of 14,352 KiB (`resource.getrusage(RUSAGE_CHILDREN)` around the standalone executable). The reused generated frame and simulated time isolate scheduler/codec cost; these are host-specific observations, not device or release targets.

## Integrated mono mix

`VoiceConnection::poll_mix` consumes at most one due frame per original speaker and sums all eligible streams into a single 48 kHz/40 ms mono frame, saturating once at the output. It reports speaker and clipping counts, and preserves per-speaker jitter/PLC. The [TOC session worker](TOC_CONSOLE.md) calls this on a 40 ms cadence and flushes downstream playback on authorization changes, PTT transitions and peer disconnects. Per-radio gain/mute and continuous stereo pan are implemented; synthesized stock-style radio effects are implemented in the TOC worker, with exact upstream assets and listening validation pending.

## Continuous stereo pan

`RadioLevel` also carries a local pan value −100…100. `poll_stereo` returns two planar 48 kHz/40 ms channels. Center (0) sends the same full-level sample to each ear (the existing default); the extremes (±100) send only to one ear; intermediate values taper the opposite channel linearly (100−|pan| percent). Gain/mute applies before the per-channel taper in per-channel i32 accumulation and one final saturation per channel. Applied gain/pan slews toward monitor targets at 50 units per 40 ms mix tick (snap on first use after an authorization-epoch clear), so changes ramp over ~2 frames instead of stepping. Each original speaker is still decoded once, and RX/speaker counts do not double for stereo; `clipped_samples` counts clipped output samples across returned channels. Policy/identity/de-duplication and the chosen matching radio remain unchanged.

`poll_mix` keeps full-level mono reception regardless of pan. The TOC worker selects this path for a one-channel device, so a radio assigned to either ear remains audible at its usual level on mono hardware. Two-channel devices use `poll_stereo` and a single atomic stereo enqueue. Pan travels on the existing bounded monitor channel and flushes queued/partial playback on change; it never changes SRS wire state. Samples already submitted to hardware cannot be recalled.

Upstream `Common/Audio/Providers/RadioMixingProvider.cs` (`SeparateAudio`, `CreateBalancedMix`), `Common/Settings/ProfileSettingsStore.cs` and `DCS-SR-Client/UI/ClientWindow/ClientSettingsControl/RadioChannelConfigUI.xaml` at `d01f540ce5e363e9ac841775c8f7e2253138cd81` were inspected. Upstream provides continuous −1…1 balance with half gain per ear at center. Ours preserves this client's existing full-gain center instead of upstream's half-gain center — a deliberate, documented difference so existing levels don't shift.

Synthetic checks cover isolated ears, center, mid-pan taper, mute, queued pan changes, de-duplication, clipping, mono level preservation, stereo interleaving/flush/stale frames, no callback allocations, and the complete worker on mono/stereo bridges. The private stock probe routes forward receive to the right and reverse receive to the left and rejects leakage into the other channel. Headphone/listening and physical mono-device validation remain pending.

Local debug stock-server stereo sample: 25 generated frames in each direction, no missing frames or queue drops, right-only forward and left-only reverse playback. First synthetic capture to audible callback was 130/121 ms; maximum observed callback processing 54/101 μs. The two-endpoint probe took 2.536 s wall, 0.091 s user CPU, 0.003 s system CPU and 27,676 KiB peak RSS. These loopback/synthetic measurements exclude hardware, network variation and human listening.
