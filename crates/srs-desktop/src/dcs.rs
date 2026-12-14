#![forbid(unsafe_code)]
//! Loopback UDP listener for DCS World Lua Export radio state
//! (phase 1: cockpit→this-client radio/selection sync only; see
//! docs/DCS_INTEGRATION.md). Binds loopback only, drops non-loopback
//! sources, oversized/malformed datagrams and stale duplicates, and
//! forwards changes as ordinary session edits through the same
//! validated path as GUI edits. Edit ids live above 2^63 so they can
//! never collide with GUI edit ids (which count up from 0).

use crate::session::Edit;
use srs_client::{Radio, commands::RadioEdit};
use srs_dcs::CockpitState;
use srs_protocol::voice::Modulation;
use std::time::{Duration, Instant};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
};

/// Listener cadence knobs, parameterized for tests.
#[derive(Clone, Copy)]
pub struct Timing {
    /// Wakeup period when idle (freshness checks, coalesced sends).
    pub tick: Duration,
    /// Minimum spacing between applied cockpit edits (coalescing).
    pub min_interval: Duration,
    /// Silence after which the link is reported down.
    pub fresh_after: Duration,
}
impl Timing {
    pub const PRODUCTION: Self = Self {
        tick: Duration::from_millis(250),
        min_interval: Duration::from_millis(250),
        fresh_after: Duration::from_secs(3),
    };
}

const FIRST_DCS_EDIT_ID: u64 = 1 << 63;
const MAX_DATAGRAM_BYTES: usize = srs_dcs::MAX_DATAGRAM_BYTES + 1024;

fn quantized(radio: &Radio) -> (i64, i64, u8, Option<u8>, bool, u32, String, String) {
    (
        radio.frequency_hz.round() as i64,
        radio.guard_hz.round() as i64,
        radio.modulation.0,
        radio.encryption_key,
        radio.retransmit,
        radio.intercom_unit_id,
        radio.name.clone(),
        radio.model.clone(),
    )
}
fn same_radios(a: &[Radio; srs_client::RADIO_COUNT], b: &[Radio; srs_client::RADIO_COUNT]) -> bool {
    a.iter()
        .zip(b.iter())
        .all(|(x, y)| quantized(x) == quantized(y))
}

/// Run the listener until `stop` fires or the edit channel closes.
/// `edits` is the session edit channel (non-blocking sends; a full
/// channel coalesces into the next tick rather than stalling intake).
/// Output channels of the listener (session edits plus the cockpit
/// state watches consumed by the session drive loop).
pub struct ListenerSinks {
    pub edits: mpsc::Sender<Edit>,
    pub linked: watch::Sender<bool>,
    pub selected: watch::Sender<Option<usize>>,
    pub unit_id: watch::Sender<Option<u32>>,
    pub ptt: watch::Sender<bool>,
    pub position: watch::Sender<Option<[f64; 3]>>,
    pub hot_mic: watch::Sender<bool>,
    pub ambient: watch::Sender<Option<srs_client::AmbientState>>,
    pub simultaneous: watch::Sender<bool>,
    pub transponder: watch::Sender<Option<srs_client::TransponderState>>,
    pub control: watch::Sender<i32>,
    pub control_forces: watch::Receiver<ControlForces>,
    pub expansion_allowed: watch::Receiver<bool>,
}

pub async fn listener(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    sinks: ListenerSinks,
    timing: Timing,
) {
    let ListenerSinks {
        edits,
        linked,
        selected,
        unit_id,
        ptt,
        position,
        hot_mic,
        ambient,
        simultaneous,
        transponder,
        control,
        control_forces,
        expansion_allowed,
    } = sinks;
    let mut buffer = vec![0u8; MAX_DATAGRAM_BYTES];
    let mut last_sent: Option<[Radio; srs_client::RADIO_COUNT]> = None;
    let mut pending: Option<CockpitState> = None;
    let mut last_edit_at: Option<Instant> = None;
    let mut last_valid: Option<Instant> = None;
    let mut next_id = FIRST_DCS_EDIT_ID;
    loop {
        let recv = socket.recv_from(&mut buffer);
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            result = tokio::time::timeout(timing.tick, recv) => {
                match result {
                    Ok(Ok((count, peer))) => {
                        if peer.ip().is_loopback()
                            && let Some(mut state) =
                                srs_dcs::parse_player_radio_info(&buffer[..count])
                        {
                                // Expansion radios are dropped
                                // entirely while expansion is not
                                // allowed (upstream sync gate).
                                if !*expansion_allowed.borrow() {
                                    for slot in 0..srs_client::RADIO_COUNT {
                                        if state.expansion[slot] {
                                            state.radios[slot] = Radio::default();
                                        }
                                    }
                                }
                                last_valid = Some(Instant::now());
                                if !*linked.borrow() {
                                    linked.send_replace(true);
                                }
                                if state.selected.is_some() {
                                    selected.send_replace(state.selected);
                                }
                                if state.unit_id.is_some() {
                                    unit_id.send_replace(state.unit_id);
                                }
                                let forces = *control_forces.borrow();
                                let effective_ptt = state.ptt && forces.2;
                                if *ptt.borrow() != effective_ptt {
                                    ptt.send_replace(effective_ptt);
                                }
                                if *hot_mic.borrow() != state.intercom_hot_mic {
                                    hot_mic.send_replace(state.intercom_hot_mic);
                                }
                                let reported = state.ambient.clone().map(|a| srs_client::AmbientState {
                                    vol: a.vol,
                                    ab_type: a.ab_type,
                                });
                                if *ambient.borrow() != reported {
                                    ambient.send_replace(reported);
                                }
                                if *simultaneous.borrow() != state.simultaneous_transmission {
                                    simultaneous.send_replace(state.simultaneous_transmission);
                                }
                                if *transponder.borrow() != state.iff {
                                    transponder.send_replace(state.iff);
                                }
                                let effective_control = if forces.0 { 0 } else { state.control };
                                if *control.borrow() != effective_control {
                                    control.send_replace(effective_control);
                                }
                                if *position.borrow() != state.position {
                                    position.send_replace(state.position);
                                }
                                let unchanged = last_sent
                                    .as_ref()
                                    .is_none_or(|sent| same_radios(sent, &state.radios));
                                if last_sent.is_none() || !unchanged {
                                    pending = Some(state);
                                }
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(_) => {
                        if *linked.borrow()
                            && last_valid.is_some_and(|at| at.elapsed() > timing.fresh_after)
                        {
                            linked.send_replace(false);
                            // A silent cockpit cannot hold PTT open.
                            if *ptt.borrow() {
                                ptt.send_replace(false);
                            }
                            if *hot_mic.borrow() {
                                hot_mic.send_replace(false);
                            }
                            if ambient.borrow().is_some() {
                                ambient.send_replace(None);
                            }
                            if *simultaneous.borrow() {
                                simultaneous.send_replace(false);
                            }
                            if transponder.borrow().is_some() {
                                transponder.send_replace(None);
                            }
                        }
                    }
                }
            }
        }
        // Coalesced send: at most one edit per min_interval, and only
        // when the channel accepts it without blocking intake.
        let due = last_edit_at.is_none_or(|at| at.elapsed() >= timing.min_interval);
        if due && pending.is_some() {
            let state = pending.take().expect("checked above");
            let edit = Edit {
                id: next_id,
                at: Instant::now(),
                change: RadioEdit::Replace(Box::new(state.radios.clone())),
                monitor: None,
            };
            match edits.try_send(edit) {
                Ok(()) => {
                    next_id = next_id.wrapping_add(1);
                    last_sent = Some(state.radios);
                    last_edit_at = Some(Instant::now());
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    pending = Some(state);
                }
            }
        }
    }
}

/// LOS exchange loop: request terrain line-of-sight for every roster
/// peer with a valid position (chunked, upstream cadence shape),
/// collect Lua results on the listen socket, and publish the merged
/// snapshot for routing. Only runs while the DCS opt-in session is
/// connected; the caller aborts it with the attempt. Requests are
/// sent only when the server enables LOS and our own cockpit
/// position is known; results are accepted loopback-only.
/// LOS exchange sockets plus the Lua request destination port.
pub struct LosEndpoints {
    pub listen: UdpSocket,
    pub send: UdpSocket,
    pub request_port: u16,
}

pub async fn los_task(
    endpoints: LosEndpoints,
    mut stop: watch::Receiver<bool>,
    details: watch::Receiver<srs_toc::observation::SessionDetails>,
    own: watch::Receiver<Option<[f64; 3]>>,
    los_tx: watch::Sender<srs_toc::LosState>,
    tick: Duration,
) {
    let LosEndpoints {
        listen,
        send,
        request_port,
    } = endpoints;
    let mut cache: std::collections::HashMap<String, f32> = std::collections::HashMap::new();
    let mut last_published: Option<srs_toc::LosState> = None;
    let mut buffer = vec![0u8; srs_dcs::MAX_DATAGRAM_BYTES + 1024];
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            result = tokio::time::timeout(tick, listen.recv_from(&mut buffer)) => {
                if let Ok(Ok((count, peer))) = result
                    && peer.ip().is_loopback()
                {
                    for (id, loss) in srs_dcs::parse_los_results(&buffer[..count]) {
                        if cache.len() >= 512 && !cache.contains_key(&id) {
                            cache.clear();
                        }
                        cache.insert(id, loss);
                    }
                }
            }
        }
        // Clone the snapshot into owned data so no watch Ref is held
        // across the sends below (keeps the task Send).
        let details = details.borrow().clone();
        let own_position = *own.borrow();
        let los_enabled = srs_toc::observation::POLICY_KEYS
            .iter()
            .position(|key| *key == "LOS_ENABLED")
            .and_then(|index| details.policy.get(index).copied())
            .flatten()
            == Some(true);
        if los_enabled && own_position.is_some() {
            let peers: Vec<srs_dcs::LosPeer> = details
                .peer_positions
                .iter()
                .filter_map(|peer| {
                    peer.position.map(|position| srs_dcs::LosPeer {
                        id: peer.id.clone(),
                        position,
                    })
                })
                .collect();
            for payload in srs_dcs::serialize_los_requests(&peers) {
                let _ = send
                    .send_to(payload.as_bytes(), ("127.0.0.1", request_port))
                    .await;
            }
        }
        let state = srs_toc::LosState {
            own: own_position,
            speakers: details
                .peer_positions
                .iter()
                .filter_map(|peer| {
                    srs_protocol::voice::ClientId::from_bytes(peer.id.as_bytes())
                        .ok()
                        .map(|id| {
                            (
                                id,
                                peer.position,
                                cache.get(&peer.id).copied().unwrap_or(0.0),
                            )
                        })
                })
                .collect(),
        };
        if last_published.as_ref() != Some(&state) {
            los_tx.send_replace(state.clone());
            last_published = Some(state);
        }
    }
}

/// Command-listener edit ids occupy their own range below the
/// cockpit-sync listener's (2^63) and above GUI edit ids.
const COMMAND_EDIT_BASE: u64 = 1 << 62;

/// Translation of one external command into a session action.
pub(crate) enum CommandAction {
    Edit {
        change: srs_client::commands::RadioEdit,
        monitor: Option<srs_client::receive::Monitor>,
    },
    Select(usize),
    /// Set the global simultaneous-transmission toggle.
    Simultaneous(bool),
    /// Replace the transponder state (validated upstream-style
    /// mutation of the OVERLAY-controlled state only).
    Transponder(srs_client::TransponderState),
    /// Retarget the session unit id to an intercom seat channel
    /// (upstream `RadioHelper.SetIntercom`, already gated on a
    /// current DCS link).
    IntercomChannel(u32),
}

/// Upstream `TransponderHelper` octal sanitation for Mode 2/3
/// codes: negative means off, each decimal digit clamps to 7.
fn sanitize_octal(code: i64) -> i16 {
    if code < 0 {
        return -1;
    }
    let mut value = 0i16;
    let mut divisor = 1i64;
    let mut rest = code;
    while rest > 0 {
        let digit = (rest % 10).min(7);
        value += (digit * divisor) as i16;
        divisor *= 10;
        rest /= 10;
    }
    value
}

/// Upstream Mode 1 sanitation: first digit 0..=7, second 0..=3.
fn sanitize_mode1(code: i64) -> i16 {
    if code < 0 {
        -1
    } else {
        (((code / 10).clamp(0, 7)) * 10 + (code % 10).clamp(0, 3)) as i16
    }
}

/// Effective frequency of a server preset channel on a radio:
/// MHz × 1e6 normally; MIDS entries carry the raw Link-16 channel
/// number (1..=126 upstream) mapped through the Link-16 plan.
pub(crate) fn channel_frequency_hz(
    channel: &srs_client::ServerPresetChannel,
    modulation: Modulation,
) -> Option<f64> {
    if modulation == Modulation::MIDS {
        let mids_channel = channel.frequency_mhz as i32;
        (1..127)
            .contains(&mids_channel)
            .then(|| srs_core::mids_channel_frequency_hz(mids_channel))
    } else {
        Some(channel.frequency_mhz * 1e6)
    }
}

/// One channel step over a radio's resolved preset list (upstream
/// `RadioChannelUp`/`Down` core): wrap at both ends; an unknown
/// current channel (no frequency match) goes to the first preset
/// stepping up or the last stepping down. Callers resolve the list
/// (server presets for 9040; merged client+server for UI surfaces)
/// and apply their own gates (9040: HOTAS control; keyboard:
/// linked HOTAS).
/// Effective preset channels for a radio name under a source
/// selection (upstream `ServerPresetConfiguration` ordinals:
/// 0 = server only if set, 1 = client only, 2/default = both
/// client-first).
/// Live client preset channels plus the source-selection
/// ordinal, shared by the UI (publisher) and the 9040 listener.
pub(crate) type ClientPresets = (Vec<(String, Vec<srs_client::ServerPresetChannel>)>, u8);

/// Live control-force settings (upstream profile keys): force
/// HOTAS radio-switch control, force transponder overlay control
/// (unless DISABLED), allow cockpit PTT, rotary-style increments,
/// disable expansion radios.
pub(crate) type ControlForces = (bool, bool, bool, bool, bool);

/// Rotary-style frequency delta (upstream `RotaryStyleIncrement`
/// in `RadioHelper.UpdateRadioFrequency`): steps up to 1 MHz roll
/// the stepped digit over (…9 → …0 up, …0 → …9 down) instead of
/// carrying. Larger steps pass through unchanged (upstream's
/// min/max clamps have no standalone equivalent here).
pub(crate) fn rotary_delta_hz(freq_hz: f64, delta_hz: f64) -> f64 {
    if delta_hz == 0.0 || delta_hz.abs() > 1_000_000.0 {
        return delta_hz;
    }
    let adjusted = (freq_hz / delta_hz).round_ties_even().abs();
    let digit = adjusted % 10.0;
    let rollover = if delta_hz < 0.0 { 0.0 } else { 9.0 };
    if digit == rollover {
        delta_hz * -9.0
    } else {
        delta_hz
    }
}

pub(crate) fn effective_preset_channels(
    client: &[(String, Vec<srs_client::ServerPresetChannel>)],
    server: &[(String, Vec<srs_client::ServerPresetChannel>)],
    selection: u8,
    radio_name: &str,
) -> Vec<srs_client::ServerPresetChannel> {
    let client_list = || srs_client::preset_channels_for(client, radio_name).to_vec();
    let server_list = || srs_client::preset_channels_for(server, radio_name).to_vec();
    match selection {
        1 => client_list(),
        0 => {
            let server = server_list();
            if server.is_empty() {
                client_list()
            } else {
                server
            }
        }
        _ => {
            let mut channels = client_list();
            channels.extend(server_list());
            channels
        }
    }
}

pub(crate) fn channel_step(
    radios: &[Radio; srs_client::RADIO_COUNT],
    slot: usize,
    up: bool,
    channels: &[srs_client::ServerPresetChannel],
) -> Option<srs_client::commands::RadioEdit> {
    use srs_client::commands::RadioChange;
    let radio = radios.get(slot)?;
    if !tunable(radio) || channels.is_empty() {
        return None;
    }
    let current = channels.iter().position(|channel| {
        channel_frequency_hz(channel, radio.modulation)
            .is_some_and(|hz| (hz - radio.frequency_hz).abs() < 1.0)
    });
    let target = match (up, current) {
        (true, Some(index)) => (index + 1) % channels.len(),
        (true, None) => 0,
        (false, Some(0)) | (false, None) => channels.len() - 1,
        (false, Some(index)) => index - 1,
    };
    let hz = channel_frequency_hz(&channels[target], radio.modulation)?;
    Some(
        RadioChange::Tune {
            slot,
            hz,
            modulation: radio.modulation,
        }
        .into(),
    )
}

/// Parse one upstream client preset file (`FilePresetChannelsStore`
/// text format): one channel per line, `Name|frequency` or a bare
/// frequency; unparseable/non-finite lines are skipped. For MIDS
/// radios the value is the Link-16 channel number (interpreted at
/// the use site, exactly like server entries). Bounded to 256
/// channels; names control-stripped and capped at 128 bytes.
pub(crate) fn parse_preset_file(text: &str) -> Vec<srs_client::ServerPresetChannel> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let (name, value) = match line.split_once('|') {
                Some((name, value)) => (name.trim(), value.trim()),
                None => ("", line),
            };
            let frequency_mhz: f64 = value.parse().ok()?;
            if !frequency_mhz.is_finite() {
                return None;
            }
            let mut bounded = String::new();
            for ch in name.chars().filter(|ch| !ch.is_control()) {
                if bounded.len() + ch.len_utf8() > 128 {
                    break;
                }
                bounded.push(ch);
            }
            Some(srs_client::ServerPresetChannel {
                name: bounded.trim().to_owned(),
                frequency_mhz,
            })
        })
        .take(256)
        .collect()
}

/// Load client preset files (`*.txt`, one per radio name) from
/// `dir` (upstream `FilePresetChannelsStore` folder role; ours is
/// the profile-adjacent `channel-presets/` directory, loaded once
/// at startup). Keys are normalized file base names; files are
/// read in sorted-path order, bounded (64 files, 1 MiB each);
/// a missing/unreadable directory yields an empty list.
pub(crate) fn load_client_presets(
    dir: &std::path::Path,
) -> Vec<(String, Vec<srs_client::ServerPresetChannel>)> {
    use std::io::Read;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<std::path::PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
        })
        .collect();
    paths.sort();
    paths.truncate(64);
    let mut presets = Vec::new();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut text = String::new();
        if file.take(1_000_000).read_to_string(&mut text).is_err() {
            continue;
        }
        presets.push((
            srs_client::preset_name_normalized(stem),
            parse_preset_file(&text),
        ));
    }
    presets
}

/// Create the preset file for a radio name if missing (upstream
/// `FilePresetChannelsStore.CreatePresetFile`): the directory is
/// created as needed and an existing file is kept. Returns the
/// path, or `None` for an empty normalized name / IO failure.
pub(crate) fn create_preset_file(
    dir: &std::path::Path,
    radio_name: &str,
) -> Option<std::path::PathBuf> {
    let normalized = srs_client::preset_name_normalized(radio_name);
    if normalized.is_empty() {
        return None;
    }
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join(format!("{normalized}.txt"));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(_) => Some(path),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Some(path),
        Err(_) => None,
    }
}

fn tunable(radio: &Radio) -> bool {
    !matches!(
        radio.modulation,
        Modulation::DISABLED | Modulation::INTERCOM
    )
}
fn in_band(hz: f64) -> bool {
    hz.is_finite() && (10_001.0..=3_000_000_000.0).contains(&hz)
}

/// Translate one parsed command against current radios/monitor.
/// `linked`/`lua_unit_id` carry the cockpit-link freshness and the
/// Lua-reported unit id (the upstream `SetIntercom` gate inputs);
/// `channels`/`control` carry the channel up/down inputs (the
/// caller resolves the effective preset list for the command's
/// slot; upstream `RadioChannelUp`/`Down` gate on HOTAS control).
/// Unsupported commands (unknown) return `None` and are ignored,
/// as are out-of-range slots/frequencies — the session edit path
/// revalidates everything downstream regardless.
#[allow(clippy::too_many_arguments)]
pub(crate) fn translate_command(
    command: &srs_dcs::InterfaceCommand,
    radios: &[Radio; srs_client::RADIO_COUNT],
    monitor: &srs_client::receive::Monitor,
    simultaneous: bool,
    transponder: Option<srs_client::TransponderState>,
    linked: bool,
    lua_unit_id: Option<u32>,
    channels: &[srs_client::ServerPresetChannel],
    control: i32,
    transponder_force: bool,
    rotary: bool,
) -> Option<CommandAction> {
    use srs_client::commands::{RadioChange, RadioEdit};
    use srs_dcs::UdpCommand;
    // Transponder commands carry no slot and mutate only an
    // OVERLAY-controlled state (upstream TransponderHelper gate:
    // COCKPIT-controlled or disabled transponders ignore them).
    let overlay_transponder =
        transponder.filter(|state| state.control == 1 || (transponder_force && state.control != 2));
    match command.command {
        UdpCommand::TransponderPower => {
            return overlay_transponder.map(|mut state| {
                state.status = if command.enabled { 1 } else { 0 };
                CommandAction::Transponder(state)
            });
        }
        UdpCommand::TransponderM1 => {
            return overlay_transponder.map(|mut state| {
                state.mode1 = sanitize_mode1(command.code);
                CommandAction::Transponder(state)
            });
        }
        UdpCommand::TransponderM2 => {
            return overlay_transponder.map(|mut state| {
                state.mode2 = sanitize_octal(command.code);
                CommandAction::Transponder(state)
            });
        }
        UdpCommand::TransponderM3 => {
            return overlay_transponder.map(|mut state| {
                state.mode3 = sanitize_octal(command.code);
                CommandAction::Transponder(state)
            });
        }
        UdpCommand::TransponderM4 => {
            return overlay_transponder.map(|mut state| {
                state.mode4 = command.enabled;
                CommandAction::Transponder(state)
            });
        }
        UdpCommand::TransponderIdent => {
            return overlay_transponder
                .filter(|state| state.status != 0)
                .map(|mut state| {
                    state.status = if command.enabled { 2 } else { 1 };
                    CommandAction::Transponder(state)
                });
        }
        _ => {}
    }
    // Intercom-channel commands carry the seat channel in
    // `radio_id` (upstream `UDPCommandHandler.INTERCOM_CHANNEL` →
    // `RadioHelper.SetIntercom(message.RadioId)`). Upstream gate:
    // a current DCS player-info whose unit id is already at/above
    // the intercom offset (SUIT/SATCOM seat), else ignored.
    if command.command == UdpCommand::IntercomChannel {
        return (linked
            && lua_unit_id.is_some_and(|unit| unit >= srs_client::INTERCOM_UNIT_ID_OFFSET))
        .then(|| u32::try_from(command.radio_id).ok())
        .flatten()
        .map(CommandAction::IntercomChannel);
    }
    // Global simultaneous commands carry no slot.
    match command.command {
        UdpCommand::GlobalSimultaneous => {
            return Some(CommandAction::Simultaneous(command.enabled));
        }
        UdpCommand::ToggleGlobalSimultaneous => {
            return Some(CommandAction::Simultaneous(!simultaneous));
        }
        _ => {}
    }
    let slot = usize::try_from(command.radio_id).ok()?;
    if !(1..srs_client::RADIO_COUNT).contains(&slot) {
        return None;
    }
    let radio = &radios[slot];
    let edit =
        |change: RadioChange, monitor: Option<srs_client::receive::Monitor>| CommandAction::Edit {
            change: change.into(),
            monitor,
        };
    match command.command {
        UdpCommand::FrequencySet => {
            let hz = command.frequency * 1e6;
            (tunable(radio) && in_band(hz)).then(|| {
                edit(
                    RadioChange::Tune {
                        slot,
                        hz,
                        modulation: radio.modulation,
                    },
                    None,
                )
            })
        }
        UdpCommand::FrequencyDelta => {
            let delta_hz = command.frequency * 1e6;
            let delta_hz = if rotary {
                rotary_delta_hz(radio.frequency_hz, delta_hz)
            } else {
                delta_hz
            };
            let hz = radio.frequency_hz + delta_hz;
            (tunable(radio) && in_band(hz)).then(|| {
                edit(
                    RadioChange::Tune {
                        slot,
                        hz,
                        modulation: radio.modulation,
                    },
                    None,
                )
            })
        }
        UdpCommand::ToggleGuard => {
            if radio.modulation == Modulation::MIDS {
                return None;
            }
            let hz = if radio.guard_hz > 10_000.0 {
                1.0
            } else {
                radio.frequency_hz
            };
            Some(edit(RadioChange::Guard { slot, hz }, None))
        }
        UdpCommand::Guard => {
            if radio.modulation == Modulation::MIDS {
                return None;
            }
            let hz = if command.enabled {
                radio.frequency_hz
            } else {
                1.0
            };
            Some(edit(RadioChange::Guard { slot, hz }, None))
        }
        UdpCommand::SetVolume => {
            let percent = (command.volume.clamp(0.0, 1.0) * 100.0).round() as u8;
            let level = srs_client::receive::RadioLevel::new(percent, false)?;
            let mut updated = *monitor;
            updated[slot] = level;
            Some(CommandAction::Edit {
                change: RadioEdit::Replace(Box::new(radios.clone())),
                monitor: Some(updated),
            })
        }
        UdpCommand::Retransmit => {
            let mut updated = radios.clone();
            updated[slot].retransmit = command.enabled;
            Some(CommandAction::Edit {
                change: RadioEdit::Replace(Box::new(updated)),
                monitor: None,
            })
        }
        UdpCommand::ToggleRetransmit => {
            let mut updated = radios.clone();
            updated[slot].retransmit = !updated[slot].retransmit;
            Some(CommandAction::Edit {
                change: RadioEdit::Replace(Box::new(updated)),
                monitor: None,
            })
        }
        UdpCommand::ActiveRadio => Some(CommandAction::Select(slot)),
        UdpCommand::Simultaneous => Some(edit(
            RadioChange::Simul {
                slot,
                simul: command.enabled,
            },
            None,
        )),
        UdpCommand::ToggleSimultaneous => Some(edit(
            RadioChange::Simul {
                slot,
                simul: !radio.simul,
            },
            None,
        )),
        // Channel up/down over the server preset list (upstream
        // `RadioChannelUp`/`Down`): HOTAS control only. The
        // current index is derived from the radio frequency
        // (upstream tracks Lua's reported channel; standalone has
        // no equivalent field).
        UdpCommand::ChannelUp | UdpCommand::ChannelDown => {
            if control != 0 {
                return None;
            }
            channel_step(
                radios,
                slot,
                command.command == UdpCommand::ChannelUp,
                channels,
            )
            .map(|change| CommandAction::Edit {
                change,
                monitor: None,
            })
        }
        _ => None,
    }
}

/// External command listener (loopback 9040): translates subset
/// commands into ordinary session edits/selection. Runs only while
/// connected with the DCS opt-in on; the caller aborts it with the
/// session attempt. Full channel queues drop commands (counted by
/// omission — commands are discrete operator actions, not audio).
#[allow(clippy::too_many_arguments)]
pub async fn command_listener(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    edits: mpsc::Sender<Edit>,
    radios: watch::Receiver<[Radio; srs_client::RADIO_COUNT]>,
    monitor: watch::Receiver<srs_client::receive::Monitor>,
    selected: watch::Sender<Option<usize>>,
    simultaneous: watch::Sender<bool>,
    transponder: watch::Sender<Option<srs_client::TransponderState>>,
    linked: watch::Receiver<bool>,
    unit_id: watch::Receiver<Option<u32>>,
    intercom_channel: watch::Sender<Option<u32>>,
    details: watch::Receiver<srs_toc::observation::SessionDetails>,
    control: watch::Receiver<i32>,
    client_presets: watch::Receiver<ClientPresets>,
    control_forces: watch::Receiver<ControlForces>,
) {
    let mut buffer = vec![0u8; srs_dcs::MAX_DATAGRAM_BYTES + 1024];
    let mut next_id = COMMAND_EDIT_BASE;
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            received = socket.recv_from(&mut buffer) => {
                let Ok((count, peer)) = received else { continue };
                if !peer.ip().is_loopback() {
                    continue;
                }
                let Some(command) = srs_dcs::parse_interface_command(&buffer[..count]) else {
                    continue;
                };
                let action = {
                    let radios_now = radios.borrow();
                    let monitor_now = monitor.borrow();
                    let details_now = details.borrow();
                    // Resolve the effective preset list for the
                    // command's slot (client files merged with
                    // server presets under the current selection).
                    let resolved = usize::try_from(command.radio_id)
                        .ok()
                        .filter(|slot| (1..srs_client::RADIO_COUNT).contains(slot))
                        .and_then(|slot| radios_now.get(slot))
                        .map_or_else(Vec::new, |radio| {
                            let (client, selection) = client_presets.borrow().clone();
                            effective_preset_channels(
                                &client,
                                &details_now.server_presets,
                                selection,
                                &radio.name,
                            )
                        });
                    translate_command(
                        &command,
                        &radios_now,
                        &monitor_now,
                        *simultaneous.borrow(),
                        *transponder.borrow(),
                        *linked.borrow(),
                        *unit_id.borrow(),
                        &resolved,
                        *control.borrow(),
                        control_forces.borrow().1,
                        control_forces.borrow().3,
                    )
                };
                match action {
                    Some(CommandAction::Select(slot)) => {
                        selected.send_replace(Some(slot));
                    }
                    Some(CommandAction::Simultaneous(on)) => {
                        simultaneous.send_replace(on);
                    }
                    Some(CommandAction::Transponder(state)) => {
                        transponder.send_replace(Some(state));
                    }
                    Some(CommandAction::IntercomChannel(channel)) => {
                        intercom_channel.send_replace(Some(channel));
                    }
                    Some(CommandAction::Edit { change, monitor }) => {
                        let edit = Edit {
                            id: next_id,
                            at: Instant::now(),
                            change,
                            monitor,
                        };
                        next_id = next_id.wrapping_add(1);
                        if edits.try_send(edit).is_err() {
                            // Full/closed: command dropped (documented).
                            continue;
                        }
                    }
                    None => {}
                }
            }
        }
    }
}

/// Game GUI listener (loopback 5068): publishes sanitized callsign
/// suggestions from the DCS in-game GUI script. Coalition/seat are
/// not applied (coalition is server-assigned at login; seat has no
/// standalone wire equivalent). Malformed/oversized/non-loopback
/// datagrams are dropped.
pub async fn game_gui_listener(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    name_tx: watch::Sender<Option<String>>,
) {
    let mut buffer = vec![0u8; srs_dcs::MAX_DATAGRAM_BYTES + 1024];
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            received = socket.recv_from(&mut buffer) => {
                let Ok((count, peer)) = received else { continue };
                if !peer.ip().is_loopback() {
                    continue;
                }
                let Some(raw) = srs_dcs::parse_game_gui_name(&buffer[..count]) else {
                    continue;
                };
                let sanitized = srs_toc::observation::display_name(&raw);
                if !sanitized.is_empty() && name_tx.borrow().as_ref() != Some(&sanitized) {
                    name_tx.send_replace(Some(sanitized));
                }
            }
        }
    }
}

/// Parse one auto-connect suggestion datagram (`host` or
/// `host:port` plain text, upstream default port 5002). Validated
/// through the same endpoint parser as the server field; returns the
/// normalized `host:port` string.
fn parse_autoconnect(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 256 {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let candidate = if text.matches(':').count() == 0 {
        format!("{text}:5002")
    } else {
        text.to_string()
    };
    crate::endpoint::Endpoint::parse(&candidate)
        .ok()
        .map(|endpoint| endpoint.to_string())
}

/// Auto-connect listener (loopback 5069): publishes validated server
/// suggestions for the UI to fill (never auto-connects — the user
/// still supplies the coalition password and presses Connect).
pub async fn autoconnect_listener(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    suggestion_tx: watch::Sender<Option<String>>,
) {
    let mut buffer = vec![0u8; 1024];
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            received = socket.recv_from(&mut buffer) => {
                let Ok((count, peer)) = received else { continue };
                if !peer.ip().is_loopback() {
                    continue;
                }
                if let Some(suggestion) = parse_autoconnect(&buffer[..count])
                    && suggestion_tx.borrow().as_ref() != Some(&suggestion)
                {
                    suggestion_tx.send_replace(Some(suggestion));
                }
            }
        }
    }
}

/// Build one outbound combined-state payload from the live session
/// views. `selected` is the UI/Lua-selected slot; `unit_id` is the
/// last Lua-reported cockpit unit id (0 before any datagram).
pub(crate) fn build_payload(
    status: &srs_toc::Status,
    radios: &[Radio; srs_client::RADIO_COUNT],
    details: &srs_toc::observation::SessionDetails,
    selected: Option<usize>,
    unit_id: Option<u32>,
    now_ms: u64,
) -> String {
    let sending = status.transmitting_radio.map(usize::from).map(|slot| {
        let encrypted = radios
            .get(slot)
            .is_some_and(|radio| radio.encryption_key.is_some());
        (slot, encrypted)
    });
    let receiving: [srs_dcs::ReceivingMark; srs_client::RADIO_COUNT] =
        std::array::from_fn(|slot| srs_dcs::ReceivingMark {
            at_ms: status.receiving[slot].at_ms,
            secondary: status.receiving[slot].secondary,
        });
    srs_dcs::serialize_combined(&srs_dcs::CombinedInput {
        radios,
        selected,
        unit_id: unit_id.unwrap_or(0),
        sending,
        receiving: &receiving,
        tuned_counts: details.tuned_counts,
        client_count: details.total_clients.min(i32::MAX as usize) as i32,
        now_ms,
    })
}

/// Send combined state to DCS (7080) and flight panels (7082) on
/// change, with a 60 s forced resend mirroring upstream's ping
/// cadence. Runs only while a session is connected; the caller aborts
/// it when the session attempt ends.
pub async fn sender(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    status: watch::Receiver<srs_toc::Status>,
    radios: watch::Receiver<[Radio; srs_client::RADIO_COUNT]>,
    details: watch::Receiver<srs_toc::observation::SessionDetails>,
    inputs: watch::Receiver<crate::input::Intent>,
    unit_id: watch::Receiver<Option<u32>>,
) {
    let mut last_payload: Option<String> = None;
    let mut last_sent_at: Option<Instant> = None;
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = ticker.tick() => {}
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let payload = build_payload(
            &status.borrow(),
            &radios.borrow(),
            &details.borrow(),
            Some(inputs.borrow().selected),
            *unit_id.borrow(),
            now_ms,
        );
        let forced = last_sent_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(60));
        if last_payload.as_ref() != Some(&payload) || forced {
            for port in [srs_dcs::DCS_OUTGOING_PORT, srs_dcs::DCS_OUTGOING_OTHER_PORT] {
                let _ = socket
                    .send_to(payload.as_bytes(), ("127.0.0.1", port))
                    .await;
            }
            last_payload = Some(payload);
            last_sent_at = Some(Instant::now());
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use srs_protocol::voice::Modulation;
    use tokio::time::timeout;

    fn payload(freq: f64) -> String {
        serde_json::json!({
            "radios": [
                {"freq": 1, "modulation": 2},
                {"freq": freq, "modulation": 0, "secFreq": 243000000, "enc": true, "encKey": 7}
            ],
            "selected": 1
        })
        .to_string()
    }
    fn payload_ptt(freq: f64) -> String {
        serde_json::json!({
            "radios": [
                {"freq": 1, "modulation": 2},
                {"freq": freq, "modulation": 0, "secFreq": 243000000, "enc": true, "encKey": 7, "simul": true}
            ],
            "selected": 1,
            "ptt": true,
            "capabilities": {"intercomHotMic": true},
            "ambient": {"vol": 0.5, "abType": "helo"},
            "iff": {"control":0,"mic":1,"mode1":51,"mode2":-1,"mode3":7700,"mode4":true,"status":1},
            "latLng": {"lat": 51.5, "lng": -0.12, "alt": 300}
        })
        .to_string()
    }

    #[tokio::test]
    async fn applies_changes_dedupes_and_expires_link() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (edits_tx, mut edits_rx) = mpsc::channel(1);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (linked_tx, mut linked_rx) = watch::channel(false);
        let (selected_tx, mut selected_rx) = watch::channel(None);
        let (unit_tx, _unit_rx) = watch::channel(None);
        let (ptt_tx, mut ptt_rx) = watch::channel(false);
        let (hot_mic_tx, hot_mic_rx) = watch::channel(false);
        let (ambient_tx, ambient_rx) = watch::channel(None);
        let (simultaneous_tx, simultaneous_rx) = watch::channel(false);
        let (transponder_tx, transponder_rx) = watch::channel(None);
        let (control_tx, mut control_rx) = watch::channel(0);
        let (forces_tx, forces_rx) = watch::channel((false, false, true, false, false));
        let (expansion_allowed_tx, expansion_allowed_rx) = watch::channel(false);
        let (position_tx, position_rx) = watch::channel(None);
        let task = tokio::spawn(listener(
            socket,
            stop_rx,
            ListenerSinks {
                edits: edits_tx,
                linked: linked_tx,
                selected: selected_tx,
                unit_id: unit_tx,
                ptt: ptt_tx,
                position: position_tx,
                hot_mic: hot_mic_tx,
                ambient: ambient_tx,
                simultaneous: simultaneous_tx,
                transponder: transponder_tx,
                control: control_tx,
                control_forces: forces_rx,
                expansion_allowed: expansion_allowed_rx,
            },
            Timing {
                tick: Duration::from_millis(20),
                min_interval: Duration::from_millis(50),
                fresh_after: Duration::from_millis(300),
            },
        ));
        // Malformed datagrams are ignored without linking.
        sender.send_to(b"not json", address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!*linked_rx.borrow());
        assert!(edits_rx.try_recv().is_err());
        // Valid datagram applies radios and selection.
        sender
            .send_to(payload(251_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(edit.id >= FIRST_DCS_EDIT_ID);
        let RadioEdit::Replace(radios) = edit.change else {
            panic!("expected Replace edit");
        };
        assert_eq!(radios[1].frequency_hz, 251_000_000.0);
        assert_eq!(*control_rx.borrow(), 0, "absent control defaults HOTAS");
        // IN_COCKPIT publishes as-is until HOTAS is forced. The
        // datagrams reuse the applied 251 MHz radios so no edit
        // is generated (dedupe flow below stays intact).
        let cockpit_payload = payload(251_000_000.0).replacen('{', "{\"control\":1,", 1);
        sender
            .send_to(cockpit_payload.as_bytes(), address)
            .await
            .unwrap();
        let cockpit = timeout(Duration::from_secs(2), async {
            loop {
                if *control_rx.borrow() == 1 {
                    break;
                }
                control_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(cockpit.is_ok(), "IN_COCKPIT control publishes");
        forces_tx.send_replace((true, false, true, false, false));
        sender
            .send_to(cockpit_payload.as_bytes(), address)
            .await
            .unwrap();
        let forced = timeout(Duration::from_secs(2), async {
            loop {
                if *control_rx.borrow() == 0 {
                    break;
                }
                control_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(forced.is_ok(), "forced HOTAS republishes control 0");
        forces_tx.send_replace((false, false, true, false, false));
        assert_eq!(radios[1].modulation, Modulation::AM);
        assert_eq!(radios[1].encryption_key, Some(7));
        assert!(
            timeout(Duration::from_secs(1), async {
                loop {
                    if *linked_rx.borrow() && *selected_rx.borrow() == Some(1) {
                        break;
                    }
                    linked_rx.changed().await.unwrap();
                    selected_rx.changed().await.unwrap();
                }
            })
            .await
            .is_ok()
        );
        // Identical resend is deduped.
        sender
            .send_to(payload(251_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            edits_rx.try_recv().is_err(),
            "duplicate state re-sent as edit"
        );
        // A changed frequency applies again.
        sender
            .send_to(payload(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RadioEdit::Replace(radios) = edit.change else {
            panic!("expected Replace edit");
        };
        assert_eq!(radios[1].frequency_hz, 252_000_000.0);
        assert!(!*ptt_rx.borrow(), "no cockpit PTT reported yet");
        // AllowDCSPTT off suppresses cockpit PTT publication.
        forces_tx.send_replace((false, false, false, false, false));
        sender
            .send_to(payload_ptt(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !*ptt_rx.borrow(),
            "disallowed cockpit PTT stays unpublished"
        );
        forces_tx.send_replace((false, false, true, false, false));
        // Cockpit mic switch publishes PTT state (radios unchanged).
        sender
            .send_to(payload_ptt(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let pressed = timeout(Duration::from_secs(2), async {
            loop {
                if *ptt_rx.borrow() {
                    break;
                }
                ptt_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(pressed.is_ok(), "cockpit PTT should publish");
        // AllowDCSPTT off suppresses cockpit PTT publication on
        // the next datagram; re-enabling publishes it again.
        forces_tx.send_replace((false, false, false, false, false));
        sender
            .send_to(payload_ptt(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let suppressed = timeout(Duration::from_secs(2), async {
            loop {
                if !*ptt_rx.borrow() {
                    break;
                }
                ptt_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(suppressed.is_ok(), "disallowed cockpit PTT unpublished");
        forces_tx.send_replace((false, false, true, false, false));
        sender
            .send_to(payload_ptt(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let republished = timeout(Duration::from_secs(2), async {
            loop {
                if *ptt_rx.borrow() {
                    break;
                }
                ptt_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(republished.is_ok(), "re-allowed cockpit PTT publishes");
        assert_eq!(
            *position_rx.borrow(),
            Some([51.5, -0.12, 300.0]),
            "cockpit position publishes with the datagram"
        );
        assert!(
            *hot_mic_rx.borrow(),
            "intercomHotMic capability publishes with the datagram"
        );
        assert_eq!(
            *ambient_rx.borrow(),
            Some(srs_client::AmbientState {
                vol: 0.5,
                ab_type: "helo".into()
            }),
            "Lua ambient publishes with the datagram"
        );
        assert!(
            *simultaneous_rx.borrow(),
            "simul radio turns the global toggle on"
        );
        assert_eq!(
            *transponder_rx.borrow(),
            Some(srs_client::TransponderState {
                control: 0,
                mic: 1,
                mode1: 51,
                mode2: -1,
                mode3: 7700,
                mode4: true,
                status: 1,
            }),
            "Lua transponder publishes with the datagram"
        );
        // Silence past freshness unlinks (state stays applied) and
        // drops cockpit PTT with it.
        let unlinked = timeout(Duration::from_secs(2), async {
            loop {
                if !*linked_rx.borrow() {
                    break;
                }
                linked_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(unlinked.is_ok(), "link should expire after silence");
        assert!(!*ptt_rx.borrow(), "stale cockpit is never held PTT");
        assert!(!*hot_mic_rx.borrow(), "stale cockpit drops hot mic too");
        assert_eq!(
            *ambient_rx.borrow(),
            None,
            "stale cockpit reports no ambient"
        );
        assert!(
            !*simultaneous_rx.borrow(),
            "stale cockpit drops the simultaneous toggle"
        );
        assert_eq!(
            *transponder_rx.borrow(),
            None,
            "stale cockpit reports no transponder"
        );
        // Expansion radios drop while expansion is disallowed,
        // then apply once allowed.
        let expansion_payload = br#"{"radios":[{"freq":1,"modulation":2},{"freq":253000000,"modulation":0,"expansion":true}],"selected":1}"#;
        sender
            .send_to(expansion_payload.as_slice(), address)
            .await
            .unwrap();
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RadioEdit::Replace(radios) = edit.change else {
            panic!("expected Replace edit");
        };
        assert_eq!(
            radios[1].modulation,
            Modulation::DISABLED,
            "expansion radio dropped while disallowed"
        );
        expansion_allowed_tx.send_replace(true);
        sender
            .send_to(expansion_payload.as_slice(), address)
            .await
            .unwrap();
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RadioEdit::Replace(radios) = edit.change else {
            panic!("expected Replace edit");
        };
        assert_eq!(
            radios[1].frequency_hz, 253_000_000.0,
            "expansion radio applies once allowed"
        );
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn game_gui_and_autoconnect_publish_validated_values() {
        // Game GUI: sanitized name publishes; junk drops.
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (name_tx, mut name_rx) = watch::channel(None);
        let task = tokio::spawn(game_gui_listener(socket, stop_rx, name_tx));
        let payload =
            serde_json::json!({"name": "Viper\u{1} 1-1", "side": 2, "seat": 1}).to_string();
        sender.send_to(payload.as_bytes(), address).await.unwrap();
        let got = timeout(Duration::from_secs(2), async {
            loop {
                if name_rx.borrow().is_some() {
                    break name_rx.borrow().clone();
                }
                name_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(got, Some("Viper 1-1".to_string()));
        sender.send_to(b"not json", address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(name_rx.borrow().clone(), Some("Viper 1-1".to_string()));
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
        // Auto-connect: host without port gets 5002; junk drops.
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (sugg_tx, mut sugg_rx) = watch::channel(None);
        let task = tokio::spawn(autoconnect_listener(socket, stop_rx, sugg_tx));
        sender.send_to(b"10.0.0.5", address).await.unwrap();
        let got = timeout(Duration::from_secs(2), async {
            loop {
                if sugg_rx.borrow().is_some() {
                    break sugg_rx.borrow().clone();
                }
                sugg_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(got, Some("10.0.0.5:5002".to_string()));
        sender
            .send_to(b"bad host with spaces", address)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(sugg_rx.borrow().clone(), Some("10.0.0.5:5002".to_string()));
        // Explicit port passes through normalized.
        sender.send_to(b"example.org:5010", address).await.unwrap();
        let got = timeout(Duration::from_secs(2), async {
            loop {
                if sugg_rx.borrow().as_deref() == Some("example.org:5010") {
                    break sugg_rx.borrow().clone();
                }
                sugg_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(got, Some("example.org:5010".to_string()));
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn command_listener_translates_subset_and_ignores_rest() {
        use srs_client::commands::{RadioChange, RadioEdit};
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (edits_tx, mut edits_rx) = mpsc::channel(4);
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut radios = srs_client::disabled_radios();
        radios[2] = Radio::tuned(252_000_000.0, Modulation::FM);
        let (radios_tx, radios_rx) = watch::channel(radios);
        let (monitor_tx, monitor_rx) = watch::channel(srs_client::receive::DEFAULT_MONITOR);
        let (selected_tx, mut selected_rx) = watch::channel(None);
        let (simultaneous_tx, mut simultaneous_rx) = watch::channel(false);
        let (transponder_tx, mut transponder_rx) = watch::channel(None);
        transponder_tx.send_replace(Some(srs_client::TransponderState {
            control: 1,
            mic: 1,
            mode1: -1,
            mode2: -1,
            mode3: -1,
            mode4: false,
            status: 1,
        }));
        let (linked_tx, linked_rx) = watch::channel(false);
        let (unit_tx, unit_rx) = watch::channel(None);
        let (intercom_tx, mut intercom_rx) = watch::channel(None);
        let preset = |name: &str, frequency_mhz: f64| srs_client::ServerPresetChannel {
            name: name.to_string(),
            frequency_mhz,
        };
        let (details_tx, details_rx) = watch::channel(srs_toc::observation::SessionDetails {
            server_presets: vec![(
                String::new(),
                vec![
                    preset("Alpha", 251.0),
                    preset("Bravo", 252.0),
                    preset("Charlie", 253.0),
                ],
            )],
            ..Default::default()
        });
        let (control_tx, control_rx) = watch::channel(1);
        let (forces_tx, forces_rx) = watch::channel((false, false, true, false, false));
        let (client_tx, client_rx) =
            watch::channel((vec![(String::new(), vec![preset("Xray", 250.0)])], 2u8));
        let task = tokio::spawn(command_listener(
            socket,
            stop_rx,
            edits_tx,
            radios_rx,
            monitor_rx,
            selected_tx,
            simultaneous_tx,
            transponder_tx.clone(),
            linked_rx,
            unit_rx,
            intercom_tx,
            details_rx,
            control_rx,
            client_rx,
            forces_rx,
        ));
        drop(monitor_tx);
        macro_rules! send {
            ($payload:expr) => {
                sender.send_to($payload.as_bytes(), address).await.unwrap()
            };
        }
        // Unknown/transponder commands and malformed datagrams drop.
        send!(r#"{"RadioId":2,"Command":99}"#);
        send!(r#"{"RadioId":2,"Command":6,"Enabled":true}"#);
        send!("not json");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(edits_rx.try_recv().is_err());
        // Absolute frequency set (MHz on the wire).
        send!(r#"{"RadioId":2,"Command":12,"Frequency":253.5}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 253_500_000.0,
                    modulation: Modulation::FM,
                })
        );
        assert!(edit.id >= COMMAND_EDIT_BASE);
        // Relative delta applies on top of the current frequency.
        send!(r#"{"RadioId":2,"Command":0,"Frequency":-1.5}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 250_500_000.0,
                    modulation: Modulation::FM,
                })
        );
        // Guard toggle on (guard currently off -> primary frequency).
        send!(r#"{"RadioId":2,"Command":2}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Guard {
                    slot: 2,
                    hz: 252_000_000.0,
                })
        );
        // Volume set rides as monitor on a Replace edit.
        send!(r#"{"RadioId":2,"Command":5,"Volume":0.25}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let monitor = edit.monitor.expect("volume edit carries monitor");
        assert_eq!(monitor[2].percent(), 25);
        assert!(!monitor[2].muted());
        // Active radio selects without an edit.
        send!(r#"{"RadioId":2,"Command":1}"#);
        let selected = timeout(Duration::from_secs(2), async {
            loop {
                if *selected_rx.borrow() == Some(2) {
                    break;
                }
                selected_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(selected.is_ok());
        // Global simultaneous set/toggle drive the toggle watch
        // (no slot required).
        send!(r#"{"RadioId":0,"Command":17,"Enabled":true}"#);
        let on = timeout(Duration::from_secs(2), async {
            loop {
                if *simultaneous_rx.borrow() {
                    break;
                }
                simultaneous_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(on.is_ok(), "global simultaneous set publishes on");
        send!(r#"{"RadioId":0,"Command":16}"#);
        let off = timeout(Duration::from_secs(2), async {
            loop {
                if !*simultaneous_rx.borrow() {
                    break;
                }
                simultaneous_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(off.is_ok(), "global simultaneous toggle publishes off");
        // Per-radio simultaneous set/toggle ride ordinary edits.
        send!(r#"{"RadioId":2,"Command":19,"Enabled":true}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Simul {
                    slot: 2,
                    simul: true,
                })
        );
        send!(r#"{"RadioId":2,"Command":18}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Simul {
                    slot: 2,
                    simul: true,
                }),
            "toggle reads current watch radios (still unflagged)"
        );
        // Transponder commands mutate OVERLAY-controlled state
        // with upstream octal sanitation (9705 -> 7705, 99 -> 73).
        send!(r#"{"Command":8,"Code":9705}"#);
        send!(r#"{"Command":7,"Code":99}"#);
        send!(r#"{"Command":9,"Enabled":true}"#);
        send!(r#"{"Command":10,"Enabled":true}"#);
        let ident = timeout(Duration::from_secs(2), async {
            loop {
                let state = *transponder_rx.borrow();
                if state.is_some_and(|s| s.status == 2) {
                    break state;
                }
                transponder_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let state = ident.unwrap();
        assert_eq!(state.mode3, 7705, "octal digits clamped to 7");
        assert_eq!(state.mode1, 73, "mode1 digits clamp 7/3");
        assert!(state.mode4);
        assert_eq!(state.status, 2, "IDENT set while powered");
        // Power off blocks IDENT (status OFF gate).
        send!(r#"{"Command":6,"Enabled":false}"#);
        send!(r#"{"Command":10,"Enabled":true}"#);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            transponder_rx.borrow().map(|s| s.status),
            Some(0),
            "power off, ident ignored while OFF"
        );
        // COCKPIT-controlled state ignores mutations entirely.
        transponder_tx.send_replace(Some(srs_client::TransponderState {
            control: 0,
            ..srs_client::TransponderState::default()
        }));
        send!(r#"{"Command":8,"Code":1200}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            transponder_rx.borrow().map(|s| s.mode3),
            Some(-1),
            "cockpit control ignores mode commands"
        );
        // Always-allow-transponder-overlay forces the gate open
        // (control 0 COCKPIT), but DISABLED (2) stays blocked.
        forces_tx.send_replace((false, true, true, false, false));
        send!(r#"{"Command":8,"Code":1200}"#);
        let forced = timeout(Duration::from_secs(2), async {
            loop {
                let state = *transponder_rx.borrow();
                if state.is_some_and(|s| s.mode3 == 1200) {
                    break state;
                }
                transponder_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(forced.is_some(), "forced overlay applies mode commands");
        // Intercom-channel commands apply only with a current DCS
        // link whose Lua unit id is at/above the intercom offset
        // (upstream SetIntercom gate); negative channels drop.
        send!(r#"{"RadioId":7,"Command":20}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(*intercom_rx.borrow(), None, "unlinked: ignored");
        unit_tx.send_replace(Some(100_000_042));
        send!(r#"{"RadioId":7,"Command":20}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(*intercom_rx.borrow(), None, "still unlinked: ignored");
        linked_tx.send_replace(true);
        send!(r#"{"RadioId":-3,"Command":20}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(*intercom_rx.borrow(), None, "negative channel: ignored");
        send!(r#"{"RadioId":7,"Command":20}"#);
        let chan = timeout(Duration::from_secs(2), async {
            loop {
                if intercom_rx.borrow().is_some() {
                    break *intercom_rx.borrow();
                }
                intercom_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(chan, Some(7), "linked SUIT seat receives channel");
        unit_tx.send_replace(Some(555));
        send!(r#"{"RadioId":9,"Command":20}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            *intercom_rx.borrow(),
            Some(7),
            "aircraft unit id below offset: ignored"
        );
        // Channel up/down over the server presets: IN_COCKPIT
        // control blocks; HOTAS steps with wrap at both ends
        // (radio 2 sits at 252 MHz after the earlier edits were
        // not applied back to the watch).
        send!(r#"{"RadioId":2,"Command":3}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(edits_rx.try_recv().is_err(), "IN_COCKPIT blocks channel up");
        control_tx.send_replace(0);
        send!(r#"{"RadioId":2,"Command":3}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 253_000_000.0,
                    modulation: Modulation::FM,
                }),
            "channel up from 252 steps to Charlie"
        );
        let mut moved = srs_client::disabled_radios();
        moved[2] = Radio::tuned(253_000_000.0, Modulation::FM);
        radios_tx.send_replace(moved);
        send!(r#"{"RadioId":2,"Command":3}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 250_000_000.0,
                    modulation: Modulation::FM,
                }),
            "channel up wraps to first merged (client) preset"
        );
        let mut moved = srs_client::disabled_radios();
        moved[2] = Radio::tuned(251_000_000.0, Modulation::FM);
        radios_tx.send_replace(moved);
        send!(r#"{"RadioId":2,"Command":4}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 250_000_000.0,
                    modulation: Modulation::FM,
                }),
            "channel down from 251 steps to the client preset ahead of it"
        );
        // Client presets merge ahead of server presets (both
        // mode): from 251 the effective list is
        // [250, 251, 252, 253], so up steps to 252. Client-only
        // mode then knows only 250 (unknown current -> first).
        send!(r#"{"RadioId":2,"Command":3}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 252_000_000.0,
                    modulation: Modulation::FM,
                }),
            "merged list steps 251 -> 252"
        );
        client_tx.send_replace((vec![(String::new(), vec![preset("Xray", 250.0)])], 1));
        send!(r#"{"RadioId":2,"Command":3}"#);
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            edit.change
                == RadioEdit::Change(RadioChange::Tune {
                    slot: 2,
                    hz: 250_000_000.0,
                    modulation: Modulation::FM,
                }),
            "client-only unknown current goes to first client preset"
        );
        client_tx.send_replace((Vec::new(), 2));
        // No presets advertised: channel commands drop.
        details_tx.send_replace(srs_toc::observation::SessionDetails::default());
        send!(r#"{"RadioId":2,"Command":3}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(edits_rx.try_recv().is_err(), "empty preset list drops");
        // Out-of-range slot and frequency are ignored.
        send!(r#"{"RadioId":99,"Command":12,"Frequency":100}"#);
        send!(r#"{"RadioId":2,"Command":12,"Frequency":0.0001}"#);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(edits_rx.try_recv().is_err());
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
    }

    #[test]
    fn preset_file_parses_upstream_line_format() {
        let parsed = parse_preset_file(
            "Ground Tower|251.5\n243.0\nnot a frequency\nBad|1e999\n\n  Approach  |  241.25  \n",
        );
        assert_eq!(parsed.len(), 3, "junk/non-finite/blank lines skipped");
        assert_eq!(parsed[0].name, "Ground Tower");
        assert_eq!(parsed[0].frequency_mhz, 251.5);
        assert_eq!(parsed[1].name, "", "bare frequency has no name");
        assert_eq!(parsed[1].frequency_mhz, 243.0);
        assert_eq!(parsed[2].name, "Approach", "fields trimmed");
        assert_eq!(parsed[2].frequency_mhz, 241.25);
    }

    #[test]
    fn client_preset_files_load_sorted_and_normalized() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ARC-210.txt"), "Ground|251.5\n").unwrap();
        std::fs::write(dir.path().join("arc164.txt"), "Tower|241.0\n").unwrap();
        std::fs::write(dir.path().join("notes.md"), "ignored").unwrap();
        let loaded = load_client_presets(dir.path());
        assert_eq!(loaded.len(), 2, "only .txt files load");
        let arc210 = srs_client::preset_channels_for(&loaded, "ARC-210 (VHF)");
        assert_eq!(arc210.len(), 1);
        assert_eq!(arc210[0].name, "Ground");
        assert!(load_client_presets(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn client_preset_file_creation_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let presets = dir.path().join("channel-presets");
        let path = create_preset_file(&presets, "ARC-210 (VHF)").unwrap();
        assert_eq!(path.file_name().unwrap(), "arc210vhf.txt");
        assert!(path.exists());
        assert_eq!(
            create_preset_file(&presets, "ARC-210 (VHF)").unwrap(),
            path,
            "existing file is kept and returned"
        );
        assert!(
            create_preset_file(&presets, "!!!").is_none(),
            "empty normalized name rejected"
        );
        let loaded = load_client_presets(&presets);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, "arc210vhf");
        assert!(loaded[0].1.is_empty(), "new file starts empty");
    }

    #[test]
    fn rotary_delta_rolls_the_stepped_digit() {
        // 251.9 MHz + 100 kHz rolls the 100 kHz digit: -> 251.0
        assert_eq!(rotary_delta_hz(251_900_000.0, 100_000.0), -900_000.0);
        // 251.0 MHz - 100 kHz rolls down: -> 251.9
        assert_eq!(rotary_delta_hz(251_000_000.0, -100_000.0), 900_000.0);
        // Non-boundary digits step normally.
        assert_eq!(rotary_delta_hz(251_500_000.0, 100_000.0), 100_000.0);
        assert_eq!(rotary_delta_hz(251_900_000.0, 1_000_000.0), 1_000_000.0);
        // Steps above 1 MHz are untouched by the rotary rule.
        assert_eq!(rotary_delta_hz(259_900_000.0, 10_000_000.0), 10_000_000.0);
        assert_eq!(rotary_delta_hz(251_900_000.0, 0.0), 0.0);
    }

    #[test]
    fn build_payload_maps_status_marks_and_counts() {
        let mut radios = srs_client::disabled_radios();
        radios[2] = Radio::tuned(252_000_000.0, Modulation::FM);
        radios[2].encryption_key = Some(3);
        let status = srs_toc::Status {
            transmitting_radio: Some(2),
            receiving: std::array::from_fn(|slot| {
                if slot == 2 {
                    srs_toc::ReceiveMark {
                        at_ms: 49_900,
                        secondary: true,
                    }
                } else {
                    srs_toc::ReceiveMark::default()
                }
            }),
            ..srs_toc::Status::default()
        };
        let details = srs_toc::observation::SessionDetails {
            total_clients: 7,
            tuned_counts: std::array::from_fn(|slot| if slot == 2 { 5 } else { 0 }),
            ..srs_toc::observation::SessionDetails::default()
        };
        let payload = build_payload(&status, &radios, &details, Some(2), Some(4242), 50_000);
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["RadioInfo"]["unitId"], 4242);
        assert_eq!(value["RadioInfo"]["selected"], 2);
        assert_eq!(value["RadioSendingState"]["SendingOn"], 2);
        assert_eq!(value["RadioSendingState"]["IsEncrypted"], 1);
        assert_eq!(value["RadioReceivingState"][2]["IsSecondary"], true);
        assert_eq!(value["RadioReceivingState"][2]["IsReceiving"], true);
        assert_eq!(value["TunedClients"][2], 5);
        assert_eq!(value["ClientCountConnected"], 7);
    }

    #[tokio::test]
    async fn los_task_requests_and_merges_results() {
        use srs_toc::observation::{POLICY_KEYS, PeerPosition, SessionDetails};
        let peer_id = "BBBBBBBBBBBBBBBBBBBBBB".to_string();
        let listen = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let listen_addr = listen.local_addr().unwrap();
        let send = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Fake Lua request endpoint.
        let lua = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let lua_port = lua.local_addr().unwrap().port();
        let los_enabled_index = POLICY_KEYS
            .iter()
            .position(|key| *key == "LOS_ENABLED")
            .unwrap();
        let details = SessionDetails {
            policy: std::array::from_fn(|index| {
                if index == los_enabled_index {
                    Some(true)
                } else {
                    None
                }
            }),
            peer_positions: vec![
                PeerPosition {
                    id: peer_id.clone(),
                    position: Some([51.001, 0.002, 100.0]),
                },
                PeerPosition {
                    id: "CCCCCCCCCCCCCCCCCCCCCC".to_string(),
                    position: None,
                },
            ],
            ..SessionDetails::default()
        };
        let (details_tx, details_rx) = watch::channel(details);
        let (own_tx, own_rx) = watch::channel(Some([51.0, 0.001, 0.0]));
        let (los_tx, mut los_rx) = watch::channel(srs_toc::LosState::default());
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(los_task(
            LosEndpoints {
                listen,
                send,
                request_port: lua_port,
            },
            stop_rx,
            details_rx,
            own_rx,
            los_tx,
            Duration::from_millis(20),
        ));
        drop(details_tx);
        drop(own_tx);
        // The task asks Lua about the positioned peer only.
        let mut buffer = [0u8; 8192];
        let (count, _) = timeout(Duration::from_secs(2), lua.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        let request: serde_json::Value = serde_json::from_slice(&buffer[..count]).unwrap();
        assert_eq!(request.as_array().unwrap().len(), 1);
        assert_eq!(request[0]["id"], peer_id);
        assert_eq!(request[0]["lat"], 51.001);
        // Lua answers with half loss; the merged snapshot carries it.
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        responder
            .send_to(
                br#"[{"id":"BBBBBBBBBBBBBBBBBBBBBB","los":0.5}]"#,
                listen_addr,
            )
            .await
            .unwrap();
        let merged = timeout(Duration::from_secs(2), async {
            loop {
                let state = los_rx.borrow().clone();
                if state.speakers.iter().any(|(_, _, loss)| *loss == 0.5) {
                    break state;
                }
                los_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(merged.own, Some([51.0, 0.001, 0.0]));
        assert_eq!(merged.speakers.len(), 2, "positionless peer still listed");
        assert!(merged.speakers.iter().any(|(_, pos, _)| pos.is_none()));
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
    }
}
