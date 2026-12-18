//! Fixed-ratio filters, both original (not a port of upstream
//! `EventDrivenResampler` / `WdlResampler`). Coefficients are generated once
//! outside callbacks.
//!
//! The decimator is the 48 -> 16 kHz speech lowpass. `RateConverter` is the
//! 44.1 <-> 48 kHz device bridge: upstream `AudioManager` at `d01f540c`
//! resamples whatever WASAPI capture format it is given to 16 kHz and plays
//! a 48 kHz mix into shared-mode WASAPI (the engine resamples to the device).
//! This converter covers the one extra rate we open ourselves, on the worker,
//! so a 44.1-only device is not rejected.
const TAPS: usize = 97;
pub(crate) struct Decimator {
    taps: [f32; TAPS],
    delay: [f32; TAPS],
    position: usize,
    phase: usize,
}
impl Decimator {
    pub fn new() -> Self {
        let mut taps = std::array::from_fn(|i| {
            let x = i as f64 - (TAPS - 1) as f64 / 2.0;
            let cutoff = 7000.0 / 48000.0;
            let sinc = if x == 0.0 {
                2.0 * cutoff
            } else {
                (2.0 * std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * x)
            };
            let angle = std::f64::consts::TAU * i as f64 / (TAPS - 1) as f64;
            (sinc * (0.42 - 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos())) as f32
        });
        let sum: f32 = taps.iter().sum();
        for tap in &mut taps {
            *tap /= sum;
        }
        Self {
            taps,
            delay: [0.0; TAPS],
            position: 0,
            phase: 0,
        }
    }
    pub fn reset(&mut self) {
        self.delay.fill(0.0);
        self.position = 0;
        self.phase = 0;
    }
    pub fn sample(&mut self, input: f32) -> Option<i16> {
        self.delay[self.position] = input;
        self.position = (self.position + 1) % TAPS;
        self.phase = (self.phase + 1) % 3;
        if self.phase != 0 {
            return None;
        }
        let mut sample = 0.0;
        for (i, coefficient) in self.taps.iter().enumerate() {
            sample += coefficient * self.delay[(self.position + TAPS - 1 - i) % TAPS];
        }
        Some((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16)
    }
}

/// Streaming converter between a supported device rate and 48 kHz.
/// 48-tap Blackman-windowed sinc, cutoff just under the lower Nyquist.
/// Ratios whose reduced output period fits in the phase table use exact
/// phases (44.1↔48 is 147:160). Wider ratios quantize the fraction to
/// 512 phases. `push` emits every output that has a full window; the
/// first outputs wait out the 24-sample group delay.
const CONV_TAPS: usize = 48;
const CONV_HALF: usize = CONV_TAPS / 2;
const CONV_PHASES: usize = 512;
const CONV_DELAY: usize = 128;
/// Rates a device may be opened at. 48 kHz is preferred by `choose_config`;
/// the others are fallbacks. 192 kHz does not fit a 40 ms playback frame.
pub(crate) fn supported_rate(rate: u32) -> bool {
    matches!(
        rate,
        8_000 | 16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000 | 88_200 | 96_000
    )
}
/// Preference order: native mix rate, then integer-related higher rates,
/// then 44.1, then lower rates. A device that offers 48 kHz is never
/// opened at another rate.
pub(crate) const PREFERRED_RATES: [u32; 9] = [
    48_000, 96_000, 88_200, 44_100, 32_000, 24_000, 22_050, 16_000, 8_000,
];
pub(crate) struct RateConverter {
    in_per: u64,
    out_per: u64,
    coeffs: Box<[[f32; CONV_TAPS]; CONV_PHASES]>,
    delay: [f32; CONV_DELAY],
    write: usize,
    pushed: u64,
    next_out: u64,
}
impl RateConverter {
    /// Both rates must be [supported](supported_rate) and different.
    /// The converter is built once, at stream open, not in a callback.
    pub fn new(from: u32, to: u32) -> Option<Self> {
        if from == to || !supported_rate(from) || !supported_rate(to) {
            return None;
        }
        let g = gcd(from, to);
        let in_per = u64::from(from / g);
        let out_per = u64::from(to / g);
        let cutoff = 0.45 * (f64::from(from.min(to)) / f64::from(from));
        let phases = (out_per as usize).min(CONV_PHASES);
        let mut coeffs = Box::new([[0.0f32; CONV_TAPS]; CONV_PHASES]);
        for phase in 0..phases {
            let frac = if out_per as usize <= CONV_PHASES {
                phase as f64 / out_per as f64
            } else {
                phase as f64 / CONV_PHASES as f64
            };
            let mut sum = 0.0f64;
            let mut row = [0.0f64; CONV_TAPS];
            for (k, coeff) in row.iter_mut().enumerate() {
                let offset = k as f64 - CONV_HALF as f64 - frac;
                *coeff = windowed_sinc(offset, cutoff);
                sum += *coeff;
            }
            if sum != 0.0 {
                for (dst, src) in coeffs[phase].iter_mut().zip(row) {
                    *dst = (src / sum) as f32;
                }
            }
        }
        Some(Self {
            in_per,
            out_per,
            coeffs,
            delay: [0.0; CONV_DELAY],
            write: 0,
            pushed: 0,
            next_out: 0,
        })
    }
    pub fn reset(&mut self) {
        self.delay.fill(0.0);
        self.write = 0;
        self.pushed = 0;
        self.next_out = 0;
    }
    /// Store one input sample and emit every output whose window is full.
    /// The closure runs on the caller thread (the worker), never a callback.
    pub fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
        self.delay[self.write] = sample;
        self.write = (self.write + 1) % CONV_DELAY;
        self.pushed += 1;
        while let Some(output) = self.pull() {
            emit(output);
        }
    }
    fn at(&self, index: u64) -> f32 {
        self.delay[(index as usize) % CONV_DELAY]
    }
    fn pull(&mut self) -> Option<f32> {
        let numer = self.next_out * self.in_per;
        let center = numer / self.out_per;
        if center + CONV_HALF as u64 >= self.pushed {
            return None;
        }
        let phase = if self.out_per as usize <= CONV_PHASES {
            (numer % self.out_per) as usize
        } else {
            ((numer % self.out_per) * CONV_PHASES as u64 / self.out_per) as usize
        };
        let coeffs = &self.coeffs[phase.min(CONV_PHASES - 1)];
        let mut acc = 0.0f32;
        for (k, coeff) in coeffs.iter().enumerate() {
            let index = center as i64 + k as i64 - CONV_HALF as i64;
            if index < 0 {
                continue;
            }
            let index = index as u64;
            if index >= self.pushed || self.pushed - index > CONV_DELAY as u64 {
                continue;
            }
            acc += coeff * self.at(index);
        }
        self.next_out += 1;
        Some(acc)
    }
}
fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let next = a % b;
        a = b;
        b = next;
    }
    a
}
fn windowed_sinc(offset: f64, cutoff: f64) -> f64 {
    let n = CONV_TAPS as f64;
    let x = offset + n / 2.0;
    if !(0.0..=n).contains(&x) {
        return 0.0;
    }
    let angle = std::f64::consts::TAU * x / n;
    let window = 0.42 - 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos();
    let sinc = if offset.abs() < 1e-12 {
        2.0 * cutoff
    } else {
        (2.0 * std::f64::consts::PI * cutoff * offset).sin() / (std::f64::consts::PI * offset)
    };
    sinc * window
}

#[cfg(test)]
mod tests {
    use super::RateConverter;

    fn tone(freq: f64, rate: f64, n: usize, phase: f64) -> Vec<f32> {
        (0..n)
            .map(|i| (std::f64::consts::TAU * freq * (i as f64 / rate) + phase).sin() as f32)
            .collect()
    }
    fn convert(from: u32, to: u32, input: &[f32]) -> Vec<f32> {
        let mut converter = RateConverter::new(from, to).unwrap();
        let mut out = Vec::new();
        for &sample in input {
            converter.push(sample, |y| out.push(y));
        }
        out
    }
    /// Least-squares sine fit SNR, in dB. A pure tone of `freq` scores high
    /// even if the converter's group delay shifts the phase.
    fn tone_snr(samples: &[f32], freq: f64, rate: f64) -> f64 {
        let mut ss = 0.0;
        let mut sc = 0.0;
        let mut cc = 0.0;
        let mut sy = 0.0;
        let mut cy = 0.0;
        for (i, &y) in samples.iter().enumerate() {
            let t = i as f64 / rate;
            let s = (std::f64::consts::TAU * freq * t).sin();
            let c = (std::f64::consts::TAU * freq * t).cos();
            ss += s * s;
            sc += s * c;
            cc += c * c;
            sy += s * f64::from(y);
            cy += c * f64::from(y);
        }
        let det = ss * cc - sc * sc;
        let a = (sy * cc - cy * sc) / det;
        let b = (ss * cy - sc * sy) / det;
        let mut err = 0.0;
        let mut sig = 0.0;
        for (i, &y) in samples.iter().enumerate() {
            let t = i as f64 / rate;
            let fit = a * (std::f64::consts::TAU * freq * t).sin()
                + b * (std::f64::consts::TAU * freq * t).cos();
            err += (f64::from(y) - fit).powi(2);
            sig += fit * fit;
        }
        10.0 * (sig / err).log10()
    }

    #[test]
    fn ratio_44100_to_48000_preserves_a_1khz_tone() {
        let input = tone(1000.0, 44100.0, 44100, 0.3);
        let output = convert(44_100, 48_000, &input);
        // 1 s of input, minus the 24-sample group delay, at 160/147.
        assert!(output.len() > 47_000, "len {}", output.len());
        let snr = tone_snr(&output[2000..], 1000.0, 48000.0);
        assert!(snr > 60.0, "snr {snr}");
    }

    #[test]
    fn ratio_48000_to_44100_preserves_a_1khz_tone_and_frame_count() {
        let mut converter = RateConverter::new(48_000, 44_100).unwrap();
        let mut counts = Vec::new();
        for frame in 0..4 {
            let input = tone(1000.0, 48000.0, 1920, frame as f64 * 1920.0);
            let mut n = 0;
            for sample in input {
                converter.push(sample, |_| n += 1);
            }
            counts.push(n);
        }
        // First frame is short by the group delay; each later 1920-sample
        // frame is exactly 40 ms at 44.1 kHz (1764 samples).
        assert!(counts[0] < 1764, "{counts:?}");
        assert_eq!(&counts[1..], &[1764, 1764, 1764]);
        let input = tone(1000.0, 48000.0, 48000, 0.0);
        let output = convert(48_000, 44_100, &input);
        let snr = tone_snr(&output[2000..], 1000.0, 44100.0);
        assert!(snr > 60.0, "snr {snr}");
    }

    #[test]
    fn integer_ratios_preserve_a_1khz_tone_and_steady_frame_count() {
        for (rate, per_frame) in [(8_000, 320), (16_000, 640), (32_000, 1280), (96_000, 3840)] {
            let mut converter = RateConverter::new(48_000, rate).unwrap();
            let mut counts = Vec::new();
            for frame in 0..3 {
                let input = tone(1000.0, 48000.0, 1920, frame as f64 * 1920.0);
                let mut n = 0;
                for sample in input {
                    converter.push(sample, |_| n += 1);
                }
                counts.push(n);
            }
            assert!(counts[0] < per_frame, "{rate} {counts:?}");
            assert_eq!(&counts[1..], &[per_frame, per_frame], "{rate}");
            let input = tone(1000.0, rate as f64, rate as usize, 0.2);
            let output = convert(rate, 48_000, &input);
            assert!(output.len() > 40_000, "{rate} len {}", output.len());
            let snr = tone_snr(&output[2000..], 1000.0, 48000.0);
            assert!(snr > 55.0, "{rate} snr {snr}");
        }
    }

    #[test]
    fn converter_rejects_unsupported_rates_and_resets() {
        assert!(RateConverter::new(48_000, 48_000).is_none());
        assert!(RateConverter::new(11_025, 48_000).is_none());
        assert!(RateConverter::new(192_000, 48_000).is_none());
        assert!(RateConverter::new(16_000, 48_000).is_some());
        let mut converter = RateConverter::new(44_100, 48_000).unwrap();
        let mut n = 0;
        for sample in tone(440.0, 44100.0, 441, 0.0) {
            converter.push(sample, |_| n += 1);
        }
        assert!(n > 0);
        converter.reset();
        let mut after = 0;
        converter.push(0.0, |_| after += 1);
        assert_eq!(after, 0);
    }
}
