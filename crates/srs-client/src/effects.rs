#![forbid(unsafe_code)]
//! Per-model radio effects chains (wet path), synthesized equivalents
//! of upstream's RadioModels pipeline at `d01f540c`
//! (`Common/Audio/Models/RadioModel.cs`, `Common/Audio/Dsp/*`,
//! `ClientTransmissionPipelineProvider`): effect *types* and transfer
//! formulas follow upstream (first-order bilinear filters, RBJ
//! biquads, tanh saturation past threshold, attack/release envelope
//! compression with DC-offset handling, adaptive-delta CVSD), but the
//! preset parameter sets below are this project's own choices — no
//! upstream model JSON values are copied. Presets are selected by the
//! receiving radio's model/modulation (upstream selects by the
//! sender's model, which standalone peers do not advertise).

use srs_protocol::voice::Modulation;

const RATE: f32 = srs_audio::OUTPUT_RATE as f32;

fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// One wet-chain stage definition (stateless description).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Effect {
    GainDb(f32),
    /// First-order lowpass (bilinear, upstream coefficients).
    LowPass(f32),
    /// First-order highpass.
    HighPass(f32),
    /// RBJ biquad lowpass `(freq, q)`.
    LowPassQ(f32, f32),
    /// RBJ biquad highpass `(freq, q)`.
    HighPassQ(f32, f32),
    /// RBJ peaking EQ `(freq, q, gain_db)`.
    Peak(f32, f32, f32),
    Saturation {
        gain_db: f32,
        threshold_db: f32,
    },
    Compressor {
        attack_ms: f32,
        release_ms: f32,
        threshold_db: f32,
        ratio: f32,
        makeup_db: f32,
    },
    SidechainCompressor {
        attack_ms: f32,
        release_ms: f32,
        threshold_db: f32,
        ratio: f32,
        makeup_db: f32,
        sidechain_hp_hz: f32,
    },
    Cvsd,
}

/// Built-in preset chains (our parameter choices, documented above).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresetId {
    Default,
    Vintage,
    Modern,
    Intercom,
    Encryption,
}
impl PresetId {
    pub(crate) fn chain(self) -> &'static [Effect] {
        match self {
            PresetId::Default => &[
                Effect::HighPass(250.0),
                Effect::LowPass(4000.0),
                Effect::Saturation {
                    gain_db: 4.0,
                    threshold_db: -18.0,
                },
            ],
            PresetId::Vintage => &[
                Effect::HighPassQ(400.0, 0.5),
                Effect::Peak(1200.0, 0.7, 4.0),
                Effect::LowPassQ(2400.0, 0.5),
                Effect::Saturation {
                    gain_db: 10.0,
                    threshold_db: -20.0,
                },
                Effect::Compressor {
                    attack_ms: 5.0,
                    release_ms: 120.0,
                    threshold_db: -24.0,
                    // Upstream convention: ratio < 1 compresses
                    // (gain reduction = over * (ratio - 1) <= 0 dB).
                    ratio: 0.5,
                    makeup_db: 4.0,
                },
                Effect::GainDb(2.0),
            ],
            PresetId::Modern => &[
                Effect::HighPassQ(270.0, 0.53),
                Effect::Peak(2800.0, 0.5, 4.0),
                Effect::LowPass(4500.0),
                Effect::Saturation {
                    gain_db: 6.0,
                    threshold_db: -23.0,
                },
                Effect::SidechainCompressor {
                    attack_ms: 10.0,
                    release_ms: 200.0,
                    threshold_db: -33.0,
                    ratio: 1.18,
                    makeup_db: 6.0,
                    sidechain_hp_hz: 700.0,
                },
                Effect::GainDb(4.0),
            ],
            PresetId::Intercom => &[
                Effect::HighPass(200.0),
                Effect::LowPass(6000.0),
                Effect::Saturation {
                    gain_db: 2.0,
                    threshold_db: -16.0,
                },
            ],
            PresetId::Encryption => &[Effect::Cvsd],
        }
    }
}

/// Resolve the preset for a receiving radio. Intercom-like
/// modulations use the intercom preset (upstream branch); otherwise
/// known model-name families pick character presets, unknown models
/// fall back to Default. `encrypted`/`encryption_effects` select the
/// CVSD chain when both hold (upstream encryptionEffect role).
pub(crate) fn preset_for(
    model: &str,
    modulation: Modulation,
    encrypted: bool,
    encryption_effects: bool,
) -> PresetId {
    if encrypted && encryption_effects {
        return PresetId::Encryption;
    }
    if matches!(
        modulation,
        Modulation::MIDS | Modulation::SATCOM | Modulation::INTERCOM
    ) {
        return PresetId::Intercom;
    }
    let name: String = model
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if name.contains("arc210") || name.contains("210") {
        PresetId::Modern
    } else if [
        "arc5", "fug", "scr522", "t1154", "r1155", "rsi6k", "r862", "r863", "r864", "baklan",
        "jadro",
    ]
    .iter()
    .any(|token| name.contains(token))
    {
        PresetId::Vintage
    } else if name.contains("intercom") {
        PresetId::Intercom
    } else {
        PresetId::Default
    }
}

#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}
impl Biquad {
    fn new(freq_hz: f32, q: f32, kind: BiquadKind) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * freq_hz / RATE;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q.max(0.01));
        let (b0, b1, b2) = match kind {
            BiquadKind::LowPass => ((1.0 - cos_w0) / 2.0, 1.0 - cos_w0, (1.0 - cos_w0) / 2.0),
            BiquadKind::HighPass => ((1.0 + cos_w0) / 2.0, -(1.0 + cos_w0), (1.0 + cos_w0) / 2.0),
        };
        let a0 = 1.0 + alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }
    fn peak(freq_hz: f32, q: f32, gain_db: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * freq_hz / RATE;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q.max(0.01));
        let amp = db_to_linear(gain_db).sqrt();
        let a0 = 1.0 + alpha / amp;
        Self {
            b0: (1.0 + alpha * amp) / a0,
            b1: (-2.0 * cos_w0) / a0,
            b2: (1.0 - alpha * amp) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha / amp) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }
    fn process(&mut self, input: f32) -> f32 {
        let out = self.b0 * input + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = input;
        self.y2 = self.y1;
        self.y1 = out;
        out
    }
}
#[derive(Clone, Copy)]
enum BiquadKind {
    LowPass,
    HighPass,
}
#[derive(Clone, Copy)]
struct FirstOrder {
    b0: f32,
    b1: f32,
    a1: f32,
    x1: f32,
    y1: f32,
}
impl FirstOrder {
    fn low_pass(freq_hz: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * freq_hz / RATE;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let a0 = sin_w0 + 1.0 + cos_w0;
        Self {
            b0: sin_w0 / a0,
            b1: sin_w0 / a0,
            a1: (sin_w0 - 1.0 - cos_w0) / a0,
            x1: 0.0,
            y1: 0.0,
        }
    }
    fn high_pass(freq_hz: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * freq_hz / RATE;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let a0 = sin_w0 + 1.0 + cos_w0;
        Self {
            b0: (1.0 + cos_w0) / a0,
            b1: (-1.0 - cos_w0) / a0,
            a1: (sin_w0 - 1.0 - cos_w0) / a0,
            x1: 0.0,
            y1: 0.0,
        }
    }
    fn process(&mut self, input: f32) -> f32 {
        let out = self.b0 * input + self.b1 * self.x1 - self.a1 * self.y1;
        self.x1 = input;
        self.y1 = out;
        out
    }
}
#[derive(Clone, Copy)]
struct CompressorState {
    envelope_db: f64,
    attack_coeff: f64,
    release_coeff: f64,
}
impl CompressorState {
    fn new(attack_ms: f32, release_ms: f32) -> Self {
        let coeff = |ms: f32| (-1.0f64 / (0.001 * f64::from(ms.max(0.01)) * f64::from(RATE))).exp();
        Self {
            envelope_db: DC_OFFSET,
            attack_coeff: coeff(attack_ms),
            release_coeff: coeff(release_ms),
        }
    }
    fn run(&mut self, input_db: f64) -> f64 {
        let coeff = if input_db > self.envelope_db {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        input_db + coeff * (self.envelope_db - input_db)
    }
    fn process(
        &mut self,
        side: f32,
        signal: f32,
        threshold_db: f32,
        ratio: f32,
        makeup_db: f32,
    ) -> f32 {
        let rect = f64::from(side.abs()) + DC_OFFSET;
        let key_db = 20.0 * rect.log10();
        let over = (key_db - f64::from(threshold_db)).max(0.0) + DC_OFFSET;
        self.envelope_db = self.run(over);
        let over = (self.envelope_db - DC_OFFSET).max(0.0);
        let gain_reduction_db = over * (f64::from(ratio) - 1.0);
        signal * db_to_linear((gain_reduction_db + f64::from(makeup_db)) as f32)
    }
}
const DC_OFFSET: f64 = 1e-8;
#[derive(Clone, Copy)]
struct CvsdState {
    reference: f32,
    bitref: u32,
    delta: f32,
}
impl CvsdState {
    fn new() -> Self {
        Self {
            reference: 0.0,
            bitref: 0,
            delta: 0.0,
        }
    }
    /// Adaptive-delta tracking, upstream coefficients (liquid-dsp
    /// CVSD): output is the adapted reference following the input.
    fn process(&mut self, sample: f32) -> f32 {
        let bit: u32 = if self.reference > sample { 0 } else { 1 };
        self.bitref = ((self.bitref << 1) | bit) & 0b111;
        if self.bitref == 0 || self.bitref == 0b111 {
            self.delta *= 1.5;
        } else {
            self.delta /= 1.5;
        }
        self.delta = self.delta.clamp(0.01, 1.0);
        self.reference += if bit != 0 { self.delta } else { -self.delta };
        self.reference.clamp(-1.0, 1.0)
    }
}
#[derive(Clone, Copy)]
enum Stage {
    Gain(f32),
    FirstOrder(FirstOrder),
    Biquad(Biquad),
    Saturation {
        gain: f32,
        threshold: f32,
    },
    Compressor {
        state: CompressorState,
        threshold_db: f32,
        ratio: f32,
        makeup_db: f32,
    },
    Sidechain {
        state: CompressorState,
        side_hp: FirstOrder,
        threshold_db: f32,
        ratio: f32,
        makeup_db: f32,
    },
    Cvsd(CvsdState),
}
impl Stage {
    fn build(effect: &Effect) -> Self {
        match *effect {
            Effect::GainDb(db) => Stage::Gain(db_to_linear(db)),
            Effect::LowPass(hz) => Stage::FirstOrder(FirstOrder::low_pass(hz)),
            Effect::HighPass(hz) => Stage::FirstOrder(FirstOrder::high_pass(hz)),
            Effect::LowPassQ(hz, q) => Stage::Biquad(Biquad::new(hz, q, BiquadKind::LowPass)),
            Effect::HighPassQ(hz, q) => Stage::Biquad(Biquad::new(hz, q, BiquadKind::HighPass)),
            Effect::Peak(hz, q, gain_db) => Stage::Biquad(Biquad::peak(hz, q, gain_db)),
            Effect::Saturation {
                gain_db,
                threshold_db,
            } => Stage::Saturation {
                gain: db_to_linear(gain_db),
                threshold: db_to_linear(threshold_db),
            },
            Effect::Compressor {
                attack_ms,
                release_ms,
                threshold_db,
                ratio,
                makeup_db,
            } => Stage::Compressor {
                state: CompressorState::new(attack_ms, release_ms),
                threshold_db,
                ratio,
                makeup_db,
            },
            Effect::SidechainCompressor {
                attack_ms,
                release_ms,
                threshold_db,
                ratio,
                makeup_db,
                sidechain_hp_hz,
            } => Stage::Sidechain {
                state: CompressorState::new(attack_ms, release_ms),
                side_hp: FirstOrder::high_pass(sidechain_hp_hz),
                threshold_db,
                ratio,
                makeup_db,
            },
            Effect::Cvsd => Stage::Cvsd(CvsdState::new()),
        }
    }
    fn process(&mut self, input: f32) -> f32 {
        match self {
            Stage::Gain(gain) => input * *gain,
            Stage::FirstOrder(filter) => filter.process(input),
            Stage::Biquad(filter) => filter.process(input),
            Stage::Saturation { gain, threshold } => {
                let gained = input * *gain;
                if gained.abs() > *threshold {
                    gained.tanh()
                } else {
                    gained
                }
            }
            Stage::Compressor {
                state,
                threshold_db,
                ratio,
                makeup_db,
            } => state.process(input, input, *threshold_db, *ratio, *makeup_db),
            Stage::Sidechain {
                state,
                side_hp,
                threshold_db,
                ratio,
                makeup_db,
            } => {
                let side = side_hp.process(input);
                state.process(side, input, *threshold_db, *ratio, *makeup_db)
            }
            Stage::Cvsd(cvsd) => cvsd.process(input),
        }
    }
}

/// Stateful wet chain for one speaker stream.
pub(crate) struct EffectState {
    stages: Vec<Stage>,
}
impl EffectState {
    pub(crate) fn new(preset: PresetId) -> Self {
        Self {
            stages: preset.chain().iter().map(Stage::build).collect(),
        }
    }
    pub(crate) fn process(&mut self, samples: &mut [i16]) {
        for sample in samples.iter_mut() {
            let mut value = f32::from(*sample) / 32_768.0;
            for stage in &mut self.stages {
                value = stage.process(value);
            }
            *sample = (value * 32_767.0).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, samples: usize, amplitude: f32) -> Vec<i16> {
        (0..samples)
            .map(|i| {
                (amplitude * (2.0 * std::f32::consts::PI * freq * i as f32 / RATE).sin() * 32_767.0)
                    as i16
            })
            .collect()
    }
    fn rms(samples: &[i16]) -> f64 {
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    }
    fn run(preset: PresetId, samples: &mut [i16]) {
        EffectState::new(preset).process(samples);
    }

    #[test]
    fn filters_shape_frequency_response() {
        // Steady-state tail of an 8 kHz sine through Vintage loses most
        // energy to its 2.4 kHz lowpass despite later makeup gains;
        // 300 Hz passes the band mostly intact.
        let mut high = sine(8000.0, 48000, 0.5);
        let high_before = rms(&high[43200..]);
        run(PresetId::Vintage, &mut high);
        let high_after = rms(&high[43200..]);
        assert!(
            high_after < high_before * 0.5,
            "{high_after} vs {high_before}"
        );
        let mut low = sine(300.0, 48000, 0.5);
        run(PresetId::Vintage, &mut low);
        assert!(
            rms(&low[43200..]) > 3000.0,
            "300 Hz survives: {}",
            rms(&low[43200..])
        );
        // First-order highpass at 250 Hz kills 50 Hz hum.
        let mut state = EffectState::new(PresetId::Default);
        let mut hum = sine(50.0, 48000, 0.5);
        state.process(&mut hum);
        assert!(
            rms(&hum[43200..]) < 4000.0,
            "50 Hz hum attenuated: {}",
            rms(&hum[43200..])
        );
    }

    #[test]
    fn saturation_soft_clips_and_gain_scales() {
        let mut loud = sine(440.0, 4800, 0.9);
        run(PresetId::Vintage, &mut loud);
        let peak = loud.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak <= 32768, "bounded output: {peak}");
        assert!(
            rms(&loud) < 18000.0,
            "saturation chain tames loud peaks: {}",
            rms(&loud)
        );
        let mut quiet = sine(440.0, 4800, 0.05);
        let before = rms(&quiet);
        let mut state = EffectState::new(PresetId::Modern);
        state.process(&mut quiet);
        assert!(rms(&quiet) > before, "chain gain lifts quiet signal");
        // Pure gain stage is exact.
        let mut gain_state = EffectState {
            stages: vec![Stage::build(&Effect::GainDb(6.0))],
        };
        let mut samples = [1000i16, -2000, 3000];
        gain_state.process(&mut samples);
        assert_eq!(samples, [1995, -3990, 5985]);
    }

    #[test]
    fn compressor_reduces_loud_passages() {
        let mut loud = sine(440.0, 48000, 0.9);
        let mut state = EffectState {
            stages: vec![Stage::build(&Effect::Compressor {
                attack_ms: 10.0,
                release_ms: 200.0,
                threshold_db: -20.0,
                ratio: 0.25,
                makeup_db: 0.0,
            })],
        };
        state.process(&mut loud);
        // Steady-state RMS of a hard-compressed 0.9 sine sits far
        // below the uncompressed 0.64 FS RMS.
        assert!(rms(&loud) < 9000.0, "compressed rms {}", rms(&loud));
    }

    #[test]
    fn cvsd_tracks_the_input_waveform() {
        let input = sine(440.0, 9600, 0.5);
        let mut state = EffectState {
            stages: vec![Stage::build(&Effect::Cvsd)],
        };
        let mut out = input.clone();
        state.process(&mut out);
        // Correlation with the original should be strongly positive
        // (CVSD reference chases the waveform with bounded error).
        let num: f64 = input
            .iter()
            .zip(&out)
            .map(|(a, b)| f64::from(*a) * f64::from(*b))
            .sum();
        let den_a: f64 = input.iter().map(|s| f64::from(*s).powi(2)).sum();
        let den_b: f64 = out.iter().map(|s| f64::from(*s).powi(2)).sum();
        let corr = num / (den_a.sqrt() * den_b.sqrt());
        assert!(corr > 0.85, "CVSD tracking correlation {corr}");
        assert!(rms(&out) > 5000.0);
    }

    #[test]
    fn preset_selection_covers_models_and_encryption() {
        assert_eq!(
            preset_for("AN/ARC-210", Modulation::AM, false, true),
            PresetId::Modern
        );
        assert_eq!(
            preset_for("SCR-522A", Modulation::AM, false, true),
            PresetId::Vintage
        );
        assert_eq!(
            preset_for("whatever", Modulation::INTERCOM, false, true),
            PresetId::Intercom
        );
        assert_eq!(
            preset_for("whatever", Modulation::AM, false, true),
            PresetId::Default
        );
        assert_eq!(
            preset_for("AN/ARC-210", Modulation::AM, true, true),
            PresetId::Encryption
        );
        assert_eq!(
            preset_for("AN/ARC-210", Modulation::AM, true, false),
            PresetId::Modern,
            "encryption effect off falls back to the model chain"
        );
    }
}
