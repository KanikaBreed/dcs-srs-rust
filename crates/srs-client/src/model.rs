//! Standalone state derived from SRClientBase, RadioBase, PlayerRadioInfoBase,
//! and DCSRadioSyncHandler (Ciribob and contributors, GPLv3), upstream d01f540c.

use serde_json::{Map, Value, json};
use srs_protocol::voice::{ClientId, Modulation};

use crate::Error;

pub const RADIO_COUNT: usize = srs_core::MAX_RECEIVE_RADIOS;
pub const EAM_UNIT_ID: u32 = 100_000_001;
/// Upstream `DCSPlayerRadioInfo.UnitIdOffset` (d01f540c): intercom
/// (SUIT/SATCOM) seats live at offset + channel number.
pub const INTERCOM_UNIT_ID_OFFSET: u32 = 100_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Coalition {
    Red = 1,
    Blue = 2,
}

impl Coalition {
    pub(crate) fn parse(value: u64) -> Result<Option<Self>, Error> {
        match value {
            0 => Ok(None),
            1 => Ok(Some(Self::Red)),
            2 => Ok(Some(Self::Blue)),
            _ => Err(Error::InvalidMessage),
        }
    }
}

/// Local identity; the session always starts as a spectator. A password response
/// from the server, never a caller-supplied coalition, authorizes EAM updates.
#[derive(Clone)]
pub struct Identity {
    pub id: ClientId,
    pub callsign: String,
    pub unit_id: u32,
    pub allow_recording: bool,
}

impl Identity {
    pub fn new(id: ClientId, callsign: impl Into<String>) -> Self {
        Self {
            id,
            callsign: callsign.into(),
            unit_id: EAM_UNIT_ID,
            allow_recording: false,
        }
    }

    /// Replace the callsign (DCS Game GUI name updates). The new name
    /// reaches peers on the next periodic client refresh (60 s) or
    /// radio update, mirroring upstream's metadata republishing.
    pub fn set_callsign(&mut self, name: &str) -> Result<(), Error> {
        let name = name.trim();
        if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err(Error::InvalidIdentity);
        }
        self.callsign = name.to_owned();
        Ok(())
    }

    /// Retarget the advertised unit id to an intercom (SUIT/SATCOM)
    /// seat: upstream `RadioHelper.SetIntercom` sets
    /// `unitId = UnitIdOffset + chan` (d01f540c). Checked arithmetic;
    /// the result must still satisfy identity validation (channel 0
    /// would land below `EAM_UNIT_ID` and is rejected, keeping the
    /// previous unit id).
    pub fn set_intercom_channel(&mut self, channel: u32) -> Result<(), Error> {
        let unit_id = INTERCOM_UNIT_ID_OFFSET
            .checked_add(channel)
            .filter(|unit_id| *unit_id >= EAM_UNIT_ID)
            .ok_or(Error::InvalidIdentity)?;
        self.unit_id = unit_id;
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.callsign.trim().is_empty()
            || self.callsign.len() > 128
            || self.callsign.chars().any(char::is_control)
            || self.unit_id < EAM_UNIT_ID
        {
            return Err(Error::InvalidIdentity);
        }
        Ok(())
    }
}

/// One server-advertised preset channel (`SERVER_PRESETS` setting,
/// upstream `ServerPresetChannel` at d01f540c): display name and
/// frequency in MHz as sent (MIDS entries carry the raw Link-16
/// channel number in the frequency field, interpreted at the use
/// site like upstream).
#[derive(Clone, Debug, PartialEq)]
pub struct ServerPresetChannel {
    pub name: String,
    pub frequency_mhz: f64,
}

/// Upstream `SyncedServerSettings.GetPresetChannels` matching: the
/// radio name is normalized (non-alphanumerics stripped, lowercased —
/// `FilePresetChannelsStore.NormaliseString`) and the first preset
/// key it starts with wins. Keys arrive server-normalized and are
/// compared as-is, like upstream.
/// Upstream `NormaliseString`: strip every non-alphanumeric
/// character and lowercase (used for preset matching keys).
pub fn preset_name_normalized(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

pub fn preset_channels_for<'a>(
    presets: &'a [(String, Vec<ServerPresetChannel>)],
    radio_name: &str,
) -> &'a [ServerPresetChannel] {
    let normalized = preset_name_normalized(radio_name);
    presets
        .iter()
        .find(|(key, _)| normalized.starts_with(key.as_str()))
        .map_or(&[], |(_, channels)| channels.as_slice())
}

/// One radio slot. Frequencies are Hz; encryption is SRS simulated key matching.
#[derive(Clone, PartialEq)]
pub struct Radio {
    pub frequency_hz: f64,
    pub guard_hz: f64,
    pub modulation: Modulation,
    pub encryption_key: Option<u8>,
    pub retransmit: bool,
    /// Simultaneous-transmission flag (upstream `DCSRadio.simul`):
    /// when the global simultaneous toggle is on, this radio also
    /// transmits on PTT. Local-only state; never serialized.
    pub simul: bool,
    /// Receive-only flag (upstream `DCSRadio.rxOnly`): excluded
    /// from transmission lists. Local-only; never serialized.
    pub rx_only: bool,
    pub intercom_unit_id: u32,
    pub name: String,
    pub model: String,
}

impl Default for Radio {
    fn default() -> Self {
        Self {
            frequency_hz: 1.0,
            guard_hz: 1.0,
            modulation: Modulation::DISABLED,
            encryption_key: None,
            retransmit: false,
            simul: false,
            rx_only: false,
            intercom_unit_id: 0,
            name: String::new(),
            model: String::new(),
        }
    }
}

impl Radio {
    pub fn tuned(frequency_hz: f64, modulation: Modulation) -> Self {
        Self {
            frequency_hz,
            modulation,
            ..Self::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.frequency_hz.is_finite()
            || self.frequency_hz < 0.0
            || !self.guard_hz.is_finite()
            || self.guard_hz < 0.0
            || self.modulation.0 > 7
            || self.name.len() > 128
            || self.model.len() > 128
        {
            return Err(Error::InvalidRadio);
        }
        Ok(())
    }

    fn wire(&self) -> Value {
        // Match RadioBase's ASCII-alphanumeric normalization and 32-char cap.
        fn normalized(value: &str) -> String {
            value
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(32)
                .map(|c| c.to_ascii_lowercase())
                .collect()
        }
        json!({
            "freq": self.frequency_hz, "secFreq": self.guard_hz,
            "modulation": self.modulation.0, "enc": self.encryption_key.is_some(),
            "encKey": self.encryption_key.unwrap_or(0), "retransmit": self.retransmit,
            "IntercomUnitId": self.intercom_unit_id,
            "Name": normalized(&self.name), "Model": normalized(&self.model),
        })
    }
}

pub fn disabled_radios() -> [Radio; RADIO_COUNT] {
    std::array::from_fn(|_| Radio::default())
}

/// Own transponder (IFF) state reported to peers in client state
/// (upstream `Transponder`): control 0=COCKPIT / 1=OVERLAY /
/// 2=DISABLED, mic slot (-1 = none), Mode 1/2/3 codes (-1 = off),
/// Mode 4 on/off, status 0=OFF / 1=NORMAL / 2=IDENT. Defaults to
/// disabled/not-fitted until Lua reports otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransponderState {
    pub control: u8,
    pub mic: i16,
    pub mode1: i16,
    pub mode2: i16,
    pub mode3: i16,
    pub mode4: bool,
    pub status: u8,
}
impl Default for TransponderState {
    fn default() -> Self {
        Self {
            control: 2,
            mic: -1,
            mode1: -1,
            mode2: -1,
            mode3: -1,
            mode4: false,
            status: 0,
        }
    }
}
impl TransponderState {
    pub fn valid(&self) -> bool {
        self.control <= 2
            && self.status <= 2
            && (-1..=10).contains(&self.mic)
            && (-1..=99).contains(&self.mode1)
            && (-1..=99).contains(&self.mode2)
            && (-1..=9999).contains(&self.mode3)
    }
}

/// Own ambient level/type reported to peers in client state
/// (upstream `RadioInfo.ambient`): volume 0..=1 plus an opaque
/// type tag. Silent (0.0 / "") until the cockpit reports one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AmbientState {
    pub vol: f32,
    pub ab_type: String,
}

pub(crate) fn client_wire(
    identity: &Identity,
    coalition: Option<Coalition>,
    radios: &[Radio; RADIO_COUNT],
    ambient: &AmbientState,
    transponder: &TransponderState,
) -> Map<String, Value> {
    let mut client = Map::new();
    client.insert(
        "ClientGuid".into(),
        Value::String(String::from_utf8_lossy(identity.id.as_bytes()).into_owned()),
    );
    client.insert("Name".into(), Value::String(identity.callsign.clone()));
    client.insert("Coalition".into(), json!(coalition.map_or(0, |c| c as u8)));
    client.insert("AllowRecord".into(), json!(identity.allow_recording));
    client.insert("Seat".into(), json!(0));
    client.insert("Gateway".into(), json!(false));
    client.insert("GatewayClient".into(), json!(false));
    client.insert("DISEntityId".into(), json!(-1));
    client.insert(
        "LatLngPosition".into(),
        json!({"lat": 0.0, "lng": 0.0, "alt": 0.0}),
    );
    client.insert(
        "RadioInfo".into(),
        json!({
            "unit": if coalition.is_some() { "EAM" } else { "" },
            "unitId": if coalition.is_some() { identity.unit_id } else { 0 },
            "radios": radios.iter().map(Radio::wire).collect::<Vec<_>>(),
            "ambient": {"vol": ambient.vol, "abType": ambient.ab_type},
            "iff": {
                "control": transponder.control,
                "mic": transponder.mic,
                "mode1": transponder.mode1,
                "mode2": transponder.mode2,
                "mode3": transponder.mode3,
                "mode4": transponder.mode4,
                "status": transponder.status,
            },
        }),
    );
    client
}

#[cfg(test)]
mod tests {
    use super::{
        AmbientState, EAM_UNIT_ID, INTERCOM_UNIT_ID_OFFSET, Identity, ServerPresetChannel,
        TransponderState, client_wire, disabled_radios, preset_channels_for,
    };
    use srs_protocol::voice::ClientId;

    #[test]
    fn client_wire_reports_ambient_state() {
        let identity = Identity::new(
            ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
            "Pilot",
        );
        let radios = disabled_radios();
        let silent = client_wire(
            &identity,
            None,
            &radios,
            &AmbientState::default(),
            &TransponderState::default(),
        );
        assert_eq!(silent["RadioInfo"]["ambient"]["vol"], 0.0);
        assert_eq!(silent["RadioInfo"]["ambient"]["abType"], "");
        assert_eq!(
            silent["RadioInfo"]["iff"]["control"], 2,
            "disabled by default"
        );
        assert_eq!(silent["RadioInfo"]["iff"]["mic"], -1);
        let ambient = AmbientState {
            vol: 0.5,
            ab_type: "helo".into(),
        };
        let transponder = TransponderState {
            control: 0,
            mic: 1,
            mode1: 51,
            mode2: -1,
            mode3: 7700,
            mode4: true,
            status: 1,
        };
        let loud = client_wire(&identity, None, &radios, &ambient, &transponder);
        assert_eq!(loud["RadioInfo"]["ambient"]["vol"], 0.5);
        assert_eq!(loud["RadioInfo"]["ambient"]["abType"], "helo");
        assert_eq!(loud["RadioInfo"]["iff"]["control"], 0);
        assert_eq!(loud["RadioInfo"]["iff"]["mic"], 1);
        assert_eq!(loud["RadioInfo"]["iff"]["mode1"], 51);
        assert_eq!(loud["RadioInfo"]["iff"]["mode3"], 7700);
        assert_eq!(loud["RadioInfo"]["iff"]["mode4"], true);
        assert!(transponder.valid());
        assert!(
            !TransponderState {
                control: 9,
                ..transponder
            }
            .valid()
        );
    }

    #[test]
    fn set_callsign_validates_like_identity() {
        let mut identity = Identity::new(
            ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
            "Old",
        );
        assert!(identity.set_callsign("  Viper 1-1  ").is_ok());
        assert_eq!(identity.callsign, "Viper 1-1", "trimmed");
        for invalid in ["", "   ", "bad\nname", &"x".repeat(129)] {
            assert!(
                identity.set_callsign(invalid).is_err(),
                "rejected: {invalid:?}"
            );
            assert_eq!(identity.callsign, "Viper 1-1", "unchanged on rejection");
        }
    }

    #[test]
    fn set_intercom_channel_retargets_unit_id_above_offset() {
        let mut identity = Identity::new(
            ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
            "Old",
        );
        assert_eq!(identity.unit_id, EAM_UNIT_ID);
        assert!(identity.set_intercom_channel(42).is_ok());
        assert_eq!(identity.unit_id, INTERCOM_UNIT_ID_OFFSET + 42);
        // Channel 0 lands below the EAM floor; overflow is rejected
        // too. Both keep the previous unit id.
        assert!(identity.set_intercom_channel(0).is_err());
        assert!(identity.set_intercom_channel(u32::MAX).is_err());
        assert_eq!(identity.unit_id, INTERCOM_UNIT_ID_OFFSET + 42);
    }

    #[test]
    fn preset_channels_match_by_normalized_prefix() {
        let presets = vec![
            (
                "arc210".to_string(),
                vec![ServerPresetChannel {
                    name: "Ground".to_string(),
                    frequency_mhz: 251.5,
                }],
            ),
            (
                "arc164".to_string(),
                vec![ServerPresetChannel {
                    name: "Tower".to_string(),
                    frequency_mhz: 241.0,
                }],
            ),
        ];
        let matched = preset_channels_for(&presets, "ARC-210 (VHF)");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "Ground");
        assert_eq!(preset_channels_for(&presets, "Other Radio").len(), 0);
        assert_eq!(preset_channels_for(&presets, "").len(), 0);
    }
}
