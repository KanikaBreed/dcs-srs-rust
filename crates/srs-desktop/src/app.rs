#![forbid(unsafe_code)]
use crate::{
    devices,
    input::UiInput,
    keyboard,
    profiles::{self, Command, Data, Preset, Server, Worker},
    session::{Config, Edit, Handle, Problem, frequency},
    ui::{BindingRow, MainWindow, OverlayWindow, PeerRow, PolicyRow, RadioRow, Strings, Theme},
};
use slint::winit_030::{
    EventResult, WinitWindowAccessor,
    winit::event::{ElementState, WindowEvent},
};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use srs_client::receive::{DEFAULT_MONITOR, Monitor, RadioLevel};
use srs_client::{
    RADIO_COUNT, Radio,
    commands::{RadioChange, RadioEdit},
    disabled_radios,
};
use srs_device::native::DeviceInfo;
use srs_protocol::voice::Modulation;
use srs_toc::{Phase, held::Input};
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

struct App {
    handle: Option<Handle>,
    diagnostic: Option<srs_device::diagnostic::Probe>,
    ptt: UiInput,
    /// Dedicated intercom PTT hold (bound action 18): while held,
    /// published intents press slot 0, taking precedence over the
    /// normal foreground PTT intent (upstream `PTTPressed` order).
    intercom_held: bool,
    intercom_generation: u64,
    /// Compact always-on-top radio strip (created hidden at setup).
    overlay: Option<OverlayWindow>,
    /// Last on-screen overlay position (physical px), captured on
    /// hide and restored on show; persisted in preferences.
    overlay_position: Option<(i32, i32)>,
    /// Last overlay size (physical px), captured/restored with the
    /// position; persisted in preferences.
    overlay_size: Option<(u32, u32)>,
    /// Main window position/size (physical px), captured each tick
    /// and restored after preferences load; persisted likewise.
    main_position: Option<(i32, i32)>,
    main_size: Option<(u32, u32)>,
    /// Latest transponder state mirrored from the session
    /// snapshot for the overlay panel (mutations go back through
    /// the shared watch).
    transponder: Option<srs_client::TransponderState>,
    /// Latest DCS link/unit snapshot mirrors (the intercom-seat
    /// gate inputs for the overlay control).
    dcs_linked: bool,
    lua_unit_id: Option<u32>,
    dcs_control: i32,
    always_transponder_overlay: bool,
    start_minimised_applied: bool,
    /// System-tray icon (upstream always-on `NotifyIcon`); `None`
    /// when the desktop has no tray host. Events are polled in tick.
    tray: Option<crate::tray::Tray>,
    control_forces_sent: (bool, bool, bool, bool, bool),
    /// Latest server preset channels mirrored from session
    /// details, plus the overlay channel-combo sync guards
    /// (signature of the last pushed model, frequency bits of
    /// the last pushed selection index).
    server_presets: Vec<(String, Vec<srs_client::ServerPresetChannel>)>,
    /// Preset source selection (upstream ordinals 0/1/2), mirrored
    /// from the Settings combo each tick.
    preset_selection: u8,
    /// Client preset-file channels loaded at startup (normalized
    /// file-name keys), merged client-first like upstream's
    /// default selection mode.
    client_presets: Vec<(String, Vec<srs_client::ServerPresetChannel>)>,
    channel_presets_dir: Option<std::path::PathBuf>,
    channel_sync: String,
    channel_freq_sync: u64,
    /// Sync guards for the overlay per-row channel picker (same
    /// signature/frequency scheme, keyed additionally by slot).
    channel_picker_sync: String,
    channel_picker_freq_sync: u64,
    /// Active instructor link: (slot, radio snapshot to restore on
    /// stop). Upstream replaces the AWACS radio with an intercom
    /// clone of the student's unit; ours does the same on the
    /// selected slot, gated by ALLOW_INSTRUCTOR_MODE.
    instructor_active: Option<(usize, Radio)>,
    /// Server ALLOW_INSTRUCTOR_MODE mirrored from roster policy.
    instructor_allowed: bool,
    /// Last main-window preset index mirrored into the overlay
    /// picker (-2 = never synced): local overlay selections are
    /// not overwritten by the tick sync while the main index is
    /// unchanged.
    overlay_preset_synced: i32,
    /// Overlay hold-to-talk state (app-level, like intercom PTT):
    /// while held, published intents press the selected radio.
    overlay_ptt_held: bool,
    overlay_generation: u64,
    background: Option<srs_input::Worker>,
    background_revision: u64,
    joysticks: Vec<srs_input::Device>,
    wanted_joystick: String,
    radios: [Radio; RADIO_COUNT],
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    discovery: Option<devices::Worker>,
    discovering: bool,
    wanted_input: String,
    wanted_output: String,
    missing_input: Option<String>,
    missing_output: Option<String>,
    ptt_key: u8,
    bindings: [Option<profiles::KeyBinding>; profiles::BINDING_COUNT],
    capturing: Option<usize>,
    dcs_selected_seen: Option<usize>,
    dcs_suggestion_seen: Option<String>,
    /// Server address of the live/last connection (the mismatch
    /// comparison for DCS auto-connect suggestions).
    connected_server: String,
    /// Server-switch target waiting for the current session to
    /// finish disconnecting (or for the mismatch prompt answer).
    pending_autoconnect: Option<String>,
    recording_base_dir: String,
    /// Default recordings directory (profile-adjacent); an empty
    /// persisted override resolves back to this.
    default_recording_dir: String,
    modifiers: bool,
    ctrl: bool,
    shift: bool,
    alt: bool,
    details: srs_toc::observation::SessionDetails,
    pending: Option<u64>,
    pending_selection: Option<usize>,
    pending_monitor: Option<Monitor>,
    monitor: Monitor,
    storage: Option<Worker>,
    storage_busy: bool,
    load_preferences: bool,
    transfer: i32,
    profiles: Data,
    next_edit: u64,
    stopping: bool,
    last_problem: Problem,
    last_received: [u64; RADIO_COUNT],
    restore_monitor: bool,
    rx_until: [Instant; RADIO_COUNT],
    rx_active: [bool; RADIO_COUNT],
}
fn rows(
    radios: &[Radio; RADIO_COUNT],
    monitor: &Monitor,
    rx: &[bool; RADIO_COUNT],
    transmitters: &[String; RADIO_COUNT],
    channels: &[String; RADIO_COUNT],
    has_channels: &[bool; RADIO_COUNT],
    instructor_slot: i32,
) -> ModelRc<RadioRow> {
    Rc::new(VecModel::from(
        radios[1..]
            .iter()
            .enumerate()
            .map(|(index, radio)| RadioRow {
                volume: monitor[index + 1].percent() as i32,
                pan: i32::from(monitor[index + 1].pan()),
                muted: monitor[index + 1].muted(),
                rx: rx[index + 1],
                name: srs_toc::observation::display_name(&radio.name).into(),
                frequency: format!("{:.6}", radio.frequency_hz / 1e6).into(),
                guard: if radio.guard_hz > 10_000.0 {
                    format!("{:.6}", radio.guard_hz / 1e6).into()
                } else {
                    SharedString::default()
                },
                key: radio
                    .encryption_key
                    .map(|key| key.to_string())
                    .unwrap_or_default()
                    .into(),
                mode: if radio.modulation == Modulation::FM {
                    "FM"
                } else {
                    "AM"
                }
                .into(),
                enabled: matches!(radio.modulation, Modulation::AM | Modulation::FM),
                simul: radio.simul,
                rx_only: radio.rx_only,
                retransmit: radio.retransmit,
                transmitter: if rx[index + 1] && !transmitters[index + 1].is_empty() {
                    // AWACS overlay TransmitterName role: who is
                    // being heard on this radio right now.
                    transmitters[index + 1].clone().into()
                } else {
                    SharedString::default()
                },
                channel: if channels[index + 1].is_empty() {
                    SharedString::default()
                } else {
                    channels[index + 1].clone().into()
                },
                instructor: instructor_slot == (index + 1) as i32,
                has_channels: has_channels[index + 1],
            })
            .collect::<Vec<_>>(),
    ))
    .into()
}
/// Human-readable chord for a stored binding, e.g. `Ctrl+Alt+Shift+E`.
fn binding_text(binding: profiles::KeyBinding) -> String {
    use profiles::BindingKey;
    let key = match binding.key {
        BindingKey::PageUp => "PageUp".to_owned(),
        BindingKey::PageDown => "PageDown".to_owned(),
        BindingKey::ArrowUp => "ArrowUp".to_owned(),
        BindingKey::ArrowDown => "ArrowDown".to_owned(),
        BindingKey::ArrowLeft => "ArrowLeft".to_owned(),
        BindingKey::ArrowRight => "ArrowRight".to_owned(),
        BindingKey::Function(n) => format!("F{n}"),
        BindingKey::Char(byte) => {
            let character = char::from(byte);
            if binding.shift && character.is_ascii_alphabetic() {
                character.to_ascii_uppercase().to_string()
            } else {
                character.to_string()
            }
        }
    };
    let mut parts = String::new();
    if binding.ctrl {
        parts.push_str("Ctrl+");
    }
    if binding.alt {
        parts.push_str("Alt+");
    }
    if binding.shift {
        parts.push_str("Shift+");
    }
    parts.push_str(&key);
    parts
}
fn binding_model(
    bindings: &[Option<profiles::KeyBinding>; profiles::BINDING_COUNT],
    capturing: Option<usize>,
) -> ModelRc<BindingRow> {
    Rc::new(VecModel::from(
        bindings
            .iter()
            .enumerate()
            .map(|(index, binding)| BindingRow {
                slot: index as i32,
                value: binding.map_or_else(String::new, binding_text).into(),
                capturing: capturing == Some(index),
            })
            .collect::<Vec<_>>(),
    ))
    .into()
}
/// Assign a chord to one action, clearing it from every other action so
/// a stored table can never dispatch ambiguously.
fn assign_binding(
    bindings: &mut [Option<profiles::KeyBinding>],
    index: usize,
    binding: profiles::KeyBinding,
) {
    if index >= bindings.len() {
        return;
    }
    for (other, slot) in bindings.iter_mut().enumerate() {
        if other != index && *slot == Some(binding) {
            *slot = None;
        }
    }
    if let Some(slot) = bindings.get_mut(index) {
        *slot = Some(binding);
    }
}
fn device_model(devices: &[DeviceInfo], default_label: SharedString) -> ModelRc<SharedString> {
    let mut labels = vec![default_label];
    labels.extend(devices.iter().map(|device| device.name.as_str().into()));
    Rc::new(VecModel::from(labels)).into()
}
fn device_id(devices: &[DeviceInfo], index: i32) -> Result<String, Problem> {
    if index == 0 {
        return Ok("default".into());
    }
    usize::try_from(index)
        .ok()
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| devices.get(i))
        .map(|d| d.id.clone())
        .ok_or(Problem::Device)
}
fn device_index(devices: &[DeviceInfo], id: &str) -> Option<i32> {
    if id == "default" {
        Some(0)
    } else {
        devices
            .iter()
            .position(|d| d.id == id)
            .map(|i| i as i32 + 1)
    }
}
fn restored_device(
    devices: &[DeviceInfo],
    id: &str,
    ui: &MainWindow,
) -> (ModelRc<SharedString>, i32) {
    let strings = ui.global::<Strings>();
    let mut labels = vec![strings.get_system_default()];
    labels.extend(devices.iter().map(|d| d.name.as_str().into()));
    let index = device_index(devices, id).unwrap_or_else(|| {
        labels.push(strings.get_missing_device());
        devices.len() as i32 + 1
    });
    (Rc::new(VecModel::from(labels)).into(), index)
}
/// Instructor-link radio clone (upstream InstructorModeViewModel
/// transform at d01f540c): intercom modulation on the student's
/// unit id, fixed 10 kHz carrier, no encryption/retransmit/simul,
/// named INTERCOM. Pure transform for testing.
fn instructor_clone(radio: &Radio, unit_id: u32) -> Radio {
    let mut clone = radio.clone();
    clone.modulation = Modulation::INTERCOM;
    clone.frequency_hz = 10000.0;
    clone.guard_hz = 1.0;
    clone.encryption_key = None;
    clone.retransmit = false;
    clone.simul = false;
    clone.rx_only = false;
    clone.intercom_unit_id = unit_id;
    clone.name = "INTERCOM".into();
    clone.model = "INTERCOM".into();
    clone
}

/// Dropdown label like upstream `NameChannel`: "N: name", with a
/// frequency fallback for unnamed channels and the MIDS channel
/// suffix on MIDS radios.
fn channel_label(
    index: usize,
    channel: &srs_client::ServerPresetChannel,
    modulation: Modulation,
) -> String {
    let name = if channel.name.is_empty() {
        format!("{:.6} MHz", channel.frequency_mhz)
    } else {
        channel.name.clone()
    };
    if modulation == Modulation::MIDS {
        format!("{} | {}", name, channel.frequency_mhz as i32)
    } else {
        format!("{}: {}", index + 1, name)
    }
}

/// Signature of a preset-channel list for one slot (slot prefix so
/// switching the picker slot always re-pushes the model); the tick
/// sync pushes combo models only when this changes, so an open
/// dropdown is not churned by tick updates.
fn channel_signature(slot: usize, channels: &[srs_client::ServerPresetChannel]) -> String {
    let mut signature = format!("{slot}|");
    for channel in channels {
        signature.push_str(&channel.name);
        signature.push('|');
        signature.push_str(&channel.frequency_mhz.to_bits().to_string());
        signature.push(';');
    }
    signature
}

/// Combo index of the channel matching a radio's current frequency
/// (within 1 Hz, through the same MIDS mapping as selection), or
/// -1 when no channel matches.
fn channel_picker_index(
    channels: &[srs_client::ServerPresetChannel],
    modulation: Modulation,
    frequency_hz: f64,
) -> i32 {
    channels
        .iter()
        .position(|channel| {
            crate::dcs::channel_frequency_hz(channel, modulation)
                .is_some_and(|hz| (hz - frequency_hz).abs() < 1.0)
        })
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
}

/// Apply the persisted language choice (0 = system default,
/// 1 = English, 2 = Deutsch) to Slint's bundled translations.
/// System default follows the locale environment (LC_ALL /
/// LC_MESSAGES / LANGUAGE / LANG, primary subtag `de` → Deutsch,
/// anything else → English source strings). Selection errors
/// (no bundled catalogue for a language) leave the current
/// language untouched.
fn apply_language_choice(choice: u8) {
    let locale = std::env::var_os("LC_ALL")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("LC_MESSAGES").filter(|v| !v.is_empty()))
        .or_else(|| std::env::var_os("LANGUAGE").filter(|v| !v.is_empty()))
        .or_else(|| std::env::var_os("LANG"))
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = slint::select_bundled_translation(resolved_language(choice, &locale));
}

/// Locale tag to bundled language: primary subtag `de` → German,
/// anything else → English source strings.
fn locale_language(locale: &str) -> &'static str {
    let primary = locale
        .to_ascii_lowercase()
        .split(['.', '_', '-', ':', ';'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(|c: char| !c.is_ascii_alphabetic())
        .to_owned();
    if primary == "de" { "de" } else { "en" }
}

/// Effective bundled language for a stored choice (0 system,
/// 1 English, 2 Deutsch) and locale environment value.
fn resolved_language(choice: u8, locale: &str) -> &'static str {
    match choice {
        2 => "de",
        1 => "en",
        _ => locale_language(locale),
    }
}

fn names(values: impl Iterator<Item = String>) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        values.map(SharedString::from).collect::<Vec<_>>(),
    ))
    .into()
}
impl App {
    fn stop_diagnostic(&mut self) {
        if let Some(probe) = &mut self.diagnostic {
            probe.cancel();
        }
    }
    fn diagnostic_action(&mut self, ui: &MainWindow, action: i32) {
        self.invalidate(ui);
        if action == 0 {
            self.stop_diagnostic();
            return;
        }
        if self.handle.is_some() || self.discovering || self.diagnostic.is_some() {
            return;
        }
        use srs_device::diagnostic::{Mode, Probe};
        let mode = match action {
            1 => Mode::Capture,
            2 => Mode::Loopback,
            3 => Mode::Stereo,
            _ => return,
        };
        let selections = device_id(&self.inputs, ui.get_input_index()).and_then(|input| {
            device_id(&self.outputs, ui.get_output_index()).map(|output| (input, output))
        });
        let Ok((input, output)) = selections else {
            ui.set_diagnostic_state(5);
            return;
        };
        match Probe::start(mode, input, output) {
            Ok(probe) => {
                self.diagnostic = Some(probe);
                ui.set_diagnostic_active(true);
                ui.set_diagnostic_mode(action);
                ui.set_diagnostic_state(0);
                ui.set_diagnostic_clipped("0".into());
                ui.set_diagnostic_peak(0.);
            }
            Err(_) => ui.set_diagnostic_state(5),
        }
    }
    fn poll_diagnostic(&mut self, ui: &MainWindow) {
        if let Some(probe) = &self.diagnostic {
            probe.renew();
            let snapshot = probe.snapshot();
            ui.set_diagnostic_state(snapshot.state as i32);
            ui.set_diagnostic_peak(snapshot.peak_percent as f32);
            ui.set_diagnostic_clipped(snapshot.clipped.to_string().into());
            ui.set_diagnostic_seconds(snapshot.elapsed as i32);
            ui.set_diagnostic_channel(snapshot.channel as i32);
            ui.set_diagnostic_mono(snapshot.mono);
            if probe.finished() {
                self.diagnostic.take();
                ui.set_diagnostic_active(false);
            }
        }
    }
    /// Frequency step result within the tunable band, else no-op. Upstream
    /// steps validate per modulation (RadioCalculator); standalone we use
    /// one documented band.
    fn stepped_frequency(hz: f64, delta_hz: f64) -> Option<f64> {
        let next = hz + delta_hz;
        (next.is_finite() && (10_001.0..=3_000_000_000.0).contains(&next)).then_some(next)
    }
    /// Encryption key step clamped to upstream's 1..=252 range (no wrap).
    fn stepped_enc_key(current: u8, delta: i32) -> Option<u8> {
        let next = i32::from(current) + delta;
        (1..=252).contains(&next).then_some(next as u8)
    }
    fn gain_percent(value: f32) -> u16 {
        value.round().clamp(0.0, 200.0) as u16
    }
    /// Idle-timeout combo choices in seconds (upstream
    /// `IdleTimeOut` default 600 s); index 4 is the default.
    /// Hand-edited profile values outside the list load as the
    /// default and normalise to it on the next save.
    const IDLE_TIMEOUT_CHOICES: [u32; 7] = [30, 60, 120, 300, 600, 1800, 3600];
    fn idle_timeout_secs(ui: &MainWindow) -> u32 {
        let index = ui.get_idle_timeout_index().clamp(0, 6) as usize;
        Self::IDLE_TIMEOUT_CHOICES[index]
    }
    fn master_levels(&self, ui: &MainWindow) -> srs_toc::MasterLevels {
        srs_toc::MasterLevels::new(
            Self::gain_percent(ui.get_mic_gain()),
            Self::gain_percent(ui.get_output_gain()),
            ui.get_balance().round().clamp(-100.0, 100.0) as i16,
            ui.get_rx_agc_enabled(),
            ui.get_agc_target().round().clamp(-24.0, -3.0) as i8,
            ui.get_denoise_enabled(),
            ui.get_denoise_attenuation().round().clamp(-60.0, 0.0) as i8,
        )
        .unwrap_or_default()
    }
    fn master_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.master.send_replace(self.master_levels(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn vox(&self, ui: &MainWindow) -> srs_toc::VoxSettings {
        srs_toc::VoxSettings::new(
            ui.get_vox_enabled(),
            ui.get_vox_threshold().round().clamp(-60.0, -10.0) as i8,
            ui.get_vox_hold().round().clamp(0.0, 3000.0) as u16,
        )
        .unwrap_or_default()
    }
    fn ptt_delays(&self, ui: &MainWindow) -> (Duration, Duration) {
        const CHOICES: [Duration; 3] = [
            Duration::ZERO,
            Duration::from_millis(500),
            Duration::from_millis(1000),
        ];
        (
            CHOICES[ui.get_ptt_start_delay().clamp(0, 2) as usize],
            CHOICES[ui.get_ptt_release_delay().clamp(0, 2) as usize],
        )
    }
    fn control_forces_action(&mut self, ui: &MainWindow) {
        self.always_transponder_overlay = ui.get_always_allow_transponder_overlay();
        let forces = (
            ui.get_always_allow_hotas_controls(),
            self.always_transponder_overlay,
            ui.get_allow_dcs_ptt(),
            ui.get_rotary_style_increment(),
            ui.get_disable_expansion_radios(),
        );
        self.control_forces_sent = forces;
        if let Some(handle) = &self.handle {
            handle.control_forces.send_replace(forces);
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn ptt_delay_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.ptt_delays.send_replace(self.ptt_delays(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn vox_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.vox.send_replace(self.vox(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn tones(&self, ui: &MainWindow) -> srs_toc::ToneSettings {
        srs_toc::ToneSettings {
            rx_start: ui.get_tone_rx_start(),
            rx_end: ui.get_tone_rx_end(),
            tx_start: ui.get_tone_tx_start(),
            tx_end: ui.get_tone_tx_end(),
            encryption: ui.get_tone_encryption(),
            mids: ui.get_tone_mids(),
            nato: ui.get_tone_nato(),
            havequick: ui.get_tone_havequick(),
            nato_volume: f32::from(Self::gain_percent(ui.get_tone_nato_volume())) / 100.0,
            havequick_volume: f32::from(Self::gain_percent(ui.get_tone_havequick_volume())) / 100.0,
            connection_sounds: ui.get_play_connection_sounds(),
        }
    }
    fn tone_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.tones.send_replace(self.tones(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn background(&self, ui: &MainWindow) -> srs_toc::BackgroundNoise {
        srs_toc::BackgroundNoise::new(
            ui.get_background_noise_enabled(),
            ui.get_noise_gain().round().clamp(-40.0, 20.0) as i8,
            ui.get_hf_noise_gain().round().clamp(-40.0, 20.0) as i8,
        )
        .unwrap_or_default()
    }
    fn radio_effects(&self, ui: &MainWindow) -> srs_toc::RadioEffectsSettings {
        srs_toc::RadioEffectsSettings::new(
            ui.get_effects_amount().round().clamp(0.0, 100.0) as u8,
            ui.get_effects_encryption(),
        )
        .unwrap_or_default()
    }
    fn recording(&self, ui: &MainWindow) -> srs_toc::RecordingSettings {
        srs_toc::RecordingSettings {
            enabled: ui.get_recording_enabled(),
            disallowed_tone: ui.get_recording_tone(),
            mixdown: ui.get_recording_mixdown(),
            format: match ui.get_recording_format() {
                1 => srs_toc::RecordingFormat::Opus,
                2 => srs_toc::RecordingFormat::Mp3,
                _ => srs_toc::RecordingFormat::Wav,
            },
            bitrate_kbps: ui.get_recording_bitrate().round().clamp(
                f32::from(srs_toc::RECORDING_BITRATE_MIN_KBPS),
                f32::from(srs_toc::RECORDING_BITRATE_MAX_KBPS),
            ) as u16,
            per_speaker: ui.get_recording_per_speaker(),
            base_dir: self.recording_base_dir.clone(),
        }
    }
    fn ambient(&self, ui: &MainWindow) -> srs_toc::AmbientNoise {
        srs_toc::AmbientNoise::new(
            ui.get_ambient_enabled(),
            ui.get_ambient_intercom_enabled(),
            ui.get_ambient_volume().round().clamp(0.0, 100.0) as u8,
        )
        .unwrap_or_default()
    }
    fn ambient_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.ambient.send_replace(self.ambient(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn overlay_action(&mut self, ui: &MainWindow) {
        self.set_overlay_visible(ui.get_overlay());
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn set_overlay_visible(&mut self, on: bool) {
        if let Some(window) = &self.overlay {
            if on {
                if let Some((width, height)) = self.overlay_size {
                    window
                        .window()
                        .set_size(slint::WindowSize::Physical(slint::PhysicalSize {
                            width,
                            height,
                        }));
                }
                if let Some((x, y)) = self.overlay_position {
                    window
                        .window()
                        .set_position(slint::WindowPosition::Physical(slint::PhysicalPosition {
                            x,
                            y,
                        }));
                }
                let _ = window.show();
            } else {
                let position = window.window().position();
                self.overlay_position = Some((position.x, position.y));
                let size = window.window().size();
                self.overlay_size = Some((size.width, size.height));
                let _ = window.hide();
            }
        }
    }
    /// Overlay hold-to-talk edges. Presses need the usual session
    /// guards and a transmittable selected radio; releases are
    /// always honored. Cleared with intercom on invalidate/focus
    /// loss/hide, and by intent freshness on stalls.
    fn overlay_ptt_event(&mut self, ui: &MainWindow, on: bool) {
        if on {
            let selected = ui.get_selected() as usize;
            if self.transfer != 0
                || self.pending.is_some()
                || self.stopping
                || !ui.get_ready()
                || self
                    .radios
                    .get(selected)
                    .is_none_or(|radio| radio.modulation == Modulation::DISABLED || radio.rx_only)
            {
                self.invalidate(ui);
                return;
            }
            if !self.overlay_ptt_held {
                self.overlay_ptt_held = true;
                self.overlay_generation = self.overlay_generation.wrapping_add(1);
                self.publish(ui);
            }
        } else if self.overlay_ptt_held {
            self.release_overlay_ptt();
            self.publish(ui);
        }
    }
    fn release_overlay_ptt(&mut self) {
        if self.overlay_ptt_held {
            self.overlay_ptt_held = false;
            self.overlay_generation = self.overlay_generation.wrapping_add(1);
        }
    }
    fn hide_overlay(&mut self, ui: &MainWindow) {
        self.release_overlay_ptt();
        self.set_overlay_visible(false);
        ui.set_overlay(false);
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    /// Native folder picker for the recording destination.
    /// Takes effect on the next recording start (a running writer
    /// keeps its directory); persisted via Save controls, with an
    /// empty/default choice resolving to the profile-adjacent
    /// recordings folder.
    fn choose_recording_dir(&mut self, ui: &MainWindow) {
        let mut dialog =
            rfd::FileDialog::new().set_title(ui.global::<Strings>().get_recording_choose_title());
        if !self.recording_base_dir.is_empty() {
            dialog = dialog.set_directory(&self.recording_base_dir);
        }
        if let Some(path) = dialog.pick_folder() {
            self.recording_base_dir = path.to_string_lossy().into_owned();
            ui.set_recording_dir_display(self.recording_base_dir.clone().into());
            self.recording_action(ui);
        }
    }
    fn recording_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.recording.send_replace(self.recording(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn effects_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.effects.send_replace(self.radio_effects(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn noise_action(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.background.send_replace(self.background(ui));
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn controls(&self, ui: &MainWindow) -> profiles::Preferences {
        profiles::Preferences {
            ptt_key: self.ptt_key,
            background_mode: ui.get_background_mode().clamp(0, 2) as u8,
            background_key: (ui.get_background_key().clamp(0, 11) + 1) as u8,
            background_modifiers: u8::from(ui.get_background_shift())
                | (u8::from(ui.get_background_ctrl()) << 1)
                | (u8::from(ui.get_background_alt()) << 2)
                | (u8::from(ui.get_background_super()) << 3),
            background_intercom_key: ui.get_background_intercom_key().clamp(0, 12) as u8,
            background_intercom_modifiers: u8::from(ui.get_background_intercom_shift())
                | (u8::from(ui.get_background_intercom_ctrl()) << 1)
                | (u8::from(ui.get_background_intercom_alt()) << 2)
                | (u8::from(ui.get_background_intercom_super()) << 3),
            joystick_guid: self
                .joysticks
                .get(ui.get_joystick_index() as usize)
                .map_or_else(|| self.wanted_joystick.clone(), |d| d.guid.clone()),
            joystick_button: (ui.get_joystick_button().clamp(1, 128) - 1) as u8,
            joystick_modifier_button: {
                let value = ui.get_joystick_modifier_button().clamp(0, 128);
                if value == 0 { 255 } else { (value - 1) as u8 }
            },
            joystick_axis: {
                let value = ui.get_joystick_axis().clamp(0, 32);
                if value == 0 { 255 } else { (value - 1) as u8 }
            },
            joystick_pov: {
                let hat = ui.get_joystick_pov_hat().clamp(0, 16);
                let dir = ui.get_joystick_pov_dir().clamp(1, 8);
                if hat == 0 {
                    255
                } else {
                    ((hat - 1) * 8 + (dir - 1)) as u8
                }
            },
            mic_gain: Self::gain_percent(ui.get_mic_gain()),
            output_gain: Self::gain_percent(ui.get_output_gain()),
            balance: ui.get_balance().round().clamp(-100.0, 100.0) as i16,
            vox_enabled: ui.get_vox_enabled(),
            vox_threshold_db: ui.get_vox_threshold().round().clamp(-60.0, -10.0) as i8,
            vox_hold_ms: ui.get_vox_hold().round().clamp(0.0, 3000.0) as u16,
            rx_agc_enabled: ui.get_rx_agc_enabled(),
            agc_target_db: ui.get_agc_target().round().clamp(-24.0, -3.0) as i8,
            denoise_enabled: ui.get_denoise_enabled(),
            denoise_attenuation_db: ui.get_denoise_attenuation().round().clamp(-60.0, 0.0) as i8,
            allow_server_eam_preset: ui.get_allow_server_preset(),
            server_preset_selection: [2, 1, 0][ui.get_preset_source().clamp(0, 2) as usize],
            ptt_start_delay_ms: self.ptt_delays(ui).0.as_millis() as u16,
            ptt_release_delay_ms: self.ptt_delays(ui).1.as_millis() as u16,
            show_transmitter_name: ui.get_show_transmitter_name(),
            auto_connect: ui.get_auto_connect(),
            auto_connect_mismatch_prompt: ui.get_auto_connect_mismatch_prompt(),
            light_theme: ui.get_light_theme(),
            last_server: self.profiles.preferences.last_server.clone(),
            always_allow_hotas_controls: ui.get_always_allow_hotas_controls(),
            always_allow_transponder_overlay: ui.get_always_allow_transponder_overlay(),
            allow_dcs_ptt: ui.get_allow_dcs_ptt(),
            rotary_style_increment: ui.get_rotary_style_increment(),
            disable_expansion_radios: ui.get_disable_expansion_radios(),
            radio_opacity: ui.get_radio_opacity().round().clamp(10.0, 100.0) as u16,
            intercom_channel: self.profiles.preferences.intercom_channel,
            nato_tone_volume: Self::gain_percent(ui.get_tone_nato_volume()),
            havequick_tone_volume: Self::gain_percent(ui.get_tone_havequick_volume()),
            play_connection_sounds: ui.get_play_connection_sounds(),
            start_minimised: ui.get_start_minimised(),
            minimise_to_tray: ui.get_minimise_to_tray(),
            idle_timeout_secs: Self::idle_timeout_secs(ui),
            instructor_mode_enabled: ui.get_instructor_mode_enabled(),
            bindings: self.bindings,
            tone_effects: self.tones(ui).bits(),
            dcs_enabled: ui.get_dcs_enabled(),
            background_noise_enabled: ui.get_background_noise_enabled(),
            noise_gain_db: self.background(ui).gain_db,
            hf_noise_gain_db: self.background(ui).hf_gain_db,
            effects_amount: self.radio_effects(ui).amount,
            effects_encryption: self.radio_effects(ui).encryption,
            recording_enabled: ui.get_recording_enabled(),
            recording_allow_me: ui.get_recording_allow_me(),
            recording_disallowed_tone: ui.get_recording_tone(),
            recording_mixdown: ui.get_recording_mixdown(),
            recording_opus: ui.get_recording_format() == 1,
            recording_mp3: ui.get_recording_format() == 2,
            language: ui.get_language().clamp(0, 2) as u8,
            recording_bitrate_kbps: ui.get_recording_bitrate().round().clamp(
                f32::from(srs_toc::RECORDING_BITRATE_MIN_KBPS),
                f32::from(srs_toc::RECORDING_BITRATE_MAX_KBPS),
            ) as u16,
            recording_per_speaker: ui.get_recording_per_speaker(),
            recording_dir: if self.recording_base_dir == self.default_recording_dir {
                String::new()
            } else {
                self.recording_base_dir.clone()
            },
            overlay_enabled: ui.get_overlay(),
            overlay_x: self.overlay_position.map(|(x, _)| x),
            overlay_y: self.overlay_position.map(|(_, y)| y),
            overlay_w: self.overlay_size.map(|(w, _)| w),
            overlay_h: self.overlay_size.map(|(_, h)| h),
            main_x: self.main_position.map(|(x, _)| x),
            main_y: self.main_position.map(|(_, y)| y),
            main_w: self.main_size.map(|(w, _)| w),
            main_h: self.main_size.map(|(_, h)| h),
            ambient_enabled: ui.get_ambient_enabled(),
            ambient_intercom_enabled: ui.get_ambient_intercom_enabled(),
            ambient_volume: self.ambient(ui).volume,
        }
    }
    fn stop_background(&mut self, ui: &MainWindow) {
        self.invalidate(ui);
        ui.set_background_enabled(false);
        ui.set_background_trigger("".into());
        if let Some(worker) = &mut self.background
            && let Ok(revision) = worker.configure(srs_input::Mode::Off)
        {
            self.background_revision = revision;
        }
        ui.set_background_state(0);
    }
    fn background_action(&mut self, ui: &MainWindow, action: i32) {
        let was_enabled = ui.get_background_enabled();
        self.stop_background(ui);
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
        let controls = self.controls(ui);
        let mode = match action {
            0 => return,
            1 if was_enabled => return,
            1 if controls.background_mode == 1 => srs_input::Mode::Keyboard {
                description: ui.global::<Strings>().get_portal_ptt().to_string(),
                key: controls.background_key,
                modifiers: controls.background_modifiers,
                intercom: (controls.background_intercom_key != 0).then_some((
                    controls.background_intercom_key,
                    controls.background_intercom_modifiers,
                )),
            },
            1 if controls.background_mode == 2 => {
                let Some(device) = self.joysticks.get(ui.get_joystick_index() as usize) else {
                    ui.set_background_state(6);
                    return;
                };
                if u32::from(controls.joystick_button) >= device.buttons
                    || (controls.joystick_modifier_button != 255
                        && u32::from(controls.joystick_modifier_button) >= device.buttons)
                    || (controls.joystick_axis != 255
                        && u32::from(controls.joystick_axis) >= device.axes)
                    || (controls.joystick_pov != 255
                        && u32::from(controls.joystick_pov / 8) >= device.hats)
                {
                    ui.set_background_state(6);
                    return;
                }
                srs_input::Mode::Joystick {
                    instance: device.instance,
                    button: u32::from(controls.joystick_button),
                    modifier: (controls.joystick_modifier_button != 255)
                        .then(|| u32::from(controls.joystick_modifier_button)),
                    axis: (controls.joystick_axis != 255)
                        .then(|| u32::from(controls.joystick_axis)),
                    pov: (controls.joystick_pov != 255).then(|| {
                        // SDL hat direction bitmasks in stored
                        // direction-index order (Up, Right, Down,
                        // Left, UpRight, DownRight, DownLeft, UpLeft).
                        const MASKS: [u8; 8] = [1, 2, 4, 8, 3, 6, 12, 9];
                        (
                            u32::from(controls.joystick_pov / 8),
                            MASKS[usize::from(controls.joystick_pov % 8)],
                        )
                    }),
                }
            }
            2 => srs_input::Mode::ScanJoysticks,
            _ => return,
        };
        let Some(worker) = &mut self.background else {
            ui.set_background_state(3);
            return;
        };
        match worker.configure(mode) {
            Ok(revision) => {
                self.background_revision = revision;
                ui.set_background_enabled(action == 1);
                ui.set_background_state(1);
            }
            Err(_) => ui.set_background_state(6),
        }
    }
    fn poll_background(&mut self, ui: &MainWindow) -> Option<srs_input::Snapshot> {
        let worker = self.background.as_ref()?;
        if worker.view.has_changed().is_err() {
            ui.set_background_enabled(false);
            ui.set_background_state(5);
            return None;
        }
        let snapshot = worker.view.borrow().clone();
        if snapshot.revision != self.background_revision {
            return None;
        }
        if ui.get_background_enabled()
            && snapshot.state == srs_input::State::Ready
            && (snapshot.at.elapsed() >= srs_input::FRESHNESS
                || !std::time::SystemTime::now()
                    .duration_since(snapshot.wall)
                    .is_ok_and(|age| age < srs_input::FRESHNESS))
        {
            self.stop_background(ui);
            ui.set_background_state(5);
            return None;
        }
        let changed = self
            .joysticks
            .iter()
            .map(|d| d.instance)
            .ne(snapshot.devices.iter().map(|d| d.instance));
        if changed {
            let selected = self
                .joysticks
                .get(ui.get_joystick_index() as usize)
                .map(|d| d.instance);
            let matches: Vec<_> = snapshot
                .devices
                .iter()
                .enumerate()
                .filter(|(_, d)| d.guid == self.wanted_joystick)
                .map(|(i, _)| i)
                .collect();
            let index = snapshot
                .devices
                .iter()
                .position(|d| Some(d.instance) == selected)
                .or_else(|| (matches.len() == 1).then(|| matches[0]));
            ui.set_joysticks(names(
                snapshot
                    .devices
                    .iter()
                    .map(|d| format!("{} · {}", d.name, d.instance)),
            ));
            ui.set_joystick_index(index.map_or(-1, |i| i as i32));
            self.joysticks = snapshot.devices.clone();
        }
        ui.set_background_state(snapshot.state as i32);
        ui.set_background_trigger(snapshot.trigger.as_str().into());
        if matches!(
            snapshot.state,
            srs_input::State::Unavailable
                | srs_input::State::Denied
                | srs_input::State::Disconnected
                | srs_input::State::Failed
        ) {
            ui.set_background_enabled(false);
        }
        Some(snapshot)
    }
    fn refresh_bindings(&self, ui: &MainWindow) {
        ui.set_bindings(binding_model(&self.bindings, self.capturing));
    }
    fn bindings_changed(&mut self, ui: &MainWindow) {
        self.invalidate(ui);
        self.refresh_bindings(ui);
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    fn start_capture(&mut self, ui: &MainWindow, index: i32) {
        if let Ok(index) = usize::try_from(index)
            && index < profiles::BINDING_COUNT
        {
            self.invalidate(ui);
            self.capturing = Some(index);
            self.refresh_bindings(ui);
        }
    }
    fn clear_binding(&mut self, ui: &MainWindow, index: i32) {
        if let Ok(index) = usize::try_from(index)
            && let Some(slot) = self.bindings.get_mut(index)
        {
            *slot = None;
            if self.capturing == Some(index) {
                self.capturing = None;
            }
            self.bindings_changed(ui);
        }
    }
    fn captured_binding(&mut self, ui: &MainWindow, index: usize, binding: profiles::KeyBinding) {
        assign_binding(&mut self.bindings, index, binding);
        self.capturing = None;
        self.bindings_changed(ui);
    }
    fn cancel_capture(&mut self, ui: &MainWindow) {
        self.capturing = None;
        self.invalidate(ui);
        self.refresh_bindings(ui);
    }
    fn rebind(&mut self, ui: &MainWindow, key: i32) {
        if let Ok(key) = u8::try_from(key)
            && key <= 12
        {
            self.invalidate(ui);
            self.ptt_key = key;
            ui.set_ptt_key(key as i32);
            ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
        }
    }
    fn refresh_devices(&mut self, ui: &MainWindow) {
        self.invalidate(ui);
        if self.handle.is_some() || self.discovering || self.diagnostic.is_some() {
            return;
        }
        let selected = |devices: &[DeviceInfo], index: i32, missing: &Option<String>| {
            device_id(devices, index).ok().or_else(|| {
                (index == devices.len() as i32 + 1)
                    .then(|| missing.clone())
                    .flatten()
            })
        };
        let Some(input) = selected(&self.inputs, ui.get_input_index(), &self.missing_input) else {
            ui.set_problem(Problem::Device as i32);
            return;
        };
        let Some(output) = selected(&self.outputs, ui.get_output_index(), &self.missing_output)
        else {
            ui.set_problem(Problem::Device as i32);
            return;
        };
        self.wanted_input = input;
        self.wanted_output = output;
        self.discovering = self
            .discovery
            .as_ref()
            .is_some_and(|worker| worker.refresh().is_ok());
        ui.set_device_busy(self.discovering);
        if !self.discovering {
            ui.set_problem(Problem::Device as i32);
        }
    }
    fn poll_devices(&mut self, ui: &MainWindow) {
        if !self.discovering {
            return;
        }
        let Some(result) = self.discovery.as_ref().and_then(devices::Worker::poll) else {
            return;
        };
        self.discovering = false;
        ui.set_device_busy(false);
        match result {
            Ok(list) => {
                self.inputs = list.inputs;
                self.outputs = list.outputs;
                let (inputs, input) = restored_device(&self.inputs, &self.wanted_input, ui);
                let (outputs, output) = restored_device(&self.outputs, &self.wanted_output, ui);
                self.missing_input = device_index(&self.inputs, &self.wanted_input)
                    .is_none()
                    .then(|| self.wanted_input.clone());
                self.missing_output = device_index(&self.outputs, &self.wanted_output)
                    .is_none()
                    .then(|| self.wanted_output.clone());
                ui.set_inputs(inputs);
                ui.set_outputs(outputs);
                ui.set_input_index(input);
                ui.set_output_index(output);
                ui.set_problem(
                    if self.missing_input.is_some() || self.missing_output.is_some() {
                        Problem::Device as i32
                    } else {
                        0
                    },
                );
            }
            Err(_) => ui.set_problem(Problem::Device as i32),
        }
    }
    fn publish_details(&mut self, ui: &MainWindow, details: srs_toc::observation::SessionDetails) {
        if self.details == details {
            return;
        }
        ui.set_server_version(details.version.as_str().into());
        ui.set_coalition(details.coalition.map_or(-1, |c| c as i32));
        ui.set_client_count(details.total_clients.to_string().into());
        ui.set_peers(
            Rc::new(VecModel::from(
                details
                    .clients
                    .iter()
                    .map(|peer| PeerRow {
                        name: peer.name.as_str().into(),
                        coalition: peer.coalition.map_or(-1, i32::from),
                    })
                    .collect::<Vec<_>>(),
            ))
            .into(),
        );
        ui.set_policy(
            Rc::new(VecModel::from(
                details
                    .policy
                    .iter()
                    .enumerate()
                    .map(|(index, value)| PolicyRow {
                        index: index as i32,
                        state: value.map_or(0, |value| if value { 1 } else { 2 }),
                    })
                    .collect::<Vec<_>>(),
            ))
            .into(),
        );
        ui.set_node_limit(
            details
                .retransmission_limit
                .map(|n| n.to_string())
                .unwrap_or_default()
                .into(),
        );
        self.details = details;
    }

    fn refresh_rows(&self, ui: &MainWindow) {
        ui.set_radios(rows(
            &self.radios,
            &self.monitor,
            &self.rx_active,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            self.instructor_active
                .as_ref()
                .map_or(-1, |(slot, _)| *slot as i32),
        ));
    }
    fn edit_monitor(&mut self, ui: &MainWindow, volume: i32, muted: bool) {
        self.edit_monitor_slot(ui, ui.get_selected() as usize, volume, muted);
    }
    fn edit_monitor_slot(&mut self, ui: &MainWindow, slot: usize, volume: i32, muted: bool) {
        self.invalidate(ui);
        if self.pending.is_some() || (self.handle.is_some() && !ui.get_ready()) {
            return;
        }
        let Some(level) = u8::try_from(volume)
            .ok()
            .and_then(|v| RadioLevel::new(v, muted))
        else {
            return;
        };
        let Some(radio) = self.monitor.get_mut(slot) else {
            return;
        };
        *radio = level.with_pan(radio.pan());
        if let Some(handle) = &self.handle {
            handle.monitor.send_replace(self.monitor);
        }
        self.refresh_rows(ui);
        if slot == ui.get_selected() as usize {
            ui.set_volume(volume as f32);
            ui.set_muted(muted);
        }
    }
    /// Step one slot's local receive level by 10% (overlay row
    /// buttons; same semantics as the volume bound actions).
    fn step_volume_slot(&mut self, ui: &MainWindow, slot: usize, up: bool) {
        let Some(level) = self.monitor.get(slot).copied() else {
            return;
        };
        let (percent, muted) = if up {
            (level.percent().saturating_add(10).min(100), false)
        } else {
            (level.percent().saturating_sub(10), level.muted())
        };
        self.edit_monitor_slot(ui, slot, i32::from(percent), muted);
    }
    /// Flip one slot's modulation AM↔FM through the validated
    /// tune path (overlay row button). Other modulations and
    /// disabled slots are ignored, like the editor's AM/FM combo.
    fn toggle_modulation_slot(&mut self, ui: &MainWindow, slot: usize) {
        let Some(radio) = self.radios.get(slot) else {
            return;
        };
        let flipped = match radio.modulation {
            Modulation::AM => Modulation::FM,
            Modulation::FM => Modulation::AM,
            _ => return,
        };
        let change = RadioChange::Tune {
            slot,
            hz: radio.frequency_hz,
            modulation: flipped,
        };
        let result = self.apply_edit(ui, change.into(), None, None);
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    /// Flip one slot's simul membership (overlay row button)
    /// through the validated edit path.
    fn toggle_simul_slot(&mut self, ui: &MainWindow, slot: usize) {
        let Some(radio) = self.radios.get(slot) else {
            return;
        };
        let change = RadioChange::Simul {
            slot,
            simul: !radio.simul,
        };
        let result = self.apply_edit(ui, change.into(), None, None);
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    /// Flip one slot's receive-only flag (overlay row button).
    fn toggle_rx_only_slot(&mut self, ui: &MainWindow, slot: usize) {
        let Some(radio) = self.radios.get(slot) else {
            return;
        };
        let change = RadioChange::RxOnly {
            slot,
            rx_only: !radio.rx_only,
        };
        let result = self.apply_edit(ui, change.into(), None, None);
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    /// Flip one slot's retransmit flag (overlay row button).
    fn toggle_retransmit_slot(&mut self, ui: &MainWindow, slot: usize) {
        let Some(radio) = self.radios.get(slot) else {
            return;
        };
        let change = RadioChange::Retransmit {
            slot,
            retransmit: !radio.retransmit,
        };
        let result = self.apply_edit(ui, change.into(), None, None);
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    /// Toggle one slot's mute bit (overlay row button).
    fn toggle_mute_slot(&mut self, ui: &MainWindow, slot: usize) {
        let Some(level) = self.monitor.get(slot).copied() else {
            return;
        };
        self.edit_monitor_slot(ui, slot, i32::from(level.percent()), !level.muted());
    }

    fn edit_pan(&mut self, ui: &MainWindow, pan: i32) {
        self.edit_pan_slot(ui, ui.get_selected() as usize, pan);
    }
    fn edit_pan_slot(&mut self, ui: &MainWindow, slot: usize, pan: i32) {
        self.invalidate(ui);
        if self.pending.is_some() || (self.handle.is_some() && !ui.get_ready()) {
            return;
        }
        let pan = pan.clamp(-100, 100) as i16;
        let Some(level) = self.monitor.get_mut(slot) else {
            return;
        };
        *level = level.with_pan(pan);
        if let Some(handle) = &self.handle {
            handle.monitor.send_replace(self.monitor);
        }
        self.refresh_rows(ui);
        if slot == ui.get_selected() as usize {
            ui.set_pan(f32::from(pan));
        }
    }

    fn publish(&self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            let selected = ui.get_selected() as usize;
            let intent = if self.intercom_held {
                crate::input::Intent {
                    generation: self.intercom_generation,
                    radio: Some(0),
                    at: Instant::now(),
                    selected,
                }
            } else if self.overlay_ptt_held {
                crate::input::Intent {
                    generation: self.overlay_generation,
                    radio: Some(selected),
                    at: Instant::now(),
                    selected,
                }
            } else {
                self.ptt.intent(selected, Instant::now())
            };
            handle.input.send_replace(intent);
        }
    }
    /// Release any held intercom PTT, bumping its generation so a
    /// queued intent can never re-press (mirrors `UiInput` rules).
    fn release_intercom(&mut self) {
        if self.intercom_held {
            self.intercom_held = false;
            self.intercom_generation = self.intercom_generation.wrapping_add(1);
        }
    }
    /// Hold-style intercom PTT edges from the bound-action key.
    /// Presses need an authorized-looking session (same guards as
    /// `event`) and slot 0 configured as INTERCOM (upstream checks
    /// `radios[0]` the same way); releases are always honored.
    fn intercom_ptt_event(&mut self, ui: &MainWindow, event: Input) {
        match event {
            Input::Press => {
                if self.transfer != 0
                    || self.pending.is_some()
                    || self.stopping
                    || !ui.get_ready()
                    || self.radios[0].modulation != Modulation::INTERCOM
                {
                    self.invalidate(ui);
                    return;
                }
                if !self.intercom_held {
                    self.intercom_held = true;
                    self.intercom_generation = self.intercom_generation.wrapping_add(1);
                    self.publish(ui);
                }
            }
            Input::Release if self.intercom_held => {
                self.release_intercom();
                self.publish(ui);
            }
            _ => {}
        }
    }
    fn invalidate(&mut self, ui: &MainWindow) {
        self.ptt.invalidate(Instant::now());
        self.release_intercom();
        self.release_overlay_ptt();
        self.publish(ui);
        ui.set_armed(false);
        ui.set_armed_background(false);
    }
    fn event(&mut self, ui: &MainWindow, source: usize, event: Input) {
        if self.transfer != 0 {
            self.invalidate(ui);
            return;
        }
        if ui.get_ready() && self.pending.is_none() && !self.stopping {
            self.ptt.event(source, event, Instant::now());
            self.publish(ui);
        } else {
            self.invalidate(ui);
        }
    }
    /// Shared by the radio list, prev/next buttons and keyboard shortcuts.
    /// Selection changes always release PTT first (via `invalidate`).
    fn select_radio(&mut self, ui: &MainWindow, slot: i32) {
        if (1..=10).contains(&slot) {
            self.invalidate(ui);
            ui.set_selected(slot);
            self.editor(ui);
        }
    }
    /// Keyboard/button adjustment of the selected radio through the same
    /// validated edit path as the editor fields. Disabled/intercom slots
    /// ignore frequency/guard/encryption changes (upstream overlay-only
    /// semantics); MIDS ignores encryption changes.
    fn radio_action(&mut self, ui: &MainWindow, action: keyboard::RadioAction) {
        self.radio_action_on(ui, ui.get_selected(), action);
    }
    fn radio_action_on(&mut self, ui: &MainWindow, slot: i32, action: keyboard::RadioAction) {
        use keyboard::RadioAction as Action;
        if !(1..=10).contains(&slot) {
            return;
        }
        // Volume steps are local receive-level changes on the
        // target slot (same path as the editor slider): they
        // apply to intercom/disabled slots too and never retune.
        if matches!(action, Action::VolumeUp | Action::VolumeDown) {
            let Some(level) = self.monitor.get(slot as usize).copied() else {
                return;
            };
            let (percent, muted) = if matches!(action, Action::VolumeUp) {
                (level.percent().saturating_add(10).min(100), false)
            } else {
                (level.percent().saturating_sub(10), level.muted())
            };
            self.edit_monitor_slot(ui, slot as usize, i32::from(percent), muted);
            return;
        }
        // Channel steps follow upstream `RadioChannelUp`/`Down`
        // gating: only with a current DCS link under HOTAS
        // control (the overlay dropdown stays available
        // standalone, like the 9040 command's server-side list).
        if matches!(action, Action::ChannelUp | Action::ChannelDown)
            && self.dcs_linked
            && self.dcs_control == 0
            && let Some(radio) = self.radios.get(slot as usize).cloned()
            && let channels = self.effective_channels(&radio.name)
            && let Some(change) = crate::dcs::channel_step(
                &self.radios,
                slot as usize,
                matches!(action, Action::ChannelUp),
                &channels,
            )
        {
            let result = self.apply_edit(ui, change, None, None);
            ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
        }
        if matches!(action, Action::ChannelUp | Action::ChannelDown) {
            return;
        }
        let slot = slot as usize;
        let Some(radio) = self.radios.get(slot) else {
            return;
        };
        let (frequency_hz, guard_hz, modulation, encryption_key) = (
            radio.frequency_hz,
            radio.guard_hz,
            radio.modulation,
            radio.encryption_key,
        );
        if modulation == Modulation::DISABLED || modulation == Modulation::INTERCOM {
            return;
        }
        let change = match action {
            // Handled above via edit_monitor; never reaches here.
            Action::VolumeUp | Action::VolumeDown => return,
            // Handled above via channel_step; never reaches here.
            Action::ChannelUp | Action::ChannelDown => return,
            Action::FreqUp(delta) | Action::FreqDown(delta) => {
                let delta = if matches!(action, Action::FreqDown(_)) {
                    -delta
                } else {
                    delta
                };
                let delta = if ui.get_rotary_style_increment() {
                    crate::dcs::rotary_delta_hz(frequency_hz, delta)
                } else {
                    delta
                };
                let Some(hz) = Self::stepped_frequency(frequency_hz, delta) else {
                    return;
                };
                RadioChange::Tune {
                    slot,
                    hz,
                    modulation,
                }
            }
            Action::ToggleGuard => {
                if frequency_hz <= 10_000.0 {
                    return;
                }
                let hz = if guard_hz > 10_000.0 {
                    1.0
                } else {
                    frequency_hz
                };
                RadioChange::Guard { slot, hz }
            }
            Action::ToggleEncryption => {
                if modulation == Modulation::MIDS {
                    return;
                }
                let key = encryption_key.map(|_| None).unwrap_or(Some(1));
                RadioChange::Key { slot, key }
            }
            Action::EncKeyUp | Action::EncKeyDown => {
                if modulation == Modulation::MIDS {
                    return;
                }
                let Some(current) = encryption_key else {
                    return;
                };
                let delta = if matches!(action, Action::EncKeyUp) {
                    1
                } else {
                    -1
                };
                let Some(key) = Self::stepped_enc_key(current, delta) else {
                    return;
                };
                if key == current {
                    return;
                }
                RadioChange::Key {
                    slot,
                    key: Some(key),
                }
            }
        };
        let result = self.apply_edit(ui, change.into(), None, None);
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    fn radio_button(&mut self, ui: &MainWindow, code: i32) {
        self.radio_button_on(ui, ui.get_selected(), code);
    }
    fn radio_button_on(&mut self, ui: &MainWindow, slot: i32, code: i32) {
        use keyboard::RadioAction as Action;
        let action = match code {
            0 => Action::FreqDown(1e6),
            1 => Action::FreqUp(1e6),
            2 => Action::ToggleGuard,
            3 => Action::ToggleEncryption,
            4 => Action::EncKeyDown,
            5 => Action::EncKeyUp,
            // AWACS-style multi-magnitude steppers (overlay).
            6 => Action::FreqDown(10e6),
            7 => Action::FreqUp(10e6),
            8 => Action::FreqDown(100e3),
            9 => Action::FreqUp(100e3),
            10 => Action::FreqDown(10e3),
            11 => Action::FreqUp(10e3),
            12 => Action::FreqDown(1e3),
            13 => Action::FreqUp(1e3),
            _ => return,
        };
        self.radio_action_on(ui, slot, action);
    }
    fn editor(&self, ui: &MainWindow) {
        if let Some(radio) = self.radios.get(ui.get_selected() as usize) {
            ui.set_frequency(if radio.frequency_hz > 10_000.0 {
                format!("{:.6}", radio.frequency_hz / 1e6).into()
            } else {
                "251.000".into()
            });
            ui.set_guard(if radio.guard_hz > 10_000.0 {
                format!("{:.6}", radio.guard_hz / 1e6).into()
            } else {
                "".into()
            });
            ui.set_key(
                radio
                    .encryption_key
                    .map(|key| key.to_string())
                    .unwrap_or_default()
                    .into(),
            );
            ui.set_radio_name(srs_toc::observation::display_name(&radio.name).into());
            let channels = self.effective_channels(&radio.name);
            ui.set_channel_names(names(
                channels
                    .iter()
                    .enumerate()
                    .map(|(index, channel)| channel_label(index, channel, radio.modulation)),
            ));
            let channel_index = channels.iter().position(|channel| {
                crate::dcs::channel_frequency_hz(channel, radio.modulation)
                    .is_some_and(|hz| (hz - radio.frequency_hz).abs() < 1.0)
            });
            ui.set_channel_index(
                channel_index
                    .and_then(|index| i32::try_from(index).ok())
                    .unwrap_or(-1),
            );
            let Some(level) = self.monitor.get(ui.get_selected() as usize).copied() else {
                return;
            };
            ui.set_volume(level.percent() as f32);
            ui.set_muted(level.muted());
            ui.set_simul(radio.simul);
            ui.set_rx_only(radio.rx_only);
            ui.set_retransmit(radio.retransmit);
            ui.set_pan(f32::from(level.pan()));
            ui.set_modulation(i32::from(radio.modulation == Modulation::FM));
        }
    }
    fn connect(&mut self, ui: &MainWindow) {
        if self.handle.is_some() || self.discovering || self.diagnostic.is_some() {
            return;
        }
        self.invalidate(ui);
        let password = ui.get_password().to_string();
        ui.set_password("".into());
        let server = ui.get_server().to_string();
        if server != self.profiles.preferences.last_server {
            let mut data = self.profiles.clone();
            data.preferences.last_server = server.clone();
            self.store_command(ui, Command::Save(data));
        }
        let result = self.config(ui, password).and_then(|mut config| {
            config.radios = self.radios.clone();
            config.monitor = self.monitor;
            config.master = self.master_levels(ui);
            config.vox = self.vox(ui);
            config.tones = self.tones(ui);
            config.background = self.background(ui);
            config.effects = self.radio_effects(ui);
            config.recording_enabled = ui.get_recording_enabled();
            config.recording_disallowed_tone = ui.get_recording_tone();
            config.recording_mixdown = ui.get_recording_mixdown();
            config.recording_opus = ui.get_recording_format() == 1;
            config.recording_mp3 = ui.get_recording_format() == 2;
            config.recording_bitrate_kbps = ui.get_recording_bitrate().round().clamp(
                f32::from(srs_toc::RECORDING_BITRATE_MIN_KBPS),
                f32::from(srs_toc::RECORDING_BITRATE_MAX_KBPS),
            ) as u16;
            config.recording_per_speaker = ui.get_recording_per_speaker();
            config.record_allow_me = ui.get_recording_allow_me();
            config.recording_base_dir = self.recording_base_dir.clone();
            config.ambient = self.ambient(ui);
            config.dcs_enabled = ui.get_dcs_enabled();
            config.allow_server_preset = ui.get_allow_server_preset();
            config.idle_timeout_secs = Self::idle_timeout_secs(ui);
            config.client_presets = self.client_presets.clone();
            config.preset_selection = self.preset_selection;
            let (delay_start, delay_release) = self.ptt_delays(ui);
            config.ptt_start_delay_ms = delay_start.as_millis() as u16;
            config.ptt_release_delay_ms = delay_release.as_millis() as u16;
            config.always_allow_hotas_controls = ui.get_always_allow_hotas_controls();
            config.always_allow_transponder_overlay = ui.get_always_allow_transponder_overlay();
            config.allow_dcs_ptt = ui.get_allow_dcs_ptt();
            config.rotary_style_increment = ui.get_rotary_style_increment();
            config.disable_expansion_radios = ui.get_disable_expansion_radios();
            config.intercom_channel = self.profiles.preferences.intercom_channel;
            config.retry = ui.get_retry();
            Handle::start(
                config,
                self.ptt.intent(ui.get_selected() as usize, Instant::now()),
            )
        });
        match result {
            Ok(handle) => {
                self.connected_server = server;
                self.handle = Some(handle);
                self.stopping = false;
                self.pending = None;
                self.pending_selection = None;
                self.pending_monitor = None;
                self.last_problem = Problem::None;
                self.last_received = [0; RADIO_COUNT];
                self.restore_monitor = false;
                self.rx_until = [Instant::now(); RADIO_COUNT];
                self.rx_active = [false; RADIO_COUNT];
                self.refresh_rows(ui);
                ui.set_problem(0);
                ui.set_busy(true);
                ui.set_page(0);
                ui.set_phase(1);
                ui.set_sent("0".into());
                ui.set_received("0".into());
            }
            Err(problem) => ui.set_problem(problem as i32),
        }
    }
    fn disconnect(&mut self, ui: &MainWindow) {
        if let Some(handle) = &self.handle {
            handle.connection_tone.send_replace(Some(false));
        }
        self.pending_autoconnect = None;
        ui.set_autoconnect_prompt_visible(false);
        self.invalidate(ui);
        if let Some(handle) = &self.handle {
            handle.stop();
        }
        self.stopping = true;
        ui.set_ready(false);
        ui.set_phase(5);
    }
    /// Shared quit path for the window close button and the tray
    /// Quit item (upstream tray Quit closes the main window).
    /// Returns false only while a profile transfer is running.
    fn request_quit(&mut self, ui: &MainWindow) -> bool {
        self.stop_diagnostic();
        self.stop_background(ui);
        self.disconnect(ui);
        if self.transfer != 0 {
            ui.set_storage_status(9);
            return false;
        }
        true
    }
    /// Tray Show (upstream: Show + WindowState Normal).
    fn show_main_window(&self, ui: &MainWindow) {
        ui.window().set_minimized(false);
        let _ = ui.show();
    }
    /// Drains pending tray/menu events (bounded) into window
    /// actions. Quit leaves the event loop after the shared
    /// close-path cleanup succeeds.
    fn poll_tray(&mut self, ui: &MainWindow) {
        let Some(tray) = &self.tray else { return };
        let mut actions = Vec::new();
        for _ in 0..16 {
            match tray.poll() {
                Some(action) => actions.push(action),
                None => break,
            }
        }
        for action in actions {
            match action {
                crate::tray::TrayAction::Show => self.show_main_window(ui),
                crate::tray::TrayAction::Quit => {
                    if self.request_quit(ui) {
                        let _ = slint::quit_event_loop();
                    }
                    break;
                }
            }
        }
    }
    /// DCS auto-connect suggestion edge (upstream
    /// `DCSAutoConnectHandler` → `MainWindowViewModel` semantics):
    /// disconnected fills the server field and connects when
    /// enabled; connected to a different server prompts (or
    /// switches directly when the prompt is off).
    fn handle_suggestion(&mut self, ui: &MainWindow, suggestion: &str) {
        if self.handle.is_some() {
            if suggestion == self.connected_server || !ui.get_auto_connect() {
                return;
            }
            if ui.get_auto_connect_mismatch_prompt() {
                self.pending_autoconnect = Some(suggestion.to_string());
                ui.set_autoconnect_prompt_text(
                    ui.global::<Strings>()
                        .get_autoconnect_mismatch()
                        .to_string()
                        .replace("$WANTS", suggestion)
                        .replace("$CURRENT", &self.connected_server)
                        .into(),
                );
                ui.set_autoconnect_prompt_visible(true);
            } else {
                self.switch_server(ui, suggestion);
            }
        } else if !ui.get_busy() {
            ui.set_server(suggestion.into());
            if ui.get_auto_connect() && self.diagnostic.is_none() && !self.discovering {
                self.connect(ui);
            }
        }
    }
    fn switch_server(&mut self, ui: &MainWindow, suggestion: &str) {
        ui.set_autoconnect_prompt_visible(false);
        self.disconnect(ui);
        self.pending_autoconnect = Some(suggestion.to_string());
    }
    fn autoconnect_accept(&mut self, ui: &MainWindow) {
        ui.set_autoconnect_prompt_visible(false);
        if let Some(target) = self.pending_autoconnect.take() {
            self.switch_server(ui, &target);
        }
    }
    fn autoconnect_decline(&mut self, ui: &MainWindow) {
        ui.set_autoconnect_prompt_visible(false);
        self.pending_autoconnect = None;
    }
    fn edit(&mut self, ui: &MainWindow, kind: i32) {
        self.invalidate(ui);
        if self.pending.is_some() || (self.handle.is_some() && !ui.get_ready()) {
            return;
        }
        let slot = ui.get_selected() as usize;
        let change = match kind {
            0 => frequency(&ui.get_frequency()).map(|hz| RadioChange::Tune {
                slot,
                hz,
                modulation: if ui.get_modulation() == 1 {
                    Modulation::FM
                } else {
                    Modulation::AM
                },
            }),
            1 => (if ui.get_guard().trim().is_empty() {
                Ok(1.0)
            } else {
                frequency(&ui.get_guard())
            })
            .map(|hz| RadioChange::Guard { slot, hz }),
            2 => {
                let key = ui.get_key();
                if key.trim().is_empty() {
                    Ok(RadioChange::Key { slot, key: None })
                } else {
                    key.trim()
                        .parse::<u8>()
                        .ok()
                        .filter(|key| *key != 0)
                        .map(|key| RadioChange::Key {
                            slot,
                            key: Some(key),
                        })
                        .ok_or(Problem::Radio)
                }
            }
            3 => Ok(RadioChange::Disable { slot }),
            5 => Ok(RadioChange::Simul {
                slot,
                simul: ui.get_simul(),
            }),
            6 => Ok(RadioChange::RxOnly {
                slot,
                rx_only: ui.get_rx_only(),
            }),
            7 => Ok(RadioChange::Retransmit {
                slot,
                retransmit: ui.get_retransmit(),
            }),
            _ => Err(Problem::Radio),
        };
        let change = if kind == 4 {
            let name = ui.get_radio_name().trim().to_owned();
            if name.len() > 64 || name.chars().any(char::is_control) {
                Err(Problem::Profile)
            } else {
                Ok(RadioEdit::Name { slot, name })
            }
        } else {
            change.map(RadioEdit::from)
        };
        let result = change.and_then(|change| self.apply_edit(ui, change, None, None));
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    fn apply_edit(
        &mut self,
        ui: &MainWindow,
        change: RadioEdit,
        selected: Option<usize>,
        monitor: Option<Monitor>,
    ) -> Result<(), Problem> {
        self.invalidate(ui);
        if self.pending.is_some() || self.stopping && self.handle.is_some() {
            return Err(Problem::Backlog);
        }
        if let Some(handle) = &self.handle {
            if !ui.get_ready() {
                return Err(Problem::Session);
            }
            self.next_edit += 1;
            handle
                .edits
                .try_send(Edit {
                    id: self.next_edit,
                    at: Instant::now(),
                    change,
                    monitor,
                })
                .map_err(|_| Problem::Backlog)?;
            self.pending = Some(self.next_edit);
            self.pending_selection = selected;
            self.pending_monitor = monitor;
            ui.set_editing(true);
        } else {
            let radios = change.apply_to(&self.radios).map_err(|_| Problem::Radio)?;
            Preset::new(
                "validation",
                selected.unwrap_or(ui.get_selected() as usize),
                &radios,
                &monitor.unwrap_or(self.monitor),
            )?;
            self.radios = radios;
            if let Some(monitor) = monitor {
                self.monitor = monitor;
            }
            if let Some(selected) = selected {
                ui.set_selected(selected as i32);
            }
            self.refresh_rows(ui);
            self.editor(ui);
        }
        Ok(())
    }
    fn config(&self, ui: &MainWindow, password: String) -> Result<Config, Problem> {
        Config::parse(
            &ui.get_server(),
            &ui.get_callsign(),
            password,
            device_id(&self.inputs, ui.get_input_index())?,
            device_id(&self.outputs, ui.get_output_index())?,
        )
    }
    fn store_command(&mut self, ui: &MainWindow, command: Command) {
        let result = self
            .storage
            .as_ref()
            .ok_or(profiles::StoreError::Io)
            .and_then(|worker| worker.send(command));
        self.storage_busy = result.is_ok();
        ui.set_storage_busy(self.storage_busy);
        ui.set_storage_status(result.err().map_or(1, |e| e as i32));
    }
    fn profile_action(&mut self, ui: &MainWindow, action: i32) {
        self.invalidate(ui);
        if self.storage_busy
            || self.pending.is_some()
            || self.discovering
            || self.diagnostic.is_some()
        {
            return;
        }
        if action == 6 {
            self.load_preferences = true;
            self.store_command(ui, Command::Reload);
            return;
        }
        if action == 8 || action == 9 {
            let title = if action == 8 {
                ui.global::<Strings>().get_import_presets()
            } else {
                ui.global::<Strings>().get_export_presets()
            }
            .to_string();
            let filter = ui.global::<Strings>().get_preset_file().to_string();
            let data = self.profiles.clone();
            self.store_command(
                ui,
                if action == 8 {
                    Command::Import {
                        data,
                        title,
                        filter,
                    }
                } else {
                    Command::Export {
                        data,
                        title,
                        filter,
                    }
                },
            );
            if self.storage_busy {
                self.transfer = action;
                ui.set_transfer_busy(true);
            }
            return;
        }
        let result = self.profile_change(ui, action);
        ui.set_problem(result.err().unwrap_or(Problem::None) as i32);
    }
    /// Apply one saved preset through the validated edit path
    /// (shared by the main window and the overlay picker).
    fn apply_preset_by_index(&mut self, ui: &MainWindow, index: usize) -> Result<(), Problem> {
        let preset = self
            .profiles
            .presets
            .get(index)
            .ok_or(Problem::Profile)?
            .clone();
        self.apply_edit(
            ui,
            RadioEdit::Replace(Box::new(preset.radios())),
            Some(preset.selected),
            Some(preset.monitor()?),
        )?;
        ui.set_preset_name(preset.name.as_str().into());
        ui.set_preset_index(index as i32);
        Ok(())
    }
    fn refresh_binding_profile_names(&self, ui: &MainWindow) {
        ui.set_input_profile_names(names(
            self.profiles
                .binding_profiles
                .iter()
                .map(|profile| profile.name.clone()),
        ));
        let index = ui.get_input_profile_index();
        let count = i32::try_from(self.profiles.binding_profiles.len()).unwrap_or(0);
        ui.set_input_profile_index(if index < 0 || index >= count {
            if count > 0 { 0 } else { -1 }
        } else {
            index
        });
    }
    /// Save the current input fields as a named binding profile
    /// (replacing any profile with the same name).
    fn save_binding_profile(&mut self, ui: &MainWindow) -> Result<(), Problem> {
        let name = ui.get_input_profile_name().to_string();
        let mut profile = profiles::BindingProfile::new(&name, &self.controls(ui))?;
        profile.capture_radios(&self.radios, &self.monitor)?;
        let mut data = self.profiles.clone();
        match data
            .binding_profiles
            .iter_mut()
            .find(|existing| existing.name == profile.name)
        {
            Some(existing) => *existing = profile,
            None => {
                if data.binding_profiles.len() >= profiles::MAX_BINDING_PROFILES {
                    return Err(Problem::Profile);
                }
                data.binding_profiles.push(profile);
            }
        }
        self.store_command(ui, Command::Save(data));
        Ok(())
    }
    /// Apply the selected binding profile to the working input
    /// fields (Save controls persists; background input stops
    /// until re-enabled, like other binding changes).
    fn apply_binding_profile(&mut self, ui: &MainWindow) {
        let index = ui.get_input_profile_index();
        let Some(profile) = usize::try_from(index)
            .ok()
            .and_then(|index| self.profiles.binding_profiles.get(index).cloned())
        else {
            return;
        };
        self.background_action(ui, 0);
        let mut prefs = self.controls(ui);
        profile.apply_to(&mut prefs);
        self.bindings = prefs.bindings;
        self.wanted_joystick = prefs.joystick_guid.clone();
        ui.set_ptt_key(i32::from(prefs.ptt_key));
        ui.set_background_mode(i32::from(prefs.background_mode));
        ui.set_background_key(i32::from(prefs.background_key) - 1);
        ui.set_background_shift(prefs.background_modifiers & 1 != 0);
        ui.set_background_ctrl(prefs.background_modifiers & 2 != 0);
        ui.set_background_alt(prefs.background_modifiers & 4 != 0);
        ui.set_background_super(prefs.background_modifiers & 8 != 0);
        ui.set_background_intercom_key(i32::from(prefs.background_intercom_key));
        ui.set_background_intercom_shift(prefs.background_intercom_modifiers & 1 != 0);
        ui.set_background_intercom_ctrl(prefs.background_intercom_modifiers & 2 != 0);
        ui.set_background_intercom_alt(prefs.background_intercom_modifiers & 4 != 0);
        ui.set_background_intercom_super(prefs.background_intercom_modifiers & 8 != 0);
        ui.set_joystick_button(i32::from(prefs.joystick_button) + 1);
        ui.set_joystick_modifier_button(if prefs.joystick_modifier_button == 255 {
            0
        } else {
            i32::from(prefs.joystick_modifier_button) + 1
        });
        ui.set_joystick_axis(if prefs.joystick_axis == 255 {
            0
        } else {
            i32::from(prefs.joystick_axis) + 1
        });
        if prefs.joystick_pov == 255 {
            ui.set_joystick_pov_hat(0);
            ui.set_joystick_pov_dir(1);
        } else {
            ui.set_joystick_pov_hat(i32::from(prefs.joystick_pov / 8) + 1);
            ui.set_joystick_pov_dir(i32::from(prefs.joystick_pov % 8) + 1);
        }
        let joystick_index = self
            .joysticks
            .iter()
            .position(|device| device.guid == prefs.joystick_guid)
            .map_or(-1, |index| index as i32);
        ui.set_joystick_index(joystick_index);
        ui.set_bindings(binding_model(&self.bindings, self.capturing));
        if profile.settings.is_some() {
            self.apply_profile_settings(ui, &prefs);
        }
        if let Some(radios) = profile.profile_radios() {
            // Radios (and receive levels) ride the preset path
            // with its policy validation; the selection stays.
            // A policy rejection leaves radios unchanged but does
            // not undo the binding/settings apply above.
            if self
                .apply_edit(
                    ui,
                    RadioEdit::Replace(Box::new(radios)),
                    None,
                    profile.profile_monitor(),
                )
                .is_err()
            {
                ui.set_problem(Problem::Profile as i32);
            }
        }
        ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
    }
    /// Pushes the applied profile-settings subset (already merged
    /// into the working preferences by `apply_to`) into the UI and
    /// the live session watches, mirroring the preferences-load
    /// path. Global fields are not touched.
    fn apply_profile_settings(&mut self, ui: &MainWindow, prefs: &profiles::Preferences) {
        let tones = srs_toc::ToneSettings::from_bits(prefs.tone_effects);
        ui.set_tone_rx_start(tones.rx_start);
        ui.set_tone_rx_end(tones.rx_end);
        ui.set_tone_tx_start(tones.tx_start);
        ui.set_tone_tx_end(tones.tx_end);
        ui.set_tone_encryption(tones.encryption);
        ui.set_tone_mids(tones.mids);
        ui.set_tone_nato(tones.nato);
        ui.set_tone_havequick(tones.havequick);
        ui.set_tone_nato_volume(f32::from(prefs.nato_tone_volume));
        ui.set_tone_havequick_volume(f32::from(prefs.havequick_tone_volume));
        self.tone_action(ui);
        ui.set_background_noise_enabled(prefs.background_noise_enabled);
        ui.set_noise_gain(f32::from(prefs.noise_gain_db));
        ui.set_hf_noise_gain(f32::from(prefs.hf_noise_gain_db));
        self.noise_action(ui);
        ui.set_effects_amount(f32::from(prefs.effects_amount));
        ui.set_effects_encryption(prefs.effects_encryption);
        self.effects_action(ui);
        ui.set_ambient_enabled(prefs.ambient_enabled);
        ui.set_ambient_intercom_enabled(prefs.ambient_intercom_enabled);
        ui.set_ambient_volume(f32::from(prefs.ambient_volume));
        self.ambient_action(ui);
        ui.set_ptt_start_delay(match prefs.ptt_start_delay_ms {
            500 => 1,
            1000 => 2,
            _ => 0,
        });
        ui.set_ptt_release_delay(match prefs.ptt_release_delay_ms {
            500 => 1,
            1000 => 2,
            _ => 0,
        });
        ui.set_preset_source(match prefs.server_preset_selection {
            1 => 1,
            0 => 2,
            _ => 0,
        });
        ui.set_allow_server_preset(prefs.allow_server_eam_preset);
        ui.set_always_allow_hotas_controls(prefs.always_allow_hotas_controls);
        ui.set_always_allow_transponder_overlay(prefs.always_allow_transponder_overlay);
        ui.set_allow_dcs_ptt(prefs.allow_dcs_ptt);
        ui.set_rotary_style_increment(prefs.rotary_style_increment);
        ui.set_disable_expansion_radios(prefs.disable_expansion_radios);
        ui.set_instructor_mode_enabled(prefs.instructor_mode_enabled);
        self.profiles.preferences.intercom_channel = prefs.intercom_channel;
        if let Some(handle) = &self.handle {
            handle
                .intercom_channel
                .send_replace(if prefs.intercom_channel == 0 {
                    None
                } else {
                    Some(prefs.intercom_channel)
                });
        }
    }
    fn copy_binding_profile(&mut self, ui: &MainWindow) -> Result<(), Problem> {
        let index = usize::try_from(ui.get_input_profile_index()).map_err(|_| Problem::Profile)?;
        let name = ui.get_input_profile_name().to_string();
        let mut data = self.profiles.clone();
        let at = data.copy_binding_profile(index, &name)?;
        self.store_command(ui, Command::Save(data));
        ui.set_input_profile_index(at as i32);
        Ok(())
    }
    fn rename_binding_profile(&mut self, ui: &MainWindow) -> Result<(), Problem> {
        let index = usize::try_from(ui.get_input_profile_index()).map_err(|_| Problem::Profile)?;
        let name = ui.get_input_profile_name().to_string();
        let mut data = self.profiles.clone();
        data.rename_binding_profile(index, &name)?;
        self.store_command(ui, Command::Save(data));
        Ok(())
    }
    fn delete_binding_profile(&mut self, ui: &MainWindow) -> Result<(), Problem> {
        let index = usize::try_from(ui.get_input_profile_index()).map_err(|_| Problem::Profile)?;
        let mut data = self.profiles.clone();
        if index >= data.binding_profiles.len() {
            return Err(Problem::Profile);
        }
        data.binding_profiles.remove(index);
        self.store_command(ui, Command::Save(data));
        Ok(())
    }
    /// Save the current radios/monitor as a named preset
    /// (shared by the main window and the overlay save row).
    fn save_current_preset(&mut self, ui: &MainWindow, name: &str) -> Result<(), Problem> {
        let mut data = self.profiles.clone();
        data.save_preset(Preset::new(
            name,
            ui.get_selected() as usize,
            &self.radios,
            &self.monitor,
        )?)?;
        self.store_command(ui, Command::Save(data));
        Ok(())
    }
    /// Apply a typed frequency (MHz text) to the selected radio
    /// through the validated tune path (overlay entry field).
    fn apply_freq_text(&mut self, ui: &MainWindow, text: &str) -> Result<(), Problem> {
        let hz = frequency(text)?;
        let slot = ui.get_selected() as usize;
        let Some(radio) = self.radios.get(slot) else {
            return Err(Problem::Radio);
        };
        self.apply_edit(
            ui,
            RadioChange::Tune {
                slot,
                hz,
                modulation: radio.modulation,
            }
            .into(),
            None,
            None,
        )
    }
    /// Apply a typed guard frequency (MHz text; blank = off) to
    /// the selected radio through the validated guard path
    /// (overlay entry field, mirroring the editor semantics).
    fn apply_guard_text(&mut self, ui: &MainWindow, text: &str) -> Result<(), Problem> {
        let hz = if text.trim().is_empty() {
            1.0
        } else {
            frequency(text)?
        };
        let slot = ui.get_selected() as usize;
        let Some(radio) = self.radios.get(slot) else {
            return Err(Problem::Radio);
        };
        if radio.modulation == Modulation::MIDS {
            return Err(Problem::Radio);
        }
        self.apply_edit(ui, RadioChange::Guard { slot, hz }.into(), None, None)
    }
    /// Effective preset channels for a radio name: client file
    /// presets first, then server presets (upstream's default
    /// USE_CLIENT_AND_SERVER_IF_SET merge; the selection-mode
    /// setting itself is not modeled yet).
    fn effective_channels(&self, radio_name: &str) -> Vec<srs_client::ServerPresetChannel> {
        crate::dcs::effective_preset_channels(
            &self.client_presets,
            &self.server_presets,
            self.preset_selection,
            radio_name,
        )
    }
    /// Publish the current client presets + selection to the
    /// session's 9040 channel translation.
    fn publish_client_presets(&self) {
        if let Some(handle) = &self.handle {
            handle
                .client_presets
                .send_replace((self.client_presets.clone(), self.preset_selection));
        }
    }
    /// Re-read client preset files and force combo resync
    /// (upstream Reload button).
    fn reload_client_presets(&mut self, ui: &MainWindow) {
        if let Some(dir) = &self.channel_presets_dir {
            self.client_presets = crate::dcs::load_client_presets(dir);
        }
        self.channel_sync.clear();
        self.channel_freq_sync = u64::MAX;
        self.channel_picker_sync.clear();
        self.channel_picker_freq_sync = u64::MAX;
        self.publish_client_presets();
        self.editor(ui);
    }
    /// Create the selected radio's preset file if missing, then
    /// reload (upstream Create button; the file is edited
    /// externally and picked up on Reload).
    fn create_preset_file(&mut self, ui: &MainWindow) -> Result<(), Problem> {
        let slot = ui.get_selected() as usize;
        let radio = self.radios.get(slot).ok_or(Problem::Radio)?;
        if matches!(
            radio.modulation,
            Modulation::DISABLED | Modulation::INTERCOM
        ) {
            return Err(Problem::Radio);
        }
        let name = radio.name.clone();
        let dir = self.channel_presets_dir.clone().ok_or(Problem::Profile)?;
        crate::dcs::create_preset_file(&dir, &name).ok_or(Problem::Profile)?;
        self.reload_client_presets(ui);
        Ok(())
    }
    /// Apply an overlay channel-dropdown selection to the selected
    /// radio through the validated tune path (upstream
    /// `SelectRadioChannel` gates: tunable modulation only).
    fn select_channel(&mut self, ui: &MainWindow, index: i32) -> Result<(), Problem> {
        self.select_channel_on(ui, ui.get_selected() as usize, index)
    }
    /// Slot-targeted preset-channel selection (upstream
    /// `RadioHelper.SelectRadioChannel(channel, radioId)`): tunes
    /// `slot` to the channel at `index` in its effective list
    /// through the validated edit path.
    fn select_channel_on(
        &mut self,
        ui: &MainWindow,
        slot: usize,
        index: i32,
    ) -> Result<(), Problem> {
        let Some(radio) = self.radios.get(slot) else {
            return Err(Problem::Radio);
        };
        if matches!(
            radio.modulation,
            Modulation::DISABLED | Modulation::INTERCOM
        ) {
            return Err(Problem::Radio);
        }
        let channels = self.effective_channels(&radio.name);
        let Some(channel) = usize::try_from(index)
            .ok()
            .and_then(|index| channels.get(index))
        else {
            return Err(Problem::Radio);
        };
        let Some(hz) = crate::dcs::channel_frequency_hz(channel, radio.modulation) else {
            return Err(Problem::Radio);
        };
        let modulation = radio.modulation;
        self.apply_edit(
            ui,
            RadioChange::Tune {
                slot,
                hz,
                modulation,
            }
            .into(),
            None,
            None,
        )
    }
    /// Remove one saved preset (shared by the main window and
    /// the overlay picker).
    fn remove_preset_by_index(&mut self, ui: &MainWindow, index: usize) -> Result<(), Problem> {
        let mut data = self.profiles.clone();
        if index >= data.presets.len() {
            return Err(Problem::Profile);
        }
        data.presets.remove(index);
        self.store_command(ui, Command::Save(data));
        Ok(())
    }
    /// Start an instructor link on `slot` targeted at a student
    /// aircraft intercom unit, or stop the active one. Starting
    /// stores the slot's current radio for restore (upstream
    /// `_previousRadio` semantics).
    fn toggle_instructor(
        &mut self,
        ui: &MainWindow,
        slot: usize,
        unit_text: &str,
    ) -> Result<(), Problem> {
        if let Some((active_slot, previous)) = self.instructor_active.take() {
            let mut radios = self.radios.clone();
            radios[active_slot] = previous;
            self.apply_edit(ui, RadioEdit::Replace(Box::new(radios)), None, None)?;
            return Ok(());
        }
        if !self.instructor_allowed {
            return Err(Problem::Session);
        }
        let unit_id: u32 = unit_text
            .trim()
            .parse()
            .ok()
            .filter(|id| *id > 0)
            .ok_or(Problem::Radio)?;
        let previous = self.radios.get(slot).ok_or(Problem::Radio)?.clone();
        let mut radios = self.radios.clone();
        radios[slot] = instructor_clone(&previous, unit_id);
        self.apply_edit(ui, RadioEdit::Replace(Box::new(radios)), None, None)?;
        self.instructor_active = Some((slot, previous));
        Ok(())
    }
    /// Mode-code stepper for the overlay panel (0 = Mode 1,
    /// 1 = Mode 2, 2 = Mode 3): sends current ± 1 through the
    /// same 9040 translation, so upstream octal sanitation
    /// applies (digits clamp; stepping past a clamped digit
    /// sticks there, and −1 below zero means off).
    fn step_transponder_mode(&mut self, kind: i32, delta: i32) {
        let Some(state) = self.transponder else {
            return;
        };
        let (command, current) = match kind {
            0 => (srs_dcs::UdpCommand::TransponderM1, state.mode1),
            1 => (srs_dcs::UdpCommand::TransponderM2, state.mode2),
            2 => (srs_dcs::UdpCommand::TransponderM3, state.mode3),
            _ => return,
        };
        let interface = srs_dcs::InterfaceCommand {
            radio_id: 0,
            frequency: 0.0,
            command,
            volume: 0.0,
            enabled: false,
            code: i64::from(current) + i64::from(delta),
        };
        if let Some(crate::dcs::CommandAction::Transponder(next)) = crate::dcs::translate_command(
            &interface,
            &self.radios,
            &self.monitor,
            false,
            Some(state),
            false,
            None,
            &[],
            0,
            self.always_transponder_overlay,
            false,
        ) && let Some(handle) = &self.handle
        {
            handle.transponder.send_replace(Some(next));
        }
    }
    /// Overlay intercom-seat spinner (upstream AWACS intercom
    /// control, 1..=30): routed through the same gated translation
    /// as the 9040 intercom-channel command, so a current DCS link
    /// to a SUIT/SATCOM seat is required; the result writes the
    /// shared intercom watch.
    fn set_intercom_seat(&mut self, channel: i32) {
        let interface = srs_dcs::InterfaceCommand {
            radio_id: i64::from(channel),
            frequency: 0.0,
            command: srs_dcs::UdpCommand::IntercomChannel,
            volume: 0.0,
            enabled: false,
            code: 0,
        };
        if let Some(crate::dcs::CommandAction::IntercomChannel(next)) =
            crate::dcs::translate_command(
                &interface,
                &self.radios,
                &self.monitor,
                false,
                None,
                self.dcs_linked,
                self.lua_unit_id,
                &[],
                0,
                false,
                false,
            )
            && let Some(handle) = &self.handle
        {
            handle.intercom_channel.send_replace(Some(next));
        }
    }
    /// Overlay transponder panel toggle (0 = power, 1 = ident,
    /// 2 = mode 4): routed through the same translation as the
    /// 9040 commands, so OVERLAY-control gating and sanitation
    /// are identical; the result writes the shared watch.
    fn transponder_action(&mut self, _ui: &MainWindow, kind: i32) {
        let Some(state) = self.transponder else {
            return;
        };
        let (command, enabled) = match kind {
            0 => (srs_dcs::UdpCommand::TransponderPower, state.status == 0),
            1 => (srs_dcs::UdpCommand::TransponderIdent, state.status != 2),
            2 => (srs_dcs::UdpCommand::TransponderM4, !state.mode4),
            _ => return,
        };
        let interface = srs_dcs::InterfaceCommand {
            radio_id: 0,
            frequency: 0.0,
            command,
            volume: 0.0,
            enabled,
            code: 0,
        };
        if let Some(crate::dcs::CommandAction::Transponder(next)) = crate::dcs::translate_command(
            &interface,
            &self.radios,
            &self.monitor,
            false,
            Some(state),
            false,
            None,
            &[],
            0,
            _ui.get_always_allow_transponder_overlay(),
            false,
        ) && let Some(handle) = &self.handle
        {
            handle.transponder.send_replace(Some(next));
        }
    }
    fn profile_change(&mut self, ui: &MainWindow, action: i32) -> Result<(), Problem> {
        let mut data = self.profiles.clone();
        let server_index = usize::try_from(ui.get_server_index()).map_err(|_| Problem::Profile);
        let preset_index = usize::try_from(ui.get_preset_index()).map_err(|_| Problem::Profile);
        match action {
            0 if self.handle.is_none() => data.save_server(Server::new(
                &ui.get_server_name(),
                &self.config(ui, String::new())?,
            )?)?,
            1 if self.handle.is_none() => {
                let server = data.servers.get(server_index?).ok_or(Problem::Profile)?;
                ui.set_server(server.address.as_str().into());
                ui.set_callsign(server.callsign.as_str().into());
                ui.set_server_name(server.name.as_str().into());
                self.missing_input = device_index(&self.inputs, &server.input)
                    .is_none()
                    .then(|| server.input.clone());
                self.missing_output = device_index(&self.outputs, &server.output)
                    .is_none()
                    .then(|| server.output.clone());
                ui.set_password("".into());
                let (inputs, input) = restored_device(&self.inputs, &server.input, ui);
                let (outputs, output) = restored_device(&self.outputs, &server.output, ui);
                ui.set_inputs(inputs);
                ui.set_outputs(outputs);
                ui.set_input_index(input);
                ui.set_output_index(output);
                device_id(&self.inputs, input)?;
                device_id(&self.outputs, output)?;
                return Ok(());
            }
            2 if self.handle.is_none() => {
                let index = server_index?;
                if index >= data.servers.len() {
                    return Err(Problem::Profile);
                }
                data.servers.remove(index);
            }
            3 => return self.save_current_preset(ui, &ui.get_preset_name()),
            4 => return self.apply_preset_by_index(ui, preset_index?),
            5 => return self.remove_preset_by_index(ui, preset_index?),
            7 => data.preferences = self.controls(ui),
            _ => return Err(Problem::Profile),
        }
        self.store_command(ui, Command::Save(data));
        Ok(())
    }
    fn poll_storage(&mut self, ui: &MainWindow) {
        if !self.storage_busy {
            return;
        }
        let Some(result) = self.storage.as_ref().and_then(Worker::poll) else {
            return;
        };
        self.storage_busy = false;
        ui.set_storage_busy(false);
        let transfer = std::mem::take(&mut self.transfer);
        let load_preferences = std::mem::take(&mut self.load_preferences);
        ui.set_transfer_busy(false);
        match result {
            Ok(data) => {
                if load_preferences {
                    self.stop_background(ui);
                    self.rebind(ui, data.preferences.ptt_key as i32);
                    let prefs = &data.preferences;
                    self.bindings = prefs.bindings;
                    self.capturing = None;
                    self.refresh_bindings(ui);
                    ui.set_background_mode(i32::from(prefs.background_mode));
                    ui.set_background_key(i32::from(prefs.background_key) - 1);
                    ui.set_background_shift(prefs.background_modifiers & 1 != 0);
                    ui.set_background_ctrl(prefs.background_modifiers & 2 != 0);
                    ui.set_background_alt(prefs.background_modifiers & 4 != 0);
                    ui.set_background_super(prefs.background_modifiers & 8 != 0);
                    ui.set_background_intercom_key(i32::from(prefs.background_intercom_key));
                    ui.set_background_intercom_shift(prefs.background_intercom_modifiers & 1 != 0);
                    ui.set_background_intercom_ctrl(prefs.background_intercom_modifiers & 2 != 0);
                    ui.set_background_intercom_alt(prefs.background_intercom_modifiers & 4 != 0);
                    ui.set_background_intercom_super(prefs.background_intercom_modifiers & 8 != 0);
                    ui.set_joystick_button(i32::from(prefs.joystick_button) + 1);
                    ui.set_joystick_modifier_button(if prefs.joystick_modifier_button == 255 {
                        0
                    } else {
                        i32::from(prefs.joystick_modifier_button) + 1
                    });
                    ui.set_joystick_axis(if prefs.joystick_axis == 255 {
                        0
                    } else {
                        i32::from(prefs.joystick_axis) + 1
                    });
                    if prefs.joystick_pov == 255 {
                        ui.set_joystick_pov_hat(0);
                        ui.set_joystick_pov_dir(1);
                    } else {
                        ui.set_joystick_pov_hat(i32::from(prefs.joystick_pov / 8) + 1);
                        ui.set_joystick_pov_dir(i32::from(prefs.joystick_pov % 8) + 1);
                    }
                    ui.set_mic_gain(f32::from(prefs.mic_gain));
                    ui.set_output_gain(f32::from(prefs.output_gain));
                    ui.set_balance(f32::from(prefs.balance));
                    ui.set_vox_enabled(prefs.vox_enabled);
                    ui.set_vox_threshold(f32::from(prefs.vox_threshold_db));
                    ui.set_vox_hold(f32::from(prefs.vox_hold_ms));
                    ui.set_rx_agc_enabled(prefs.rx_agc_enabled);
                    ui.set_agc_target(f32::from(prefs.agc_target_db));
                    ui.set_denoise_enabled(prefs.denoise_enabled);
                    ui.set_denoise_attenuation(f32::from(prefs.denoise_attenuation_db));
                    ui.set_allow_server_preset(prefs.allow_server_eam_preset);
                    ui.set_preset_source(match prefs.server_preset_selection {
                        1 => 1,
                        0 => 2,
                        _ => 0,
                    });
                    ui.set_ptt_start_delay(match prefs.ptt_start_delay_ms {
                        500 => 1,
                        1000 => 2,
                        _ => 0,
                    });
                    ui.set_ptt_release_delay(match prefs.ptt_release_delay_ms {
                        500 => 1,
                        1000 => 2,
                        _ => 0,
                    });
                    ui.set_show_transmitter_name(prefs.show_transmitter_name);
                    ui.set_auto_connect(prefs.auto_connect);
                    ui.set_auto_connect_mismatch_prompt(prefs.auto_connect_mismatch_prompt);
                    ui.set_light_theme(prefs.light_theme);
                    ui.set_always_allow_hotas_controls(prefs.always_allow_hotas_controls);
                    ui.set_always_allow_transponder_overlay(prefs.always_allow_transponder_overlay);
                    ui.set_allow_dcs_ptt(prefs.allow_dcs_ptt);
                    ui.set_rotary_style_increment(prefs.rotary_style_increment);
                    ui.set_disable_expansion_radios(prefs.disable_expansion_radios);
                    ui.set_radio_opacity(f32::from(prefs.radio_opacity));
                    if !prefs.last_server.is_empty() {
                        ui.set_server(prefs.last_server.as_str().into());
                    }
                    let tones = srs_toc::ToneSettings::from_bits(prefs.tone_effects);
                    ui.set_tone_rx_start(tones.rx_start);
                    ui.set_tone_rx_end(tones.rx_end);
                    ui.set_tone_tx_start(tones.tx_start);
                    ui.set_tone_tx_end(tones.tx_end);
                    ui.set_tone_encryption(tones.encryption);
                    ui.set_tone_mids(tones.mids);
                    ui.set_tone_nato(tones.nato);
                    ui.set_tone_havequick(tones.havequick);
                    ui.set_tone_nato_volume(f32::from(prefs.nato_tone_volume));
                    ui.set_tone_havequick_volume(f32::from(prefs.havequick_tone_volume));
                    ui.set_play_connection_sounds(prefs.play_connection_sounds);
                    ui.set_start_minimised(prefs.start_minimised);
                    ui.set_minimise_to_tray(prefs.minimise_to_tray);
                    ui.set_idle_timeout_index(
                        Self::IDLE_TIMEOUT_CHOICES
                            .iter()
                            .position(|choice| *choice == prefs.idle_timeout_secs)
                            .unwrap_or(4) as i32,
                    );
                    if prefs.start_minimised && !self.start_minimised_applied {
                        self.start_minimised_applied = true;
                        ui.window().set_minimized(true);
                    }
                    ui.set_instructor_mode_enabled(prefs.instructor_mode_enabled);
                    ui.set_dcs_enabled(prefs.dcs_enabled);
                    ui.set_background_noise_enabled(prefs.background_noise_enabled);
                    ui.set_noise_gain(f32::from(prefs.noise_gain_db));
                    ui.set_hf_noise_gain(f32::from(prefs.hf_noise_gain_db));
                    ui.set_effects_amount(f32::from(prefs.effects_amount));
                    ui.set_effects_encryption(prefs.effects_encryption);
                    ui.set_recording_enabled(prefs.recording_enabled);
                    ui.set_recording_allow_me(prefs.recording_allow_me);
                    ui.set_recording_tone(prefs.recording_disallowed_tone);
                    ui.set_recording_mixdown(prefs.recording_mixdown);
                    ui.set_recording_format(if prefs.recording_mp3 {
                        2
                    } else if prefs.recording_opus {
                        1
                    } else {
                        0
                    });
                    ui.set_language(i32::from(prefs.language));
                    apply_language_choice(prefs.language);
                    ui.set_recording_bitrate(f32::from(prefs.recording_bitrate_kbps));
                    ui.set_recording_per_speaker(prefs.recording_per_speaker);
                    self.recording_base_dir = if prefs.recording_dir.is_empty() {
                        self.default_recording_dir.clone()
                    } else {
                        prefs.recording_dir.clone()
                    };
                    ui.set_recording_dir_display(self.recording_base_dir.clone().into());
                    ui.set_overlay(prefs.overlay_enabled);
                    self.overlay_position = match (prefs.overlay_x, prefs.overlay_y) {
                        (Some(x), Some(y)) => Some((x, y)),
                        _ => None,
                    };
                    self.overlay_size = match (prefs.overlay_w, prefs.overlay_h) {
                        (Some(w), Some(h)) => Some((w, h)),
                        _ => None,
                    };
                    self.main_position = match (prefs.main_x, prefs.main_y) {
                        (Some(x), Some(y)) => Some((x, y)),
                        _ => None,
                    };
                    self.main_size = match (prefs.main_w, prefs.main_h) {
                        (Some(w), Some(h)) => Some((w, h)),
                        _ => None,
                    };
                    if let Some((width, height)) = self.main_size {
                        ui.window()
                            .set_size(slint::WindowSize::Physical(slint::PhysicalSize {
                                width,
                                height,
                            }));
                    }
                    if let Some((x, y)) = self.main_position {
                        ui.window().set_position(slint::WindowPosition::Physical(
                            slint::PhysicalPosition { x, y },
                        ));
                    }
                    self.set_overlay_visible(prefs.overlay_enabled);
                    ui.set_ambient_enabled(prefs.ambient_enabled);
                    ui.set_ambient_intercom_enabled(prefs.ambient_intercom_enabled);
                    ui.set_ambient_volume(f32::from(prefs.ambient_volume));
                    if let Some(handle) = &self.handle {
                        handle.master.send_replace(self.master_levels(ui));
                        handle.vox.send_replace(self.vox(ui));
                        handle.ptt_delays.send_replace(self.ptt_delays(ui));
                        handle.tones.send_replace(self.tones(ui));
                        handle.background.send_replace(self.background(ui));
                        handle.recording.send_replace(self.recording(ui));
                        handle.ambient.send_replace(self.ambient(ui));
                    }
                    self.wanted_joystick = prefs.joystick_guid.clone();
                }
                self.profiles = data;
                ui.set_controls_saved(self.controls(ui) == self.profiles.preferences);
                ui.set_saved_servers(names(self.profiles.servers.iter().map(|s| s.name.clone())));
                self.refresh_binding_profile_names(ui);
                ui.set_saved_presets(names(self.profiles.presets.iter().map(|p| p.name.clone())));
                ui.set_server_index(
                    self.profiles
                        .servers
                        .iter()
                        .position(|s| s.name == ui.get_server_name().as_str())
                        .map_or(-1, |i| i as i32),
                );
                ui.set_preset_index(
                    self.profiles
                        .presets
                        .iter()
                        .position(|p| p.name == ui.get_preset_name().as_str())
                        .map_or(-1, |i| i as i32),
                );
                ui.set_storage_status(if transfer == 8 {
                    10
                } else if transfer == 9 {
                    11
                } else {
                    0
                });
            }
            Err(error) => ui.set_storage_status(error as i32),
        }
    }
    fn tick(&mut self, ui: &MainWindow) {
        ui.global::<Theme>().set_light(ui.get_light_theme());
        self.poll_diagnostic(ui);
        self.poll_devices(ui);
        self.poll_storage(ui);
        // Keep the live main-window geometry current for the next
        // Save controls (restored after prefs load above).
        let position = ui.window().position();
        self.main_position = Some((position.x, position.y));
        let size = ui.window().size();
        self.main_size = Some((size.width, size.height));
        self.poll_tray(ui);
        // Minimise-to-tray (upstream OnStateChanged Hide): with the
        // preference on, a minimised main window hides instead of
        // leaving a taskbar button; the tray icon restores it.
        if ui.get_minimise_to_tray() && ui.window().is_visible() && ui.window().is_minimized() {
            let _ = ui.hide();
        }
        let now = Instant::now();
        self.ptt.tick(now);
        let background = self.poll_background(ui);
        let Some(handle) = &self.handle else {
            self.ptt.invalidate(now);
            self.instructor_active = None;
            // Deferred auto-connect switch: fires once the
            // disconnect has fully wound down (handle taken).
            if !ui.get_autoconnect_prompt_visible()
                && !ui.get_busy()
                && self.diagnostic.is_none()
                && !self.discovering
                && let Some(target) = self.pending_autoconnect.take()
            {
                ui.set_server(target.as_str().into());
                self.connect(ui);
            }
            return;
        };
        let snapshot = handle.view.borrow().clone();
        let finished = handle.finished();
        // Instructor linking needs both the server policy and the
        // local InstructorMode opt-in (upstream gate).
        self.instructor_allowed = ui.get_instructor_mode_enabled()
            && srs_toc::observation::POLICY_KEYS
                .iter()
                .position(|key| *key == "ALLOW_INSTRUCTOR_MODE")
                .and_then(|index| snapshot.details.policy.get(index).copied())
                .flatten()
                == Some(true);
        self.publish_details(ui, snapshot.details.clone());
        ui.set_retry_attempt(snapshot.retry_attempt as i32);
        ui.set_rejected(snapshot.status.rejected_packets.to_string().into());
        ui.set_overflows(snapshot.status.playback_overflows.to_string().into());
        ui.set_clipped(snapshot.status.clipped_samples.to_string().into());
        ui.set_speakers(snapshot.status.peak_speakers.to_string().into());
        ui.set_transmitter(if ui.get_show_transmitter_name() {
            snapshot.transmitter.clone().into()
        } else {
            String::new().into()
        });
        ui.set_dcs_linked(snapshot.dcs_linked);
        ui.set_recording_status(
            match &snapshot.status.recording_dir {
                Some(dir) if snapshot.status.recording_dropped > 0 => {
                    format!(
                        "Recording to {dir} (dropped {})",
                        snapshot.status.recording_dropped
                    )
                }
                Some(dir) => format!("Recording to {dir}"),
                None => String::new(),
            }
            .into(),
        );
        if snapshot.dcs_suggestion.is_some() && snapshot.dcs_suggestion != self.dcs_suggestion_seen
        {
            self.dcs_suggestion_seen = snapshot.dcs_suggestion.clone();
            if let Some(suggestion) = snapshot.dcs_suggestion.clone() {
                self.handle_suggestion(ui, &suggestion);
            }
        }
        if snapshot.dcs_selected.is_some() && snapshot.dcs_selected != self.dcs_selected_seen {
            self.dcs_selected_seen = snapshot.dcs_selected;
            if let Some(slot) = snapshot.dcs_selected {
                self.select_radio(ui, slot as i32);
            }
        }
        let ready = !self.stopping
            && matches!(
                snapshot.status.phase,
                Phase::Receiving | Phase::Transmitting
            );
        if !ready && snapshot.retry_attempt > 0 {
            self.restore_monitor = true;
            self.pending = None;
            self.pending_selection = None;
            self.pending_monitor = None;
        }
        if ready && std::mem::take(&mut self.restore_monitor) {
            self.monitor = snapshot.monitor;
            self.refresh_rows(ui);
            self.editor(ui);
        }
        if !ready || self.pending.is_some() {
            self.invalidate(ui);
        }
        let acknowledged = self.pending.is_some_and(|id| id == snapshot.completed_edit);
        if acknowledged {
            self.pending = None;
            if let Some(monitor) = self.pending_monitor.take()
                && snapshot.problem == Problem::None
            {
                self.monitor = monitor;
                self.refresh_rows(ui);
                self.editor(ui);
            }
            if let Some(selected) = self.pending_selection.take()
                && snapshot.problem == Problem::None
            {
                ui.set_selected(selected as i32);
                self.editor(ui);
            }
            self.invalidate(ui);
            ui.set_problem(snapshot.problem as i32);
        }
        if self.radios != snapshot.radios {
            self.invalidate(ui);
            self.radios = snapshot.radios;
            self.refresh_rows(ui);
            self.editor(ui);
        }
        if snapshot.problem != self.last_problem {
            self.last_problem = snapshot.problem;
            ui.set_problem(snapshot.problem as i32);
        }
        for (slot, until) in self.rx_until.iter_mut().enumerate() {
            if snapshot.status.received_frames[slot] > self.last_received[slot] {
                *until = now + Duration::from_millis(200);
            }
        }
        self.last_received = snapshot.status.received_frames;
        let active = std::array::from_fn(|slot| ready && self.rx_until[slot] > now);
        if active != self.rx_active {
            self.rx_active = active;
            self.refresh_rows(ui);
        }
        ui.set_rx_active(active.iter().any(|rx| *rx));
        ui.set_ready(ready);
        ui.set_editing(self.pending.is_some() || snapshot.editing);
        if ready
            && self.pending.is_none()
            && !snapshot.editing
            && self.transfer == 0
            && ui.get_background_enabled()
        {
            if let Some(sample) = background.as_ref() {
                self.ptt.background(sample, now);
            } else {
                self.ptt.invalidate_background();
            }
        } else {
            self.ptt.invalidate_background();
        }
        ui.set_armed(self.ptt.armed_foreground());
        ui.set_armed_background(self.ptt.armed_background());
        let phase_value = if self.stopping && !finished {
            5
        } else {
            match snapshot.status.phase {
                Phase::Connecting => 1,
                Phase::Receiving => 2,
                Phase::Transmitting => 3,
                Phase::Stopped => 4,
            }
        };
        ui.set_phase(phase_value);
        self.transponder = snapshot.transponder;
        // Persist seat changes (spinner/9040) through the profile
        // store once, when the watch value actually changes.
        let seat = self
            .handle
            .as_ref()
            .and_then(|handle| *handle.intercom_channel.borrow());
        if let Some(channel) = seat
            && channel != self.profiles.preferences.intercom_channel
        {
            let mut data = self.profiles.clone();
            data.preferences.intercom_channel = channel;
            self.store_command(ui, Command::Save(data));
        }
        self.dcs_linked = snapshot.dcs_linked;
        self.lua_unit_id = snapshot.lua_unit_id;
        self.dcs_control = snapshot.dcs_control;
        // Settings combo order is [both, client-only, server-if-set]
        // mapping to upstream ordinals [2, 1, 0].
        self.always_transponder_overlay = ui.get_always_allow_transponder_overlay();
        let forces = (
            ui.get_always_allow_hotas_controls(),
            self.always_transponder_overlay,
            ui.get_allow_dcs_ptt(),
            ui.get_rotary_style_increment(),
            ui.get_disable_expansion_radios(),
        );
        if forces != self.control_forces_sent {
            self.control_forces_sent = forces;
            if let Some(handle) = &self.handle {
                handle.control_forces.send_replace(forces);
            }
        }
        let mapped_selection = [2, 1, 0][ui.get_preset_source().clamp(0, 2) as usize];
        if mapped_selection != self.preset_selection {
            self.preset_selection = mapped_selection;
            self.publish_client_presets();
        }
        if self.server_presets != snapshot.details.server_presets {
            self.server_presets = snapshot.details.server_presets.clone();
        }
        if let Some(overlay) = &self.overlay {
            overlay.set_phase(phase_value);
            let (txp_text, txp_enabled) = match self.transponder {
                Some(state) => (
                    format!(
                        "IFF M1 {} · M2 {} · M3 {} · M4 {} · {}",
                        state.mode1,
                        state.mode2,
                        state.mode3,
                        if state.mode4 { "ON" } else { "OFF" },
                        match state.status {
                            1 => "NORMAL",
                            2 => "IDENT",
                            _ => "OFF",
                        }
                    ),
                    state.control == 1,
                ),
                None => (String::new(), false),
            };
            overlay.set_txp_text(txp_text.into());
            overlay.set_txp_enabled(txp_enabled);
            overlay.set_intercom_enabled(
                self.dcs_linked
                    && self
                        .lua_unit_id
                        .is_some_and(|unit| unit >= srs_client::INTERCOM_UNIT_ID_OFFSET),
            );
            if let Some(handle) = &self.handle
                && let Some(channel) = *handle.intercom_channel.borrow()
            {
                overlay.set_intercom_seat(i32::try_from(channel).unwrap_or(i32::MAX));
            }
            // Overlay channel dropdown: model follows the selected
            // radio's effective (client+server) preset list (push
            // only on signature change so an open dropdown is not
            // churned by ticks); the index follows the frequency.
            if let Some(radio) = self.radios.get(ui.get_selected() as usize) {
                let channels = self.effective_channels(&radio.name);
                let signature = channels
                    .iter()
                    .map(|c| format!("{}|{};", c.name, c.frequency_mhz.to_bits()))
                    .collect::<String>();
                if signature != self.channel_sync {
                    self.channel_sync = signature;
                    self.channel_freq_sync = u64::MAX;
                    overlay.set_channel_names(names(
                        channels.iter().enumerate().map(|(index, channel)| {
                            channel_label(index, channel, radio.modulation)
                        }),
                    ));
                }
                let bits = radio.frequency_hz.to_bits();
                if bits != self.channel_freq_sync {
                    self.channel_freq_sync = bits;
                    let index = channels.iter().position(|channel| {
                        crate::dcs::channel_frequency_hz(channel, radio.modulation)
                            .is_some_and(|hz| (hz - radio.frequency_hz).abs() < 1.0)
                    });
                    overlay.set_channel_index(
                        index
                            .and_then(|index| i32::try_from(index).ok())
                            .unwrap_or(-1),
                    );
                }
            }
            // Per-row channel picker: same guarded sync as the
            // selected-radio dropdown, keyed by picker slot. The
            // picker lives at window level (not in the tick-rebuilt
            // row models), so pushing only on signature/frequency
            // change keeps an open combo stable. A slot that stops
            // being tunable or loses its channels closes the picker.
            if overlay.get_picker_slot() > 0 {
                let picker = usize::try_from(overlay.get_picker_slot())
                    .ok()
                    .and_then(|slot| {
                        self.radios
                            .get(slot)
                            .filter(|radio| {
                                !matches!(
                                    radio.modulation,
                                    Modulation::DISABLED | Modulation::INTERCOM
                                )
                            })
                            .map(|radio| {
                                (
                                    slot,
                                    radio.name.clone(),
                                    radio.modulation,
                                    radio.frequency_hz,
                                )
                            })
                    });
                match picker {
                    Some((slot, radio_name, modulation, frequency_hz)) => {
                        let channels = self.effective_channels(&radio_name);
                        if channels.is_empty() {
                            overlay.set_picker_slot(0);
                        } else {
                            let signature = channel_signature(slot, &channels);
                            if signature != self.channel_picker_sync {
                                self.channel_picker_sync = signature;
                                self.channel_picker_freq_sync = u64::MAX;
                                overlay.set_picker_names(names(channels.iter().enumerate().map(
                                    |(index, channel)| channel_label(index, channel, modulation),
                                )));
                            }
                            let bits = frequency_hz.to_bits();
                            if bits != self.channel_picker_freq_sync {
                                self.channel_picker_freq_sync = bits;
                                overlay.set_picker_index(channel_picker_index(
                                    &channels,
                                    modulation,
                                    frequency_hz,
                                ));
                            }
                        }
                    }
                    None => overlay.set_picker_slot(0),
                }
            }
            if overlay.get_selected() != ui.get_selected()
                && let Some(radio) = self.radios.get(ui.get_selected() as usize)
            {
                overlay.set_freq_text(format!("{:.6}", radio.frequency_hz / 1e6).into());
                overlay.set_guard_text(
                    if radio.guard_hz > 10_000.0 {
                        format!("{:.6}", radio.guard_hz / 1e6)
                    } else {
                        String::new()
                    }
                    .into(),
                );
                if let Some(level) = self.monitor.get(ui.get_selected() as usize) {
                    overlay.set_pan_value(f32::from(level.pan()));
                }
            }
            overlay.set_selected(ui.get_selected());
            if let Some(level) = self.monitor.get(ui.get_selected() as usize) {
                overlay.set_volume_value(f32::from(level.percent()));
            }
            let no_transmitters: [String; RADIO_COUNT] = Default::default();
            let transmitters = if ui.get_show_transmitter_name() {
                &snapshot.radio_transmitters
            } else {
                &no_transmitters
            };
            // Per-row current channel labels (matched by
            // frequency against each radio's effective preset
            // list, like the selected-radio dropdown index).
            let mut channel_labels: [String; RADIO_COUNT] = Default::default();
            let mut has_channels: [bool; RADIO_COUNT] = Default::default();
            for (slot, radio) in self.radios.iter().enumerate().skip(1) {
                if matches!(radio.modulation, Modulation::AM | Modulation::FM) {
                    let channels = self.effective_channels(&radio.name);
                    has_channels[slot] = !channels.is_empty();
                    if let Some(channel) = channels.iter().find(|channel| {
                        crate::dcs::channel_frequency_hz(channel, radio.modulation)
                            .is_some_and(|hz| (hz - radio.frequency_hz).abs() < 1.0)
                    }) {
                        channel_labels[slot] = channel.name.clone();
                    }
                }
            }
            overlay.set_radios(rows(
                &self.radios,
                &self.monitor,
                &self.rx_active,
                transmitters,
                &channel_labels,
                &has_channels,
                self.instructor_active
                    .as_ref()
                    .map_or(-1, |(slot, _)| *slot as i32),
            ));
            overlay.set_presets(names(self.profiles.presets.iter().map(|p| p.name.clone())));
            if ui.get_preset_index() != self.overlay_preset_synced {
                self.overlay_preset_synced = ui.get_preset_index();
                overlay.set_preset_index(self.overlay_preset_synced);
            }
            overlay.set_instructor_allowed(self.instructor_allowed);
            overlay.set_overlay_opacity(ui.get_radio_opacity() / 100.0);
            overlay.set_instructor_active(self.instructor_active.is_some());
        }
        ui.set_sent(snapshot.status.sent_frames.to_string().into());
        ui.set_received(snapshot.status.mixed_frames.to_string().into());
        self.publish(ui);
        if finished {
            self.invalidate(ui);
            self.handle.take(); // Finished thread: join cannot wait on network or devices.
            self.pending = None;
            // A preset load pending at termination must not leak into the
            // next session: only the retry branch may retain these, and it
            // clears them itself (see the `retry_attempt` branch above).
            self.pending_selection = None;
            self.pending_monitor = None;
            ui.set_busy(false);
            ui.set_ready(false);
            ui.set_editing(false);
            ui.set_phase(4);
            if !snapshot.finished {
                ui.set_problem(Problem::Runtime as i32);
            }
        }
    }
}

pub fn run() -> Result<(), slint::PlatformError> {
    let (ui, app, timer) = setup(Worker::default_path())?;
    let result = ui.run();
    timer.stop();
    // Explicitly drop/join even while the window/callback objects still exist.
    app.borrow_mut().diagnostic.take();
    app.borrow_mut().background.take();
    app.borrow_mut().handle.take();
    app.borrow_mut().storage.take();
    app.borrow_mut().discovery.take();
    result
}
type Application = (MainWindow, Rc<RefCell<App>>, Timer);
fn setup(profile_path: Option<std::path::PathBuf>) -> Result<Application, slint::PlatformError> {
    let selector = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into());
    #[cfg(target_os = "linux")]
    let selector = selector.with_winit_window_attributes_hook(|attributes| {
        use slint::winit_030::winit::platform::{
            wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11,
        };
        let attributes = WindowAttributesExtWayland::with_name(
            attributes,
            srs_input::APPLICATION_ID,
            "srs-desktop",
        );
        WindowAttributesExtX11::with_name(attributes, srs_input::APPLICATION_ID, "srs-desktop")
    });
    #[cfg(all(test, target_os = "linux"))]
    let selector = {
        use slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11;
        let mut builder = slint::winit_030::winit::event_loop::EventLoop::<
            slint::winit_030::SlintEvent,
        >::with_user_event();
        builder.with_any_thread(true);
        selector.with_winit_event_loop_builder(builder)
    };
    selector.select()?;
    let ui = MainWindow::new()?;
    let inputs = Vec::new();
    let outputs = Vec::new();
    let discovery = devices::Worker::start().ok();
    let default_label = ui.global::<Strings>().get_system_default();
    ui.set_inputs(device_model(&inputs, default_label.clone()));
    ui.set_outputs(device_model(&outputs, default_label));
    let radios = disabled_radios();
    ui.set_radios(rows(
        &radios,
        &DEFAULT_MONITOR,
        &[false; RADIO_COUNT],
        &Default::default(),
        &Default::default(),
        &Default::default(),
        -1,
    ));
    let recording_base_dir = profile_path
        .as_ref()
        .and_then(|path| path.parent())
        .map(|dir| dir.join("recordings").to_string_lossy().into_owned())
        .unwrap_or_default();
    let channel_presets_dir = profile_path
        .as_ref()
        .and_then(|path| path.parent())
        .map(|dir| dir.join("channel-presets"))
        .or_else(|| {
            Worker::default_path()
                .and_then(|path| path.parent().map(|dir| dir.join("channel-presets")))
        });
    let client_presets = channel_presets_dir
        .as_deref()
        .map_or_else(Vec::new, crate::dcs::load_client_presets);
    ui.set_recording_dir_display(recording_base_dir.clone().into());
    let storage = Worker::start(profile_path).ok();
    ui.set_storage_busy(storage.is_some());
    ui.set_storage_status(if storage.is_some() { 1 } else { 2 });
    let app = Rc::new(RefCell::new(App {
        handle: None,
        diagnostic: None,
        ptt: UiInput::new(Instant::now()),
        intercom_held: false,
        intercom_generation: 0,
        overlay: None,
        overlay_position: None,
        overlay_size: None,
        main_position: None,
        main_size: None,
        overlay_preset_synced: -2,
        instructor_active: None,
        transponder: None,
        dcs_linked: false,
        lua_unit_id: None,
        dcs_control: 0,
        always_transponder_overlay: false,
        start_minimised_applied: false,
        tray: crate::tray::Tray::new(),
        control_forces_sent: (false, false, true, false, false),
        server_presets: Vec::new(),
        preset_selection: 2,
        client_presets,
        channel_presets_dir,
        channel_sync: String::new(),
        channel_freq_sync: u64::MAX,
        channel_picker_sync: String::new(),
        channel_picker_freq_sync: u64::MAX,
        instructor_allowed: false,
        overlay_ptt_held: false,
        overlay_generation: 0,
        background: srs_input::Worker::spawn().ok(),
        background_revision: 0,
        joysticks: vec![],
        wanted_joystick: String::new(),
        radios,
        inputs,
        outputs,
        discovery,
        discovering: false,
        wanted_input: "default".into(),
        wanted_output: "default".into(),
        missing_input: None,
        missing_output: None,
        ptt_key: 8,
        bindings: profiles::default_bindings(),
        capturing: None,
        dcs_selected_seen: None,
        dcs_suggestion_seen: None,
        connected_server: String::new(),
        pending_autoconnect: None,
        default_recording_dir: recording_base_dir.clone(),
        recording_base_dir,
        modifiers: false,
        ctrl: false,
        shift: false,
        alt: false,
        details: srs_toc::observation::SessionDetails::default(),
        pending: None,
        pending_selection: None,
        pending_monitor: None,
        monitor: DEFAULT_MONITOR,
        storage_busy: storage.is_some(),
        load_preferences: true,
        transfer: 0,
        storage,
        profiles: Data::default(),
        next_edit: 0,
        stopping: false,
        last_problem: Problem::None,
        last_received: [0; RADIO_COUNT],
        restore_monitor: false,
        rx_until: [Instant::now(); RADIO_COUNT],
        rx_active: [false; RADIO_COUNT],
    }));
    app.borrow_mut().refresh_devices(&ui);
    app.borrow_mut().refresh_bindings(&ui);
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    // Weak UI references prevent callback cycles. try_borrow_mut handles Slint's
    // nested pointer cancellation when a state update disables the PTT pad;
    // all disabling paths invalidate ownership before changing UI properties.
    macro_rules! callback {
        ($name:ident, |$state:ident, $window:ident $(, $arg:ident)*| $body:block) => {{
            let state = app.clone(); let weak = ui.as_weak();
            ui.$name(move |$($arg),*| {
                if let Some($window) = weak.upgrade() && let Ok(mut $state) = state.try_borrow_mut() { $body }
            });
        }};
    }
    callback!(on_navigate, |state, window, page| {
        if (0..=6).contains(&page) {
            state.invalidate(&window);
            window.set_page(page);
        }
    });
    callback!(on_refresh_devices, |state, window| {
        state.refresh_devices(&window);
    });
    callback!(on_rebind, |state, window, key| {
        state.rebind(&window, key);
    });
    callback!(on_capture_binding, |state, window, index| {
        state.start_capture(&window, index);
    });
    callback!(on_clear_binding, |state, window, index| {
        state.clear_binding(&window, index);
    });
    callback!(on_background_action, |state, window, action| {
        state.background_action(&window, action);
    });
    callback!(on_master_action, |state, window| {
        state.master_action(&window);
    });
    callback!(on_vox_action, |state, window| {
        state.vox_action(&window);
    });
    callback!(on_ptt_delay_action, |state, window| {
        state.ptt_delay_action(&window);
    });
    callback!(on_control_forces_action, |state, window| {
        state.control_forces_action(&window);
    });
    callback!(on_autoconnect_accept, |state, window| {
        state.autoconnect_accept(&window);
    });
    callback!(on_autoconnect_decline, |state, window| {
        state.autoconnect_decline(&window);
    });
    callback!(on_tone_action, |state, window| {
        state.tone_action(&window);
    });
    // Compact overlay window: created hidden up front so its
    // callbacks can capture the app handle; shown by the toggle.
    if let Ok(overlay) = OverlayWindow::new() {
        let _ = overlay.hide();
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_select_radio(move |slot| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.select_radio(&main, slot);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_tune(move |code| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.radio_button(&main, code);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_apply_guard(move |text| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.apply_guard_text(&main, &text);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_save_preset(move |name| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.save_current_preset(&main, &name);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_apply_freq(move |text| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.apply_freq_text(&main, &text);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_channel_select(move |index| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.select_channel(&main, index);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_preset_reload(move || {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.reload_client_presets(&main);
                }
            });
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_preset_create(move || {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.create_preset_file(&main);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_import_presets(move || {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.profile_action(&main, 8);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_export_presets(move || {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.profile_action(&main, 9);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_remove_preset(move |index| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.remove_preset_by_index(&main, index as usize);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            overlay.on_txp_step(move |kind, delta| {
                if let Ok(mut state) = state.try_borrow_mut() {
                    state.step_transponder_mode(kind, delta);
                }
            });
            let state = app.clone();
            overlay.on_intercom_seat_changed(move |channel| {
                if let Ok(mut state) = state.try_borrow_mut() {
                    state.set_intercom_seat(channel);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_txp_action(move |kind| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.transponder_action(&main, kind);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_instructor_toggle(move |slot, unit| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.toggle_instructor(&main, slot as usize, &unit);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_load_preset(move |index| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.apply_preset_by_index(&main, index as usize);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_tune_slot(move |slot, code| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.radio_button_on(&main, slot, code);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_volume_changed(move |value| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let slot = main.get_selected() as usize;
                    if let Some(level) = state.monitor.get(slot).copied() {
                        state.edit_monitor_slot(&main, slot, value.clamp(0, 100), level.muted());
                    }
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_pan_changed(move |pan| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.edit_pan(&main, pan);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_toggle_simul(move |slot| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.toggle_simul_slot(&main, slot as usize);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_toggle_rx_only(move |slot| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.toggle_rx_only_slot(&main, slot as usize);
                }
            });
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_toggle_retransmit(move |slot| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.toggle_retransmit_slot(&main, slot as usize);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_toggle_modulation(move |slot| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.toggle_modulation_slot(&main, slot as usize);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_step_volume(move |slot, up| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.step_volume_slot(&main, slot as usize, up);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_volume_slot_changed(move |slot, value| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut())
                    && let Ok(slot) = usize::try_from(slot)
                    && let Some(level) = state.monitor.get(slot).copied()
                {
                    state.edit_monitor_slot(&main, slot, value.clamp(0, 100), level.muted());
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_channel_step(move |slot, up| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.radio_action_on(
                        &main,
                        slot,
                        if up {
                            keyboard::RadioAction::ChannelUp
                        } else {
                            keyboard::RadioAction::ChannelDown
                        },
                    );
                }
            });
        }
        {
            let state = app.clone();
            overlay.on_open_channel_picker(move |slot| {
                if let Ok(mut state) = state.try_borrow_mut() {
                    // Toggling: reopening the open slot closes the picker;
                    // switching slots forces a guarded model re-push.
                    let open = state
                        .overlay
                        .as_ref()
                        .is_some_and(|overlay| overlay.get_picker_slot() == slot);
                    if open {
                        if let Some(overlay) = &state.overlay {
                            overlay.set_picker_slot(0);
                        }
                    } else if state.overlay.is_some() {
                        state.channel_picker_sync.clear();
                        state.channel_picker_freq_sync = u64::MAX;
                        if let Some(overlay) = &state.overlay {
                            overlay.set_picker_slot(slot);
                        }
                    }
                }
            });
            let state = app.clone();
            overlay.on_close_channel_picker(move || {
                if let Ok(state) = state.try_borrow()
                    && let Some(overlay) = &state.overlay
                {
                    overlay.set_picker_slot(0);
                }
            });
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_channel_select_slot(move |slot, index| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    let result = state.select_channel_on(&main, slot as usize, index);
                    main.set_problem(result.err().unwrap_or(Problem::None) as i32);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_toggle_mute(move |slot| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.toggle_mute_slot(&main, slot as usize);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_ptt_changed(move |on| {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.overlay_ptt_event(&main, on);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.on_close_overlay(move || {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.hide_overlay(&main);
                }
            });
        }
        {
            let state = app.clone();
            let main = ui.as_weak();
            overlay.window().on_close_requested(move || {
                if let (Some(main), Ok(mut state)) = (main.upgrade(), state.try_borrow_mut()) {
                    state.hide_overlay(&main);
                }
                slint::CloseRequestResponse::KeepWindowShown
            });
        }
        app.borrow_mut().overlay = Some(overlay);
    }
    callback!(on_overlay_action, |state, window| {
        state.overlay_action(&window);
    });
    callback!(on_noise_action, |state, window| {
        state.noise_action(&window);
    });
    callback!(on_effects_action, |state, window| {
        state.effects_action(&window);
    });
    callback!(on_choose_recording_dir, |state, window| {
        state.choose_recording_dir(&window);
    });
    callback!(on_recording_action, |state, window| {
        state.recording_action(&window);
    });
    {
        // Immutable borrow: language selection touches no App state.
        let state = app.clone();
        let weak = ui.as_weak();
        ui.on_language_action(move || {
            if let Some(window) = weak.upgrade()
                && state.try_borrow().is_ok()
            {
                apply_language_choice(u8::try_from(window.get_language().clamp(0, 2)).unwrap_or(0));
            }
        });
    }
    callback!(on_ambient_action, |state, window| {
        state.ambient_action(&window);
    });
    callback!(on_radio_adjust, |state, window, code| {
        state.radio_button(&window, code);
    });
    callback!(on_diagnostic_action, |state, window, action| {
        state.diagnostic_action(&window, action);
    });
    callback!(on_connect_requested, |state, window| {
        state.connect(&window);
    });
    callback!(on_disconnect_requested, |state, window| {
        state.disconnect(&window);
    });
    callback!(on_select_radio, |state, window, slot| {
        state.select_radio(&window, slot);
    });
    callback!(on_edit_pan, |state, window, pan| {
        state.edit_pan(&window, pan);
    });
    callback!(on_edit_monitor, |state, window, volume, muted| {
        state.edit_monitor(&window, volume, muted);
    });
    callback!(on_edit_radio, |state, window, kind| {
        state.edit(&window, kind);
    });
    callback!(on_input_profile_save, |state, window| {
        let result = state.save_binding_profile(&window);
        window.set_problem(result.err().unwrap_or(Problem::None) as i32);
        state.refresh_binding_profile_names(&window);
    });
    callback!(on_input_profile_apply, |state, window| {
        state.apply_binding_profile(&window);
    });
    callback!(on_input_profile_copy, |state, window| {
        let result = state.copy_binding_profile(&window);
        window.set_problem(result.err().unwrap_or(Problem::None) as i32);
        state.refresh_binding_profile_names(&window);
    });
    callback!(on_input_profile_rename, |state, window| {
        let result = state.rename_binding_profile(&window);
        window.set_problem(result.err().unwrap_or(Problem::None) as i32);
        state.refresh_binding_profile_names(&window);
    });
    callback!(on_input_profile_delete, |state, window| {
        let result = state.delete_binding_profile(&window);
        window.set_problem(result.err().unwrap_or(Problem::None) as i32);
        state.refresh_binding_profile_names(&window);
    });
    callback!(on_channel_select, |state, window, index| {
        let result = state.select_channel(&window, index);
        window.set_problem(result.err().unwrap_or(Problem::None) as i32);
    });
    callback!(on_preset_reload, |state, window| {
        state.reload_client_presets(&window);
    });
    callback!(on_preset_create, |state, window| {
        let result = state.create_preset_file(&window);
        window.set_problem(result.err().unwrap_or(Problem::None) as i32);
    });
    callback!(on_profile_action, |state, window, action| {
        state.profile_action(&window, action);
    });
    callback!(on_profile_selected, |state, window, kind| {
        state.invalidate(&window);
        if kind == 0 {
            if let Ok(index) = usize::try_from(window.get_server_index())
                && let Some(server) = state.profiles.servers.get(index)
            {
                window.set_server_name(server.name.as_str().into());
            }
        } else if let Ok(index) = usize::try_from(window.get_preset_index())
            && let Some(preset) = state.profiles.presets.get(index)
        {
            window.set_preset_name(preset.name.as_str().into());
        }
    });
    callback!(on_focused_input, |state, window, kind| {
        state.event(
            &window,
            2,
            match kind {
                0 => Input::Press,
                1 => Input::Release,
                _ => Input::Invalidate,
            },
        );
    });
    callback!(on_pointer_input, |state, window, kind| {
        state.event(
            &window,
            1,
            match kind {
                0 => Input::Press,
                1 => Input::Release,
                _ => Input::Invalidate,
            },
        );
    });
    let state = app.clone();
    let weak = ui.as_weak();
    ui.window().on_winit_window_event(move |_, event| {
        if let Some(window) = weak.upgrade()
            && let Ok(mut state) = state.try_borrow_mut()
        {
            match event {
                WindowEvent::Focused(focused) => {
                    state.ptt.focus(*focused, Instant::now());
                    state.release_intercom();
                    state.release_overlay_ptt();
                    state.publish(&window);
                }
                WindowEvent::ModifiersChanged(modifiers) => {
                    state.modifiers = !modifiers.state().is_empty();
                    state.ctrl = modifiers.state().control_key();
                    state.shift = modifiers.state().shift_key();
                    state.alt = modifiers.state().alt_key();
                    if state.modifiers {
                        state.ptt.invalidate_foreground(Instant::now());
                        state.release_intercom();
                        state.release_overlay_ptt();
                        state.publish(&window);
                    }
                }
                WindowEvent::Occluded(true) => {
                    state.ptt.invalidate_foreground(Instant::now());
                    state.release_intercom();
                    state.release_overlay_ptt();
                    state.publish(&window);
                }
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic,
                    ..
                } => {
                    // Capture mode consumes every key event: a valid
                    // Ctrl/Alt chord is assigned (clearing duplicates),
                    // Escape cancels, anything else keeps waiting.
                    if let Some(index) = state.capturing {
                        if event.state == ElementState::Pressed && !event.repeat && !is_synthetic {
                            if keyboard::is_escape(&event.logical_key) {
                                state.cancel_capture(&window);
                            } else if let Some(binding) = keyboard::capture_binding(
                                &event.logical_key,
                                state.ctrl,
                                state.shift,
                                state.alt,
                            ) {
                                state.captured_binding(&window, index, binding);
                            } else {
                                state.invalidate(&window);
                            }
                        }
                        return EventResult::PreventDefault;
                    }
                    if let Some(bound) = keyboard::bound_action(
                        &event.logical_key,
                        state.ctrl,
                        state.shift,
                        state.alt,
                        &state.bindings,
                    ) {
                        // Intercom PTT is hold-style: press and
                        // release edges both dispatch (repeats never).
                        if matches!(bound, keyboard::BoundAction::IntercomPtt) {
                            let input = match (event.state, event.repeat, is_synthetic) {
                                (ElementState::Released, _, _) => Input::Release,
                                (_, true, _) | (_, _, true) => Input::Repeat,
                                _ => Input::Press,
                            };
                            state.intercom_ptt_event(&window, input);
                            return EventResult::PreventDefault;
                        }
                        if event.state == ElementState::Pressed && !event.repeat && !is_synthetic {
                            match bound {
                                // Hold-style: dispatched above.
                                keyboard::BoundAction::IntercomPtt => {}
                                keyboard::BoundAction::Next => {
                                    let selected = window.get_selected();
                                    state.select_radio(
                                        &window,
                                        if selected >= 10 { 1 } else { selected + 1 },
                                    );
                                }
                                keyboard::BoundAction::Previous => {
                                    let selected = window.get_selected();
                                    state.select_radio(
                                        &window,
                                        if selected <= 1 { 10 } else { selected - 1 },
                                    );
                                }
                                keyboard::BoundAction::Adjust(action) => {
                                    state.radio_action(&window, action);
                                }
                            }
                        }
                        return EventResult::PreventDefault;
                    }
                    if let Some(shortcut) =
                        keyboard::radio_shortcut(&event.logical_key, state.ctrl, state.shift)
                    {
                        if event.state == ElementState::Pressed && !event.repeat && !is_synthetic {
                            let keyboard::RadioShortcut::Direct(slot) = shortcut;
                            state.select_radio(&window, i32::from(slot));
                        }
                        return EventResult::PreventDefault;
                    }
                    if keyboard::matches(&event.logical_key, state.ptt_key) {
                        if window.get_background_enabled() && window.get_background_mode() == 1 {
                            return EventResult::Propagate;
                        }
                        if state.modifiers {
                            state.invalidate(&window);
                            return EventResult::Propagate;
                        }
                        let input = match (event.state, event.repeat, is_synthetic) {
                            (ElementState::Released, _, _) => Input::Release,
                            (_, true, _) | (_, _, true) => Input::Repeat,
                            _ => Input::Press,
                        };
                        state.event(&window, 0, input);
                        return EventResult::PreventDefault;
                    }
                }
                _ => (),
            }
        }
        EventResult::Propagate
    });
    let state = app.clone();
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        let mut quit = true;
        if let Some(window) = weak.upgrade()
            && let Ok(mut state) = state.try_borrow_mut()
        {
            quit = state.request_quit(&window);
        }
        if quit {
            slint::CloseRequestResponse::HideWindow
        } else {
            slint::CloseRequestResponse::KeepWindowShown
        }
    });
    let timer = Timer::default();
    let state = app.clone();
    let weak = ui.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
        if let Some(window) = weak.upgrade()
            && let Ok(mut state) = state.try_borrow_mut()
        {
            state.tick(&window);
        }
    });
    Ok((ui, app, timer))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use slint::Model;
    struct Peer(Option<std::thread::JoinHandle<()>>);
    impl Drop for Peer {
        fn drop(&mut self) {
            if let Some(thread) = self.0.take() {
                let _ = thread.join();
            }
        }
    }
    fn generated_peer(address: std::net::SocketAddr) -> Peer {
        Peer(Some(std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let id = srs_protocol::voice::ClientId::from_bytes(b"GGGGGGGGGGGGGGGGGGGGGG")
                        .unwrap();
                    let mut session = srs_client::Session::connect(
                        address,
                        srs_client::Identity::new(id, "Generated GUI receive test"),
                        srs_client::Options::default(),
                    )
                    .await
                    .unwrap();
                    session.authenticate("fixture-blue").await.unwrap();
                    let mut radios = disabled_radios();
                    radios[1] = Radio::tuned(251_125_000.0, Modulation::AM);
                    session.set_radios(radios).await.unwrap();
                    let mut voice = session.open_voice().await.unwrap();
                    voice.press_ptt(1).unwrap();
                    let mut encoder = srs_audio::Encoder::new().unwrap();
                    let mut encoded = [0; srs_audio::MAX_OPUS_BYTES];
                    for frame in 0..12 {
                        let pcm = std::array::from_fn(|index| {
                            let sample = frame * srs_audio::INPUT_SAMPLES + index;
                            (8000.0
                                * (sample as f32 * std::f32::consts::TAU * 440.0 / 16000.0).sin())
                                as i16
                        });
                        let count = encoder.encode(&pcm, &mut encoded).unwrap();
                        voice.send_frame(&encoded[..count]).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    voice.release_ptt();
                    // Retain the owned TCP session throughout the short burst.
                    session.close();
                })
                .await
                .unwrap();
            });
        })))
    }

    #[test]
    #[ignore = "requires test_stock_server.py private server, Xvfb and process-local null PCM"]
    fn desktop_session_smoke() {
        let address =
            std::env::var("SRS_DESKTOP_TEST_SERVER").expect("private test server required");
        assert!(
            address
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .ip()
                .is_loopback()
        );
        let alsa = std::fs::read_to_string(std::env::var("ALSA_CONFIG_PATH").unwrap()).unwrap();
        assert_eq!(alsa, "pcm.!default { type null }\n");
        let profile_dir = tempfile::tempdir().unwrap();
        let (ui, app, heartbeat) = setup(Some(profile_dir.path().join("profiles.json"))).unwrap();
        ui.set_demonstration(true);
        let peer_address: std::net::SocketAddr = address.parse().unwrap();
        let relay = crate::test_relay::Relay::new(peer_address);
        let relay_port = relay.address.port();
        ui.set_server(format!("localhost:{relay_port}").into());
        ui.set_retry(true);
        ui.set_callsign("Synthetic desktop".into());
        ui.set_password("fixture-blue".into());
        assert!(!ui.get_ready());
        let step = Rc::new(RefCell::new(-1));
        let complete = Rc::new(RefCell::new(false));
        let done = complete.clone();
        let weak = ui.as_weak();
        let state = app.clone();
        let began = Instant::now();
        let mut at = Instant::now();
        let mut sent_at_stall = 0;
        let mut saw_long_tx = false;
        let mut peer: Option<Peer> = None;
        let mut saw_rx = false;
        let mut saw_radio_rx = false;
        // Fake-Lua peers for the DCS phase (steps 39+): outbound
        // datagrams to the 9084/9040 listeners, combined state
        // received on 7080.
        let lua = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let combined =
            std::net::UdpSocket::bind(("127.0.0.1", srs_dcs::DCS_OUTGOING_PORT)).unwrap();
        combined.set_nonblocking(true).unwrap();
        let driver = Timer::default();
        driver.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let ui = weak.upgrade().unwrap();
            assert!(
                began.elapsed() < Duration::from_secs(25),
                "desktop test timed out at step {}: GUI phase {}, held {:?}, worker {:?}",
                step.borrow(),
                ui.get_phase(),
                state.borrow().ptt.intent(1, Instant::now()).radio,
                state
                    .borrow()
                    .handle
                    .as_ref()
                    .map(|h| h.view.borrow().status.clone())
            );
            assert_eq!(ui.get_problem(), 0, "desktop session reported an error");
            let mut step = step.borrow_mut();
            if *step == 9 && ui.get_phase() == 3 {
                saw_long_tx = true;
            }
            if ui.get_radios().row_data(0).is_some_and(|row| row.rx) {
                saw_radio_rx = true;
            }
            if ui.get_rx_active() {
                saw_rx = true;
            }
            match *step {
                -1 if !ui.get_device_busy() => {
                    ui.invoke_connect_requested();
                    assert!(ui.get_password().is_empty());
                    *step = 0;
                }
                0 if ui.get_ready()
                    && ui.window().with_winit_window(|window| window.has_focus()) == Some(true) =>
                {
                    assert!(
                        state
                            .borrow()
                            .radios
                            .iter()
                            .all(|r| r.modulation == Modulation::DISABLED)
                    );
                    assert_eq!(ui.get_server_version(), "2.4.1.0");
                    assert_eq!(ui.get_coalition(), 2);
                    assert_eq!(ui.get_policy().row_count(), 15);
                    assert_eq!(ui.get_policy().row_data(7).unwrap().state, 1);
                    for page in 0..=6 {
                        ui.invoke_navigate(page);
                        assert_eq!(ui.get_page(), page);
                    }
                    ui.invoke_navigate(0);
                    ui.set_frequency("251.125".into());
                    ui.invoke_edit_radio(0);
                    *step = 1;
                }
                1 if !ui.get_editing() => {
                    assert_eq!(
                        ui.window().with_winit_window(|window| window.has_focus()),
                        Some(true),
                        "private test window must own focus"
                    );
                    assert_eq!(state.borrow().radios[1].frequency_hz, 251_125_000.0);
                    peer = Some(generated_peer(peer_address));
                    *step = 12;
                }
                12 if peer
                    .as_ref()
                    .is_some_and(|peer| peer.0.as_ref().unwrap().is_finished()) =>
                {
                    peer.as_mut().unwrap().0.take().unwrap().join().unwrap();
                    peer = None;
                    assert!(
                        ui.get_received().parse::<u64>().unwrap() > 0,
                        "generated stock-server audio must reach native playout"
                    );
                    assert!(saw_rx, "received audio must appear in the UI");
                    assert!(saw_radio_rx, "chosen receive radio must show RX");
                    assert_eq!(state.borrow().last_received[2], 0);
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    assert!(
                        state.borrow().ptt.intent(1, Instant::now()).radio.is_some(),
                        "fresh pointer must own PTT after calibration"
                    );
                    *step = 2;
                }
                2 if ui.get_phase() == 3 && ui.get_sent().parse::<u64>().unwrap() > 0 => {
                    // The null PCM is unpaced; require a sent frame, not a real-time
                    // frame rate. Freeze only the UI thread: the native/session thread must
                    // release without receiving a GUI timer, key-up or quit.
                    std::thread::sleep(Duration::from_millis(400));
                    let snapshot = state
                        .borrow()
                        .handle
                        .as_ref()
                        .unwrap()
                        .view
                        .borrow()
                        .clone();
                    assert_eq!(snapshot.status.phase, Phase::Receiving);
                    sent_at_stall = snapshot.status.sent_frames;
                    // Simulate queued input after the stall; it cannot restart TX.
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                    *step = 3;
                }
                3 if at.elapsed() >= Duration::from_millis(400) => {
                    assert_eq!(ui.get_phase(), 2);
                    assert_eq!(ui.get_sent().parse::<u64>().unwrap(), sent_at_stall);
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    *step = 4;
                }
                4 if ui.get_phase() == 3 => {
                    ui.invoke_pointer_input(2);
                    at = Instant::now();
                    *step = 5;
                }
                5 if at.elapsed() >= Duration::from_millis(100) => {
                    assert_eq!(ui.get_phase(), 2);
                    ui.invoke_select_radio(2);
                    ui.set_frequency("253.125".into());
                    ui.set_modulation(1);
                    ui.invoke_edit_radio(0);
                    *step = 6;
                }
                6 if !ui.get_editing() => {
                    assert_eq!(state.borrow().radios[2].modulation, Modulation::FM);
                    ui.set_guard("243".into());
                    ui.invoke_edit_radio(1);
                    *step = 7;
                }
                7 if !ui.get_editing() => {
                    assert_eq!(state.borrow().radios[2].guard_hz, 243e6);
                    ui.set_key("7".into());
                    ui.invoke_edit_radio(2);
                    *step = 8;
                }
                8 if !ui.get_editing() => {
                    assert_eq!(state.borrow().radios[2].encryption_key, Some(7));
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                    *step = 9;
                }
                // Poll for the hold-cap release instead of a fixed
                // 5.3 s sleep: under load, TX entry (and thus the 5 s
                // cap) can land well past a fixed window. The outer
                // 25 s guard still bounds the whole step.
                9 if saw_long_tx && ui.get_phase() == 2 => {
                    ui.invoke_edit_radio(3);
                    *step = 10;
                }
                10 if !ui.get_editing() => {
                    assert_eq!(state.borrow().radios[2].modulation, Modulation::DISABLED);
                    ui.invoke_disconnect_requested();
                    *step = 11;
                }
                11 if !ui.get_busy() => {
                    assert!(!ui.get_ready());
                    assert!(state.borrow().handle.is_none());
                    ui.set_server_name("Local training".into());
                    ui.invoke_profile_action(0);
                    *step = 13;
                }
                13 if !ui.get_storage_busy() => {
                    assert_eq!(ui.get_storage_status(), 0);
                    ui.set_server("127.0.0.1:1".into());
                    ui.set_callsign("changed".into());
                    ui.set_password("must clear on load".into());
                    ui.set_server_index(0);
                    ui.invoke_profile_action(1);
                    assert_eq!(ui.get_server(), format!("localhost:{relay_port}"));
                    assert_eq!(ui.get_callsign(), "Synthetic desktop");
                    assert!(ui.get_password().is_empty());
                    // Prepare an entire preset offline, without opening audio.
                    ui.set_frequency("30.5".into());
                    ui.set_modulation(1);
                    ui.invoke_edit_radio(0);
                    ui.set_radio_name("Ground net".into());
                    ui.invoke_edit_radio(4);
                    ui.set_guard("243".into());
                    ui.invoke_edit_radio(1);
                    ui.set_key("7".into());
                    ui.invoke_edit_radio(2);
                    ui.invoke_edit_monitor(35, true);
                    ui.invoke_edit_pan(100);
                    ui.set_preset_name("TOC training".into());
                    ui.invoke_profile_action(3);
                    *step = 14;
                }
                14 if !ui.get_storage_busy() => {
                    assert_eq!(ui.get_storage_status(), 0);
                    ui.invoke_edit_radio(3);
                    ui.invoke_edit_monitor(100, false);
                    ui.invoke_profile_action(6);
                    *step = 15;
                }
                15 if !ui.get_storage_busy() => {
                    assert_eq!(ui.get_storage_status(), 0);
                    ui.set_preset_index(0);
                    ui.invoke_profile_action(4);
                    assert_eq!(state.borrow().radios[2].frequency_hz, 30.5e6);
                    assert_eq!(state.borrow().radios[2].name, "Ground net");
                    assert_eq!(state.borrow().radios[2].guard_hz, 243e6);
                    assert_eq!(state.borrow().radios[2].encryption_key, Some(7));
                    assert!(!ui.get_busy());
                    assert_eq!(ui.get_volume(), 35.);
                    assert!(ui.get_muted());
                    assert_eq!(
                        state.borrow().monitor[2],
                        RadioLevel::new(35, true).unwrap().with_pan(100)
                    );
                    ui.set_password("fixture-blue".into());
                    ui.invoke_connect_requested();
                    *step = 16;
                }
                16 if ui.get_ready() => {
                    assert_eq!(
                        state.borrow().radios[2].frequency_hz,
                        30.5e6,
                        "offline preset lost during handshake"
                    );
                    assert_eq!(ui.get_volume(), 35.);
                    assert!(ui.get_muted());
                    ui.invoke_edit_monitor(80, false);
                    ui.set_frequency("31.5".into());
                    ui.invoke_edit_radio(0);
                    *step = 17;
                }
                17 if !ui.get_editing() && ui.get_ready() => {
                    ui.invoke_pointer_input(1);
                    at = Instant::now();
                    *step = 171;
                }
                171 if ui.get_armed() && !ui.get_editing() => {
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                    *step = 18;
                }
                171 if at.elapsed() >= Duration::from_millis(200) => {
                    // A scheduling gap can legitimately discard calibration
                    // during the quiet-input interval. Send a fresh release
                    // after that interval; never retry or resume a held press.
                    ui.invoke_pointer_input(1);
                    at = Instant::now();
                }
                18 if at.elapsed() >= Duration::from_millis(200) && ui.get_phase() != 3 => {
                    // Same dropped-calibration-press race as steps
                    // 25/27/30: release and press cleanly, spaced out.
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                }
                18 if ui.get_phase() == 3 => {
                    ui.invoke_profile_action(4);
                    assert!(state.borrow().ptt.intent(2, Instant::now()).radio.is_none());
                    *step = 19;
                }
                19 if !ui.get_editing() && ui.get_phase() == 2 => {
                    assert_eq!(state.borrow().radios[2].frequency_hz, 30.5e6);
                    assert_eq!(ui.get_volume(), 35.);
                    assert!(ui.get_muted());
                    ui.invoke_disconnect_requested();
                    *step = 20;
                }
                20 if !ui.get_busy() => {
                    ui.invoke_rebind(12);
                    assert_eq!(ui.get_ptt_key(), 12);
                    ui.invoke_profile_action(7);
                    *step = 21;
                }
                21 if !ui.get_storage_busy() => {
                    assert_eq!(ui.get_storage_status(), 0);
                    ui.invoke_rebind(0);
                    ui.invoke_profile_action(6);
                    *step = 22;
                }
                22 if !ui.get_storage_busy() => {
                    assert_eq!(ui.get_ptt_key(), 12);
                    ui.invoke_refresh_devices();
                    assert!(ui.get_device_busy());
                    *step = 23;
                }
                23 if !ui.get_device_busy() => {
                    assert_eq!(ui.get_input_index(), 0);
                    assert_eq!(ui.get_output_index(), 0);
                    ui.set_password("fixture-blue".into());
                    ui.invoke_connect_requested();
                    *step = 24;
                }
                24 if ui.get_ready() => {
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                    *step = 25;
                }
                25 if ui.get_phase() == 3 => {
                    ui.invoke_navigate(3);
                    assert!(state.borrow().ptt.intent(2, Instant::now()).radio.is_none());
                    *step = 26;
                }
                25 if at.elapsed() >= Duration::from_millis(200) => {
                    // A scheduling gap can discard the press during
                    // calibration (same race as step 171); re-press
                    // cleanly instead of burning the overall budget.
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                }
                26 if ui.get_phase() == 2 => {
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                    *step = 27;
                }
                27 if at.elapsed() >= Duration::from_millis(200) && ui.get_phase() != 3 => {
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                }
                27 if ui.get_phase() == 3 => {
                    ui.invoke_rebind(0);
                    assert!(state.borrow().ptt.intent(2, Instant::now()).radio.is_none());
                    ui.invoke_disconnect_requested();
                    *step = 28;
                }
                28 if !ui.get_busy() => {
                    ui.set_password("fixture-blue".into());
                    ui.invoke_connect_requested();
                    *step = 29;
                }
                29 if ui.get_ready() => {
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                    *step = 30;
                }
                30 if at.elapsed() >= Duration::from_millis(200) && ui.get_phase() != 3 => {
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    at = Instant::now();
                }
                30 if ui.get_phase() == 3 => {
                    relay.drop_connection();
                    *step = 31;
                }
                31 if ui.get_phase() == 1 && ui.get_retry_attempt() == 1 => {
                    assert!(!ui.get_ready());
                    assert!(state.borrow().ptt.intent(2, Instant::now()).radio.is_none());
                    *step = 32;
                }
                32 if ui.get_ready() => {
                    assert_eq!(
                        state
                            .borrow()
                            .handle
                            .as_ref()
                            .unwrap()
                            .view
                            .borrow()
                            .monitor[2],
                        RadioLevel::new(35, true).unwrap().with_pan(100),
                        "stale GUI watch overwrote restored preset levels"
                    );
                    assert_eq!(state.borrow().radios[2].frequency_hz, 30.5e6);
                    assert_eq!(ui.get_volume(), 35.);
                    assert!(ui.get_muted());
                    at = Instant::now();
                    *step = 33;
                }
                33 if at.elapsed() >= Duration::from_millis(250) => {
                    assert_eq!(ui.get_sent(), "0", "recovery resumed a held transmission");
                    assert_eq!(ui.get_phase(), 2);
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                    *step = 34;
                }
                34 if ui.get_phase() != 3 && at.elapsed() >= Duration::from_millis(200) => {
                    // The step-33 press may have landed in the post-stall
                    // quiet window, where presses are discarded by design;
                    // re-issue release+press until TX actually enters
                    // instead of waiting on a single shot forever. Retries
                    // are spaced past the 150 ms freshness window: events
                    // during quiet refresh it, so tighter retries would
                    // keep quiet (and press suppression) alive forever.
                    at = Instant::now();
                    ui.invoke_pointer_input(1);
                    ui.invoke_pointer_input(0);
                }
                34 if ui.get_phase() == 3 => {
                    ui.invoke_edit_pan(-100);
                    assert_eq!(ui.get_pan(), -100.0);
                    assert!(state.borrow().ptt.intent(2, Instant::now()).radio.is_none());
                    ui.invoke_focus_talk();
                    assert!(ui.get_talk_focused());
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::KeyReleased {
                            text: " ".into(),
                        });
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                            text: " ".into(),
                        });
                    at = Instant::now();
                    *step = 35;
                }
                35 if ui.get_phase() == 3 => {
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                            text: slint::platform::Key::Tab.into(),
                        });
                    assert!(!ui.get_talk_focused());
                    assert!(state.borrow().ptt.intent(2, Instant::now()).radio.is_none());
                    ui.invoke_disconnect_requested();
                    *step = 36;
                }
                35 if at.elapsed() >= Duration::from_millis(200) => {
                    // TX may have ended (hold cap or post-stall quiet
                    // window) between steps 34 and 35 under load;
                    // retake the focused Space transmission like
                    // step 34's retry instead of waiting on a single
                    // shot forever. Spaced past the 150 ms freshness
                    // window for the same reason.
                    at = Instant::now();
                    ui.invoke_focus_talk();
                    // Release first, like step 34: a bare press after
                    // the step-34 press reads as a key repeat and is
                    // ignored, which would never retake TX.
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::KeyReleased {
                            text: " ".into(),
                        });
                    ui.window()
                        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                            text: " ".into(),
                        });
                }
                36 if !ui.get_busy() => {
                    ui.invoke_navigate(6);
                    ui.invoke_diagnostic_action(1);
                    assert!(ui.get_diagnostic_active());
                    ui.invoke_connect_requested();
                    assert!(!ui.get_busy(), "diagnostics must exclude a session");
                    *step = 37;
                }
                37 if ui.get_diagnostic_state() == 1 => {
                    ui.invoke_diagnostic_action(0);
                    *step = 38;
                }
                38 if !ui.get_diagnostic_active() => {
                    assert_eq!(ui.get_diagnostic_state(), 3);
                    // DCS phase: reconnect with the DCS link on.
                    ui.set_password("fixture-blue".into());
                    ui.set_dcs_enabled(true);
                    ui.invoke_connect_requested();
                    *step = 39;
                }
                39 if ui.get_ready() => {
                    // Fake Lua cockpit report: radio 1 at 253 MHz.
                    lua.send_to(
                        br#"{"radios":[{"freq":1,"modulation":2},{"freq":253000000,"modulation":0,"name":"Lua Net"}],"selected":1,"unitId":100000001}"#,
                        ("127.0.0.1", srs_dcs::DCS_INCOMING_PORT),
                    )
                    .unwrap();
                    *step = 40;
                }
                40 if ui.get_dcs_linked()
                    && state.borrow().radios[1].frequency_hz == 253_000_000.0 =>
                {
                    assert_eq!(state.borrow().radios[1].name, "Lua Net");
                    // External 9040 frequency-set command.
                    lua.send_to(
                        br#"{"RadioId":1,"Command":12,"Frequency":254.0}"#,
                        ("127.0.0.1", srs_dcs::DCS_COMMAND_PORT),
                    )
                    .unwrap();
                    *step = 41;
                }
                41 => {
                    if state.borrow().radios[1].frequency_hz == 254_000_000.0 {
                        // Drain combined-state datagrams on 7080
                        // until the retuned frequency shows up.
                        let mut buf = [0u8; 65536];
                        let mut saw = false;
                        loop {
                            match combined.recv_from(&mut buf) {
                                Ok((count, _)) => {
                                    let text = String::from_utf8_lossy(&buf[..count]);
                                    if text.contains("254000000") {
                                        saw = true;
                                        break;
                                    }
                                }
                                Err(error)
                                    if error.kind() == std::io::ErrorKind::WouldBlock =>
                                {
                                    break;
                                }
                                Err(error) => panic!("combined receive failed: {error}"),
                            }
                        }
                        if saw {
                            *step = 42;
                        }
                    }
                }
                42 => {
                    // Auto-connect mismatch: suggest the same relay
                    // by IP (connected via localhost) -> prompt.
                    lua.send_to(
                        format!("127.0.0.1:{relay_port}").as_bytes(),
                        ("127.0.0.1", srs_dcs::DCS_AUTO_CONNECT_PORT),
                    )
                    .unwrap();
                    *step = 43;
                }
                43 if ui.get_autoconnect_prompt_visible() => {
                    assert!(
                        ui.get_autoconnect_prompt_text().contains("127.0.0.1"),
                        "mismatch prompt names the suggested server"
                    );
                    ui.set_password("fixture-blue".into());
                    ui.invoke_autoconnect_accept();
                    *step = 44;
                }
                44 if ui.get_ready()
                    && ui.get_server() == format!("127.0.0.1:{relay_port}").as_str() =>
                {
                    // Switched and reconnected to the suggested address.
                    ui.invoke_disconnect_requested();
                    *step = 45;
                }
                45 if !ui.get_busy() => {
                    *done.borrow_mut() = true;
                    slint::quit_event_loop().unwrap();
                }
                _ => (),
            }
        });
        ui.run().unwrap();
        driver.stop();
        heartbeat.stop();
        app.borrow_mut().diagnostic.take();
        app.borrow_mut().background.take();
        app.borrow_mut().handle.take();
        app.borrow_mut().storage.take();
        app.borrow_mut().discovery.take();
        let saved = std::fs::read_to_string(profile_dir.path().join("profiles.json")).unwrap();
        assert!(
            saved.contains("Ground net")
                && !saved.contains("fixture-blue")
                && !saved.contains("password")
        );
        assert!(
            *complete.borrow(),
            "window closed before validation completed"
        );
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;
    #[test]
    fn saved_devices_follow_identity_and_missing_devices_never_fall_back() {
        let devices = vec![
            DeviceInfo {
                id: "second".into(),
                name: "Same display name".into(),
            },
            DeviceInfo {
                id: "first".into(),
                name: "Same display name".into(),
            },
        ];
        assert_eq!(device_index(&devices, "first"), Some(2));
        assert_eq!(device_id(&devices, 2).unwrap(), "first");
        assert_eq!(device_index(&devices, "unplugged"), None);
        assert_eq!(device_id(&devices, 3), Err(Problem::Device));
        assert_eq!(device_id(&devices, -1), Err(Problem::Device));
        assert_eq!(device_id(&devices, 0).unwrap(), "default");
    }
}

#[cfg(test)]
mod pure_tests {
    use super::{
        App, DEFAULT_MONITOR, RADIO_COUNT, RadioRow, assign_binding, binding_model, binding_text,
        channel_picker_index, channel_signature, locale_language, resolved_language, rows,
    };
    use crate::profiles::{BINDING_COUNT, BindingKey, KeyBinding};
    use slint::Model;
    use srs_client::{Radio, disabled_radios};
    use srs_protocol::voice::Modulation;

    fn chord(key: BindingKey) -> KeyBinding {
        KeyBinding {
            key,
            ctrl: true,
            shift: false,
            alt: false,
        }
    }
    #[test]
    fn language_choice_and_locale_resolution() {
        // Explicit choices win over any system locale.
        assert_eq!(resolved_language(1, "de_DE.UTF-8"), "en");
        assert_eq!(resolved_language(2, "en_US.UTF-8"), "de");
        assert_eq!(resolved_language(1, ""), "en");
        assert_eq!(resolved_language(2, ""), "de");
        // System default follows the locale primary subtag.
        assert_eq!(resolved_language(0, "de_DE.UTF-8"), "de");
        assert_eq!(resolved_language(0, "de"), "de");
        assert_eq!(resolved_language(0, "DE-at"), "de");
        assert_eq!(resolved_language(0, "de_DE:de;q=0.9"), "de");
        assert_eq!(resolved_language(0, "english"), "en");
        assert_eq!(resolved_language(0, "fr_FR.UTF-8"), "en");
        assert_eq!(resolved_language(0, ""), "en");
        // Out-of-range stored choices fall back to system resolution.
        assert_eq!(resolved_language(9, "de_DE.UTF-8"), "de");
        assert_eq!(locale_language("C"), "en");
    }

    #[test]
    fn channel_picker_helpers_match_and_sign() {
        let channels = vec![
            srs_client::ServerPresetChannel {
                name: "Guard".into(),
                frequency_mhz: 251.0,
            },
            srs_client::ServerPresetChannel {
                name: "Tower".into(),
                frequency_mhz: 253.125,
            },
        ];
        assert_eq!(
            channel_picker_index(&channels, Modulation::AM, 253_125_000.0),
            1
        );
        assert_eq!(
            channel_picker_index(&channels, Modulation::AM, 251_000_000.4),
            0,
            "sub-Hz match still resolves"
        );
        assert_eq!(
            channel_picker_index(&channels, Modulation::AM, 999_000_000.0),
            -1
        );
        assert_eq!(channel_picker_index(&[], Modulation::AM, 251e6), -1);
        // MIDS entries match through the Link-16 channel mapping.
        let mids = vec![srs_client::ServerPresetChannel {
            name: String::new(),
            frequency_mhz: 42.0,
        }];
        let hz = srs_core::mids_channel_frequency_hz(42);
        assert_eq!(channel_picker_index(&mids, Modulation::MIDS, hz), 0);
        // Signatures key by slot and list content (sync-guard contract).
        assert_ne!(
            channel_signature(1, &channels),
            channel_signature(2, &channels)
        );
        let mut changed = channels.clone();
        changed[0].frequency_mhz = 251.5;
        assert_ne!(
            channel_signature(1, &channels),
            channel_signature(1, &changed)
        );
        assert_eq!(
            channel_signature(1, &channels),
            channel_signature(1, &channels),
            "identical lists keep the guard stable across ticks"
        );
    }

    #[test]
    fn rows_carry_has_channels_per_slot() {
        let mut radios = disabled_radios();
        radios[1] = Radio::tuned(251e6, Modulation::AM);
        radios[2] = Radio::tuned(253e6, Modulation::FM);
        let mut has = [false; RADIO_COUNT];
        has[2] = true;
        let model = rows(
            &radios,
            &DEFAULT_MONITOR,
            &[false; RADIO_COUNT],
            &Default::default(),
            &Default::default(),
            &has,
            -1,
        );
        let first: RadioRow = model.row_data(0).unwrap();
        let second: RadioRow = model.row_data(1).unwrap();
        assert!(!first.has_channels, "slot 1 has no channels");
        assert!(second.has_channels, "slot 2 has channels");
    }

    #[test]
    fn assigning_a_chord_clears_it_from_other_actions() {
        let mut bindings = crate::profiles::default_bindings();
        let next = bindings[0].unwrap();
        assign_binding(&mut bindings, 12, next);
        assert_eq!(bindings[12], Some(next));
        assert_eq!(bindings[0], None, "duplicate chord cleared");
        // Out-of-range assignment is a no-op, never a panic.
        assign_binding(&mut bindings, BINDING_COUNT + 1, next);
        assert_eq!(bindings[12], Some(next));
    }
    #[test]
    fn binding_rows_and_text_reflect_capture_state() {
        let mut bindings = crate::profiles::default_bindings();
        bindings[1] = None;
        let model = binding_model(&bindings, Some(0));
        assert_eq!(model.row_count(), BINDING_COUNT);
        let first = model.row_data(0).unwrap();
        assert_eq!(first.slot, 0);
        assert!(first.capturing);
        assert_eq!(first.value.as_str(), "Ctrl+PageDown");
        let second = model.row_data(1).unwrap();
        assert_eq!(second.value.as_str(), "", "unbound rows carry no chord");
        assert!(!second.capturing);
        assert_eq!(
            binding_text(KeyBinding {
                key: BindingKey::Char(b'e'),
                ctrl: true,
                shift: true,
                alt: true,
            }),
            "Ctrl+Alt+Shift+E"
        );
        assert_eq!(
            binding_text(KeyBinding {
                key: BindingKey::Function(8),
                ctrl: false,
                shift: false,
                alt: true,
            }),
            "Alt+F8"
        );
        assert_eq!(binding_text(chord(BindingKey::ArrowUp)), "Ctrl+ArrowUp");
    }

    #[test]
    fn instructor_clone_matches_upstream_transform() {
        use srs_protocol::voice::Modulation;
        let source = srs_client::Radio {
            frequency_hz: 251e6,
            guard_hz: 243e6,
            modulation: Modulation::AM,
            encryption_key: Some(7),
            retransmit: true,
            simul: true,
            rx_only: true,
            intercom_unit_id: 0,
            name: "VHF".into(),
            model: "arc210".into(),
        };
        let clone = super::instructor_clone(&source, 100_000_042);
        assert_eq!(clone.modulation, Modulation::INTERCOM);
        assert_eq!(clone.frequency_hz, 10000.0);
        assert_eq!(clone.guard_hz, 1.0);
        assert_eq!(clone.encryption_key, None);
        assert!(!clone.retransmit && !clone.simul && !clone.rx_only);
        assert_eq!(clone.intercom_unit_id, 100_000_042);
        assert_eq!(clone.name, "INTERCOM");
        assert_eq!(clone.model, "INTERCOM");
        assert_eq!(source.frequency_hz, 251e6, "source untouched");
    }

    #[test]
    fn frequency_and_key_steps_clamp_to_documented_bands() {
        assert_eq!(App::stepped_frequency(251e6, 1e6), Some(252e6));
        assert_eq!(App::stepped_frequency(251e6, -100e3), Some(250.9e6));
        assert_eq!(App::stepped_frequency(10_001.0, -1.0), None);
        assert_eq!(App::stepped_frequency(3e9, 1e6), None);
        assert_eq!(App::stepped_frequency(f64::NAN, 1e6), None);
        assert_eq!(App::stepped_enc_key(1, 1), Some(2));
        assert_eq!(App::stepped_enc_key(252, 1), None);
        assert_eq!(App::stepped_enc_key(1, -1), None);
        assert_eq!(App::stepped_enc_key(7, -1), Some(6));
    }
}
