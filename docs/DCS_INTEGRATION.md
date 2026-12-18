# DCS integration scoping

Status: **all five scoped phases implemented** (opt-in loopback
listener applying cockpit radio state/selection, outbound combined
state to 7080/7082, cockpit PTT as a lease input source, LOS/distance
gating+scaling when the server enables them, and the external
command listener subset on 9040; see TASKS U30–U39/U95). Game GUI
callsign updates and auto-connect semantics are implemented; real
DCS/aircraft validation remains pending. This document
scopes a DCS World adapter for the standalone TOC client (TASKS D01),
based on the pinned upstream reference
`d01f540ce5e363e9ac841775c8f7e2253138cd81` (inspected read-only via
`git show` from the clean `DCS-SRS-reference` checkout). The
standalone client remains fully functional without DCS, and the DCS
opt-in defaults off.

## Upstream shape (what we would interoperate with)

Upstream SRS splits the work between a Lua **Export script** running
inside DCS World (`Scripts/DCS-SRS/Scripts/DCS-SimpleRadioStandalone.lua`
plus per-aircraft modules under `Scripts/DCS-SRS/Scripts/DCS-SRS-Modules/`)
and the desktop client (`DCS-SR-Client/Network/DCS/`). All transport
is loopback UDP carrying newline-delimited JSON:

| Direction | Port (default) | Payload |
|---|---|---|
| Lua → client | 9084 (`DCSIncomingUDP`) | `DCSPlayerRadioInfo`: 11 radios (intercom + 10) with `freq` (Hz), `modulation`, `secFreq`, `enc`/`encKey`, `expansion`, `retransmit`/`rtMode`, plus local-only fields (`name`, `model`, `channel`, `volume`, `rxOnly`, `freqMode`); `selected`, `unitId`, own `latLng`, `capabilities` (`dcsPtt`, `dcsIFF`, `dcsRadioSwitch`, `intercomHotMic`), cockpit PTT state |
| Client → Lua | 9086 (`DCSLOSOutgoingUDP`) | LOS check requests (target positions) |
| Lua → client | 9085 (`DCSLOSIncomingUDP`) | LOS results (`DCSLosCheckResult`) |
| Client → Lua | 7080 (`OutgoingDCSUDPInfo`) | `CombinedRadioState`: radio info, sending/receiving state, tuned-client counts |
| Client → panels | 7082 (`OutgoingDCSUDPOther`) | Same state for external flight panels |
| Lua seat socket | 9087 | Seat/slot information sockets on the Lua side |
| Game GUI | 5068 / 5069 | In-game GUI commands (`DCSGameGuiHandler`) and auto-connect prompts |
| External commands | 9040 (`CommandListenerUDP`) | VAICOM-style external command surface |

Client-side handlers upstream: `DCSRadioSyncHandler` (9084 listener +
7080/7082 sender, change-driven with a 60 s forced ping),
`DCSLineOfSightHandler` (9085/9086), `DCSGameGuiHandler` (5068),
`DCSAutoConnectHandler` (5069). Applying cockpit radios goes through
the same server-policy validation and single-snapshot radio update our
session already uses; LOS/distance then scale or drop received audio
per speaker (`HasLineOfSight`/`InRange` in
`UDPClientAudioProcessor.cs`, `AdjustVolumeForLoss` in
`ClientAudioProvider.cs`).

Two consequences fall out of this shape:

1. **The client side is Lua-agnostic.** Anyone's Export script that
   speaks this loopback JSON protocol can drive our client. We do not
   need to ship upstream's per-aircraft Lua modules (dozens of files
   encoding per-aircraft device IDs) to interoperate; a user who
   already runs stock SRS Lua in DCS gets cockpit sync for free.
2. **Shipping our own Lua is a separate, optional decision.** Writing
   an original minimal Export script (generic argument readers, no
   per-aircraft tables) is possible later; adapting upstream modules
   would require GPL attribution per file and is not assumed here.

## Proposed architecture in this codebase

A new loopback adapter behind the existing platform-adapter boundary
(AGENTS.md §4), not in `srs-core`/`srs-client` wire code:

- `srs-dcs` crate (new, pure): bounded JSON schemas for the four
  payloads above (strict field subsets, size caps, numeric ranges),
  conversion to/from our `Radio`/`RadioLevel` types, and the
  `CombinedRadioState` serializer. No sockets, no UI.
- A worker in `srs-toc` (mirroring the background-input worker
  pattern): binds 127.0.0.1:9084 (+9085 in the LOS phase), applies
  freshness windows, and forwards vetted snapshots into the TOC
  worker through bounded latest-value watches. Malformed, oversized,
  stale or non-loopback traffic is dropped and counted, never applied.
- Cockpit PTT becomes a third input source next to foreground
  keyboard and background input, with the same invalidate-on-edit /
  fresh-release semantics (DCS PTT is a *state*, re-read each tick,
  so the existing hold/expiry machinery applies unchanged).
- Applying cockpit radios reuses the existing validated edit path
  (server policy check, PTT release first, single TCP update).
  Cockpit `volume` maps to per-radio monitor levels; `rxOnly`,
  channel-preset and freq-mode fields have no standalone equivalent
  in phase 1 and are ignored (documented), except that a preset-mode
  radio still reports its resolved `freq`, which is all the wire
  protocol needs.
- Outbound state (7080, optionally 7082) is sent on change plus a
  periodic ping, including tuned-client counts. That needs per-client
  radio frequencies in the session observation: the TCP roster
  metadata already carries them internally; only **counts** would
  leave the sanitized boundary, never names/positions.
- LOS/distance (phase 4) needs remote positions: `SRClientBase`
  serializes `LatLngPosition` on the wire, but our sanitized
  observation currently drops it. Retaining positions *internally*
  (never displayed or logged) plus the 9086/9085 request/response
  exchange gives per-speaker receiving-power/LOS-loss factors that
  scale the mix like upstream's `AdjustVolumeForLoss`. Server
  settings `LOS_ENABLED`/`IRL_RADIO_RX_INTERFERENCE` gate the whole
  feature exactly as upstream.

Explicit non-goals for every phase: terrain database of our own (the
Lua side owns terrain), transmitting anything to DCS beyond the
documented loopback JSON, binding non-loopback interfaces, and
trusting unauthenticated loopback input beyond validated schemas
(loopback UDP is spoofable by local processes; the threat model and
mitigations — source-address checks, strict validation, rate limits,
freshness — must be documented before enabling by default).

## Phased plan

1. **Listener + cockpit→SRS radio sync (read-only cockpit) — DONE.**
   `srs-dcs` schemas for `DCSPlayerRadioInfo`; loopback worker
   (`srs-desktop/src/dcs.rs`, 127.0.0.1:9084, dedupe + 250 ms edit
   coalescing, 3 s freshness for the linked indicator); radios applied
   through the validated session edit path (PTT released first, as
   for GUI edits), selected slot adopted edge-wise by the UI.
   Opt-in via Settings (default off, schema v14). Validation: schema
   unit tests plus a real-UDP listener integration test (malformed
   drop, apply, dedupe, change, freshness unlink), and a fake-Lua
   phase in the desktop smoke (`test_stock_server.py --desktop-only`)
   driving the real binary: 9084 sync applies, a 9040 command
   retunes, and combined state arrives on 7080. No DCS needed.
2. **Outbound state to DCS (7080 + panels 7082) — DONE.**
   `CombinedRadioState` (radio info, sending/receiving state,
   tuned-client counts gated by `SHOW_TUNED_COUNT`, client count)
   sent on change with a 60 s forced resend, only while connected
   and opted in. Sending/receiving state comes from new TOC `Status`
   fields (transmitting slot; per-radio receive marks with
   secondary flags). Serializer/shape unit tests plus payload
   mapping tests cover the format; the desktop-smoke fake-Lua phase
   also receives real combined-state datagrams on 7080 from the
   running binary.
3. **Cockpit PTT source — DONE (selected-radio only).** Lua-reported
   `ptt` becomes a synthetic lease intent on the cockpit-selected
   slot (falling back to the UI selection) with existing
   lease/invalidate semantics; a held local input wins outright, and
   cockpit generations live in their own numeric range so they can
   never alias GUI generations. Freshness is the listener's: when
   datagrams stop, linked drops and cockpit PTT is forced false, and
   a stalled session loop releases via the normal 150 ms lease
   freshness check. The existing AM/FM transmit permit applies, so
   cockpit PTT on HAVEQUICK/SINCGARS/MIDS-selected radios does not
   transmit yet. Hot-mic intercom is implemented: when Lua reports
   `capabilities.intercomHotMic`, voice-detected frames (our RMS
   VOX gate at the configured threshold/hold — upstream pairs its
   own airframe detection) open transmission on the intercom radio
   while no PTT intent is held and another radio is selected; the
   capability is forced off when the cockpit link goes stale.
   Transponder state (`iff`) is passed through from Lua (`control`/`mic`/Mode 1-4/status, validated as a block) into our client state for peers, mirroring upstream's `playerRadioInfo.iff = message.iff` copy; upstream's one-cycle IDENT flash on the mic radio is not reproduced (our refresh cadence is 60 s). The 9040 transponder commands (power/Mode1/2/3/M4/IDENT) mutate only OVERLAY-controlled state with upstream `TransponderHelper` octal sanitation, exactly like upstream. Instructor linking is implemented in the overlay: with the server's `ALLOW_INSTRUCTOR_MODE` on, entering a student unit id replaces the selected slot with an intercom clone targeted at that unit (upstream `InstructorModeViewModel` transform, `_previousRadio` restored on stop/disconnect); without the policy the control stays disabled. Simultaneous multi-radio transmission is implemented: the Lua `simultaneousTransmissionControl` (0 = external, the default) derives the global toggle from any `simul`-flagged radio and copies simul flags; internal control (1) drops Lua simul flags and keeps the toggle off (no AWACS panel is modeled standalone). One PTT press then sends a single packet on the selected radio plus all simul members (upstream `PTTPressed` membership, receive-only excluded). The 9040 intercom-channel command retargets our advertised unit id to `100000000 + chan` (upstream `RadioHelper.SetIntercom`), but only while the DCS link is current and the Lua-reported unit id is already at/above that offset (a SUIT/SATCOM seat); channel 0/overflow keep the previous id, and the selection is session-scoped (not persisted).
4. **LOS + receiving-power scaling — DONE.** 9086 requests (chunked
   by 10, 250 ms cadence) for roster peers from internally retained
   positions, 9085 results merged into a bounded cache, published to
   the voice worker as a `LosState` snapshot. Routing applies
   upstream's per-segment gates (unknown speaker excluded when a
   feature is on; invalid own/peer position passes clear; HF AM
   skips LOS; intercom/MIDS/global exempt) and stamps loss factors
   scaled into the mix with upstream's `AdjustVolumeForLoss` math
   (power attenuation only past 85% strength; MIDS/SATCOM/intercom
   exempt; noise unscaled). Gated by the server's `LOS_ENABLED` /
   `DISTANCE_ENABLED` settings (both default false upstream) and the
   DCS opt-in. Fake-Lua LOS exchange is covered by an in-process
   UDP integration test.
5. **External commands (9040) subset + Game GUI/auto-connect —
   DONE (subset).** Implemented commands: frequency set/delta (MHz),
   active-radio select, guard toggle/set, volume set, retransmit
   toggle/set, simultaneous toggle/set (global) and per-radio
   simultaneous toggle/set, transponder power/Mode1/2/3/M4/ident,
   and intercom channel — translated into ordinary validated
   session edits (volume rides the edit's monitor update; global
   simultaneous writes the toggle watch the 9084 listener also
   feeds; intercom channel retargets the session unit id to
   `100000000 + chan`, gated on a current DCS link whose Lua unit
   id is already at/above that offset, upstream `SetIntercom`; seat persistence landed in U106).
   Channel up/down steps the effective client+server preset list
   (U84/U86/U90, with preset-source selection and HOTAS gate). Game GUI (5068) applies sanitized callsign
   updates (coalition stays server-assigned; seat ignored) that
   propagate on the next periodic refresh; auto-connect (5069)
   follows the Settings auto-connect and switch-prompt policy (U95).
   VAICOM/LotATC-shaped
   integrations are separate adapters, not this.

Each phase is its own increment with tests first; phases 1–2 need no
DCS installation to validate, phases 3+ need a real DCS + aircraft
for human validation and will be recorded AWAITING VALIDATION until
then.

## Open questions

- Lua send cadence and message-size behavior across aircraft modules
  (freshness window sizing; worst-case datagram bounds).
- Which `DCSPlayerRadioInfo` fields stock Lua actually populates per
  aircraft class (WW2 vs modern), especially `selected` semantics vs
  our 1..=10 selection (slot 0 is intercom in both models).
- Hot-mic intercom interaction with our VOX and guard handling.
- Whether to ship an original minimal Export script, and under what
  aircraft coverage, versus documenting "install stock SRS Lua".
- Port configurability: upstream exposes the ports in global
  settings; we would need equivalent profile settings (schema bump)
  or fixed defaults with documentation.
