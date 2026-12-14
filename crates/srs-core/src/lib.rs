//! Receive matching translated from PlayerRadioInfoBase.CanHearTransmission and
//! desktop DCSPlayerRadioInfo.CanHearTransmission, Ciribob and contributors,
//! GPLv3, upstream d01f540ce5e363e9ac841775c8f7e2253138cd81.
//! Pure domain rules: no sockets, clocks, codecs, devices, or UI dependencies.

use srs_protocol::voice::{Frequency, Modulation};

#[derive(Clone, Debug, PartialEq)]
pub struct ReceiveRadio {
    pub frequency_hz: f64,
    pub guard_hz: f64,
    pub modulation: Modulation,
    pub encryption_key: Option<u8>,
    /// Retransmission-node role for this radio (upstream
    /// `RadioInfo.retransmit`): matched decryptable audio received
    /// here may be relayed onwards on other retransmit radios.
    /// Matching itself ignores this flag.
    pub retransmit: bool,
    pub intercom_unit_id: u32,
    /// Cockpit model name (effects preset selection only; never sent
    /// on the voice wire by this struct's consumer).
    pub model: String,
    /// Simultaneous-transmission membership (local TX list policy;
    /// matching ignores it like upstream).
    pub simul: bool,
    /// Receive-only: excluded from transmission lists.
    pub rx_only: bool,
}

impl Default for ReceiveRadio {
    fn default() -> Self {
        Self {
            frequency_hz: 1.0,
            guard_hz: 1.0,
            modulation: Modulation::DISABLED,
            encryption_key: None,
            retransmit: false,
            intercom_unit_id: 0,
            model: String::new(),
            simul: false,
            rx_only: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reception {
    pub radio: usize,
    pub secondary: bool,
    /// Simulated SRS encryption only; no cryptographic secrecy is provided.
    pub decryptable: bool,
    /// The incoming segment carried a nonzero simulated-encryption key.
    /// Carried through playout so local cue tones can distinguish
    /// encrypted transmissions (upstream KY58 tone condition).
    pub encrypted: bool,
    /// Line-of-sight loss stamped at routing time (0 = none, ≥1 = total
    /// loss, packet excluded). From DCS LOS checks; see `los_strength`.
    pub los_loss: f32,
    /// Receiving-power loss ratio stamped at routing time
    /// (distance / Friis maximum range for the segment frequency).
    pub power_strength: f32,
    /// Upstream `NoAudioEffects` stamp: set at routing time when the
    /// server's RADIO_EFFECT_OVERRIDE is on and the segment frequency
    /// is a global lobby frequency. Such segments skip the radio
    /// effects chain and are exempt from FM capture (see srs-client).
    pub no_audio_effects: bool,
    /// Incoming segment frequency (Hz) this reception matched on,
    /// stamped at routing time. Used to resolve the sender's radio
    /// model for effects preset selection (upstream uses the
    /// sender's model; ours falls back to the receiving radio's).
    pub frequency_hz: f64,
    /// Incoming segment modulation, stamped at routing time
    /// alongside `frequency_hz`.
    pub modulation: Modulation,
}

/// Standalone SRS exposes 11 radio slots. `match_radio` scans at most this
/// many leading radios; longer slices are truncated by contract, matching the
/// client's fixed slot array.
pub const MAX_RECEIVE_RADIOS: usize = 11;

pub fn frequency_matches(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && a >= 0.0 && b >= 0.0 && (a - b).abs() < 500.0
}

/// Matches upstream search order, including modulation-independent guard and
/// intercom bypass. `blocked` is a slot bitmask. Callers must also apply the
/// desktop's post-match blocked-radio check, except for intercom, MIDS, or global.
/// Unlike upstream, the fallback guard result never inherits another radio's
/// decryptable flag. See docs/RECEIVE.md and the independent C# fixture regression.
pub fn match_radio(
    radios: &[ReceiveRadio],
    local_unit: u32,
    incoming: Frequency,
    sender_unit: u32,
    strict: bool,
    blocked: u16,
) -> Option<Reception> {
    if incoming.modulation == Modulation::DISABLED || !incoming.hz.is_finite() || incoming.hz < 0.0
    {
        return None;
    }
    let mut fallback = None;
    for (slot, radio) in radios.iter().take(MAX_RECEIVE_RADIOS).enumerate() {
        if radio.modulation == Modulation::DISABLED {
            continue;
        }
        let reception = |secondary, decryptable| Reception {
            radio: slot,
            secondary,
            decryptable,
            encrypted: incoming.encryption != 0,
            los_loss: 0.0,
            power_strength: 0.0,
            no_audio_effects: false,
            frequency_hz: incoming.hz,
            modulation: incoming.modulation,
        };
        if radio.modulation == Modulation::INTERCOM && incoming.modulation == Modulation::INTERCOM {
            if sender_unit > 0
                && (local_unit == sender_unit || radio.intercom_unit_id == sender_unit)
            {
                return Some(reception(false, true));
            }
            continue;
        }
        let decryptable = radio.encryption_key.unwrap_or(0) == incoming.encryption
            || (!strict && incoming.encryption == 0);
        if radio.frequency_hz > 10_000.0
            && radio.modulation == incoming.modulation
            && frequency_matches(radio.frequency_hz, incoming.hz)
        {
            let matched = reception(false, decryptable);
            if decryptable && blocked & (1 << slot) == 0 {
                return Some(matched);
            }
            fallback = Some(matched);
        }
        if radio.guard_hz > 10_000.0 && frequency_matches(radio.guard_hz, incoming.hz) {
            let matched = reception(true, decryptable);
            if decryptable {
                return Some(matched);
            }
            fallback = Some(matched);
        }
    }
    fallback
}

/// A lat/lng/alt triple is usable when both coordinates are present
/// (upstream `LatLngPosition.IsValid`: lat and lng nonzero), finite,
/// and in geographic range.
pub fn position_valid(position: [f64; 3]) -> bool {
    let [lat, lng, alt] = position;
    lat.is_finite()
        && lng.is_finite()
        && alt.is_finite()
        && lat != 0.0
        && lng != 0.0
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lng)
}

/// Great-circle distance in meters plus altitude via Pythagoras,
/// upstream `RadioCalculator.CalculateDistanceHaversine` at `d01f540c`
/// (including its equal-coordinate altitude-only shortcut).
pub fn distance_m(a: [f64; 3], b: [f64; 3]) -> f64 {
    let (lat1, lng1, alt1) = (a[0], a[1], a[2]);
    let (lat2, lng2, alt2) = (b[0], b[1], b[2]);
    let altitude = (alt1 - alt2).abs();
    if lat1 == lat2 || lng1 == lng2 {
        return altitude;
    }
    let to_rad = |deg: f64| deg * std::f64::consts::PI / 180.0;
    let phi1 = to_rad(lat1);
    let phi2 = to_rad(lat2);
    let dphi = to_rad(lat2 - lat1);
    let dlambda = to_rad(lng2 - lng1);
    let hav = (dphi / 2.0).sin().powi(2) + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
    let ground = 6371e3 * 2.0 * hav.sqrt().atan2((1.0 - hav).sqrt());
    (ground * ground + altitude * altitude).sqrt()
}

/// Friis maximum range in meters for a frequency in Hz, upstream
/// `RadioCalculator.FriisMaximumTransmissionRange` (40 dBm TX, 1 dBi
/// antennas, −90 dBm receiver sensitivity, magic constant solved
/// from the rearranged Friis equation). Non-finite/non-positive
/// frequencies yield 0 (no range).
pub fn friis_max_range_m(frequency_hz: f64) -> f64 {
    if !frequency_hz.is_finite() || frequency_hz <= 0.0 {
        return 0.0;
    }
    995267.9264 * (299_792_458.0 / frequency_hz) / std::f64::consts::PI
}

/// Receiving-power loss ratio (distance / Friis maximum range);
/// ≥1.0 means out of range. Returns 0.0 when the range is undefined.
pub fn signal_strength(own: [f64; 3], peer: [f64; 3], frequency_hz: f64) -> f64 {
    let max = friis_max_range_m(frequency_hz);
    if max <= 0.0 {
        return 0.0;
    }
    distance_m(own, peer) / max
}

/// Link-16 (MIDS) channel frequency in Hz, upstream
/// `RadioCalculator.Link16.ChannelToFrequency` at `d01f540c`:
/// 1030.0 MHz base + 0.1 MHz per channel step, channel clamped
/// to 0..=127 (so channel 1 is the familiar 1030.1 MHz center).
pub fn mids_channel_frequency_hz(channel: i32) -> f64 {
    1030.0e6 + 0.1e6 * f64::from(channel.clamp(0, 127))
}

/// Desktop IRL_RADIO_TX blocks these modulations while PTT is held.
pub fn blocks_while_transmitting(modulation: Modulation) -> bool {
    matches!(
        modulation,
        Modulation::AM
            | Modulation::FM
            | Modulation::HAVEQUICK
            | Modulation::MIDS
            | Modulation::SINCGARS
    )
}
