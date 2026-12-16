#![forbid(unsafe_code)]
//! Versioned user configuration. No passwords, session identity or input state.
//! All disk I/O runs on one owned worker; writes replace atomically under a
//! nonblocking sidecar lock and reject changes made by another application.
use crate::session::{Config, Problem};
use serde::{Deserialize, Serialize};
use srs_client::receive::{DEFAULT_MONITOR, Monitor, RadioLevel};
use srs_client::{RADIO_COUNT, Radio, disabled_radios};
use srs_protocol::voice::Modulation;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender},
    thread::JoinHandle,
};
const MAX_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: usize = 32;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub name: String,
    pub address: String,
    pub callsign: String,
    pub input: String,
    pub output: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Off,
    Am,
    Fm,
}
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Route {
    Both,
    Left,
    Right,
}
impl Route {
    /// Legacy discrete routing maps to pan extremes/center.
    fn pan(self) -> i16 {
        match self {
            Route::Both => 0,
            Route::Left => -100,
            Route::Right => 100,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRoutingRadio {
    routing: Route,
    name: String,
    frequency_hz: f64,
    guard_hz: f64,
    mode: Mode,
    key: Option<u8>,
    volume: u8,
    muted: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetRadio {
    pan: i16,
    name: String,
    frequency_hz: f64,
    guard_hz: f64,
    mode: Mode,
    key: Option<u8>,
    volume: u8,
    muted: bool,
    /// Simultaneous-transmission member flag (local-only).
    simul: bool,
    /// Receive-only flag (local-only).
    rx_only: bool,
}
impl PresetRadio {
    fn valid(&self) -> bool {
        label(&self.name, 64, true)
            && self.frequency_hz.is_finite()
            && self.guard_hz.is_finite()
            && (matches!(self.mode, Mode::Off) && self.frequency_hz == 1.0
                || (10_001.0..=10e9).contains(&self.frequency_hz))
            && (self.guard_hz == 1.0 || (10_001.0..=10e9).contains(&self.guard_hz))
            && self.key != Some(0)
            && self.volume <= 100
            && (-100..=100).contains(&self.pan)
    }
}
impl From<LegacyRoutingRadio> for PresetRadio {
    fn from(old: LegacyRoutingRadio) -> Self {
        Self {
            pan: old.routing.pan(),
            name: old.name,
            frequency_hz: old.frequency_hz,
            guard_hz: old.guard_hz,
            mode: old.mode,
            key: old.key,
            volume: old.volume,
            muted: old.muted,
            simul: false,
            rx_only: false,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRoutingPreset {
    name: String,
    selected: usize,
    radios: [LegacyRoutingRadio; 10],
}
impl From<LegacyRoutingPreset> for Preset {
    fn from(old: LegacyRoutingPreset) -> Self {
        Self {
            name: old.name,
            selected: old.selected,
            radios: old.radios.map(Into::into),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPresetRadioV3 {
    pan: i16,
    name: String,
    frequency_hz: f64,
    guard_hz: f64,
    mode: Mode,
    key: Option<u8>,
    volume: u8,
    muted: bool,
}
impl From<LegacyPresetRadioV3> for PresetRadio {
    fn from(old: LegacyPresetRadioV3) -> Self {
        Self {
            pan: old.pan,
            name: old.name,
            frequency_hz: old.frequency_hz,
            guard_hz: old.guard_hz,
            mode: old.mode,
            key: old.key,
            volume: old.volume,
            muted: old.muted,
            simul: false,
            rx_only: false,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPresetV3 {
    name: String,
    selected: usize,
    radios: [LegacyPresetRadioV3; 10],
}
impl From<LegacyPresetV3> for Preset {
    fn from(old: LegacyPresetV3) -> Self {
        Self {
            name: old.name,
            selected: old.selected,
            radios: old.radios.map(Into::into),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub name: String,
    pub selected: usize,
    radios: [PresetRadio; 10],
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preferences {
    pub ptt_key: u8,
    pub background_mode: u8,
    pub background_key: u8,
    pub background_modifiers: u8,
    /// Optional background intercom chord key (0 = none, else
    /// 1..=12 F-key) routing holds to the intercom radio.
    pub background_intercom_key: u8,
    pub background_intercom_modifiers: u8,
    pub joystick_guid: String,
    pub joystick_button: u8,
    /// Optional joystick modifier button (255 = none): held with
    /// the PTT button it routes transmission to the intercom.
    pub joystick_modifier_button: u8,
    /// Optional joystick axis PTT trigger (255 = none): held
    /// while the axis exceeds +0.5, ORed with the button.
    pub joystick_axis: u8,
    /// Optional joystick POV center-switch PTT trigger
    /// (255 = none): otherwise `hat * 8 + direction`, where
    /// direction indexes [Up, Right, Down, Left, UpRight,
    /// DownRight, DownLeft, UpLeft] (SDL hat bitmask order).
    /// Held while the hat reports that direction, ORed with the
    /// button/axis.
    pub joystick_pov: u8,
    /// Preset-channel source selection (upstream
    /// `ServerPresetConfiguration` ordinals): 0 = server only if
    /// set, 1 = client only, 2 = both client-first (default).
    pub server_preset_selection: u8,
    /// PTT start-delay inhibit in milliseconds (0/500/1000,
    /// upstream `PTTStartDelay` choices).
    pub ptt_start_delay_ms: u16,
    /// PTT release-delay hang in milliseconds (0/500/1000,
    /// upstream `PTTReleaseDelay` choices).
    pub ptt_release_delay_ms: u16,
    /// Show the last transmitter's name in the footer when the
    /// server allows it (upstream `ShowTransmitterName`, default
    /// on; the server `SHOW_TRANSMITTER_NAME` gate still applies).
    pub show_transmitter_name: bool,
    /// Auto-connect to DCS-suggested servers while disconnected
    /// (upstream `AutoConnect`, default on).
    pub auto_connect: bool,
    /// Prompt before switching servers on a DCS suggestion while
    /// connected elsewhere (upstream
    /// `AutoConnectMismatchPrompt`, default on).
    pub auto_connect_mismatch_prompt: bool,
    /// Light UI theme (default dark).
    pub light_theme: bool,
    /// Last connected server address (upstream `LastServer`;
    /// empty = none recorded yet).
    pub last_server: String,
    /// Always treat the cockpit radio-switch control as HOTAS
    /// (upstream `AlwaysAllowHotasControls`, default off).
    pub always_allow_hotas_controls: bool,
    /// Always allow overlay transponder control unless disabled
    /// (upstream `AlwaysAllowTransponderOverlay`, default off).
    pub always_allow_transponder_overlay: bool,
    /// Allow cockpit-PTT transmission (upstream `AllowDCSPTT`,
    /// default on).
    pub allow_dcs_ptt: bool,
    /// Rotary-style frequency increments: steps up to 1 MHz roll
    /// the stepped digit over instead of carrying (upstream
    /// `RotaryStyleIncrement`, default off).
    pub rotary_style_increment: bool,
    /// NATO hum volume percent (0..=200, upstream
    /// `NATOToneVolume` role; 100 = measured level).
    pub nato_tone_volume: u16,
    /// HAVEQUICK click volume percent (0..=200, upstream
    /// `HQToneVolume` role; 100 = measured level).
    pub havequick_tone_volume: u16,
    /// Enable instructor linking locally (upstream profile
    /// `InstructorMode`, default off; the server
    /// `ALLOW_INSTRUCTOR_MODE` policy must also allow it).
    pub instructor_mode_enabled: bool,
    /// Last intercom seat channel (upstream `IntercomChannel`
    /// profile setting; 0 = none selected yet).
    pub intercom_channel: u32,
    /// Disable expansion radios even when the server allows them
    /// (upstream `DisableExpansionRadios`, default off).
    pub disable_expansion_radios: bool,
    /// Overlay window opacity percent (10..=100, upstream
    /// `RadioOpacity` window setting; 100 = opaque).
    pub radio_opacity: u16,
    /// Play connection/disconnection cue sounds (upstream
    /// `PlayConnectionSounds`, default on).
    pub play_connection_sounds: bool,
    /// Start the main window minimized (upstream
    /// `StartMinimised`, default off).
    pub start_minimised: bool,
    /// Minimise to tray instead of the taskbar when minimised
    /// (upstream `MinimiseToTray`, default off).
    pub minimise_to_tray: bool,
    /// Disconnect after this many seconds without a control
    /// send (upstream `IdleTimeOut`, default 600).
    pub idle_timeout_secs: u32,
    /// Show the compact always-on-top radio overlay window.
    pub overlay_enabled: bool,
    /// Overlay window position in physical pixels (None = default placement).
    pub overlay_x: Option<i32>,
    pub overlay_y: Option<i32>,
    /// Overlay window size in physical pixels (None = default size).
    pub overlay_w: Option<u32>,
    pub overlay_h: Option<u32>,
    /// Main window position/size in physical pixels (None = default).
    pub main_x: Option<i32>,
    pub main_y: Option<i32>,
    pub main_w: Option<u32>,
    pub main_h: Option<u32>,
    /// Recording destination override (empty = profile-adjacent
    /// `recordings/` default).
    pub recording_dir: String,
    /// Master microphone gain percent (100 = unity, max 200).
    pub mic_gain: u16,
    /// Master output gain percent (100 = unity, max 200).
    pub output_gain: u16,
    /// Master stereo balance (-100 = full left .. 100 = full right).
    pub balance: i16,
    /// Voice-activated transmission enabled.
    pub vox_enabled: bool,
    /// VOX RMS threshold in dBFS (-60..=-10).
    pub vox_threshold_db: i8,
    /// VOX hold time in milliseconds after the last loud frame (0..=3000).
    pub vox_hold_ms: u16,
    /// Receive automatic gain control enabled.
    pub rx_agc_enabled: bool,
    /// AGC target RMS level in dBFS (-24..=-3).
    pub agc_target_db: i8,
    /// Microphone noise gate enabled.
    pub denoise_enabled: bool,
    /// Gate attenuation in dB (-60..=0).
    pub denoise_attenuation_db: i8,
    /// Apply the server's EAM radio preset at login when offered
    /// (upstream profile default is true).
    pub allow_server_eam_preset: bool,
    /// Foreground keyboard bindings for selection/adjustment actions
    /// (index order in `default_bindings`); `None` = unbound.
    pub bindings: [Option<KeyBinding>; BINDING_COUNT],
    /// Local cue-tone toggles as a bitfield (see
    /// `srs_toc::ToneSettings::from_bits`); 0 = all tones off.
    pub tone_effects: u8,
    /// Listen on loopback UDP for DCS Lua Export cockpit radio state
    /// (applied on connect; requires the DCS Export script).
    pub dcs_enabled: bool,
    /// Synthesized background noise under reception.
    pub background_noise_enabled: bool,
    /// V/UHF background-noise gain offset in dB (-40..=20).
    pub noise_gain_db: i8,
    /// HF background-noise gain offset in dB (-40..=20).
    pub hf_noise_gain_db: i8,
    /// Per-model radio effects wet amount percent (0 = bypass).
    pub effects_amount: u8,
    /// Encrypted receptions use the CVSD effects chain.
    pub effects_encryption: bool,
    /// Record received mixdown segments to per-radio WAV files.
    pub recording_enabled: bool,
    /// Advertise consent for others to record our transmissions.
    pub recording_allow_me: bool,
    /// Substitute a tone for non-consenting speakers in recordings.
    pub recording_disallowed_tone: bool,
    /// Synthesized cockpit ambient noise under reception.
    pub ambient_enabled: bool,
    /// Ambient noise also on intercom receptions.
    pub ambient_intercom_enabled: bool,
    /// Ambient volume percent (0..=100).
    pub ambient_volume: u8,
    /// Single-file mixdown instead of per-radio recording files.
    pub recording_mixdown: bool,
    /// Container format: false = WAV, true = Ogg/Opus recordings.
    pub recording_opus: bool,
    /// MP3 recording format selected (schema v55; mutually
    /// exclusive with `recording_opus` in the UI, MP3 wins if a
    /// hand-edited file sets both).
    pub recording_mp3: bool,
    /// UI language choice: 0 = system default, 1 = English,
    /// 2 = Deutsch (schema v56).
    pub language: u8,
    /// Opus recording bitrate in kbit/s (16..=256).
    pub recording_bitrate_kbps: u16,
    /// Separate recording file per speaker (ignored in mixdown).
    pub recording_per_speaker: bool,
}

impl Preferences {
    fn bindings_valid(&self) -> bool {
        bindings_table_valid(&self.bindings)
    }
}
fn bindings_table_valid(bindings: &[Option<KeyBinding>; BINDING_COUNT]) -> bool {
    let bound: Vec<KeyBinding> = bindings.iter().flatten().copied().collect();
    bound.iter().all(|b| b.valid())
        && (0..bound.len()).all(|i| (i + 1..bound.len()).all(|j| bound[i] != bound[j]))
}

/// A named snapshot of the input-related preferences (upstream
/// input-profile role, `ProfileSettingsStore` at d01f540c, scoped
/// here to the binding surface: foreground PTT key, background
/// keyboard/joystick bindings and the capturable action table).
/// Applying a profile copies these fields into the working
/// preferences; Save controls persists them. Profiles saved by
/// current builds also carry a full settings snapshot whose
/// profile-settings subset (upstream `ProfileSettingsStore` keys:
/// effects/tones/noise/ambient, PTT delays, forces, preset
/// selection, instructor, intercom seat) rides along on apply;
/// global fields (devices, geometry, theme, recording paths,
/// last server) are never taken from the snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingProfile {
    pub name: String,
    pub ptt_key: u8,
    pub background_mode: u8,
    pub background_key: u8,
    pub background_modifiers: u8,
    pub background_intercom_key: u8,
    pub background_intercom_modifiers: u8,
    pub joystick_guid: String,
    pub joystick_button: u8,
    pub joystick_modifier_button: u8,
    pub joystick_axis: u8,
    pub joystick_pov: u8,
    pub bindings: [Option<KeyBinding>; BINDING_COUNT],
    /// Full preferences snapshot captured at save time (v53+;
    /// `None` for binding-only profiles from older builds — the
    /// missing field defaults so pre-v53 files decode).
    #[serde(default)]
    pub settings: Option<Box<Preferences>>,
    /// Per-radio channel snapshot (upstream `Radio1Channel`...
    /// `Radio10Channel` profile keys; v54+). Captured alongside
    /// the settings snapshot; applying restores the radios and
    /// their receive levels through the preset path, keeping the
    /// current selection. `None` for older profiles.
    #[serde(default)]
    pub radios: Option<[PresetRadio; 10]>,
}
impl BindingProfile {
    pub fn new(name: &str, prefs: &Preferences) -> Result<Self, Problem> {
        if !label(name.trim(), 64, false) {
            return Err(Problem::Profile);
        }
        Ok(Self {
            name: name.trim().into(),
            ptt_key: prefs.ptt_key,
            background_mode: prefs.background_mode,
            background_key: prefs.background_key,
            background_modifiers: prefs.background_modifiers,
            background_intercom_key: prefs.background_intercom_key,
            background_intercom_modifiers: prefs.background_intercom_modifiers,
            joystick_guid: prefs.joystick_guid.clone(),
            joystick_button: prefs.joystick_button,
            joystick_modifier_button: prefs.joystick_modifier_button,
            joystick_axis: prefs.joystick_axis,
            joystick_pov: prefs.joystick_pov,
            bindings: prefs.bindings,
            settings: Some(Box::new(prefs.clone())),
            radios: None,
        })
    }
    /// Capture the current radios (with receive levels) as the
    /// profile's channel snapshot, through the same conversion
    /// and validation as named presets.
    pub fn capture_radios(
        &mut self,
        radios: &[Radio; RADIO_COUNT],
        monitor: &Monitor,
    ) -> Result<(), Problem> {
        let preset = Preset::new(&self.name, 1, radios, monitor)?;
        self.radios = Some(preset.radios);
        Ok(())
    }
    fn as_preset(&self) -> Option<Preset> {
        self.radios.as_ref().map(|radios| Preset {
            name: self.name.clone(),
            selected: 1,
            radios: radios.clone(),
        })
    }
    /// Captured radios converted for the validated edit path
    /// (selection is not part of the snapshot and stays put).
    pub fn profile_radios(&self) -> Option<[Radio; RADIO_COUNT]> {
        self.as_preset().map(|preset| preset.radios())
    }
    /// Captured receive levels for the edit path.
    pub fn profile_monitor(&self) -> Option<Monitor> {
        self.as_preset().and_then(|preset| preset.monitor().ok())
    }
    /// Copy this profile's input fields into working preferences.
    /// When a settings snapshot is present, the profile-settings
    /// subset is restored first (binding fields below then win
    /// for the input surface); global fields keep their current
    /// working values.
    pub fn apply_to(&self, prefs: &mut Preferences) {
        if let Some(s) = &self.settings {
            prefs.effects_amount = s.effects_amount;
            prefs.effects_encryption = s.effects_encryption;
            prefs.tone_effects = s.tone_effects;
            prefs.nato_tone_volume = s.nato_tone_volume;
            prefs.havequick_tone_volume = s.havequick_tone_volume;
            prefs.background_noise_enabled = s.background_noise_enabled;
            prefs.noise_gain_db = s.noise_gain_db;
            prefs.hf_noise_gain_db = s.hf_noise_gain_db;
            prefs.ambient_enabled = s.ambient_enabled;
            prefs.ambient_intercom_enabled = s.ambient_intercom_enabled;
            prefs.ambient_volume = s.ambient_volume;
            prefs.ptt_start_delay_ms = s.ptt_start_delay_ms;
            prefs.ptt_release_delay_ms = s.ptt_release_delay_ms;
            prefs.rotary_style_increment = s.rotary_style_increment;
            prefs.disable_expansion_radios = s.disable_expansion_radios;
            prefs.server_preset_selection = s.server_preset_selection;
            prefs.allow_server_eam_preset = s.allow_server_eam_preset;
            prefs.instructor_mode_enabled = s.instructor_mode_enabled;
            prefs.always_allow_hotas_controls = s.always_allow_hotas_controls;
            prefs.always_allow_transponder_overlay = s.always_allow_transponder_overlay;
            prefs.allow_dcs_ptt = s.allow_dcs_ptt;
            prefs.intercom_channel = s.intercom_channel;
        }
        prefs.ptt_key = self.ptt_key;
        prefs.background_mode = self.background_mode;
        prefs.background_key = self.background_key;
        prefs.background_modifiers = self.background_modifiers;
        prefs.background_intercom_key = self.background_intercom_key;
        prefs.background_intercom_modifiers = self.background_intercom_modifiers;
        prefs.joystick_guid.clone_from(&self.joystick_guid);
        prefs.joystick_button = self.joystick_button;
        prefs.joystick_modifier_button = self.joystick_modifier_button;
        prefs.joystick_axis = self.joystick_axis;
        prefs.joystick_pov = self.joystick_pov;
        prefs.bindings = self.bindings;
    }
    fn valid(&self) -> bool {
        label(&self.name, 64, false)
            && self.ptt_key <= 12
            && self.background_mode <= 2
            && (1..=12).contains(&self.background_key)
            && self.background_modifiers < 16
            && (self.background_intercom_key == 0
                || (1..=12).contains(&self.background_intercom_key))
            && self.background_intercom_modifiers < 16
            && (self.background_intercom_key == 0
                || (
                    self.background_intercom_key,
                    self.background_intercom_modifiers,
                ) != (self.background_key, self.background_modifiers))
            && self.joystick_button < 128
            && (self.joystick_modifier_button == 255 || self.joystick_modifier_button < 128)
            && (self.joystick_axis == 255 || self.joystick_axis < 128)
            && (self.joystick_pov == 255 || self.joystick_pov < 128)
            && (self.joystick_guid.is_empty()
                || (self.joystick_guid.len() == 32
                    && self.joystick_guid.bytes().all(|b| b.is_ascii_hexdigit())))
            && bindings_table_valid(&self.bindings)
            && self
                .radios
                .as_ref()
                .is_none_or(|radios| radios.iter().all(PresetRadio::valid))
            && self.settings.as_ref().is_none_or(|s| {
                s.ptt_start_delay_ms <= 1000
                    && s.ptt_release_delay_ms <= 1000
                    && s.nato_tone_volume <= 200
                    && s.havequick_tone_volume <= 200
                    && s.effects_amount <= 100
                    && s.ambient_volume <= 100
                    && s.idle_timeout_secs <= 86_400
            })
    }
}
pub const MAX_BINDING_PROFILES: usize = 32;

/// Number of capturable foreground actions (next/prev, five frequency
/// magnitudes up/down, guard, encryption toggle, key up/down).
pub const BINDING_COUNT: usize = 21;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BindingKey {
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Function(u8),
    Char(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBinding {
    pub key: BindingKey,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}
impl KeyBinding {
    /// Stored bindings must require Ctrl or Alt so plain typing and Tab
    /// traversal can never be captured away from text fields.
    pub fn valid(&self) -> bool {
        (self.ctrl || self.alt)
            && match self.key {
                BindingKey::Function(n) => (1..=12).contains(&n),
                BindingKey::Char(b) => b.is_ascii_graphic() && !b.is_ascii_whitespace(),
                _ => true,
            }
    }
}
fn binding(key: BindingKey, ctrl: bool, shift: bool, alt: bool) -> Option<KeyBinding> {
    Some(KeyBinding {
        key,
        ctrl,
        shift,
        alt,
    })
}
/// Defaults preserve the pre-capture fixed chords exactly.
pub fn default_bindings() -> [Option<KeyBinding>; BINDING_COUNT] {
    use BindingKey as K;
    [
        binding(K::PageDown, true, false, false),
        binding(K::PageUp, true, false, false),
        binding(K::PageUp, true, true, true),
        binding(K::PageUp, true, false, true),
        binding(K::PageUp, false, false, true),
        binding(K::PageUp, false, true, true),
        binding(K::PageUp, true, true, false),
        binding(K::PageDown, true, true, true),
        binding(K::PageDown, true, false, true),
        binding(K::PageDown, false, false, true),
        binding(K::PageDown, false, true, true),
        binding(K::PageDown, true, true, false),
        binding(K::Char(b'g'), true, false, false),
        binding(K::Char(b'e'), true, false, false),
        binding(K::Char(b'e'), true, true, false),
        binding(K::Char(b'e'), true, false, true),
        None, // Volume up: unbound by default
        None, // Volume down: unbound by default
        None, // Intercom PTT: unbound by default
        None, // Channel up: unbound by default
        None, // Channel down: unbound by default
    ]
}
/// Copy a legacy 16-action binding table into the current
/// 18-action table (the volume actions start unbound).
fn pad_bindings<const N: usize>(
    legacy: [Option<KeyBinding>; N],
) -> [Option<KeyBinding>; BINDING_COUNT] {
    let mut bindings = [None; BINDING_COUNT];
    let count = N.min(BINDING_COUNT);
    bindings[..count].copy_from_slice(&legacy[..count]);
    bindings
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            ptt_key: 8,
            background_mode: 0,
            background_key: 8,
            background_modifiers: 0,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: String::new(),
            joystick_button: 0,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: 100,
            output_gain: 100,
            balance: 0,
            vox_enabled: false,
            vox_threshold_db: -45,
            vox_hold_ms: 300,
            rx_agc_enabled: false,
            agc_target_db: -7,
            denoise_enabled: false,
            denoise_attenuation_db: -30,
            allow_server_eam_preset: true,
            bindings: default_bindings(),
            tone_effects: 0,
            dcs_enabled: false,
            background_noise_enabled: false,
            noise_gain_db: 0,
            hf_noise_gain_db: 0,
            effects_amount: 0,
            effects_encryption: true,
            recording_enabled: false,
            recording_allow_me: false,
            recording_disallowed_tone: false,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Data {
    version: u32,
    pub servers: Vec<Server>,
    pub presets: Vec<Preset>,
    pub preferences: Preferences,
    pub binding_profiles: Vec<BindingProfile>,
}
impl Default for Data {
    fn default() -> Self {
        Self {
            version: 56,
            servers: vec![],
            presets: vec![],
            preferences: Preferences::default(),
            binding_profiles: vec![],
        }
    }
}
fn label(value: &str, max: usize, empty: bool) -> bool {
    (empty || !value.trim().is_empty())
        && value.len() <= max
        && !value.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
}
impl Server {
    pub fn new(name: &str, config: &Config) -> Result<Self, Problem> {
        if !label(name.trim(), 64, false) {
            return Err(Problem::Profile);
        }
        Ok(Self {
            name: name.trim().into(),
            address: config.address.to_string(),
            callsign: config.callsign.clone(),
            input: config.input.clone(),
            output: config.output.clone(),
        })
    }
    fn valid(&self) -> bool {
        label(&self.name, 64, false)
            && label(&self.input, 1024, false)
            && label(&self.output, 1024, false)
            && Config::parse(
                &self.address,
                &self.callsign,
                String::new(),
                self.input.clone(),
                self.output.clone(),
            )
            .is_ok()
    }
}
impl Preset {
    pub fn new(
        name: &str,
        selected: usize,
        radios: &[Radio; RADIO_COUNT],
        monitor: &Monitor,
    ) -> Result<Self, Problem> {
        let preset = Self {
            name: name.trim().into(),
            selected,
            radios: std::array::from_fn(|index| {
                let r = &radios[index + 1];
                PresetRadio {
                    pan: monitor[index + 1].pan(),
                    name: r.name.clone(),
                    frequency_hz: r.frequency_hz,
                    guard_hz: r.guard_hz,
                    mode: if r.modulation == Modulation::AM {
                        Mode::Am
                    } else if r.modulation == Modulation::FM {
                        Mode::Fm
                    } else {
                        Mode::Off
                    },
                    key: r.encryption_key,
                    volume: monitor[index + 1].percent(),
                    muted: monitor[index + 1].muted(),
                    simul: r.simul,
                    rx_only: r.rx_only,
                }
            }),
        };
        if !preset.valid()
            || radios[1..].iter().any(|r| {
                !matches!(
                    r.modulation,
                    Modulation::AM | Modulation::FM | Modulation::DISABLED
                ) || r.retransmit
                    || r.intercom_unit_id != 0
            })
        {
            return Err(Problem::Profile);
        }
        Ok(preset)
    }
    fn valid(&self) -> bool {
        label(&self.name, 64, false)
            && (1..=10).contains(&self.selected)
            && self.radios.iter().all(|r| {
                label(&r.name, 64, true)
                    && r.frequency_hz.is_finite()
                    && r.guard_hz.is_finite()
                    && (matches!(r.mode, Mode::Off) && r.frequency_hz == 1.0
                        || (10_001.0..=10e9).contains(&r.frequency_hz))
                    && (r.guard_hz == 1.0 || (10_001.0..=10e9).contains(&r.guard_hz))
                    && r.key != Some(0)
                    && r.volume <= 100
                    && (-100..=100).contains(&r.pan)
            })
    }
    pub fn monitor(&self) -> Result<Monitor, Problem> {
        let mut monitor = DEFAULT_MONITOR;
        for (out, radio) in monitor[1..].iter_mut().zip(&self.radios) {
            *out = RadioLevel::new(radio.volume, radio.muted)
                .ok_or(Problem::Profile)?
                .with_pan(radio.pan);
        }
        Ok(monitor)
    }
    pub fn radios(&self) -> [Radio; RADIO_COUNT] {
        let mut radios = disabled_radios();
        for (out, r) in radios[1..].iter_mut().zip(&self.radios) {
            *out = Radio {
                name: r.name.clone(),
                frequency_hz: r.frequency_hz,
                guard_hz: r.guard_hz,
                modulation: match r.mode {
                    Mode::Off => Modulation::DISABLED,
                    Mode::Am => Modulation::AM,
                    Mode::Fm => Modulation::FM,
                },
                encryption_key: r.key,
                simul: r.simul,
                rx_only: r.rx_only,
                ..Radio::default()
            };
        }
        radios
    }
}
impl Data {
    fn valid(&self) -> bool {
        fn unique<'a>(names: impl Iterator<Item = &'a str>) -> bool {
            let mut seen = std::collections::HashSet::new();
            names.into_iter().all(|name| seen.insert(name))
        }
        self.version == 56
            && self.preferences.ambient_volume <= 100
            && self.preferences.effects_amount <= 100
            && self.preferences.ptt_key <= 12
            && (-40..=20).contains(&self.preferences.noise_gain_db)
            && (-40..=20).contains(&self.preferences.hf_noise_gain_db)
            && self.preferences.bindings_valid()
            && (-24..=-3).contains(&self.preferences.agc_target_db)
            && (-60..=0).contains(&self.preferences.denoise_attenuation_db)
            && (-60..=-10).contains(&self.preferences.vox_threshold_db)
            && self.preferences.vox_hold_ms <= 3000
            && self.preferences.mic_gain <= 200
            && self.preferences.output_gain <= 200
            && (-100..=100).contains(&self.preferences.balance)
            && self.preferences.background_mode <= 2
            && (1..=12).contains(&self.preferences.background_key)
            && self.preferences.background_modifiers < 16
            && (self.preferences.background_intercom_key == 0
                || (1..=12).contains(&self.preferences.background_intercom_key))
            && self.preferences.background_intercom_modifiers < 16
            && (self.preferences.background_intercom_key == 0
                || (
                    self.preferences.background_intercom_key,
                    self.preferences.background_intercom_modifiers,
                ) != (
                    self.preferences.background_key,
                    self.preferences.background_modifiers,
                ))
            && self.preferences.joystick_button < 128
            && (self.preferences.joystick_modifier_button == 255
                || self.preferences.joystick_modifier_button < 128)
            && (self.preferences.joystick_axis == 255 || self.preferences.joystick_axis < 128)
            && (self.preferences.joystick_pov == 255 || self.preferences.joystick_pov < 128)
            && self.preferences.server_preset_selection <= 2
            && self.preferences.ptt_start_delay_ms <= 1000
            && self.preferences.ptt_release_delay_ms <= 1000
            && self.preferences.nato_tone_volume <= 200
            && self.preferences.havequick_tone_volume <= 200
            && (10..=100).contains(&self.preferences.radio_opacity)
            && self.preferences.idle_timeout_secs <= 86_400
            && (self.preferences.last_server.is_empty()
                || Config::parse(
                    &self.preferences.last_server,
                    "TOC",
                    String::new(),
                    "input".into(),
                    "output".into(),
                )
                .is_ok())
            && (self.preferences.joystick_guid.is_empty()
                || (self.preferences.joystick_guid.len() == 32
                    && self
                        .preferences
                        .joystick_guid
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit())))
            && self.servers.len() <= MAX_ENTRIES
            && self.presets.len() <= MAX_ENTRIES
            && self.servers.iter().all(Server::valid)
            && self.presets.iter().all(Preset::valid)
            && unique(self.servers.iter().map(|s| s.name.as_str()))
            && unique(self.presets.iter().map(|p| p.name.as_str()))
            && self.binding_profiles.len() <= MAX_BINDING_PROFILES
            && self.binding_profiles.iter().all(BindingProfile::valid)
            && unique(
                self.binding_profiles
                    .iter()
                    .map(|profile| profile.name.as_str()),
            )
    }
    pub fn save_server(&mut self, server: Server) -> Result<(), Problem> {
        if let Some(old) = self.servers.iter_mut().find(|s| s.name == server.name) {
            *old = server;
        } else if self.servers.len() < MAX_ENTRIES {
            self.servers.push(server);
        } else {
            return Err(Problem::Profile);
        }
        Ok(())
    }
    /// Duplicate the profile at `index` under a new name.
    pub fn copy_binding_profile(&mut self, index: usize, name: &str) -> Result<usize, Problem> {
        let mut copy = self
            .binding_profiles
            .get(index)
            .cloned()
            .ok_or(Problem::Profile)?;
        if !label(name.trim(), 64, false)
            || self
                .binding_profiles
                .iter()
                .any(|profile| profile.name == name.trim())
            || self.binding_profiles.len() >= MAX_BINDING_PROFILES
        {
            return Err(Problem::Profile);
        }
        copy.name = name.trim().into();
        self.binding_profiles.push(copy);
        Ok(self.binding_profiles.len() - 1)
    }
    /// Rename the profile at `index` (name must stay unique).
    pub fn rename_binding_profile(&mut self, index: usize, name: &str) -> Result<(), Problem> {
        if !label(name.trim(), 64, false)
            || self
                .binding_profiles
                .iter()
                .enumerate()
                .any(|(other, profile)| other != index && profile.name == name.trim())
        {
            return Err(Problem::Profile);
        }
        let profile = self
            .binding_profiles
            .get_mut(index)
            .ok_or(Problem::Profile)?;
        profile.name = name.trim().into();
        Ok(())
    }
    pub fn save_preset(&mut self, preset: Preset) -> Result<(), Problem> {
        if let Some(old) = self.presets.iter_mut().find(|p| p.name == preset.name) {
            *old = preset;
        } else if self.presets.len() < MAX_ENTRIES {
            self.presets.push(preset);
        } else {
            return Err(Problem::Profile);
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum StoreError {
    Io = 2,
    Invalid = 3,
    Conflict = 4,
    Busy = 5,
    NameConflict = 6,
    Exists = 7,
    Canceled = 8,
}
fn read(path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
    // Reject non-regular files before opening: `File::open` on a FIFO would
    // block the worker thread forever (e.g. a FIFO picked in a file dialog).
    match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => return Err(StoreError::Invalid),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(StoreError::Io),
    }
    match File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| StoreError::Io)?;
            if bytes.len() > MAX_BYTES {
                return Err(StoreError::Invalid);
            }
            Ok(Some(bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(StoreError::Io),
    }
}
// Keep the v1 wire types strict and separate: unknown/duplicate fields must
// still fail, and future additions to the current schema must not silently relax migration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRadio {
    name: String,
    frequency_hz: f64,
    guard_hz: f64,
    mode: Mode,
    key: Option<u8>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPreset {
    name: String,
    selected: usize,
    radios: [LegacyRadio; 10],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyData {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyPreset>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV2 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyMonitorPreset>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyMonitorRadio {
    name: String,
    frequency_hz: f64,
    guard_hz: f64,
    mode: Mode,
    key: Option<u8>,
    volume: u8,
    muted: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyMonitorPreset {
    name: String,
    selected: usize,
    radios: [LegacyMonitorRadio; 10],
}
impl From<LegacyMonitorPreset> for Preset {
    fn from(p: LegacyMonitorPreset) -> Self {
        Self {
            name: p.name,
            selected: p.selected,
            radios: p.radios.map(|r| PresetRadio {
                name: r.name,
                frequency_hz: r.frequency_hz,
                guard_hz: r.guard_hz,
                mode: r.mode,
                key: r.key,
                volume: r.volume,
                muted: r.muted,
                simul: false,
                rx_only: false,
                pan: 0,
            }),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV3 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyMonitorPreset>,
    preferences: LegacyPreferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPreferences {
    ptt_key: u8,
}
impl From<LegacyPreferences> for Preferences {
    fn from(old: LegacyPreferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV4 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyRoutingPreset>,
    preferences: LegacyPreferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV5 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyRoutingPreset>,
    preferences: LegacyV5Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV5Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
}
impl From<LegacyV5Preferences> for Preferences {
    fn from(old: LegacyV5Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV6 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyRoutingPreset>,
    preferences: LegacyV6Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV6Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
}
impl From<LegacyV6Preferences> for Preferences {
    fn from(old: LegacyV6Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV7 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyRoutingPreset>,
    preferences: LegacyV7Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV7Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
}
impl From<LegacyV7Preferences> for Preferences {
    fn from(old: LegacyV7Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV8 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyRoutingPreset>,
    preferences: LegacyV8Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV8Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
}
impl From<LegacyV8Preferences> for Preferences {
    fn from(old: LegacyV8Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV9 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<LegacyRoutingPreset>,
    preferences: LegacyV9Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV9Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
}
impl From<LegacyV9Preferences> for Preferences {
    fn from(old: LegacyV9Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV10 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV10Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV10Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
}
impl From<LegacyV10Preferences> for Preferences {
    fn from(old: LegacyV10Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV11 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV11Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV11Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
}
impl From<LegacyV11Preferences> for Preferences {
    fn from(old: LegacyV11Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            ..Self::default()
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV12 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV12Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV12Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
}
impl From<LegacyV12Preferences> for Preferences {
    fn from(old: LegacyV12Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: false,
            background_noise_enabled: false,
            noise_gain_db: 0,
            hf_noise_gain_db: 0,
            effects_amount: 0,
            effects_encryption: true,
            recording_enabled: false,
            recording_allow_me: false,
            recording_disallowed_tone: false,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV13 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV13Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV13Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
}
impl From<LegacyV13Preferences> for Preferences {
    fn from(old: LegacyV13Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: false,
            background_noise_enabled: false,
            noise_gain_db: 0,
            hf_noise_gain_db: 0,
            effects_amount: 0,
            effects_encryption: true,
            recording_enabled: false,
            recording_allow_me: false,
            recording_disallowed_tone: false,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV14 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV14Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV14Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
}
impl From<LegacyV14Preferences> for Preferences {
    fn from(old: LegacyV14Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: false,
            noise_gain_db: 0,
            hf_noise_gain_db: 0,
            effects_amount: 0,
            effects_encryption: true,
            recording_enabled: false,
            recording_allow_me: false,
            recording_disallowed_tone: false,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV15 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV15Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV15Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
}
impl From<LegacyV15Preferences> for Preferences {
    fn from(old: LegacyV15Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: 0,
            effects_encryption: true,
            recording_enabled: false,
            recording_allow_me: false,
            recording_disallowed_tone: false,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV16 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV16Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV16Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
}
impl From<LegacyV16Preferences> for Preferences {
    fn from(old: LegacyV16Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: false,
            recording_allow_me: false,
            recording_disallowed_tone: false,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV17 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV17Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV17Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
}
impl From<LegacyV17Preferences> for Preferences {
    fn from(old: LegacyV17Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: false,
            ambient_intercom_enabled: false,
            ambient_volume: 100,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV18 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV18Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV18Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
}
impl From<LegacyV18Preferences> for Preferences {
    fn from(old: LegacyV18Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: false,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV19 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV19Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV19Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
}
impl From<LegacyV19Preferences> for Preferences {
    fn from(old: LegacyV19Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: false,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV20 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV20Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV20Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 16],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
}
impl From<LegacyV20Preferences> for Preferences {
    fn from(old: LegacyV20Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV21 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV21Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV21Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 18],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
}
impl From<LegacyV21Preferences> for Preferences {
    fn from(old: LegacyV21Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV22 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV22Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV22Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
}
impl From<LegacyV22Preferences> for Preferences {
    fn from(old: LegacyV22Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: 64,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV23 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV23Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV23Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
}
impl From<LegacyV23Preferences> for Preferences {
    fn from(old: LegacyV23Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV24 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV24Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV24Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV24Preferences> for Preferences {
    fn from(old: LegacyV24Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: 255,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV25 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV25Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV25Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV25Preferences> for Preferences {
    fn from(old: LegacyV25Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: 255,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV26 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV26Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV26Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV26Preferences> for Preferences {
    fn from(old: LegacyV26Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: false,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV27 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV27Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV27Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    overlay_enabled: bool,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV27Preferences> for Preferences {
    fn from(old: LegacyV27Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: String::new(),
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV28 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV28Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV28Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    overlay_enabled: bool,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV28Preferences> for Preferences {
    fn from(old: LegacyV28Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: 0,
            background_intercom_modifiers: 0,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV29 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV29Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV29Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    overlay_enabled: bool,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV29Preferences> for Preferences {
    fn from(old: LegacyV29Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: None,
            overlay_y: None,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV30 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV30Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV30Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV30Preferences> for Preferences {
    fn from(old: LegacyV30Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: None,
            overlay_h: None,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV31 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV31Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV31Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV31Preferences> for Preferences {
    fn from(old: LegacyV31Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: None,
            main_y: None,
            main_w: None,
            main_h: None,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV32 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV32Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV32Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV32Preferences> for Preferences {
    fn from(old: LegacyV32Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: 255,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV33 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV33Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV33Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 19],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV33Preferences> for Preferences {
    fn from(old: LegacyV33Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV34 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV34Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV34Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV34Preferences> for Preferences {
    fn from(old: LegacyV34Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: 2,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV35 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV35Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV35Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV35Preferences> for Preferences {
    fn from(old: LegacyV35Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: 0,
            ptt_release_delay_ms: 0,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV36 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV36Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV36Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV36Preferences> for Preferences {
    fn from(old: LegacyV36Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: true,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV37 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV37Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV37Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV37Preferences> for Preferences {
    fn from(old: LegacyV37Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: true,
            auto_connect_mismatch_prompt: true,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV38 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV38Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV38Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV38Preferences> for Preferences {
    fn from(old: LegacyV38Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: false,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV39 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV39Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV39Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV39Preferences> for Preferences {
    fn from(old: LegacyV39Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: String::new(),
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV40 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    preferences: LegacyV40Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV40Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV40Preferences> for Preferences {
    fn from(old: LegacyV40Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV41 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV41Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV41Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV41Preferences> for Preferences {
    fn from(old: LegacyV41Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: false,
            always_allow_transponder_overlay: false,
            allow_dcs_ptt: true,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV42 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV42Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV42Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV42Preferences> for Preferences {
    fn from(old: LegacyV42Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: false,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV43 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV43Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV43Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV43Preferences> for Preferences {
    fn from(old: LegacyV43Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: 100,
            havequick_tone_volume: 100,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV44 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV44Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV44Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV44Preferences> for Preferences {
    fn from(old: LegacyV44Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: false,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV45 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV45Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV45Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV45Preferences> for Preferences {
    fn from(old: LegacyV45Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: 0,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV46 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV46Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV46Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV46Preferences> for Preferences {
    fn from(old: LegacyV46Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: false,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV47 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV47Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV47Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV47Preferences> for Preferences {
    fn from(old: LegacyV47Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: 100,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV48 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV48Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV48Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    radio_opacity: u16,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV48Preferences> for Preferences {
    fn from(old: LegacyV48Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: true,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV49 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV49Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV49Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    radio_opacity: u16,
    play_connection_sounds: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV49Preferences> for Preferences {
    fn from(old: LegacyV49Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: false,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV50 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV50Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV50Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    radio_opacity: u16,
    play_connection_sounds: bool,
    start_minimised: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV50Preferences> for Preferences {
    fn from(old: LegacyV50Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: old.start_minimised,
            minimise_to_tray: false,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV51 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV51Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV51Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    radio_opacity: u16,
    play_connection_sounds: bool,
    start_minimised: bool,
    minimise_to_tray: bool,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV51Preferences> for Preferences {
    fn from(old: LegacyV51Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: old.start_minimised,
            minimise_to_tray: old.minimise_to_tray,
            idle_timeout_secs: 600,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV52 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<LegacyBindingProfileV52>,
    preferences: LegacyV52Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV52Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    radio_opacity: u16,
    play_connection_sounds: bool,
    start_minimised: bool,
    minimise_to_tray: bool,
    idle_timeout_secs: u32,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV52Preferences> for Preferences {
    fn from(old: LegacyV52Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: old.start_minimised,
            minimise_to_tray: old.minimise_to_tray,
            idle_timeout_secs: old.idle_timeout_secs,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBindingProfileV52 {
    name: String,
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    bindings: [Option<KeyBinding>; BINDING_COUNT],
}
impl From<LegacyBindingProfileV52> for BindingProfile {
    fn from(old: LegacyBindingProfileV52) -> Self {
        Self {
            name: old.name,
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            bindings: old.bindings,
            settings: None,
            radios: None,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV53 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    #[serde(default)]
    binding_profiles: Vec<LegacyBindingProfileV53>,
    preferences: LegacyV53Preferences,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV53Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    server_preset_selection: u8,
    ptt_start_delay_ms: u16,
    ptt_release_delay_ms: u16,
    show_transmitter_name: bool,
    auto_connect: bool,
    auto_connect_mismatch_prompt: bool,
    light_theme: bool,
    last_server: String,
    always_allow_hotas_controls: bool,
    always_allow_transponder_overlay: bool,
    allow_dcs_ptt: bool,
    rotary_style_increment: bool,
    nato_tone_volume: u16,
    havequick_tone_volume: u16,
    instructor_mode_enabled: bool,
    intercom_channel: u32,
    disable_expansion_radios: bool,
    radio_opacity: u16,
    play_connection_sounds: bool,
    start_minimised: bool,
    minimise_to_tray: bool,
    idle_timeout_secs: u32,
    overlay_enabled: bool,
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    recording_dir: String,
    mic_gain: u16,
    output_gain: u16,
    balance: i16,
    vox_enabled: bool,
    vox_threshold_db: i8,
    vox_hold_ms: u16,
    rx_agc_enabled: bool,
    agc_target_db: i8,
    denoise_enabled: bool,
    denoise_attenuation_db: i8,
    allow_server_eam_preset: bool,
    bindings: [Option<KeyBinding>; 21],
    tone_effects: u8,
    dcs_enabled: bool,
    background_noise_enabled: bool,
    noise_gain_db: i8,
    hf_noise_gain_db: i8,
    effects_amount: u8,
    effects_encryption: bool,
    recording_enabled: bool,
    recording_allow_me: bool,
    recording_disallowed_tone: bool,
    ambient_enabled: bool,
    ambient_intercom_enabled: bool,
    ambient_volume: u8,
    recording_mixdown: bool,
    recording_opus: bool,
    recording_bitrate_kbps: u16,
    recording_per_speaker: bool,
}
impl From<LegacyV53Preferences> for Preferences {
    fn from(old: LegacyV53Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: old.start_minimised,
            minimise_to_tray: old.minimise_to_tray,
            idle_timeout_secs: old.idle_timeout_secs,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: pad_bindings(old.bindings),
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV54 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV54Preferences,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV54Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    /// Optional background intercom chord key (0 = none, else
    /// 1..=12 F-key) routing holds to the intercom radio.
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    /// Optional joystick modifier button (255 = none): held with
    /// the PTT button it routes transmission to the intercom.
    joystick_modifier_button: u8,
    /// Optional joystick axis PTT trigger (255 = none): held
    /// while the axis exceeds +0.5, ORed with the button.
    joystick_axis: u8,
    /// Optional joystick POV center-switch PTT trigger
    /// (255 = none): otherwise `hat * 8 + direction`, where
    /// direction indexes [Up, Right, Down, Left, UpRight,
    /// DownRight, DownLeft, UpLeft] (SDL hat bitmask order).
    /// Held while the hat reports that direction, ORed with the
    /// button/axis.
    joystick_pov: u8,
    /// Preset-channel source selection (upstream
    /// `ServerPresetConfiguration` ordinals): 0 = server only if
    /// set, 1 = client only, 2 = both client-first (default).
    server_preset_selection: u8,
    /// PTT start-delay inhibit in milliseconds (0/500/1000,
    /// upstream `PTTStartDelay` choices).
    ptt_start_delay_ms: u16,
    /// PTT release-delay hang in milliseconds (0/500/1000,
    /// upstream `PTTReleaseDelay` choices).
    ptt_release_delay_ms: u16,
    /// Show the last transmitter's name in the footer when the
    /// server allows it (upstream `ShowTransmitterName`, default
    /// on; the server `SHOW_TRANSMITTER_NAME` gate still applies).
    show_transmitter_name: bool,
    /// Auto-connect to DCS-suggested servers while disconnected
    /// (upstream `AutoConnect`, default on).
    auto_connect: bool,
    /// Prompt before switching servers on a DCS suggestion while
    /// connected elsewhere (upstream
    /// `AutoConnectMismatchPrompt`, default on).
    auto_connect_mismatch_prompt: bool,
    /// Light UI theme (default dark).
    light_theme: bool,
    /// Last connected server address (upstream `LastServer`;
    /// empty = none recorded yet).
    last_server: String,
    /// Always treat the cockpit radio-switch control as HOTAS
    /// (upstream `AlwaysAllowHotasControls`, default off).
    always_allow_hotas_controls: bool,
    /// Always allow overlay transponder control unless disabled
    /// (upstream `AlwaysAllowTransponderOverlay`, default off).
    always_allow_transponder_overlay: bool,
    /// Allow cockpit-PTT transmission (upstream `AllowDCSPTT`,
    /// default on).
    allow_dcs_ptt: bool,
    /// Rotary-style frequency increments: steps up to 1 MHz roll
    /// the stepped digit over instead of carrying (upstream
    /// `RotaryStyleIncrement`, default off).
    rotary_style_increment: bool,
    /// NATO hum volume percent (0..=200, upstream
    /// `NATOToneVolume` role; 100 = measured level).
    nato_tone_volume: u16,
    /// HAVEQUICK click volume percent (0..=200, upstream
    /// `HQToneVolume` role; 100 = measured level).
    havequick_tone_volume: u16,
    /// Enable instructor linking locally (upstream profile
    /// `InstructorMode`, default off; the server
    /// `ALLOW_INSTRUCTOR_MODE` policy must also allow it).
    instructor_mode_enabled: bool,
    /// Last intercom seat channel (upstream `IntercomChannel`
    /// profile setting; 0 = none selected yet).
    intercom_channel: u32,
    /// Disable expansion radios even when the server allows them
    /// (upstream `DisableExpansionRadios`, default off).
    disable_expansion_radios: bool,
    /// Overlay window opacity percent (10..=100, upstream
    /// `RadioOpacity` window setting; 100 = opaque).
    radio_opacity: u16,
    /// Play connection/disconnection cue sounds (upstream
    /// `PlayConnectionSounds`, default on).
    play_connection_sounds: bool,
    /// Start the main window minimized (upstream
    /// `StartMinimised`, default off).
    start_minimised: bool,
    /// Minimise to tray instead of the taskbar when minimised
    /// (upstream `MinimiseToTray`, default off).
    minimise_to_tray: bool,
    /// Disconnect after this many seconds without a control
    /// send (upstream `IdleTimeOut`, default 600).
    idle_timeout_secs: u32,
    /// Show the compact always-on-top radio overlay window.
    overlay_enabled: bool,
    /// Overlay window position in physical pixels (None = default placement).
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    /// Overlay window size in physical pixels (None = default size).
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    /// Main window position/size in physical pixels (None = default).
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    /// Recording destination override (empty = profile-adjacent
    /// `recordings/` default).
    recording_dir: String,
    /// Master microphone gain percent (100 = unity, max 200).
    mic_gain: u16,
    /// Master output gain percent (100 = unity, max 200).
    output_gain: u16,
    /// Master stereo balance (-100 = full left .. 100 = full right).
    balance: i16,
    /// Voice-activated transmission enabled.
    vox_enabled: bool,
    /// VOX RMS threshold in dBFS (-60..=-10).
    vox_threshold_db: i8,
    /// VOX hold time in milliseconds after the last loud frame (0..=3000).
    vox_hold_ms: u16,
    /// Receive automatic gain control enabled.
    rx_agc_enabled: bool,
    /// AGC target RMS level in dBFS (-24..=-3).
    agc_target_db: i8,
    /// Microphone noise gate enabled.
    denoise_enabled: bool,
    /// Gate attenuation in dB (-60..=0).
    denoise_attenuation_db: i8,
    /// Apply the server's EAM radio preset at login when offered
    /// (upstream profile default is true).
    allow_server_eam_preset: bool,
    /// Foreground keyboard bindings for selection/adjustment actions
    /// (index order in `default_bindings`); `None` = unbound.
    bindings: [Option<KeyBinding>; BINDING_COUNT],
    /// Local cue-tone toggles as a bitfield (see
    /// `srs_toc::ToneSettings::from_bits`); 0 = all tones off.
    tone_effects: u8,
    /// Listen on loopback UDP for DCS Lua Export cockpit radio state
    /// (applied on connect; requires the DCS Export script).
    dcs_enabled: bool,
    /// Synthesized background noise under reception.
    background_noise_enabled: bool,
    /// V/UHF background-noise gain offset in dB (-40..=20).
    noise_gain_db: i8,
    /// HF background-noise gain offset in dB (-40..=20).
    hf_noise_gain_db: i8,
    /// Per-model radio effects wet amount percent (0 = bypass).
    effects_amount: u8,
    /// Encrypted receptions use the CVSD effects chain.
    effects_encryption: bool,
    /// Record received mixdown segments to per-radio WAV files.
    recording_enabled: bool,
    /// Advertise consent for others to record our transmissions.
    recording_allow_me: bool,
    /// Substitute a tone for non-consenting speakers in recordings.
    recording_disallowed_tone: bool,
    /// Synthesized cockpit ambient noise under reception.
    ambient_enabled: bool,
    /// Ambient noise also on intercom receptions.
    ambient_intercom_enabled: bool,
    /// Ambient volume percent (0..=100).
    ambient_volume: u8,
    /// Single-file mixdown instead of per-radio recording files.
    recording_mixdown: bool,
    /// Container format: false = WAV, true = Ogg/Opus recordings.
    recording_opus: bool,
    /// Opus recording bitrate in kbit/s (16..=256).
    recording_bitrate_kbps: u16,
    /// Separate recording file per speaker (ignored in mixdown).
    recording_per_speaker: bool,
}

impl From<LegacyV54Preferences> for Preferences {
    fn from(old: LegacyV54Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: old.start_minimised,
            minimise_to_tray: old.minimise_to_tray,
            idle_timeout_secs: old.idle_timeout_secs,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: old.bindings,
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: false,
            language: 0,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV55 {
    version: u32,
    servers: Vec<Server>,
    presets: Vec<Preset>,
    binding_profiles: Vec<BindingProfile>,
    preferences: LegacyV55Preferences,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyV55Preferences {
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    /// Optional background intercom chord key (0 = none, else
    /// 1..=12 F-key) routing holds to the intercom radio.
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    /// Optional joystick modifier button (255 = none): held with
    /// the PTT button it routes transmission to the intercom.
    joystick_modifier_button: u8,
    /// Optional joystick axis PTT trigger (255 = none): held
    /// while the axis exceeds +0.5, ORed with the button.
    joystick_axis: u8,
    /// Optional joystick POV center-switch PTT trigger
    /// (255 = none): otherwise `hat * 8 + direction`, where
    /// direction indexes [Up, Right, Down, Left, UpRight,
    /// DownRight, DownLeft, UpLeft] (SDL hat bitmask order).
    /// Held while the hat reports that direction, ORed with the
    /// button/axis.
    joystick_pov: u8,
    /// Preset-channel source selection (upstream
    /// `ServerPresetConfiguration` ordinals): 0 = server only if
    /// set, 1 = client only, 2 = both client-first (default).
    server_preset_selection: u8,
    /// PTT start-delay inhibit in milliseconds (0/500/1000,
    /// upstream `PTTStartDelay` choices).
    ptt_start_delay_ms: u16,
    /// PTT release-delay hang in milliseconds (0/500/1000,
    /// upstream `PTTReleaseDelay` choices).
    ptt_release_delay_ms: u16,
    /// Show the last transmitter's name in the footer when the
    /// server allows it (upstream `ShowTransmitterName`, default
    /// on; the server `SHOW_TRANSMITTER_NAME` gate still applies).
    show_transmitter_name: bool,
    /// Auto-connect to DCS-suggested servers while disconnected
    /// (upstream `AutoConnect`, default on).
    auto_connect: bool,
    /// Prompt before switching servers on a DCS suggestion while
    /// connected elsewhere (upstream
    /// `AutoConnectMismatchPrompt`, default on).
    auto_connect_mismatch_prompt: bool,
    /// Light UI theme (default dark).
    light_theme: bool,
    /// Last connected server address (upstream `LastServer`;
    /// empty = none recorded yet).
    last_server: String,
    /// Always treat the cockpit radio-switch control as HOTAS
    /// (upstream `AlwaysAllowHotasControls`, default off).
    always_allow_hotas_controls: bool,
    /// Always allow overlay transponder control unless disabled
    /// (upstream `AlwaysAllowTransponderOverlay`, default off).
    always_allow_transponder_overlay: bool,
    /// Allow cockpit-PTT transmission (upstream `AllowDCSPTT`,
    /// default on).
    allow_dcs_ptt: bool,
    /// Rotary-style frequency increments: steps up to 1 MHz roll
    /// the stepped digit over instead of carrying (upstream
    /// `RotaryStyleIncrement`, default off).
    rotary_style_increment: bool,
    /// NATO hum volume percent (0..=200, upstream
    /// `NATOToneVolume` role; 100 = measured level).
    nato_tone_volume: u16,
    /// HAVEQUICK click volume percent (0..=200, upstream
    /// `HQToneVolume` role; 100 = measured level).
    havequick_tone_volume: u16,
    /// Enable instructor linking locally (upstream profile
    /// `InstructorMode`, default off; the server
    /// `ALLOW_INSTRUCTOR_MODE` policy must also allow it).
    instructor_mode_enabled: bool,
    /// Last intercom seat channel (upstream `IntercomChannel`
    /// profile setting; 0 = none selected yet).
    intercom_channel: u32,
    /// Disable expansion radios even when the server allows them
    /// (upstream `DisableExpansionRadios`, default off).
    disable_expansion_radios: bool,
    /// Overlay window opacity percent (10..=100, upstream
    /// `RadioOpacity` window setting; 100 = opaque).
    radio_opacity: u16,
    /// Play connection/disconnection cue sounds (upstream
    /// `PlayConnectionSounds`, default on).
    play_connection_sounds: bool,
    /// Start the main window minimized (upstream
    /// `StartMinimised`, default off).
    start_minimised: bool,
    /// Minimise to tray instead of the taskbar when minimised
    /// (upstream `MinimiseToTray`, default off).
    minimise_to_tray: bool,
    /// Disconnect after this many seconds without a control
    /// send (upstream `IdleTimeOut`, default 600).
    idle_timeout_secs: u32,
    /// Show the compact always-on-top radio overlay window.
    overlay_enabled: bool,
    /// Overlay window position in physical pixels (None = default placement).
    overlay_x: Option<i32>,
    overlay_y: Option<i32>,
    /// Overlay window size in physical pixels (None = default size).
    overlay_w: Option<u32>,
    overlay_h: Option<u32>,
    /// Main window position/size in physical pixels (None = default).
    main_x: Option<i32>,
    main_y: Option<i32>,
    main_w: Option<u32>,
    main_h: Option<u32>,
    /// Recording destination override (empty = profile-adjacent
    /// `recordings/` default).
    recording_dir: String,
    /// Master microphone gain percent (100 = unity, max 200).
    mic_gain: u16,
    /// Master output gain percent (100 = unity, max 200).
    output_gain: u16,
    /// Master stereo balance (-100 = full left .. 100 = full right).
    balance: i16,
    /// Voice-activated transmission enabled.
    vox_enabled: bool,
    /// VOX RMS threshold in dBFS (-60..=-10).
    vox_threshold_db: i8,
    /// VOX hold time in milliseconds after the last loud frame (0..=3000).
    vox_hold_ms: u16,
    /// Receive automatic gain control enabled.
    rx_agc_enabled: bool,
    /// AGC target RMS level in dBFS (-24..=-3).
    agc_target_db: i8,
    /// Microphone noise gate enabled.
    denoise_enabled: bool,
    /// Gate attenuation in dB (-60..=0).
    denoise_attenuation_db: i8,
    /// Apply the server's EAM radio preset at login when offered
    /// (upstream profile default is true).
    allow_server_eam_preset: bool,
    /// Foreground keyboard bindings for selection/adjustment actions
    /// (index order in `default_bindings`); `None` = unbound.
    bindings: [Option<KeyBinding>; BINDING_COUNT],
    /// Local cue-tone toggles as a bitfield (see
    /// `srs_toc::ToneSettings::from_bits`); 0 = all tones off.
    tone_effects: u8,
    /// Listen on loopback UDP for DCS Lua Export cockpit radio state
    /// (applied on connect; requires the DCS Export script).
    dcs_enabled: bool,
    /// Synthesized background noise under reception.
    background_noise_enabled: bool,
    /// V/UHF background-noise gain offset in dB (-40..=20).
    noise_gain_db: i8,
    /// HF background-noise gain offset in dB (-40..=20).
    hf_noise_gain_db: i8,
    /// Per-model radio effects wet amount percent (0 = bypass).
    effects_amount: u8,
    /// Encrypted receptions use the CVSD effects chain.
    effects_encryption: bool,
    /// Record received mixdown segments to per-radio WAV files.
    recording_enabled: bool,
    /// Advertise consent for others to record our transmissions.
    recording_allow_me: bool,
    /// Substitute a tone for non-consenting speakers in recordings.
    recording_disallowed_tone: bool,
    /// Synthesized cockpit ambient noise under reception.
    ambient_enabled: bool,
    /// Ambient noise also on intercom receptions.
    ambient_intercom_enabled: bool,
    /// Ambient volume percent (0..=100).
    ambient_volume: u8,
    /// Single-file mixdown instead of per-radio recording files.
    recording_mixdown: bool,
    /// Container format: false = WAV, true = Ogg/Opus recordings.
    recording_opus: bool,
    /// MP3 recording format selected (schema v55; mutually
    /// exclusive with `recording_opus` in the UI, MP3 wins if a
    /// hand-edited file sets both).
    recording_mp3: bool,
    /// Opus recording bitrate in kbit/s (16..=256).
    recording_bitrate_kbps: u16,
    /// Separate recording file per speaker (ignored in mixdown).
    recording_per_speaker: bool,
}

impl From<LegacyV55Preferences> for Preferences {
    fn from(old: LegacyV55Preferences) -> Self {
        Self {
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            server_preset_selection: old.server_preset_selection,
            ptt_start_delay_ms: old.ptt_start_delay_ms,
            ptt_release_delay_ms: old.ptt_release_delay_ms,
            show_transmitter_name: old.show_transmitter_name,
            auto_connect: old.auto_connect,
            auto_connect_mismatch_prompt: old.auto_connect_mismatch_prompt,
            light_theme: old.light_theme,
            last_server: old.last_server,
            always_allow_hotas_controls: old.always_allow_hotas_controls,
            always_allow_transponder_overlay: old.always_allow_transponder_overlay,
            allow_dcs_ptt: old.allow_dcs_ptt,
            rotary_style_increment: old.rotary_style_increment,
            nato_tone_volume: old.nato_tone_volume,
            havequick_tone_volume: old.havequick_tone_volume,
            instructor_mode_enabled: old.instructor_mode_enabled,
            intercom_channel: old.intercom_channel,
            disable_expansion_radios: old.disable_expansion_radios,
            radio_opacity: old.radio_opacity,
            play_connection_sounds: old.play_connection_sounds,
            start_minimised: old.start_minimised,
            minimise_to_tray: old.minimise_to_tray,
            idle_timeout_secs: old.idle_timeout_secs,
            overlay_enabled: old.overlay_enabled,
            overlay_x: old.overlay_x,
            overlay_y: old.overlay_y,
            overlay_w: old.overlay_w,
            overlay_h: old.overlay_h,
            main_x: old.main_x,
            main_y: old.main_y,
            main_w: old.main_w,
            main_h: old.main_h,
            recording_dir: old.recording_dir,
            mic_gain: old.mic_gain,
            output_gain: old.output_gain,
            balance: old.balance,
            vox_enabled: old.vox_enabled,
            vox_threshold_db: old.vox_threshold_db,
            vox_hold_ms: old.vox_hold_ms,
            rx_agc_enabled: old.rx_agc_enabled,
            agc_target_db: old.agc_target_db,
            denoise_enabled: old.denoise_enabled,
            denoise_attenuation_db: old.denoise_attenuation_db,
            allow_server_eam_preset: old.allow_server_eam_preset,
            bindings: old.bindings,
            tone_effects: old.tone_effects,
            dcs_enabled: old.dcs_enabled,
            background_noise_enabled: old.background_noise_enabled,
            noise_gain_db: old.noise_gain_db,
            hf_noise_gain_db: old.hf_noise_gain_db,
            effects_amount: old.effects_amount,
            effects_encryption: old.effects_encryption,
            recording_enabled: old.recording_enabled,
            recording_allow_me: old.recording_allow_me,
            recording_disallowed_tone: old.recording_disallowed_tone,
            ambient_enabled: old.ambient_enabled,
            ambient_intercom_enabled: old.ambient_intercom_enabled,
            ambient_volume: old.ambient_volume,
            recording_mixdown: old.recording_mixdown,
            recording_opus: old.recording_opus,
            recording_mp3: old.recording_mp3,
            recording_bitrate_kbps: old.recording_bitrate_kbps,
            recording_per_speaker: old.recording_per_speaker,
            language: 0,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBindingProfileV53 {
    name: String,
    ptt_key: u8,
    background_mode: u8,
    background_key: u8,
    background_modifiers: u8,
    background_intercom_key: u8,
    background_intercom_modifiers: u8,
    joystick_guid: String,
    joystick_button: u8,
    joystick_modifier_button: u8,
    joystick_axis: u8,
    joystick_pov: u8,
    bindings: [Option<KeyBinding>; BINDING_COUNT],
    settings: Option<Box<Preferences>>,
}
impl From<LegacyBindingProfileV53> for BindingProfile {
    fn from(old: LegacyBindingProfileV53) -> Self {
        Self {
            name: old.name,
            ptt_key: old.ptt_key,
            background_mode: old.background_mode,
            background_key: old.background_key,
            background_modifiers: old.background_modifiers,
            background_intercom_key: old.background_intercom_key,
            background_intercom_modifiers: old.background_intercom_modifiers,
            joystick_guid: old.joystick_guid,
            joystick_button: old.joystick_button,
            joystick_modifier_button: old.joystick_modifier_button,
            joystick_axis: old.joystick_axis,
            joystick_pov: old.joystick_pov,
            bindings: old.bindings,
            settings: old.settings,
            radios: None,
        }
    }
}
fn file_version(bytes: &[u8]) -> Option<u32> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }
    serde_json::from_slice::<Header>(bytes)
        .ok()
        .map(|header| header.version)
}
fn decode(bytes: &[u8]) -> Result<Data, StoreError> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }
    let header: Header = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
    let data = match header.version {
        1 => {
            let old: LegacyData = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 1 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                preferences: Preferences::default(),
                servers: old.servers,
                presets: old
                    .presets
                    .into_iter()
                    .map(|p| Preset {
                        name: p.name,
                        selected: p.selected,
                        radios: p.radios.map(|r| PresetRadio {
                            pan: 0,
                            name: r.name,
                            frequency_hz: r.frequency_hz,
                            guard_hz: r.guard_hz,
                            mode: r.mode,
                            key: r.key,
                            volume: 100,
                            muted: false,
                            simul: false,
                            rx_only: false,
                        }),
                    })
                    .collect(),
                binding_profiles: Vec::new(),
            }
        }
        2 => {
            let old: LegacyV2 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 2 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: Preferences::default(),
            }
        }
        3 => {
            let old: LegacyV3 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 3 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        4 => {
            let old: LegacyV4 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 4 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        5 => {
            let old: LegacyV5 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 5 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        6 => {
            let old: LegacyV6 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 6 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        7 => {
            let old: LegacyV7 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 7 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        8 => {
            let old: LegacyV8 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 8 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        9 => {
            let old: LegacyV9 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 9 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets.into_iter().map(Into::into).collect(),
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        10 => {
            let old: LegacyV10 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 10 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        11 => {
            let old: LegacyV11 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 11 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        12 => {
            let old: LegacyV12 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 12 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        13 => {
            let old: LegacyV13 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 13 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        14 => {
            let old: LegacyV14 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 14 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        15 => {
            let old: LegacyV15 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 15 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        16 => {
            let old: LegacyV16 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 16 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        17 => {
            let old: LegacyV17 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 17 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        18 => {
            let old: LegacyV18 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 18 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        19 => {
            let old: LegacyV19 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 19 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        20 => {
            let old: LegacyV20 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 20 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        21 => {
            let old: LegacyV21 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 21 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        22 => {
            let old: LegacyV22 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 22 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        23 => {
            let old: LegacyV23 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 23 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        24 => {
            let old: LegacyV24 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 24 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        25 => {
            let old: LegacyV25 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 25 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        26 => {
            let old: LegacyV26 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 26 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        27 => {
            let old: LegacyV27 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 27 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        28 => {
            let old: LegacyV28 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 28 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        29 => {
            let old: LegacyV29 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 29 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        30 => {
            let old: LegacyV30 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 30 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        31 => {
            let old: LegacyV31 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 31 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        32 => {
            let old: LegacyV32 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 32 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        33 => {
            let old: LegacyV33 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 33 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        34 => {
            let old: LegacyV34 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 34 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        35 => {
            let old: LegacyV35 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 35 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        36 => {
            let old: LegacyV36 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 36 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        37 => {
            let old: LegacyV37 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 37 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        38 => {
            let old: LegacyV38 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 38 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        39 => {
            let old: LegacyV39 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 39 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        40 => {
            let old: LegacyV40 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 40 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: Vec::new(),
                preferences: old.preferences.into(),
            }
        }
        41 => {
            let old: LegacyV41 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 41 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        42 => {
            let old: LegacyV42 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 42 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        43 => {
            let old: LegacyV43 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 43 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        44 => {
            let old: LegacyV44 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 44 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        45 => {
            let old: LegacyV45 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 45 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        46 => {
            let old: LegacyV46 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 46 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        47 => {
            let old: LegacyV47 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 47 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        48 => {
            let old: LegacyV48 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 48 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        49 => {
            let old: LegacyV49 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 49 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        50 => {
            let old: LegacyV50 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 50 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        51 => {
            let old: LegacyV51 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 51 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        52 => {
            let old: LegacyV52 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 52 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles.into_iter().map(Into::into).collect(),
                preferences: old.preferences.into(),
            }
        }
        53 => {
            let old: LegacyV53 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 53 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles.into_iter().map(Into::into).collect(),
                preferences: old.preferences.into(),
            }
        }
        54 => {
            let old: LegacyV54 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 54 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        55 => {
            let old: LegacyV55 = serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 55 {
                return Err(StoreError::Invalid);
            }
            Data {
                version: 56,
                servers: old.servers,
                presets: old.presets,
                binding_profiles: old.binding_profiles,
                preferences: old.preferences.into(),
            }
        }
        56 => serde_json::from_slice(bytes).map_err(|_| StoreError::Invalid)?,
        _ => return Err(StoreError::Invalid),
    };
    if !data.valid() {
        return Err(StoreError::Invalid);
    }
    Ok(data)
}
struct Store {
    path: PathBuf,
    expected: Option<Vec<u8>>,
    writable: bool,
}
impl Store {
    fn load(&mut self) -> Result<Data, StoreError> {
        self.writable = false;
        let bytes = read(&self.path)?;
        let data: Data = match &bytes {
            Some(bytes) => decode(bytes)?,
            None => Data::default(),
        };
        if !data.valid() {
            return Err(StoreError::Invalid);
        }
        self.expected = bytes;
        self.writable = true;
        Ok(data)
    }
    fn save(&mut self, data: Data) -> Result<Data, StoreError> {
        if !self.writable || !data.valid() {
            return Err(StoreError::Invalid);
        }
        let bytes = serde_json::to_vec_pretty(&data).map_err(|_| StoreError::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(StoreError::Invalid);
        }
        let parent = self.path.parent().ok_or(StoreError::Io)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(|_| StoreError::Io)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(self.path.with_extension("lock"))
            .map_err(|_| StoreError::Io)?;
        lock.try_lock().map_err(|_| StoreError::Busy)?;
        if read(&self.path)? != self.expected {
            return Err(StoreError::Conflict);
        }
        // One-time backup of a legacy file before its first rewrite by
        // the current schema, so a
        // future migration mis-decode can be recovered from the original
        // bytes. Written create-new: never overwrites an earlier backup.
        if let Some(old) = &self.expected
            && let Some(version) = file_version(old)
            && version < 56
        {
            let backup = self.path.with_extension(format!("json.v{version}.bak"));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&backup) {
                Ok(mut file) => {
                    file.write_all(old).map_err(|_| StoreError::Io)?;
                    file.sync_all().map_err(|_| StoreError::Io)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(StoreError::Io),
            }
        }
        // NamedTempFile uses restrictive file permissions and replaces the old
        // file atomically on Unix and Windows. A failed persist keeps the old file.
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| StoreError::Io)?;
        file.write_all(&bytes).map_err(|_| StoreError::Io)?;
        file.as_file().sync_all().map_err(|_| StoreError::Io)?;
        file.persist(&self.path).map_err(|_| StoreError::Io)?;
        #[cfg(unix)]
        {
            // Persist the rename itself: without a directory fsync a power
            // loss can revert to the pre-rename directory entry even though
            // the file contents were synced.
            File::open(parent)
                .map_err(|_| StoreError::Io)?
                .sync_all()
                .map_err(|_| StoreError::Io)?;
        }
        self.expected = Some(bytes);
        Ok(data)
    }
}
// This interchange format deliberately contains only user-created radio presets.
// It is not the upstream SRS server preset format or our complete profiles file.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    format: String,
    version: u32,
    presets: Vec<Preset>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBundleV3 {
    format: String,
    version: u32,
    presets: Vec<LegacyPresetV3>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBundle {
    format: String,
    version: u32,
    presets: Vec<LegacyMonitorPreset>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBundleV2 {
    format: String,
    version: u32,
    presets: Vec<LegacyRoutingPreset>,
}
const BUNDLE_FORMAT: &str = "dcs-srs-rust-radio-presets";
fn import_presets(path: &Path, mut data: Data) -> Result<Data, StoreError> {
    let bytes = read(path)?.ok_or(StoreError::Io)?;
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }
    let header: Header = serde_json::from_slice(&bytes).map_err(|_| StoreError::Invalid)?;
    let bundle = match header.version {
        1 => {
            let old: LegacyBundle =
                serde_json::from_slice(&bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 1 {
                return Err(StoreError::Invalid);
            }
            Bundle {
                format: old.format,
                version: 4,
                presets: old.presets.into_iter().map(Into::into).collect(),
            }
        }
        2 => {
            let old: LegacyBundleV2 =
                serde_json::from_slice(&bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 2 {
                return Err(StoreError::Invalid);
            }
            Bundle {
                format: old.format,
                version: 4,
                presets: old.presets.into_iter().map(Into::into).collect(),
            }
        }
        3 => {
            let old: LegacyBundleV3 =
                serde_json::from_slice(&bytes).map_err(|_| StoreError::Invalid)?;
            if old.version != 3 {
                return Err(StoreError::Invalid);
            }
            Bundle {
                format: old.format,
                version: 4,
                presets: old.presets.into_iter().map(Into::into).collect(),
            }
        }
        4 => serde_json::from_slice(&bytes).map_err(|_| StoreError::Invalid)?,
        _ => return Err(StoreError::Invalid),
    };
    if bundle.format != BUNDLE_FORMAT || bundle.version != 4 {
        return Err(StoreError::Invalid);
    }
    let incoming = Data {
        presets: bundle.presets,
        ..Data::default()
    };
    if !data.valid()
        || !incoming.valid()
        || data.presets.len() + incoming.presets.len() > MAX_ENTRIES
    {
        return Err(StoreError::Invalid);
    }
    if incoming
        .presets
        .iter()
        .any(|p| data.presets.iter().any(|old| old.name == p.name))
    {
        return Err(StoreError::NameConflict);
    }
    data.presets.extend(incoming.presets);
    Ok(data)
}
fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}
fn export_presets(path: &Path, data: &Data) -> Result<(), StoreError> {
    if !data.valid() {
        return Err(StoreError::Invalid);
    }
    let bytes = serde_json::to_vec_pretty(&Bundle {
        format: BUNDLE_FORMAT.into(),
        version: 4,
        presets: data.presets.clone(),
    })
    .map_err(|_| StoreError::Invalid)?;
    if bytes.len() > MAX_BYTES {
        return Err(StoreError::Invalid);
    }
    let parent = path.parent().ok_or(StoreError::Io)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| StoreError::Io)?;
    file.write_all(&bytes).map_err(|_| StoreError::Io)?;
    file.as_file().sync_all().map_err(|_| StoreError::Io)?;
    file.persist_noclobber(path).map_err(|e| {
        if e.error.kind() == std::io::ErrorKind::AlreadyExists {
            StoreError::Exists
        } else {
            StoreError::Io
        }
    })?;
    Ok(())
}
pub enum Command {
    Reload,
    Save(Data),
    Import {
        data: Data,
        title: String,
        filter: String,
    },
    Export {
        data: Data,
        title: String,
        filter: String,
    },
}
pub struct Worker {
    sender: Option<SyncSender<Command>>,
    receiver: Option<Receiver<Result<Data, StoreError>>>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    pub fn default_path() -> Option<PathBuf> {
        directories::BaseDirs::new()
            .map(|dirs| dirs.config_dir().join("dcs-srs-rust/profiles.json"))
    }
    pub fn start(path: Option<PathBuf>) -> Result<Self, StoreError> {
        let (sender, commands) = mpsc::sync_channel(1);
        let (results, receiver) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("srs-profiles".into())
            .spawn(move || {
                let Some(path) = path else {
                    let _ = results.send(Err(StoreError::Io));
                    return;
                };
                let mut store = Store {
                    path,
                    expected: None,
                    writable: false,
                };
                if results.send(store.load()).is_err() {
                    return;
                }
                while let Ok(command) = commands.recv() {
                    let result = match command {
                        Command::Reload => store.load(),
                        Command::Save(data) => store.save(data),
                        Command::Import {
                            data,
                            title,
                            filter,
                        } => rfd::FileDialog::new()
                            .set_title(title)
                            .add_filter(filter, &["json"])
                            .pick_file()
                            .ok_or(StoreError::Canceled)
                            .and_then(|path| import_presets(&path, data))
                            .and_then(|data| store.save(data)),
                        Command::Export {
                            data,
                            title,
                            filter,
                        } => rfd::FileDialog::new()
                            .set_title(title)
                            .add_filter(filter, &["json"])
                            .set_file_name("srs-radio-presets.json")
                            .save_file()
                            .ok_or(StoreError::Canceled)
                            .and_then(|path| {
                                // Never strand a preset bundle at the live
                                // profile path (it would load as invalid).
                                if same_file(&path, &store.path) {
                                    return Err(StoreError::Exists);
                                }
                                export_presets(&path, &data).map(|()| data)
                            }),
                    };
                    if results.send(result).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| StoreError::Io)?;
        Ok(Self {
            sender: Some(sender),
            receiver: Some(receiver),
            thread: Some(thread),
        })
    }
    pub fn send(&self, command: Command) -> Result<(), StoreError> {
        match self
            .sender
            .as_ref()
            .ok_or(StoreError::Io)?
            .try_send(command)
        {
            Ok(()) => Ok(()),
            // A dead worker is an I/O failure (as `poll` reports), not a
            // perpetual Busy that would mask the real problem.
            Err(mpsc::TrySendError::Disconnected(_)) => Err(StoreError::Io),
            Err(mpsc::TrySendError::Full(_)) => Err(StoreError::Busy),
        }
    }
    pub fn poll(&self) -> Option<Result<Data, StoreError>> {
        match self.receiver.as_ref()?.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(StoreError::Io)),
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.receiver.take();
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn store(path: PathBuf) -> Store {
        Store {
            path,
            expected: None,
            writable: false,
        }
    }
    fn example() -> Data {
        let config = Config::parse(
            "127.0.0.1:5002",
            "TOC",
            "SECRET-PASSWORD".into(),
            "device:a".into(),
            "default".into(),
        )
        .ok()
        .unwrap();
        let mut data = Data::default();
        data.save_server(Server::new("Training", &config).ok().unwrap())
            .unwrap();
        let mut radios = disabled_radios();
        radios[1] = Radio {
            name: "Command".into(),
            guard_hz: 243e6,
            encryption_key: Some(7),
            ..Radio::tuned(251e6, Modulation::AM)
        };
        radios[2] = Radio::tuned(30e6, Modulation::FM);
        data.save_preset(
            Preset::new("TOC", 2, &radios, &DEFAULT_MONITOR)
                .ok()
                .unwrap(),
        )
        .unwrap();
        data
    }
    /// Rewrite current pan-based preset radios to legacy routing form for
    /// pre-v10 test fixtures built from `example()`.
    fn legacy_routing_radios(value: &mut serde_json::Value) {
        for radio in value["presets"][0]["radios"].as_array_mut().unwrap() {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("pan");
            radio.remove("simul");
            radio.remove("rx_only");
            radio.insert("routing".into(), "both".into());
        }
    }
    #[test]
    fn v2_migration_preserves_radios_and_adds_explicit_saved_ptt_binding() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 2.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old.as_object_mut().unwrap().remove("preferences");
        for radio in old["presets"][0]["radios"].as_array_mut().unwrap() {
            radio.as_object_mut().unwrap().remove("routing");
            radio.as_object_mut().unwrap().remove("pan");
        }
        old["presets"][0]["radios"][0]["volume"] = 42.into();
        let mut data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.preferences.ptt_key, 8);
        assert_eq!(data.presets[0].monitor().unwrap()[1].percent(), 42);
        data.preferences.ptt_key = 12;
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        data.preferences.ptt_key = 0;
        assert!(decode(&serde_json::to_vec(&data).unwrap()).is_ok());
        data.preferences.ptt_key = 13;
        assert_eq!(
            decode(&serde_json::to_vec(&data).unwrap()),
            Err(StoreError::Invalid)
        );
        old["preferences"] = serde_json::json!({"ptt_key": 9});
        assert_eq!(
            decode(&serde_json::to_vec(&old).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn pan_roundtrips_and_old_profiles_and_transfers_default_to_center() {
        let mut data = example();
        data.preferences.ptt_key = 12;
        let mut monitor = DEFAULT_MONITOR;
        monitor[1] = RadioLevel::new(72, false).unwrap().with_pan(-100);
        monitor[2] = RadioLevel::new(35, true).unwrap().with_pan(100);
        monitor[3] = RadioLevel::new(50, false).unwrap().with_pan(-50);
        data.save_preset(Preset::new("TOC", 2, &data.presets[0].radios(), &monitor).unwrap())
            .unwrap();
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.json");
        export_presets(&path, &data).unwrap();
        assert_eq!(
            import_presets(&path, Data::default()).unwrap().presets[0]
                .monitor()
                .unwrap(),
            monitor
        );
        let mut legacy = serde_json::to_value(&data).unwrap();
        legacy["version"] = 3.into();
        legacy.as_object_mut().unwrap().remove("binding_profiles");
        legacy["preferences"] = serde_json::json!({"ptt_key": 12});
        for radio in legacy["presets"][0]["radios"].as_array_mut().unwrap() {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("pan");
            radio.remove("simul");
            radio.remove("rx_only");
        }
        let migrated = decode(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.preferences.ptt_key, 12);
        assert_eq!(
            migrated.presets[0].monitor().unwrap()[2],
            RadioLevel::new(35, true).unwrap()
        );
        legacy["presets"][0]["radios"][0]["routing"] = "left".into();
        assert_eq!(
            decode(&serde_json::to_vec(&legacy).unwrap()),
            Err(StoreError::Invalid),
            "v3 accepted a v4 field"
        );
        let mut bundle: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        bundle["version"] = 1.into();
        bundle.as_object_mut().unwrap().remove("binding_profiles");
        for radio in bundle["presets"][0]["radios"].as_array_mut().unwrap() {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("pan");
            radio.remove("simul");
            radio.remove("rx_only");
        }
        std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        let migrated = import_presets(&path, Data::default()).unwrap();
        assert_eq!(
            migrated.presets[0].monitor().unwrap()[1],
            RadioLevel::new(72, false).unwrap()
        );
        bundle["version"] = 2.into();
        bundle.as_object_mut().unwrap().remove("binding_profiles");
        std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        assert_eq!(
            import_presets(&path, Data::default()),
            Err(StoreError::Invalid),
            "v2 requires pan"
        );
        let mut invalid = serde_json::to_value(&data).unwrap();
        invalid["presets"][0]["radios"][0]["pan"] = 999.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn bundle_v3_import_migrates_with_simul_and_rx_only_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets-v3.json");
        let data = example();
        export_presets(&path, &data).unwrap();
        let mut bundle: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(bundle["version"], 4, "export writes bundle v4");
        bundle["version"] = 3.into();
        bundle.as_object_mut().unwrap().remove("binding_profiles");
        for radio in bundle["presets"][0]["radios"].as_array_mut().unwrap() {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        let imported = import_presets(&path, Data::default()).unwrap();
        assert_eq!(imported.presets, data.presets, "v3 bundle migrates cleanly");
        assert!(
            imported.presets[0]
                .radios
                .iter()
                .all(|r| !r.simul && !r.rx_only),
            "flags default off after migration"
        );
    }

    #[test]
    fn preset_transfer_omits_connections_and_never_overwrites_files_or_name_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        let data = example();
        export_presets(&path, &data).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        for excluded in [
            "servers",
            "127.0.0.1",
            "device:a",
            "preferences",
            "password",
            "SECRET",
            "callsign",
        ] {
            assert!(!text.contains(excluded));
        }
        let imported = import_presets(&path, Data::default()).unwrap();
        assert_eq!(imported.presets, data.presets);
        assert!(imported.servers.is_empty());
        assert_eq!(
            import_presets(&path, data.clone()),
            Err(StoreError::NameConflict)
        );
        assert_eq!(
            export_presets(&path, &Data::default()),
            Err(StoreError::Exists)
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let profile_path = dir.path().join("profiles.json");
        let mut s = store(profile_path.clone());
        s.load().unwrap();
        s.save(imported).unwrap();
        assert_eq!(store(profile_path).load().unwrap().presets, data.presets);
    }
    #[test]
    fn malformed_and_oversized_transfers_do_not_change_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("presets.json");
        let mut value = serde_json::to_value(Bundle {
            format: BUNDLE_FORMAT.into(),
            version: 2,
            presets: example().presets,
        })
        .unwrap();
        value["presets"][0]["radios"][9]["volume"] = 101.into();
        let invalid_radio = serde_json::to_vec(&value).unwrap();
        value["presets"][0]["radios"][9]["volume"] = 100.into();
        value["password"] = "do not accept".into();
        for bytes in [
            invalid_radio,
            serde_json::to_vec(&value).unwrap(),
            vec![b' '; MAX_BYTES + 1],
            br#"{"format":"unknown","version":1,"presets":[]}"#.to_vec(),
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(import_presets(&path, example()), Err(StoreError::Invalid));
        }
    }
    #[test]
    fn persisted_setup_roundtrips_without_credentials_and_replaces_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut s = store(path.clone());
        assert_eq!(s.load().unwrap(), Data::default());
        s.save(example()).unwrap();
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !disk.contains("SECRET") && !disk.contains("password") && !disk.contains("generation")
        );
        assert_eq!(store(path.clone()).load().unwrap(), example());
        let radios = example().presets[0].radios();
        assert_eq!(radios[1].name, "Command");
        assert_eq!(radios[1].guard_hz, 243e6);
        assert_eq!(radios[2].modulation, Modulation::FM);
        s.save(Data::default()).unwrap();
        assert_eq!(store(path.clone()).load().unwrap(), Data::default());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    #[test]
    fn corrupt_future_oversized_and_invalid_files_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut invalid = example();
        invalid.presets[0].radios[0].key = Some(0);
        let mut duplicate = example();
        duplicate.servers.push(duplicate.servers[0].clone());
        for bytes in [
            b"{broken".to_vec(),
            br#"{"version":6,"servers":[],"presets":[]}"#.to_vec(),
            vec![b' '; MAX_BYTES + 1],
            serde_json::to_vec(&invalid).unwrap(),
            serde_json::to_vec(&duplicate).unwrap(),
            br#"{"version":1,"servers":[],"presets":[],"password":"secret"}"#.to_vec(),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            let mut s = store(path.clone());
            assert_eq!(s.load(), Err(StoreError::Invalid));
            assert_eq!(s.save(example()), Err(StoreError::Invalid));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
    #[test]
    fn concurrent_instances_cannot_overwrite_unseen_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut first = store(path.clone());
        let mut second = store(path.clone());
        first.load().unwrap();
        second.load().unwrap();
        first.save(example()).unwrap();
        assert_eq!(second.save(Data::default()), Err(StoreError::Conflict));
        assert_eq!(second.load().unwrap(), example());
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert_eq!(second.save(Data::default()), Err(StoreError::Busy));
        drop(lock);
        second.save(Data::default()).unwrap();
    }
    #[test]
    fn invalid_preset_is_rejected_as_a_whole() {
        let mut radios = example().presets[0].radios();
        radios[10].frequency_hz = f64::NAN;
        assert!(Preset::new("Bad", 1, &radios, &DEFAULT_MONITOR).is_err());
        assert!(Preset::new("", 1, &disabled_radios(), &DEFAULT_MONITOR).is_err());
        assert!(Preset::new("Bad", 0, &disabled_radios(), &DEFAULT_MONITOR).is_err());
        let mut data = Data::default();
        for index in 0..MAX_ENTRIES {
            data.save_preset(
                Preset::new(&index.to_string(), 1, &disabled_radios(), &DEFAULT_MONITOR).unwrap(),
            )
            .unwrap();
        }
        assert!(
            data.save_preset(
                Preset::new("overflow", 1, &disabled_radios(), &DEFAULT_MONITOR).unwrap()
            )
            .is_err()
        );
        assert!(
            data.save_preset(Preset::new("0", 2, &disabled_radios(), &DEFAULT_MONITOR).unwrap())
                .is_ok()
        );
    }
    #[test]
    fn v1_migrates_in_memory_only_and_receive_levels_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 1.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old.as_object_mut().unwrap().remove("preferences");
        for radio in old["presets"][0]["radios"].as_array_mut().unwrap() {
            radio.as_object_mut().unwrap().remove("routing");
            radio.as_object_mut().unwrap().remove("pan");
        }
        for radio in old["presets"][0]["radios"].as_array_mut().unwrap() {
            radio.as_object_mut().unwrap().remove("volume");
            radio.as_object_mut().unwrap().remove("muted");
        }
        let bytes = serde_json::to_vec(&old).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let mut s = store(path.clone());
        let mut data = s.load().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "loading rewrote v1");
        assert_eq!(data.presets[0].monitor().unwrap(), DEFAULT_MONITOR);
        let mut levels = DEFAULT_MONITOR;
        levels[2] = RadioLevel::new(35, true).unwrap();
        data.save_preset(Preset::new("TOC", 2, &data.presets[0].radios(), &levels).unwrap())
            .unwrap();
        s.save(data).unwrap();
        let data = store(path.clone()).load().unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            (
                data.preferences.mic_gain,
                data.preferences.output_gain,
                data.preferences.balance
            ),
            (100, 100, 0),
            "legacy files gain unity master levels"
        );
        assert_eq!(
            (
                data.preferences.vox_enabled,
                data.preferences.vox_threshold_db,
                data.preferences.vox_hold_ms
            ),
            (false, -45, 300),
            "legacy files gain disabled VOX defaults"
        );
        assert_eq!(
            std::fs::read(path.with_extension("json.v1.bak")).unwrap(),
            bytes,
            "first v6 rewrite must keep a one-time backup of the legacy file"
        );
        assert_eq!(data.presets[0].monitor().unwrap(), levels);
        let mut invalid = serde_json::to_value(data).unwrap();
        invalid["presets"][0]["radios"][1]["volume"] = 101.into();
        let bytes = serde_json::to_vec(&invalid).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(store(path.clone()).load(), Err(StoreError::Invalid));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        old["presets"][0]["radios"][0]["muted"] = true.into();
        assert_eq!(
            decode(&serde_json::to_vec(&old).unwrap()),
            Err(StoreError::Invalid),
            "invalid v1 field was silently migrated"
        );
    }
    #[test]
    fn v5_migrates_to_v6_with_default_master_gains() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 5.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        legacy_routing_radios(&mut old);
        let prefs = old["preferences"].as_object_mut().unwrap();
        prefs.remove("mic_gain");
        prefs.remove("output_gain");
        prefs.remove("balance");
        prefs.remove("vox_enabled");
        prefs.remove("vox_threshold_db");
        prefs.remove("vox_hold_ms");
        prefs.remove("rx_agc_enabled");
        prefs.remove("agc_target_db");
        prefs.remove("denoise_enabled");
        prefs.remove("denoise_attenuation_db");
        prefs.remove("allow_server_eam_preset");
        prefs.remove("bindings");
        prefs.remove("tone_effects");
        prefs.remove("dcs_enabled");
        prefs.remove("background_noise_enabled");
        prefs.remove("noise_gain_db");
        prefs.remove("hf_noise_gain_db");
        prefs.remove("effects_amount");
        prefs.remove("effects_encryption");
        prefs.remove("recording_enabled");
        prefs.remove("recording_allow_me");
        prefs.remove("recording_disallowed_tone");
        prefs.remove("ambient_enabled");
        prefs.remove("ambient_intercom_enabled");
        prefs.remove("ambient_volume");
        prefs.remove("recording_mixdown");
        prefs.remove("recording_opus");
        prefs.remove("recording_bitrate_kbps");
        prefs.remove("recording_per_speaker");
        prefs.remove("joystick_modifier_button");
        prefs.remove("joystick_axis");
        prefs.remove("overlay_enabled");
        prefs.remove("recording_dir");
        prefs.remove("overlay_x");
        prefs.remove("overlay_y");
        prefs.remove("overlay_w");
        prefs.remove("overlay_h");
        prefs.remove("main_x");
        prefs.remove("joystick_pov");
        prefs.remove("server_preset_selection");
        prefs.remove("ptt_start_delay_ms");
        prefs.remove("ptt_release_delay_ms");
        prefs.remove("show_transmitter_name");
        prefs.remove("auto_connect");
        prefs.remove("auto_connect_mismatch_prompt");
        prefs.remove("light_theme");
        prefs.remove("last_server");
        prefs.remove("always_allow_hotas_controls");
        prefs.remove("always_allow_transponder_overlay");
        prefs.remove("allow_dcs_ptt");
        prefs.remove("rotary_style_increment");
        prefs.remove("nato_tone_volume");
        prefs.remove("havequick_tone_volume");
        prefs.remove("instructor_mode_enabled");
        prefs.remove("intercom_channel");
        prefs.remove("disable_expansion_radios");
        prefs.remove("radio_opacity");
        prefs.remove("play_connection_sounds");
        prefs.remove("start_minimised");
        prefs.remove("minimise_to_tray");
        prefs.remove("idle_timeout_secs");
        prefs.remove("main_y");
        prefs.remove("main_w");
        prefs.remove("main_h");
        prefs.remove("background_intercom_key");
        prefs.remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            (
                data.preferences.mic_gain,
                data.preferences.output_gain,
                data.preferences.balance
            ),
            (100, 100, 0)
        );
        // Roundtrip equality: current files decode/encode stably at v7.
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v6_migrates_to_v7_with_default_vox_and_preserved_gains() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 6.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        legacy_routing_radios(&mut old);
        let prefs = old["preferences"].as_object_mut().unwrap();
        prefs.remove("vox_enabled");
        prefs.remove("vox_threshold_db");
        prefs.remove("vox_hold_ms");
        prefs.remove("rx_agc_enabled");
        prefs.remove("agc_target_db");
        prefs.remove("denoise_enabled");
        prefs.remove("denoise_attenuation_db");
        prefs.remove("allow_server_eam_preset");
        prefs.remove("bindings");
        prefs.remove("tone_effects");
        prefs.remove("dcs_enabled");
        prefs.remove("background_noise_enabled");
        prefs.remove("noise_gain_db");
        prefs.remove("hf_noise_gain_db");
        prefs.remove("effects_amount");
        prefs.remove("effects_encryption");
        prefs.remove("recording_enabled");
        prefs.remove("recording_allow_me");
        prefs.remove("recording_disallowed_tone");
        prefs.remove("ambient_enabled");
        prefs.remove("ambient_intercom_enabled");
        prefs.remove("ambient_volume");
        prefs.remove("recording_mixdown");
        prefs.remove("recording_opus");
        prefs.remove("recording_bitrate_kbps");
        prefs.remove("recording_per_speaker");
        prefs.remove("joystick_modifier_button");
        prefs.remove("joystick_axis");
        prefs.remove("overlay_enabled");
        prefs.remove("recording_dir");
        prefs.remove("overlay_x");
        prefs.remove("overlay_y");
        prefs.remove("overlay_w");
        prefs.remove("overlay_h");
        prefs.remove("main_x");
        prefs.remove("joystick_pov");
        prefs.remove("server_preset_selection");
        prefs.remove("ptt_start_delay_ms");
        prefs.remove("ptt_release_delay_ms");
        prefs.remove("show_transmitter_name");
        prefs.remove("auto_connect");
        prefs.remove("auto_connect_mismatch_prompt");
        prefs.remove("light_theme");
        prefs.remove("last_server");
        prefs.remove("always_allow_hotas_controls");
        prefs.remove("always_allow_transponder_overlay");
        prefs.remove("allow_dcs_ptt");
        prefs.remove("rotary_style_increment");
        prefs.remove("nato_tone_volume");
        prefs.remove("havequick_tone_volume");
        prefs.remove("instructor_mode_enabled");
        prefs.remove("intercom_channel");
        prefs.remove("disable_expansion_radios");
        prefs.remove("radio_opacity");
        prefs.remove("play_connection_sounds");
        prefs.remove("start_minimised");
        prefs.remove("minimise_to_tray");
        prefs.remove("idle_timeout_secs");
        prefs.remove("main_y");
        prefs.remove("main_w");
        prefs.remove("main_h");
        prefs.remove("background_intercom_key");
        prefs.remove("background_intercom_modifiers");
        prefs.insert("mic_gain".into(), 150.into());
        prefs.insert("balance".into(), (-30).into());
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            (
                data.preferences.vox_enabled,
                data.preferences.vox_threshold_db,
                data.preferences.vox_hold_ms
            ),
            (false, -45, 300)
        );
        assert_eq!(
            (data.preferences.mic_gain, data.preferences.balance),
            (150, -30),
            "v6 master gains are preserved"
        );
    }
    #[test]
    fn v7_migrates_to_v8_with_default_dsp_and_preserved_vox() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 7.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        legacy_routing_radios(&mut old);
        let prefs = old["preferences"].as_object_mut().unwrap();
        prefs.remove("rx_agc_enabled");
        prefs.remove("agc_target_db");
        prefs.remove("denoise_enabled");
        prefs.remove("denoise_attenuation_db");
        prefs.remove("allow_server_eam_preset");
        prefs.remove("bindings");
        prefs.remove("tone_effects");
        prefs.remove("dcs_enabled");
        prefs.remove("background_noise_enabled");
        prefs.remove("noise_gain_db");
        prefs.remove("hf_noise_gain_db");
        prefs.remove("effects_amount");
        prefs.remove("effects_encryption");
        prefs.remove("recording_enabled");
        prefs.remove("recording_allow_me");
        prefs.remove("recording_disallowed_tone");
        prefs.remove("ambient_enabled");
        prefs.remove("ambient_intercom_enabled");
        prefs.remove("ambient_volume");
        prefs.remove("recording_mixdown");
        prefs.remove("recording_opus");
        prefs.remove("recording_bitrate_kbps");
        prefs.remove("recording_per_speaker");
        prefs.remove("joystick_modifier_button");
        prefs.remove("joystick_axis");
        prefs.remove("overlay_enabled");
        prefs.remove("recording_dir");
        prefs.remove("overlay_x");
        prefs.remove("overlay_y");
        prefs.remove("overlay_w");
        prefs.remove("overlay_h");
        prefs.remove("main_x");
        prefs.remove("joystick_pov");
        prefs.remove("server_preset_selection");
        prefs.remove("ptt_start_delay_ms");
        prefs.remove("ptt_release_delay_ms");
        prefs.remove("show_transmitter_name");
        prefs.remove("auto_connect");
        prefs.remove("auto_connect_mismatch_prompt");
        prefs.remove("light_theme");
        prefs.remove("last_server");
        prefs.remove("always_allow_hotas_controls");
        prefs.remove("always_allow_transponder_overlay");
        prefs.remove("allow_dcs_ptt");
        prefs.remove("rotary_style_increment");
        prefs.remove("nato_tone_volume");
        prefs.remove("havequick_tone_volume");
        prefs.remove("instructor_mode_enabled");
        prefs.remove("intercom_channel");
        prefs.remove("disable_expansion_radios");
        prefs.remove("radio_opacity");
        prefs.remove("play_connection_sounds");
        prefs.remove("start_minimised");
        prefs.remove("minimise_to_tray");
        prefs.remove("idle_timeout_secs");
        prefs.remove("main_y");
        prefs.remove("main_w");
        prefs.remove("main_h");
        prefs.remove("background_intercom_key");
        prefs.remove("background_intercom_modifiers");
        prefs.insert("vox_enabled".into(), true.into());
        prefs.insert("vox_threshold_db".into(), (-30).into());
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            (
                data.preferences.rx_agc_enabled,
                data.preferences.agc_target_db,
                data.preferences.denoise_enabled,
                data.preferences.denoise_attenuation_db
            ),
            (false, -7, false, -30)
        );
        assert_eq!(
            (
                data.preferences.vox_enabled,
                data.preferences.vox_threshold_db
            ),
            (true, -30),
            "v7 VOX settings are preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v8_migrates_to_v9_with_preset_allowed_and_preserved_dsp() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 8.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        legacy_routing_radios(&mut old);
        let prefs = old["preferences"].as_object_mut().unwrap();
        prefs.remove("allow_server_eam_preset");
        prefs.remove("bindings");
        prefs.remove("tone_effects");
        prefs.remove("dcs_enabled");
        prefs.remove("background_noise_enabled");
        prefs.remove("noise_gain_db");
        prefs.remove("hf_noise_gain_db");
        prefs.remove("effects_amount");
        prefs.remove("effects_encryption");
        prefs.remove("recording_enabled");
        prefs.remove("recording_allow_me");
        prefs.remove("recording_disallowed_tone");
        prefs.remove("ambient_enabled");
        prefs.remove("ambient_intercom_enabled");
        prefs.remove("ambient_volume");
        prefs.remove("recording_mixdown");
        prefs.remove("recording_opus");
        prefs.remove("recording_bitrate_kbps");
        prefs.remove("recording_per_speaker");
        prefs.remove("joystick_modifier_button");
        prefs.remove("joystick_axis");
        prefs.remove("overlay_enabled");
        prefs.remove("recording_dir");
        prefs.remove("overlay_x");
        prefs.remove("overlay_y");
        prefs.remove("overlay_w");
        prefs.remove("overlay_h");
        prefs.remove("main_x");
        prefs.remove("joystick_pov");
        prefs.remove("server_preset_selection");
        prefs.remove("ptt_start_delay_ms");
        prefs.remove("ptt_release_delay_ms");
        prefs.remove("show_transmitter_name");
        prefs.remove("auto_connect");
        prefs.remove("auto_connect_mismatch_prompt");
        prefs.remove("light_theme");
        prefs.remove("last_server");
        prefs.remove("always_allow_hotas_controls");
        prefs.remove("always_allow_transponder_overlay");
        prefs.remove("allow_dcs_ptt");
        prefs.remove("rotary_style_increment");
        prefs.remove("nato_tone_volume");
        prefs.remove("havequick_tone_volume");
        prefs.remove("instructor_mode_enabled");
        prefs.remove("intercom_channel");
        prefs.remove("disable_expansion_radios");
        prefs.remove("radio_opacity");
        prefs.remove("play_connection_sounds");
        prefs.remove("start_minimised");
        prefs.remove("minimise_to_tray");
        prefs.remove("idle_timeout_secs");
        prefs.remove("main_y");
        prefs.remove("main_w");
        prefs.remove("main_h");
        prefs.remove("background_intercom_key");
        prefs.remove("background_intercom_modifiers");
        prefs.insert("denoise_enabled".into(), true.into());
        prefs.insert("agc_target_db".into(), (-12).into());
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            data.preferences.allow_server_eam_preset,
            "upstream default true"
        );
        assert_eq!(
            (
                data.preferences.denoise_enabled,
                data.preferences.agc_target_db
            ),
            (true, -12),
            "v8 DSP settings are preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn worker_joins_with_unread_result() {
        let dir = tempfile::tempdir().unwrap();
        drop(Worker::start(Some(dir.path().join("profiles.json"))).unwrap());
    }
    #[test]
    fn v9_migrates_to_v10_mapping_routing_to_pan() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 9.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        for radio in old["presets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .flat_map(|preset| preset["radios"].as_array_mut().unwrap().iter_mut())
        {
            let radio = radio.as_object_mut().unwrap();
            radio.remove("simul");
            radio.remove("rx_only");
        }
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        legacy_routing_radios(&mut old);
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_server_eam_preset");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("bindings");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("tone_effects");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("dcs_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_noise_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("hf_noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_amount");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_encryption");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_allow_me");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_disallowed_tone");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_intercom_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mixdown");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        old["presets"][0]["radios"][0]["routing"] = "left".into();
        old["presets"][0]["radios"][1]["routing"] = "right".into();
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        let monitor = data.presets[0].monitor().unwrap();
        assert_eq!(monitor[1].pan(), -100);
        assert_eq!(monitor[2].pan(), 100);
        assert_eq!(monitor[3].pan(), 0);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v10_migrates_to_v11_with_default_bindings_and_preserved_prefs() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 10.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("bindings");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("tone_effects");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("dcs_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_noise_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("hf_noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_amount");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_encryption");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_allow_me");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_disallowed_tone");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_intercom_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mixdown");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.bindings, default_bindings());
        assert_eq!(data.preferences.tone_effects, 0);
        assert!(data.preferences.allow_server_eam_preset);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Duplicate chords are invalid at decode.
        let mut invalid = serde_json::to_value(&data).unwrap();
        invalid["preferences"]["bindings"][1] = invalid["preferences"]["bindings"][0].clone();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn v11_migrates_to_v13_with_tones_off_and_preserved_bindings() {
        let mut custom = example();
        custom.preferences.bindings[0] = None;
        custom.preferences.bindings[12] = custom.preferences.bindings[13];
        custom.preferences.bindings[13] = None;
        let mut old = serde_json::to_value(&custom).unwrap();
        old["version"] = 11.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("tone_effects");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("dcs_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_noise_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("hf_noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_amount");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_encryption");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_allow_me");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_disallowed_tone");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_intercom_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mixdown");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.bindings, custom.preferences.bindings);
        assert_eq!(data.preferences.tone_effects, 0, "tones default off");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Tone bits outside the u8 range are invalid at decode.
        let mut invalid = serde_json::to_value(&data).unwrap();
        invalid["preferences"]["tone_effects"] = 256.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
        // Valid tone bits roundtrip.
        let mut toned = data;
        toned.preferences.tone_effects = 255;
        assert_eq!(decode(&serde_json::to_vec(&toned).unwrap()).unwrap(), toned);
    }
    #[test]
    fn v12_migrates_to_v13_preserving_tone_bits() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 12.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("dcs_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_noise_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("hf_noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_amount");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_encryption");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_allow_me");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_disallowed_tone");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_intercom_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mixdown");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        old["preferences"]["tone_effects"] = 0b1100_0101.into();
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.tone_effects, 0b1100_0101);
        assert!(!data.preferences.dcs_enabled);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v13_migrates_to_v14_with_link_off_and_flag_roundtrips() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 13.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("dcs_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_noise_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("hf_noise_gain_db");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_amount");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("effects_encryption");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_allow_me");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_disallowed_tone");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_intercom_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ambient_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mixdown");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(!data.preferences.dcs_enabled, "v13 files link off");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // The flag itself roundtrips at v14.
        let mut linked = data;
        linked.preferences.dcs_enabled = true;
        assert_eq!(
            decode(&serde_json::to_vec(&linked).unwrap()).unwrap(),
            linked
        );
    }
    #[test]
    fn v14_migrates_to_v15_with_background_noise_off_and_preserved_dcs() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 14.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]["dcs_enabled"] = true.into();
        for field in [
            "background_noise_enabled",
            "noise_gain_db",
            "hf_noise_gain_db",
            "effects_amount",
            "effects_encryption",
            "recording_enabled",
            "recording_allow_me",
            "recording_disallowed_tone",
            "recording_mixdown",
            "recording_opus",
            "recording_bitrate_kbps",
            "recording_per_speaker",
            "joystick_modifier_button",
            "joystick_axis",
            "joystick_pov",
            "server_preset_selection",
            "ptt_start_delay_ms",
            "ptt_release_delay_ms",
            "show_transmitter_name",
            "auto_connect",
            "auto_connect_mismatch_prompt",
            "light_theme",
            "last_server",
            "always_allow_hotas_controls",
            "always_allow_transponder_overlay",
            "allow_dcs_ptt",
            "rotary_style_increment",
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
            "overlay_enabled",
            "recording_dir",
            "overlay_x",
            "overlay_y",
            "overlay_w",
            "overlay_h",
            "main_x",
            "main_y",
            "main_w",
            "main_h",
            "background_intercom_key",
            "background_intercom_modifiers",
            "ambient_enabled",
            "ambient_intercom_enabled",
            "ambient_volume",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.dcs_enabled, "v14 flag preserved");
        assert!(!data.preferences.background_noise_enabled);
        assert_eq!(data.preferences.noise_gain_db, 0);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Out-of-range gains are invalid at decode; in-range roundtrips.
        let mut invalid = serde_json::to_value(&data).unwrap();
        invalid["preferences"]["noise_gain_db"] = 21.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
        let mut noisy = data;
        noisy.preferences.background_noise_enabled = true;
        noisy.preferences.noise_gain_db = -40;
        noisy.preferences.hf_noise_gain_db = 20;
        assert_eq!(decode(&serde_json::to_vec(&noisy).unwrap()).unwrap(), noisy);
    }
    #[test]
    fn v15_migrates_to_v16_with_effects_off_and_preserved_background() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 15.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]["background_noise_enabled"] = true.into();
        old["preferences"]["noise_gain_db"] = (-12).into();
        for field in [
            "effects_amount",
            "effects_encryption",
            "recording_enabled",
            "recording_allow_me",
            "recording_disallowed_tone",
            "recording_mixdown",
            "recording_opus",
            "recording_bitrate_kbps",
            "recording_per_speaker",
            "joystick_modifier_button",
            "joystick_axis",
            "joystick_pov",
            "server_preset_selection",
            "ptt_start_delay_ms",
            "ptt_release_delay_ms",
            "show_transmitter_name",
            "auto_connect",
            "auto_connect_mismatch_prompt",
            "light_theme",
            "last_server",
            "always_allow_hotas_controls",
            "always_allow_transponder_overlay",
            "allow_dcs_ptt",
            "rotary_style_increment",
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
            "overlay_enabled",
            "recording_dir",
            "overlay_x",
            "overlay_y",
            "overlay_w",
            "overlay_h",
            "main_x",
            "main_y",
            "main_w",
            "main_h",
            "background_intercom_key",
            "background_intercom_modifiers",
            "ambient_enabled",
            "ambient_intercom_enabled",
            "ambient_volume",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.background_noise_enabled);
        assert_eq!(data.preferences.noise_gain_db, -12);
        assert_eq!(data.preferences.effects_amount, 0, "effects default off");
        assert!(data.preferences.effects_encryption);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Amount over 100 is invalid; in-range values roundtrip.
        let mut invalid = serde_json::to_value(&data).unwrap();
        invalid["preferences"]["effects_amount"] = 101.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
        let mut effected = data;
        effected.preferences.effects_amount = 100;
        effected.preferences.effects_encryption = false;
        assert_eq!(
            decode(&serde_json::to_vec(&effected).unwrap()).unwrap(),
            effected
        );
    }
    #[test]
    fn v16_migrates_to_v17_with_recording_off_and_preserved_effects() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 16.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]["effects_amount"] = 55.into();
        for field in [
            "recording_enabled",
            "recording_allow_me",
            "recording_disallowed_tone",
            "recording_mixdown",
            "recording_opus",
            "recording_bitrate_kbps",
            "recording_per_speaker",
            "joystick_modifier_button",
            "joystick_axis",
            "joystick_pov",
            "server_preset_selection",
            "ptt_start_delay_ms",
            "ptt_release_delay_ms",
            "show_transmitter_name",
            "auto_connect",
            "auto_connect_mismatch_prompt",
            "light_theme",
            "last_server",
            "always_allow_hotas_controls",
            "always_allow_transponder_overlay",
            "allow_dcs_ptt",
            "rotary_style_increment",
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
            "overlay_enabled",
            "recording_dir",
            "overlay_x",
            "overlay_y",
            "overlay_w",
            "overlay_h",
            "main_x",
            "main_y",
            "main_w",
            "main_h",
            "background_intercom_key",
            "background_intercom_modifiers",
            "ambient_enabled",
            "ambient_intercom_enabled",
            "ambient_volume",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.effects_amount, 55);
        assert!(
            !data.preferences.recording_enabled,
            "recording defaults off"
        );
        assert!(!data.preferences.recording_allow_me);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut recording = data;
        recording.preferences.recording_enabled = true;
        recording.preferences.recording_allow_me = true;
        recording.preferences.recording_disallowed_tone = true;
        assert_eq!(
            decode(&serde_json::to_vec(&recording).unwrap()).unwrap(),
            recording
        );
    }
    #[test]
    fn v17_migrates_to_v18_with_ambient_off_and_preserved_recording() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 17.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]["recording_enabled"] = true.into();
        for field in [
            "ambient_enabled",
            "ambient_intercom_enabled",
            "ambient_volume",
            "recording_mixdown",
            "recording_opus",
            "recording_bitrate_kbps",
            "recording_per_speaker",
            "joystick_modifier_button",
            "joystick_axis",
            "joystick_pov",
            "server_preset_selection",
            "ptt_start_delay_ms",
            "ptt_release_delay_ms",
            "show_transmitter_name",
            "auto_connect",
            "auto_connect_mismatch_prompt",
            "light_theme",
            "last_server",
            "always_allow_hotas_controls",
            "always_allow_transponder_overlay",
            "allow_dcs_ptt",
            "rotary_style_increment",
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
            "overlay_enabled",
            "recording_dir",
            "overlay_x",
            "overlay_y",
            "overlay_w",
            "overlay_h",
            "main_x",
            "main_y",
            "main_w",
            "main_h",
            "background_intercom_key",
            "background_intercom_modifiers",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.recording_enabled, "v17 flag preserved");
        assert!(!data.preferences.ambient_enabled, "ambient defaults off");
        assert_eq!(data.preferences.ambient_volume, 100);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut invalid = serde_json::to_value(&data).unwrap();
        invalid["preferences"]["ambient_volume"] = 101.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
        let mut ambient = data;
        ambient.preferences.ambient_enabled = true;
        ambient.preferences.ambient_intercom_enabled = true;
        ambient.preferences.ambient_volume = 40;
        assert_eq!(
            decode(&serde_json::to_vec(&ambient).unwrap()).unwrap(),
            ambient
        );
    }
    #[test]
    fn v18_migrates_to_v19_with_mixdown_off_and_preserved_ambient() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 18.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]["ambient_enabled"] = true.into();
        old["preferences"]["ambient_volume"] = 40.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mixdown");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.ambient_enabled, "v18 flag preserved");
        assert_eq!(data.preferences.ambient_volume, 40);
        assert!(
            !data.preferences.recording_mixdown,
            "mixdown defaults to per-radio files"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut mixed = data;
        mixed.preferences.recording_mixdown = true;
        assert_eq!(decode(&serde_json::to_vec(&mixed).unwrap()).unwrap(), mixed);
    }
    #[test]
    fn v19_migrates_to_v20_with_wav_default_and_preserved_mixdown() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 19.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        if let Some(bindings) = old["preferences"]["bindings"].as_array_mut() {
            bindings.truncate(16);
        }
        old["preferences"]["recording_mixdown"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_opus");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.recording_mixdown, "v19 flag preserved");
        assert!(
            !data.preferences.recording_opus,
            "format defaults to WAV files"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut opus = data;
        opus.preferences.recording_opus = true;
        assert_eq!(decode(&serde_json::to_vec(&opus).unwrap()).unwrap(), opus);
    }
    #[test]
    fn v20_migrates_to_v21_with_padded_bindings_and_preserved_format() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 20.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(16);
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.bindings.len(), BINDING_COUNT);
        assert_eq!(
            &data.preferences.bindings[..16],
            &default_bindings()[..16],
            "legacy chords preserved in order"
        );
        assert_eq!(
            data.preferences.bindings[16], None,
            "volume up starts unbound"
        );
        assert_eq!(
            data.preferences.bindings[17], None,
            "volume down starts unbound"
        );
        assert_eq!(
            data.preferences,
            example().preferences,
            "everything else preserved (v20 file was current example)"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v21_migrates_to_v22_with_padded_bindings_and_preserved_volume() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 21.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(18);
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.bindings.len(), BINDING_COUNT);
        assert_eq!(&data.preferences.bindings[..18], &default_bindings()[..18]);
        assert_eq!(
            data.preferences.bindings[18], None,
            "intercom PTT starts unbound"
        );
        assert_eq!(data.preferences, example().preferences);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v22_migrates_to_v23_with_default_bitrate_and_preserved_format() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 22.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["recording_opus"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_bitrate_kbps");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.recording_opus, "v22 flag preserved");
        assert_eq!(
            data.preferences.recording_bitrate_kbps, 64,
            "bitrate defaults to 64 kbit/s"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut hq = data;
        hq.preferences.recording_bitrate_kbps = 192;
        assert_eq!(decode(&serde_json::to_vec(&hq).unwrap()).unwrap(), hq);
    }
    #[test]
    fn v23_migrates_to_v24_with_per_speaker_off_and_preserved_bitrate() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 23.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["recording_bitrate_kbps"] = 192.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_per_speaker");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.recording_bitrate_kbps, 192);
        assert!(
            !data.preferences.recording_per_speaker,
            "per-speaker defaults to per-radio files"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut split = data;
        split.preferences.recording_per_speaker = true;
        assert_eq!(decode(&serde_json::to_vec(&split).unwrap()).unwrap(), split);
    }
    #[test]
    fn v24_migrates_to_v25_with_no_joystick_modifier_and_preserved_per_speaker() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 24.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["recording_per_speaker"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_modifier_button");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.recording_per_speaker, "v24 flag preserved");
        assert_eq!(
            data.preferences.joystick_modifier_button, 255,
            "modifier defaults to none"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut modified = data;
        modified.preferences.joystick_modifier_button = 3;
        assert_eq!(
            decode(&serde_json::to_vec(&modified).unwrap()).unwrap(),
            modified
        );
        let mut invalid = modified.clone();
        invalid.preferences.joystick_modifier_button = 200;
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid),
            "out-of-range modifier rejected"
        );
    }
    #[test]
    fn v25_migrates_to_v26_with_no_joystick_axis_and_preserved_modifier() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 25.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["joystick_modifier_button"] = 4.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_axis");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            data.preferences.joystick_modifier_button, 4,
            "v25 modifier preserved"
        );
        assert_eq!(data.preferences.joystick_axis, 255, "axis defaults to none");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut axis = data;
        axis.preferences.joystick_axis = 1;
        assert_eq!(decode(&serde_json::to_vec(&axis).unwrap()).unwrap(), axis);
        let mut invalid = axis;
        invalid.preferences.joystick_axis = 200;
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid),
            "out-of-range axis rejected"
        );
    }
    #[test]
    fn v26_migrates_to_v27_with_overlay_off_and_preserved_axis() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 26.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["joystick_axis"] = 2.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.joystick_axis, 2, "v26 axis preserved");
        assert!(
            !data.preferences.overlay_enabled,
            "overlay defaults to hidden"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut shown = data;
        shown.preferences.overlay_enabled = true;
        assert_eq!(decode(&serde_json::to_vec(&shown).unwrap()).unwrap(), shown);
    }
    #[test]
    fn v27_migrates_to_v28_with_default_recording_dir_and_preserved_overlay() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 27.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["overlay_enabled"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_dir");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.overlay_enabled, "v27 flag preserved");
        assert!(
            data.preferences.recording_dir.is_empty(),
            "no override defaults to the profile-adjacent folder"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut custom = data;
        custom.preferences.recording_dir = "/tmp/my-recordings".into();
        assert_eq!(
            decode(&serde_json::to_vec(&custom).unwrap()).unwrap(),
            custom
        );
    }
    #[test]
    fn v28_migrates_to_v29_with_no_keyboard_intercom_and_preserved_dir() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 28.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["recording_dir"] = "/tmp/rec".into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_key");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("background_intercom_modifiers");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.recording_dir, "/tmp/rec");
        assert_eq!(
            data.preferences.overlay_x, None,
            "position defaults to none"
        );
        assert_eq!(
            data.preferences.background_intercom_key, 0,
            "intercom chord defaults to none"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut chord = data;
        chord.preferences.background_intercom_key = 11;
        chord.preferences.background_intercom_modifiers = 2;
        assert_eq!(decode(&serde_json::to_vec(&chord).unwrap()).unwrap(), chord);
        // Identical chords are rejected.
        let mut clash = chord.clone();
        clash.preferences.background_intercom_key = clash.preferences.background_key;
        clash.preferences.background_intercom_modifiers = clash.preferences.background_modifiers;
        assert_eq!(
            decode(&serde_json::to_vec(&clash).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn v29_migrates_to_v30_with_no_overlay_position_and_preserved_intercom() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 29.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["background_intercom_key"] = 11.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_y");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            data.preferences.background_intercom_key, 11,
            "v29 chord preserved"
        );
        assert_eq!(
            data.preferences.overlay_x, None,
            "position defaults to none"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.overlay_x = Some(400);
        placed.preferences.overlay_y = Some(300);
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
    }
    #[test]
    fn v30_migrates_to_v31_with_no_overlay_size_and_preserved_position() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 30.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["overlay_x"] = 400.into();
        old["preferences"]["overlay_y"] = 300.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_w");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("overlay_h");
        old["preferences"].as_object_mut().unwrap().remove("main_x");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"].as_object_mut().unwrap().remove("main_y");
        old["preferences"].as_object_mut().unwrap().remove("main_w");
        old["preferences"].as_object_mut().unwrap().remove("main_h");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            data.preferences.overlay_x,
            Some(400),
            "v30 position preserved"
        );
        assert_eq!(data.preferences.overlay_w, None, "size defaults to none");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut sized = data;
        sized.preferences.overlay_w = Some(440);
        sized.preferences.overlay_h = Some(520);
        assert_eq!(decode(&serde_json::to_vec(&sized).unwrap()).unwrap(), sized);
    }
    #[test]
    fn v31_migrates_to_v32_with_no_main_geometry_and_preserved_overlay_size() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 31.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["overlay_w"] = 440.into();
        old["preferences"]["overlay_h"] = 520.into();
        for field in [
            "main_x",
            "main_y",
            "main_w",
            "main_h",
            "joystick_pov",
            "server_preset_selection",
            "ptt_start_delay_ms",
            "ptt_release_delay_ms",
            "show_transmitter_name",
            "auto_connect",
            "auto_connect_mismatch_prompt",
            "light_theme",
            "last_server",
            "always_allow_hotas_controls",
            "always_allow_transponder_overlay",
            "allow_dcs_ptt",
            "rotary_style_increment",
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.overlay_w, Some(440), "v31 size preserved");
        assert_eq!(data.preferences.main_x, None, "geometry defaults to none");
        assert_eq!(data.preferences.main_w, None);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.main_x = Some(120);
        placed.preferences.main_y = Some(80);
        placed.preferences.main_w = Some(1280);
        placed.preferences.main_h = Some(900);
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
    }
    #[test]
    fn v32_migrates_to_v35_with_no_pov_and_preserved_axis() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 32.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        old["preferences"]["joystick_axis"] = 3.into();
        old["preferences"]["joystick_pov"] = 13.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("joystick_pov");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.joystick_axis, 3, "v32 axis preserved");
        assert_eq!(data.preferences.joystick_pov, 255, "pov defaults to none");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.joystick_pov = 13;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
        let mut invalid = serde_json::to_value(&placed).unwrap();
        // 255 is the valid "none" sentinel; an out-of-range hat is not.
        invalid["preferences"]["joystick_pov"] = 200.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn v33_migrates_to_v35_with_unbound_channel_bindings() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 33.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["joystick_pov"] = 13.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        old["preferences"]["bindings"]
            .as_array_mut()
            .unwrap()
            .truncate(19);
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.joystick_pov, 13, "v33 pov preserved");
        assert_eq!(
            data.preferences.server_preset_selection, 2,
            "selection defaults to both"
        );
        assert_eq!(data.preferences.bindings.len(), 21);
        assert_eq!(data.preferences.bindings[19], None, "channel up unbound");
        assert_eq!(data.preferences.bindings[20], None, "channel down unbound");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v34_migrates_to_v36_with_default_selection_and_preserved_pov() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 34.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["joystick_pov"] = 13.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("server_preset_selection");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.joystick_pov, 13, "v34 pov preserved");
        assert_eq!(
            data.preferences.server_preset_selection, 2,
            "selection defaults to both"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.server_preset_selection = 1;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
        let mut invalid = serde_json::to_value(&placed).unwrap();
        invalid["preferences"]["server_preset_selection"] = 3.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn v35_migrates_to_v37_with_zero_delays_and_preserved_selection() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 35.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["server_preset_selection"] = 1.into();
        old["preferences"]["ptt_start_delay_ms"] = 500.into();
        old["preferences"]["ptt_release_delay_ms"] = 1000.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_start_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("ptt_release_delay_ms");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(
            data.preferences.server_preset_selection, 1,
            "v35 selection preserved"
        );
        assert_eq!(data.preferences.ptt_start_delay_ms, 0, "delays default 0");
        assert_eq!(data.preferences.ptt_release_delay_ms, 0);
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.ptt_start_delay_ms = 500;
        placed.preferences.ptt_release_delay_ms = 1000;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
        let mut invalid = serde_json::to_value(&placed).unwrap();
        invalid["preferences"]["ptt_start_delay_ms"] = 1001.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn v36_migrates_to_v38_with_transmitter_names_shown_and_preserved_delays() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 36.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["ptt_start_delay_ms"] = 500.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("show_transmitter_name");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            data.preferences.show_transmitter_name,
            "names shown by default (upstream default)"
        );
        assert_eq!(data.preferences.ptt_start_delay_ms, 500, "delay preserved");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.show_transmitter_name = false;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
    }
    #[test]
    fn v37_migrates_to_v39_with_autoconnect_on_and_preserved_transmitter_choice() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 37.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["show_transmitter_name"] = false.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("auto_connect_mismatch_prompt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.auto_connect, "auto-connect defaults on");
        assert!(
            data.preferences.auto_connect_mismatch_prompt,
            "mismatch prompt defaults on"
        );
        assert!(
            !data.preferences.show_transmitter_name,
            "v37 transmitter choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v38_migrates_to_v40_with_dark_theme_and_preserved_autoconnect() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 38.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["auto_connect"] = false.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("light_theme");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(!data.preferences.light_theme, "dark by default");
        assert!(
            !data.preferences.auto_connect,
            "v38 auto-connect choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.light_theme = true;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
    }
    #[test]
    fn binding_profile_roundtrips_input_fields_only() {
        let prefs = Preferences {
            ptt_key: 4,
            background_mode: 2,
            joystick_button: 9,
            joystick_axis: 3,
            ..Default::default()
        };
        let profile = BindingProfile::new("Helicopter", &prefs).unwrap();
        assert!(profile.valid());
        let mut applied = Preferences::default();
        profile.apply_to(&mut applied);
        assert_eq!(applied.ptt_key, 4);
        assert_eq!(applied.background_mode, 2);
        assert_eq!(applied.joystick_button, 9);
        assert_eq!(applied.joystick_axis, 3);
        assert_eq!(applied.bindings, prefs.bindings);
        assert_eq!(applied.mic_gain, 100, "non-input fields untouched");
        assert!(
            BindingProfile::new("  ", &prefs).is_err(),
            "blank name rejected"
        );
        assert!(BindingProfile::new(&"x".repeat(65), &prefs).is_err());
        let mut bad = profile.clone();
        bad.joystick_axis = 200;
        assert!(!bad.valid(), "out-of-range joystick axis rejected");
    }
    #[test]
    fn binding_profile_copy_and_rename_validate_names() {
        let prefs = Preferences::default();
        let mut data = Data::default();
        data.binding_profiles
            .push(BindingProfile::new("Helicopter", &prefs).unwrap());
        let at = data.copy_binding_profile(0, "Fixed wing").unwrap();
        assert_eq!(at, 1);
        assert_eq!(data.binding_profiles[1].name, "Fixed wing");
        assert_eq!(
            data.binding_profiles[1].bindings, data.binding_profiles[0].bindings,
            "copy duplicates the binding table"
        );
        assert!(
            data.copy_binding_profile(0, "Helicopter").is_err(),
            "duplicate name"
        );
        assert!(data.copy_binding_profile(9, "Other").is_err(), "bad index");
        assert!(data.copy_binding_profile(0, "  ").is_err(), "blank name");
        data.rename_binding_profile(1, "Trainer").unwrap();
        assert_eq!(data.binding_profiles[1].name, "Trainer");
        assert!(data.rename_binding_profile(1, "Helicopter").is_err());
        assert!(data.rename_binding_profile(9, "Other").is_err());
        assert!(data.valid(), "renamed set stays valid");
    }
    #[test]
    fn v39_migrates_to_v42_with_empty_last_server_and_preserved_theme() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 39.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["light_theme"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("last_server");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_hotas_controls");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("always_allow_transponder_overlay");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("allow_dcs_ptt");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.last_server, "", "no last server yet");
        assert!(data.preferences.light_theme, "v39 theme preserved");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.last_server = "example.org:5002".into();
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
        let mut invalid = serde_json::to_value(&placed).unwrap();
        invalid["preferences"]["last_server"] = "no port here".into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid),
            "unparseable last server rejected"
        );
    }
    #[test]
    fn v41_migrates_to_v43_with_control_forces_defaulted() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 41.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["last_server"] = "example.org:5002".into();
        for field in [
            "always_allow_hotas_controls",
            "always_allow_transponder_overlay",
            "allow_dcs_ptt",
            "rotary_style_increment",
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(!data.preferences.always_allow_hotas_controls);
        assert!(!data.preferences.always_allow_transponder_overlay);
        assert!(
            data.preferences.allow_dcs_ptt,
            "cockpit PTT allowed by default"
        );
        assert_eq!(
            data.preferences.last_server, "example.org:5002",
            "v41 last server preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v42_migrates_to_v44_with_plain_increments_and_preserved_forces() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 42.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["always_allow_hotas_controls"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("rotary_style_increment");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("nato_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("havequick_tone_volume");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            !data.preferences.rotary_style_increment,
            "plain increments by default"
        );
        assert!(
            data.preferences.always_allow_hotas_controls,
            "v42 force choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.rotary_style_increment = true;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
    }
    #[test]
    fn v43_migrates_to_v45_with_unity_tone_volumes_and_preserved_rotary() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 43.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["rotary_style_increment"] = true.into();
        for field in [
            "nato_tone_volume",
            "havequick_tone_volume",
            "instructor_mode_enabled",
            "intercom_channel",
            "disable_expansion_radios",
            "radio_opacity",
            "play_connection_sounds",
            "start_minimised",
            "minimise_to_tray",
            "idle_timeout_secs",
        ] {
            old["preferences"].as_object_mut().unwrap().remove(field);
        }
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.nato_tone_volume, 100, "unity by default");
        assert_eq!(data.preferences.havequick_tone_volume, 100);
        assert!(
            data.preferences.rotary_style_increment,
            "v43 rotary choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.nato_tone_volume = 150;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
        let mut invalid = serde_json::to_value(&placed).unwrap();
        invalid["preferences"]["havequick_tone_volume"] = 201.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid)
        );
    }
    #[test]
    fn v44_migrates_to_v46_with_instructor_off_and_preserved_tone_volumes() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 44.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["nato_tone_volume"] = 150.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("instructor_mode_enabled");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            !data.preferences.instructor_mode_enabled,
            "instructor mode off by default"
        );
        assert_eq!(
            data.preferences.nato_tone_volume, 150,
            "v44 tone volume preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v45_migrates_to_v47_with_no_seat_and_preserved_instructor() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 45.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["instructor_mode_enabled"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("intercom_channel");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.intercom_channel, 0, "no seat recorded yet");
        assert!(
            data.preferences.instructor_mode_enabled,
            "v45 instructor choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.intercom_channel = 7;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
    }
    #[test]
    fn v46_migrates_to_v48_with_expansion_allowed_and_preserved_seat() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 46.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["intercom_channel"] = 7.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("disable_expansion_radios");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            !data.preferences.disable_expansion_radios,
            "expansion allowed by default"
        );
        assert_eq!(data.preferences.intercom_channel, 7, "v46 seat preserved");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v47_migrates_to_v49_with_opaque_overlay_and_preserved_expansion_choice() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 47.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["disable_expansion_radios"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("radio_opacity");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.radio_opacity, 100, "opaque by default");
        assert!(
            data.preferences.disable_expansion_radios,
            "v47 expansion choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        let mut placed = data;
        placed.preferences.radio_opacity = 55;
        assert_eq!(
            decode(&serde_json::to_vec(&placed).unwrap()).unwrap(),
            placed
        );
        let mut invalid = serde_json::to_value(&placed).unwrap();
        invalid["preferences"]["radio_opacity"] = 5.into();
        assert_eq!(
            decode(&serde_json::to_vec(&invalid).unwrap()),
            Err(StoreError::Invalid),
            "opacity below the floor rejected"
        );
    }
    #[test]
    fn v48_migrates_to_v50_with_connection_sounds_on_and_preserved_opacity() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 48.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["radio_opacity"] = 55.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("play_connection_sounds");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            data.preferences.play_connection_sounds,
            "connection sounds on by default"
        );
        assert_eq!(data.preferences.radio_opacity, 55, "v48 opacity preserved");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v49_migrates_to_v51_with_window_shown_and_preserved_connection_sounds() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 49.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["play_connection_sounds"] = false.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("start_minimised");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(!data.preferences.start_minimised, "window shown by default");
        assert!(
            !data.preferences.play_connection_sounds,
            "v49 connection-sound choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v50_migrates_to_v52_with_taskbar_minimise_and_preserved_start_choice() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 50.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["start_minimised"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("minimise_to_tray");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(
            !data.preferences.minimise_to_tray,
            "taskbar minimise by default"
        );
        assert!(
            data.preferences.start_minimised,
            "v50 start-minimised choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v51_migrates_to_v53_with_default_idle_timeout_and_preserved_tray_choice() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 51.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old.as_object_mut().unwrap().remove("binding_profiles");
        old["preferences"]["minimise_to_tray"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.idle_timeout_secs, 600, "upstream default");
        assert!(
            data.preferences.minimise_to_tray,
            "v51 minimise-to-tray choice preserved"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
    }
    #[test]
    fn v52_migrates_to_v54_bindings_only_profile_stays_settings_less() {
        let profile = BindingProfile::new("Legacy", &example().preferences).unwrap();
        let mut profile_value = serde_json::to_value(&profile).unwrap();
        profile_value.as_object_mut().unwrap().remove("settings");
        profile_value.as_object_mut().unwrap().remove("radios");
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 52.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old["binding_profiles"] = serde_json::Value::Array(vec![profile_value.clone()]);
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.binding_profiles.len(), 1);
        assert_eq!(data.binding_profiles[0].name, "Legacy");
        assert!(
            data.binding_profiles[0].settings.is_none(),
            "pre-v53 profiles stay bindings-only"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Strictness: a v52 file must not smuggle a settings snapshot.
        let mut tampered = profile_value;
        tampered
            .as_object_mut()
            .unwrap()
            .insert("settings".into(), serde_json::Value::Null);
        old["binding_profiles"] = serde_json::Value::Array(vec![tampered]);
        assert!(decode(&serde_json::to_vec(&old).unwrap()).is_err());
    }
    #[test]
    fn v51_file_with_profile_decodes_preserving_it() {
        // Regression: LegacyV41..V51 lacked `binding_profiles`, so
        // files written by v41-v51 builds containing profiles were
        // rejected (deny_unknown_fields) by later builds.
        let profile = BindingProfile::new("Kept", &example().preferences).unwrap();
        let mut profile_value = serde_json::to_value(&profile).unwrap();
        profile_value.as_object_mut().unwrap().remove("settings");
        profile_value.as_object_mut().unwrap().remove("radios");
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 51.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old["binding_profiles"] = serde_json::Value::Array(vec![profile_value]);
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("idle_timeout_secs");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.binding_profiles.len(), 1);
        assert_eq!(data.binding_profiles[0].name, "Kept");
        assert_eq!(data.preferences.idle_timeout_secs, 600);
    }
    #[test]
    fn profile_settings_snapshot_restores_subset_only() {
        let mut prefs = Preferences {
            effects_amount: 55,
            instructor_mode_enabled: true,
            intercom_channel: 7,
            ptt_start_delay_ms: 500,
            ..Preferences::default()
        };
        let profile = BindingProfile::new("Snap", &prefs).unwrap();
        assert_eq!(
            profile.settings.as_ref().unwrap().effects_amount,
            55,
            "snapshot captured at save"
        );
        prefs.effects_amount = 0;
        prefs.instructor_mode_enabled = false;
        prefs.intercom_channel = 0;
        prefs.ptt_start_delay_ms = 0;
        prefs.last_server = "127.0.0.1:5002".into();
        profile.apply_to(&mut prefs);
        assert_eq!(prefs.effects_amount, 55, "subset restored");
        assert!(prefs.instructor_mode_enabled, "subset restored");
        assert_eq!(prefs.intercom_channel, 7, "subset restored");
        assert_eq!(prefs.ptt_start_delay_ms, 500, "subset restored");
        assert_eq!(
            prefs.last_server, "127.0.0.1:5002",
            "global field untouched"
        );
    }
    #[test]
    fn v53_migrates_to_v54_profile_without_radios_stays_radioless() {
        let profile = BindingProfile::new("Legacy", &example().preferences).unwrap();
        let mut profile_value = serde_json::to_value(&profile).unwrap();
        profile_value.as_object_mut().unwrap().remove("radios");
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 53.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        old["binding_profiles"] = serde_json::Value::Array(vec![profile_value.clone()]);
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.binding_profiles.len(), 1);
        assert!(
            data.binding_profiles[0].settings.is_some(),
            "v53 settings snapshot preserved"
        );
        assert!(
            data.binding_profiles[0].radios.is_none(),
            "pre-v54 profiles stay radioless"
        );
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Strictness: a v53 file must not smuggle a radios snapshot.
        let mut tampered = profile_value;
        tampered
            .as_object_mut()
            .unwrap()
            .insert("radios".into(), serde_json::Value::Null);
        old["binding_profiles"] = serde_json::Value::Array(vec![tampered]);
        assert!(decode(&serde_json::to_vec(&old).unwrap()).is_err());
    }
    #[test]
    fn v54_migrates_to_v55_with_mp3_off_and_preserved_opus() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 54.into();
        old["preferences"]["recording_opus"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("recording_mp3");
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert!(data.preferences.recording_opus, "opus choice preserved");
        assert!(!data.preferences.recording_mp3, "mp3 defaults off");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Strictness: a v54 file smuggling the v55 field is rejected.
        old["preferences"]["recording_mp3"] = false.into();
        assert!(decode(&serde_json::to_vec(&old).unwrap()).is_err());
    }
    #[test]
    fn v55_migrates_to_v56_with_language_default_and_preserved_mp3() {
        let mut old = serde_json::to_value(example()).unwrap();
        old["version"] = 55.into();
        old["preferences"]["recording_mp3"] = true.into();
        old["preferences"]
            .as_object_mut()
            .unwrap()
            .remove("language");
        let data = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(data.version, 56);
        assert_eq!(data.preferences.language, 0, "language defaults to system");
        assert!(data.preferences.recording_mp3, "mp3 choice preserved");
        assert_eq!(decode(&serde_json::to_vec(&data).unwrap()).unwrap(), data);
        // Strictness: a v55 file smuggling the v56 field is rejected.
        old["preferences"]["language"] = 2.into();
        assert!(decode(&serde_json::to_vec(&old).unwrap()).is_err());
    }
    #[test]
    fn profile_radios_snapshot_roundtrips_and_converts() {
        let mut profile = BindingProfile::new("Snap", &example().preferences).unwrap();
        profile
            .capture_radios(&example().presets[0].radios(), &DEFAULT_MONITOR)
            .unwrap();
        let radios = profile.profile_radios().unwrap();
        assert_eq!(radios[1].frequency_hz, 251_000_000.0);
        assert_eq!(radios[1].encryption_key, Some(7));
        assert!(profile.profile_monitor().is_some());
        let mut data = example();
        data.binding_profiles.push(profile);
        let decoded = decode(&serde_json::to_vec(&data).unwrap()).unwrap();
        assert_eq!(decoded, data, "radios snapshot survives a roundtrip");
    }
    #[test]
    fn background_bindings_roundtrip_and_v4_migrates_without_enabling_input() {
        let mut data = example();
        data.preferences.background_mode = 2;
        data.preferences.background_key = 12;
        data.preferences.background_modifiers = 6;
        data.preferences.joystick_guid = "0123456789abcdef0123456789abcdef".into();
        data.preferences.joystick_button = 127;
        let bytes = serde_json::to_vec(&data).unwrap();
        assert_eq!(decode(&bytes).unwrap(), data);
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(!text.contains("instance"));
        assert!(!text.contains("held"));
        assert!(!text.contains("background_enabled"));
        let mut legacy = serde_json::to_value(&data).unwrap();
        legacy["version"] = 4.into();
        legacy.as_object_mut().unwrap().remove("binding_profiles");
        legacy_routing_radios(&mut legacy);
        legacy["preferences"] = serde_json::json!({"ptt_key": 12});
        let migrated = decode(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(migrated.presets, data.presets);
        assert_eq!(
            migrated.preferences,
            Preferences {
                ptt_key: 12,
                ..Default::default()
            }
        );
        legacy["preferences"]["background_mode"] = 2.into();
        assert_eq!(
            decode(&serde_json::to_vec(&legacy).unwrap()),
            Err(StoreError::Invalid)
        );
        for field in ["background_key", "background_modifiers", "joystick_button"] {
            let mut invalid = serde_json::to_value(&data).unwrap();
            invalid["preferences"][field] = 255.into();
            assert_eq!(
                decode(&serde_json::to_vec(&invalid).unwrap()),
                Err(StoreError::Invalid)
            );
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "dialog_tests.rs"]
mod dialog_tests;
