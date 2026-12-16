#![forbid(unsafe_code)]
//! One joinable thread per explicitly started session. No UI or audio callback
//! executes network/codec work. Passwords are never formatted or persisted.
use crate::endpoint::Endpoint;
use crate::input::{Intent, Lease, Update};
use srs_client::receive::{DEFAULT_MONITOR, Monitor};
use srs_client::{
    Identity, Options, RADIO_COUNT, Radio, Session, commands::RadioEdit, disabled_radios,
};
use srs_device::native::{Input, Output};
use srs_protocol::voice::{ClientId, Modulation};
use srs_toc::{Phase, Status};
use std::{
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum Problem {
    #[default]
    None = 0,
    Address = 1,
    Callsign,
    Password,
    Device,
    Connect,
    Authenticate,
    Radio,
    Session,
    Runtime,
    Backlog,
    Identity,
    Frequency,
    Profile,
    Resolve,
    Network,
}
#[derive(Clone)]
pub struct Config {
    pub address: Endpoint,
    pub callsign: String,
    /// Zeroized on drop and on `clear()` after a non-retrying login; retry
    /// sessions retain it in memory only until the session worker ends.
    pub password: zeroize::Zeroizing<String>,
    pub input: String,
    pub output: String,
    pub radios: [Radio; RADIO_COUNT],
    pub monitor: Monitor,
    pub master: srs_toc::MasterLevels,
    pub vox: srs_toc::VoxSettings,
    pub tones: srs_toc::ToneSettings,
    pub background: srs_toc::BackgroundNoise,
    pub effects: srs_toc::RadioEffectsSettings,
    pub ambient: srs_toc::AmbientNoise,
    /// Record received mixdown segments to WAV files (consent-filtered).
    pub recording_enabled: bool,
    pub recording_disallowed_tone: bool,
    pub recording_mixdown: bool,
    pub recording_opus: bool,
    /// MP3 recording format (schema v55); wins over `recording_opus`
    /// if a hand-edited profile sets both.
    pub recording_mp3: bool,
    pub recording_bitrate_kbps: u16,
    pub recording_per_speaker: bool,
    /// Advertise recording consent for our own transmissions.
    pub record_allow_me: bool,
    /// Parent directory under which timestamped recording folders go.
    pub recording_base_dir: String,
    /// Apply the server's EAM radio preset at login when offered.
    pub allow_server_preset: bool,
    /// Disconnect after this many seconds without a control send
    /// (upstream `IdleTimeOut`, default 600; the 60 s refresh send
    /// normally keeps resetting the deadline).
    pub idle_timeout_secs: u32,
    pub retry: bool,
    /// Listen on loopback UDP for DCS Lua Export cockpit radio state.
    pub dcs_enabled: bool,
    pub dcs_port: u16,
    /// Client preset-file channels loaded by the UI (merged with
    /// server presets for 9040 channel commands).
    pub client_presets: Vec<(String, Vec<srs_client::ServerPresetChannel>)>,
    /// Preset source selection ordinal (0 server-if-set, 1 client
    /// only, 2 both).
    pub preset_selection: u8,
    /// PTT start-delay inhibit (ms, upstream choices 0/500/1000).
    pub ptt_start_delay_ms: u16,
    /// PTT release-delay hang (ms, upstream choices 0/500/1000).
    pub ptt_release_delay_ms: u16,
    /// Force HOTAS radio-switch control for channel commands.
    pub always_allow_hotas_controls: bool,
    /// Force transponder overlay control (unless DISABLED).
    pub always_allow_transponder_overlay: bool,
    /// Allow cockpit-PTT transmission.
    pub allow_dcs_ptt: bool,
    /// Rotary-style frequency increments.
    pub rotary_style_increment: bool,
    /// Persisted intercom seat channel (0 = none).
    pub intercom_channel: u32,
    /// Disable expansion radios even when the server allows them.
    pub disable_expansion_radios: bool,
}
impl Config {
    pub fn parse(
        address: &str,
        callsign: &str,
        password: String,
        input: String,
        output: String,
    ) -> Result<Self, Problem> {
        let address = Endpoint::parse(address)?;
        let callsign = callsign.trim();
        if callsign.is_empty() || callsign.len() > 128 || callsign.chars().any(char::is_control) {
            return Err(Problem::Callsign);
        }
        if password.len() > 1024 {
            return Err(Problem::Password);
        }
        Ok(Self {
            address,
            callsign: callsign.to_owned(),
            password: zeroize::Zeroizing::new(password),
            input,
            output,
            radios: disabled_radios(),
            monitor: DEFAULT_MONITOR,
            master: srs_toc::MasterLevels::default(),
            vox: srs_toc::VoxSettings::default(),
            tones: srs_toc::ToneSettings::default(),
            background: srs_toc::BackgroundNoise::default(),
            effects: srs_toc::RadioEffectsSettings::default(),
            ambient: srs_toc::AmbientNoise::default(),
            recording_enabled: false,
            recording_disallowed_tone: false,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            recording_bitrate_kbps: srs_toc::RECORDING_BITRATE_DEFAULT_KBPS,
            recording_per_speaker: false,
            record_allow_me: false,
            recording_base_dir: String::new(),
            allow_server_preset: true,
            idle_timeout_secs: 600,
            retry: false,
            dcs_enabled: false,
            dcs_port: srs_dcs::DCS_INCOMING_PORT,
            client_presets: Vec::new(),
            preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
        })
    }
}
pub fn frequency(value: &str) -> Result<f64, Problem> {
    let hz = value
        .trim()
        .parse::<f64>()
        .map_err(|_| Problem::Frequency)?
        * 1e6;
    if !hz.is_finite() || !(10_001.0..=10e9).contains(&hz) {
        return Err(Problem::Frequency);
    }
    Ok(hz)
}
fn identity(callsign: String, allow_recording: bool) -> Result<Identity, Problem> {
    // Uniform 132 random bits in the existing 22-byte wire identity alphabet.
    let mut bytes = [0_u8; 22];
    getrandom::fill(&mut bytes).map_err(|_| Problem::Identity)?;
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    for byte in &mut bytes {
        *byte = ALPHABET[usize::from(*byte & 63)];
    }
    let id = ClientId::from_bytes(&bytes).map_err(|_| Problem::Identity)?;
    let mut identity = Identity::new(id, callsign);
    identity.allow_recording = allow_recording;
    Ok(identity)
}
#[derive(Clone)]
pub struct Snapshot {
    pub status: Status,
    pub radios: [Radio; RADIO_COUNT],
    pub problem: Problem,
    pub editing: bool,
    pub finished: bool,
    pub completed_edit: u64,
    pub details: srs_toc::observation::SessionDetails,
    pub retry_attempt: u8,
    pub monitor: Monitor,
    /// Resolved "name · radio · frequency" for the last speaker, empty
    /// unless the server policy allows transmitter names and the speaker
    /// is in the current roster.
    pub transmitter: String,
    /// Resolved roster name of the last speaker per radio slot
    /// (empty unless the server policy allows transmitter names);
    /// drives the overlay's per-radio transmitter labels.
    pub radio_transmitters: [String; RADIO_COUNT],
    /// A valid DCS Lua radio-state datagram arrived within the
    /// freshness window.
    pub dcs_linked: bool,
    /// Latest cockpit-reported selected slot (1..=10), if any.
    pub dcs_selected: Option<usize>,
    /// Latest auto-connect server suggestion from DCS, if any.
    pub dcs_suggestion: Option<String>,
    /// Latest transponder state from the DCS watch (shared with
    /// the 9040 command path), for the overlay panel.
    pub transponder: Option<srs_client::TransponderState>,
    /// Latest Lua-reported unit id from the DCS watch (the
    /// intercom-seat gate input for the overlay control).
    pub lua_unit_id: Option<u32>,
    /// Latest Lua radio-switch control (0 = HOTAS, the channel
    /// step gate input for keyboard bindings).
    pub dcs_control: i32,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            status: Status::default(),
            radios: disabled_radios(),
            problem: Problem::None,
            editing: false,
            finished: false,
            completed_edit: 0,
            details: srs_toc::observation::SessionDetails::default(),
            retry_attempt: 0,
            monitor: DEFAULT_MONITOR,
            transmitter: String::new(),
            radio_transmitters: Default::default(),
            dcs_linked: false,
            dcs_selected: None,
            dcs_suggestion: None,
            transponder: None,
            lua_unit_id: None,
            dcs_control: 0,
        }
    }
}
/// Join the last heard speaker to the roster, gated by the server's
/// `SHOW_TRANSMITTER_NAME` policy (default false upstream). Names arrive
/// pre-sanitized in `SessionDetails`; unknown speakers stay anonymous.
fn transmitter_names_visible(details: &srs_toc::observation::SessionDetails) -> bool {
    srs_toc::observation::POLICY_KEYS
        .iter()
        .position(|key| *key == "SHOW_TRANSMITTER_NAME")
        .is_some_and(|index| details.policy[index] == Some(true))
}

fn resolve_transmitter(
    details: &srs_toc::observation::SessionDetails,
    status: &srs_toc::Status,
) -> String {
    let Some(speaker) = status.last_speaker else {
        return String::new();
    };
    if !transmitter_names_visible(details) {
        return String::new();
    }
    let id = String::from_utf8_lossy(&speaker.id).into_owned();
    let Some(peer) = details.clients.iter().find(|peer| peer.id == id) else {
        return String::new();
    };
    format!(
        "{} · radio {} · {:.3} MHz",
        peer.name,
        speaker.radio,
        speaker.frequency_hz as f64 / 1e6
    )
}

/// Roster name of the last speaker on each radio (empty entries
/// when the policy hides names, the slot never received, or the
/// speaker left the roster).
fn resolve_radio_transmitters(
    details: &srs_toc::observation::SessionDetails,
    status: &srs_toc::Status,
) -> [String; RADIO_COUNT] {
    let mut names: [String; RADIO_COUNT] = Default::default();
    if !transmitter_names_visible(details) {
        return names;
    }
    for (slot, speaker) in status.radio_speakers.iter().enumerate() {
        if let Some(speaker) = speaker {
            let id = String::from_utf8_lossy(&speaker.id).into_owned();
            if let Some(peer) = details.clients.iter().find(|peer| peer.id == id) {
                names[slot] = peer.name.clone();
            }
        }
    }
    names
}

pub struct Edit {
    pub id: u64,
    pub at: Instant,
    pub change: RadioEdit,
    pub monitor: Option<Monitor>,
}
pub struct Handle {
    stop: watch::Sender<bool>,
    pub input: watch::Sender<Intent>,
    pub edits: mpsc::Sender<Edit>,
    pub monitor: watch::Sender<Monitor>,
    pub master: watch::Sender<srs_toc::MasterLevels>,
    pub vox: watch::Sender<srs_toc::VoxSettings>,
    pub tones: watch::Sender<srs_toc::ToneSettings>,
    pub background: watch::Sender<srs_toc::BackgroundNoise>,
    pub effects: watch::Sender<srs_toc::RadioEffectsSettings>,
    pub ambient: watch::Sender<srs_toc::AmbientNoise>,
    pub recording: watch::Sender<srs_toc::RecordingSettings>,
    pub transponder: watch::Sender<Option<srs_client::TransponderState>>,
    pub intercom_channel: watch::Sender<Option<u32>>,
    /// Live client preset channels + selection for the 9040
    /// channel translation (UI reloads/selection changes publish
    /// here).
    pub client_presets: watch::Sender<crate::dcs::ClientPresets>,
    /// Live control-force settings for the DCS listeners.
    pub control_forces: watch::Sender<crate::dcs::ControlForces>,
    /// Connection-edge cue events for the tone engine.
    pub connection_tone: watch::Sender<Option<bool>>,
    /// Live PTT start/release delays applied to the session lease.
    pub ptt_delays: watch::Sender<(Duration, Duration)>,
    pub view: watch::Receiver<Snapshot>,
    thread: Option<JoinHandle<()>>,
}
impl Handle {
    pub fn start(config: Config, initial: Intent) -> Result<Self, Problem> {
        let (stop, stopped) = watch::channel(false);
        let (input, inputs) = watch::channel(initial);
        let (monitor, levels) = watch::channel(config.monitor);
        let (master, master_levels) = watch::channel(config.master);
        let (vox, vox_settings) = watch::channel(config.vox);
        let (tones, tone_settings) = watch::channel(config.tones);
        let (background, background_settings) = watch::channel(config.background);
        let (effects, effects_settings) = watch::channel(config.effects);
        let (ambient, ambient_settings) = watch::channel(config.ambient);
        let (recording, recording_settings) = watch::channel(srs_toc::RecordingSettings {
            enabled: config.recording_enabled,
            disallowed_tone: config.recording_disallowed_tone,
            mixdown: config.recording_mixdown,
            format: if config.recording_mp3 {
                srs_toc::RecordingFormat::Mp3
            } else if config.recording_opus {
                srs_toc::RecordingFormat::Opus
            } else {
                srs_toc::RecordingFormat::Wav
            },
            bitrate_kbps: config.recording_bitrate_kbps,
            per_speaker: config.recording_per_speaker,
            base_dir: config.recording_base_dir.clone(),
        });
        let (edits, requests) = mpsc::channel(1);
        let (dcs_linked_tx, dcs_linked) = watch::channel(false);
        let (dcs_selected_tx, dcs_selected) = watch::channel(None);
        let (dcs_unit_tx, dcs_unit) = watch::channel(None);
        let (dcs_ptt_tx, dcs_ptt) = watch::channel(false);
        let (dcs_hot_mic_tx, dcs_hot_mic) = watch::channel(false);
        let (dcs_ambient_tx, dcs_ambient) = watch::channel(None);
        let (dcs_simultaneous_tx, dcs_simultaneous) = watch::channel(false);
        let (dcs_transponder_tx, dcs_transponder) = watch::channel(None);
        let dcs_transponder_cmd_tx = dcs_transponder_tx.clone();
        let dcs_transponder_handle_tx = dcs_transponder_tx.clone();
        let dcs_simultaneous_cmd_tx = dcs_simultaneous_tx.clone();
        let (dcs_intercom_tx, dcs_intercom) =
            watch::channel((config.intercom_channel != 0).then_some(config.intercom_channel));
        let dcs_intercom_cmd_tx = dcs_intercom_tx.clone();
        let dcs_intercom_handle_tx = dcs_intercom_tx.clone();
        let (dcs_control_tx, dcs_control) = watch::channel(0);
        let (client_presets_tx, client_presets_rx) =
            watch::channel((config.client_presets.clone(), config.preset_selection));
        let client_presets_handle_tx = client_presets_tx.clone();
        let (ptt_delays_tx, ptt_delays_rx) = watch::channel((
            Duration::from_millis(u64::from(config.ptt_start_delay_ms)),
            Duration::from_millis(u64::from(config.ptt_release_delay_ms)),
        ));
        let ptt_delays_handle_tx = ptt_delays_tx.clone();
        let (control_forces_tx, control_forces_rx) = watch::channel((
            config.always_allow_hotas_controls,
            config.always_allow_transponder_overlay,
            config.allow_dcs_ptt,
            config.rotary_style_increment,
            config.disable_expansion_radios,
        ));
        let (expansion_allowed_tx, expansion_allowed_rx) = watch::channel(false);
        let control_forces_handle_tx = control_forces_tx.clone();
        let (connection_tone_tx, connection_tone_rx) = watch::channel(None);
        let connection_tone_handle_tx = connection_tone_tx.clone();
        let (dcs_position_tx, dcs_position) = watch::channel(None);
        let (dcs_name_tx, dcs_name) = watch::channel(None);
        let (dcs_suggestion_tx, dcs_suggestion) = watch::channel(None);
        let dcs_edits = edits.clone();
        let watches_edit_tx = edits.clone();
        let watches_selected_tx = dcs_selected_tx.clone();
        let dcs_stop = stopped.clone();
        let game_gui_stop = stopped.clone();
        let autoconnect_stop = stopped.clone();
        let stopped_for_watches = stopped.clone();
        let (view, receiver) = watch::channel(Snapshot {
            radios: config.radios.clone(),
            monitor: config.monitor,
            ..Snapshot::default()
        });
        // The session thread drives deeply nested async selects whose
        // debug-build poll frames (plus 48 kHz mix buffers) overflow
        // the default spawned-thread stack; 16 MiB gives documented
        // headroom (release frames are far smaller).
        let thread = std::thread::Builder::new()
            .name("srs-session".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(async {
                        if config.dcs_enabled {
                            let port = config.dcs_port;
                            let control_forces_listener_rx = control_forces_rx.clone();
                            let expansion_listener_rx = expansion_allowed_rx.clone();
                            tokio::spawn(async move {
                                if let Ok(socket) =
                                    tokio::net::UdpSocket::bind(("127.0.0.1", port)).await
                                {
                                    crate::dcs::listener(
                                        socket,
                                        dcs_stop,
                                        crate::dcs::ListenerSinks {
                                            edits: dcs_edits,
                                            linked: dcs_linked_tx,
                                            selected: dcs_selected_tx,
                                            unit_id: dcs_unit_tx,
                                            ptt: dcs_ptt_tx,
                                            position: dcs_position_tx,
                                            hot_mic: dcs_hot_mic_tx,
                                            ambient: dcs_ambient_tx,
                                            simultaneous: dcs_simultaneous_tx,
                                            transponder: dcs_transponder_tx,
                                            control: dcs_control_tx,
                                            control_forces: control_forces_listener_rx,
                                            expansion_allowed: expansion_listener_rx,
                                        },
                                        crate::dcs::Timing::PRODUCTION,
                                    )
                                    .await;
                                }
                            });
                            tokio::spawn(async move {
                                if let Ok(socket) = tokio::net::UdpSocket::bind((
                                    "127.0.0.1",
                                    srs_dcs::DCS_GAME_GUI_PORT,
                                ))
                                .await
                                {
                                    crate::dcs::game_gui_listener(
                                        socket,
                                        game_gui_stop,
                                        dcs_name_tx,
                                    )
                                    .await;
                                }
                            });
                            tokio::spawn(async move {
                                if let Ok(socket) = tokio::net::UdpSocket::bind((
                                    "127.0.0.1",
                                    srs_dcs::DCS_AUTO_CONNECT_PORT,
                                ))
                                .await
                                {
                                    crate::dcs::autoconnect_listener(
                                        socket,
                                        autoconnect_stop,
                                        dcs_suggestion_tx,
                                    )
                                    .await;
                                }
                            });
                        }
                        tokio::select! {
                            biased;
                            _ = cancelled(stopped) => Ok(()),
                            result = reconnecting(config, inputs, requests, Watches { monitor: levels, master: master_levels, vox: vox_settings, tones: tone_settings, dcs_linked, dcs_selected, dcs_unit, dcs_ptt, dcs_hot_mic, dcs_ambient, dcs_simultaneous, dcs_transponder, dcs_transponder_tx: dcs_transponder_cmd_tx, dcs_simultaneous_tx: dcs_simultaneous_cmd_tx, dcs_intercom_channel: dcs_intercom, dcs_intercom_tx: dcs_intercom_cmd_tx, dcs_control, client_presets: client_presets_rx, ptt_delays: ptt_delays_rx, control_forces: control_forces_rx, connection_tone: connection_tone_rx, expansion_allowed_tx, dcs_position, dcs_name, dcs_suggestion, background: background_settings, effects: effects_settings, recording: recording_settings, ambient: ambient_settings, edit_tx: watches_edit_tx, dcs_selected_tx: watches_selected_tx, stop: stopped_for_watches }, &view) => result,
                        }
                    }),
                    Err(_) => Err(Problem::Runtime),
                };
                view.send_modify(|snapshot| {
                    snapshot.status.phase = Phase::Stopped;
                    snapshot.finished = true;
                    snapshot.editing = false;
                    snapshot.problem = result.err().unwrap_or(Problem::None);
                });
            })
            .map_err(|_| Problem::Runtime)?;
        Ok(Self {
            stop,
            input,
            edits,
            monitor,
            master,
            vox,
            tones,
            background,
            effects,
            ambient,
            recording,
            transponder: dcs_transponder_handle_tx,
            intercom_channel: dcs_intercom_handle_tx,
            client_presets: client_presets_handle_tx,
            ptt_delays: ptt_delays_handle_tx,
            control_forces: control_forces_handle_tx,
            connection_tone: connection_tone_handle_tx,
            view: receiver,
            thread: Some(thread),
        })
    }
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }
    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
async fn cancelled(mut stop: watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}
fn network(error: srs_client::Error) -> bool {
    matches!(
        error,
        srs_client::Error::Io(_) | srs_client::Error::Timeout | srs_client::Error::Disconnected
    )
}
fn session_problem(error: srs_toc::Error) -> Problem {
    use srs_client::voice::VoiceError;
    match error {
        srs_toc::Error::Control(e) if network(e) => Problem::Network,
        srs_toc::Error::Voice(
            VoiceError::Io(_) | VoiceError::Timeout | VoiceError::ControlDisconnected,
        ) => Problem::Network,
        srs_toc::Error::Interrupted => Problem::Device,
        srs_toc::Error::Device(_) => Problem::Device,
        srs_toc::Error::Control(
            srs_client::Error::EamDisabled
            | srs_client::Error::AuthenticationRejected
            | srs_client::Error::NotAuthenticated,
        ) => Problem::Authenticate,
        srs_toc::Error::Control(srs_client::Error::PolicyDenied) => Problem::Radio,
        _ => Problem::Session,
    }
}
/// Aborts the wrapped task when the owning session attempt ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Live-applied session setting watches shared across reconnect attempts.
#[derive(Clone)]
struct Watches {
    monitor: watch::Receiver<Monitor>,
    master: watch::Receiver<srs_toc::MasterLevels>,
    vox: watch::Receiver<srs_toc::VoxSettings>,
    tones: watch::Receiver<srs_toc::ToneSettings>,
    dcs_linked: watch::Receiver<bool>,
    dcs_selected: watch::Receiver<Option<usize>>,
    dcs_unit: watch::Receiver<Option<u32>>,
    dcs_ptt: watch::Receiver<bool>,
    dcs_hot_mic: watch::Receiver<bool>,
    dcs_ambient: watch::Receiver<Option<srs_client::AmbientState>>,
    dcs_simultaneous: watch::Receiver<bool>,
    dcs_transponder: watch::Receiver<Option<srs_client::TransponderState>>,
    dcs_transponder_tx: watch::Sender<Option<srs_client::TransponderState>>,
    dcs_simultaneous_tx: watch::Sender<bool>,
    dcs_intercom_channel: watch::Receiver<Option<u32>>,
    dcs_intercom_tx: watch::Sender<Option<u32>>,
    dcs_control: watch::Receiver<i32>,
    client_presets: watch::Receiver<crate::dcs::ClientPresets>,
    ptt_delays: watch::Receiver<(Duration, Duration)>,
    control_forces: watch::Receiver<crate::dcs::ControlForces>,
    connection_tone: watch::Receiver<Option<bool>>,
    expansion_allowed_tx: watch::Sender<bool>,
    dcs_position: watch::Receiver<Option<[f64; 3]>>,
    dcs_name: watch::Receiver<Option<String>>,
    dcs_suggestion: watch::Receiver<Option<String>>,
    background: watch::Receiver<srs_toc::BackgroundNoise>,
    effects: watch::Receiver<srs_toc::RadioEffectsSettings>,
    ambient: watch::Receiver<srs_toc::AmbientNoise>,
    recording: watch::Receiver<srs_toc::RecordingSettings>,
    edit_tx: mpsc::Sender<Edit>,
    dcs_selected_tx: watch::Sender<Option<usize>>,
    stop: watch::Receiver<bool>,
}

/// Cockpit-PTT lease generations live in their own numeric range so
/// they can never alias a GUI input generation (the lease compares
/// generations by equality only).
const DCS_GENERATION_BASE: u64 = 1 << 62;

/// Merge a cockpit-PTT edge into the lease intent: a held local input
/// always wins outright; otherwise a pressed cockpit switch becomes a
/// synthetic intent on the cockpit-selected slot (falling back to the
/// UI selection) with a fresh timestamp, so the existing
/// freshness/ready/permit gates in `Lease::update` apply unchanged.
fn effective_intent(
    local: Intent,
    dcs_ptt: bool,
    dcs_generation: u64,
    dcs_selected: Option<usize>,
    now: Instant,
) -> Intent {
    if local.radio.is_some() || !dcs_ptt {
        return local;
    }
    let slot = dcs_selected.unwrap_or(local.selected);
    Intent {
        generation: dcs_generation,
        radio: Some(slot),
        at: now,
        selected: slot,
    }
}
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
async fn reconnecting(
    mut config: Config,
    inputs: watch::Receiver<Intent>,
    mut edits: mpsc::Receiver<Edit>,
    mut watches: Watches,
    view: &watch::Sender<Snapshot>,
) -> Result<(), Problem> {
    if !config.retry {
        // Do not retain a second password copy for a non-retrying session.
        return connected(config, inputs, &mut edits, watches, view).await;
    }
    let mut delays = RETRY_DELAYS.into_iter().enumerate();
    loop {
        // The snapshot includes acknowledged presets. Consume the GUI watch's
        // older target so it cannot overwrite that preset on a fresh attempt.
        watches.monitor.borrow_and_update();
        // Each attempt owns a new TCP/UDP session, identity and native streams.
        // connected drops all of these before the next backoff begins.
        let result = connected(
            config.clone(),
            inputs.clone(),
            &mut edits,
            watches.clone(),
            view,
        )
        .await;
        if result != Err(Problem::Network) {
            return result;
        }
        let Some((attempt, delay)) = delays.next() else {
            return result;
        };
        let snapshot = view.borrow().clone();
        config.radios = snapshot.radios;
        config.monitor = snapshot.monitor;
        while edits.try_recv().is_ok() {} // queued edits belong to the failed session
        view.send_modify(|s| {
            s.status.phase = Phase::Connecting;
            s.retry_attempt = (attempt + 1) as u8;
            s.editing = false;
            s.problem = Problem::None;
        });
        tokio::time::sleep(delay).await;
    }
}
async fn connected(
    mut config: Config,
    mut inputs: watch::Receiver<Intent>,
    edits: &mut mpsc::Receiver<Edit>,
    watches: Watches,
    view: &watch::Sender<Snapshot>,
) -> Result<(), Problem> {
    let Watches {
        mut monitor,
        mut master,
        mut vox,
        mut tones,
        mut dcs_linked,
        dcs_selected: mut dcs_selected_w,
        mut dcs_unit,
        dcs_ptt: mut dcs_ptt_w,
        dcs_hot_mic: mut dcs_hot_mic_w,
        dcs_ambient: mut dcs_ambient_w,
        dcs_simultaneous: mut dcs_simultaneous_w,
        dcs_transponder: mut dcs_transponder_w,
        dcs_transponder_tx,
        dcs_simultaneous_tx,
        mut dcs_intercom_channel,
        dcs_intercom_tx,
        dcs_control,
        client_presets,
        ptt_delays: mut ptt_delays_w,
        control_forces,
        connection_tone: mut connection_tone_w,
        expansion_allowed_tx,
        dcs_position,
        mut dcs_name,
        dcs_suggestion: mut dcs_suggestion_w,
        mut background,
        mut effects,
        mut ambient,
        mut recording,
        edit_tx,
        dcs_selected_tx,
        stop,
    } = watches;
    let mut current_dcs_linked = *dcs_linked.borrow_and_update();
    let mut current_dcs_selected = *dcs_selected_w.borrow_and_update();
    let mut current_dcs_suggestion = dcs_suggestion_w.borrow_and_update().clone();
    let mut current_dcs_ptt = *dcs_ptt_w.borrow_and_update();
    view.send_modify(|s| {
        s.problem = Problem::None;
        s.status.phase = Phase::Connecting;
    });
    let addresses = config.address.resolve().await?;
    let mut connected = None;
    for address in addresses {
        let result = Session::connect(
            address,
            identity(config.callsign.clone(), config.record_allow_me)?,
            Options {
                idle_timeout: Duration::from_secs(u64::from(config.idle_timeout_secs).min(86_400)),
                ..Options::default()
            },
        )
        .await;
        match result {
            Ok(session) => {
                connected = Some(session);
                break;
            }
            Err(error) if network(error) => (),
            Err(_) => return Err(Problem::Connect),
        }
    }
    let mut session = connected.ok_or(Problem::Network)?;
    let auth = session.authenticate(config.password.as_str()).await;
    config.password.clear();
    auth.map_err(|e| {
        if network(e) {
            Problem::Network
        } else {
            Problem::Authenticate
        }
    })?;
    // Server EAM preset auto-apply (upstream StartExternalAWACSModeLoop
    // semantics): when allowed, the server's preset replaces the prepared
    // radios for this connection. A preset rejected by current server
    // policy locally (PolicyDenied/InvalidRadio) falls back to the
    // prepared radios; network errors remain terminal.
    let preset_error = |e: srs_client::Error| {
        if network(e) {
            Problem::Network
        } else {
            Problem::Radio
        }
    };
    if config.allow_server_preset
        && let Some(preset) = session.server_eam_preset()
    {
        match session.set_radios(preset.clone()).await {
            Ok(()) => config.radios = preset,
            Err(srs_client::Error::PolicyDenied | srs_client::Error::InvalidRadio) => {
                session
                    .set_radios(config.radios)
                    .await
                    .map_err(preset_error)?;
            }
            Err(e) => return Err(preset_error(e)),
        }
    } else {
        // Validate the prepared radios against current server policy before audio opens.
        session
            .set_radios(config.radios)
            .await
            .map_err(preset_error)?;
    }
    let mut capture = Input::open(&config.input).map_err(|_| Problem::Device)?;
    let mut playback = Output::open(&config.output).map_err(|_| Problem::Device)?;
    capture.start().map_err(|_| Problem::Device)?;
    playback.start().map_err(|_| Problem::Device)?;
    let (mut controller, events) = srs_toc::controls();
    controller.set_monitor(config.monitor);
    controller.set_master_levels(*master.borrow_and_update());
    controller.set_vox(*vox.borrow_and_update());
    controller.set_hot_mic(*dcs_hot_mic_w.borrow_and_update());
    controller.set_own_ambient(dcs_ambient_w.borrow_and_update().clone());
    controller.set_simultaneous(*dcs_simultaneous_w.borrow_and_update());
    controller.set_transponder(*dcs_transponder_w.borrow_and_update());
    controller.set_intercom_channel(*dcs_intercom_channel.borrow_and_update());
    controller.set_tones(*tones.borrow_and_update());
    controller.set_background_noise(*background.borrow_and_update());
    controller.set_radio_effects(*effects.borrow_and_update());
    controller.set_ambient_noise(*ambient.borrow_and_update());
    controller.set_recording_settings(recording.borrow_and_update().clone());
    let mut current_monitor = config.monitor;
    let (status_tx, status) = srs_toc::status_channel();
    let (radios_tx, radios) = watch::channel(session.radios().clone());
    let (details_tx, details) =
        watch::channel(srs_toc::observation::SessionDetails::read(&session));
    // Outbound DCS combined state (7080 + 7082) for this attempt only;
    // aborted when connected() returns via any path.
    let _dcs_sender = if config.dcs_enabled {
        tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .ok()
            .map(|socket| {
                AbortOnDrop(tokio::spawn(crate::dcs::sender(
                    socket,
                    stop.clone(),
                    status.clone(),
                    radios.clone(),
                    details.clone(),
                    inputs.clone(),
                    dcs_unit.clone(),
                )))
            })
    } else {
        None
    };
    // LOS exchange for this attempt only (9085 results in, 9086
    // requests out); aborted with the sender guard below.
    let _dcs_los = if config.dcs_enabled {
        let los_tx = controller.los_sender();
        match tokio::net::UdpSocket::bind(("127.0.0.1", srs_dcs::DCS_LOS_RESULT_PORT)).await {
            Ok(listen) => tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .ok()
                .map(|send| {
                    AbortOnDrop(tokio::spawn(crate::dcs::los_task(
                        crate::dcs::LosEndpoints {
                            listen,
                            send,
                            request_port: srs_dcs::DCS_LOS_REQUEST_PORT,
                        },
                        stop.clone(),
                        details.clone(),
                        dcs_position.clone(),
                        los_tx,
                        Duration::from_millis(250),
                    )))
                }),
            Err(_) => None,
        }
    } else {
        None
    };
    // External command listener (9040) for this attempt only.
    let _dcs_commands = if config.dcs_enabled {
        tokio::net::UdpSocket::bind(("127.0.0.1", srs_dcs::DCS_COMMAND_PORT))
            .await
            .ok()
            .map(|socket| {
                AbortOnDrop(tokio::spawn(crate::dcs::command_listener(
                    socket,
                    stop.clone(),
                    edit_tx.clone(),
                    radios.clone(),
                    monitor.clone(),
                    dcs_selected_tx.clone(),
                    dcs_simultaneous_tx.clone(),
                    dcs_transponder_tx.clone(),
                    dcs_linked.clone(),
                    dcs_unit.clone(),
                    dcs_intercom_tx.clone(),
                    details.clone(),
                    dcs_control.clone(),
                    client_presets.clone(),
                    control_forces.clone(),
                )))
            })
    } else {
        None
    };
    let run = srs_toc::run_with_views(
        session,
        capture.reader(),
        playback.writer(),
        events,
        status_tx,
        Some(radios_tx),
        Some(details_tx),
    );
    let drive = async {
        let mut last_selected = usize::MAX;
        let mut last_record_allowed: Vec<ClientId> = Vec::new();
        let mut last_ambient_speakers: Vec<(ClientId, f32)> = Vec::new();
        let mut last_sender_models: Vec<(ClientId, Vec<srs_toc::observation::SenderRadio>)> =
            Vec::new();
        let mut dcs_generation = DCS_GENERATION_BASE;
        let mut dcs_ptt_prev = false;
        let mut lease = Lease::default();
        let (delay_start, delay_release) = *ptt_delays_w.borrow_and_update();
        lease.set_delays(delay_start, delay_release);
        lease.update(*inputs.borrow_and_update(), false, Instant::now());
        let mut released = true;
        let mut was_ready = false;
        let mut ticker = tokio::time::interval(Duration::from_millis(25));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if monitor.has_changed().unwrap_or(false) {
                current_monitor = *monitor.borrow_and_update();
                controller.set_monitor(current_monitor);
            }
            if master.has_changed().unwrap_or(false) {
                controller.set_master_levels(*master.borrow_and_update());
            }
            if vox.has_changed().unwrap_or(false) {
                controller.set_vox(*vox.borrow_and_update());
            }
            if ptt_delays_w.has_changed().unwrap_or(false) {
                let (start, release) = *ptt_delays_w.borrow_and_update();
                lease.set_delays(start, release);
            }
            if dcs_hot_mic_w.has_changed().unwrap_or(false) {
                controller.set_hot_mic(*dcs_hot_mic_w.borrow_and_update());
            }
            if dcs_ambient_w.has_changed().unwrap_or(false) {
                controller.set_own_ambient(dcs_ambient_w.borrow_and_update().clone());
            }
            if dcs_simultaneous_w.has_changed().unwrap_or(false) {
                controller.set_simultaneous(*dcs_simultaneous_w.borrow_and_update());
            }
            if dcs_transponder_w.has_changed().unwrap_or(false) {
                controller.set_transponder(*dcs_transponder_w.borrow_and_update());
            }
            if dcs_intercom_channel.has_changed().unwrap_or(false) {
                controller.set_intercom_channel(*dcs_intercom_channel.borrow_and_update());
            }
            if tones.has_changed().unwrap_or(false) {
                controller.set_tones(*tones.borrow_and_update());
            }
            if background.has_changed().unwrap_or(false) {
                controller.set_background_noise(*background.borrow_and_update());
            }
            if effects.has_changed().unwrap_or(false) {
                controller.set_radio_effects(*effects.borrow_and_update());
            }
            if ambient.has_changed().unwrap_or(false) {
                controller.set_ambient_noise(*ambient.borrow_and_update());
            }
            if recording.has_changed().unwrap_or(false) {
                controller.set_recording_settings(recording.borrow_and_update().clone());
            }
            if dcs_linked.has_changed().unwrap_or(false) {
                current_dcs_linked = *dcs_linked.borrow_and_update();
            }
            if dcs_selected_w.has_changed().unwrap_or(false) {
                current_dcs_selected = *dcs_selected_w.borrow_and_update();
            }
            if dcs_name.has_changed().unwrap_or(false) {
                controller.set_dcs_name(dcs_name.borrow_and_update().clone());
            }
            if dcs_suggestion_w.has_changed().unwrap_or(false) {
                current_dcs_suggestion = dcs_suggestion_w.borrow_and_update().clone();
            }
            if dcs_ptt_w.has_changed().unwrap_or(false) {
                current_dcs_ptt = *dcs_ptt_w.borrow_and_update();
            }
            if current_dcs_ptt && !dcs_ptt_prev {
                dcs_generation = dcs_generation.wrapping_add(1);
            }
            dcs_ptt_prev = current_dcs_ptt;
            let current = status.borrow().clone();
            let ready = matches!(current.phase, Phase::Receiving | Phase::Transmitting);
            if ready && !was_ready {
                controller.set_connection_tone(Some(true));
            }
            was_ready = ready;
            if connection_tone_w.has_changed().unwrap_or(false) {
                controller.set_connection_tone(*connection_tone_w.borrow_and_update());
            }
            let intent = *inputs.borrow_and_update();
            if intent.selected != last_selected {
                last_selected = intent.selected;
                controller.set_selected(intent.selected);
            }
            let intent = effective_intent(
                intent,
                current_dcs_ptt,
                dcs_generation,
                current_dcs_selected,
                Instant::now(),
            );
            let permitted = ready
                && intent.radio.is_none_or(|slot| {
                    radios
                        .borrow()
                        .get(slot)
                        .is_some_and(|r| matches!(r.modulation, Modulation::AM | Modulation::FM))
                });
            let result = match lease.update(intent, permitted, Instant::now()) {
                Update::Press(slot) => {
                    released = false;
                    controller.press(slot)
                }
                Update::Renew => controller.renew(),
                Update::Release if !released => {
                    released = true;
                    controller.release()
                }
                Update::Release => Ok(()),
            };
            if result.is_err() {
                lease.revoke();
            }
            // Expansion radios apply only when the server allows
            // expansion and the user has not disabled it
            // (upstream DCSRadioSyncHandler gate).
            let server_expansion = srs_toc::observation::POLICY_KEYS
                .iter()
                .position(|key| *key == "RADIO_EXPANSION")
                .and_then(|index| details.borrow().policy.get(index).copied())
                .flatten()
                == Some(true);
            let expansion_effective = server_expansion && !control_forces.borrow().4;
            if *expansion_allowed_tx.borrow() != expansion_effective {
                expansion_allowed_tx.send_replace(expansion_effective);
            }
            let allowed_now: Vec<ClientId> = details
                .borrow()
                .record_allowed
                .iter()
                .filter_map(|id| ClientId::from_bytes(id.as_bytes()).ok())
                .collect();
            if allowed_now != last_record_allowed {
                last_record_allowed = allowed_now.clone();
                controller.set_record_allowed(allowed_now);
            }
            let ambient_now: Vec<(ClientId, f32)> = details
                .borrow()
                .ambient_vols
                .iter()
                .filter_map(|(id, vol)| {
                    ClientId::from_bytes(id.as_bytes())
                        .ok()
                        .map(|cid| (cid, *vol))
                })
                .collect();
            if ambient_now != last_ambient_speakers {
                last_ambient_speakers = ambient_now.clone();
                controller.set_ambient_speakers(ambient_now);
            }
            let sender_models_now: Vec<(ClientId, Vec<srs_toc::observation::SenderRadio>)> =
                details
                    .borrow()
                    .sender_models
                    .iter()
                    .filter_map(|(id, radios)| {
                        ClientId::from_bytes(id.as_bytes())
                            .ok()
                            .map(|cid| (cid, radios.clone()))
                    })
                    .collect();
            if sender_models_now != last_sender_models {
                last_sender_models = sender_models_now.clone();
                controller.set_sender_models(sender_models_now);
            }
            view.send_modify(|snapshot| {
                snapshot.status = current;
                snapshot.monitor = current_monitor;
                snapshot.details = details.borrow().clone();
                snapshot.radios = radios.borrow().clone();
                snapshot.transmitter = resolve_transmitter(&snapshot.details, &snapshot.status);
                snapshot.radio_transmitters =
                    resolve_radio_transmitters(&snapshot.details, &snapshot.status);
                snapshot.dcs_linked = current_dcs_linked;
                snapshot.dcs_selected = current_dcs_selected;
                snapshot.dcs_suggestion = current_dcs_suggestion.clone();
                snapshot.transponder = *dcs_transponder_w.borrow();
                snapshot.lua_unit_id = *dcs_unit.borrow();
                snapshot.dcs_control = *dcs_control.borrow();
            });
            tokio::select! {
                biased;
                changed = inputs.changed() => { if changed.is_err() { return Ok(()); } },
                _ = monitor.changed() => { current_monitor = *monitor.borrow_and_update(); controller.set_monitor(current_monitor); },
                _ = master.changed() => { controller.set_master_levels(*master.borrow_and_update()); },
                _ = vox.changed() => { controller.set_vox(*vox.borrow_and_update()); },
                _ = ptt_delays_w.changed() => { let (start, release) = *ptt_delays_w.borrow_and_update(); lease.set_delays(start, release); },
                _ = dcs_hot_mic_w.changed() => { controller.set_hot_mic(*dcs_hot_mic_w.borrow_and_update()); },
                _ = dcs_ambient_w.changed() => { controller.set_own_ambient(dcs_ambient_w.borrow_and_update().clone()); },
                _ = dcs_simultaneous_w.changed() => { controller.set_simultaneous(*dcs_simultaneous_w.borrow_and_update()); },
                _ = dcs_transponder_w.changed() => { controller.set_transponder(*dcs_transponder_w.borrow_and_update()); },
                _ = dcs_intercom_channel.changed() => { controller.set_intercom_channel(*dcs_intercom_channel.borrow_and_update()); },
                _ = dcs_unit.changed() => {},
                _ = tones.changed() => { controller.set_tones(*tones.borrow_and_update()); },
                _ = background.changed() => { controller.set_background_noise(*background.borrow_and_update()); },
                _ = effects.changed() => { controller.set_radio_effects(*effects.borrow_and_update()); },
                _ = ambient.changed() => { controller.set_ambient_noise(*ambient.borrow_and_update()); },
                _ = recording.changed() => { controller.set_recording_settings(recording.borrow_and_update().clone()); },
                _ = dcs_linked.changed() => { current_dcs_linked = *dcs_linked.borrow_and_update(); },
                _ = dcs_selected_w.changed() => { current_dcs_selected = *dcs_selected_w.borrow_and_update(); },
                _ = dcs_name.changed() => { controller.set_dcs_name(dcs_name.borrow_and_update().clone()); },
                _ = dcs_suggestion_w.changed() => { current_dcs_suggestion = dcs_suggestion_w.borrow_and_update().clone(); },
                _ = dcs_ptt_w.changed() => { current_dcs_ptt = *dcs_ptt_w.borrow_and_update(); },
                _ = connection_tone_w.changed() => { controller.set_connection_tone(*connection_tone_w.borrow_and_update()); },
                edit = edits.recv() => {
                    let Some(edit) = edit else { return Ok(()); };
                    let _ = controller.release();
                    released = true;
                    lease.revoke();
                    // Re-read readiness now: `ready` was snapshot before the
                    // select wait (up to one 25 ms tick ago) and the phase
                    // may have changed while waiting.
                    let ready =
                        matches!(status.borrow().phase, Phase::Receiving | Phase::Transmitting);
                    if !ready || edit.at.elapsed() >= crate::input::FRESHNESS {
                        view.send_modify(|s| { s.problem = Problem::Backlog; s.completed_edit = edit.id; });
                        continue;
                    }
                    view.send_modify(|s| { s.editing = true; s.problem = Problem::None; });
                    let result = controller.edit_radios(edit.change).await;
                    if result.is_ok() && let Some(levels) = edit.monitor {
                        // Consume the old GUI target; the acknowledged preset is
                        // authoritative until a subsequent intentional level edit.
                        monitor.borrow_and_update();
                        current_monitor = levels;
                        controller.set_monitor(levels);
                    }
                    // Any action held while an edit was in flight is consumed.
                    lease.update(*inputs.borrow_and_update(), false, Instant::now());
                    view.send_modify(|s| {
                        s.editing = false;
                        s.completed_edit = edit.id;
                        s.radios = radios.borrow().clone();
                        s.monitor = current_monitor;
                        if result.is_err() { s.problem = Problem::Radio; }
                    });
                },
                _ = ticker.tick() => (),
            }
        }
    };
    tokio::select! {
        biased;
        result = run => result.map(|_| ()).map_err(session_problem),
        result = drive => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_config(address: std::net::SocketAddr) -> Config {
        let mut config = Config::parse(
            &address.to_string(),
            "Fixture",
            "test".into(),
            "default".into(),
            "default".into(),
        )
        .unwrap();
        config.retry = true;
        config
    }
    fn test_intent() -> Intent {
        Intent {
            generation: 0,
            radio: None,
            at: Instant::now(),
            selected: 1,
        }
    }
    #[tokio::test]
    async fn network_recovery_has_three_retries_and_fresh_identities() {
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = test_config(listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut ids = std::collections::HashSet::new();
            for _ in 0..4 {
                let mut peer = BufReader::new(listener.accept().await.unwrap().0);
                let mut line = String::new();
                peer.read_line(&mut line).await.unwrap();
                let message: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert!(ids.insert(message["Client"]["ClientGuid"].as_str().unwrap().to_owned()));
                // Close during SYNC; no authentication or native device opening.
            }
            ids.len()
        });
        let (_input, inputs) = watch::channel(test_intent());
        let (_edit, edits) = mpsc::channel(1);
        let (_monitor, monitor) = watch::channel(DEFAULT_MONITOR);
        let (_master, master) = watch::channel(srs_toc::MasterLevels::default());
        let (_vox, vox) = watch::channel(srs_toc::VoxSettings::default());
        let (_tones, tones) = watch::channel(srs_toc::ToneSettings::default());
        let (_background, background_rx) = watch::channel(srs_toc::BackgroundNoise::default());
        let (_effects, effects_rx) = watch::channel(srs_toc::RadioEffectsSettings::default());
        let (_ambient, ambient_rx) = watch::channel(srs_toc::AmbientNoise::default());
        let (_recording, recording_rx) = watch::channel(srs_toc::RecordingSettings::default());
        let (edit_tx_test, _edit_rx_test) = mpsc::channel(1);
        let (dcs_selected_tx_test, _dcs_selected_tx_rx) = watch::channel(None);
        let (_dcs_linked_tx, dcs_linked_rx) = watch::channel(false);
        let (_dcs_selected_tx, dcs_selected_rx) = watch::channel(None);
        let (_dcs_unit_tx, dcs_unit_rx) = watch::channel(None);
        let (_dcs_ptt_tx, dcs_ptt_rx) = watch::channel(false);
        let (_dcs_hot_mic_tx, dcs_hot_mic_rx) = watch::channel(false);
        let (_dcs_ambient_tx, dcs_ambient_rx) = watch::channel(None);
        let (_dcs_simultaneous_tx, dcs_simultaneous_rx) = watch::channel(false);
        let (_dcs_transponder_tx, dcs_transponder_rx) = watch::channel(None);
        let (_dcs_intercom_tx, dcs_intercom_rx) = watch::channel(None);
        let (_dcs_control_tx, dcs_control_rx) = watch::channel(0);
        let (_client_presets_tx, client_presets_rx) = watch::channel((Vec::new(), 2));
        let (_ptt_delays_tx, ptt_delays_rx) = watch::channel((Duration::ZERO, Duration::ZERO));
        let (_control_forces_tx, control_forces_rx) =
            watch::channel((false, false, true, false, false));
        let (_connection_tone_tx, connection_tone_rx) = watch::channel(None);
        let (expansion_allowed_tx, _expansion_allowed_rx) = watch::channel(false);
        let (_dcs_position_tx, dcs_position_rx) = watch::channel(None);
        let (_dcs_name_tx, dcs_name_rx) = watch::channel(None);
        let (_dcs_suggestion_tx, dcs_suggestion_rx) = watch::channel(None);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (view, _) = watch::channel(Snapshot::default());
        let began = Instant::now();
        assert_eq!(
            reconnecting(
                config,
                inputs,
                edits,
                Watches {
                    monitor,
                    master,
                    vox,
                    tones,
                    dcs_linked: dcs_linked_rx,
                    dcs_selected: dcs_selected_rx,
                    dcs_unit: dcs_unit_rx,
                    dcs_ptt: dcs_ptt_rx,
                    dcs_hot_mic: dcs_hot_mic_rx,
                    dcs_ambient: dcs_ambient_rx,
                    dcs_simultaneous: dcs_simultaneous_rx,
                    dcs_transponder: dcs_transponder_rx,
                    dcs_transponder_tx: _dcs_transponder_tx,
                    dcs_simultaneous_tx: _dcs_simultaneous_tx,
                    dcs_intercom_channel: dcs_intercom_rx,
                    dcs_intercom_tx: _dcs_intercom_tx,
                    dcs_control: dcs_control_rx,
                    client_presets: client_presets_rx,
                    ptt_delays: ptt_delays_rx,
                    control_forces: control_forces_rx,
                    connection_tone: connection_tone_rx,
                    expansion_allowed_tx,
                    dcs_position: dcs_position_rx,
                    dcs_name: dcs_name_rx,
                    dcs_suggestion: dcs_suggestion_rx,
                    background: background_rx,
                    effects: effects_rx,
                    ambient: ambient_rx,
                    recording: recording_rx,
                    edit_tx: edit_tx_test,
                    dcs_selected_tx: dcs_selected_tx_test,
                    stop: stop_rx,
                },
                &view,
            )
            .await,
            Err(Problem::Network)
        );
        assert_eq!(server.await.unwrap(), 4);
        assert_eq!(view.borrow().retry_attempt, 3);
        assert!(began.elapsed() >= Duration::from_secs(7));
    }
    #[tokio::test]
    async fn authentication_rejection_does_not_retry_or_open_devices() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = test_config(listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut peer = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            peer.get_mut().write_all(b"{\"MsgType\":2,\"Version\":\"2.4.1.0\",\"Clients\":[],\"ServerSettings\":{\"EXTERNAL_AWACS_MODE\":\"true\"}}\n").await.unwrap();
            line.clear();
            peer.read_line(&mut line).await.unwrap();
            peer.get_mut()
                .write_all(b"{\"MsgType\":7,\"Client\":{\"Coalition\":0}}\n")
                .await
                .unwrap();
        });
        let (_input, inputs) = watch::channel(test_intent());
        let (_edit, edits) = mpsc::channel(1);
        let (_monitor, monitor) = watch::channel(DEFAULT_MONITOR);
        let (_master, master) = watch::channel(srs_toc::MasterLevels::default());
        let (_vox, vox) = watch::channel(srs_toc::VoxSettings::default());
        let (_tones, tones) = watch::channel(srs_toc::ToneSettings::default());
        let (_background, background_rx) = watch::channel(srs_toc::BackgroundNoise::default());
        let (_effects, effects_rx) = watch::channel(srs_toc::RadioEffectsSettings::default());
        let (_ambient, ambient_rx) = watch::channel(srs_toc::AmbientNoise::default());
        let (_recording, recording_rx) = watch::channel(srs_toc::RecordingSettings::default());
        let (edit_tx_test, _edit_rx_test) = mpsc::channel(1);
        let (dcs_selected_tx_test, _dcs_selected_tx_rx) = watch::channel(None);
        let (_dcs_linked_tx, dcs_linked_rx) = watch::channel(false);
        let (_dcs_selected_tx, dcs_selected_rx) = watch::channel(None);
        let (_dcs_unit_tx, dcs_unit_rx) = watch::channel(None);
        let (_dcs_ptt_tx, dcs_ptt_rx) = watch::channel(false);
        let (_dcs_hot_mic_tx, dcs_hot_mic_rx) = watch::channel(false);
        let (_dcs_ambient_tx, dcs_ambient_rx) = watch::channel(None);
        let (_dcs_simultaneous_tx, dcs_simultaneous_rx) = watch::channel(false);
        let (_dcs_transponder_tx, dcs_transponder_rx) = watch::channel(None);
        let (_dcs_intercom_tx, dcs_intercom_rx) = watch::channel(None);
        let (_dcs_control_tx, dcs_control_rx) = watch::channel(0);
        let (_client_presets_tx, client_presets_rx) = watch::channel((Vec::new(), 2));
        let (_ptt_delays_tx, ptt_delays_rx) = watch::channel((Duration::ZERO, Duration::ZERO));
        let (_control_forces_tx, control_forces_rx) =
            watch::channel((false, false, true, false, false));
        let (_connection_tone_tx, connection_tone_rx) = watch::channel(None);
        let (expansion_allowed_tx, _expansion_allowed_rx) = watch::channel(false);
        let (_dcs_position_tx, dcs_position_rx) = watch::channel(None);
        let (_dcs_name_tx, dcs_name_rx) = watch::channel(None);
        let (_dcs_suggestion_tx, dcs_suggestion_rx) = watch::channel(None);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (view, _) = watch::channel(Snapshot::default());
        assert_eq!(
            reconnecting(
                config,
                inputs,
                edits,
                Watches {
                    monitor,
                    master,
                    vox,
                    tones,
                    dcs_linked: dcs_linked_rx,
                    dcs_selected: dcs_selected_rx,
                    dcs_unit: dcs_unit_rx,
                    dcs_ptt: dcs_ptt_rx,
                    dcs_hot_mic: dcs_hot_mic_rx,
                    dcs_ambient: dcs_ambient_rx,
                    dcs_simultaneous: dcs_simultaneous_rx,
                    dcs_transponder: dcs_transponder_rx,
                    dcs_transponder_tx: _dcs_transponder_tx,
                    dcs_simultaneous_tx: _dcs_simultaneous_tx,
                    dcs_intercom_channel: dcs_intercom_rx,
                    dcs_intercom_tx: _dcs_intercom_tx,
                    dcs_control: dcs_control_rx,
                    client_presets: client_presets_rx,
                    ptt_delays: ptt_delays_rx,
                    control_forces: control_forces_rx,
                    connection_tone: connection_tone_rx,
                    expansion_allowed_tx,
                    dcs_position: dcs_position_rx,
                    dcs_name: dcs_name_rx,
                    dcs_suggestion: dcs_suggestion_rx,
                    background: background_rx,
                    effects: effects_rx,
                    ambient: ambient_rx,
                    recording: recording_rx,
                    edit_tx: edit_tx_test,
                    dcs_selected_tx: dcs_selected_tx_test,
                    stop: stop_rx,
                },
                &view,
            )
            .await,
            Err(Problem::Authenticate)
        );
        assert_eq!(view.borrow().retry_attempt, 0);
        server.await.unwrap();
    }
    #[test]
    fn cockpit_ptt_merges_into_lease_intent_without_local_ownership() {
        let now = Instant::now();
        let idle = Intent {
            generation: 7,
            radio: None,
            at: now,
            selected: 3,
        };
        // No cockpit press: local intent passes through untouched.
        let merged = effective_intent(idle, false, DCS_GENERATION_BASE + 1, Some(2), now);
        assert_eq!(merged.generation, 7);
        assert_eq!(merged.radio, None);
        // Cockpit press synthesizes a held intent on the cockpit slot.
        let merged = effective_intent(idle, true, DCS_GENERATION_BASE + 1, Some(2), now);
        assert_eq!(merged.generation, DCS_GENERATION_BASE + 1);
        assert_eq!(merged.radio, Some(2));
        assert_eq!(merged.selected, 2);
        assert_eq!(merged.at, now);
        // Without a cockpit selection, fall back to the UI selection.
        let merged = effective_intent(idle, true, DCS_GENERATION_BASE + 1, None, now);
        assert_eq!(merged.radio, Some(3));
        // A held local input always wins over the cockpit switch.
        let held = Intent {
            generation: 9,
            radio: Some(4),
            at: now,
            selected: 4,
        };
        let merged = effective_intent(held, true, DCS_GENERATION_BASE + 1, Some(2), now);
        assert_eq!(merged.generation, 9);
        assert_eq!(merged.radio, Some(4));
        // The merged intent drives the real lease: rise presses, the
        // same generation renews, and a stale timestamp releases.
        let mut lease = Lease::default();
        let press = effective_intent(idle, true, DCS_GENERATION_BASE + 1, Some(2), now);
        assert_eq!(lease.update(press, true, now), Update::Press(2));
        let renew = effective_intent(idle, true, DCS_GENERATION_BASE + 1, Some(2), now);
        assert_eq!(lease.update(renew, true, now), Update::Renew);
        let released = effective_intent(idle, false, DCS_GENERATION_BASE + 1, Some(2), now);
        assert_eq!(lease.update(released, true, now), Update::Release);
    }
    #[test]
    fn transmitter_resolution_is_policy_gated_and_roster_joined() {
        use srs_toc::observation::{POLICY_KEYS, PeerSummary, SessionDetails};
        use srs_toc::{SpeakerInfo, Status};
        let mut details = SessionDetails {
            clients: vec![PeerSummary {
                id: "GGGGGGGGGGGGGGGGGGGGGG".into(),
                name: "Ground".into(),
                coalition: Some(2),
            }],
            ..SessionDetails::default()
        };
        let status = Status {
            last_speaker: Some(SpeakerInfo {
                id: *b"GGGGGGGGGGGGGGGGGGGGGG",
                radio: 3,
                frequency_hz: 251_000_000,
            }),
            ..Status::default()
        };
        assert_eq!(
            resolve_transmitter(&details, &status),
            "",
            "policy unset hides"
        );
        let index = POLICY_KEYS
            .iter()
            .position(|key| *key == "SHOW_TRANSMITTER_NAME")
            .unwrap();
        details.policy[index] = Some(false);
        assert_eq!(
            resolve_transmitter(&details, &status),
            "",
            "policy false hides"
        );
        details.policy[index] = Some(true);
        assert_eq!(
            resolve_transmitter(&details, &status),
            "Ground · radio 3 · 251.000 MHz"
        );
        let mut per_radio = Status {
            ..Status::default()
        };
        per_radio.radio_speakers[3] = Some(SpeakerInfo {
            id: *b"GGGGGGGGGGGGGGGGGGGGGG",
            radio: 3,
            frequency_hz: 251_000_000,
        });
        let names = resolve_radio_transmitters(&details, &per_radio);
        assert_eq!(names[3], "Ground", "per-radio roster name");
        assert!(
            names[0].is_empty() && names[2].is_empty(),
            "silent slots empty"
        );
        details.policy[index] = Some(false);
        assert!(
            resolve_radio_transmitters(&details, &per_radio)[3].is_empty(),
            "per-radio names follow the same policy gate"
        );
        details.policy[index] = Some(true);
        details.clients.clear();
        assert_eq!(
            resolve_transmitter(&details, &status),
            "",
            "unknown speaker"
        );
        assert_eq!(
            resolve_transmitter(&details, &Status::default()),
            "",
            "no speaker heard"
        );
    }
    #[test]
    fn device_policy_and_protocol_errors_are_terminal() {
        assert_eq!(
            session_problem(srs_toc::Error::Interrupted),
            Problem::Device
        );
        assert_eq!(
            session_problem(srs_toc::Error::Device(srs_device::Error::Stopped)),
            Problem::Device
        );
        assert_eq!(
            session_problem(srs_toc::Error::Control(srs_client::Error::EamDisabled)),
            Problem::Authenticate
        );
        assert_eq!(
            session_problem(srs_toc::Error::Control(srs_client::Error::PolicyDenied)),
            Problem::Radio
        );
        assert_eq!(
            session_problem(srs_toc::Error::Control(srs_client::Error::InvalidMessage)),
            Problem::Session
        );
        assert_eq!(
            session_problem(srs_toc::Error::Control(srs_client::Error::Disconnected)),
            Problem::Network
        );
    }
    #[test]
    fn disconnect_cancels_pending_recovery_without_waiting_for_backoff() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = test_config(listener.local_addr().unwrap());
        let mut handle = Handle::start(config, test_intent()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        drop(peer);
        let deadline = Instant::now() + Duration::from_secs(3);
        while handle.view.borrow_and_update().retry_attempt == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let began = Instant::now();
        handle.stop();
        drop(handle);
        assert!(began.elapsed() < Duration::from_millis(500));
    }
    #[test]
    fn configuration_rejects_invalid_values_without_opening_devices_or_network() {
        assert!(
            Config::parse(
                "127.0.0.1:5002",
                "TOC",
                "".into(),
                "default".into(),
                "default".into()
            )
            .is_ok()
        );
        for address in ["127.0.0.1:0", "0.0.0.0:5002", "224.0.0.1:5002"] {
            assert!(
                Config::parse(
                    address,
                    "TOC",
                    "".into(),
                    "default".into(),
                    "default".into()
                )
                .is_err()
            );
        }
        for value in ["NaN", "inf", "-1", "0", "10001", "251,5"] {
            assert!(frequency(value).is_err());
        }
        assert_eq!(frequency("251.125").ok(), Some(251_125_000.0));
    }
    #[test]
    fn cancellation_joins_connection_worker() {
        // Loopback address: cancellation is signalled immediately;
        // this test needs no listener and never reaches audio setup.
        let config = Config::parse(
            "127.0.0.1:1",
            "TEST",
            "".into(),
            "default".into(),
            "default".into(),
        )
        .ok()
        .unwrap();
        let handle = Handle::start(
            config,
            Intent {
                generation: 0,
                radio: None,
                at: Instant::now(),
                selected: 1,
            },
        )
        .ok()
        .unwrap();
        handle.stop();
        drop(handle);
    }
}
