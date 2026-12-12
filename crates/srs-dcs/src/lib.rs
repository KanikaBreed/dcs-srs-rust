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

use serde::Deserialize;
use srs_client::{RADIO_COUNT, Radio};
use srs_protocol::voice::Modulation;

/// Upstream default Lua→client radio-state port (`DCSIncomingUDP`).
pub const DCS_INCOMING_PORT: u16 = 9084;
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
}

#[derive(Deserialize)]
struct PlayerRadioInfo {
    #[serde(default)]
    radios: Vec<CockpitRadio>,
    #[serde(default)]
    selected: Option<i64>,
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
    Some(CockpitState { radios, selected })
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
                 "retransmit": true, "IntercomUnitId": 100000042}
            ],
            "selected": 2,
            "unitId": 100000001,
            "capabilities": {"dcsPtt": true, "dcsRadioSwitch": true},
            "name": "Pilot"
        })
        .to_string()
    }

    #[test]
    fn parses_and_converts_stock_shape() {
        let state = parse_player_radio_info(canned().as_bytes()).unwrap();
        assert_eq!(state.selected, Some(2));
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
