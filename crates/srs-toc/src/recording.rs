#![forbid(unsafe_code)]
//! Recording writer: a dedicated thread owning per-radio WAV files,
//! fed through a bounded channel from the worker drive loop so file
//! I/O never blocks audio. Segments arrive consent-filtered (the
//! worker substitutes the disallowed-speaker tone before sending).
//! Files are created lazily per active radio under
//! `<base_dir>/recording-<epoch-seconds>/radio-<n>.wav` (48 kHz mono
//! 16-bit PCM). On channel close the thread patches WAV header sizes
//! and exits; dropping the sender at worker shutdown finalizes files
//! asynchronously. Queue-full drops are counted by the caller.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;

pub struct RecordFrame {
    pub radio: u8,
    pub samples: Vec<i16>,
}

/// Writer channel messages: audio frames plus a per-mix-tick barrier
/// (only meaningful in mixdown mode, where it flushes one mixed frame
/// per tick so silence gaps are preserved).
pub enum RecordMessage {
    Frame(RecordFrame),
    Tick,
}

pub enum SendOutcome {
    Sent,
    Full,
    Closed,
}

pub struct RecordingWriter {
    tx: Option<SyncSender<RecordMessage>>,
    handle: Option<JoinHandle<()>>,
    pub dir: String,
}

const CHANNEL_CAPACITY: usize = 128;
const RATE: u32 = srs_audio::OUTPUT_RATE;

fn wav_header(data_bytes: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(RATE * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    header
}

struct RadioFile {
    file: std::fs::File,
    data_bytes: u64,
}
impl RadioFile {
    fn create(path: &std::path::Path) -> Option<Self> {
        let mut file = std::fs::File::create(path).ok()?;
        file.write_all(&wav_header(0)).ok()?;
        Some(Self {
            file,
            data_bytes: 0,
        })
    }
    fn append(&mut self, samples: &[i16]) {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        if self.file.write_all(&bytes).is_ok() {
            self.data_bytes += bytes.len() as u64;
        }
    }
    fn finalize(&mut self) {
        let data_bytes = u32::try_from(self.data_bytes).unwrap_or(u32::MAX);
        let _ = self.file.seek(SeekFrom::Start(4));
        let _ = self.file.write_all(&(36 + data_bytes).to_le_bytes());
        let _ = self.file.seek(SeekFrom::Start(40));
        let _ = self.file.write_all(&data_bytes.to_le_bytes());
        let _ = self.file.flush();
    }
}

fn run_writer(rx: Receiver<RecordMessage>, dir: std::path::PathBuf, mixdown: bool) {
    let mut files: HashMap<u8, RadioFile> = HashMap::new();
    // Mixdown state: per-radio samples accumulated for the current
    // tick, flushed on each Tick barrier.
    let mut tick_buffers: HashMap<u8, Vec<i16>> = HashMap::new();
    let mut mixdown_file: Option<RadioFile> = None;
    let mut mixdown_frame_len = srs_audio::OUTPUT_SAMPLES;
    while let Ok(message) = rx.recv() {
        match message {
            RecordMessage::Frame(frame) => {
                if mixdown {
                    let buffer = tick_buffers.entry(frame.radio).or_default();
                    if buffer.is_empty() {
                        buffer.extend_from_slice(&frame.samples);
                    } else {
                        for (slot, sample) in buffer.iter_mut().zip(&frame.samples) {
                            *slot = slot.saturating_add(*sample);
                        }
                        if frame.samples.len() > buffer.len() {
                            buffer.extend_from_slice(&frame.samples[buffer.len()..]);
                        }
                    }
                    mixdown_frame_len = mixdown_frame_len.max(frame.samples.len());
                } else {
                    if !files.contains_key(&frame.radio)
                        && let Some(file) =
                            RadioFile::create(&dir.join(format!("radio-{}.wav", frame.radio)))
                    {
                        files.insert(frame.radio, file);
                    }
                    if let Some(radio) = files.get_mut(&frame.radio) {
                        radio.append(&frame.samples);
                    }
                }
            }
            RecordMessage::Tick => {
                if !mixdown {
                    continue;
                }
                let present: Vec<&Vec<i16>> =
                    tick_buffers.values().filter(|b| !b.is_empty()).collect();
                if present.is_empty() && mixdown_file.is_none() {
                    // No audio yet: upstream also waits for first audio
                    // before creating output; silence gaps *after* the
                    // first frame are preserved as zero frames below.
                    continue;
                }
                let scale = 1.0 / (present.len().max(1) as f32).sqrt();
                let mut mixed = vec![0i16; mixdown_frame_len];
                for buffer in &present {
                    for (slot, sample) in mixed.iter_mut().zip(buffer.iter()) {
                        *slot = (*slot as f32 + f32::from(*sample) * scale)
                            .clamp(i16::MIN as f32, i16::MAX as f32)
                            as i16;
                    }
                }
                tick_buffers.clear();
                if mixdown_file.is_none() {
                    mixdown_file = RadioFile::create(&dir.join("mixdown.wav"));
                }
                if let Some(file) = mixdown_file.as_mut() {
                    file.append(&mixed);
                }
            }
        }
    }
    for radio in files.values_mut() {
        radio.finalize();
    }
    if let Some(mut file) = mixdown_file {
        file.finalize();
    }
}

impl RecordingWriter {
    /// Create the timestamped recording directory and spawn the
    /// writer thread. Returns `None` when the directory cannot be
    /// created (recording stays off rather than failing the session).
    pub fn spawn(base_dir: &str, mixdown: bool) -> Option<Self> {
        if base_dir.is_empty() {
            return None;
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dir = std::path::Path::new(base_dir).join(format!("recording-{secs}"));
        std::fs::create_dir_all(&dir).ok()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(CHANNEL_CAPACITY);
        let thread_dir = dir.clone();
        let handle = std::thread::Builder::new()
            .name("srs-recording".into())
            .spawn(move || run_writer(rx, thread_dir, mixdown))
            .ok()?;
        Some(Self {
            tx: Some(tx),
            handle: Some(handle),
            dir: dir.to_string_lossy().into_owned(),
        })
    }
    pub fn try_send(&self, frame: RecordFrame) -> SendOutcome {
        self.try_send_message(RecordMessage::Frame(frame))
    }
    /// Tick barrier for mixdown mode (ignored by per-radio mode).
    pub fn try_send_tick(&self) -> SendOutcome {
        self.try_send_message(RecordMessage::Tick)
    }
    fn try_send_message(&self, message: RecordMessage) -> SendOutcome {
        match self.tx.as_ref() {
            Some(tx) => match tx.try_send(message) {
                Ok(()) => SendOutcome::Sent,
                Err(TrySendError::Full(_)) => SendOutcome::Full,
                Err(TrySendError::Disconnected(_)) => SendOutcome::Closed,
            },
            None => SendOutcome::Closed,
        }
    }
    /// Close the channel and join the writer (finalizes headers).
    pub fn stop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
impl Drop for RecordingWriter {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Sine burst substituted for a non-consenting speaker's segment
/// (upstream `SineWaveOut(len, rate, 0.25)` at 175 Hz, phase restart
/// per segment).
pub fn disallowed_tone(samples: usize) -> Vec<i16> {
    (0..samples)
        .map(|index| {
            let value =
                0.25 * (2.0 * std::f32::consts::PI * 175.0 * index as f32 / RATE as f32).sin();
            (value * 32_767.0).round() as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("srs-recording-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn writer_creates_per_radio_wav_with_patched_sizes() {
        let base = temp_base("basic");
        let mut writer = RecordingWriter::spawn(base.to_str().unwrap(), false).unwrap();
        let dir = writer.dir.clone();
        for radio in [1u8, 2] {
            for frame in 0..3 {
                assert!(matches!(
                    writer.try_send(RecordFrame {
                        radio,
                        samples: vec![(1000 * (frame + 1)) as i16; 480],
                    }),
                    SendOutcome::Sent
                ));
            }
        }
        writer.stop();
        for radio in [1u8, 2] {
            let path = std::path::Path::new(&dir).join(format!("radio-{radio}.wav"));
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(bytes.len(), 44 + 3 * 480 * 2);
            assert_eq!(&bytes[0..4], b"RIFF");
            assert_eq!(
                u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize,
                bytes.len() - 8
            );
            assert_eq!(&bytes[36..40], b"data");
            assert_eq!(
                u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize,
                3 * 480 * 2
            );
            assert_eq!(i16::from_le_bytes(bytes[44..46].try_into().unwrap()), 1000);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn writer_drops_when_full_without_blocking() {
        let base = temp_base("full");
        let mut writer = RecordingWriter::spawn(base.to_str().unwrap(), false).unwrap();
        let mut sent = 0;
        for _ in 0..10000 {
            match writer.try_send(RecordFrame {
                radio: 1,
                samples: vec![1; 1920],
            }) {
                SendOutcome::Sent => sent += 1,
                SendOutcome::Full => break,
                SendOutcome::Closed => panic!("writer closed early"),
            }
        }
        assert!(sent > 0, "some frames accepted before filling");
        assert!(sent < 10000, "bounded channel eventually reports Full");
        writer.stop();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mixdown_mode_mixes_tick_frames_with_sqrt_headroom() {
        let base = temp_base("mixdown");
        let mut writer = RecordingWriter::spawn(base.to_str().unwrap(), true).unwrap();
        let dir = writer.dir.clone();
        // Tick 1: two radios at constant levels sum to (a+b)/sqrt(2).
        assert!(matches!(
            writer.try_send(RecordFrame {
                radio: 1,
                samples: vec![10000; 480],
            }),
            SendOutcome::Sent
        ));
        assert!(matches!(
            writer.try_send(RecordFrame {
                radio: 2,
                samples: vec![10000; 480],
            }),
            SendOutcome::Sent
        ));
        assert!(matches!(writer.try_send_tick(), SendOutcome::Sent));
        // Tick 2: silence is preserved as a zero frame.
        assert!(matches!(writer.try_send_tick(), SendOutcome::Sent));
        // Tick 3: one radio alone passes at unit scale.
        assert!(matches!(
            writer.try_send(RecordFrame {
                radio: 1,
                samples: vec![8000; 480],
            }),
            SendOutcome::Sent
        ));
        assert!(matches!(writer.try_send_tick(), SendOutcome::Sent));
        writer.stop();
        let bytes = std::fs::read(std::path::Path::new(&dir).join("mixdown.wav")).unwrap();
        // Each tick emits a full output frame (1920 samples default).
        assert_eq!(bytes.len(), 44 + 3 * 1920 * 2);
        let sample = |index: usize| {
            i16::from_le_bytes(bytes[44 + index * 2..46 + index * 2].try_into().unwrap())
        };
        assert_eq!(sample(0), 14142, "20000/sqrt(2) at tick 1");
        assert_eq!(sample(1920), 0, "silent tick preserved");
        assert_eq!(sample(3840), 8000, "single radio unscaled");
        assert!(!std::path::Path::new(&dir).join("radio-1.wav").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn disallowed_tone_is_quiet_175hz_sine() {
        let tone = disallowed_tone(4800);
        assert_eq!(tone[0], 0);
        let peak = tone.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!((8000..=8300).contains(&peak), "0.25 FS peak {peak}");
        let crossings = tone.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        // 175 Hz over 0.1 s = 17.5 cycles ≈ 35 crossings.
        assert!((30..=40).contains(&crossings), "{crossings}");
    }
}
