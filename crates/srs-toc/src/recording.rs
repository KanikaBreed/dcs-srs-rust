#![forbid(unsafe_code)]
//! Recording writer: a dedicated thread owning per-radio output
//! files, fed through a bounded channel from the worker drive loop
//! so file I/O never blocks audio. Segments arrive
//! consent-filtered (the worker substitutes the disallowed-speaker
//! tone before sending). Files are created lazily per active radio
//! under `<base_dir>/recording-<epoch-seconds>/radio-<n>.wav`
//! (48 kHz mono 16-bit PCM), `.opus` (Ogg/Opus) when Opus is
//! selected, or `.mp3` (raw MPEG Layer III, ABR clamped to the
//! MPEG-1 table range) when MP3 is selected; mixdown uses
//! `mixdown.<ext>`.
//! On channel close the thread patches WAV header sizes / writes
//! the Ogg end-of-stream page and exits; dropping the sender at
//! worker shutdown finalizes files asynchronously. Queue-full
//! drops are counted by the caller.

use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;

pub struct RecordFrame {
    pub radio: u8,
    /// Original speaker (own id for own transmissions); used for
    /// per-speaker file separation, ignored in mixdown mode.
    pub speaker: srs_protocol::voice::ClientId,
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

/// Recording container format. Wav is our default (upstream offers
/// only mp3/opus); Opus writes one Ogg page per 40 ms packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordingFormat {
    #[default]
    Wav,
    Opus,
    Mp3,
}
impl RecordingFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Opus => "opus",
            Self::Mp3 => "mp3",
        }
    }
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

struct WavFile {
    file: std::fs::File,
    data_bytes: u64,
}
impl WavFile {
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

/// Ogg CRC32 (polynomial 0x04c11db7, MSB-first, init 0), per the Ogg
/// container specification.
fn ogg_crc(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Write one Ogg page holding a single packet (or an empty
/// end-of-stream page when `packet` is empty and `segments` must be
/// zero-length). Returns false on write failure; the caller keeps
/// recording into the void rather than failing the session.
#[allow(clippy::too_many_arguments)]
fn write_ogg_page(
    file: &mut std::fs::File,
    serial: u32,
    sequence: u32,
    granule: i64,
    flags: u8,
    packet: &[u8],
) -> bool {
    let mut segments: Vec<u8> = Vec::new();
    let mut remaining = packet.len();
    if remaining == 0 {
        // Empty page: no segments at all.
    } else {
        while remaining >= 255 {
            segments.push(255);
            remaining -= 255;
        }
        segments.push(remaining as u8);
    }
    let mut page = Vec::with_capacity(27 + segments.len() + packet.len());
    page.extend_from_slice(b"OggS");
    page.push(0); // stream structure version
    page.push(flags);
    page.extend_from_slice(&granule.to_le_bytes());
    page.extend_from_slice(&serial.to_le_bytes());
    page.extend_from_slice(&sequence.to_le_bytes());
    page.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    page.push(u8::try_from(segments.len()).unwrap_or(255));
    page.extend_from_slice(&segments);
    page.extend_from_slice(packet);
    let crc = ogg_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    file.write_all(&page).is_ok()
}

/// Ogg/Opus output file: OpusHead + OpusTags pages, then one page
/// per 40 ms packet. Samples accumulate in `pending`; a short tail
/// at finalize is zero-padded to a full packet (≤40 ms of trailing
/// silence) so packet durations stay uniform.
struct OpusFile {
    file: std::fs::File,
    encoder: srs_audio::RecordingEncoder,
    pending: Vec<i16>,
    serial: u32,
    sequence: u32,
    granule: i64,
}

const PACKET_SAMPLES: usize = srs_audio::OUTPUT_SAMPLES;
impl OpusFile {
    fn create(path: &std::path::Path, serial: u32, bitrate_kbps: u16) -> Option<Self> {
        let mut file = std::fs::File::create(path).ok()?;
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(1); // channels (mono)
        head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
        head.extend_from_slice(&RATE.to_le_bytes()); // input sample rate
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // channel mapping family (mono)
        if !write_ogg_page(&mut file, serial, 0, 0, 0x02, &head) {
            return None;
        }
        let vendor = b"dcs-srs-rust";
        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes()); // user comment count
        if !write_ogg_page(&mut file, serial, 1, 0, 0, &tags) {
            return None;
        }
        Some(Self {
            file,
            encoder: srs_audio::RecordingEncoder::new(bitrate_kbps).ok()?,
            pending: Vec::new(),
            serial,
            sequence: 2,
            granule: 0,
        })
    }
    fn emit(&mut self, frame: &[i16; PACKET_SAMPLES], flags: u8) {
        let mut packet = Vec::new();
        if self.encoder.encode_frame(frame, &mut packet).is_err() {
            return;
        }
        self.granule += PACKET_SAMPLES as i64;
        if write_ogg_page(
            &mut self.file,
            self.serial,
            self.sequence,
            self.granule,
            flags,
            &packet,
        ) {
            self.sequence += 1;
        }
    }
    fn append(&mut self, samples: &[i16]) {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= PACKET_SAMPLES {
            let Ok(frame): Result<[i16; PACKET_SAMPLES], _> =
                self.pending[..PACKET_SAMPLES].try_into()
            else {
                break;
            };
            self.pending.drain(..PACKET_SAMPLES);
            self.emit(&frame, 0);
        }
    }
    fn finalize(&mut self) {
        if !self.pending.is_empty() {
            let mut frame = [0i16; PACKET_SAMPLES];
            frame[..self.pending.len()].copy_from_slice(&self.pending);
            self.pending.clear();
            self.emit(&frame, 0x04); // end of stream on the last page
        } else {
            // EOS on an empty page at the current granule.
            if write_ogg_page(
                &mut self.file,
                self.serial,
                self.sequence,
                self.granule,
                0x04,
                &[],
            ) {
                self.sequence += 1;
            }
        }
        let _ = self.file.flush();
    }
}

/// MP3 output file (`sori-mp3-enc` streaming encoder): samples are
/// pushed as they arrive and confirmed frames drained to disk, so
/// memory stays bounded for long recordings. The encoder starts
/// with a placeholder Info tag frame; `finalize` flushes and
/// overwrites it with the completed gapless tag (seekable file, as
/// with the WAV header patch). The configured bitrate is clamped
/// to 32–256 kbit/s and snapped to the nearest MPEG-1 Layer III
/// table entry for 48 kHz (CBR; the shared 16–256 slider
/// therefore floors at 32 for MP3).
struct Mp3File {
    file: std::fs::File,
    encoder: sori_mp3_enc::Encoder,
    out: Vec<u8>,
}
impl Mp3File {
    fn create(path: &std::path::Path, bitrate_kbps: u16) -> Option<Self> {
        // CBR snapped to the MPEG-1 Layer III table (ABR overshoots
        // its mean on short clips; CBR sizes predictably).
        const TABLE: [u16; 13] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256];
        let requested = bitrate_kbps.clamp(32, 256);
        let snapped = TABLE
            .iter()
            .min_by_key(|&&entry| entry.abs_diff(requested))
            .copied()
            .unwrap_or(64);
        let settings = sori_mp3_enc::Settings::new(RATE, 1, sori_mp3_enc::Quality::Cbr(snapped));
        let encoder = sori_mp3_enc::Encoder::from_settings_with_tag(&settings).ok()?;
        let file = std::fs::File::create(path).ok()?;
        Some(Self {
            file,
            encoder,
            out: Vec::new(),
        })
    }
    fn append(&mut self, samples: &[i16]) {
        if self.encoder.push_i16(samples).is_ok() {
            self.out.clear();
            self.encoder.drain_into(&mut self.out);
            let _ = self.file.write_all(&self.out);
        }
    }
    fn finalize(&mut self) {
        self.out.clear();
        if let Ok(finished) = self.encoder.finish_with_tag(&mut self.out) {
            let _ = self.file.write_all(&self.out);
            if let Some(tag) = finished.tag
                && !tag.is_empty()
            {
                let _ = self.file.seek(SeekFrom::Start(0));
                let _ = self.file.write_all(&tag);
            }
        }
        let _ = self.file.flush();
    }
}

enum RadioFile {
    Wav(WavFile),
    Opus(OpusFile),
    // Boxed: the encoder state is by far the largest variant.
    Mp3(Box<Mp3File>),
}
impl RadioFile {
    /// `serial_seed` distinguishes Ogg streams (radio index;
    /// u8::MAX for mixdown).
    fn create(
        path: &std::path::Path,
        format: RecordingFormat,
        serial_seed: u8,
        bitrate_kbps: u16,
    ) -> Option<Self> {
        // "SRS" + stream byte: stable per-session stream serials.
        let serial = 0x5352_5000 | u32::from(serial_seed);
        match format {
            RecordingFormat::Wav => WavFile::create(path).map(Self::Wav),
            RecordingFormat::Opus => OpusFile::create(path, serial, bitrate_kbps).map(Self::Opus),
            RecordingFormat::Mp3 => Mp3File::create(path, bitrate_kbps)
                .map(Box::new)
                .map(Self::Mp3),
        }
    }
    fn append(&mut self, samples: &[i16]) {
        match self {
            Self::Wav(file) => file.append(samples),
            Self::Opus(file) => file.append(samples),
            Self::Mp3(file) => file.append(samples),
        }
    }
    fn finalize(&mut self) {
        match self {
            Self::Wav(file) => file.finalize(),
            Self::Opus(file) => file.finalize(),
            Self::Mp3(file) => file.finalize(),
        }
    }
}

fn run_writer(
    rx: Receiver<RecordMessage>,
    dir: std::path::PathBuf,
    mixdown: bool,
    format: RecordingFormat,
    bitrate_kbps: u16,
    per_speaker: bool,
) {
    let mut files: HashMap<(u8, String), RadioFile> = HashMap::new();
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
                    // Per-speaker files separate each consenting
                    // speaker's audio on the radio
                    // (`radio-<n>-<speaker-id>.<ext>`; ClientId bytes
                    // are filename-safe ASCII). Mixdown ignores this.
                    let speaker_key = if per_speaker {
                        String::from_utf8_lossy(frame.speaker.as_bytes()).into_owned()
                    } else {
                        String::new()
                    };
                    let key = (frame.radio, speaker_key);
                    if !files.contains_key(&key)
                        && let Some(file) = RadioFile::create(
                            &dir.join(if key.1.is_empty() {
                                format!("radio-{}.{}", frame.radio, format.extension())
                            } else {
                                format!("radio-{}-{}.{}", frame.radio, key.1, format.extension())
                            }),
                            format,
                            frame.radio,
                            bitrate_kbps,
                        )
                    {
                        files.insert(key.clone(), file);
                    }
                    if let Some(radio) = files.get_mut(&key) {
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
                    mixdown_file = RadioFile::create(
                        &dir.join(format!("mixdown.{}", format.extension())),
                        format,
                        u8::MAX,
                        bitrate_kbps,
                    );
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
    pub fn spawn(
        base_dir: &str,
        mixdown: bool,
        format: RecordingFormat,
        bitrate_kbps: u16,
        per_speaker: bool,
    ) -> Option<Self> {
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
            .spawn(move || run_writer(rx, thread_dir, mixdown, format, bitrate_kbps, per_speaker))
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

    fn speaker_a() -> srs_protocol::voice::ClientId {
        srs_protocol::voice::ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap()
    }
    fn speaker_b() -> srs_protocol::voice::ClientId {
        srs_protocol::voice::ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap()
    }

    fn temp_base(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("srs-recording-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn writer_creates_per_radio_wav_with_patched_sizes() {
        let base = temp_base("basic");
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            false,
            RecordingFormat::Wav,
            srs_audio::RECORDING_BITRATE_DEFAULT_KBPS,
            false,
        )
        .unwrap();
        let dir = writer.dir.clone();
        for radio in [1u8, 2] {
            for frame in 0..3 {
                assert!(matches!(
                    writer.try_send(RecordFrame {
                        radio,
                        speaker: speaker_a(),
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
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            false,
            RecordingFormat::Wav,
            srs_audio::RECORDING_BITRATE_DEFAULT_KBPS,
            false,
        )
        .unwrap();
        let mut sent = 0;
        for _ in 0..10000 {
            match writer.try_send(RecordFrame {
                radio: 1,
                speaker: speaker_a(),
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
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            true,
            RecordingFormat::Wav,
            srs_audio::RECORDING_BITRATE_DEFAULT_KBPS,
            false,
        )
        .unwrap();
        let dir = writer.dir.clone();
        // Tick 1: two radios at constant levels sum to (a+b)/sqrt(2).
        assert!(matches!(
            writer.try_send(RecordFrame {
                radio: 1,
                speaker: speaker_a(),
                samples: vec![10000; 480],
            }),
            SendOutcome::Sent
        ));
        assert!(matches!(
            writer.try_send(RecordFrame {
                radio: 2,
                speaker: speaker_a(),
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
                speaker: speaker_a(),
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
    fn opus_mode_writes_valid_ogg_pages_that_decode() {
        let base = temp_base("opus");
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            false,
            RecordingFormat::Opus,
            srs_audio::RECORDING_BITRATE_DEFAULT_KBPS,
            false,
        )
        .unwrap();
        let dir = writer.dir.clone();
        let sine = |n: usize| {
            (0..n)
                .map(|i| {
                    (12000.0 * (std::f64::consts::TAU * 700.0 * i as f64 / 48_000.0).sin()) as i16
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..3 {
            assert!(matches!(
                writer.try_send(RecordFrame {
                    radio: 1,
                    speaker: speaker_a(),
                    samples: sine(1920),
                }),
                SendOutcome::Sent
            ));
        }
        // Short tail: zero-padded into a fourth packet at finalize.
        assert!(matches!(
            writer.try_send(RecordFrame {
                radio: 1,
                speaker: speaker_a(),
                samples: sine(480),
            }),
            SendOutcome::Sent
        ));
        writer.stop();
        let dir_path = std::path::Path::new(&dir);
        assert!(
            !dir_path.join("radio-1.wav").exists(),
            "no WAV in Opus mode"
        );
        let bytes = std::fs::read(dir_path.join("radio-1.opus")).unwrap();
        // Walk Ogg pages, verifying CRCs independently of the writer.
        struct Page {
            flags: u8,
            granule: i64,
            serial: u32,
            sequence: u32,
            packet: Vec<u8>,
        }
        let mut pages: Vec<Page> = Vec::new();
        let mut pos = 0;
        while pos < bytes.len() {
            assert_eq!(&bytes[pos..pos + 4], b"OggS", "page magic at {pos}");
            assert_eq!(bytes[pos + 4], 0, "stream version");
            let flags = bytes[pos + 5];
            let granule = i64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().unwrap());
            let serial = u32::from_le_bytes(bytes[pos + 14..pos + 18].try_into().unwrap());
            let sequence = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().unwrap());
            let crc_stored = u32::from_le_bytes(bytes[pos + 22..pos + 26].try_into().unwrap());
            let nseg = usize::from(bytes[pos + 26]);
            let seg_start = pos + 27;
            let packet_len: usize = bytes[seg_start..seg_start + nseg]
                .iter()
                .map(|&s| usize::from(s))
                .sum();
            let page_end = seg_start + nseg + packet_len;
            let mut page_bytes = bytes[pos..page_end].to_vec();
            page_bytes[22..26].copy_from_slice(&0u32.to_le_bytes());
            assert_eq!(ogg_crc(&page_bytes), crc_stored, "page {sequence} CRC");
            pages.push(Page {
                flags,
                granule,
                serial,
                sequence,
                packet: bytes[seg_start + nseg..page_end].to_vec(),
            });
            pos = page_end;
        }
        assert_eq!(pos, bytes.len(), "pages exactly tile the file");
        assert_eq!(pages.len(), 6, "OpusHead + OpusTags + 4 audio packets");
        assert_eq!(pages[0].flags & 0x02, 0x02, "first page is BOS");
        assert!(pages[0].packet.starts_with(b"OpusHead"), "OpusHead packet");
        assert_eq!(pages[0].packet[9], 1, "mono channel count in OpusHead");
        assert!(pages[1].packet.starts_with(b"OpusTags"), "OpusTags packet");
        let granules: Vec<i64> = pages.iter().map(|page| page.granule).collect();
        assert_eq!(granules, [0, 0, 1920, 3840, 5760, 7680]);
        for (index, page) in pages.iter().enumerate() {
            assert_eq!(page.sequence, index as u32);
            assert_eq!(page.serial, pages[0].serial);
        }
        assert_eq!(
            pages.last().unwrap().flags & 0x04,
            0x04,
            "EOS on final page"
        );
        // Every audio packet decodes to the 700 Hz tone at level.
        let mut decoder = srs_audio::Decoder::new().unwrap();
        let mut pcm = [0i16; 1920];
        for page in &pages[2..] {
            decoder.decode(&page.packet, &mut pcm).unwrap();
            let rms = (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / 1920.0).sqrt();
            assert!(rms > 3000.0, "decoded tone rms {rms}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn opus_mode_at_low_bitrate_still_decodes() {
        let base = temp_base("opus-low");
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            false,
            RecordingFormat::Opus,
            32,
            false,
        )
        .unwrap();
        let dir = writer.dir.clone();
        let sine = |n: usize| {
            (0..n)
                .map(|i| {
                    (12000.0 * (std::f64::consts::TAU * 700.0 * i as f64 / 48_000.0).sin()) as i16
                })
                .collect::<Vec<_>>()
        };
        for _ in 0..2 {
            assert!(matches!(
                writer.try_send(RecordFrame {
                    radio: 3,
                    speaker: speaker_a(),
                    samples: sine(1920),
                }),
                SendOutcome::Sent
            ));
        }
        writer.stop();
        let bytes = std::fs::read(std::path::Path::new(&dir).join("radio-3.opus")).unwrap();
        // Extract the two audio packets (skip OpusHead/OpusTags pages)
        // and decode them at the low bitrate.
        let mut packets: Vec<&[u8]> = Vec::new();
        let mut pos = 0;
        while pos < bytes.len() {
            assert_eq!(&bytes[pos..pos + 4], b"OggS");
            let nseg = usize::from(bytes[pos + 26]);
            let seg_start = pos + 27;
            let packet_len: usize = bytes[seg_start..seg_start + nseg]
                .iter()
                .map(|&s| usize::from(s))
                .sum();
            packets.push(&bytes[seg_start + nseg..seg_start + nseg + packet_len]);
            pos = seg_start + nseg + packet_len;
        }
        assert_eq!(
            packets.len(),
            5,
            "head + tags + 2 audio packets + empty EOS page"
        );
        let mut decoder = srs_audio::Decoder::new().unwrap();
        let mut pcm = [0i16; 1920];
        for packet in &packets[2..4] {
            decoder.decode(packet, &mut pcm).unwrap();
            let rms = (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / 1920.0).sqrt();
            assert!(rms > 2000.0, "32 kbit/s tone still audible: rms {rms}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mp3_mode_writes_valid_frame_stream() {
        let base = temp_base("mp3");
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            false,
            RecordingFormat::Mp3,
            64,
            false,
        )
        .unwrap();
        let dir = writer.dir.clone();
        let sine = |n: usize| {
            (0..n)
                .map(|i| {
                    (12000.0 * (std::f64::consts::TAU * 700.0 * i as f64 / 48_000.0).sin()) as i16
                })
                .collect::<Vec<_>>()
        };
        // One second of tone in 40 ms frames.
        for _ in 0..25 {
            assert!(matches!(
                writer.try_send(RecordFrame {
                    radio: 1,
                    speaker: speaker_a(),
                    samples: sine(1920),
                }),
                SendOutcome::Sent
            ));
        }
        writer.stop();
        let dir_path = std::path::Path::new(&dir);
        assert!(!dir_path.join("radio-1.wav").exists(), "no WAV in MP3 mode");
        let bytes = std::fs::read(dir_path.join("radio-1.mp3")).unwrap();
        // Walk MPEG-1 Layer III frames independently of the encoder:
        // header sync/version/layer, bitrate + sample-rate indexes,
        // padding; frame length 144*bitrate/rate + padding must tile
        // the file exactly.
        const BITRATES: [u32; 15] = [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ];
        const RATES: [u32; 4] = [44100, 48000, 32000, 0];
        let mut pos = 0;
        let mut frames = 0;
        while pos < bytes.len() {
            assert!(pos + 4 <= bytes.len(), "truncated frame header at {pos}");
            let header = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
            assert_eq!(header >> 21, 0x7FF, "frame sync at {pos}");
            assert_eq!((header >> 19) & 0b11, 0b11, "MPEG-1 at {pos}");
            assert_eq!((header >> 17) & 0b11, 0b01, "Layer III at {pos}");
            let bitrate = BITRATES[((header >> 12) & 0xF) as usize] * 1000;
            let rate = RATES[((header >> 10) & 0b11) as usize];
            assert!(bitrate > 0 && rate > 0, "free-format/reserved at {pos}");
            let padding = ((header >> 9) & 1) as usize;
            let frame_len = (144 * bitrate / rate) as usize + padding;
            assert!(frame_len >= 4, "frame length at {pos}");
            pos += frame_len;
            frames += 1;
        }
        assert_eq!(pos, bytes.len(), "frames exactly tile the file");
        assert!(frames >= 40, "1 s at 48 kHz is >= 40 frames, got {frames}");
        let avg_kbps = bytes.len() as f64 * 8.0 / 1000.0;
        assert!(
            (51.2..76.8).contains(&avg_kbps),
            "64 kbit/s ABR sizes within 20%: {avg_kbps:.1} kbit/s"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn per_speaker_mode_writes_one_file_per_speaker_and_radio() {
        let base = temp_base("perspeaker");
        let mut writer = RecordingWriter::spawn(
            base.to_str().unwrap(),
            false,
            RecordingFormat::Wav,
            srs_audio::RECORDING_BITRATE_DEFAULT_KBPS,
            true,
        )
        .unwrap();
        let dir = writer.dir.clone();
        for (speaker, level) in [(speaker_a(), 1000i16), (speaker_b(), 2000i16)] {
            assert!(matches!(
                writer.try_send(RecordFrame {
                    radio: 1,
                    speaker,
                    samples: vec![level; 480],
                }),
                SendOutcome::Sent
            ));
        }
        writer.stop();
        let dir = std::path::Path::new(&dir);
        let a = std::fs::read(dir.join("radio-1-AAAAAAAAAAAAAAAAAAAAAA.wav")).unwrap();
        let b = std::fs::read(dir.join("radio-1-BBBBBBBBBBBBBBBBBBBBBB.wav")).unwrap();
        assert_eq!(a.len(), 44 + 480 * 2, "speaker A file has only A frames");
        assert_eq!(b.len(), 44 + 480 * 2, "speaker B file has only B frames");
        assert_eq!(i16::from_le_bytes(a[44..46].try_into().unwrap()), 1000);
        assert_eq!(i16::from_le_bytes(b[44..46].try_into().unwrap()), 2000);
        assert!(
            !dir.join("radio-1.wav").exists(),
            "no shared per-radio file"
        );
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
