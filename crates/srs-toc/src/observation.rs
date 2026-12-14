//! Bounded display data derived only from the server-visible session snapshot.
use srs_client::{Coalition, Session, State};

pub const DISPLAY_CLIENT_LIMIT: usize = 256;
pub const POLICY_KEYS: [&str; 15] = [
    "COALITION_AUDIO_SECURITY",
    "SPECTATORS_AUDIO_DISABLED",
    "LOS_ENABLED",
    "DISTANCE_ENABLED",
    "IRL_RADIO_TX",
    "IRL_RADIO_RX_INTERFERENCE",
    "RADIO_EXPANSION",
    "EXTERNAL_AWACS_MODE",
    "ALLOW_RADIO_ENCRYPTION",
    "STRICT_RADIO_ENCRYPTION",
    "SHOW_TUNED_COUNT",
    "SHOW_TRANSMITTER_NAME",
    "SERVER_PRESETS_ENABLED",
    "SERVER_EAM_RADIO_PRESET_ENABLED",
    "ALLOW_INSTRUCTOR_MODE",
];
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerSummary {
    /// Wire identity (ClientGuid text) joining roster entries to received
    /// voice speakers. Validated as a `ClientId` when stored.
    pub id: String,
    pub name: String,
    pub coalition: Option<u8>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionDetails {
    pub version: String,
    pub coalition: Option<Coalition>,
    pub total_clients: usize,
    pub clients: Vec<PeerSummary>,
    pub policy: [Option<bool>; POLICY_KEYS.len()],
    pub retransmission_limit: Option<u32>,
    /// Per own-slot count of roster clients (including self) with a
    /// matching tuned radio, for DCS outbound state. All zero when the
    /// server disables `SHOW_TUNED_COUNT`. Counts only — no peer
    /// frequencies or positions leave this layer.
    pub tuned_counts: [i32; srs_client::RADIO_COUNT],
    /// Roster positions for DCS LOS checks: every-listed client's id
    /// with its validated lat/lng/alt when present. Internal only —
    /// never displayed in the UI.
    pub peer_positions: Vec<PeerPosition>,
    /// Roster ids whose clients consent to being recorded
    /// (`AllowRecord` true), for the recording tap's consent filter.
    pub record_allowed: Vec<String>,
    /// Per-speaker cockpit ambient volumes (0..1) from roster
    /// metadata, for synthesized ambient noise. Internal only.
    pub ambient_vols: Vec<(String, f32)>,
    /// Per-speaker advertised radios (frequency, modulation, model
    /// name) from roster metadata, for sender-model effects preset
    /// selection. Internal only — never displayed.
    pub sender_models: Vec<(String, Vec<SenderRadio>)>,
    /// Server preset channel lists (`SERVER_PRESETS`, parsed
    /// bounded in `srs-client`), for the overlay channel dropdown.
    pub server_presets: Vec<(String, Vec<srs_client::ServerPresetChannel>)>,
}

/// One roster-advertised radio of a peer client.
#[derive(Clone, Debug, PartialEq)]
pub struct SenderRadio {
    pub frequency_hz: f64,
    pub modulation: srs_protocol::voice::Modulation,
    pub model: String,
}
fn ambient_vols(
    peers: &std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
) -> Vec<(String, f32)> {
    peers
        .iter()
        .take(DISPLAY_CLIENT_LIMIT)
        .filter_map(|(id, peer)| {
            let vol = peer
                .get("Ambient")
                .and_then(|ambient| ambient.get("vol"))
                .and_then(serde_json::Value::as_f64)
                .filter(|vol| vol.is_finite())?;
            Some((id.clone(), vol.clamp(0.0, 1.0) as f32))
        })
        .collect()
}
/// Advertised per-peer radios (frequency/modulation/model) for
/// sender-model effects selection. Bounds mirror the roster caps:
/// at most DISPLAY_CLIENT_LIMIT peers, 11 radios each, finite
/// positive frequencies only; model names are display-sanitized.
fn sender_models(
    peers: &std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
) -> Vec<(String, Vec<SenderRadio>)> {
    peers
        .iter()
        .take(DISPLAY_CLIENT_LIMIT)
        .filter_map(|(id, peer)| {
            let radios = peer
                .get("RadioInfo")
                .and_then(|info| info.get("radios"))
                .and_then(serde_json::Value::as_array)?;
            let models: Vec<SenderRadio> = radios
                .iter()
                .take(11)
                .filter_map(|radio| {
                    let frequency_hz = radio
                        .get("freq")
                        .and_then(serde_json::Value::as_f64)
                        .filter(|hz| hz.is_finite() && *hz > 0.0)?;
                    let modulation = radio
                        .get("modulation")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| u8::try_from(value).ok())
                        .map(srs_protocol::voice::Modulation)?;
                    let model = display_name(
                        radio
                            .get("Model")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default(),
                    );
                    Some(SenderRadio {
                        frequency_hz,
                        modulation,
                        model,
                    })
                })
                .collect();
            (!models.is_empty()).then(|| (id.clone(), models))
        })
        .collect()
}
fn record_allowed_ids(
    peers: &std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
) -> Vec<String> {
    peers
        .iter()
        .take(DISPLAY_CLIENT_LIMIT)
        .filter(|(_, peer)| {
            peer.get("AllowRecord").and_then(serde_json::Value::as_bool) == Some(true)
        })
        .map(|(id, _)| id.clone())
        .collect()
}
#[derive(Clone, Debug, PartialEq)]
pub struct PeerPosition {
    pub id: String,
    pub position: Option<[f64; 3]>,
}
fn peer_position(peer: &serde_json::Map<String, serde_json::Value>) -> Option<[f64; 3]> {
    let position = peer.get("LatLngPosition")?;
    let candidate = [
        position.get("lat").and_then(serde_json::Value::as_f64)?,
        position.get("lng").and_then(serde_json::Value::as_f64)?,
        position
            .get("alt")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0),
    ];
    srs_core::position_valid(candidate).then_some(candidate)
}

/// Count roster clients tuned to each of our slots: a peer counts for
/// slot `i` when any of its radios matches ours in modulation and in
/// frequency within the upstream 500 Hz tolerance. `handle` maps a
/// peer JSON value to its radios array (kept injectable for tests).
fn tuned_counts(
    own: &[srs_client::Radio; srs_client::RADIO_COUNT],
    peers: &std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    show: bool,
) -> [i32; srs_client::RADIO_COUNT] {
    let mut counts = [0i32; srs_client::RADIO_COUNT];
    if !show {
        return counts;
    }
    for peer in peers.values() {
        let Some(radios) = peer
            .get("RadioInfo")
            .and_then(|info| info.get("radios"))
            .and_then(|radios| radios.as_array())
        else {
            continue;
        };
        for (slot, radio) in own.iter().enumerate() {
            if radio.modulation == srs_protocol::voice::Modulation::DISABLED {
                continue;
            }
            let tuned = radios.iter().any(|candidate| {
                let modulation = candidate
                    .get("modulation")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|value| u8::try_from(value).ok());
                let freq = candidate.get("freq").and_then(serde_json::Value::as_f64);
                modulation == Some(radio.modulation.0)
                    && freq.is_some_and(|hz| srs_core::frequency_matches(hz, radio.frequency_hz))
            });
            if tuned {
                counts[slot] = counts[slot].saturating_add(1);
            }
        }
    }
    counts
}
/// Strip control and bidi-formatting characters and cap the length, for any
/// name shown in the UI (peer-supplied or local). Keep the rejected set in
/// sync with `label()` in srs-desktop's profile validation.
pub fn display_name(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
        .take(80)
        .collect()
}
impl SessionDetails {
    pub fn read(session: &Session) -> Self {
        let policy: [Option<bool>; POLICY_KEYS.len()] = POLICY_KEYS.map(|key| {
            session
                .settings()
                .get(key)
                .and_then(|value| match value.trim() {
                    v if v.eq_ignore_ascii_case("true") => Some(true),
                    v if v.eq_ignore_ascii_case("false") => Some(false),
                    _ => None,
                })
        });
        // Upstream default for SHOW_TUNED_COUNT is true; only an
        // explicit false hides counts.
        let show_tuned = POLICY_KEYS
            .iter()
            .position(|key| *key == "SHOW_TUNED_COUNT")
            .and_then(|index| policy.get(index).copied())
            .flatten()
            != Some(false);
        Self {
            version: display_name(session.server_version().unwrap_or_default()),
            coalition: match session.state() {
                State::Authenticated(c) => Some(c),
                _ => None,
            },
            total_clients: session.clients().len(),
            clients: session
                .clients()
                .iter()
                .take(DISPLAY_CLIENT_LIMIT)
                .map(|(id, peer)| PeerSummary {
                    id: id.clone(),
                    name: display_name(
                        peer.get("Name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default(),
                    ),
                    coalition: peer
                        .get("Coalition")
                        .and_then(|v| v.as_u64())
                        .filter(|n| *n <= 2)
                        .map(|n| n as u8),
                })
                .collect(),
            policy,
            retransmission_limit: session
                .settings()
                .get("RETRANSMISSION_NODE_LIMIT")
                .and_then(|s| s.trim().parse().ok()),
            tuned_counts: tuned_counts(session.radios(), session.clients(), show_tuned),
            peer_positions: session
                .clients()
                .iter()
                .take(DISPLAY_CLIENT_LIMIT)
                .map(|(id, peer)| PeerPosition {
                    id: id.clone(),
                    position: peer_position(peer),
                })
                .collect(),
            record_allowed: record_allowed_ids(session.clients()),
            ambient_vols: ambient_vols(session.clients()),
            sender_models: sender_models(session.clients()),
            server_presets: session.server_preset_channels(),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tuned_counts_match_modulation_and_frequency_and_respect_policy() {
        use srs_protocol::voice::Modulation;
        let mut own = srs_client::disabled_radios();
        own[1] = srs_client::Radio::tuned(251_000_000.0, Modulation::AM);
        own[2] = srs_client::Radio::tuned(252_000_000.0, Modulation::FM);
        let peer = |freq: f64, modulation: u64| serde_json::json!({"RadioInfo": {"radios": [{"freq": freq, "modulation": modulation}]}});
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(
            "a".to_string(),
            peer(251_000_400.0, 0).as_object().unwrap().clone(),
        );
        peers.insert(
            "b".to_string(),
            peer(251_000_000.0, 1).as_object().unwrap().clone(),
        );
        peers.insert(
            "c".to_string(),
            peer(252_000_000.0, 1).as_object().unwrap().clone(),
        );
        peers.insert(
            "d".to_string(),
            serde_json::json!({"Name": "no radios"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let counts = tuned_counts(&own, &peers, true);
        assert_eq!(counts[1], 1, "only peer a (AM within 500 Hz)");
        assert_eq!(counts[2], 1, "only peer c (FM exact)");
        assert_eq!(counts.iter().sum::<i32>(), 2);
        assert_eq!(
            tuned_counts(&own, &peers, false),
            [0; srs_client::RADIO_COUNT],
            "SHOW_TUNED_COUNT=false zeroes every count"
        );
    }
    #[test]
    fn sender_models_extract_advertised_radios() {
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(
            "AAAAAAAAAAAAAAAAAAAAAA".to_string(),
            serde_json::json!({
                "RadioInfo": {"radios": [
                    {"freq": 251000000.0, "modulation": 1, "Model": "arc210"},
                    {"freq": -5.0, "modulation": 0, "Model": "bogus"},
                    {"freq": 252000000.0, "modulation": 0},
                ]}
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        peers.insert(
            "BBBBBBBBBBBBBBBBBBBBBB".to_string(),
            serde_json::json!({"Name": "NoRadios"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let models = sender_models(&peers);
        assert_eq!(models.len(), 1, "only peers with usable radios listed");
        let (id, radios) = &models[0];
        assert_eq!(id, "AAAAAAAAAAAAAAAAAAAAAA");
        assert_eq!(radios.len(), 2, "non-finite/negative freq dropped");
        assert_eq!(radios[0].frequency_hz, 251_000_000.0);
        assert_eq!(radios[0].modulation, srs_protocol::voice::Modulation(1));
        assert_eq!(radios[0].model, "arc210");
        assert_eq!(radios[1].model, "", "missing model stays empty");
    }

    #[test]
    fn peer_positions_validate_roster_coordinates() {
        let valid =
            serde_json::json!({"LatLngPosition": {"lat": 51.5, "lng": -0.12, "alt": 300.0}});
        assert_eq!(
            peer_position(valid.as_object().unwrap()),
            Some([51.5, -0.12, 300.0])
        );
        let zero = serde_json::json!({"LatLngPosition": {"lat": 0.0, "lng": 1.0, "alt": 0.0}});
        assert_eq!(peer_position(zero.as_object().unwrap()), None);
        let missing = serde_json::json!({"Name": "x"});
        assert_eq!(peer_position(missing.as_object().unwrap()), None);
        let no_alt = serde_json::json!({"LatLngPosition": {"lat": 51.5, "lng": -0.12}});
        assert_eq!(
            peer_position(no_alt.as_object().unwrap()),
            Some([51.5, -0.12, 0.0])
        );
    }
    #[test]
    fn record_allowed_ids_only_include_opted_in_peers() {
        let mut peers = std::collections::BTreeMap::new();
        peers.insert(
            "yes".to_string(),
            serde_json::json!({"AllowRecord": true})
                .as_object()
                .unwrap()
                .clone(),
        );
        peers.insert(
            "no".to_string(),
            serde_json::json!({"AllowRecord": false})
                .as_object()
                .unwrap()
                .clone(),
        );
        peers.insert(
            "absent".to_string(),
            serde_json::json!({"Name": "x"})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(record_allowed_ids(&peers), vec!["yes".to_string()]);
    }
    #[test]
    fn untrusted_names_cannot_insert_lines_or_bidi_overrides_and_are_bounded() {
        assert_eq!(display_name("Alpha\n\t\u{202e}Bravo\u{2066}"), "AlphaBravo");
        assert_eq!(display_name(&"é".repeat(300)).chars().count(), 80);
    }
}
