//! One input owner, a latest-value channel, and non-revivable 250 ms leases.
use crate::Error;
use srs_client::receive::{DEFAULT_MONITOR, Monitor};
use std::time::Duration;
use tokio::{sync::watch, time::Instant};

pub const INPUT_LEASE: Duration = Duration::from_millis(250);

/// Master microphone/output gains, stereo balance and DSP for one session.
/// Percents are linear (100 = unity, 200 = +6 dB); balance is -100 (full
/// left) .. 0 (center) .. 100 (full right). Applied by the session worker
/// to captured PCM before encoding and to mixed PCM before the device
/// writer; never in a device callback. DSP (both off by default, opt-in):
/// microphone noise gate and receive automatic gain control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MasterLevels {
    pub mic_percent: u16,
    pub output_percent: u16,
    pub balance: i16,
    /// Receive AGC: normalize the mixed output toward `agc_target_db`.
    pub rx_agc_enabled: bool,
    /// AGC target RMS level in dBFS (-24..=-3; -7 ≈ upstream's 14000 target).
    pub agc_target_db: i8,
    /// Microphone noise gate (downward expander) before encoding.
    pub denoise_enabled: bool,
    /// Gate attenuation for below-floor frames in dB (-60..=0; upstream
    /// DenoiseAttenuation default is -30).
    pub denoise_attenuation_db: i8,
}
impl Default for MasterLevels {
    fn default() -> Self {
        Self {
            mic_percent: 100,
            output_percent: 100,
            balance: 0,
            rx_agc_enabled: false,
            agc_target_db: -7,
            denoise_enabled: false,
            denoise_attenuation_db: -30,
        }
    }
}
impl MasterLevels {
    pub const MAX_GAIN_PERCENT: u16 = 200;
    pub fn new(
        mic_percent: u16,
        output_percent: u16,
        balance: i16,
        rx_agc_enabled: bool,
        agc_target_db: i8,
        denoise_enabled: bool,
        denoise_attenuation_db: i8,
    ) -> Option<Self> {
        (mic_percent <= Self::MAX_GAIN_PERCENT
            && output_percent <= Self::MAX_GAIN_PERCENT
            && (-100..=100).contains(&balance)
            && (-24..=-3).contains(&agc_target_db)
            && (-60..=0).contains(&denoise_attenuation_db))
        .then_some(Self {
            mic_percent,
            output_percent,
            balance,
            rx_agc_enabled,
            agc_target_db,
            denoise_enabled,
            denoise_attenuation_db,
        })
    }
    /// Effective left-channel percent after the master balance taper.
    pub fn left_percent(&self) -> u32 {
        let taper = if self.balance > 0 {
            (100 - self.balance) as u32
        } else {
            100
        };
        u32::from(self.output_percent) * taper / 100
    }
    /// Effective right-channel percent after the master balance taper.
    pub fn right_percent(&self) -> u32 {
        let taper = if self.balance < 0 {
            (100 + self.balance) as u32
        } else {
            100
        };
        u32::from(self.output_percent) * taper / 100
    }
    /// Mono devices have no balance axis; only the master output gain applies.
    pub fn mono_percent(&self) -> u32 {
        u32::from(self.output_percent)
    }
}
#[derive(Clone, Copy)]
pub(crate) struct Intent {
    pub generation: u64,
    pub authorization: Option<u64>,
    pub held: Option<(usize, Instant)>,
    /// Currently selected radio slot (1..=10 in the 11-slot array where 0 is
    /// the always-disabled spectator slot), as last published by the UI.
    /// VOX transmits on this radio; manual PTT uses `held`.
    pub selected: usize,
}

/// Local voice-activated transmit settings, applied by the session worker.
/// Disabled by default; thresholds are validated on construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoxSettings {
    pub enabled: bool,
    /// RMS level in dBFS at/above which speech is detected (-60..=-10).
    pub threshold_db: i8,
    /// How long transmission continues after the last loud frame (ms).
    pub hold_ms: u16,
}
impl Default for VoxSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: -45,
            hold_ms: 300,
        }
    }
}
impl VoxSettings {
    pub const MAX_HOLD_MS: u16 = 3000;
    pub fn new(enabled: bool, threshold_db: i8, hold_ms: u16) -> Option<Self> {
        ((-60..=-10).contains(&threshold_db) && hold_ms <= Self::MAX_HOLD_MS).then_some(Self {
            enabled,
            threshold_db,
            hold_ms,
        })
    }
}
/// Local radio cue-tone settings (TX/RX start/end boops, KY58-style
/// encryption tones, MIDS tones), mirroring upstream's per-effect
/// profile toggles. Tones are synthesized locally; nothing is sent on
/// the wire. All off by default here (upstream defaults them on), so
/// upgrading never surprises existing users with new sounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneSettings {
    pub rx_start: bool,
    pub rx_end: bool,
    pub tx_start: bool,
    pub tx_end: bool,
    pub encryption: bool,
    pub mids: bool,
    /// Continuous 150 Hz hum mixed under FM/SINCGARS reception
    /// (upstream NATO tone role).
    pub nato: bool,
    /// Periodic short clicks mixed under HAVEQUICK reception
    /// (upstream HAVEQUICK tone role).
    pub havequick: bool,
    /// NATO hum gain multiplier (1.0 = measured upstream level).
    pub nato_volume: f32,
    /// HAVEQUICK click gain multiplier (1.0 = measured level).
    pub havequick_volume: f32,
    /// Connection/disconnection cue sounds (upstream
    /// `PlayConnectionSounds` role). Not part of the persisted
    /// tone-bits byte; carried by the profile bool separately.
    pub connection_sounds: bool,
}
impl Default for ToneSettings {
    fn default() -> Self {
        Self {
            rx_start: false,
            rx_end: false,
            tx_start: false,
            tx_end: false,
            encryption: false,
            mids: false,
            nato: false,
            havequick: false,
            nato_volume: 1.0,
            havequick_volume: 1.0,
            connection_sounds: false,
        }
    }
}
impl ToneSettings {
    /// Bit layout for profile persistence:
    /// 1=rx_start, 2=rx_end, 4=tx_start, 8=tx_end, 16=encryption,
    /// 32=mids, 64=nato, 128=havequick.
    pub const MAX_BITS: u8 = 255;
    pub fn from_bits(bits: u8) -> Self {
        Self {
            rx_start: bits & 1 != 0,
            rx_end: bits & 2 != 0,
            tx_start: bits & 4 != 0,
            tx_end: bits & 8 != 0,
            encryption: bits & 16 != 0,
            mids: bits & 32 != 0,
            nato: bits & 64 != 0,
            havequick: bits & 128 != 0,
            nato_volume: 1.0,
            havequick_volume: 1.0,
            connection_sounds: false,
        }
    }
    pub fn bits(self) -> u8 {
        u8::from(self.rx_start)
            | (u8::from(self.rx_end) << 1)
            | (u8::from(self.tx_start) << 2)
            | (u8::from(self.tx_end) << 3)
            | (u8::from(self.encryption) << 4)
            | (u8::from(self.mids) << 5)
            | (u8::from(self.nato) << 6)
            | (u8::from(self.havequick) << 7)
    }
}
/// Latest line-of-sight snapshot for routing/mix scaling: own valid
/// position plus per-speaker `(id, position, loss)` entries. Published
/// by the desktop DCS LOS task; empty means feature data unavailable
/// (routing then behaves as before unless server settings enable
/// LOS/distance, in which case unknown speakers are excluded like
/// upstream).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LosState {
    pub own: Option<[f64; 3]>,
    pub speakers: Vec<(srs_protocol::voice::ClientId, Option<[f64; 3]>, f32)>,
}
/// Synthesized background-noise settings mixed under reception
/// (upstream `RadioBackgroundNoiseEffect` role). Disabled by default
/// here (upstream defaults it on); offsets clamp to [-40, 20] dB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackgroundNoise {
    pub enabled: bool,
    pub gain_db: i8,
    pub hf_gain_db: i8,
}
impl BackgroundNoise {
    pub const MIN_DB: i8 = -40;
    pub const MAX_DB: i8 = 20;
    pub fn new(enabled: bool, gain_db: i8, hf_gain_db: i8) -> Option<Self> {
        ((Self::MIN_DB..=Self::MAX_DB).contains(&gain_db)
            && (Self::MIN_DB..=Self::MAX_DB).contains(&hf_gain_db))
        .then_some(Self {
            enabled,
            gain_db,
            hf_gain_db,
        })
    }
    fn clamped(self) -> Self {
        Self {
            gain_db: self.gain_db.clamp(Self::MIN_DB, Self::MAX_DB),
            hf_gain_db: self.hf_gain_db.clamp(Self::MIN_DB, Self::MAX_DB),
            ..self
        }
    }
    pub(crate) fn to_client(self) -> srs_client::receive::BackgroundNoise {
        let clamped = self.clamped();
        srs_client::receive::BackgroundNoise {
            enabled: clamped.enabled,
            gain_db: clamped.gain_db,
            hf_gain_db: clamped.hf_gain_db,
        }
    }
}
/// Per-model radio effects settings: wet/dry amount (0 = bypass;
/// upstream `RadioEffectsRatio` equivalent, default 0 here vs 1.0
/// upstream so upgrades keep their current sound) and whether
/// encrypted receptions use the CVSD chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioEffectsSettings {
    pub amount: u8,
    pub encryption: bool,
}
impl Default for RadioEffectsSettings {
    fn default() -> Self {
        Self {
            amount: 0,
            encryption: true,
        }
    }
}
impl RadioEffectsSettings {
    pub fn new(amount: u8, encryption: bool) -> Option<Self> {
        (amount <= 100).then_some(Self { amount, encryption })
    }
    pub(crate) fn to_client(self) -> srs_client::receive::RadioEffects {
        srs_client::receive::RadioEffects {
            amount: self.amount,
            encryption: self.encryption,
        }
    }
}
/// Local received-audio recording settings. Off by default; the
/// writer starts/stops with the toggle (applied at worker level).
/// `base_dir` is created by the desktop session (recordings folder).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingSettings {
    pub enabled: bool,
    pub disallowed_tone: bool,
    /// Single-file mixdown instead of per-radio files.
    pub mixdown: bool,
    /// Container format for written files (WAV default, or Ogg/Opus).
    pub format: crate::recording::RecordingFormat,
    /// Opus bitrate in kbit/s (16..=256, default 64); the worker
    /// clamps before spawning the writer. Ignored for WAV.
    pub bitrate_kbps: u16,
    /// Separate output file per speaker on each radio
    /// (`radio-<n>-<speaker>.<ext>`). Ignored in mixdown mode.
    pub per_speaker: bool,
    pub base_dir: String,
}
impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            disallowed_tone: false,
            mixdown: false,
            format: crate::recording::RecordingFormat::Wav,
            bitrate_kbps: srs_audio::RECORDING_BITRATE_DEFAULT_KBPS,
            per_speaker: false,
            base_dir: String::new(),
        }
    }
}
/// Synthesized cockpit ambient-noise settings mixed under reception
/// at each sender's reported ambient volume.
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
impl AmbientNoise {
    pub fn new(enabled: bool, intercom_enabled: bool, volume: u8) -> Option<Self> {
        (volume <= 100).then_some(Self {
            enabled,
            intercom_enabled,
            volume,
        })
    }
    pub(crate) fn to_client(self) -> srs_client::receive::AmbientNoise {
        srs_client::receive::AmbientNoise {
            enabled: self.enabled,
            intercom_enabled: self.intercom_enabled,
            volume: self.volume,
        }
    }
}
/// Not cloneable: dropping the sole owner shuts down its session.
pub struct Controller {
    sender: watch::Sender<Intent>,
    radios: srs_client::commands::RadioControl,
    configuring: bool,
    monitor: watch::Sender<Monitor>,
    master: watch::Sender<MasterLevels>,
    vox: watch::Sender<VoxSettings>,
    tones: watch::Sender<ToneSettings>,
    los: watch::Sender<LosState>,
    background: watch::Sender<BackgroundNoise>,
    effects: watch::Sender<RadioEffectsSettings>,
    recording: watch::Sender<RecordingSettings>,
    record_allowed: watch::Sender<Vec<srs_protocol::voice::ClientId>>,
    dcs_name: watch::Sender<Option<String>>,
    ambient: watch::Sender<AmbientNoise>,
    ambient_speakers: watch::Sender<Vec<(srs_protocol::voice::ClientId, f32)>>,
    hot_mic: watch::Sender<bool>,
    own_ambient: watch::Sender<Option<srs_client::AmbientState>>,
    simultaneous: watch::Sender<bool>,
    sender_models: watch::Sender<
        Vec<(
            srs_protocol::voice::ClientId,
            Vec<crate::observation::SenderRadio>,
        )>,
    >,
    transponder: watch::Sender<Option<srs_client::TransponderState>>,
    intercom_channel: watch::Sender<Option<u32>>,
    connection_tone: watch::Sender<Option<bool>>,
}
pub struct InputEvents(
    pub(crate) watch::Receiver<Intent>,
    pub(crate) srs_client::commands::RadioUpdates,
    pub(crate) watch::Receiver<Monitor>,
    pub(crate) watch::Receiver<MasterLevels>,
    pub(crate) watch::Receiver<VoxSettings>,
    pub(crate) watch::Receiver<ToneSettings>,
    pub(crate) watch::Receiver<LosState>,
    pub(crate) watch::Receiver<BackgroundNoise>,
    pub(crate) watch::Receiver<RadioEffectsSettings>,
    pub(crate) watch::Receiver<RecordingSettings>,
    pub(crate) watch::Receiver<Vec<srs_protocol::voice::ClientId>>,
    pub(crate) watch::Receiver<Option<String>>,
    pub(crate) watch::Receiver<AmbientNoise>,
    pub(crate) watch::Receiver<Vec<(srs_protocol::voice::ClientId, f32)>>,
    pub(crate) watch::Receiver<bool>,
    pub(crate) watch::Receiver<Option<srs_client::AmbientState>>,
    pub(crate) watch::Receiver<bool>,
    pub(crate)  watch::Receiver<
        Vec<(
            srs_protocol::voice::ClientId,
            Vec<crate::observation::SenderRadio>,
        )>,
    >,
    pub(crate) watch::Receiver<Option<srs_client::TransponderState>>,
    pub(crate) watch::Receiver<Option<u32>>,
    pub(crate) watch::Receiver<Option<bool>>,
);
pub fn controls() -> (Controller, InputEvents) {
    let (sender, receiver) = watch::channel(Intent {
        generation: 0,
        authorization: None,
        held: None,
        selected: 1,
    });
    let (monitor, levels) = watch::channel(DEFAULT_MONITOR);
    let (master, master_levels) = watch::channel(MasterLevels::default());
    let (vox, vox_settings) = watch::channel(VoxSettings::default());
    let (tones, tone_settings) = watch::channel(ToneSettings::default());
    let (los, los_state) = watch::channel(LosState::default());
    let (background, background_settings) = watch::channel(BackgroundNoise::default());
    let (effects, effects_settings) = watch::channel(RadioEffectsSettings::default());
    let (recording, recording_settings) = watch::channel(RecordingSettings::default());
    let (record_allowed, record_allowed_set) = watch::channel(Vec::new());
    let (dcs_name, dcs_name_rx) = watch::channel(None);
    let (ambient, ambient_settings) = watch::channel(AmbientNoise::default());
    let (ambient_speakers, ambient_speakers_rx) = watch::channel(Vec::new());
    let (hot_mic, hot_mic_rx) = watch::channel(false);
    let (own_ambient, own_ambient_rx) = watch::channel(None);
    let (simultaneous, simultaneous_rx) = watch::channel(false);
    let (sender_models, sender_models_rx) = watch::channel(Vec::new());
    let (transponder, transponder_rx) = watch::channel(None);
    let (intercom_channel, intercom_channel_rx) = watch::channel(None);
    let (connection_tone, connection_tone_rx) = watch::channel(None);
    let (radios, updates) = srs_client::commands::radio_controls();
    (
        Controller {
            sender,
            radios,
            configuring: false,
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
        },
        InputEvents(
            receiver,
            updates,
            levels,
            master_levels,
            vox_settings,
            tone_settings,
            los_state,
            background_settings,
            effects_settings,
            recording_settings,
            record_allowed_set,
            dcs_name_rx,
            ambient_settings,
            ambient_speakers_rx,
            hot_mic_rx,
            own_ambient_rx,
            simultaneous_rx,
            sender_models_rx,
            transponder_rx,
            intercom_channel_rx,
            connection_tone_rx,
        ),
    )
}
impl Controller {
    /// Latest receive-only levels; does not retune or grant/revoke transmit.
    /// The worker flushes downstream audio before mixing with the new levels.
    pub fn set_monitor(&mut self, monitor: Monitor) {
        self.monitor.send_replace(monitor);
    }

    /// Latest local master levels (microphone gain, output gain, balance).
    /// Receive-only: never retunes radios or grants/revokes transmit. The
    /// worker flushes queued playback when output-affecting levels change;
    /// microphone gain applies from the next captured frame.
    pub fn set_master_levels(&mut self, levels: MasterLevels) {
        self.master.send_replace(levels);
    }

    /// Latest local VOX settings. Disabling VOX while it holds a
    /// transmission releases it immediately in the worker (see drive).
    pub fn set_vox(&mut self, settings: VoxSettings) {
        self.vox.send_replace(settings);
    }

    /// Latest DCS hot-mic intercom capability (Lua
    /// `capabilities.intercomHotMic`, forced false whenever the
    /// cockpit link is stale). When on, voice-detected frames open
    /// transmission on the intercom radio while no PTT intent is
    /// held and another radio is selected, using the VOX
    /// threshold/hold; otherwise inert. Never grants transmit by
    /// itself — the worker still requires voice level and an
    /// authorized intercom channel.
    pub fn set_hot_mic(&mut self, on: bool) {
        self.hot_mic.send_replace(on);
    }

    /// Latest own ambient level/type reported to peers (Lua-sourced
    /// when DCS-linked; `None` = silent). Applied by the pump to
    /// the session client state; invalid values are ignored there.
    pub fn set_own_ambient(&mut self, ambient: Option<srs_client::AmbientState>) {
        self.own_ambient.send_replace(ambient);
    }

    /// Latest global simultaneous-transmission toggle (Lua
    /// `simultaneousTransmission` resolution; forced false when
    /// the cockpit link is stale or absent). When on, PTT also
    /// transmits on every simul-flagged radio (see
    /// `VoiceConnection::transmit_slots`).
    pub fn set_simultaneous(&mut self, on: bool) {
        self.simultaneous.send_replace(on);
    }

    /// Latest per-speaker advertised radios (frequency, modulation,
    /// model) for sender-model effects preset selection. Bounded
    /// again at the voice connection.
    /// Latest own transponder state reported to peers
    /// (Lua-sourced when DCS-linked; `None` = disabled). Applied
    /// by the pump to the session client state; invalid values
    /// are ignored there.
    pub fn set_transponder(&mut self, transponder: Option<srs_client::TransponderState>) {
        self.transponder.send_replace(transponder);
    }

    pub fn set_sender_models(
        &mut self,
        models: Vec<(
            srs_protocol::voice::ClientId,
            Vec<crate::observation::SenderRadio>,
        )>,
    ) {
        self.sender_models.send_replace(models);
    }

    /// Latest local cue-tone settings. Receive-only: never retunes,
    /// grants/revokes transmit, or changes queued voice routing.
    pub fn set_tones(&mut self, settings: ToneSettings) {
        self.tones.send_replace(settings);
    }

    /// Latest LOS snapshot (own position, per-speaker positions/loss).
    /// Receive-only: never retunes or grants/revokes transmit; routing
    /// applies it at ingest like upstream's per-client loss values.
    pub fn set_los_state(&mut self, state: LosState) {
        self.los.send_replace(state);
    }

    /// Latest synthesized background-noise settings. Receive-only.
    pub fn set_background_noise(&mut self, settings: BackgroundNoise) {
        self.background.send_replace(settings);
    }

    /// Latest per-model radio effects settings. Receive-only.
    pub fn set_radio_effects(&mut self, settings: RadioEffectsSettings) {
        self.effects.send_replace(settings);
    }

    /// Latest recording settings (enable/tone/base directory).
    pub fn set_recording_settings(&mut self, settings: RecordingSettings) {
        self.recording.send_replace(settings);
    }
    /// Roster speakers who consent to being recorded (segment filter).
    pub fn set_record_allowed(&mut self, allowed: Vec<srs_protocol::voice::ClientId>) {
        self.record_allowed.send_replace(allowed);
    }
    /// Latest DCS Game GUI callsign suggestion (sanitized by the
    /// caller; applied to the session identity by the pump).
    pub fn set_dcs_name(&mut self, name: Option<String>) {
        self.dcs_name.send_replace(name);
    }
    /// Latest intercom (SUIT/SATCOM) seat channel requested via the
    /// 9040 command listener (already gated on a current DCS link
    /// whose Lua unit id is at/above the intercom offset, upstream
    /// `RadioHelper.SetIntercom` at d01f540c); applied to the
    /// session identity by the pump.
    pub fn set_intercom_channel(&mut self, channel: Option<u32>) {
        self.intercom_channel.send_replace(channel);
    }
    /// Queue a connection (`Some(true)`) or disconnection
    /// (`Some(false)`) cue tone; `None` clears. Played by the
    /// tone engine only when connection sounds are enabled there.
    pub fn set_connection_tone(&mut self, connected: Option<bool>) {
        self.connection_tone.send_replace(connected);
    }
    /// Latest synthesized ambient-noise settings.
    pub fn set_ambient_noise(&mut self, settings: AmbientNoise) {
        self.ambient.send_replace(settings);
    }
    /// Per-speaker ambient volumes from roster metadata.
    pub fn set_ambient_speakers(&mut self, speakers: Vec<(srs_protocol::voice::ClientId, f32)>) {
        self.ambient_speakers.send_replace(speakers);
    }
    /// Sender clone for the desktop LOS exchange task, which owns
    /// publishing while the controller remains the session owner.
    pub fn los_sender(&self) -> watch::Sender<LosState> {
        self.los.clone()
    }

    /// Latest UI-selected radio slot for VOX transmissions. Selection
    /// alone never presses PTT; the worker reads it on the next loud frame.
    pub fn set_selected(&mut self, radio: usize) {
        if radio < srs_client::RADIO_COUNT {
            self.sender.send_modify(|intent| intent.selected = radio);
        }
    }

    /// Release PTT before changing radio state. A cancelled update leaves this
    /// controller inhibited until another edit is acknowledged; never infer the
    /// radio state from a dropped write result.
    pub async fn change_radio(
        &mut self,
        change: srs_client::commands::RadioChange,
    ) -> Result<[srs_client::Radio; srs_client::RADIO_COUNT], Error> {
        self.edit_radios(change.into()).await
    }
    /// Apply a complete preset or name edit with the same release, policy and
    /// cancellation guarantees as a single-field edit.
    pub async fn edit_radios(
        &mut self,
        edit: srs_client::commands::RadioEdit,
    ) -> Result<[srs_client::Radio; srs_client::RADIO_COUNT], Error> {
        self.release()?;
        let already_inhibited = self.configuring;
        self.configuring = true;
        let result = tokio::time::timeout(Duration::from_secs(3), self.radios.update(edit)).await;
        match result {
            Ok(result) => match result {
                Ok(snapshot) => {
                    self.configuring = false;
                    self.sender
                        .send_modify(|intent| intent.authorization = Some(snapshot.revision));
                    Ok(snapshot.radios)
                }
                Err(error) => {
                    if matches!(
                        error,
                        srs_client::Error::InvalidRadio | srs_client::Error::PolicyDenied
                    ) {
                        self.configuring = already_inhibited;
                    }
                    Err(Error::Control(error))
                }
            },
            Err(_) => Err(Error::Control(srs_client::Error::Timeout)),
        }
    }

    /// A new intentional press. Never call this to recover a held/revoked press.
    pub fn press(&mut self, radio: usize) -> Result<(), Error> {
        if self.configuring || radio >= srs_client::RADIO_COUNT {
            self.release()?;
            return Err(Error::InvalidInput);
        }
        let generation = self
            .sender
            .borrow()
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidInput)?;
        let authorization = self.sender.borrow().authorization;
        let selected = self.sender.borrow().selected;
        self.sender.send_replace(Intent {
            generation,
            authorization,
            held: Some((radio, Instant::now() + INPUT_LEASE)),
            selected,
        });
        Ok(())
    }
    /// Only an active owner may renew. An expired lease requires a fresh press.
    pub fn renew(&mut self) -> Result<(), Error> {
        let previous = *self.sender.borrow();
        let now = Instant::now();
        let Some((radio, _)) = previous.held.filter(|(_, until)| *until > now) else {
            self.release()?;
            return Err(Error::InputExpired);
        };
        self.sender.send_replace(Intent {
            held: Some((radio, now + INPUT_LEASE)),
            ..previous
        });
        Ok(())
    }
    pub fn release(&mut self) -> Result<(), Error> {
        let generation = self
            .sender
            .borrow()
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidInput)?;
        let authorization = self.sender.borrow().authorization;
        let selected = self.sender.borrow().selected;
        self.sender.send_replace(Intent {
            generation,
            authorization,
            held: None,
            selected,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{MasterLevels, VoxSettings};

    #[test]
    fn vox_settings_validate_ranges() {
        assert_eq!(
            VoxSettings::default(),
            VoxSettings::new(false, -45, 300).unwrap()
        );
        assert!(VoxSettings::new(true, -60, 0).is_some());
        assert!(VoxSettings::new(true, -10, 3000).is_some());
        assert!(VoxSettings::new(true, -61, 300).is_none());
        assert!(VoxSettings::new(true, -9, 300).is_none());
        assert!(VoxSettings::new(true, -45, 3001).is_none());
    }

    #[test]
    fn master_levels_validate_ranges_and_taper() {
        assert_eq!(
            MasterLevels::default(),
            MasterLevels::new(100, 100, 0, false, -7, false, -30).unwrap()
        );
        assert!(MasterLevels::new(201, 100, 0, false, -7, false, -30).is_none());
        assert!(MasterLevels::new(100, 201, 0, false, -7, false, -30).is_none());
        assert!(MasterLevels::new(100, 100, 101, false, -7, false, -30).is_none());
        assert!(MasterLevels::new(100, 100, -101, false, -7, false, -30).is_none());
        assert!(MasterLevels::new(100, 100, 0, false, -25, false, -30).is_none());
        assert!(MasterLevels::new(100, 100, 0, false, -2, false, -30).is_none());
        assert!(MasterLevels::new(100, 100, 0, false, -7, false, -61).is_none());
        assert!(MasterLevels::new(100, 100, 0, false, -7, false, 1).is_none());
        let centered = MasterLevels::new(150, 200, 0, true, -12, true, -45).unwrap();
        assert_eq!(
            (centered.left_percent(), centered.right_percent()),
            (200, 200)
        );
        let right = MasterLevels::new(100, 200, 50, false, -7, false, -30).unwrap();
        assert_eq!((right.left_percent(), right.right_percent()), (100, 200));
        let left = MasterLevels::new(100, 200, -100, false, -7, false, -30).unwrap();
        assert_eq!(
            (
                left.left_percent(),
                left.right_percent(),
                left.mono_percent()
            ),
            (200, 0, 200)
        );
    }
}
