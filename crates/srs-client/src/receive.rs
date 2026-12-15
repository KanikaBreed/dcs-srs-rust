//! Standalone receive policy follows desktop UDPClientAudioProcessor.cs and
//! SyncedServerSettings.cs, Ciribob and contributors, GPLv3, upstream d01f540c.
//! The initial mono mixer is new code. No terrain model, effects, or device
//! callbacks. See docs/RECEIVE.md.
use crate::{
    Error, RADIO_COUNT, Session,
    voice::{ReceivedVoice, VoiceConnection, VoiceError},
};
use srs_audio::{
    OUTPUT_SAMPLES,
    jitter::{FrameKind, JitterBuffer, Push},
};
use srs_core::{
    ReceiveRadio, Reception, blocks_while_transmitting, frequency_matches, match_radio,
};
use srs_protocol::voice::{ClientId, Frequency, Modulation};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

pub const MAX_SPEAKERS: usize = 16;
pub const MAX_GLOBAL_FREQUENCIES: usize = 64;
const PACKET_MAX_AGE: Duration = Duration::from_millis(120);
/// Local receive level only; never serialized onto the SRS control/voice wire.
/// `pan` is -100 (full left) .. 0 (center, full gain in each channel) .. 100
/// (full right), applied as a linear taper in the stereo mix. Mono playout
/// ignores pan so all radios retain their existing mono level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RadioLevel {
    percent: u8,
    muted: bool,
    pan: i16,
}
impl Default for RadioLevel {
    fn default() -> Self {
        Self::FULL
    }
}
impl RadioLevel {
    pub const FULL: Self = Self {
        percent: 100,
        muted: false,
        pan: 0,
    };
    pub fn new(percent: u8, muted: bool) -> Option<Self> {
        (percent <= 100).then_some(Self {
            percent,
            muted,
            pan: 0,
        })
    }
    pub fn percent(self) -> u8 {
        self.percent
    }
    pub fn muted(self) -> bool {
        self.muted
    }
    pub fn with_pan(mut self, pan: i16) -> Self {
        self.pan = pan.clamp(-100, 100);
        self
    }
    pub const fn pan(self) -> i16 {
        self.pan
    }
    /// Per-channel taper percent for stereo channel 0 (left) / 1 (right).
    fn gain(self) -> i32 {
        if self.muted {
            0
        } else {
            i32::from(self.percent)
        }
    }
}
pub type Monitor = [RadioLevel; RADIO_COUNT];
pub const DEFAULT_MONITOR: Monitor = [RadioLevel::FULL; RADIO_COUNT];
const EVICT_IDLE_AFTER: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct Policy {
    pub radios: [ReceiveRadio; RADIO_COUNT],
    pub(crate) unit: u32,
    pub(crate) strict: bool,
    pub(crate) irl_tx: bool,
    pub(crate) global: Vec<f64>,
    pub(crate) los_enabled: bool,
    pub(crate) distance_enabled: bool,
    /// Server `IRL_RADIO_RX_INTERFERENCE`: queue every matched segment
    /// of a packet (not just the priority winner) so losing segments
    /// also play, with FM capture collapsing FM segments in the mix.
    pub(crate) irl_rx_interference: bool,
    /// Server `RADIO_EFFECT_OVERRIDE`: global-frequency segments get
    /// `no_audio_effects` stamped (upstream leaves their flag unset
    /// otherwise, even for global frequencies).
    pub(crate) radio_effect_override: bool,
    /// Server `RETRANSMISSION_NODE_LIMIT` hop ceiling for relaying
    /// received packets onwards (0 when absent; radios only carry
    /// their retransmit flag into a policy when the live session
    /// allowed it, matching the existing edit-path gating).
    pub(crate) retransmit_node_limit: i64,
}

/// One roster speaker's LOS inputs: validated position when known and
/// the latest Lua-reported line-of-sight loss (0 = clear).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LosEntry {
    pub position: Option<[f64; 3]>,
    pub los: f32,
}
/// Snapshot applied via `VoiceConnection::set_los_state`: own valid
/// position plus per-speaker entries (bounded at application).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LosState {
    pub own: Option<[f64; 3]>,
    pub speakers: Vec<(ClientId, LosEntry)>,
}
struct LosView<'a> {
    own: Option<[f64; 3]>,
    speakers: &'a std::collections::HashMap<ClientId, LosEntry>,
}
impl Session {
    pub(crate) fn receive_policy(&self) -> Result<Arc<Policy>, Error> {
        self.receive_policy_in(&self.settings, &self.radios)
    }

    /// Build (and thereby validate) a policy from a staged settings map and
    /// radio snapshot, so callers can validate before committing either.
    pub(crate) fn receive_policy_in(
        &self,
        settings: &std::collections::BTreeMap<String, String>,
        radios: &[crate::Radio; crate::RADIO_COUNT],
    ) -> Result<Arc<Policy>, Error> {
        let mut global = Vec::new();
        if let Some(list) = settings.get("GLOBAL_LOBBY_FREQUENCIES") {
            for value in list.split(',') {
                if let Ok(mhz) = value.trim().parse::<f64>() {
                    let hz = mhz * 1e6;
                    if !hz.is_finite() || hz < 0.0 {
                        continue;
                    }
                    if global.len() == MAX_GLOBAL_FREQUENCIES {
                        return Err(Error::ResourceLimit);
                    }
                    global.push(hz);
                }
            }
        }
        Ok(Arc::new(Policy {
            radios: std::array::from_fn(|slot| {
                let radio = &radios[slot];
                ReceiveRadio {
                    frequency_hz: radio.frequency_hz,
                    guard_hz: radio.guard_hz,
                    modulation: radio.modulation,
                    encryption_key: radio.encryption_key,
                    retransmit: radio.retransmit,
                    simul: radio.simul,
                    rx_only: radio.rx_only,
                    intercom_unit_id: radio.intercom_unit_id,
                    model: radio.model.clone(),
                }
            }),
            unit: self.identity.unit_id,
            strict: Self::setting_bool_in(settings, "STRICT_RADIO_ENCRYPTION", false)?,
            irl_tx: Self::setting_bool_in(settings, "IRL_RADIO_TX", false)?,
            global,
            los_enabled: Self::setting_bool_in(settings, "LOS_ENABLED", false)?,
            distance_enabled: Self::setting_bool_in(settings, "DISTANCE_ENABLED", false)?,
            irl_rx_interference: Self::setting_bool_in(
                settings,
                "IRL_RADIO_RX_INTERFERENCE",
                false,
            )?,
            radio_effect_override: Self::setting_bool_in(settings, "RADIO_EFFECT_OVERRIDE", false)?,
            retransmit_node_limit: Self::retransmit_limit(settings)?.unwrap_or(0),
        }))
    }
}
impl Policy {
    /// Choose the receiving radio for one packet copy by upstream's
    /// `SortRadioReceivingPriorities` weights (desktop
    /// `UDPClientAudioProcessor.cs` at d01f540c): decryptable +16, the
    /// selected radio +8, nonzero local volume +4. Unblocked (or
    /// intercom/MIDS/global-exempt) matched receptions are candidates
    /// decryptable or not: a clear segment always outranks a wrong-key
    /// one (16 > 8+4), and when no segment is decryptable the winner
    /// plays as deterministic encryption-failure noise in the mix,
    /// matching upstream's `AddEncryptionFailureEffect` role. Ties keep
    /// packet order (upstream's unstable sort leaves equal scores
    /// unspecified). One copy per original speaker/frame.
    /// Upstream LOS/distance eligibility for one candidate reception
    /// (`UDPClientAudioProcessor.HasLineOfSight`/`InRange` at
    /// `d01f540c`), stamping loss factors onto the reception for mix
    /// scaling. Intercom/MIDS/global always pass; HF AM (≤30 MHz)
    /// skips LOS. Unknown speakers are excluded whenever either
    /// feature applies (upstream roster-lookup failure), while known
    /// speakers without a valid own/peer position pair pass clear.
    #[allow(clippy::too_many_arguments)]
    fn los_gate(
        &self,
        route: &mut Reception,
        incoming: &Frequency,
        global: bool,
        radio_modulation: Modulation,
        speaker: &ClientId,
        los: &LosView<'_>,
    ) -> bool {
        if global
            || radio_modulation == Modulation::INTERCOM
            || radio_modulation == Modulation::MIDS
        {
            return true;
        }
        let los_applies =
            self.los_enabled && !(incoming.modulation == Modulation::AM && incoming.hz <= 30e6);
        if !los_applies && !self.distance_enabled {
            return true;
        }
        let Some(entry) = los.speakers.get(speaker) else {
            return false;
        };
        if los_applies && let (Some(_own), Some(_pos)) = (los.own, entry.position) {
            route.los_loss = entry.los;
            if entry.los >= 1.0 {
                return false;
            }
        }
        if self.distance_enabled
            && let (Some(own), Some(position)) = (los.own, entry.position)
        {
            let strength = srs_core::signal_strength(own, position, incoming.hz);
            route.power_strength = strength as f32;
            if strength >= 1.0 {
                return false;
            }
        }
        true
    }
    /// Every eligible reception for one packet, best priority first
    /// (stable: packet order breaks score ties, as upstream's
    /// unstable sort leaves equal scores unspecified). Global
    /// segments are stamped `no_audio_effects` when
    /// RADIO_EFFECT_OVERRIDE is on, matching upstream's
    /// `UDPClientAudioProcessor` audio construction.
    fn route_all(
        &self,
        packet: &ReceivedVoice,
        blocked: u16,
        selected: usize,
        monitor: &Monitor,
        los: &LosView<'_>,
    ) -> Vec<Reception> {
        let mut scored: Vec<(u8, Reception)> = Vec::new();
        for incoming in &packet.frequencies {
            let global = self.global.contains(&incoming.hz); // desktop uses exact equality
            let mut incoming = *incoming;
            if global {
                incoming.encryption = 0;
            }
            if let Some(mut route) = match_radio(
                &self.radios,
                self.unit,
                incoming,
                packet.unit_id,
                self.strict,
                blocked,
            ) {
                if global && self.radio_effect_override {
                    route.no_audio_effects = true;
                }
                let modulation = self.radios[route.radio].modulation;
                if (blocked & (1 << route.radio) == 0
                    || modulation == Modulation::INTERCOM
                    || modulation == Modulation::MIDS
                    || global)
                    && self.los_gate(
                        &mut route,
                        &incoming,
                        global,
                        modulation,
                        &packet.original_client_id,
                        los,
                    )
                {
                    let mut score = u8::from(route.decryptable) * 16;
                    if route.radio == selected {
                        score += 8;
                    }
                    if monitor[route.radio].gain() > 0 {
                        score += 4;
                    }
                    scored.push((score, route));
                }
            }
        }
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().map(|(_, route)| route).collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueOutcome {
    Queued,
    Resynchronized,
    Duplicate,
    Late,
    Ineligible,
    Stale,
    Capacity,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Playout {
    pub speaker: ClientId,
    pub radio: usize,
    pub secondary: bool,
    pub packet_number: u64,
    pub kind: FrameKind,
}
/// Identity of the most recently played-out decoded speaker frame in a mix
/// tick: who transmitted, on which local radio slot, at what frequency.
/// The last such frame in the tick wins when several speakers are due.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeakerTransmission {
    pub speaker: ClientId,
    pub radio: usize,
    pub frequency_hz: f64,
}
/// One decoded frame handed to the recording tap: speaker, receiving
/// radio, and mono samples after loss scaling and encryption-noise
/// substitution but before effects/background/gain/pan (upstream
/// records segment audio at the analogous pipeline point).
#[derive(Clone, Debug, PartialEq)]
pub struct RecordSegment {
    pub speaker: ClientId,
    pub radio: u8,
    pub samples: Vec<i16>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mix {
    pub speakers: usize,
    pub clipped_samples: usize,
    pub audible_speakers: usize,
    /// Recording tap segments (empty unless recording is enabled).
    pub segments: Vec<RecordSegment>,
    /// Radios with decoded network audio this tick, including muted radios; no PLC.
    pub received_radios: u16,
    /// Subset of `received_radios` whose decoded frame carried a nonzero
    /// simulated-encryption key (upstream KY58 tone condition).
    pub received_encrypted: u16,
    /// Per received radio, whether its last decoded frame this tick
    /// arrived on the guard (secondary) frequency. Last frame wins.
    pub last_secondary: u16,
    /// Last decoded speaker this tick, if any (concealed PLC frames excluded).
    pub last_speaker: Option<SpeakerTransmission>,
    /// Last decoded speaker per radio this tick (upstream AWACS
    /// overlay `TransmitterName` role); same exclusion as above.
    pub radio_speakers: [Option<SpeakerTransmission>; RADIO_COUNT],
}
/// Locally generated band noise mixed under reception (upstream
/// `RadioBackgroundNoiseEffect` role). Off by default here (upstream
/// defaults it on); gain offsets are the user's NoiseGainDB /
/// HFNoiseGainDB equivalents in dB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackgroundNoise {
    pub enabled: bool,
    /// V/UHF gain offset in dB (-40..=20).
    pub gain_db: i8,
    /// HF (≤25 MHz) gain offset in dB (-40..=20).
    pub hf_gain_db: i8,
}
impl BackgroundNoise {
    pub const MIN_DB: i8 = -40;
    pub const MAX_DB: i8 = 20;
}
/// Per-model radio effects settings: wet/dry amount (0 = bypass,
/// upstream `RadioEffectsRatio` equivalent, default 0 here vs 1.0
/// upstream so upgrades keep their current sound) and whether
/// encrypted receptions use the CVSD chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioEffects {
    pub amount: u8,
    pub encryption: bool,
}
impl Default for RadioEffects {
    fn default() -> Self {
        Self {
            amount: 0,
            encryption: true,
        }
    }
}
struct Stream {
    speaker: ClientId,
    last_received: Instant,
    /// One entry per packet sequence; metadata is every queued
    /// reception for that packet (priority winner only unless the
    /// server enables IRL interference duplication).
    buffer: JitterBuffer<Vec<Reception>>,
    /// Active wet-chain preset/state for this speaker (rebuilt when
    /// the receiving radio's model/modulation/encryption selection
    /// changes) plus a reusable wet scratch buffer.
    fx_preset: Option<crate::effects::PresetId>,
    fx_state: Option<Box<crate::effects::EffectState>>,
    fx_scratch: Vec<i16>,
    /// Deterministic splitmix64 state for encryption-failure noise,
    /// seeded from the speaker identity so replays are reproducible.
    /// Advances only while noise is actually emitted for this stream.
    noise_state: u64,
    /// Separate generator/filter state for background noise so tuning
    /// it never perturbs encryption-noise sequences.
    bg_state: u64,
    bg_pink: [f32; 3],
    bg_lowpass: f32,
    /// Separate generator/filter state for ambient noise.
    amb_state: u64,
    amb_brown: f32,
}
/// Next uniform sample in [-4096, 4096), upstream's ±1/8 full-scale
/// encryption-failure noise amplitude (`RandomFloat` in
/// `ClientAudioProvider.AddEncryptionFailureEffect`).
fn noise_sample(state: &mut u64) -> i16 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (((z >> 40) & 0x1FFF) as i32 - 4096) as i16
}
/// Build a retransmission-node relay packet for one received packet,
/// upstream `UDPClientAudioProcessor.RetransmitAudio` at `d01f540c`
/// (GPLv3): when a decryptable (or unencrypted) segment arrives on a
/// non-guard, non-global-close retransmit radio, re-emit the same
/// encoded audio under our own identity on every other retransmit
/// radio whose frequency does not close-match a receiving segment
/// (loop prevention), with the hop count incremented (wrapping, as
/// upstream's byte cast) and the original packet number/sender kept.
/// Own packets and packets already past the server hop limit never
/// relay. Returns the encoded datagram for `send_relay`.
fn build_relay(
    policy: &Policy,
    own_id: &ClientId,
    packet: &ReceivedVoice,
    routes: &[Reception],
) -> Option<Vec<u8>> {
    if packet.client_id == *own_id {
        return None;
    }
    if policy.retransmit_node_limit < i64::from(packet.retransmission_count) {
        return None;
    }
    let receiving: Vec<&Reception> = routes
        .iter()
        .filter(|route| {
            let radio = &policy.radios[route.radio];
            (route.decryptable || !route.encrypted)
                && radio.retransmit
                && !route.secondary
                && !policy
                    .global
                    .iter()
                    .any(|&g| frequency_matches(radio.frequency_hz, g))
        })
        .collect();
    if receiving.is_empty() {
        return None;
    }
    let outgoing: Vec<Frequency> = policy
        .radios
        .iter()
        .filter(|radio| {
            radio.retransmit
                && radio.modulation != Modulation::DISABLED
                && receiving.iter().all(|route| {
                    !frequency_matches(radio.frequency_hz, policy.radios[route.radio].frequency_hz)
                })
        })
        .map(|radio| Frequency {
            hz: radio.frequency_hz,
            modulation: radio.modulation,
            encryption: radio.encryption_key.unwrap_or(0),
        })
        .collect();
    if outgoing.is_empty() {
        return None;
    }
    srs_protocol::voice::VoicePacket {
        audio: &packet.audio,
        frequencies: outgoing,
        unit_id: policy.unit,
        packet_number: packet.packet_number,
        retransmission_count: packet.retransmission_count.wrapping_add(1),
        original_client_id: packet.original_client_id,
        client_id: *own_id,
    }
    .encode()
    .ok()
}
/// Indices of the receptions that actually contribute to a mix tick,
/// upstream `ClientEffectsPipeline.ProcessSegments` at `d01f540c`
/// (GPLv3): with IRL interference on, FM segments without
/// `no_audio_effects` collapse to the single captured segment —
/// the one with the highest `ReceivingPower`. Upstream stores the
/// receiving-power *loss* ratio in that field, so the comparison
/// faithfully keeps the weakest FM segment; with distance disabled
/// every power is 0 and the first FM segment in priority order is
/// captured. All other segments mix. Without a receive policy the
/// segment modulations are unknown and every route contributes
/// (buffered frames only outlive their policy across a revocation
/// boundary that normally clears the streams).
fn contributors(routes: &[Reception], policy: Option<&Policy>, interference: bool) -> Vec<usize> {
    if !interference || routes.len() <= 1 {
        return (0..routes.len()).collect();
    }
    let modulation = |route: &Reception| policy.map(|p| p.radios[route.radio].modulation);
    let mut captured: Option<usize> = None;
    for (index, route) in routes.iter().enumerate() {
        if modulation(route) == Some(Modulation::FM)
            && !route.no_audio_effects
            && captured.is_none_or(|c| routes[c].power_strength < route.power_strength)
        {
            captured = Some(index);
        }
    }
    routes
        .iter()
        .enumerate()
        .filter(|(index, route)| {
            !(modulation(route) == Some(Modulation::FM) && !route.no_audio_effects)
                || Some(*index) == captured
        })
        .map(|(index, _)| index)
        .collect()
}
/// Upstream `AdjustVolumeForLoss` factors for one frame: receiving
/// power only attenuates past 85% loss, LOS attenuates linearly;
/// MIDS/SATCOM/intercom are exempt. Applied to clear voice only —
/// encryption-failure noise is substituted afterwards, unscaled.
fn loss_scale(metadata: &Reception, modulation: Modulation) -> f32 {
    if matches!(
        modulation,
        Modulation::MIDS | Modulation::SATCOM | Modulation::INTERCOM
    ) {
        return 1.0;
    }
    let power = if metadata.power_strength > 0.85 {
        1.0 - metadata.power_strength
    } else {
        1.0
    };
    let los = if metadata.los_loss > 0.0 {
        1.0 - metadata.los_loss
    } else {
        1.0
    };
    (power * los).clamp(0.0, 1.0)
}
/// Synthesized cockpit ambient noise settings (upstream
/// `AmbientCockpitNoiseEffect` role): mixed under reception at the
/// sender-reported ambient volume. Off by default here (upstream
/// defaults the main toggle on, intercom off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmbientNoise {
    pub enabled: bool,
    pub intercom_enabled: bool,
    /// User volume percent (0..100).
    pub volume: u8,
}
impl Default for AmbientNoise {
    fn default() -> Self {
        Self {
            enabled: false,
            intercom_enabled: false,
            volume: 100,
        }
    }
}
/// Add synthesized brown-ish cockpit ambience into decoded samples.
/// Level is `vol * user_volume` against a fixed reference (sender
/// volumes are 0..1); MIDS is exempt and intercom requires its own
/// toggle, matching upstream's `AddCockpitAmbientAudio` gates.
fn add_ambient_noise(
    stream: &mut Stream,
    samples: &mut [i16],
    volume: f32,
    modulation: Modulation,
    settings: AmbientNoise,
) {
    if !settings.enabled
        || volume.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
        || modulation == Modulation::MIDS
        || (modulation == Modulation::INTERCOM && !settings.intercom_enabled)
    {
        return;
    }
    let level = volume.clamp(0.0, 1.0) * (f32::from(settings.volume.min(100)) / 100.0) * 0.2;
    if level <= 0.0 {
        return;
    }
    for sample in samples.iter_mut() {
        let white = noise_sample(&mut stream.amb_state) as f32 / 4096.0;
        stream.amb_brown = (stream.amb_brown + white * 0.03) * 0.997;
        let value = *sample as f32 + stream.amb_brown * level * 32_767.0;
        *sample = value.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}
/// Upstream background-noise gain in dB for a reception frequency:
/// `-ln(freq_MHz) * 5` plus the band offset (HF ≤25 MHz uses the HF
/// offset, V/UHF the other). Per-model `NoiseGain` is 0 in our
/// synthesized equivalent (no per-model pipeline yet).
fn background_gain_db(frequency_hz: f64, settings: BackgroundNoise) -> f64 {
    if !frequency_hz.is_finite() || frequency_hz <= 0.0 {
        return f64::NEG_INFINITY;
    }
    let hf = frequency_hz <= 25e6;
    let offset = if hf {
        settings.hf_gain_db
    } else {
        settings.gain_db
    };
    -(frequency_hz / 1e6).ln() * 5.0 + f64::from(offset)
}
/// Add synthesized band noise into decoded samples in place.
/// HF (≤25 MHz) gets pink-ish noise (three-pole Kellet approximation);
/// V/UHF gets white noise; both then pass upstream's 800 Hz one-pole
/// lowpass. MIDS/SATCOM/intercom are exempt (upstream applies the
/// noise chain only outside the intercom-like branch); undecryptable
/// frames still receive it on top of their static, matching upstream
/// pipeline order. Gains clamp to a sane ceiling so a hostile offset
/// cannot blast the mix.
fn add_background_noise(
    stream: &mut Stream,
    samples: &mut [i16],
    frequency_hz: f64,
    modulation: Modulation,
    settings: BackgroundNoise,
) {
    if !settings.enabled
        || matches!(
            modulation,
            Modulation::MIDS | Modulation::SATCOM | Modulation::INTERCOM
        )
    {
        return;
    }
    let gain_db = background_gain_db(frequency_hz, settings);
    if !gain_db.is_finite() {
        return;
    }
    let linear = (10f64.powf(gain_db / 20.0)).clamp(0.0, 4.0) as f32;
    if linear <= 0.0 {
        return;
    }
    let hf = frequency_hz <= 25e6;
    let alpha = 1.0 - (-2.0 * std::f32::consts::PI * 800.0 / 48_000.0).exp();
    for sample in samples.iter_mut() {
        let white = noise_sample(&mut stream.bg_state) as f32 / 4096.0;
        let shaped = if hf {
            stream.bg_pink[0] = 0.99765 * stream.bg_pink[0] + white * 0.0990460;
            stream.bg_pink[1] = 0.9851 * stream.bg_pink[1] + white * 0.2965164;
            stream.bg_pink[2] = 0.9500 * stream.bg_pink[2] + white * 0.1848;
            (stream.bg_pink[0] + stream.bg_pink[1] + stream.bg_pink[2] + white * 0.2299) * 0.5
        } else {
            white
        };
        stream.bg_lowpass += alpha * (shaped - stream.bg_lowpass);
        let noise = stream.bg_lowpass * linear * 32_767.0;
        *sample = (*sample as f32 + noise).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}
/// Run the wet effects chain for one frame and blend it with the dry
/// signal at the configured amount. No-op when amount is 0.
fn apply_effects(
    stream: &mut Stream,
    samples: &mut [i16],
    model: &str,
    modulation: Modulation,
    encrypted: bool,
    settings: RadioEffects,
) {
    if settings.amount == 0 {
        return;
    }
    let preset = crate::effects::preset_for(model, modulation, encrypted, settings.encryption);
    if stream.fx_preset != Some(preset) {
        stream.fx_state = Some(Box::new(crate::effects::EffectState::new(preset)));
        stream.fx_preset = Some(preset);
    }
    let wet_amount = f32::from(settings.amount.min(100)) / 100.0;
    stream.fx_scratch.clear();
    stream.fx_scratch.extend_from_slice(samples);
    if let Some(state) = stream.fx_state.as_mut() {
        state.process(&mut stream.fx_scratch);
    }
    for (dry, wet) in samples.iter_mut().zip(&stream.fx_scratch) {
        let blended = f32::from(*dry) * (1.0 - wet_amount) + f32::from(*wet) * wet_amount;
        *dry = blended.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}
fn noise_seed(speaker: &ClientId) -> u64 {
    let bytes = speaker.as_bytes();
    let mut seed = 0x243F_6A88_85A3_08D3u64;
    for chunk in bytes.chunks(8) {
        let mut value = 0u64;
        for (index, byte) in chunk.iter().enumerate() {
            value |= u64::from(*byte) << (8 * index);
        }
        seed = (seed ^ value.wrapping_mul(0x9E37_79B9_7F4A_7C15)).rotate_left(7);
    }
    seed | 1
}
/// Per-radio gain/pan actually applied by the mix, slewed toward the
/// monitor target each tick so level changes ramp over ~2 frames (80 ms)
/// instead of stepping and clicking. Snapped to the monitor on first use
/// after construction/clear (authorization epoch changes), never ramped
/// across an epoch boundary.
#[derive(Clone, Copy, Debug)]
struct SmoothedLevel {
    gain: f32,
    pan: f32,
}
fn approach(current: f32, target: f32, max_step: f32) -> f32 {
    current + (target - current).clamp(-max_step, max_step)
}
pub(crate) struct ReceiveState {
    origin: Instant,
    stamp: Option<(u64, u16)>,
    streams: Vec<Stream>,
    monitor: Monitor,
    /// UI-selected slot used by upstream receive-priority scoring.
    selected: usize,
    /// When true, mix ticks collect recording-tap segments.
    recording_enabled: bool,
    background: BackgroundNoise,
    ambient: AmbientNoise,
    ambient_speakers: std::collections::HashMap<ClientId, f32>,
    /// Latest LOS snapshot (own position + per-speaker entries).
    los_own: Option<[f64; 3]>,
    los_speakers: std::collections::HashMap<ClientId, LosEntry>,
    effects: RadioEffects,
    smoothed: Option<[SmoothedLevel; RADIO_COUNT]>,
    /// Encoded relay packet waiting for the async sender (built in
    /// `buffer_voice`, drained via `take_relay`); cleared with the
    /// streams on authorization-epoch boundaries.
    pending_relay: Option<Vec<u8>>,
    /// Per-speaker advertised radios for sender-model effects
    /// preset selection (roster-derived; survives stream clears).
    sender_models: std::collections::HashMap<ClientId, Vec<SenderRadio>>,
}

/// One peer-advertised radio used for sender-model effects
/// selection (frequency/modulation matched against the incoming
/// segment, model name fed to preset resolution).
#[derive(Clone, Debug, PartialEq)]
pub struct SenderRadio {
    pub frequency_hz: f64,
    pub modulation: Modulation,
    pub model: String,
}

/// Sender model for one reception: the model of the sender's
/// advertised radio matching the segment (even when empty, like
/// upstream's sender-model lookup), else the receiving radio's
/// model as fallback.
fn sender_model_for<'a>(
    advertised: Option<&'a [SenderRadio]>,
    route: &Reception,
    fallback: &'a str,
) -> &'a str {
    advertised
        .and_then(|radios| {
            radios.iter().find(|radio| {
                radio.modulation == route.modulation
                    && srs_core::frequency_matches(radio.frequency_hz, route.frequency_hz)
            })
        })
        .map(|radio| radio.model.as_str())
        .unwrap_or(fallback)
}
impl Default for ReceiveState {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            stamp: None,
            streams: Vec::new(),
            monitor: DEFAULT_MONITOR,
            selected: 1,
            recording_enabled: false,
            background: BackgroundNoise::default(),
            ambient: AmbientNoise::default(),
            ambient_speakers: std::collections::HashMap::new(),
            los_own: None,
            los_speakers: std::collections::HashMap::new(),
            effects: RadioEffects::default(),
            smoothed: None,
            pending_relay: None,
            sender_models: std::collections::HashMap::new(),
        }
    }
}
impl ReceiveState {
    pub(crate) fn clear(&mut self) {
        self.streams.clear();
        self.stamp = None;
        self.smoothed = None;
        self.pending_relay = None;
    }
}
impl VoiceConnection {
    /// Change local receive gains without retuning, changing PTT or resetting
    /// decoders. The caller must flush any downstream output queue at this boundary.
    /// Applied gains/pans slew toward the new targets over the next ~2 mix
    /// frames (50 units/frame) instead of stepping instantly.
    pub fn set_monitor(&mut self, monitor: Monitor) {
        self.receive.monitor = monitor;
    }

    /// Local background-noise settings (synthesized, never sent).
    /// Offsets clamp to [-40, 20] dB so playout levels stay sane.
    /// Per-model radio effects settings (wet amount + CVSD toggle).
    /// Amount clamps to 100; existing per-stream filter state is kept
    /// (preset rebuilds only on model/modulation/encryption change).
    /// Enable/disable the recording tap collected on mix ticks.
    /// Consent filtering and file writing live in the TOC worker.
    pub fn set_recording_enabled(&mut self, enabled: bool) {
        self.receive.recording_enabled = enabled;
    }

    pub fn set_radio_effects(&mut self, mut settings: RadioEffects) {
        settings.amount = settings.amount.min(100);
        self.receive.effects = settings;
    }

    pub fn set_ambient_noise(&mut self, mut settings: AmbientNoise) {
        settings.volume = settings.volume.min(100);
        self.receive.ambient = settings;
    }
    /// Per-speaker ambient volumes from roster metadata (0..1,
    /// clamped; unknown speakers are silent). Bounded at 256 ids.
    /// Replace the per-speaker advertised-radio map used for
    /// sender-model effects selection. Bounded at application:
    /// first 256 speakers, 11 radios each, non-finite frequencies
    /// dropped (roster-derived data is peer-controlled).
    pub fn set_sender_models(&mut self, models: Vec<(ClientId, Vec<SenderRadio>)>) {
        self.receive.sender_models = models
            .into_iter()
            .take(256)
            .map(|(speaker, mut radios)| {
                radios.retain(|radio| radio.frequency_hz.is_finite() && radio.frequency_hz > 0.0);
                radios.truncate(11);
                (speaker, radios)
            })
            .collect();
    }

    pub fn set_ambient_speakers(&mut self, speakers: Vec<(ClientId, f32)>) {
        self.receive.ambient_speakers = speakers
            .into_iter()
            .take(256)
            .map(|(id, volume)| (id, volume.clamp(0.0, 1.0)))
            .collect();
    }

    pub fn set_background_noise(&mut self, mut settings: BackgroundNoise) {
        settings.gain_db = settings
            .gain_db
            .clamp(BackgroundNoise::MIN_DB, BackgroundNoise::MAX_DB);
        settings.hf_gain_db = settings
            .hf_gain_db
            .clamp(BackgroundNoise::MIN_DB, BackgroundNoise::MAX_DB);
        self.receive.background = settings;
    }

    /// Replace the LOS/distance snapshot used at routing time. Own
    /// position is kept only when valid; speaker entries are capped
    /// at the roster bound so a bogus caller cannot grow memory.
    pub fn set_los_state(&mut self, state: LosState) {
        self.receive.los_own = state.own.filter(|own| srs_core::position_valid(*own));
        self.receive.los_speakers = state
            .speakers
            .into_iter()
            .take(MAX_SPEAKERS * 16)
            .map(|(id, mut entry)| {
                if entry.position.is_some_and(|p| !srs_core::position_valid(p)) {
                    entry.position = None;
                }
                if !(entry.los.is_finite() && entry.los > 0.0) {
                    entry.los = 0.0;
                }
                (id, entry)
            })
            .collect();
    }

    /// Slot currently transmitting under an authorized hold, if any.
    /// Used by the TOC worker to edge-detect transmission start/end for
    /// local cue tones without treating selection changes as presses.
    pub fn transmitting_radio(&self) -> Option<usize> {
        let auth = self.authorization.borrow();
        let primary = *self.held_radios.first()?;
        (self.ptt_revision == auth.revision && auth.channels[primary].is_some()).then_some(primary)
    }

    /// `(modulation, encrypted)` for local cue-tone variant selection:
    /// modulation from the receive policy radios, encrypted when the
    /// authorized TX channel for the slot carries a simulated key.
    /// `None` when no receive policy is authorized for this connection.
    /// `(simul, rx_only)` local TX flags for one slot from the
    /// receive policy, when authorized. Used by the worker to
    /// decide empty-transmission-list handling (receive-only
    /// selections simply do not transmit).
    pub fn radio_tx_flags(&self, slot: usize) -> Option<(bool, bool)> {
        let auth = self.authorization.borrow();
        let policy = auth.receive.as_ref()?;
        let radio = policy.radios.get(slot)?;
        Some((radio.simul, radio.rx_only))
    }

    pub fn radio_info(&self, slot: usize) -> Option<(Modulation, bool)> {
        let auth = self.authorization.borrow();
        let policy = auth.receive.as_ref()?;
        let modulation = policy.radios.get(slot)?.modulation;
        let encrypted = auth
            .channels
            .get(slot)
            .and_then(|channel| channel.as_ref())
            .is_some_and(|channel| channel.frequency.encryption != 0);
        Some((modulation, encrypted))
    }

    /// Record the UI-selected slot for upstream receive-priority scoring
    /// (selected radio +8). Slots above the array are ignored rather
    /// than clamped so a bogus caller value cannot silently retarget
    /// scoring; already buffered frames keep their routed radio.
    pub fn set_selected(&mut self, slot: usize) {
        if slot < RADIO_COUNT {
            self.receive.selected = slot;
        }
    }

    /// Advance every radio's smoothed level one tick toward its monitor
    /// target and return the values to apply this tick.
    fn smoothed_levels(&mut self) -> [SmoothedLevel; RADIO_COUNT] {
        const SLEW: f32 = 50.0;
        let monitor = self.receive.monitor;
        let smoothed = self.receive.smoothed.get_or_insert_with(|| {
            monitor.map(|level| SmoothedLevel {
                gain: level.gain() as f32,
                pan: level.pan() as f32,
            })
        });
        for (state, level) in smoothed.iter_mut().zip(monitor) {
            state.gain = approach(state.gain, level.gain() as f32, SLEW);
            state.pan = approach(state.pan, level.pan() as f32, SLEW);
        }
        *smoothed
    }

    /// Worker-only 40 ms mono mix: at most one due frame per original speaker.
    /// Per-radio 0–100% gain, integer sum and final saturation; no speaker backlog.
    /// Call on a 40 ms cadence. Each speaker retains its own decoder and PLC.
    /// Mono output preserves the level of every radio, ignoring headphone routing.
    pub fn poll_mix(&mut self, pcm: &mut [i16; OUTPUT_SAMPLES]) -> Result<Mix, VoiceError> {
        self.mix_channels(std::array::from_mut(pcm))
    }
    /// Planar stereo output. Per-radio pan tapers the opposite channel
    /// linearly (center = full gain both ears, extremes = one ear only).
    /// Decoding and RX accounting happen once.
    pub fn poll_stereo(&mut self, pcm: &mut [[i16; OUTPUT_SAMPLES]; 2]) -> Result<Mix, VoiceError> {
        self.mix_channels(pcm)
    }
    fn mix_channels<const CHANNELS: usize>(
        &mut self,
        pcm: &mut [[i16; OUTPUT_SAMPLES]; CHANNELS],
    ) -> Result<Mix, VoiceError> {
        for channel in pcm.iter_mut() {
            channel.fill(0);
        }
        let policy = self.sync_receive()?;
        let smoothed = self.smoothed_levels();
        let now = Instant::now().duration_since(self.receive.origin);
        let mut sum = [[0i32; OUTPUT_SAMPLES]; CHANNELS];
        let mut decoded = [0; OUTPUT_SAMPLES];
        let mut mix = Mix::default();
        for stream in &mut self.receive.streams {
            if let Some(frame) = stream
                .buffer
                .poll(now, &mut decoded)
                .map_err(VoiceError::Codec)?
            {
                // Every queued reception for this packet contributes
                // (winner only unless interference duplication queued
                // more; FM capture may still collapse FM segments).
                // Each contribution starts from the same decoded base
                // and applies its own radio's loss/noise/effects/gain.
                let interference = policy
                    .as_ref()
                    .is_some_and(|policy| policy.irl_rx_interference);
                let chosen = contributors(&frame.metadata, policy.as_deref(), interference);
                mix.speakers += 1;
                for index in chosen {
                    let route = frame.metadata[index];
                    let mut samples = decoded;
                    let radio_info = policy.as_ref().map(|policy| {
                        let radio = &policy.radios[route.radio];
                        let hz = if route.secondary && radio.guard_hz > 10_000.0 {
                            radio.guard_hz
                        } else {
                            radio.frequency_hz
                        };
                        (radio.modulation, hz, radio.model.as_str())
                    });
                    if let Some((modulation, _, _)) = radio_info {
                        let factor = loss_scale(&route, modulation);
                        if factor != 1.0 {
                            for sample in samples.iter_mut() {
                                *sample = (*sample as f32 * factor) as i16;
                            }
                        }
                    }
                    if !route.decryptable {
                        // Matched on this radio but failed simulated
                        // encryption: emit static at upstream's noise level
                        // instead of the decoded speech (which stays sealed
                        // to key holders), for decoded and concealed frames
                        // alike. The frame still counts as speaker/RX
                        // activity on this radio, as upstream's receiving
                        // state does.
                        for sample in samples.iter_mut() {
                            *sample = noise_sample(&mut stream.noise_state);
                        }
                    }
                    if self.receive.recording_enabled {
                        mix.segments.push(RecordSegment {
                            speaker: stream.speaker,
                            radio: route.radio as u8,
                            samples: samples.to_vec(),
                        });
                    }
                    if let Some((modulation, hz, model)) = radio_info {
                        // Sender-model preset selection (upstream
                        // role): the sender's advertised radio model
                        // wins when it matches this segment.
                        let model = sender_model_for(
                            self.receive
                                .sender_models
                                .get(&stream.speaker)
                                .map(|radios| radios.as_slice()),
                            &route,
                            model,
                        );
                        // Wet effects before background noise, matching
                        // upstream's pipeline order (effects chain wraps
                        // the noise/tone mixers).
                        apply_effects(
                            stream,
                            &mut samples,
                            model,
                            modulation,
                            route.encrypted,
                            self.receive.effects,
                        );
                        add_background_noise(
                            stream,
                            &mut samples,
                            hz,
                            modulation,
                            self.receive.background,
                        );
                        let amb_vol = self
                            .receive
                            .ambient_speakers
                            .get(&stream.speaker)
                            .copied()
                            .unwrap_or(0.0);
                        add_ambient_noise(
                            stream,
                            &mut samples,
                            amb_vol,
                            modulation,
                            self.receive.ambient,
                        );
                    }
                    let level = self.receive.monitor[route.radio];
                    let gain = level.gain();
                    mix.audible_speakers += usize::from(gain > 0);
                    if frame.kind == FrameKind::Decoded {
                        mix.received_radios |= 1 << route.radio;
                        if route.secondary {
                            mix.last_secondary |= 1 << route.radio;
                        } else {
                            mix.last_secondary &= !(1 << route.radio);
                        }
                        if route.encrypted {
                            mix.received_encrypted |= 1 << route.radio;
                        }
                        if let Some(policy) = &policy {
                            let radio = &policy.radios[route.radio];
                            let frequency_hz = if route.secondary && radio.guard_hz > 10_000.0 {
                                radio.guard_hz
                            } else {
                                radio.frequency_hz
                            };
                            let transmission = SpeakerTransmission {
                                speaker: stream.speaker,
                                radio: route.radio,
                                frequency_hz,
                            };
                            mix.last_speaker = Some(transmission);
                            mix.radio_speakers[route.radio] = Some(transmission);
                        }
                    }
                    let applied = smoothed[route.radio];
                    for (channel, sum) in sum.iter_mut().enumerate() {
                        // Mono ignores pan (full gain); stereo tapers per pan.
                        // Gain is percent and taper a fraction; the final /100
                        // below applies the percent scale once.
                        let taper = if CHANNELS == 1 {
                            1.0
                        } else if channel == 0 && applied.pan > 0.0 {
                            1.0 - applied.pan / 100.0
                        } else if channel == 1 && applied.pan < 0.0 {
                            1.0 + applied.pan / 100.0
                        } else {
                            1.0
                        };
                        if taper > 0.0 && applied.gain > 0.0 {
                            for (total, sample) in sum.iter_mut().zip(samples) {
                                *total += (f32::from(sample) * applied.gain * taper) as i32;
                            }
                        }
                    }
                }
            }
        }
        for (output, sum) in pcm.iter_mut().zip(sum.iter_mut()) {
            for (output, total) in output.iter_mut().zip(sum.iter_mut()) {
                let total = *total / 100;
                let limited = total.clamp(i16::MIN as i32, i16::MAX as i32);
                mix.clipped_samples += usize::from(limited != total);
                *output = limited as i16;
            }
        }
        Ok(mix)
    }

    /// Forward `Event::ClientDisconnected(id)` here. SRS restarts its
    /// sequence on reconnect, sometimes retaining identity. Drop that speaker's
    /// decoder/high-water mark without interrupting local PTT or other speakers.
    pub fn forget_speaker(&mut self, speaker: ClientId) {
        self.receive
            .streams
            .retain(|stream| stream.speaker != speaker);
    }

    fn sync_receive(&mut self) -> Result<Option<Arc<Policy>>, VoiceError> {
        if let Err(error) = self.check() {
            self.receive.clear();
            return Err(error);
        }
        let auth = self.authorization.borrow();
        let policy = auth.receive.clone();
        let mut blocked = 0;
        if let Some(policy) = &policy
            && policy.irl_tx
            && self.ptt_revision == auth.revision
        {
            for &slot in &self.held_radios {
                if blocks_while_transmitting(policy.radios[slot].modulation) {
                    blocked |= 1 << slot;
                }
            }
        }
        let stamp = (auth.revision, blocked);
        if self.receive.stamp != Some(stamp) {
            self.receive.clear();
            self.receive.stamp = Some(stamp);
        }
        Ok(policy)
    }
    /// Worker-only. Accept only a fresh datagram from this connection/revision;
    /// deduplicate relays by original identity and sequence before Opus decoding.
    pub fn buffer_voice(&mut self, packet: &ReceivedVoice) -> Result<QueueOutcome, VoiceError> {
        let Some(policy) = self.sync_receive()? else {
            return Ok(QueueOutcome::Ineligible);
        };
        let now = Instant::now();
        let Some((revision, blocked)) = self.receive.stamp else {
            return Ok(QueueOutcome::Ineligible);
        };
        if packet.generation != revision
            || packet.receiver != self.id
            || packet.received_at > now
            || now.duration_since(packet.received_at) >= PACKET_MAX_AGE
        {
            return Ok(QueueOutcome::Stale);
        }
        let selected = self.receive.selected;
        let monitor = self.receive.monitor;
        let los = LosView {
            own: self.receive.los_own,
            speakers: &self.receive.los_speakers,
        };
        let mut routes = policy.route_all(packet, blocked, selected, &monitor, &los);
        if routes.is_empty() {
            return Ok(QueueOutcome::Ineligible);
        }
        // Retransmission-node relay is decided from every matched
        // route (before interference truncation below); the encoded
        // packet waits in `pending_relay` for the async sender.
        self.receive.pending_relay = build_relay(&policy, &self.id, packet, &routes);
        // Upstream queues only the priority winner unless
        // IRL_RADIO_RX_INTERFERENCE duplicates the packet onto every
        // matched radio (`UDPClientAudioProcessor` at d01f540c).
        if !policy.irl_rx_interference {
            routes.truncate(1);
        }
        srs_audio::validate_packet(&packet.audio).map_err(VoiceError::Codec)?;
        let position = self
            .receive
            .streams
            .iter()
            .position(|s| s.speaker == packet.original_client_id);
        let index = if let Some(index) = position {
            index
        } else {
            if self.receive.streams.len() == MAX_SPEAKERS {
                if let Some(index) = self
                    .receive
                    .streams
                    .iter()
                    .position(|s| now.duration_since(s.last_received) >= EVICT_IDLE_AFTER)
                {
                    self.receive.streams.swap_remove(index);
                } else {
                    return Ok(QueueOutcome::Capacity);
                }
            }
            self.receive.streams.push(Stream {
                speaker: packet.original_client_id,
                last_received: now,
                buffer: JitterBuffer::new().map_err(VoiceError::Codec)?,
                noise_state: noise_seed(&packet.original_client_id),
                bg_state: noise_seed(&packet.original_client_id) ^ 0xA076_1D64_78BD_642F,
                bg_pink: [0.0; 3],
                bg_lowpass: 0.0,
                amb_state: noise_seed(&packet.original_client_id) ^ 0xE703_7ED1_A0B4_28DB,
                amb_brown: 0.0,
                fx_preset: None,
                fx_state: None,
                fx_scratch: Vec::new(),
            });
            self.receive.streams.len() - 1
        };
        let stream = &mut self.receive.streams[index];
        let outcome = stream
            .buffer
            .push(
                packet.packet_number,
                &packet.audio,
                routes,
                now.duration_since(self.receive.origin),
            )
            .map_err(VoiceError::Codec)?;
        if matches!(outcome, Push::Queued | Push::Resynchronized) {
            stream.last_received = now;
        }
        Ok(match outcome {
            Push::Queued => QueueOutcome::Queued,
            Push::Resynchronized => QueueOutcome::Resynchronized,
            Push::Duplicate => QueueOutcome::Duplicate,
            Push::Late => QueueOutcome::Late,
        })
    }
    /// Take a relay packet built by the last `buffer_voice` call, if
    /// that packet qualified as a retransmission node (see
    /// `build_relay`). The caller hands it to `send_relay` promptly;
    /// a newer buffered packet replaces an untaken relay.
    pub fn take_relay(&mut self) -> Option<Vec<u8>> {
        self.receive.pending_relay.take()
    }

    /// Poll at this deadline alongside `next_event`; both APIs are caller-driven.
    pub fn audio_deadline(&mut self) -> Result<Option<Instant>, VoiceError> {
        self.sync_receive()?;
        Ok(self
            .receive
            .streams
            .iter()
            .filter_map(|s| s.buffer.deadline())
            .min()
            .and_then(|d| self.receive.origin.checked_add(d)))
    }
    /// One 48 kHz mono frame into caller storage. No frame/error leaves zeroes.
    /// Rechecks session, tuning, settings and PTT before returning queued audio.
    /// The caller must bound/flush any downstream device queue on the same events.
    pub fn poll_audio(
        &mut self,
        pcm: &mut [i16; OUTPUT_SAMPLES],
    ) -> Result<Option<Playout>, VoiceError> {
        pcm.fill(0);
        let policy = self.sync_receive()?;
        let smoothed = self.smoothed_levels();
        let now = Instant::now().duration_since(self.receive.origin);
        let next = self
            .receive
            .streams
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.buffer.deadline().map(|d| (i, d)))
            .filter(|(_, d)| *d <= now)
            .min_by_key(|(_, d)| *d);
        let Some((index, _)) = next else {
            return Ok(None);
        };
        let stream = &mut self.receive.streams[index];
        Ok(stream
            .buffer
            .poll(now, pcm)
            .map_err(VoiceError::Codec)?
            .map(|frame| {
                // Single-frame path returns one frame by design: with
                // interference duplication queued, play the FM-capture
                // winner (or the priority winner when no FM segment is
                // in the capture pool) with that radio's processing.
                let interference = policy
                    .as_ref()
                    .is_some_and(|policy| policy.irl_rx_interference);
                let chosen = contributors(&frame.metadata, policy.as_deref(), interference);
                let route = frame.metadata[chosen.first().copied().unwrap_or(0)];
                let radio_info = policy.as_ref().map(|policy| {
                    let radio = &policy.radios[route.radio];
                    let hz = if route.secondary && radio.guard_hz > 10_000.0 {
                        radio.guard_hz
                    } else {
                        radio.frequency_hz
                    };
                    (radio.modulation, hz, radio.model.as_str())
                });
                if let Some((modulation, _, _)) = radio_info {
                    let factor = loss_scale(&route, modulation);
                    if factor != 1.0 {
                        for sample in pcm.iter_mut() {
                            *sample = (*sample as f32 * factor) as i16;
                        }
                    }
                }
                if !route.decryptable {
                    // Same encryption-failure static as the mix path.
                    for sample in pcm.iter_mut() {
                        *sample = noise_sample(&mut stream.noise_state);
                    }
                }
                if let Some((modulation, hz, model)) = radio_info {
                    let model = sender_model_for(
                        self.receive
                            .sender_models
                            .get(&stream.speaker)
                            .map(|radios| radios.as_slice()),
                        &route,
                        model,
                    );
                    apply_effects(
                        stream,
                        &mut pcm[..],
                        model,
                        modulation,
                        route.encrypted,
                        self.receive.effects,
                    );
                    add_background_noise(
                        stream,
                        &mut pcm[..],
                        hz,
                        modulation,
                        self.receive.background,
                    );
                    let amb_vol = self
                        .receive
                        .ambient_speakers
                        .get(&stream.speaker)
                        .copied()
                        .unwrap_or(0.0);
                    add_ambient_noise(
                        stream,
                        &mut pcm[..],
                        amb_vol,
                        modulation,
                        self.receive.ambient,
                    );
                }
                let gain = smoothed[route.radio].gain;
                for sample in pcm {
                    *sample = (f32::from(*sample) * gain / 100.0) as i16;
                }
                Playout {
                    speaker: stream.speaker,
                    radio: route.radio,
                    secondary: route.secondary,
                    packet_number: frame.sequence,
                    kind: frame.kind,
                }
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BackgroundNoise, Reception, add_background_noise, background_gain_db, noise_sample,
        noise_seed,
    };
    use srs_protocol::voice::ClientId;

    #[test]
    fn encryption_noise_is_bounded_and_reproducible_per_speaker() {
        let speaker_a = ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap();
        let speaker_b = ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap();
        let mut a1 = noise_seed(&speaker_a);
        let mut a2 = noise_seed(&speaker_a);
        let mut b = noise_seed(&speaker_b);
        assert_ne!(a1, 0);
        let seq_a: Vec<i16> = (0..4096).map(|_| noise_sample(&mut a1)).collect();
        let seq_a2: Vec<i16> = (0..4096).map(|_| noise_sample(&mut a2)).collect();
        assert_eq!(seq_a, seq_a2, "same speaker seed replays identically");
        assert!(seq_a.iter().all(|s| (-4096..4096).contains(s)));
        let seq_b: Vec<i16> = (0..16).map(|_| noise_sample(&mut b)).collect();
        assert_ne!(seq_a[..16], seq_b[..], "different speakers differ");
        let rms = (seq_a.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / 4096.0).sqrt();
        assert!(
            (1800.0..3000.0).contains(&rms),
            "uniform +/-4096 rms {rms} near 2365"
        );
    }
    #[test]
    fn sender_model_resolution_matches_segment_and_falls_back() {
        use srs_protocol::voice::Modulation;
        let route = Reception {
            radio: 1,
            secondary: false,
            decryptable: true,
            encrypted: false,
            los_loss: 0.0,
            power_strength: 0.0,
            no_audio_effects: false,
            frequency_hz: 251_000_000.0,
            modulation: Modulation::AM,
        };
        let advertised = vec![
            super::SenderRadio {
                frequency_hz: 252_000_000.0,
                modulation: Modulation::AM,
                model: "other".into(),
            },
            super::SenderRadio {
                frequency_hz: 251_000_300.0,
                modulation: Modulation::AM,
                model: "arc210".into(),
            },
            super::SenderRadio {
                frequency_hz: 251_000_000.0,
                modulation: Modulation::FM,
                model: "wrongmod".into(),
            },
        ];
        assert_eq!(
            super::sender_model_for(Some(&advertised), &route, "receiving"),
            "arc210",
            "within-tolerance freq + modulation match wins"
        );
        assert_eq!(
            super::sender_model_for(None, &route, "receiving"),
            "receiving"
        );
        assert_eq!(
            super::sender_model_for(Some(&[]), &route, "receiving"),
            "receiving"
        );
        // A matching entry with an empty model still wins over the
        // receiving fallback (upstream sender-model lookup).
        let empty = vec![super::SenderRadio {
            frequency_hz: 251_000_000.0,
            modulation: Modulation::AM,
            model: String::new(),
        }];
        assert_eq!(
            super::sender_model_for(Some(&empty), &route, "receiving"),
            ""
        );
    }

    fn test_stream() -> super::Stream {
        let speaker = ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap();
        super::Stream {
            speaker,
            last_received: tokio::time::Instant::from_std(std::time::Instant::now()),
            buffer: srs_audio::jitter::JitterBuffer::new().unwrap(),
            noise_state: noise_seed(&speaker),
            bg_state: noise_seed(&speaker) ^ 0xA076_1D64_78BD_642F,
            bg_pink: [0.0; 3],
            bg_lowpass: 0.0,
            amb_state: noise_seed(&speaker) ^ 0xE703_7ED1_A0B4_28DB,
            amb_brown: 0.0,
            fx_preset: None,
            fx_state: None,
            fx_scratch: Vec::new(),
        }
    }
    fn rms(samples: &[i16]) -> f64 {
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    }
    #[test]
    fn background_gain_follows_upstream_band_formula() {
        let settings = BackgroundNoise {
            enabled: true,
            gain_db: 3,
            hf_gain_db: -2,
        };
        // -ln(251)*5 + 3 ≈ -24.6 dB at 251 MHz.
        let vhf = background_gain_db(251e6, settings);
        assert!((vhf + 24.5).abs() < 0.3, "{vhf}");
        // HF uses its own offset: -ln(3)*5 - 2 ≈ -7.5 dB at 3 MHz.
        let hf = background_gain_db(3e6, settings);
        assert!((hf + 7.5).abs() < 0.3, "{hf}");
        assert!(background_gain_db(0.0, settings).is_infinite());
        assert!(background_gain_db(f64::NAN, settings).is_infinite());
    }
    #[test]
    fn background_noise_levels_and_exemptions() {
        use srs_protocol::voice::Modulation;
        let enabled = BackgroundNoise {
            enabled: true,
            gain_db: 0,
            hf_gain_db: 0,
        };
        // Disabled: samples untouched.
        let mut stream = test_stream();
        let mut samples = [1000i16; 1920];
        add_background_noise(
            &mut stream,
            &mut samples,
            251e6,
            Modulation::AM,
            BackgroundNoise::default(),
        );
        assert!(samples.iter().all(|s| *s == 1000));
        // VHF on silence: subtle hiss (gain -27.6 dB through LP800).
        let mut stream = test_stream();
        let mut samples = [0i16; 19200];
        add_background_noise(&mut stream, &mut samples, 251e6, Modulation::AM, enabled);
        let vhf_rms = rms(&samples);
        assert!((50.0..800.0).contains(&vhf_rms), "VHF rms {vhf_rms}");
        // HF on silence: markedly louder pink-ish roar.
        let mut stream = test_stream();
        let mut samples = [0i16; 19200];
        add_background_noise(&mut stream, &mut samples, 3e6, Modulation::AM, enabled);
        let hf_rms = rms(&samples);
        assert!(hf_rms > vhf_rms * 4.0, "HF {hf_rms} vs VHF {vhf_rms}");
        // Exempt modulations stay clean.
        for modulation in [Modulation::MIDS, Modulation::SATCOM, Modulation::INTERCOM] {
            let mut stream = test_stream();
            let mut samples = [0i16; 1920];
            add_background_noise(&mut stream, &mut samples, 3e6, modulation, enabled);
            assert!(samples.iter().all(|s| *s == 0), "{modulation:?} exempt");
        }
        // Deterministic per stream seed.
        let mut a = test_stream();
        let mut b = test_stream();
        let (mut sa, mut sb) = ([0i16; 480], [0i16; 480]);
        add_background_noise(&mut a, &mut sa, 251e6, Modulation::FM, enabled);
        add_background_noise(&mut b, &mut sb, 251e6, Modulation::FM, enabled);
        assert_eq!(sa, sb);
    }
    #[test]
    fn ambient_noise_levels_and_gates() {
        use super::{AmbientNoise, add_ambient_noise};
        use srs_protocol::voice::Modulation;
        let on = AmbientNoise {
            enabled: true,
            intercom_enabled: false,
            volume: 100,
        };
        // Silence in, brown rumble out at vol=1 (RMS ~8% FS).
        let mut stream = test_stream();
        let mut samples = [0i16; 48000];
        add_ambient_noise(&mut stream, &mut samples, 1.0, Modulation::AM, on);
        let level = rms(&samples);
        assert!((1000.0..2500.0).contains(&level), "ambient rms {level}");
        // Half volume halves the level (same seed sequence).
        let mut stream = test_stream();
        let mut half = [0i16; 48000];
        add_ambient_noise(&mut stream, &mut half, 0.5, Modulation::AM, on);
        assert!((level * 0.35..level * 0.65).contains(&rms(&half)));
        // Zero sender volume and disabled settings stay silent.
        let mut stream = test_stream();
        let mut silent = [0i16; 1920];
        add_ambient_noise(&mut stream, &mut silent, 0.0, Modulation::AM, on);
        add_ambient_noise(
            &mut stream,
            &mut silent,
            1.0,
            Modulation::AM,
            AmbientNoise::default(),
        );
        assert!(silent.iter().all(|s| *s == 0));
        // MIDS exempt; intercom needs its own toggle.
        let mut stream = test_stream();
        let mut mids = [0i16; 1920];
        add_ambient_noise(&mut stream, &mut mids, 1.0, Modulation::MIDS, on);
        assert!(mids.iter().all(|s| *s == 0));
        let mut stream = test_stream();
        let mut intercom = [0i16; 1920];
        add_ambient_noise(&mut stream, &mut intercom, 1.0, Modulation::INTERCOM, on);
        assert!(intercom.iter().all(|s| *s == 0));
        add_ambient_noise(
            &mut stream,
            &mut intercom,
            1.0,
            Modulation::INTERCOM,
            AmbientNoise {
                intercom_enabled: true,
                ..on
            },
        );
        assert!(
            rms(&intercom) > 500.0,
            "intercom ambient plays when enabled"
        );
        // Deterministic per stream.
        let mut a = test_stream();
        let mut b = test_stream();
        let (mut sa, mut sb) = ([0i16; 480], [0i16; 480]);
        add_ambient_noise(&mut a, &mut sa, 1.0, Modulation::AM, on);
        add_ambient_noise(&mut b, &mut sb, 1.0, Modulation::AM, on);
        assert_eq!(sa, sb);
    }
}
