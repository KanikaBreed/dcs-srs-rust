//! Locally synthesized radio cue tones (RX/TX start/end, encryption and
//! MIDS variants, intercom clicks). These are original sine-burst
//! syntheses generated at runtime — no upstream audio assets are copied
//! or embedded — playing the same trigger roles as upstream's
//! `RadioMixingProvider` effects at `d01f540c`, with deliberately
//! different timbres (documented functional equivalents). Nothing here
//! is sent on the wire; tones mix into local playback only.
//!
//! The engine is pure state: the worker feeds it one mix tick at a time
//! (40 ms) and drains fixed-size chunks into the playback path outside
//! device callbacks.
#![forbid(unsafe_code)]

use crate::input::ToneSettings;
use srs_client::RADIO_COUNT;
use srs_protocol::voice::Modulation;

/// Consecutive silent mix ticks before a receiving radio is declared
/// ended (120 ms). Bridges normal inter-frame jitter so a brief PLC gap
/// does not emit a spurious end+start pair; upstream achieves the same
/// through its jitter-buffered segment reads.
const RX_HANGOVER_TICKS: u8 = 3;
/// At most one second of synthesized tone may queue; further tone
/// events are dropped (oldest audio is never discarded mid-tone).
const MAX_PENDING_SAMPLES: usize = srs_audio::OUTPUT_RATE as usize;
const AMPLITUDE: f32 = 0.22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToneKind {
    RxStart,
    RxEnd,
    TxStart,
    TxEnd,
    EncryptedRxStart,
    EncryptedTxStart,
    MidsTxStart,
    MidsEnd,
    IntercomStart,
    IntercomEnd,
    Connected,
    Disconnected,
}

/// `(frequency Hz, duration ms)` segments; frequency 0 is a silent gap.
fn segments(kind: ToneKind) -> &'static [(f32, u32)] {
    match kind {
        ToneKind::RxStart => &[(1046.5, 100)],
        ToneKind::RxEnd => &[(784.0, 90)],
        ToneKind::TxStart => &[(1568.0, 60)],
        ToneKind::TxEnd => &[(1174.7, 90)],
        ToneKind::EncryptedRxStart => &[(2093.0, 45), (0.0, 45), (2093.0, 45)],
        ToneKind::EncryptedTxStart => &[
            (2093.0, 40),
            (0.0, 40),
            (2093.0, 40),
            (0.0, 40),
            (2093.0, 40),
        ],
        ToneKind::MidsTxStart => &[(659.3, 140)],
        ToneKind::MidsEnd => &[(659.3, 90)],
        ToneKind::IntercomStart => &[(440.0, 50)],
        ToneKind::IntercomEnd => &[(392.0, 70)],
        // Original two-beep cues (upstream ships recorded beeps).
        ToneKind::Connected => &[(880.0, 80), (0.0, 40), (1318.5, 140)],
        ToneKind::Disconnected => &[(1318.5, 80), (0.0, 40), (880.0, 140)],
    }
}

/// Deterministic synthesis at the output rate: Hann-windowed sine
/// bursts so tones start/end click-free at the fixed local amplitude.
fn synth(kind: ToneKind) -> Vec<i16> {
    let rate = srs_audio::OUTPUT_RATE;
    let mut samples = Vec::new();
    for &(frequency, millis) in segments(kind) {
        let count = (usize::try_from(millis).unwrap_or(0) * rate as usize) / 1000;
        for index in 0..count {
            let window = if count > 1 {
                0.5 - 0.5 * (2.0 * std::f32::consts::PI * index as f32 / (count - 1) as f32).cos()
            } else {
                1.0
            };
            let phase = 2.0 * std::f32::consts::PI * frequency * index as f32 / rate as f32;
            let value = AMPLITUDE * window * phase.sin() * 32_767.0;
            samples.push(value.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
    }
    samples
}

/// NATO continuous hum: 150 Hz sine at ~1.6% full scale, matching the
/// measured level/dominance of upstream's looping NATO_TONE.wav
/// (2.5 s loop, peak 432/32768 at volume 1.2) without copying samples.
const NATO_HZ: f32 = 150.0;
const NATO_AMPLITUDE: f32 = 0.016;
/// HAVEQUICK clicks: ~10 ms bursts roughly once per second, matching
/// the measured burst length/cadence of upstream's HAVEQUICK_TONE.wav
/// (loud short clicks, low duty cycle) without copying samples.
const HQ_BURST_HZ: f32 = 1000.0;
const HQ_BURST_SAMPLES: usize = 480;
const HQ_BURST_AMPLITUDE: f32 = 0.5;
const HQ_BURST_PERIOD_TICKS: u8 = 25;
/// Samples generated per 40 ms mix tick at the output rate.
const TICK_SAMPLES: usize = srs_audio::OUTPUT_SAMPLES;

/// Sanitize a tone-volume multiplier: non-finite falls back to
/// unity, finite values clamp to silence..double.
fn tone_gain(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 2.0)
    } else {
        1.0
    }
}

pub struct ToneEngine {
    settings: ToneSettings,
    rx_active: [bool; RADIO_COUNT],
    rx_misses: [u8; RADIO_COUNT],
    tx_active: Option<(usize, Modulation, bool)>,
    nato_phase: f32,
    hq_active: bool,
    hq_ticks: u8,
    pending: Vec<i16>,
    pos: usize,
}
impl ToneEngine {
    pub fn new(settings: ToneSettings) -> Self {
        Self {
            settings,
            rx_active: [false; RADIO_COUNT],
            rx_misses: [0; RADIO_COUNT],
            tx_active: None,
            nato_phase: 0.0,
            hq_active: false,
            hq_ticks: 0,
            pending: Vec::new(),
            pos: 0,
        }
    }
    pub fn set_settings(&mut self, settings: ToneSettings) {
        self.settings = settings;
    }
    /// Queue a connection/disconnection cue (gated on
    /// `connection_sounds`); local playback only.
    pub fn connection_tone(&mut self, connected: bool) {
        if self.settings.connection_sounds {
            self.push(if connected {
                ToneKind::Connected
            } else {
                ToneKind::Disconnected
            });
        }
    }
    /// Forget all activity and queued tone audio (authorization epoch
    /// change, so tones never leak across sessions).
    pub fn clear(&mut self) {
        self.rx_active = [false; RADIO_COUNT];
        self.rx_misses = [0; RADIO_COUNT];
        self.tx_active = None;
        self.nato_phase = 0.0;
        self.hq_active = false;
        self.hq_ticks = 0;
        self.pending.clear();
        self.pos = 0;
    }
    pub fn pending_len(&self) -> usize {
        self.pending.len() - self.pos
    }
    fn extend_pending(&mut self, samples: Vec<i16>) {
        if self.pending_len() + samples.len() <= MAX_PENDING_SAMPLES {
            self.pending.extend(samples);
        }
    }
    fn push(&mut self, kind: ToneKind) {
        self.extend_pending(synth(kind));
    }
    /// One 40 ms tick of the continuous NATO hum at the output rate.
    fn push_nato_tick(&mut self) {
        let rate = srs_audio::OUTPUT_RATE as f32;
        let step = 2.0 * std::f32::consts::PI * NATO_HZ / rate;
        let gain = tone_gain(self.settings.nato_volume);
        let mut samples = Vec::with_capacity(TICK_SAMPLES);
        for _ in 0..TICK_SAMPLES {
            let value = NATO_AMPLITUDE * gain * self.nato_phase.sin() * 32_767.0;
            samples.push(value.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16);
            self.nato_phase += step;
            if self.nato_phase >= 2.0 * std::f32::consts::PI {
                self.nato_phase -= 2.0 * std::f32::consts::PI;
            }
        }
        self.extend_pending(samples);
    }
    /// One short HAVEQUICK click burst (decaying 10 ms sine).
    fn push_hq_beep(&mut self) {
        let rate = srs_audio::OUTPUT_RATE as f32;
        let mut samples = Vec::with_capacity(HQ_BURST_SAMPLES);
        for index in 0..HQ_BURST_SAMPLES {
            let decay = 1.0 - index as f32 / HQ_BURST_SAMPLES as f32;
            let phase = 2.0 * std::f32::consts::PI * HQ_BURST_HZ * index as f32 / rate;
            let value = HQ_BURST_AMPLITUDE
                * tone_gain(self.settings.havequick_volume)
                * decay
                * phase.sin()
                * 32_767.0;
            samples.push(value.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
        self.extend_pending(samples);
    }
    /// Copy up to `out.len()` pending samples into `out`; returns the
    /// count written (0 when nothing is queued).
    pub fn take(&mut self, out: &mut [i16]) -> usize {
        let count = out.len().min(self.pending_len());
        out[..count].copy_from_slice(&self.pending[self.pos..self.pos + count]);
        self.pos += count;
        if self.pos == self.pending.len() {
            self.pending.clear();
            self.pos = 0;
        }
        count
    }
    fn rx_start_kind(
        &self,
        slot: usize,
        encrypted: bool,
        modulation: Modulation,
    ) -> Option<ToneKind> {
        if !self.settings.rx_start {
            return None;
        }
        if modulation == Modulation::MIDS && self.settings.mids {
            // Upstream plays no RX start tone for MIDS.
            return None;
        }
        if slot == 0 {
            return Some(ToneKind::IntercomStart);
        }
        if encrypted && self.settings.encryption {
            return Some(ToneKind::EncryptedRxStart);
        }
        Some(ToneKind::RxStart)
    }
    fn rx_end_kind(&self, slot: usize, modulation: Modulation) -> Option<ToneKind> {
        if !self.settings.rx_end {
            return None;
        }
        if slot == 0 {
            return Some(ToneKind::IntercomEnd);
        }
        if modulation == Modulation::MIDS && self.settings.mids {
            return Some(ToneKind::MidsEnd);
        }
        Some(ToneKind::RxEnd)
    }
    fn tx_start_kind(
        &self,
        slot: usize,
        modulation: Modulation,
        encrypted: bool,
    ) -> Option<ToneKind> {
        if !self.settings.tx_start {
            return None;
        }
        if slot == 0 {
            return Some(ToneKind::IntercomStart);
        }
        if encrypted && self.settings.encryption {
            return Some(ToneKind::EncryptedTxStart);
        }
        if modulation == Modulation::MIDS && self.settings.mids {
            return Some(ToneKind::MidsTxStart);
        }
        Some(ToneKind::TxStart)
    }
    fn tx_end_kind(&self, slot: usize, modulation: Modulation) -> Option<ToneKind> {
        if !self.settings.tx_end {
            return None;
        }
        if slot == 0 {
            return Some(ToneKind::IntercomEnd);
        }
        if modulation == Modulation::MIDS && self.settings.mids {
            return Some(ToneKind::MidsEnd);
        }
        Some(ToneKind::TxEnd)
    }
    /// Advance one 40 ms mix tick. `received`/`encrypted` are the mix
    /// bitmasks for decoded frames this tick; `tx_now` is the currently
    /// transmitting `(slot, modulation, encrypted)`; `info` resolves a
    /// slot's `(modulation, encrypted, audible)` for RX variant
    /// selection and continuous-tone gating (muted/zero-volume radios
    /// stay silent, as upstream's per-radio volume would silence them).
    pub fn on_mix_tick(
        &mut self,
        received: u16,
        encrypted: u16,
        tx_now: Option<(usize, Modulation, bool)>,
        info: &dyn Fn(usize) -> Option<(Modulation, bool, bool)>,
    ) {
        // Transmit edges first so a TX start tone precedes any RX tone
        // beginning in the same tick.
        match (self.tx_active, tx_now) {
            (None, Some((slot, modulation, encrypted))) => {
                if let Some(kind) = self.tx_start_kind(slot, modulation, encrypted) {
                    self.push(kind);
                }
            }
            (Some((old_slot, old_modulation, _)), None) => {
                if let Some(kind) = self.tx_end_kind(old_slot, old_modulation) {
                    self.push(kind);
                }
            }
            (Some(old), Some(new)) if old.0 != new.0 => {
                if let Some(kind) = self.tx_end_kind(old.0, old.1) {
                    self.push(kind);
                }
                if let Some(kind) = self.tx_start_kind(new.0, new.1, new.2) {
                    self.push(kind);
                }
            }
            _ => {}
        }
        self.tx_active = tx_now;
        for slot in 0..RADIO_COUNT {
            if received & (1 << slot) != 0 {
                self.rx_misses[slot] = 0;
                if !self.rx_active[slot] {
                    self.rx_active[slot] = true;
                    let encrypted_now = encrypted & (1 << slot) != 0;
                    let modulation = info(slot).map_or(Modulation::AM, |(m, _, _)| m);
                    if let Some(kind) = self.rx_start_kind(slot, encrypted_now, modulation) {
                        self.push(kind);
                    }
                }
            } else if self.rx_active[slot] {
                self.rx_misses[slot] = self.rx_misses[slot].saturating_add(1);
                if self.rx_misses[slot] >= RX_HANGOVER_TICKS {
                    self.rx_active[slot] = false;
                    self.rx_misses[slot] = 0;
                    let modulation = info(slot).map_or(Modulation::AM, |(m, _, _)| m);
                    if let Some(kind) = self.rx_end_kind(slot, modulation) {
                        self.push(kind);
                    }
                }
            }
        }
        // Continuous tones under live reception (upstream mixes these
        // into each receiving radio's pipeline): NATO hum for
        // FM/SINCGARS, periodic clicks for HAVEQUICK. Only radios with
        // decoded audio this tick and nonzero audible level contribute.
        let mut hq_now = false;
        for slot in 0..RADIO_COUNT {
            if received & (1 << slot) == 0 {
                continue;
            }
            let Some((modulation, _, audible)) = info(slot) else {
                continue;
            };
            if !audible {
                continue;
            }
            match modulation {
                Modulation::FM | Modulation::SINCGARS if self.settings.nato => {
                    self.push_nato_tick();
                }
                Modulation::HAVEQUICK if self.settings.havequick => hq_now = true,
                _ => {}
            }
        }
        if self.settings.havequick {
            if hq_now {
                if !self.hq_active {
                    self.hq_active = true;
                    self.hq_ticks = 0;
                    self.push_hq_beep();
                } else {
                    self.hq_ticks = self.hq_ticks.saturating_add(1);
                    if self.hq_ticks >= HQ_BURST_PERIOD_TICKS {
                        self.hq_ticks = 0;
                        self.push_hq_beep();
                    }
                }
            } else {
                self.hq_active = false;
                self.hq_ticks = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_all(engine: &mut ToneEngine) -> Vec<i16> {
        let mut out = Vec::new();
        let mut chunk = [0i16; 1024];
        loop {
            let count = engine.take(&mut chunk);
            if count == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..count]);
        }
        out
    }
    fn info_am(_slot: usize) -> Option<(Modulation, bool, bool)> {
        Some((Modulation::AM, false, true))
    }
    #[test]
    fn synth_lengths_gaps_and_levels_are_deterministic() {
        let start = synth(ToneKind::RxStart);
        assert_eq!(start.len(), 4800, "100 ms at 48 kHz");
        assert_eq!(start, synth(ToneKind::RxStart));
        let peak = start.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(
            (6500..=7600).contains(&peak),
            "peak {peak} near 22% full scale"
        );
        assert_eq!(start[0], 0, "Hann window starts at zero");
        let encrypted = synth(ToneKind::EncryptedRxStart);
        assert_eq!(encrypted.len(), 135 * 48);
        assert!(
            encrypted[45 * 48..90 * 48].iter().all(|s| *s == 0),
            "silent gap between beeps"
        );
        assert!(encrypted[..45 * 48].iter().any(|s| *s != 0));
    }
    #[test]
    fn rx_start_fires_once_and_hangover_suppresses_flicker() {
        let settings = ToneSettings {
            rx_start: true,
            rx_end: true,
            ..ToneSettings::default()
        };
        let mut engine = ToneEngine::new(settings);
        engine.on_mix_tick(1 << 1, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), synth(ToneKind::RxStart).len());
        // Steady reception: no repeated start.
        engine.on_mix_tick(1 << 1, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), 0);
        // Two silent ticks are within hangover; reception resumes quietly.
        engine.on_mix_tick(0, 0, None, &info_am);
        engine.on_mix_tick(0, 0, None, &info_am);
        engine.on_mix_tick(1 << 1, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), 0);
        // Three silent ticks end the transmission exactly once.
        for _ in 0..3 {
            engine.on_mix_tick(0, 0, None, &info_am);
        }
        assert_eq!(drain_all(&mut engine).len(), synth(ToneKind::RxEnd).len());
        engine.on_mix_tick(0, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), 0);
        // A fresh transmission starts again.
        engine.on_mix_tick(1 << 1, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), synth(ToneKind::RxStart).len());
    }
    #[test]
    fn encrypted_and_mids_variants_follow_settings() {
        let settings = ToneSettings {
            rx_start: true,
            rx_end: true,
            encryption: true,
            mids: true,
            ..ToneSettings::default()
        };
        let mut engine = ToneEngine::new(settings);
        engine.on_mix_tick(1 << 4, 1 << 4, None, &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::EncryptedRxStart).len()
        );
        // MIDS: no RX start tone, MIDS end tone after hangover.
        let info_mids = |_slot: usize| Some((Modulation::MIDS, false, true));
        let mut mids_engine = ToneEngine::new(settings);
        mids_engine.on_mix_tick(1 << 2, 0, None, &info_mids);
        assert_eq!(mids_engine.pending_len(), 0);
        for _ in 0..3 {
            mids_engine.on_mix_tick(0, 0, None, &info_mids);
        }
        assert_eq!(
            drain_all(&mut mids_engine).len(),
            synth(ToneKind::MidsEnd).len()
        );
        // With the MIDS setting off, MIDS falls back to the generic tones.
        let mut generic = ToneSettings { ..settings };
        generic.mids = false;
        let mut generic_engine = ToneEngine::new(generic);
        generic_engine.on_mix_tick(1 << 2, 0, None, &info_mids);
        assert_eq!(
            drain_all(&mut generic_engine).len(),
            synth(ToneKind::RxStart).len()
        );
        // Encryption setting off: encrypted traffic uses the generic tone.
        let mut plain = ToneSettings { ..settings };
        plain.encryption = false;
        let mut plain_engine = ToneEngine::new(plain);
        plain_engine.on_mix_tick(1 << 4, 1 << 4, None, &info_am);
        assert_eq!(
            drain_all(&mut plain_engine).len(),
            synth(ToneKind::RxStart).len()
        );
    }
    #[test]
    fn tx_edges_cover_start_end_and_slot_switch() {
        let settings = ToneSettings {
            tx_start: true,
            tx_end: true,
            encryption: true,
            mids: true,
            ..ToneSettings::default()
        };
        let mut engine = ToneEngine::new(settings);
        let tx1 = Some((1, Modulation::AM, false));
        engine.on_mix_tick(0, 0, tx1, &info_am);
        assert_eq!(drain_all(&mut engine).len(), synth(ToneKind::TxStart).len());
        engine.on_mix_tick(0, 0, tx1, &info_am);
        assert_eq!(engine.pending_len(), 0);
        // Slot switch while held: end old, start new (encrypted variant).
        let tx2 = Some((2, Modulation::AM, true));
        engine.on_mix_tick(0, 0, tx2, &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::TxEnd).len() + synth(ToneKind::EncryptedTxStart).len()
        );
        engine.on_mix_tick(0, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), synth(ToneKind::TxEnd).len());
        // MIDS transmit uses its own start/end tones.
        engine.on_mix_tick(0, 0, Some((5, Modulation::MIDS, false)), &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::MidsTxStart).len()
        );
        engine.on_mix_tick(0, 0, None, &info_am);
        assert_eq!(drain_all(&mut engine).len(), synth(ToneKind::MidsEnd).len());
        // Slot 0 (intercom) uses the click variants both ways.
        engine.on_mix_tick(0, 0, Some((0, Modulation::INTERCOM, false)), &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::IntercomStart).len()
        );
        engine.on_mix_tick(0, 0, None, &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::IntercomEnd).len()
        );
    }
    #[test]
    fn disabled_settings_and_clear_never_emit_or_leak() {
        let mut engine = ToneEngine::new(ToneSettings::default());
        engine.on_mix_tick(1 << 3, 1 << 3, Some((3, Modulation::AM, true)), &info_am);
        engine.on_mix_tick(0, 0, None, &info_am);
        assert_eq!(engine.pending_len(), 0);
        // Enabling later: activity already in progress only ends.
        engine.set_settings(ToneSettings {
            rx_start: true,
            rx_end: true,
            tx_start: true,
            tx_end: true,
            ..ToneSettings::default()
        });
        engine.on_mix_tick(1 << 3, 0, Some((3, Modulation::AM, false)), &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::TxStart).len(),
            "RX was already active before enabling; only the new TX edge fires"
        );
        // Epoch clear drops queued audio and resets edges.
        engine.on_mix_tick(0, 0, Some((3, Modulation::AM, false)), &info_am);
        engine.clear();
        assert_eq!(engine.pending_len(), 0);
        engine.on_mix_tick(1 << 3, 0, None, &info_am);
        assert_eq!(
            drain_all(&mut engine).len(),
            synth(ToneKind::RxStart).len(),
            "after clear the same reception starts afresh"
        );
    }
    #[test]
    fn pending_queue_is_bounded_without_draining() {
        let mut engine = ToneEngine::new(ToneSettings {
            tx_start: true,
            tx_end: true,
            ..ToneSettings::default()
        });
        for _ in 0..200 {
            engine.on_mix_tick(0, 0, Some((1, Modulation::AM, false)), &info_am);
            engine.on_mix_tick(0, 0, None, &info_am);
        }
        assert!(engine.pending_len() <= MAX_PENDING_SAMPLES);
        assert!(engine.pending_len() > 0);
    }
    #[test]
    fn nato_hum_is_quiet_continuous_and_gated_by_audibility() {
        let settings = ToneSettings {
            nato: true,
            ..ToneSettings::default()
        };
        let mut engine = ToneEngine::new(settings);
        let info_fm = |_slot: usize| Some((Modulation::FM, false, true));
        engine.on_mix_tick(1 << 1, 0, None, &info_fm);
        let first = drain_all(&mut engine);
        assert_eq!(first.len(), TICK_SAMPLES, "one tick of hum per active tick");
        let peak = first.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((350..=700).contains(&peak), "hum peak {peak} near 524");
        let crossings = first
            .windows(2)
            .filter(|w| (w[0] < 0) != (w[1] < 0))
            .count();
        assert!(
            (10..=14).contains(&crossings),
            "150 Hz over 40 ms is 6 cycles: {crossings} crossings"
        );
        // Phase-continuous: the next tick continues the same hum.
        engine.on_mix_tick(1 << 1, 0, None, &info_fm);
        assert_eq!(drain_all(&mut engine).len(), TICK_SAMPLES);
        // Muted/zero-volume radios and AM modulation emit nothing.
        let info_muted = |_slot: usize| Some((Modulation::FM, false, false));
        engine.on_mix_tick(1 << 1, 0, None, &info_muted);
        assert_eq!(engine.pending_len(), 0);
        engine.on_mix_tick(1 << 1, 0, None, &info_am);
        assert_eq!(engine.pending_len(), 0, "AM has no NATO hum");
        // SINCGARS counts as FM-family for the NATO tone.
        let info_sincgars = |_slot: usize| Some((Modulation::SINCGARS, false, true));
        engine.on_mix_tick(1 << 3, 0, None, &info_sincgars);
        assert_eq!(engine.pending_len(), TICK_SAMPLES);
    }
    #[test]
    fn tone_volumes_scale_and_sanitize_gains() {
        assert_eq!(tone_gain(1.0), 1.0);
        assert_eq!(tone_gain(0.0), 0.0);
        assert_eq!(tone_gain(9.0), 2.0, "clamped to double");
        assert_eq!(tone_gain(-1.0), 0.0, "clamped to silence");
        assert_eq!(tone_gain(f32::NAN), 1.0, "non-finite falls back to unity");
        let info_fm = |_slot: usize| Some((Modulation::FM, false, true));
        let mut silent = ToneEngine::new(ToneSettings {
            nato: true,
            nato_volume: 0.0,
            ..ToneSettings::default()
        });
        silent.on_mix_tick(1 << 1, 0, None, &info_fm);
        let samples = drain_all(&mut silent);
        assert!(
            samples.iter().all(|s| *s == 0),
            "zero NATO volume is silent"
        );
        let mut loud = ToneEngine::new(ToneSettings {
            nato: true,
            nato_volume: 2.0,
            ..ToneSettings::default()
        });
        loud.on_mix_tick(1 << 1, 0, None, &info_fm);
        let peak = drain_all(&mut loud)
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap();
        assert!((700..=1400).contains(&peak), "double volume peak {peak}");
    }
    #[test]
    fn connection_tones_gate_on_setting() {
        let mut off = ToneEngine::new(ToneSettings::default());
        off.connection_tone(true);
        assert_eq!(off.pending_len(), 0, "disabled: no cue queued");
        let mut on = ToneEngine::new(ToneSettings {
            connection_sounds: true,
            ..ToneSettings::default()
        });
        on.connection_tone(true);
        assert!(on.pending_len() > 0, "connected cue queued");
        let mut drained = vec![0i16; on.pending_len()];
        on.take(&mut drained);
        assert!(drained.iter().any(|s| *s != 0), "cue has audible energy");
        on.connection_tone(false);
        assert!(on.pending_len() > 0, "disconnected cue queued");
    }
    #[test]
    fn havequick_clicks_at_activation_and_each_second() {
        let settings = ToneSettings {
            havequick: true,
            nato_volume: 1.0,
            havequick_volume: 1.0,
            connection_sounds: false,
            ..ToneSettings::default()
        };
        let mut engine = ToneEngine::new(settings);
        let info_hq = |_slot: usize| Some((Modulation::HAVEQUICK, false, true));
        engine.on_mix_tick(1 << 1, 0, None, &info_hq);
        let beep = drain_all(&mut engine);
        assert_eq!(beep.len(), HQ_BURST_SAMPLES);
        assert!(beep.iter().any(|s| *s != 0));
        let peak = beep.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 8000, "click burst peak {peak} is loud but short");
        // No further bursts for 24 ticks; the 26th active tick beeps again.
        for _ in 0..24 {
            engine.on_mix_tick(1 << 1, 0, None, &info_hq);
            assert_eq!(engine.pending_len(), 0);
        }
        engine.on_mix_tick(1 << 1, 0, None, &info_hq);
        assert_eq!(drain_all(&mut engine).len(), HQ_BURST_SAMPLES);
        // Silence resets the cadence: next activation clicks immediately.
        engine.on_mix_tick(0, 0, None, &info_hq);
        engine.on_mix_tick(1 << 1, 0, None, &info_hq);
        assert_eq!(drain_all(&mut engine).len(), HQ_BURST_SAMPLES);
        // Muted HQ radios do not click.
        let info_muted = |_slot: usize| Some((Modulation::HAVEQUICK, false, false));
        engine.on_mix_tick(0, 0, None, &info_muted);
        engine.on_mix_tick(1 << 1, 0, None, &info_muted);
        assert_eq!(engine.pending_len(), 0);
    }
    #[test]
    fn tone_bits_cover_nato_and_havequick() {
        let all = ToneSettings::from_bits(255);
        assert!(all.nato && all.havequick && all.rx_start && all.mids);
        assert_eq!(all.bits(), 255);
        let only_nato = ToneSettings::from_bits(64);
        assert!(only_nato.nato && !only_nato.havequick && !only_nato.rx_start);
        assert_eq!(only_nato.bits(), 64);
        assert_eq!(ToneSettings::default().bits(), 0);
    }
}
