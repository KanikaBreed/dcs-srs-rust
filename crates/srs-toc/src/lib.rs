//! Desktop session orchestration. Native callbacks remain in srs-device; all
//! codecs, control/network I/O and mixing run here, outside device callbacks.
pub mod held;
mod input;
pub mod observation;
mod recording;
mod tones;
pub use input::{
    AmbientNoise, BackgroundNoise, Controller, INPUT_LEASE, InputEvents, LosState, MasterLevels,
    RadioEffectsSettings, RecordingSettings, ToneSettings, VoxSettings, controls,
};
pub use recording::RecordingFormat;
use srs_audio::{Encoder, MAX_OPUS_BYTES, OUTPUT_SAMPLES};
pub use srs_audio::{
    RECORDING_BITRATE_DEFAULT_KBPS, RECORDING_BITRATE_MAX_KBPS, RECORDING_BITRATE_MIN_KBPS,
};
use srs_client::{
    Event, Session,
    receive::Monitor,
    voice::{VoiceConnection, VoiceError, VoiceEvent},
};
use srs_device::bridge::{
    CAPTURE_MAX_AGE, CapturePermit, CaptureReader, PlaybackWriter, StopSignal,
};
use srs_protocol::voice::ClientId;
use std::{fmt, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, MissedTickBehavior, interval, sleep_until},
};

const WORKER_TICK: Duration = Duration::from_millis(5);
const MIX_PERIOD: Duration = Duration::from_millis(40);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Control(srs_client::Error),
    Voice(VoiceError),
    Device(srs_device::Error),
    Codec(srs_audio::CodecError),
    ControlBacklog,
    InvalidInput,
    InputExpired,
    Interrupted,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control(e) => e.fmt(f),
            Self::Voice(e) => e.fmt(f),
            Self::Device(e) => e.fmt(f),
            Self::Codec(e) => e.fmt(f),
            Self::Interrupted => f.write_str("audio worker interrupted; reconnect explicitly"),
            Self::ControlBacklog => f.write_str("TOC control event backlog exceeded"),
            Self::InvalidInput => f.write_str("invalid TOC input action"),
            Self::InputExpired => {
                f.write_str("TOC input ownership expired; release and press again")
            }
        }
    }
}
impl std::error::Error for Error {}
impl From<srs_device::Error> for Error {
    fn from(e: srs_device::Error) -> Self {
        Self::Device(e)
    }
}
impl From<VoiceError> for Error {
    fn from(e: VoiceError) -> Self {
        Self::Voice(e)
    }
}
impl From<srs_audio::CodecError> for Error {
    fn from(e: srs_audio::CodecError) -> Self {
        Self::Codec(e)
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Phase {
    #[default]
    Connecting,
    Receiving,
    Transmitting,
    Stopped,
}
/// Most recent decoded speaker heard on receive (sticky across ticks until
/// another speaker plays or the authorization revision changes). The
/// 22-byte wire identity joins against the roster in the desktop layer;
/// display is policy-gated there (`SHOW_TRANSMITTER_NAME`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpeakerInfo {
    pub id: [u8; 22],
    pub radio: u8,
    pub frequency_hz: u64,
}
/// Last decoded reception on one radio: Unix-epoch millis of the mix
/// tick plus whether that frame arrived on guard (secondary). Zero
/// millis means never received. Consumed by the DCS outbound state
/// serializer (`srs-dcs`); not a wall-clock guarantee for display.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReceiveMark {
    pub at_ms: u64,
    pub secondary: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub phase: Phase,
    pub sent_frames: u64,
    pub mixed_frames: u64,
    pub last_speaker: Option<SpeakerInfo>,
    /// Last decoded speaker per radio (across ticks, like
    /// `last_speaker`); drives overlay transmitter names.
    pub radio_speakers: [Option<SpeakerInfo>; srs_client::RADIO_COUNT],
    /// Slot currently transmitting (manual or VOX), if any.
    pub transmitting_radio: Option<u8>,
    /// Active recording directory (writer running), if any.
    pub recording_dir: Option<String>,
    /// Recording segments dropped on a full writer queue.
    pub recording_dropped: u64,
    /// Last decoded reception per radio (see `ReceiveMark`).
    pub receiving: [ReceiveMark; srs_client::RADIO_COUNT],
    /// Mix ticks containing decoded voice per radio, including muted input.
    /// Several speakers on one radio in the same tick increment it only once.
    pub received_frames: [u64; srs_client::RADIO_COUNT],
    pub peak_speakers: usize,
    pub clipped_samples: u64,
    pub rejected_packets: u64,
    pub playback_overflows: u64,
}
pub fn status_channel() -> (watch::Sender<Status>, watch::Receiver<Status>) {
    watch::channel(Status::default())
}

/// RMS level in dBFS for VOX detection on the raw captured frame (before
/// microphone gain), clamped to [-96, 0]. Silence is -96.
/// Which radio a voice-detected frame opens transmission on.
/// Upstream `PTTPressed` hot-mic branch (`UDPClientAudioProcessor`
/// at `d01f540c`): with the Lua `intercomHotMic` capability on, no
/// PTT intent held, a non-intercom radio selected, and slot 0
/// actually an intercom radio, voice opens the intercom. Otherwise
/// plain VOX on the selected radio (when VOX is enabled). Our
/// detector is the same RMS gate as VOX (upstream pairs its own
/// airframe voice detection); manual input always wins upstream of
/// this check in the drive loop.
fn vox_target(
    hot_mic: bool,
    vox_enabled: bool,
    selected: usize,
    manual_held: bool,
    slot0_modulation: Option<srs_protocol::voice::Modulation>,
) -> Option<usize> {
    if manual_held {
        return None;
    }
    if hot_mic
        && selected != 0
        && slot0_modulation == Some(srs_protocol::voice::Modulation::INTERCOM)
    {
        return Some(0);
    }
    vox_enabled.then_some(selected)
}

fn frame_dbfs(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return -96.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|s| {
            let v = f64::from(*s) / 32768.0;
            v * v
        })
        .sum();
    if sum == 0.0 {
        return -96.0;
    }
    (20.0 * (sum / samples.len() as f64).sqrt().log10()).clamp(-96.0, 0.0)
}

fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// One receive-AGC step: desired gain is the error to target clamped to
/// [-12, +24] dB, slewed at most +1 dB/frame upward (slow release, avoids
/// pumping noise between words) and -3 dB/frame downward (fast cut on
/// loud bursts). Callers invoke only for audible mixed frames, so silence
/// never winds the gain up.
fn agc_step(current_gain_db: f64, frame_db: f64, target_db: f64) -> f64 {
    let desired = (target_db - frame_db).clamp(-12.0, 24.0);
    current_gain_db + (desired - current_gain_db).clamp(-3.0, 1.0)
}

/// Combined RMS level of a stereo/mono mix buffer in dBFS.
fn mix_dbfs(pcm: &[[i16; OUTPUT_SAMPLES]; 2], stereo: bool) -> f64 {
    let mut sum = 0.0f64;
    let mut count = 0u64;
    for (index, channel) in pcm.iter().enumerate() {
        if stereo || index == 0 {
            for sample in channel {
                let v = f64::from(*sample) / 32768.0;
                sum += v * v;
                count += 1;
            }
        }
    }
    if count == 0 || sum == 0.0 {
        -96.0
    } else {
        (20.0 * (sum / count as f64).sqrt().log10()).clamp(-96.0, 0.0)
    }
}

/// Microphone noise gate (downward expander): tracks a slowly rising noise
/// floor and attenuates frames within 12 dB of it by the configured
/// attenuation. Runs after `NeuralDenoiser` on the denoised level;
/// gains are smoothed per frame to avoid clicks.
#[derive(Debug)]
struct DenoiseGate {
    floor_db: f64,
    gain: f64,
}
impl Default for DenoiseGate {
    fn default() -> Self {
        Self {
            floor_db: -96.0,
            gain: 1.0,
        }
    }
}
impl DenoiseGate {
    fn factor(&mut self, level_db: f64, attenuation_db: i8) -> f64 {
        if level_db < self.floor_db {
            self.floor_db = level_db;
        } else {
            self.floor_db += (level_db - self.floor_db) * 0.02;
        }
        let target = if level_db < self.floor_db + 12.0 {
            db_to_linear(f64::from(attenuation_db))
        } else {
            1.0
        };
        self.gain += (target - self.gain) * 0.5;
        self.gain
    }
}

/// RNNoise-based microphone denoise (upstream uses SpeexDSP; ours
/// is the pure-Rust `nnnoiseless` RNNoise port, BSD-3-Clause),
/// applied in the worker before the level gate above. The model
/// runs at 48 kHz on 480-sample frames with int16-scale float PCM,
/// so 16 kHz capture frames are linearly upsampled ×3 and the
/// denoised result box-decimated back (measured offline: ~11 dB
/// attenuation on settled noise with tonal speech preserved,
/// ~350× realtime). Linear interpolation aliases above 8 kHz —
/// outside the 16 kHz capture band either way. Frames whose
/// length is not a multiple of 160 samples pass through untouched
/// (capture frames are a fixed 640).
struct NeuralDenoiser {
    state: Box<nnnoiseless::DenoiseState<'static>>,
    prev: f32,
}
impl Default for NeuralDenoiser {
    fn default() -> Self {
        Self {
            state: nnnoiseless::DenoiseState::new(),
            prev: 0.0,
        }
    }
}
impl NeuralDenoiser {
    fn process(&mut self, samples: &mut [i16]) {
        if !samples.len().is_multiple_of(160) {
            return;
        }
        let mut up = [0.0f32; 480];
        let mut down = [0.0f32; 480];
        for block in samples.chunks_mut(160) {
            for (slot, sample) in up.chunks_exact_mut(3).zip(block.iter()) {
                let cur = f32::from(*sample);
                slot[0] = self.prev;
                slot[1] = self.prev + (cur - self.prev) / 3.0;
                slot[2] = self.prev + 2.0 * (cur - self.prev) / 3.0;
                self.prev = cur;
            }
            self.state.process_frame(&mut down, &up);
            for (out, triple) in block.iter_mut().zip(down.chunks_exact(3)) {
                let mean = (triple[0] + triple[1] + triple[2]) / 3.0;
                *out = mean.round().clamp(-32768.0, 32767.0) as i16;
            }
        }
    }
}

/// Float-factor scaling with saturation (used by mic gain x gate and RX
/// AGC). Runs on the worker only; never in a device callback.
fn scale_samples_f64(samples: &mut [i16], factor: f64) {
    if (factor - 1.0).abs() < f64::EPSILON {
        return;
    }
    for sample in samples.iter_mut() {
        *sample = (f64::from(*sample) * factor)
            .round()
            .clamp(-32768.0, 32767.0) as i16;
    }
}

/// Linear percent scaling with saturation (100 = unity). Runs on the worker
/// before encoding/enqueueing only; never in a device callback.
fn scale_samples(samples: &mut [i16], percent: u32) {
    if percent == 100 {
        return;
    }
    for sample in samples.iter_mut() {
        *sample = ((i32::from(*sample) * percent as i32) / 100).clamp(-32768, 32767) as i16;
    }
}

fn client_los(state: &input::LosState) -> srs_client::receive::LosState {
    srs_client::receive::LosState {
        own: state.own,
        speakers: state
            .speakers
            .iter()
            .map(|(id, position, loss)| {
                (
                    *id,
                    srs_client::receive::LosEntry {
                        position: *position,
                        los: *loss,
                    },
                )
            })
            .collect(),
    }
}

/// Setting watches consumed by the worker drive loop.
struct DriveWatches {
    monitor: watch::Receiver<Monitor>,
    master: watch::Receiver<input::MasterLevels>,
    vox: watch::Receiver<input::VoxSettings>,
    tones: watch::Receiver<input::ToneSettings>,
    los: watch::Receiver<input::LosState>,
    background: watch::Receiver<input::BackgroundNoise>,
    effects: watch::Receiver<input::RadioEffectsSettings>,
    recording: watch::Receiver<input::RecordingSettings>,
    record_allowed: watch::Receiver<Vec<srs_protocol::voice::ClientId>>,
    ambient: watch::Receiver<input::AmbientNoise>,
    ambient_speakers: watch::Receiver<Vec<(srs_protocol::voice::ClientId, f32)>>,
    hot_mic: watch::Receiver<bool>,
    simultaneous: watch::Receiver<bool>,
    sender_models:
        watch::Receiver<Vec<(srs_protocol::voice::ClientId, Vec<observation::SenderRadio>)>>,
    connection_tone: watch::Receiver<Option<bool>>,
}

struct Worker<'a> {
    voice: Option<VoiceConnection>,
    capture: &'a mut CaptureReader,
    playback: &'a mut PlaybackWriter,
    permit: Option<CapturePermit>,
    /// Monitoring permit held while VOX listens for speech (not transmitting).
    vox_permit: Option<CapturePermit>,
    /// True while the current transmission permit was started by VOX (the
    /// hold timer, not a manual intent, ends it).
    vox_tx: bool,
    /// Slots the current transmission actually sends on (selected
    /// first, then simul members when the toggle is on).
    tx_slots: Vec<usize>,
    /// Local cue-tone edge detection and pending synthesized samples.
    /// Survives `release()` flushes (TX end tones play after release)
    /// but is cleared on authorization-epoch changes.
    tone_engine: tones::ToneEngine,
    /// Recording writer (started/stopped with the settings toggle).
    recording_writer: Option<recording::RecordingWriter>,
    recording_allowed: Vec<srs_protocol::voice::ClientId>,
    status: watch::Sender<Status>,
    stats: Status,
}
impl Worker<'_> {
    fn start_recording(&mut self, settings: &input::RecordingSettings) {
        if self.recording_writer.is_none() {
            self.recording_writer = recording::RecordingWriter::spawn(
                &settings.base_dir,
                settings.mixdown,
                settings.format,
                settings.bitrate_kbps.clamp(
                    srs_audio::RECORDING_BITRATE_MIN_KBPS,
                    srs_audio::RECORDING_BITRATE_MAX_KBPS,
                ),
                settings.per_speaker,
            );
            self.stats.recording_dir = self
                .recording_writer
                .as_ref()
                .map(|writer| writer.dir.clone());
        }
    }
    /// Tap one transmitted frame (post gate/mic-gain, pre-encode) into
    /// the recording writer as own audio on its radio stream. Own
    /// transmissions need no consent check (upstream records the
    /// player stream unconditionally when recording is on).
    fn tap_own_tx(&mut self, samples: &[i16], slot: u8) {
        let speaker = self.voice.as_ref().map(|voice| voice.id());
        if let Some(writer) = &self.recording_writer {
            let Some(speaker) = speaker else { return };
            // Capture arrives at 16 kHz; recordings/mix run at the
            // 48 kHz output rate, so linearly upsample ×3 to keep the
            // per-radio file timeline consistent with received audio.
            let mut converted = Vec::with_capacity(samples.len() * 3);
            for (index, sample) in samples.iter().enumerate() {
                let next = samples.get(index + 1).copied().unwrap_or(*sample);
                for step in 0..3u32 {
                    let frac = step as f32 / 3.0;
                    let value = f32::from(*sample) * (1.0 - frac) + f32::from(next) * frac;
                    converted.push(value.round() as i16);
                }
            }
            match writer.try_send(recording::RecordFrame {
                radio: slot,
                speaker,
                samples: converted,
            }) {
                recording::SendOutcome::Sent => {}
                recording::SendOutcome::Full | recording::SendOutcome::Closed => {
                    self.stats.recording_dropped = self.stats.recording_dropped.saturating_add(1);
                }
            }
        }
    }
    fn stop_recording(&mut self) {
        if let Some(mut writer) = self.recording_writer.take() {
            writer.stop();
        }
        self.stats.recording_dir = None;
    }
    fn release(&mut self) -> Result<(), Error> {
        self.capture.release();
        self.permit = None;
        self.vox_permit = None;
        self.vox_tx = false;
        self.tx_slots.clear();
        if let Some(voice) = &mut self.voice {
            voice.release_ptt();
        }
        self.playback.flush()?;
        self.stats.phase = Phase::Receiving;
        self.stats.transmitting_radio = None;
        self.publish();
        Ok(())
    }
    fn publish(&self) {
        self.status.send_if_modified(|s| {
            if *s == self.stats {
                false
            } else {
                *s = self.stats.clone();
                true
            }
        });
    }
    async fn drive(
        &mut self,
        mut inputs: watch::Receiver<input::Intent>,
        mut departed: mpsc::Receiver<ClientId>,
        watches: DriveWatches,
    ) -> Result<Status, Error> {
        let DriveWatches {
            mut monitor,
            mut master,
            mut vox,
            mut tones,
            mut los,
            mut background,
            mut effects,
            mut recording,
            mut record_allowed,
            mut ambient,
            mut ambient_speakers,
            mut hot_mic,
            mut simultaneous,
            mut sender_models,
            mut connection_tone,
        } = watches;
        let capture_signal = self.capture.stop_signal();
        let playback_signal = self.playback.stop_signal();
        let mut encoder = Encoder::new()?;
        let mut encoded = [0; MAX_OPUS_BYTES];
        let mut pcm = [[0; OUTPUT_SAMPLES]; 2];
        // Ignore input already held when registration completes. Start receive-only.
        let mut generation = inputs.borrow_and_update().generation;
        let mut authorization = self
            .voice
            .as_ref()
            .ok_or(VoiceError::NotReady)?
            .authorization_revision()?;
        let mut ticker = interval(WORKER_TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut mix_at = Instant::now();
        self.release()?;
        let mut levels = *monitor.borrow_and_update();
        let mut selected = inputs.borrow_and_update().selected;
        let voice = self.voice.as_mut().ok_or(VoiceError::NotReady)?;
        voice.set_monitor(levels);
        voice.set_selected(selected);
        let mut master_levels = *master.borrow_and_update();
        let mut vox_settings = *vox.borrow_and_update();
        let mut tone_settings = *tones.borrow_and_update();
        self.tone_engine.set_settings(tone_settings);
        let mut los_current = los.borrow_and_update().clone();
        let mut background_settings = *background.borrow_and_update();
        let mut effects_settings = *effects.borrow_and_update();
        let mut recording_settings = recording.borrow_and_update().clone();
        let mut ambient_settings = *ambient.borrow_and_update();
        let mut ambient_speakers_current = ambient_speakers.borrow_and_update().clone();
        self.recording_allowed = record_allowed.borrow_and_update().clone();
        if recording_settings.enabled {
            self.start_recording(&recording_settings);
        }
        let voice = self.voice.as_mut().ok_or(VoiceError::NotReady)?;
        voice.set_background_noise(background_settings.to_client());
        voice.set_radio_effects(effects_settings.to_client());
        voice.set_recording_enabled(recording_settings.enabled);
        voice.set_ambient_noise(ambient_settings.to_client());
        voice.set_ambient_speakers(ambient_speakers_current.clone());
        voice.set_sender_models(
            sender_models
                .borrow_and_update()
                .clone()
                .into_iter()
                .map(|(speaker, radios)| {
                    (
                        speaker,
                        radios
                            .into_iter()
                            .map(|radio| srs_client::receive::SenderRadio {
                                frequency_hz: radio.frequency_hz,
                                modulation: radio.modulation,
                                model: radio.model,
                            })
                            .collect(),
                    )
                })
                .collect(),
        );
        voice.set_los_state(client_los(&los_current));
        let mut vox_until = Instant::now();
        let mut agc_gain_db = 0.0f64;
        let mut denoise = DenoiseGate::default();
        let mut neural_denoise = NeuralDenoiser::default();
        let mut wall = std::time::SystemTime::now();
        loop {
            let current_wall = std::time::SystemTime::now();
            if !current_wall
                .duration_since(wall)
                .is_ok_and(|gap| gap < INPUT_LEASE)
            {
                return Err(Error::Interrupted);
            }
            wall = current_wall;
            if inputs.has_changed().is_err() {
                return Ok(self.stats.clone());
            }
            capture_signal.check_health(Instant::now().into_std())?;
            playback_signal.check_health(Instant::now().into_std())?;
            let latest = *monitor.borrow_and_update();
            if latest != levels {
                levels = latest;
                self.playback.flush()?;
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_monitor(levels);
            }
            let latest_master = *master.borrow_and_update();
            if latest_master != master_levels {
                master_levels = latest_master;
                // Discard queued audio scaled by the old levels; microphone
                // gain applies from the next captured frame.
                self.playback.flush()?;
            }
            let hot_mic_on = *hot_mic.borrow_and_update();
            let simultaneous_on = *simultaneous.borrow_and_update();
            let latest_vox = *vox.borrow_and_update();
            if latest_vox != vox_settings {
                vox_settings = latest_vox;
                if !vox_settings.enabled && !hot_mic_on {
                    if self.vox_tx {
                        self.release()?;
                    } else if self.permit.is_none() {
                        self.vox_permit = None;
                        self.capture.release();
                    }
                }
            }
            let latest_tones = *tones.borrow_and_update();
            if latest_tones != tone_settings {
                tone_settings = latest_tones;
                self.tone_engine.set_settings(tone_settings);
            }
            if connection_tone.has_changed().unwrap_or(false)
                && let Some(connected) = *connection_tone.borrow_and_update()
            {
                self.tone_engine.connection_tone(connected);
            }
            if los.has_changed().unwrap_or(false) {
                los_current = los.borrow_and_update().clone();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_los_state(client_los(&los_current));
            }
            if background.has_changed().unwrap_or(false) {
                background_settings = *background.borrow_and_update();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_background_noise(background_settings.to_client());
            }
            if effects.has_changed().unwrap_or(false) {
                effects_settings = *effects.borrow_and_update();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_radio_effects(effects_settings.to_client());
            }
            if recording.has_changed().unwrap_or(false) {
                recording_settings = recording.borrow_and_update().clone();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_recording_enabled(recording_settings.enabled);
                if recording_settings.enabled {
                    self.start_recording(&recording_settings);
                } else {
                    self.stop_recording();
                }
                self.publish();
            }
            if record_allowed.has_changed().unwrap_or(false) {
                self.recording_allowed = record_allowed.borrow_and_update().clone();
            }
            if ambient.has_changed().unwrap_or(false) {
                ambient_settings = *ambient.borrow_and_update();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_ambient_noise(ambient_settings.to_client());
            }
            if ambient_speakers.has_changed().unwrap_or(false) {
                ambient_speakers_current = ambient_speakers.borrow_and_update().clone();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_ambient_speakers(ambient_speakers_current.clone());
            }
            if sender_models.has_changed().unwrap_or(false) {
                let models: Vec<_> = sender_models
                    .borrow_and_update()
                    .clone()
                    .into_iter()
                    .map(|(speaker, radios)| {
                        (
                            speaker,
                            radios
                                .into_iter()
                                .map(|radio| srs_client::receive::SenderRadio {
                                    frequency_hz: radio.frequency_hz,
                                    modulation: radio.modulation,
                                    model: radio.model,
                                })
                                .collect(),
                        )
                    })
                    .collect();
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_sender_models(models);
            }
            let revision = self
                .voice
                .as_ref()
                .ok_or(VoiceError::NotReady)?
                .authorization_revision()?;
            if revision != authorization {
                authorization = revision;
                agc_gain_db = 0.0;
                self.stats.last_speaker = None;
                self.release()?;
                self.tone_engine.clear();
                // Renewing a held input cannot restart a policy-revoked transmit.
                let intent = *inputs.borrow_and_update();
                // A press following an acknowledged local edit already names
                // this exact revision. Do not swallow that new intentional press.
                if intent.authorization != Some(revision) {
                    generation = intent.generation;
                }
            }
            let intent = *inputs.borrow_and_update();
            // Keep upstream receive-priority scoring's selected radio
            // current; selection alone never retunes or touches PTT.
            if intent.selected != selected {
                selected = intent.selected;
                self.voice
                    .as_mut()
                    .ok_or(VoiceError::NotReady)?
                    .set_selected(selected);
            }
            let now = Instant::now();
            if intent.generation != generation {
                generation = intent.generation;
                self.release()?;
                if let Some((radio, _)) = intent.held.filter(|(_, until)| *until > now) {
                    let voice = self.voice.as_mut().ok_or(VoiceError::NotReady)?;
                    let slots = voice.transmit_slots(radio, simultaneous_on);
                    if slots.is_empty() {
                        // Receive-only (or simul-only with an
                        // untransmittable selection): no transmission,
                        // no session error. Authorized-but-unusable
                        // selections keep the historical error path.
                        if !voice
                            .radio_tx_flags(radio)
                            .is_some_and(|(_, rx_only)| rx_only)
                        {
                            voice.press_ptt(radio)?;
                        }
                    } else {
                        voice.press_ptt_many(&slots)?;
                        self.tx_slots = slots;
                        self.stats.transmitting_radio =
                            self.tx_slots.first().map(|slot| *slot as u8);
                        self.permit = Some(self.capture.begin(now.into_std())?);
                        encoder.reset()?;
                        self.stats.phase = Phase::Transmitting;
                        self.publish();
                    }
                }
            }
            // Manual transmissions end with their intent lease; VOX
            // transmissions end on their hold timer (below) instead.
            if self.permit.is_some()
                && !self.vox_tx
                && (intent.held.is_none_or(|(_, until)| until <= now)
                    || !self
                        .voice
                        .as_ref()
                        .is_some_and(VoiceConnection::is_transmitting))
            {
                self.release()?;
            }
            if let Some(permit) = &self.permit {
                self.capture.renew(permit, now.into_std())?;
                if let Some(frame) = self.capture.next_frame(permit, now.into_std())? {
                    let level = frame_dbfs(&frame.samples);
                    // VOX hold: loud frames extend the hold; once quiet past
                    // the hold, release without encoding the silent tail.
                    let mut vox_stop = false;
                    if self.vox_tx {
                        if level >= f64::from(vox_settings.threshold_db) {
                            vox_until =
                                now + Duration::from_millis(u64::from(vox_settings.hold_ms));
                        } else if now >= vox_until {
                            vox_stop = true;
                        }
                    }
                    if vox_stop {
                        self.release()?;
                    } else {
                        let mut samples = frame.samples;
                        let gate = if master_levels.denoise_enabled {
                            neural_denoise.process(&mut samples);
                            denoise
                                .factor(frame_dbfs(&samples), master_levels.denoise_attenuation_db)
                        } else {
                            1.0
                        };
                        scale_samples_f64(
                            &mut samples,
                            f64::from(master_levels.mic_percent) / 100.0 * gate,
                        );
                        if self.tx_slots.is_empty() {
                            let tx_slot = self.stats.transmitting_radio.unwrap_or(selected as u8);
                            self.tap_own_tx(&samples, tx_slot);
                        } else {
                            for slot in &self.tx_slots.clone() {
                                self.tap_own_tx(&samples, *slot as u8);
                            }
                        }
                        let n = encoder.encode(&samples, &mut encoded)?;
                        self.capture
                            .validate_frame(&frame, Instant::now().into_std())?;
                        let expires = Instant::from_std(frame.captured_at + CAPTURE_MAX_AGE);
                        let sent = send_current(
                            self.voice.as_mut().ok_or(VoiceError::NotReady)?,
                            &mut inputs,
                            (&capture_signal, &playback_signal),
                            generation,
                            expires,
                            &encoded[..n],
                            self.vox_tx.then_some(vox_until),
                        )
                        .await?;
                        if sent {
                            self.stats.sent_frames += 1;
                        } else {
                            self.release()?;
                        }
                    }
                }
            }
            // VOX monitoring: while not transmitting, listen on a separate
            // permit and start transmission on the selected radio when a
            // frame crosses the threshold. Manual PTT (above) always wins:
            // its generation-change path releases VOX state first.
            // Monitoring failures (e.g. a frame aged out during a scheduling
            // stall) only drop the monitor permit and re-begin next tick;
            // they must never terminate the session.
            if self.permit.is_none() && (vox_settings.enabled || hot_mic_on) {
                if self.vox_permit.is_none() {
                    self.vox_permit = Some(self.capture.begin(now.into_std())?);
                }
                let mut triggered = None;
                if let Some(monitor) = &self.vox_permit {
                    match self.capture.renew(monitor, now.into_std()) {
                        Ok(()) => match self.capture.next_frame(monitor, now.into_std()) {
                            Ok(Some(frame)) => {
                                let level = frame_dbfs(&frame.samples);
                                if level >= f64::from(vox_settings.threshold_db) {
                                    triggered = Some(frame);
                                }
                            }
                            Ok(None) => {}
                            Err(_) => self.vox_permit = None,
                        },
                        Err(_) => self.vox_permit = None,
                    }
                }
                if let Some(frame) = triggered
                    && self
                        .capture
                        .validate_frame(&frame, Instant::now().into_std())
                        .is_ok()
                {
                    // Encode the triggering frame while the monitor permit
                    // is still current, then switch permits.
                    encoder.reset()?;
                    let mut samples = frame.samples;
                    let gate = if master_levels.denoise_enabled {
                        neural_denoise.process(&mut samples);
                        denoise.factor(frame_dbfs(&samples), master_levels.denoise_attenuation_db)
                    } else {
                        1.0
                    };
                    scale_samples_f64(
                        &mut samples,
                        f64::from(master_levels.mic_percent) / 100.0 * gate,
                    );
                    let n = encoder.encode(&samples, &mut encoded)?;
                    let slot0_modulation = self
                        .voice
                        .as_ref()
                        .and_then(|voice| voice.radio_info(0))
                        .map(|(modulation, _)| modulation);
                    let target = vox_target(
                        hot_mic_on,
                        vox_settings.enabled,
                        intent.selected,
                        intent.held.is_some(),
                        slot0_modulation,
                    );
                    // Hot-mic retargeting stays intercom-only
                    // (upstream early return); other triggers use
                    // the simultaneous slot list.
                    let slots: Vec<usize> = match target {
                        Some(0) if hot_mic_on && intent.selected != 0 => vec![0],
                        Some(selected) => self
                            .voice
                            .as_ref()
                            .map(|voice| voice.transmit_slots(selected, simultaneous_on))
                            .unwrap_or_default(),
                        None => Vec::new(),
                    };
                    if !slots.is_empty()
                        && self
                            .voice
                            .as_mut()
                            .ok_or(VoiceError::NotReady)?
                            .press_ptt_many(&slots)
                            .is_ok()
                    {
                        self.vox_permit = None;
                        self.permit = Some(self.capture.begin(now.into_std())?);
                        self.tx_slots = slots;
                        self.stats.transmitting_radio =
                            self.tx_slots.first().map(|slot| *slot as u8);
                        for slot in &self.tx_slots.clone() {
                            self.tap_own_tx(&samples, *slot as u8);
                        }
                        self.vox_tx = true;
                        vox_until = now + Duration::from_millis(u64::from(vox_settings.hold_ms));
                        self.stats.phase = Phase::Transmitting;
                        self.publish();
                        let expires = Instant::from_std(frame.captured_at + CAPTURE_MAX_AGE);
                        let sent = send_current(
                            self.voice.as_mut().ok_or(VoiceError::NotReady)?,
                            &mut inputs,
                            (&capture_signal, &playback_signal),
                            generation,
                            expires,
                            &encoded[..n],
                            Some(vox_until),
                        )
                        .await?;
                        if sent {
                            self.stats.sent_frames += 1;
                        } else {
                            self.release()?;
                        }
                    }
                }
            }
            let now = Instant::now();
            if now >= mix_at {
                if now.duration_since(mix_at) >= MIX_PERIOD {
                    self.playback.flush()?;
                }
                mix_at += MIX_PERIOD;
                if mix_at <= now {
                    mix_at = now + MIX_PERIOD;
                }
                let voice = self.voice.as_mut().ok_or(VoiceError::NotReady)?;
                let stereo = self.playback.channels() == 2;
                let mix = if stereo {
                    voice.poll_stereo(&mut pcm)?
                } else {
                    voice.poll_mix(&mut pcm[0])?
                };
                if voice.authorization_revision()? == authorization {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    for (slot, count) in self.stats.received_frames.iter_mut().enumerate() {
                        if mix.received_radios & (1 << slot) != 0 {
                            *count = count.saturating_add(1);
                            self.stats.receiving[slot] = ReceiveMark {
                                at_ms: now_ms,
                                secondary: mix.last_secondary & (1 << slot) != 0,
                            };
                        }
                    }
                    if let Some(sp) = mix.last_speaker {
                        self.stats.last_speaker = Some(SpeakerInfo {
                            id: *sp.speaker.as_bytes(),
                            radio: sp.radio as u8,
                            frequency_hz: sp.frequency_hz.round().max(0.0) as u64,
                        });
                    }
                    for (slot, speaker) in mix.radio_speakers.iter().enumerate() {
                        if let Some(sp) = speaker {
                            self.stats.radio_speakers[slot] = Some(SpeakerInfo {
                                id: *sp.speaker.as_bytes(),
                                radio: sp.radio as u8,
                                frequency_hz: sp.frequency_hz.round().max(0.0) as u64,
                            });
                        }
                    }
                    // Recording tap: consent-filter segments into the
                    // bounded writer queue (drops counted, never block).
                    if let Some(writer) = &self.recording_writer {
                        for segment in &mix.segments {
                            let frame = if self.recording_allowed.contains(&segment.speaker) {
                                recording::RecordFrame {
                                    radio: segment.radio,
                                    speaker: segment.speaker,
                                    samples: segment.samples.clone(),
                                }
                            } else if recording_settings.disallowed_tone {
                                recording::RecordFrame {
                                    radio: segment.radio,
                                    speaker: segment.speaker,
                                    samples: recording::disallowed_tone(segment.samples.len()),
                                }
                            } else {
                                continue;
                            };
                            match writer.try_send(frame) {
                                recording::SendOutcome::Sent => {}
                                recording::SendOutcome::Full | recording::SendOutcome::Closed => {
                                    self.stats.recording_dropped =
                                        self.stats.recording_dropped.saturating_add(1);
                                }
                            }
                        }
                        // Mixdown tick barrier (no-op in per-radio mode).
                        match writer.try_send_tick() {
                            recording::SendOutcome::Sent => {}
                            recording::SendOutcome::Full | recording::SendOutcome::Closed => {
                                self.stats.recording_dropped =
                                    self.stats.recording_dropped.saturating_add(1);
                            }
                        }
                    }
                }
                if voice.authorization_revision()? == authorization {
                    // Edge-detect RX/TX activity for local cue tones.
                    // Runs on mix ticks only (40 ms), outside callbacks.
                    let tx_now = voice
                        .transmitting_radio()
                        .and_then(|slot| voice.radio_info(slot).map(|(m, e)| (slot, m, e)));
                    self.tone_engine.on_mix_tick(
                        mix.received_radios,
                        mix.received_encrypted,
                        tx_now,
                        &|slot| {
                            voice.radio_info(slot).map(|(m, e)| {
                                let level = levels[slot];
                                (m, e, level.percent() > 0 && !level.muted())
                            })
                        },
                    );
                }
                if voice.authorization_revision()? == authorization && mix.audible_speakers > 0 {
                    if master_levels.rx_agc_enabled {
                        agc_gain_db = agc_step(
                            agc_gain_db,
                            mix_dbfs(&pcm, stereo),
                            f64::from(master_levels.agc_target_db),
                        );
                        let factor = db_to_linear(agc_gain_db);
                        scale_samples_f64(&mut pcm[0], factor);
                        if stereo {
                            scale_samples_f64(&mut pcm[1], factor);
                        }
                    }
                    if stereo {
                        scale_samples(&mut pcm[0], master_levels.left_percent());
                        scale_samples(&mut pcm[1], master_levels.right_percent());
                    } else {
                        scale_samples(&mut pcm[0], master_levels.mono_percent());
                    }
                    // Cue tones mix in after AGC/master scaling at their
                    // fixed local level; they never pump the AGC.
                    let mut tone_chunk = [0i16; OUTPUT_SAMPLES];
                    let tone_count = self.tone_engine.take(&mut tone_chunk);
                    if tone_count > 0 {
                        for (sample, tone) in pcm[0].iter_mut().zip(&tone_chunk[..tone_count]) {
                            *sample = sample.saturating_add(*tone);
                        }
                        if stereo {
                            for (sample, tone) in pcm[1].iter_mut().zip(&tone_chunk[..tone_count]) {
                                *sample = sample.saturating_add(*tone);
                            }
                        }
                    }
                    let output = if stereo {
                        self.playback
                            .enqueue_stereo(&pcm[0], &pcm[1], now.into_std())
                    } else {
                        self.playback.enqueue(&pcm[0], now.into_std())
                    };
                    match output {
                        Ok(()) => {
                            self.stats.mixed_frames += 1;
                        }
                        Err(srs_device::Error::QueueFull) => {
                            self.stats.playback_overflows += 1;
                        }
                        Err(e) => return Err(e.into()),
                    }
                    self.stats.peak_speakers = self.stats.peak_speakers.max(mix.speakers);
                    self.stats.clipped_samples += mix.clipped_samples as u64;
                } else if voice.authorization_revision()? == authorization
                    && self.tone_engine.pending_len() > 0
                {
                    // No audible voice this tick (e.g. a TX end tone, or
                    // an RX end tone after speech stopped): enqueue tones
                    // alone so they still play. Overflow drops the chunk
                    // and counts like any other playback overflow.
                    let mut tone_chunk = [0i16; OUTPUT_SAMPLES];
                    self.tone_engine.take(&mut tone_chunk);
                    let output = if stereo {
                        self.playback
                            .enqueue_stereo(&tone_chunk, &tone_chunk, now.into_std())
                    } else {
                        self.playback.enqueue(&tone_chunk, now.into_std())
                    };
                    match output {
                        Ok(()) => {}
                        Err(srs_device::Error::QueueFull) => {
                            self.stats.playback_overflows += 1;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            self.publish();
            let voice = self.voice.as_mut().ok_or(VoiceError::NotReady)?;
            tokio::select! {
                biased;
                _ = inputs.changed() => (),
                _ = monitor.changed() => (),
                peer = departed.recv() => match peer {
                    Some(peer) => { voice.forget_speaker(peer); self.playback.flush()?; }
                    None => return Err(VoiceError::ControlDisconnected.into()),
                },
                _ = ticker.tick() => (),
                event = voice.next_event() => match event? {
                    VoiceEvent::Voice(packet) => {
                        match voice.buffer_voice(&packet) {
                            Ok(_) => {
                                // Retransmission-node relay, if this
                                // packet qualified: fire-and-forget like
                                // upstream (send failures drop the hop).
                                if let Some(relay) = voice.take_relay() {
                                    voice.send_relay(&relay).await;
                                }
                            }
                            Err(VoiceError::Codec(_)) => self.stats.rejected_packets += 1,
                            Err(e) => return Err(e.into()),
                        }
                    }
                    VoiceEvent::Rejected => self.stats.rejected_packets += 1,
                    VoiceEvent::Keepalive | VoiceEvent::AuthorizationChanged => (),
                },
            }
        }
    }
}
impl Drop for Worker<'_> {
    fn drop(&mut self) {
        self.capture.release();
        self.capture.stop_signal().stop();
        self.playback.stop_signal().stop();
        if let Some(voice) = &mut self.voice {
            voice.close();
        }
        self.stats.phase = Phase::Stopped;
        self.publish();
    }
}

async fn send_current(
    voice: &mut VoiceConnection,
    inputs: &mut watch::Receiver<input::Intent>,
    signals: (&StopSignal, &StopSignal),
    generation: u64,
    frame_expires: Instant,
    encoded: &[u8],
    vox_until: Option<Instant>,
) -> Result<bool, Error> {
    let future = voice.send_frame(encoded);
    tokio::pin!(future);
    let began = std::time::SystemTime::now();
    // Recheck wall age before polling a pending socket send after suspension,
    // including platforms whose monotonic clock does not advance during sleep.
    let guarded = std::future::poll_fn(|cx| {
        if !began.elapsed().is_ok_and(|age| age < CAPTURE_MAX_AGE) {
            return std::task::Poll::Ready(Err(VoiceError::SendTimeout));
        }
        std::future::Future::poll(future.as_mut(), cx)
    });
    tokio::pin!(guarded);
    let mut health = interval(WORKER_TICK);
    health.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        signals.0.check_health(Instant::now().into_std())?;
        signals.1.check_health(Instant::now().into_std())?;
        if inputs.has_changed().is_err() {
            return Ok(false);
        }
        let intent = *inputs.borrow_and_update();
        // Manual sends ride the intent lease; VOX sends (no held intent)
        // ride their hold deadline instead. Either must be in the future.
        let until = intent
            .held
            .filter(|(_, until)| *until > Instant::now())
            .map(|(_, until)| until)
            .or(vox_until)
            .filter(|until| *until > Instant::now());
        let Some(until) = until else {
            return Ok(false);
        };
        if intent.generation != generation || Instant::now() >= frame_expires {
            return Ok(false);
        }
        tokio::select! {
            biased;
            _ = inputs.changed() => (),
            _ = sleep_until(until.min(frame_expires)) => return Ok(false),
            _ = health.tick() => (),
            sent = &mut guarded => match sent {
                Ok(_) => return Ok(true),
                Err(VoiceError::NotTransmitting | VoiceError::SendTimeout) => return Ok(false),
                Err(e) => return Err(e.into()),
            },
        }
    }
}
#[allow(clippy::too_many_arguments)]
async fn pump(
    mut session: Session,
    departed: mpsc::Sender<ClientId>,
    mut updates: srs_client::commands::RadioUpdates,
    radios: Option<watch::Sender<[srs_client::Radio; srs_client::RADIO_COUNT]>>,
    details: Option<watch::Sender<observation::SessionDetails>>,
    mut names: watch::Receiver<Option<String>>,
    mut own_ambient: watch::Receiver<Option<srs_client::AmbientState>>,
    mut transponder: watch::Receiver<Option<srs_client::TransponderState>>,
    mut intercom_channel: watch::Receiver<Option<u32>>,
) -> Result<(), Error> {
    loop {
        if names.has_changed().unwrap_or(false)
            && let Some(name) = names.borrow_and_update().clone()
        {
            // Invalid names are ignored; valid ones ride the next
            // periodic client refresh (60 s) or radio update.
            let _ = session.set_callsign(&name);
        }
        if transponder.has_changed().unwrap_or(false) {
            // Invalid values keep the previous transponder; valid
            // ones ride the next periodic client refresh or radio
            // update. `None` (stale cockpit link) resets to disabled.
            let value = *transponder.borrow_and_update();
            let _ = session.set_transponder(value);
        }
        if own_ambient.has_changed().unwrap_or(false) {
            // Invalid values keep the previous ambient; valid ones
            // ride the next periodic client refresh or radio update.
            // `None` (stale cockpit link) resets to silent.
            let value = own_ambient.borrow_and_update().clone();
            let _ = session.set_ambient(value);
        }
        if intercom_channel.has_changed().unwrap_or(false)
            && let Some(channel) = *intercom_channel.borrow_and_update()
        {
            // Invalid channels (0/overflow) keep the previous unit
            // id; valid ones ride the next periodic client refresh
            // or radio update. `None` (no request yet / cleared)
            // leaves the identity unchanged.
            let _ = session.set_intercom_channel(channel);
        }
        let event = session
            .next_event_with_updates(&mut updates)
            .await
            .map_err(Error::Control)?;
        if let Some(radios) = &radios {
            radios.send_if_modified(|current| {
                if current == session.radios() {
                    false
                } else {
                    *current = session.radios().clone();
                    true
                }
            });
        }
        if let Some(details) = &details {
            details.send_if_modified(|old| {
                let new = observation::SessionDetails::read(&session);
                if *old == new {
                    false
                } else {
                    *old = new;
                    true
                }
            });
        }
        if event == Event::EamDisabled {
            return Err(Error::Control(srs_client::Error::EamDisabled));
        }
        if let Event::ClientDisconnected(peer) = event {
            departed.try_send(peer).map_err(|_| Error::ControlBacklog)?;
        }
    }
}
/// Owns the authenticated, tuned control session until exit. No detached tasks.
/// Input-owner drop exits; all errors and cancellation stop both bridges and PTT.
/// Native stream owners must outlive this future. Reconnect needs new bridges,
/// a new session and a fresh input action. Never reuse a previously held input.
pub async fn run(
    session: Session,
    capture: &mut CaptureReader,
    playback: &mut PlaybackWriter,
    inputs: InputEvents,
    status: watch::Sender<Status>,
) -> Result<Status, Error> {
    run_observed(session, capture, playback, inputs, status, None).await
}
/// As `run`, with a bounded latest-value view of authoritative radio state.
/// Includes server-policy changes, not only locally acknowledged edits.
pub async fn run_observed(
    session: Session,
    capture: &mut CaptureReader,
    playback: &mut PlaybackWriter,
    inputs: InputEvents,
    status: watch::Sender<Status>,
    radios: Option<watch::Sender<[srs_client::Radio; srs_client::RADIO_COUNT]>>,
) -> Result<Status, Error> {
    run_with_views(session, capture, playback, inputs, status, radios, None).await
}
/// Adds a bounded, sanitized client/server-policy view for desktop menus.
pub async fn run_with_views(
    session: Session,
    capture: &mut CaptureReader,
    playback: &mut PlaybackWriter,
    inputs: InputEvents,
    status: watch::Sender<Status>,
    radios: Option<watch::Sender<[srs_client::Radio; srs_client::RADIO_COUNT]>>,
    details: Option<watch::Sender<observation::SessionDetails>>,
) -> Result<Status, Error> {
    if let Some(details) = &details {
        details.send_replace(observation::SessionDetails::read(&session));
    }
    if let Some(radios) = &radios {
        radios.send_replace(session.radios().clone());
    }
    let mut worker = Worker {
        voice: None,
        capture,
        playback,
        permit: None,
        vox_permit: None,
        vox_tx: false,
        tx_slots: Vec::new(),
        tone_engine: tones::ToneEngine::new(input::ToneSettings::default()),
        recording_writer: None,
        recording_allowed: Vec::new(),
        status,
        stats: Status::default(),
    };
    worker.capture.release();
    worker.playback.flush()?;
    worker.voice = Some(session.open_voice().await?);
    let (sender, receiver) = mpsc::channel(32);
    let InputEvents(
        intent_rx,
        updates,
        monitor,
        master,
        vox,
        tones,
        los,
        background,
        effects,
        recording,
        record_allowed,
        dcs_name,
        ambient,
        ambient_speakers,
        hot_mic,
        own_ambient,
        simultaneous,
        sender_models,
        transponder,
        intercom_channel,
        connection_tone,
    ) = inputs;
    tokio::select! {
        biased;
        result = pump(session, sender, updates, radios, details, dcs_name, own_ambient, transponder, intercom_channel) => { result?; Err(VoiceError::ControlDisconnected.into()) },
        result = worker.drive(intent_rx, receiver, DriveWatches { monitor, master, vox, tones, los, background, effects, recording, record_allowed, ambient, ambient_speakers, hot_mic, simultaneous, sender_models, connection_tone }) => result,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DenoiseGate, NeuralDenoiser, agc_step, frame_dbfs, scale_samples, scale_samples_f64,
        vox_target,
    };
    use srs_protocol::voice::Modulation;

    #[test]
    fn vox_target_prefers_hot_mic_intercom() {
        // Hot mic + other radio selected + real intercom in slot 0.
        assert_eq!(
            vox_target(true, false, 3, false, Some(Modulation::INTERCOM)),
            Some(0)
        );
        assert_eq!(
            vox_target(true, true, 3, false, Some(Modulation::INTERCOM)),
            Some(0),
            "hot mic wins over plain VOX target"
        );
        // Plain VOX unchanged without hot mic.
        assert_eq!(
            vox_target(false, true, 3, false, Some(Modulation::INTERCOM)),
            Some(3)
        );
        assert_eq!(vox_target(false, false, 3, false, None), None);
        // Intercom already selected: no hot-mic retarget.
        assert_eq!(
            vox_target(true, true, 0, false, Some(Modulation::INTERCOM)),
            Some(0)
        );
        assert_eq!(
            vox_target(true, false, 0, false, Some(Modulation::INTERCOM)),
            None,
            "selected intercom with VOX off does not self-trigger"
        );
        // Slot 0 not an intercom radio (or unknown policy): no retarget.
        assert_eq!(
            vox_target(true, true, 3, false, Some(Modulation::AM)),
            Some(3)
        );
        assert_eq!(vox_target(true, false, 3, false, None), None);
        // Manual PTT intent always suppresses voice triggering.
        assert_eq!(
            vox_target(true, true, 3, true, Some(Modulation::INTERCOM)),
            None
        );
    }

    #[test]
    fn frame_levels_measure_dbfs() {
        assert_eq!(frame_dbfs(&[]), -96.0);
        assert_eq!(frame_dbfs(&[0; 640]), -96.0);
        let full = [i16::MAX; 640];
        assert!(frame_dbfs(&full) > -0.1, "{}", frame_dbfs(&full));
        let half = [16384; 640];
        assert!(
            (frame_dbfs(&half) + 6.03).abs() < 0.1,
            "{}",
            frame_dbfs(&half)
        );
        let quiet = [100; 640];
        assert!(
            (frame_dbfs(&quiet) + 50.3).abs() < 0.2,
            "{}",
            frame_dbfs(&quiet)
        );
    }

    #[test]
    fn scaling_is_linear_and_saturates() {
        let mut samples = [0, 1000, -1000, 20_000, -20_000, i16::MIN, i16::MAX];
        scale_samples(&mut samples, 100);
        assert_eq!(
            samples,
            [0, 1000, -1000, 20_000, -20_000, i16::MIN, i16::MAX]
        );
        scale_samples(&mut samples, 200);
        assert_eq!(samples, [0, 2000, -2000, 32767, -32768, -32768, 32767]);
        scale_samples(&mut samples, 0);
        assert!(samples.iter().all(|&s| s == 0));
        let mut halves = [1001, -1001];
        scale_samples(&mut halves, 50);
        assert_eq!(halves, [500, -500]);
    }
    #[test]
    fn agc_slews_up_slowly_down_fast_and_clamps() {
        // Quiet frame vs -7 target: boost rises at most +1 dB/frame.
        assert_eq!(agc_step(0.0, -40.0, -7.0), 1.0);
        assert_eq!(agc_step(10.0, -40.0, -7.0), 11.0);
        // Loud frame: cut falls at most -3 dB/frame toward the desired gain.
        assert_eq!(agc_step(0.0, 0.0, -7.0), -3.0);
        assert_eq!(agc_step(-11.0, 0.0, -7.0), -10.0);
        // Desired gain itself clamps at -12 dB for very hot frames.
        assert_eq!(agc_step(-11.0, 0.0, -24.0), -12.0);
        // At target: no change. Boost ceiling is +24 dB.
        assert_eq!(agc_step(5.0, -12.0, -7.0), 5.0);
        assert_eq!(agc_step(23.5, -96.0, -7.0), 24.0);
    }
    #[test]
    fn denoise_gate_attenuates_settled_noise_and_recovers_for_speech() {
        let mut gate = DenoiseGate::default();
        // Constant -60 dBFS room tone: floor tracks up, gate closes to ~-30 dB.
        let mut factor = 1.0;
        for _ in 0..300 {
            factor = gate.factor(-60.0, -30);
        }
        assert!(factor < 0.05, "settled quiet gate factor {factor}");
        // A loud burst reopens the gate quickly (0.5 smoothing per frame).
        factor = gate.factor(-13.0, -30);
        assert!(factor > 0.4, "first loud frame factor {factor}");
        factor = gate.factor(-13.0, -30);
        assert!(factor > 0.7, "second loud frame factor {factor}");
        // Sub-floor drop tracks instantly downward.
        let mut gate = DenoiseGate::default();
        for _ in 0..300 {
            gate.factor(-30.0, -30);
        }
        let dropped = gate.factor(-90.0, -30);
        assert!(dropped < 0.1, "sub-floor frame factor {dropped}");
    }
    #[test]
    fn neural_denoise_attenuates_settled_noise_and_preserves_tone() {
        // Deterministic 2 s @16k signal: tonal voiced bursts with a
        // syllabic envelope over white noise, noise-only gaps after.
        let mut state: u32 = 0x2545_F491;
        let mut noise = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 16) as i16).wrapping_div(8)
        };
        let clean: Vec<i16> = (0..32_000)
            .map(|i| {
                let t = i as f64 / 16_000.0;
                let syllable = (0.25
                    + 0.75 * (1.0 + (2.0 * std::f64::consts::PI * 2.0 * t).sin()) / 2.0)
                    as f32;
                if (t % 1.0) < 0.6 {
                    let v = (2.0 * std::f64::consts::PI * 300.0 * t).sin()
                        + 0.5 * (2.0 * std::f64::consts::PI * 600.0 * t).sin()
                        + 0.25 * (2.0 * std::f64::consts::PI * 1200.0 * t).sin();
                    (v * 7000.0 * f64::from(syllable)) as i16
                } else {
                    0
                }
            })
            .collect();
        let noisy: Vec<i16> = clean.iter().map(|c| c.wrapping_add(noise())).collect();
        let mut denoiser = NeuralDenoiser::default();
        let mut out: Vec<i16> = Vec::with_capacity(noisy.len());
        for frame in noisy.chunks(640) {
            let mut block: [i16; 640] = frame.try_into().unwrap();
            denoiser.process(&mut block);
            out.extend_from_slice(&block);
        }
        let rms = |v: &[i16]| {
            (v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
        };
        // Settled noise-only tail (last 0.4 s): attenuation vs input.
        fn tail(v: &[i16]) -> &[i16] {
            &v[v.len() - 6400..]
        }
        let attenuation_db = 20.0 * (rms(tail(&noisy)) / rms(tail(&out))).log10();
        assert!(
            attenuation_db >= 6.0,
            "settled noise attenuation {attenuation_db:.1} dB"
        );
        // Voiced segment (first 0.5 s): lag-aligned SNR improves.
        let err = |a: &[i16], b: &[i16]| -> Vec<i16> {
            a.iter().zip(b).map(|(x, y)| x.wrapping_sub(*y)).collect()
        };
        let mut best_snr = f64::MIN;
        for lag in -64i64..=64 {
            let shifted: Vec<i16> = (0..8000)
                .map(|i| {
                    let idx = i as i64 + lag;
                    if idx >= 0 && (idx as usize) < out.len() {
                        out[idx as usize]
                    } else {
                        0
                    }
                })
                .collect();
            let snr = 20.0 * (rms(&clean[..8000]) / rms(&err(&clean[..8000], &shifted))).log10();
            best_snr = best_snr.max(snr);
        }
        let noisy_snr =
            20.0 * (rms(&clean[..8000]) / rms(&err(&clean[..8000], &noisy[..8000]))).log10();
        assert!(
            best_snr >= noisy_snr + 3.0,
            "voiced SNR denoised {best_snr:.1} dB vs noisy {noisy_snr:.1} dB"
        );
    }
    #[test]
    fn float_scaling_saturates_and_is_identity_at_unity() {
        let mut samples = [10_000, -10_000, 100];
        scale_samples_f64(&mut samples, 1.0);
        assert_eq!(samples, [10_000, -10_000, 100]);
        scale_samples_f64(&mut samples, 4.0);
        assert_eq!(samples, [32767, -32768, 400]);
        scale_samples_f64(&mut samples, 0.0316);
        assert!(samples[2] < 20, "{}", samples[2]);
    }
}
