#![forbid(unsafe_code)]
//! DCS World Lua Export loopback schemas (phase 1: cockpit radio state
//! in) and conversion to this client's radio model.
//!
//! Field names and semantics follow upstream SRS at
//! `d01f540ce5e363e9ac841775c8f7e2253138cd81`
//! (`DCS-SR-Client/Network/DCS/Models/DCSState/DCSPlayerRadioInfo.cs`
//! and `DCSRadio.cs`, Ciribob and contributors, GPLv3), inspected from
//! the clean reference checkout. This is a schema subset written for
//! this client: unknown fields are tolerated (stock Lua sends many
//! local-only fields), structurally invalid payloads are rejected
//! whole, and per-slot nonsense degrades that slot to disabled rather
//! than poisoning the rest of the snapshot. No sockets live here.

use serde::{Deserialize, Serialize};
use srs_client::{RADIO_COUNT, Radio};
use srs_protocol::voice::Modulation;

/// Upstream default Lua→client radio-state port (`DCSIncomingUDP`).
pub const DCS_INCOMING_PORT: u16 = 9084;
/// Upstream client→Lua combined-state port (`OutgoingDCSUDPInfo`).
pub const DCS_OUTGOING_PORT: u16 = 7080;
/// Upstream client→flight-panels port (`OutgoingDCSUDPOther`); the
/// same payload is sent to both destinations.
pub const DCS_OUTGOING_OTHER_PORT: u16 = 7082;
/// Upstream external command listener port (`CommandListenerUDP`).
pub const DCS_COMMAND_PORT: u16 = 9040;
/// Upstream Game GUI identity port (`DCSIncomingGameGUIUDP`).
pub const DCS_GAME_GUI_PORT: u16 = 5068;
/// Upstream auto-connect suggestion port (`DCSAutoConnectUDP`).
pub const DCS_AUTO_CONNECT_PORT: u16 = 5069;
/// Datagrams larger than this are dropped before parsing. Stock Lua
/// radio-state JSON is a few KiB; 64 KiB is generous headroom that
/// still bounds parse work per datagram.
pub const MAX_DATAGRAM_BYTES: usize = 64 * 1024;
/// Upstream always sends 11 slots (intercom + 10 radios); more is a
/// protocol error, fewer are padded with disabled slots.
const MAX_RADIOS: usize = RADIO_COUNT;

/// One validated cockpit snapshot, ready to apply through the
/// session's existing validated edit path.
#[derive(Clone, PartialEq)]
pub struct CockpitState {
    pub radios: [Radio; RADIO_COUNT],
    /// Selected slot as last reported by the cockpit (1..=10), when the
    /// cockpit reports a usable selection.
    pub selected: Option<usize>,
    /// Cockpit unit id as reported by Lua (`unitId`), echoed back in
    /// outbound combined state like upstream.
    pub unit_id: Option<u32>,
    /// Cockpit mic switch pressed, as reported by Lua (`ptt`). The
    /// transmitting radio is the cockpit-selected one (upstream
    /// semantics).
    pub ptt: bool,
    /// Aircraft capability from Lua (`capabilities.intercomHotMic`):
    /// the airframe has a pilot-activated ICS hot microphone
    /// (Gazelle-style). When set, voice-detected audio transmits on
    /// the intercom radio while no PTT is held and another radio is
    /// selected (upstream `PTTPressed` hot-mic branch).
    pub intercom_hot_mic: bool,
    /// Own cockpit position `[lat, lng, alt]`, only when Lua reports
    /// a valid one (upstream `IsValid`: both coordinates nonzero).
    pub position: Option<[f64; 3]>,
    /// Own cockpit ambient level/type as reported by Lua
    /// (`ambient`), echoed to peers in our client state like
    /// upstream; `None` when Lua reports no usable ambient.
    pub ambient: Option<Ambient>,
    /// Own transponder state as reported by Lua (`iff`), echoed to
    /// peers in our client state like upstream; `None` when Lua
    /// reports no usable transponder block.
    pub iff: Option<srs_client::TransponderState>,
    /// Radio-switch control as reported by Lua (`control`):
    /// 0 = HOTAS (upstream default when absent), 1 = IN_COCKPIT;
    /// unknown values normalize to -1 (never HOTAS). Channel
    /// up/down commands gate on HOTAS like upstream.
    pub control: i32,
    /// Per-slot expansion flags as reported by Lua (`expansion`):
    /// expansion radios are dropped at apply time unless the
    /// server allows expansion and the user has not disabled it
    /// (upstream `DCSRadioSyncHandler` gate).
    pub expansion: [bool; RADIO_COUNT],
    /// Effective global simultaneous-transmission toggle:
    /// upstream sets it (under EXTERNAL_DCS_CONTROL) when any
    /// Lua-reported radio carries `simul`. Under internal SRS
    /// control there is no AWACS panel modeled here, so it stays
    /// off and Lua `simul` flags are dropped (documented).
    pub simultaneous_transmission: bool,
}

/// Cockpit ambient level/type (upstream `Ambient` on
/// `DCSPlayerRadioInfo`): volume 0..=1 plus an opaque type tag the
/// aircraft Lua uses to select its ambient sound set.
#[derive(Clone, Debug, PartialEq)]
pub struct Ambient {
    pub vol: f32,
    pub ab_type: String,
}

#[derive(Deserialize)]
struct PlayerRadioInfo {
    #[serde(default)]
    radios: Vec<CockpitRadio>,
    #[serde(default)]
    selected: Option<i64>,
    #[serde(default, rename = "unitId")]
    unit_id: Option<i64>,
    #[serde(default)]
    ptt: bool,
    #[serde(default, rename = "latLng")]
    lat_lng: Option<LatLng>,
    #[serde(default)]
    capabilities: Option<CapabilitiesIn>,
    #[serde(default)]
    ambient: Option<AmbientIn>,
    #[serde(default, rename = "simultaneousTransmissionControl")]
    simultaneous_transmission_control: Option<i64>,
    #[serde(default)]
    control: Option<i64>,
    #[serde(default)]
    iff: Option<TransponderIn>,
}
#[derive(Deserialize)]
struct TransponderIn {
    #[serde(default)]
    control: Option<i64>,
    #[serde(default)]
    mic: Option<i64>,
    #[serde(default)]
    mode1: Option<i64>,
    #[serde(default)]
    mode2: Option<i64>,
    #[serde(default)]
    mode3: Option<i64>,
    #[serde(default, rename = "mode4")]
    mode4: bool,
    #[serde(default)]
    status: Option<i64>,
}
#[derive(Deserialize)]
struct AmbientIn {
    #[serde(default)]
    vol: Option<f64>,
    #[serde(default, rename = "abType")]
    ab_type: Option<String>,
}
#[derive(Deserialize)]
struct CapabilitiesIn {
    #[serde(default, rename = "intercomHotMic")]
    intercom_hot_mic: bool,
}
#[derive(Deserialize)]
struct LatLng {
    #[serde(default)]
    lat: Option<f64>,
    #[serde(default)]
    lng: Option<f64>,
    #[serde(default)]
    alt: Option<f64>,
}

#[derive(Deserialize)]
struct CockpitRadio {
    #[serde(default)]
    freq: Option<f64>,
    #[serde(default, rename = "secFreq")]
    sec_freq: Option<f64>,
    #[serde(default)]
    modulation: Option<i64>,
    #[serde(default)]
    enc: bool,
    #[serde(default, rename = "encKey")]
    enc_key: Option<u32>,
    #[serde(default)]
    retransmit: bool,
    #[serde(default)]
    expansion: bool,
    #[serde(default)]
    simul: bool,
    #[serde(default, rename = "rxOnly")]
    rx_only: bool,
    #[serde(default, rename = "IntercomUnitId")]
    intercom_unit_id: Option<u32>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

/// Sanitize a cockpit-provided label for radio name/model storage:
/// drop control characters and cap at 128 bytes on a char boundary
/// (the session validator requires ≤128 bytes).
fn clean_label(value: Option<String>) -> String {
    let mut out = String::new();
    for character in value.unwrap_or_default().chars() {
        if character.is_control() {
            continue;
        }
        if out.len() + character.len_utf8() > 128 {
            break;
        }
        out.push(character);
    }
    out
}

fn convert_radio(raw: &CockpitRadio) -> Radio {
    let modulation = raw
        .modulation
        .and_then(|value| u8::try_from(value).ok())
        .map(Modulation)
        .filter(|m| m.0 <= 7)
        .unwrap_or(Modulation::DISABLED);
    let frequency_hz = raw.freq.filter(|hz| hz.is_finite() && *hz > 10_000.0);
    let Some(frequency_hz) = frequency_hz else {
        return Radio::default();
    };
    if modulation == Modulation::DISABLED {
        return Radio::default();
    }
    let guard_hz = raw
        .sec_freq
        .filter(|hz| hz.is_finite() && *hz > 10_000.0)
        .unwrap_or(1.0);
    // Cockpit key 0 with enc on is malformed-ish; reception matching
    // treats None-key and key-0 identically, so only real keys map.
    let encryption_key = (raw.enc && raw.enc_key.is_some_and(|key| (1..=255).contains(&key)))
        .then(|| raw.enc_key.unwrap_or(0) as u8);
    Radio {
        frequency_hz,
        guard_hz,
        modulation,
        encryption_key,
        retransmit: raw.retransmit,
        simul: raw.simul,
        rx_only: raw.rx_only,
        intercom_unit_id: raw.intercom_unit_id.unwrap_or(0),
        name: clean_label(raw.name.clone()),
        model: clean_label(raw.model.clone()),
    }
}

/// Parse one Lua radio-state datagram. Returns `None` for oversized,
/// malformed or structurally implausible payloads (caller drops and
/// keeps the previous state).
pub fn parse_player_radio_info(bytes: &[u8]) -> Option<CockpitState> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM_BYTES {
        return None;
    }
    let info: PlayerRadioInfo = serde_json::from_slice(bytes).ok()?;
    if info.radios.len() > MAX_RADIOS {
        return None;
    }
    let mut radios = srs_client::disabled_radios();
    for (slot, raw) in info.radios.iter().enumerate() {
        radios[slot] = convert_radio(raw);
    }
    let selected = info
        .selected
        .and_then(|value| usize::try_from(value).ok())
        .filter(|slot| (1..RADIO_COUNT).contains(slot));
    let unit_id = info
        .unit_id
        .and_then(|value| u32::try_from(value).ok())
        .filter(|id| *id > 0);
    let position = info.lat_lng.and_then(|lat_lng| {
        let candidate = [lat_lng.lat?, lat_lng.lng?, lat_lng.alt.unwrap_or(0.0)];
        srs_core::position_valid(candidate).then_some(candidate)
    });
    // Simultaneous toggle resolution mirrors upstream
    // DCSRadioSyncHandler: only EXTERNAL_DCS_CONTROL (0, the
    // default) copies Lua simul flags and derives the global
    // toggle from any flagged radio; internal control keeps
    // simul off here (no AWACS panel is modeled standalone).
    let external_simul = info.simultaneous_transmission_control.unwrap_or(0) == 0;
    let simultaneous_transmission = external_simul && info.radios.iter().any(|radio| radio.simul);
    if !external_simul {
        for radio in &mut radios {
            radio.simul = false;
        }
    }
    // Transponder passthrough: fields validate as a block (any
    // out-of-range value drops it, like ambient); missing fields
    // take upstream defaults (control disabled, codes off).
    let iff = info.iff.and_then(|raw| {
        let candidate = srs_client::TransponderState {
            control: u8::try_from(raw.control.unwrap_or(2)).ok()?,
            mic: i16::try_from(raw.mic.unwrap_or(-1)).ok()?,
            mode1: i16::try_from(raw.mode1.unwrap_or(-1)).ok()?,
            mode2: i16::try_from(raw.mode2.unwrap_or(-1)).ok()?,
            mode3: i16::try_from(raw.mode3.unwrap_or(-1)).ok()?,
            mode4: raw.mode4,
            status: u8::try_from(raw.status.unwrap_or(0)).ok()?,
        };
        candidate.valid().then_some(candidate)
    });
    let ambient = info.ambient.and_then(|ambient| {
        let vol = ambient.vol.filter(|v| v.is_finite())?;
        Some(Ambient {
            vol: (vol as f32).clamp(0.0, 1.0),
            ab_type: clean_label(ambient.ab_type).chars().take(64).collect(),
        })
    });
    Some(CockpitState {
        radios,
        selected,
        unit_id,
        ptt: info.ptt,
        intercom_hot_mic: info.capabilities.is_some_and(|c| c.intercom_hot_mic),
        position,
        ambient,
        iff,
        expansion: std::array::from_fn(|slot| {
            info.radios.get(slot).is_some_and(|raw| raw.expansion)
        }),
        simultaneous_transmission,
        // Upstream default is HOTAS (0); unrepresentable values
        // normalize to -1 so they never pass the HOTAS gate.
        control: match info.control {
            None => 0,
            Some(value) => i32::try_from(value).unwrap_or(-1),
        },
    })
}

/// One radio's last decoded reception (Unix-epoch millis; 0 = never).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReceivingMark {
    pub at_ms: u64,
    pub secondary: bool,
}

/// Inputs for one outbound combined-state payload.
pub struct CombinedInput<'a> {
    pub radios: &'a [Radio; RADIO_COUNT],
    pub selected: Option<usize>,
    pub unit_id: u32,
    /// Currently transmitting `(slot, encrypted)`.
    pub sending: Option<(usize, bool)>,
    pub receiving: &'a [ReceivingMark; RADIO_COUNT],
    pub tuned_counts: [i32; RADIO_COUNT],
    pub client_count: i32,
    pub now_ms: u64,
}

#[derive(Serialize)]
struct CombinedStateOut {
    #[serde(rename = "RadioInfo")]
    radio_info: RadioInfoOut,
    #[serde(rename = "RadioSendingState")]
    sending: SendingOut,
    #[serde(rename = "RadioReceivingState")]
    receiving: Vec<ReceivingOut>,
    #[serde(rename = "ClientCountConnected")]
    client_count: i32,
    #[serde(rename = "TunedClients")]
    tuned_clients: [i32; RADIO_COUNT],
}
#[derive(Serialize)]
struct RadioInfoOut {
    radios: Vec<RadioOut>,
    selected: i32,
    #[serde(rename = "unitId")]
    unit_id: u32,
}
#[derive(Serialize)]
struct RadioOut {
    freq: f64,
    #[serde(rename = "secFreq")]
    sec_freq: f64,
    modulation: u8,
    enc: bool,
    #[serde(rename = "encKey")]
    enc_key: u8,
    retransmit: bool,
    #[serde(rename = "IntercomUnitId")]
    intercom_unit_id: u32,
    name: String,
    model: String,
}
#[derive(Serialize)]
struct SendingOut {
    #[serde(rename = "IsSending")]
    is_sending: bool,
    #[serde(rename = "SendingOn")]
    sending_on: i32,
    #[serde(rename = "IsEncrypted")]
    is_encrypted: i32,
}
#[derive(Serialize)]
struct ReceivingOut {
    #[serde(rename = "LastReceivedAt")]
    last_received_at: u64,
    #[serde(rename = "IsSecondary")]
    is_secondary: bool,
    #[serde(rename = "IsSimultaneous")]
    is_simultaneous: bool,
    #[serde(rename = "ReceivedOn")]
    received_on: i32,
    #[serde(rename = "SentBy")]
    sent_by: String,
    #[serde(rename = "PlayedEndOfTransmission")]
    played_end: bool,
    #[serde(rename = "IsReceiving")]
    is_receiving: bool,
}

/// Serialize one upstream-shaped `CombinedRadioState` JSON line
/// (trailing newline included, as upstream sends). Field names match
/// desktop `UDPClientAudioProcessor`/Lua expectations at `d01f540c`.
/// Approximations vs upstream, documented: `IsSimultaneous` marks
/// radios sharing the latest reception tick (upstream sets it per
/// multi-priority packet), `PlayedEndOfTransmission` is always false
/// (our synthesized tones are not tracked here), `SentBy` is empty
/// (transmitter-name policy projection happens in the desktop layer,
/// not in this phase), and timestamps are Unix millis rather than
/// .NET ticks (Lua treats them opaquely apart from `IsReceiving`,
/// which we compute with upstream's 350 ms window).
pub fn serialize_combined(input: &CombinedInput<'_>) -> String {
    let latest = input
        .receiving
        .iter()
        .map(|mark| mark.at_ms)
        .max()
        .unwrap_or(0);
    let simultaneous = latest > 0
        && input
            .receiving
            .iter()
            .filter(|mark| mark.at_ms == latest)
            .count()
            > 1;
    let state = CombinedStateOut {
        radio_info: RadioInfoOut {
            radios: input
                .radios
                .iter()
                .map(|radio| RadioOut {
                    freq: radio.frequency_hz,
                    sec_freq: radio.guard_hz,
                    modulation: radio.modulation.0,
                    enc: radio.encryption_key.is_some(),
                    enc_key: radio.encryption_key.unwrap_or(0),
                    retransmit: radio.retransmit,
                    intercom_unit_id: radio.intercom_unit_id,
                    name: radio.name.clone(),
                    model: radio.model.clone(),
                })
                .collect(),
            selected: input.selected.map_or(-1, |slot| slot as i32),
            unit_id: input.unit_id,
        },
        sending: SendingOut {
            is_sending: input.sending.is_some(),
            sending_on: input.sending.map_or(-1, |(slot, _)| slot as i32),
            is_encrypted: i32::from(input.sending.is_some_and(|(_, encrypted)| encrypted)),
        },
        receiving: input
            .receiving
            .iter()
            .enumerate()
            .map(|(slot, mark)| ReceivingOut {
                last_received_at: mark.at_ms,
                is_secondary: mark.secondary,
                is_simultaneous: simultaneous && mark.at_ms == latest && latest > 0,
                received_on: slot as i32,
                sent_by: String::new(),
                played_end: false,
                is_receiving: mark.at_ms > 0 && input.now_ms.saturating_sub(mark.at_ms) < 350,
            })
            .collect(),
        client_count: input.client_count,
        tuned_clients: input.tuned_counts,
    };
    let mut payload = serde_json::to_string(&state).unwrap_or_default();
    payload.push('\n');
    payload
}

/// Upstream client→Lua LOS request port (`DCSLOSOutgoingUDP`).
pub const DCS_LOS_REQUEST_PORT: u16 = 9086;
/// Upstream Lua→client LOS result port (`DCSLOSIncomingUDP`).
pub const DCS_LOS_RESULT_PORT: u16 = 9085;
/// Maximum peers per LOS request datagram (upstream chunks at 10 to
/// stay below UDP size limits).
pub const LOS_REQUEST_CHUNK: usize = 10;
/// Maximum accepted LOS result entries per datagram.
pub const MAX_LOS_RESULTS: usize = 512;

/// One peer to check line-of-sight against: roster id plus validated
/// `[lat, lng, alt]`.
#[derive(Clone, Debug, PartialEq)]
pub struct LosPeer {
    pub id: String,
    pub position: [f64; 3],
}
#[derive(Serialize)]
struct LosRequestOut<'a> {
    id: &'a str,
    lat: f64,
    lng: f64,
    alt: f64,
}
/// Serialize LOS requests as upstream-shaped JSON arrays (≤10 peers
/// each, newline-terminated), one string per datagram.
pub fn serialize_los_requests(peers: &[LosPeer]) -> Vec<String> {
    peers
        .chunks(LOS_REQUEST_CHUNK)
        .map(|chunk| {
            let requests: Vec<LosRequestOut<'_>> = chunk
                .iter()
                .map(|peer| LosRequestOut {
                    id: &peer.id,
                    lat: peer.position[0],
                    lng: peer.position[1],
                    alt: peer.position[2],
                })
                .collect();
            let mut payload = serde_json::to_string(&requests).unwrap_or_default();
            payload.push('\n');
            payload
        })
        .collect()
}
#[derive(Deserialize)]
struct LosResultIn {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    los: Option<f32>,
}
/// Parse one LOS result datagram (`[{id, los}, ...]`). Entries with
/// missing/non-finite loss are dropped; finite loss is clamped to
/// 0.0..=1.0. Returns `(id, clamped_loss)` pairs, bounded.
pub fn parse_los_results(bytes: &[u8]) -> Vec<(String, f32)> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM_BYTES {
        return Vec::new();
    }
    let results: Vec<LosResultIn> = match serde_json::from_slice(bytes) {
        Ok(results) => results,
        Err(_) => return Vec::new(),
    };
    results
        .into_iter()
        .take(MAX_LOS_RESULTS)
        .filter_map(|entry| {
            let id = entry.id?;
            let los = entry.los.filter(|value| value.is_finite())?;
            Some((id, los.clamp(0.0, 1.0)))
        })
        .collect()
}

/// External interface commands (upstream `UDPInterfaceCommand` at
/// `d01f540c`). Numeric values are the upstream wire enum ordinals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpCommand {
    FrequencyDelta,
    ActiveRadio,
    ToggleGuard,
    ChannelUp,
    ChannelDown,
    SetVolume,
    TransponderPower,
    TransponderM1,
    TransponderM3,
    TransponderM4,
    TransponderIdent,
    Guard,
    FrequencySet,
    TransponderM2,
    ToggleRetransmit,
    Retransmit,
    ToggleGlobalSimultaneous,
    GlobalSimultaneous,
    ToggleSimultaneous,
    Simultaneous,
    IntercomChannel,
    Unknown(i64),
}
impl UdpCommand {
    fn from_wire(value: i64) -> Self {
        match value {
            0 => Self::FrequencyDelta,
            1 => Self::ActiveRadio,
            2 => Self::ToggleGuard,
            3 => Self::ChannelUp,
            4 => Self::ChannelDown,
            5 => Self::SetVolume,
            6 => Self::TransponderPower,
            7 => Self::TransponderM1,
            8 => Self::TransponderM3,
            9 => Self::TransponderM4,
            10 => Self::TransponderIdent,
            11 => Self::Guard,
            12 => Self::FrequencySet,
            13 => Self::TransponderM2,
            14 => Self::ToggleRetransmit,
            15 => Self::Retransmit,
            16 => Self::ToggleGlobalSimultaneous,
            17 => Self::GlobalSimultaneous,
            18 => Self::ToggleSimultaneous,
            19 => Self::Simultaneous,
            20 => Self::IntercomChannel,
            other => Self::Unknown(other),
        }
    }
}
/// One parsed external command. `frequency` is in MHz (upstream
/// `RadioHelper` multiplies by 1e6); `volume` is a 0..1 slider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InterfaceCommand {
    pub radio_id: i64,
    pub frequency: f64,
    pub command: UdpCommand,
    pub volume: f64,
    pub enabled: bool,
    pub code: i64,
}
#[derive(Deserialize)]
struct InterfaceCommandIn {
    #[serde(default, rename = "RadioId", alias = "radioId")]
    radio_id: Option<i64>,
    #[serde(default, rename = "Frequency", alias = "frequency")]
    frequency: Option<f64>,
    #[serde(default, rename = "Command", alias = "command")]
    command: Option<i64>,
    #[serde(default, rename = "Volume", alias = "volume")]
    volume: Option<f64>,
    #[serde(default, rename = "Enabled", alias = "enabled")]
    enabled: Option<bool>,
    #[serde(default, rename = "Code", alias = "code")]
    code: Option<i64>,
}
/// Parse one external-command datagram (case-insensitive keys like
/// upstream). Oversized/malformed payloads and non-finite numeric
/// fields are rejected whole.
pub fn parse_interface_command(bytes: &[u8]) -> Option<InterfaceCommand> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM_BYTES {
        return None;
    }
    let raw: InterfaceCommandIn = serde_json::from_slice(bytes).ok()?;
    let frequency = raw.frequency.unwrap_or(0.0);
    let volume = raw.volume.unwrap_or(0.0);
    if !frequency.is_finite() || !volume.is_finite() {
        return None;
    }
    Some(InterfaceCommand {
        radio_id: raw.radio_id.unwrap_or(0),
        frequency,
        command: UdpCommand::from_wire(raw.command.unwrap_or(-1)),
        volume,
        enabled: raw.enabled.unwrap_or(false),
        code: raw.code.unwrap_or(0),
    })
}

#[derive(Deserialize)]
struct GameGuiIn {
    #[serde(default)]
    name: Option<String>,
}
/// Parse one Game GUI identity datagram (`DCSPlayerSideInfo` subset:
/// only `name` is consumed — coalition is server-assigned at login
/// and seat has no standalone wire equivalent, both ignored like
/// upstream's name-only copy). Returns the raw name bounded to 256
/// bytes; callers sanitize before applying.
pub fn parse_game_gui_name(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > MAX_DATAGRAM_BYTES {
        return None;
    }
    let parsed: GameGuiIn = serde_json::from_slice(bytes).ok()?;
    let name = parsed.name?;
    (name.len() <= 256).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canned() -> String {
        // Shape follows stock Lua output, including local-only fields
        // this client ignores (channel, volume, capabilities, ...).
        serde_json::json!({
            "radios": [
                {"name": "Intercom", "freq": 1, "modulation": 2, "volume": 0.8},
                {"name": "AN/ARC-186(V) AM", "freq": 251000000.0, "modulation": 0,
                 "secFreq": 243000000, "enc": true, "encKey": 7, "model": "arc186",
                 "channel": 3, "volume": 0.9, "freqMin": 225000000, "freqMax": 399975000},
                {"freq": 252000000, "modulation": 9, "secFreq": 1},
                {"freq": 0, "modulation": 0},
                {"freq": 305000000, "modulation": 1, "enc": false, "encKey": 0,
                 "retransmit": true, "simul": true, "rxOnly": true, "IntercomUnitId": 100000042}
            ],
            "selected": 2,
            "unitId": 100000001,
            "ptt": true,
            "capabilities": {"dcsPtt": true, "dcsRadioSwitch": true},
            "latLng": {"lat": 51.5, "lng": -0.12, "alt": 300},
            "name": "Pilot"
        })
        .to_string()
    }

    #[test]
    fn parses_intercom_hot_mic_capability() {
        let hot = br#"{"radios":[],"capabilities":{"intercomHotMic":true}}"#;
        let state = parse_player_radio_info(hot).unwrap();
        assert!(state.intercom_hot_mic, "Lua hot-mic capability parsed");
        let cold = br#"{"radios":[],"capabilities":{"dcsPtt":true}}"#;
        let state = parse_player_radio_info(cold).unwrap();
        assert!(!state.intercom_hot_mic, "other capabilities stay off");
        let bare = br#"{"radios":[]}"#;
        let state = parse_player_radio_info(bare).unwrap();
        assert!(!state.intercom_hot_mic, "no capabilities block stays off");
    }

    #[test]
    fn resolves_simultaneous_toggle_from_control_and_flags() {
        // Default control (absent = EXTERNAL_DCS_CONTROL 0): any
        // flagged radio turns the global toggle on, flags copied.
        let external = br#"{"radios":[{"freq":251000000,"modulation":0,"simul":true}]}"#;
        let state = parse_player_radio_info(external).unwrap();
        assert!(state.simultaneous_transmission);
        assert!(state.radios[0].simul);
        // Explicit external control, no flagged radios: off.
        let external_off =
            br#"{"radios":[{"freq":251000000,"modulation":0}],"simultaneousTransmissionControl":0}"#;
        let state = parse_player_radio_info(external_off).unwrap();
        assert!(!state.simultaneous_transmission);
        // Internal SRS controls (1): toggle off, Lua simul dropped.
        let internal = br#"{"radios":[{"freq":251000000,"modulation":0,"simul":true}],"simultaneousTransmissionControl":1}"#;
        let state = parse_player_radio_info(internal).unwrap();
        assert!(!state.simultaneous_transmission);
        assert!(!state.radios[0].simul, "internal control drops Lua simul");
        // Unknown control values behave as internal (upstream enum
        // comparison is exact).
        let unknown = br#"{"radios":[{"freq":251000000,"modulation":0,"simul":true}],"simultaneousTransmissionControl":7}"#;
        let state = parse_player_radio_info(unknown).unwrap();
        assert!(!state.simultaneous_transmission);
    }

    #[test]
    fn parses_transponder_block_with_validation() {
        let full = br#"{"radios":[],"iff":{"control":0,"mic":1,"mode1":51,"mode2":-1,"mode3":7700,"mode4":true,"status":1}}"#;
        let state = parse_player_radio_info(full).unwrap();
        assert_eq!(
            state.iff,
            Some(srs_client::TransponderState {
                control: 0,
                mic: 1,
                mode1: 51,
                mode2: -1,
                mode3: 7700,
                mode4: true,
                status: 1,
            })
        );
        // Missing fields take upstream defaults.
        let sparse = br#"{"radios":[],"iff":{"mode3":1200}}"#;
        let state = parse_player_radio_info(sparse).unwrap();
        assert_eq!(
            state.iff,
            Some(srs_client::TransponderState {
                mode3: 1200,
                ..srs_client::TransponderState::default()
            })
        );
        // Out-of-range values drop the whole block.
        for bad in [
            br#"{"radios":[],"iff":{"control":9}}"#.as_slice(),
            br#"{"radios":[],"iff":{"status":7}}"#.as_slice(),
            br#"{"radios":[],"iff":{"mic":42}}"#.as_slice(),
            br#"{"radios":[],"iff":{"mode1":500}}"#.as_slice(),
            br#"{"radios":[],"iff":{"mode3":99999}}"#.as_slice(),
        ] {
            let state = parse_player_radio_info(bad).unwrap();
            assert_eq!(state.iff, None, "invalid block dropped: {bad:?}");
        }
        let state = parse_player_radio_info(br#"{"radios":[]}"#).unwrap();
        assert_eq!(state.iff, None, "absent block stays None");
    }

    #[test]
    fn parses_ambient_level_and_type() {
        let state =
            parse_player_radio_info(br#"{"radios":[],"ambient":{"vol":0.5,"abType":"helo"}}"#)
                .unwrap();
        assert_eq!(
            state.ambient,
            Some(Ambient {
                vol: 0.5,
                ab_type: "helo".into()
            })
        );
        // Out-of-range volume clamps; non-finite drops the block.
        let state = parse_player_radio_info(br#"{"radios":[],"ambient":{"vol":7.5,"abType":"x"}}"#)
            .unwrap();
        assert_eq!(state.ambient.unwrap().vol, 1.0);
        let state = parse_player_radio_info(br#"{"radios":[],"ambient":{"abType":"x"}}"#).unwrap();
        assert_eq!(state.ambient, None, "missing vol drops ambient");
        let state = parse_player_radio_info(br#"{"radios":[]}"#).unwrap();
        assert_eq!(state.ambient, None, "absent ambient stays None");
        // Type tags are bounded.
        let long = format!(
            r#"{{"radios":[],"ambient":{{"vol":0.25,"abType":"{}"}}}}"#,
            "y".repeat(200)
        );
        let state = parse_player_radio_info(long.as_bytes()).unwrap();
        assert_eq!(state.ambient.unwrap().ab_type.chars().count(), 64);
    }

    #[test]
    fn parses_and_converts_stock_shape() {
        let state = parse_player_radio_info(canned().as_bytes()).unwrap();
        assert_eq!(state.selected, Some(2));
        assert_eq!(state.unit_id, Some(100_000_001));
        assert!(state.ptt, "cockpit mic switch reported pressed");
        assert_eq!(state.control, 0, "absent control defaults HOTAS");
        let expanded = parse_player_radio_info(
            br#"{"radios":[{"freq":1,"modulation":2},{"freq":252000000,"modulation":0,"expansion":true}]}"#
                .as_slice(),
        )
        .unwrap();
        assert!(expanded.expansion[1] && !expanded.expansion[0]);
        let cockpit = parse_player_radio_info(br#"{"radios":[],"control":1}"#.as_slice()).unwrap();
        assert_eq!(cockpit.control, 1, "IN_COCKPIT reported by Lua");
        assert!(
            !state.intercom_hot_mic,
            "absent hot-mic capability defaults off"
        );
        assert_eq!(state.position, Some([51.5, -0.12, 300.0]));
        // Slot 0 freq 1 Hz is below the usable band: disabled.
        assert_eq!(state.radios[0].modulation, Modulation::DISABLED);
        let radio = &state.radios[1];
        assert_eq!(radio.frequency_hz, 251_000_000.0);
        assert_eq!(radio.modulation, Modulation::AM);
        assert_eq!(radio.guard_hz, 243_000_000.0);
        assert_eq!(radio.encryption_key, Some(7));
        assert_eq!(radio.name, "AN/ARC-186(V) AM");
        assert_eq!(radio.model, "arc186");
        // Unknown modulation value disables only that slot.
        assert_eq!(state.radios[2].modulation, Modulation::DISABLED);
        assert_eq!(state.radios[2].frequency_hz, 1.0);
        assert_eq!(state.radios[3].modulation, Modulation::DISABLED);
        let fm = &state.radios[4];
        assert_eq!(fm.modulation, Modulation::FM);
        assert_eq!(fm.encryption_key, None);
        assert!(fm.retransmit);
        assert!(fm.simul, "Lua simul flag parsed");
        assert!(fm.rx_only, "Lua rxOnly flag parsed");
        assert_eq!(fm.intercom_unit_id, 100_000_042);
        // Trailing slots pad disabled.
        assert_eq!(state.radios[10].modulation, Modulation::DISABLED);
    }

    #[test]
    fn rejects_malformed_oversized_and_implausible_payloads() {
        assert!(parse_player_radio_info(b"").is_none());
        assert!(parse_player_radio_info(b"not json").is_none());
        assert!(parse_player_radio_info(b"[1,2,3]").is_none());
        let oversized = vec![b'x'; MAX_DATAGRAM_BYTES + 1];
        assert!(parse_player_radio_info(&oversized).is_none());
        let many = serde_json::json!({
            "radios": (0..12).map(|_| serde_json::json!({"freq": 251000000, "modulation": 0})).collect::<Vec<_>>(),
            "selected": 1
        })
        .to_string();
        assert!(parse_player_radio_info(many.as_bytes()).is_none());
        // Selected outside 1..=10 is dropped, radios still apply.
        let weird = serde_json::json!({
            "radios": [{"freq": 251000000, "modulation": 0}],
            "selected": 0
        })
        .to_string();
        let state = parse_player_radio_info(weird.as_bytes()).unwrap();
        assert_eq!(state.selected, None);
    }

    #[test]
    fn serializes_combined_state_with_upstream_field_names() {
        let mut radios = srs_client::disabled_radios();
        radios[1] = Radio {
            frequency_hz: 251_000_000.0,
            encryption_key: Some(7),
            name: "VHF".into(),
            ..Radio::default()
        };
        radios[1].modulation = Modulation::AM;
        let mut receiving = [ReceivingMark::default(); RADIO_COUNT];
        receiving[1] = ReceivingMark {
            at_ms: 10_000,
            secondary: true,
        };
        receiving[2] = ReceivingMark {
            at_ms: 10_000,
            secondary: false,
        };
        receiving[3] = ReceivingMark {
            at_ms: 9_000,
            secondary: false,
        };
        let payload = serialize_combined(&CombinedInput {
            radios: &radios,
            selected: Some(1),
            unit_id: 100_000_009,
            sending: Some((1, true)),
            receiving: &receiving,
            tuned_counts: [0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            client_count: 4,
            now_ms: 10_200,
        });
        assert!(payload.ends_with('\n'));
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        let info = &value["RadioInfo"];
        assert_eq!(info["selected"], 1);
        assert_eq!(info["unitId"], 100_000_009);
        assert_eq!(info["radios"][1]["freq"], 251_000_000.0);
        assert_eq!(info["radios"][1]["modulation"], 0);
        assert_eq!(info["radios"][1]["enc"], true);
        assert_eq!(info["radios"][1]["encKey"], 7);
        assert_eq!(info["radios"][1]["name"], "VHF");
        let sending = &value["RadioSendingState"];
        assert_eq!(sending["IsSending"], true);
        assert_eq!(sending["SendingOn"], 1);
        assert_eq!(sending["IsEncrypted"], 1);
        let receiving_json = value["RadioReceivingState"].as_array().unwrap();
        assert_eq!(receiving.len(), RADIO_COUNT);
        assert_eq!(receiving_json[1]["LastReceivedAt"], 10_000);
        assert_eq!(receiving_json[1]["IsSecondary"], true);
        assert_eq!(
            receiving_json[1]["IsReceiving"], true,
            "200 ms ago is within 350 ms"
        );
        assert_eq!(
            receiving_json[1]["IsSimultaneous"], true,
            "slots 1+2 share the latest tick"
        );
        assert_eq!(
            receiving_json[3]["IsReceiving"], false,
            "1200 ms ago is stale"
        );
        assert_eq!(receiving_json[3]["IsSimultaneous"], false);
        assert_eq!(value["TunedClients"][1], 3);
        assert_eq!(value["ClientCountConnected"], 4);
        // Idle sending state serializes as -1/0.
        let idle = serialize_combined(&CombinedInput {
            radios: &radios,
            selected: None,
            unit_id: 0,
            sending: None,
            receiving: &receiving,
            tuned_counts: [0; RADIO_COUNT],
            client_count: 0,
            now_ms: 20_000,
        });
        let value: serde_json::Value = serde_json::from_str(&idle).unwrap();
        assert_eq!(value["RadioSendingState"]["IsSending"], false);
        assert_eq!(value["RadioSendingState"]["SendingOn"], -1);
        assert_eq!(value["RadioSendingState"]["IsEncrypted"], 0);
        assert_eq!(value["RadioReceivingState"][1]["IsReceiving"], false);
    }
    #[test]
    fn los_schemas_chunk_clamp_and_bound() {
        let peers: Vec<LosPeer> = (0..23)
            .map(|i| LosPeer {
                id: format!("peer-{i}"),
                position: [51.0 + i as f64, 0.5, 100.0],
            })
            .collect();
        let chunks = serialize_los_requests(&peers);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|chunk| chunk.ends_with('\n')));
        let first: serde_json::Value = serde_json::from_str(&chunks[0]).unwrap();
        assert_eq!(first.as_array().unwrap().len(), 10);
        assert_eq!(first[0]["id"], "peer-0");
        assert_eq!(first[0]["lat"], 51.0);
        assert_eq!(first[0]["lng"], 0.5);
        assert_eq!(first[0]["alt"], 100.0);
        assert_eq!(serialize_los_requests(&[]).len(), 0);
        // Results: finite values clamp, junk entries drop, bound holds.
        let results = parse_los_results(
            br#"[{"id":"a","los":0.25},{"id":"b","los":1.7},{"id":"c","los":-0.5},{"id":"d"},{"los":0.5},{"id":"e","los":null}]"#,
        );
        assert_eq!(
            results,
            vec![
                ("a".to_string(), 0.25),
                ("b".to_string(), 1.0),
                ("c".to_string(), 0.0)
            ]
        );
        assert!(parse_los_results(b"not json").is_empty());
        assert!(parse_los_results(&[]).is_empty());
        let oversized = vec![b'x'; MAX_DATAGRAM_BYTES + 1];
        assert!(parse_los_results(&oversized).is_empty());
        // Invalid own positions never parse as Some.
        for payload in [
            r#"{"radios":[],"latLng":{"lat":0,"lng":1,"alt":0}}"#,
            r#"{"radios":[],"latLng":{"lat":51.5}}"#,
            r#"{"radios":[]}"#,
        ] {
            assert_eq!(
                parse_player_radio_info(payload.as_bytes())
                    .unwrap()
                    .position,
                None
            );
        }
    }
    #[test]
    fn game_gui_names_parse_bounded() {
        assert_eq!(
            parse_game_gui_name(br#"{"name":"Viper 1-1","side":2,"seat":0}"#),
            Some("Viper 1-1".to_string())
        );
        assert_eq!(parse_game_gui_name(br#"{"side":2}"#), None);
        assert_eq!(parse_game_gui_name(b"garbage"), None);
        let long = format!(r#"{{"name":"{}"}}"#, "x".repeat(300));
        assert_eq!(parse_game_gui_name(long.as_bytes()), None);
    }
    #[test]
    fn interface_commands_parse_case_insensitively_and_bound() {
        let pascal = parse_interface_command(
            br#"{"RadioId":2,"Frequency":251.5,"Command":12,"Volume":0.5,"Enabled":true,"Code":7}"#,
        )
        .unwrap();
        assert_eq!(pascal.radio_id, 2);
        assert_eq!(pascal.frequency, 251.5);
        assert_eq!(pascal.command, UdpCommand::FrequencySet);
        assert_eq!(pascal.volume, 0.5);
        assert!(pascal.enabled);
        assert_eq!(pascal.code, 7);
        let lower =
            parse_interface_command(br#"{"radioId":1,"command":0,"frequency":-0.25}"#).unwrap();
        assert_eq!(lower.command, UdpCommand::FrequencyDelta);
        assert_eq!(lower.frequency, -0.25);
        assert!(!lower.enabled);
        let unknown = parse_interface_command(br#"{"Command":99}"#).unwrap();
        assert_eq!(unknown.command, UdpCommand::Unknown(99));
        assert_eq!(
            parse_interface_command(b"{}").unwrap().command,
            UdpCommand::Unknown(-1)
        );
        assert_eq!(parse_interface_command(b"garbage"), None);
        assert_eq!(parse_interface_command(b""), None);
        let oversized = vec![b'x'; MAX_DATAGRAM_BYTES + 1];
        assert_eq!(parse_interface_command(&oversized), None);
        assert_eq!(parse_interface_command(br#"{"Frequency":1e400}"#), None);
    }
    #[test]
    fn sanitizes_labels_and_key_zero() {
        let payload = serde_json::json!({
            "radios": [{
                "freq": 251000000, "modulation": 0, "enc": true, "encKey": 0,
                "name": "Bad\u{1}Name\nWith\tControls", "model": "x".repeat(200)
            }],
            "selected": 11
        })
        .to_string();
        let state = parse_player_radio_info(payload.as_bytes()).unwrap();
        assert_eq!(state.selected, None, "slot 11 does not exist");
        assert_eq!(state.radios[0].name, "BadNameWithControls");
        assert_eq!(state.radios[0].model.len(), 128);
        assert_eq!(
            state.radios[0].encryption_key, None,
            "key 0 with enc on maps to no key"
        );
    }
}
