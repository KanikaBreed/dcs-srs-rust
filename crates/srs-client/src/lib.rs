//! TCP/EAM behavior derived from Common/Network/{Client/TCPClientHandler,
//! Server/ServerSync}.cs and DCSRadioSyncHandler.cs, Ciribob and contributors
//! (GPLv3), upstream d01f540ce5e363e9ac841775c8f7e2253138cd81.
//!
//! A caller-driven session: keep polling `next_event` to receive updates and send
//! periodic radio refreshes. No detached tasks, unbounded event queues, device I/O, or
//! automatic reconnect. Dropping a session closes TCP. Cancelling a pending
//! public async operation also closes TCP; reconnect with a new session. The
//! sole exception is `open_voice` registration, which takes no transport:
//! cancelling it closes only the pending UDP registration (and supersedes any
//! previous voice connection, fail-closed).

pub mod commands;
mod effects;
pub mod endpoint;
mod model;
pub mod receive;
mod transport;
pub mod voice;

pub use model::{
    AmbientState, Coalition, EAM_UNIT_ID, INTERCOM_UNIT_ID_OFFSET, Identity, RADIO_COUNT, Radio,
    ServerPresetChannel, TransponderState, disabled_radios, preset_channels_for,
    preset_name_normalized,
};
use serde_json::{Map, Value};
use srs_protocol::{
    control::{ControlError, ControlMessage, MessageType},
    voice::{ClientId, Modulation},
};
use std::{
    collections::BTreeMap,
    fmt,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use transport::Transport;
use zeroize::Zeroize as _;

pub const COMPATIBILITY_VERSION: &str = "2.4.1.0";
/// Absolute protocol floor (upstream `MINIMUM_PROTOCOL_VERSION`).
/// `Options::minimum_server_version` may be lowered to this for
/// testing, but never below it.
pub const MINIMUM_SERVER_VERSION: &str = "1.9.0.0";
/// Default minimum server version accepted by `Session::connect`:
/// current upstream SRS (2.4.1.0) and later. Override through
/// `Options::minimum_server_version` only for testing or legacy
/// servers.
pub const DEFAULT_MINIMUM_SERVER_VERSION: &str = "2.4.1.0";
pub const MAX_CLIENTS: usize = 1024;
pub const MAX_CLIENT_BYTES: usize = 64 * 1024;
pub const MAX_ROSTER_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Io(std::io::ErrorKind),
    Protocol(ControlError),
    Timeout,
    Disconnected,
    InvalidIdentity,
    InvalidRadio,
    InvalidOptions,
    InvalidMessage,
    ResourceLimit,
    IncompatibleVersion,
    EamDisabled,
    AuthenticationRejected,
    NotAuthenticated,
    PolicyDenied,
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.kind())
    }
}
impl From<ControlError> for Error {
    fn from(value: ControlError) -> Self {
        Self::Protocol(value)
    }
}
impl std::error::Error for Error {}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never echo peer JSON, endpoints, identity, or credentials.
        f.write_str(match self {
            Self::Io(_) => "SRS connection I/O failed",
            Self::Protocol(_) => "invalid SRS control frame",
            Self::Timeout => "SRS operation timed out",
            Self::Disconnected => "SRS connection is closed",
            Self::InvalidIdentity => "invalid standalone identity",
            Self::InvalidRadio => "invalid radio settings",
            Self::InvalidOptions => "invalid session options",
            Self::InvalidMessage => "invalid SRS session message",
            Self::ResourceLimit => "SRS session resource limit exceeded",
            Self::IncompatibleVersion => "incompatible SRS version",
            Self::EamDisabled => "server has disabled External AWACS Mode",
            Self::AuthenticationRejected => "coalition password was rejected",
            Self::NotAuthenticated => "External AWACS Mode authentication required",
            Self::PolicyDenied => "radio settings conflict with server policy",
        })
    }
}

#[derive(Clone)]
pub struct Options {
    pub compatibility_version: String,
    /// Minimum server version accepted on SYNC. Defaults to
    /// `DEFAULT_MINIMUM_SERVER_VERSION` (2.4.1.0 and up); may be
    /// lowered to `MINIMUM_SERVER_VERSION` (1.9.0.0) for testing
    /// or legacy servers. Unparseable values and values below the
    /// protocol floor are rejected by `Session::connect`.
    pub minimum_server_version: String,
    pub operation_timeout: Duration,
    /// Disconnect when no control message has been sent for this
    /// long (upstream `IdleTimeOut` global setting, default
    /// 600 s). The drive loop evaluates the same last-send
    /// deadline upstream checks on a separate 30 s timer; the 60 s
    /// refresh send keeps resetting the stamp, so the default
    /// fires only when sends stall. Zero disconnects at the first
    /// drive pass past the last send. Above 86400 s is rejected.
    pub idle_timeout: Duration,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            compatibility_version: COMPATIBILITY_VERSION.into(),
            minimum_server_version: DEFAULT_MINIMUM_SERVER_VERSION.into(),
            operation_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(600),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Connected,
    Authenticated(Coalition),
    Disconnected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Synchronized,
    ClientUpdated(ClientId),
    ClientDisconnected(ClientId),
    SettingsUpdated,
    RadiosAdjusted,
    /// A local edit was processed; its reply carries success or validation error.
    LocalRadioUpdate,
    EamDisabled,
    Ignored(MessageType),
}

// Compare .NET Version's 2–4 integer components; omitted components sort before 0.
fn version(value: &str) -> Result<[i32; 4], Error> {
    let mut result = [-1; 4];
    let mut count = 0;
    for (i, part) in value.split('.').enumerate() {
        if i >= 4 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::IncompatibleVersion);
        }
        result[i] = part.parse().map_err(|_| Error::IncompatibleVersion)?;
        count += 1;
    }
    if count < 2 {
        return Err(Error::IncompatibleVersion);
    }
    Ok(result)
}

/// Mirror of upstream `DCSRadioCustom` (Common/Models/Player/DCSRadioCustom.cs,
/// d01f540c) for the `SERVER_EAM_RADIO_PRESET` setting. Field defaults match
/// the C# initializers; unknown fields are ignored as upstream does.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct DcsRadioCustom {
    channel: i32,
    enc: bool,
    enc_key: u8,
    enc_mode: i32,
    expansion: bool,
    freq: f64,
    freq_max: f64,
    freq_min: f64,
    freq_mode: i32,
    guard_freq_mode: i32,
    modulation: u8,
    name: String,
    model: String,
    rt_mode: i32,
    rx_only: bool,
    sec_freq: f64,
    vol_mode: i32,
    simul: bool,
}
impl Default for DcsRadioCustom {
    fn default() -> Self {
        Self {
            channel: -1,
            enc: false,
            enc_key: 0,
            enc_mode: 0,
            expansion: false,
            freq: 1.0,
            freq_max: 1.0,
            freq_min: 1.0,
            freq_mode: 0,
            guard_freq_mode: 0,
            modulation: Modulation::DISABLED.0,
            name: String::new(),
            model: String::new(),
            rt_mode: 2,
            rx_only: false,
            sec_freq: 1.0,
            vol_mode: 0,
            simul: false,
        }
    }
}
/// Bound a server-supplied preset channel name for display:
/// control characters stripped, trimmed, at most 128 bytes.
fn sanitize_preset_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars().filter(|ch| !ch.is_control()) {
        if out.len() + ch.len_utf8() > 128 {
            break;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}
fn radio_from_custom(custom: DcsRadioCustom) -> Option<Radio> {
    let modulation = Modulation(custom.modulation);
    if modulation == Modulation::DISABLED {
        let radio = Radio {
            name: custom.name,
            model: custom.model,
            ..Radio::default()
        };
        return radio.validate().ok().map(|()| radio);
    }
    // Upstream forces MIDS to its channel-1 center frequency.
    let frequency_hz = if modulation == Modulation::MIDS {
        1_030_100_000.0
    } else {
        custom.freq
    };
    let radio = Radio {
        frequency_hz,
        guard_hz: if custom.sec_freq > 10_000.0 {
            custom.sec_freq
        } else {
            1.0
        },
        modulation,
        encryption_key: custom.enc.then_some(custom.enc_key),
        retransmit: custom.expansion && custom.rt_mode != 2,
        simul: false,
        rx_only: false,
        intercom_unit_id: 0,
        name: custom.name,
        model: custom.model,
    };
    radio.validate().ok().map(|()| radio)
}

/// Bounded JSON snapshots retain upstream optional and future radio fields.
/// UPDATE merges metadata without discarding the last RADIO_UPDATE payload.
pub struct Session {
    transport: Option<Transport>,
    identity: Identity,
    options: Options,
    coalition: Option<Coalition>,
    radios: [Radio; RADIO_COUNT],
    clients: BTreeMap<String, Map<String, Value>>,
    client_sizes: BTreeMap<String, usize>,
    roster_bytes: usize,
    settings: BTreeMap<String, String>,
    server_version: Option<String>,
    refresh_at: Instant,
    address: SocketAddr,
    voice_authorization: watch::Sender<voice::Authorization>,
    /// Incremented by every `open_voice` call; only the newest epoch may send.
    voice_epoch: Arc<AtomicU64>,
    /// Own ambient level/type reported in client state (Lua-sourced
    /// when DCS-linked; silent by default).
    ambient: AmbientState,
    /// Own transponder state reported in client state (Lua-sourced
    /// when DCS-linked; disabled/not-fitted by default).
    transponder: TransponderState,
}

impl Session {
    pub async fn connect(
        address: SocketAddr,
        identity: Identity,
        options: Options,
    ) -> Result<Self, Error> {
        identity.validate()?;
        version(&options.compatibility_version).map_err(|_| Error::InvalidOptions)?;
        let minimum_server =
            version(&options.minimum_server_version).map_err(|_| Error::InvalidOptions)?;
        if minimum_server < version(MINIMUM_SERVER_VERSION).unwrap_or([0; 4]) {
            return Err(Error::InvalidOptions);
        }
        if options.operation_timeout.is_zero()
            || options.operation_timeout > Duration::from_secs(90)
            || options.idle_timeout > Duration::from_secs(86_400)
        {
            return Err(Error::InvalidOptions);
        }
        let deadline = Instant::now() + options.operation_timeout;
        let mut transport = Transport::connect(address, options.operation_timeout).await?;
        let mut session = Self {
            transport: None,
            identity,
            options,
            coalition: None,
            radios: disabled_radios(),
            clients: BTreeMap::new(),
            client_sizes: BTreeMap::new(),
            roster_bytes: 0,
            settings: BTreeMap::new(),
            server_version: None,
            refresh_at: Instant::now() + REFRESH_INTERVAL,
            address,
            voice_authorization: watch::channel(voice::Authorization::disabled()).0,
            voice_epoch: Arc::new(AtomicU64::new(0)),
            ambient: AmbientState::default(),
            transponder: TransponderState::default(),
        };
        transport.send(&session.message(MessageType::SYNC)).await?;
        loop {
            let message = timeout_at(deadline, transport.receive())
                .await
                .map_err(|_| Error::Timeout)??;
            if session.apply(message)? == Event::Synchronized {
                break;
            }
        }
        session.transport = Some(transport);
        Ok(session)
    }

    pub fn state(&self) -> State {
        if self.transport.is_none() {
            State::Disconnected
        } else if let Some(coalition) = self.coalition {
            State::Authenticated(coalition)
        } else {
            State::Connected
        }
    }
    pub fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }
    pub fn settings(&self) -> &BTreeMap<String, String> {
        &self.settings
    }
    /// Update the advertised callsign (DCS Game GUI name). Takes
    /// effect on the next periodic client refresh or radio update.
    pub fn set_callsign(&mut self, name: &str) -> Result<(), Error> {
        self.identity.set_callsign(name)
    }
    /// Retarget the advertised unit id to an intercom seat
    /// (`INTERCOM_UNIT_ID_OFFSET + channel`, upstream
    /// `RadioHelper.SetIntercom` at d01f540c; the desktop 9040
    /// command path applies the DCS-link/unit-id gates upstream
    /// requires). Invalid channels keep the previous unit id; the
    /// new value rides the next client refresh or radio update.
    pub fn set_intercom_channel(&mut self, channel: u32) -> Result<(), Error> {
        self.identity.set_intercom_channel(channel)
    }
    /// Set the own ambient level/type reported to peers in client
    /// state (Lua-sourced when DCS-linked). `None` resets to silent.
    /// Invalid values (non-finite or out-of-range volume, overlong
    /// or control-bearing type tag) are rejected and keep the
    /// previous state; the new values ride the next client refresh
    /// or radio update.
    pub fn set_ambient(&mut self, ambient: Option<AmbientState>) -> Result<(), Error> {
        let Some(ambient) = ambient else {
            self.ambient = AmbientState::default();
            return Ok(());
        };
        if !ambient.vol.is_finite() || !(0.0..=1.0).contains(&ambient.vol) {
            return Err(Error::InvalidMessage);
        }
        if ambient.ab_type.len() > 64 || ambient.ab_type.chars().any(char::is_control) {
            return Err(Error::InvalidMessage);
        }
        self.ambient = ambient;
        Ok(())
    }
    /// Set the own transponder state reported to peers. `None`
    /// resets to disabled/not-fitted. Out-of-range fields are
    /// rejected and keep the previous state (mirrors
    /// `set_ambient`); values ride the next client refresh or
    /// radio update.
    pub fn set_transponder(&mut self, transponder: Option<TransponderState>) -> Result<(), Error> {
        let Some(transponder) = transponder else {
            self.transponder = TransponderState::default();
            return Ok(());
        };
        if !transponder.valid() {
            return Err(Error::InvalidMessage);
        }
        self.transponder = transponder;
        Ok(())
    }
    /// Server-provided EAM radio preset (`SERVER_EAM_RADIO_PRESET` setting:
    /// a JSON string list of 11 `DCSRadioCustom` entries, upstream
    /// `Common/Network/Singletons/SyncedServerSettings.cs` decode and
    /// `DCSRadioSyncHandler.processServerCustomEAMRadio`, d01f540c).
    /// Returns `None` unless exactly 11 entries are present, slot 0 is
    /// DISABLED/INTERCOM, and every entry converts to a valid local radio.
    /// Cockpit-only fields (channel, freq modes, rxOnly, simul, volMode)
    /// have no standalone wire equivalent and are ignored; retransmit maps
    /// `expansion && rtMode != DISABLED(2)`; MIDS slots take upstream's
    /// forced 1030.1 MHz frequency. The server only populates the setting
    /// when `SERVER_EAM_RADIO_PRESET_ENABLED` is on (else an empty list).
    pub fn server_eam_preset(&self) -> Option<[Radio; RADIO_COUNT]> {
        let text = self.settings.get("SERVER_EAM_RADIO_PRESET")?;
        let custom: Vec<DcsRadioCustom> = serde_json::from_str(text).ok()?;
        if custom.len() != RADIO_COUNT
            || (custom[0].modulation != Modulation::DISABLED.0
                && custom[0].modulation != Modulation::INTERCOM.0)
        {
            return None;
        }
        let mut radios = disabled_radios();
        for (slot, entry) in radios.iter_mut().zip(custom) {
            *slot = radio_from_custom(entry)?;
        }
        Some(radios)
    }
    /// Server-advertised preset channels (`SERVER_PRESETS` setting:
    /// a JSON string map of normalized radio name to channels,
    /// upstream `SyncedServerSettings.Decode` /
    /// `ServerPresetChannel{Name, Frequency}` at d01f540c).
    /// Malformed JSON yields an empty list (upstream clears its
    /// map); entries are bounded (64 radios × 256 channels) and
    /// non-finite frequencies are dropped, where upstream keeps the
    /// raw values and filters per-radio at refresh time. The server
    /// only populates the setting when `SERVER_PRESETS_ENABLED` is
    /// on. Selection/channel commands are implemented by desktop/TOC
    /// adapters, not by this crate's `Session` API.
    pub fn server_preset_channels(&self) -> Vec<(String, Vec<ServerPresetChannel>)> {
        const MAX_RADIOS: usize = 64;
        const MAX_CHANNELS: usize = 256;
        #[derive(serde::Deserialize, Default)]
        struct RawPresetChannel {
            #[serde(default, rename = "Name", alias = "name")]
            name: String,
            #[serde(default, rename = "Frequency", alias = "frequency")]
            frequency: f64,
        }
        let Some(text) = self.settings.get("SERVER_PRESETS") else {
            return Vec::new();
        };
        let Ok(map) = serde_json::from_str::<BTreeMap<String, Vec<RawPresetChannel>>>(text) else {
            return Vec::new();
        };
        map.into_iter()
            .take(MAX_RADIOS)
            .map(|(key, channels)| {
                (
                    key,
                    channels
                        .into_iter()
                        .take(MAX_CHANNELS)
                        .filter(|channel| channel.frequency.is_finite())
                        .map(|channel| ServerPresetChannel {
                            name: sanitize_preset_name(&channel.name),
                            frequency_mhz: channel.frequency,
                        })
                        .collect(),
                )
            })
            .collect()
    }
    pub fn clients(&self) -> &BTreeMap<String, Map<String, Value>> {
        &self.clients
    }
    pub fn close(&mut self) {
        self.transport = None;
        self.coalition = None;
        self.radios = disabled_radios();
        self.clients.clear();
        self.client_sizes.clear();
        self.roster_bytes = 0;
        self.settings.clear();
        self.server_version = None;
        self.publish_voice_authorization();
    }

    /// Register UDP for this exact TCP session. Registration establishes server
    /// reachability, not coalition permission. PTT still requires authenticated,
    /// enabled radio state; control disconnect/cancellation invalidates it.
    /// Only one voice connection is active per session: starting a registration
    /// supersedes any previous connection immediately (fail-closed, even if this
    /// registration is then cancelled or fails), so stale sockets cannot reuse
    /// sequence numbers or flap the server's UDP endpoint.
    pub async fn open_voice(&self) -> Result<voice::VoiceConnection, voice::VoiceError> {
        let transport = self
            .transport
            .as_ref()
            .ok_or(voice::VoiceError::ControlDisconnected)?;
        let epoch = self
            .voice_epoch
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        voice::VoiceConnection::register(
            self.address,
            self.identity.id,
            self.voice_authorization.subscribe(),
            transport.liveness(),
            Arc::clone(&self.voice_epoch),
            epoch,
            self.options.operation_timeout,
        )
        .await
    }

    fn publish_voice_authorization(&self) {
        let previous = self.voice_authorization.borrow().revision;
        let mut authorization = voice::Authorization::disabled();
        // Never recycle a held-PTT revision, even in the theoretical overflow case.
        if let Some(revision) = previous.checked_add(1) {
            authorization.revision = revision;
            // Fail closed as a whole: if the receive policy cannot be built,
            // publish no transmit channels either.
            if self.coalition.is_some()
                && let Ok(policy) = self.receive_policy()
            {
                authorization.receive = Some(policy);
                for (slot, radio) in self.radios.iter().enumerate() {
                    if radio.modulation != Modulation::DISABLED
                        && (radio.modulation == Modulation::INTERCOM
                            || radio.frequency_hz > 10_000.0)
                    {
                        authorization.channels[slot] = Some(voice::Channel {
                            frequency: srs_protocol::voice::Frequency {
                                hz: radio.frequency_hz,
                                modulation: radio.modulation,
                                encryption: radio.encryption_key.unwrap_or(0),
                            },
                            unit_id: if radio.modulation == Modulation::INTERCOM
                                && radio.intercom_unit_id != 0
                            {
                                radio.intercom_unit_id
                            } else {
                                self.identity.unit_id
                            },
                        });
                    }
                }
            }
        } else {
            authorization.revision = u64::MAX;
        }
        self.voice_authorization.send_replace(authorization);
    }

    /// Password is borrowed and is not retained by the session or diagnostics.
    /// On rejection TCP stays connected as a spectator; on timeout/malformed
    /// responses TCP closes. The server selects Red/Blue based on the password.
    pub async fn authenticate(&mut self, password: &str) -> Result<Coalition, Error> {
        if self.transport.is_none() {
            return Err(Error::Disconnected);
        }
        if !self.setting_bool("EXTERNAL_AWACS_MODE", false)? {
            return Err(Error::EamDisabled);
        }
        if password.len() > 1024 {
            return Err(Error::InvalidOptions);
        }
        // One login attempt per connected spectator; leave first to switch sides.
        if self.coalition.is_some() {
            return Err(Error::InvalidOptions);
        }
        let mut transport = self.transport.take().ok_or(Error::Disconnected)?;
        let mut message = self.message(MessageType::EXTERNAL_AWACS_MODE_PASSWORD);
        message.external_awacs_mode_password = Some(password.into());
        transport.send(&message).await?;
        // Wipe the plaintext password copy before the message drops (the
        // encoded wire buffer is zeroized in `Transport::send`).
        if let Some(secret) = message.external_awacs_mode_password.as_mut() {
            secret.zeroize();
        }
        drop(message);
        let deadline = Instant::now() + self.options.operation_timeout;
        loop {
            let reply = timeout_at(deadline, transport.receive())
                .await
                .map_err(|_| Error::Timeout)??;
            if reply.message_type == MessageType::EXTERNAL_AWACS_MODE_PASSWORD {
                let coalition = reply
                    .client
                    .as_ref()
                    .and_then(|c| c.get("Coalition"))
                    .and_then(Value::as_u64)
                    .ok_or(Error::InvalidMessage)?;
                self.coalition = Coalition::parse(coalition)?;
                // A settings change received during login takes precedence.
                // Disabled EAM behaves exactly like the pre-send check: the
                // spectator stays connected. A malformed setting fails closed
                // and drops the transport.
                match self.setting_bool("EXTERNAL_AWACS_MODE", false) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.coalition = None;
                        self.transport = Some(transport);
                        self.publish_voice_authorization();
                        return Err(Error::EamDisabled);
                    }
                    Err(error) => {
                        self.coalition = None;
                        return Err(error);
                    }
                }
                self.transport = Some(transport);
                self.publish_voice_authorization();
                return self.coalition.ok_or(Error::AuthenticationRejected);
            }
            self.apply(reply)?;
        }
    }

    /// Send a complete 11-slot state. Success means TCP write completed, not an
    /// acknowledgement or a voice-delivery guarantee; inspect peer broadcasts.
    pub async fn set_radios(&mut self, radios: [Radio; RADIO_COUNT]) -> Result<(), Error> {
        if self.transport.is_none() {
            return Err(Error::Disconnected);
        }
        self.validate_update(&radios)?;
        let mut transport = self.transport.take().ok_or(Error::Disconnected)?;
        self.write_radios(&mut transport, radios).await?;
        self.transport = Some(transport);
        Ok(())
    }

    fn validate_update(&self, radios: &[Radio; RADIO_COUNT]) -> Result<(), Error> {
        if self.coalition.is_none() {
            return Err(Error::NotAuthenticated);
        }
        if !self.setting_bool("EXTERNAL_AWACS_MODE", false)? {
            return Err(Error::EamDisabled);
        }
        self.validate_radios(radios)?;
        Ok(())
    }

    async fn write_radios(
        &mut self,
        transport: &mut Transport,
        radios: [Radio; RADIO_COUNT],
    ) -> Result<(), Error> {
        let mut message = self.message(MessageType::RADIO_UPDATE);
        message.client = Some(model::client_wire(
            &self.identity,
            self.coalition,
            &radios,
            &self.ambient,
            &self.transponder,
        ));
        // Retuning releases held PTT before a slow control write can wait.
        self.voice_authorization.send_modify(|authorization| {
            authorization.revision = authorization.revision.saturating_add(1);
            authorization.channels = [None; RADIO_COUNT];
            authorization.receive = None;
        });
        transport.send(&message).await?;
        self.radios = radios;
        self.publish_voice_authorization();
        self.refresh_at = Instant::now() + REFRESH_INTERVAL;
        Ok(())
    }

    /// Leave EAM and explicitly reset the server's stored radio state.
    pub async fn leave_eam(&mut self) -> Result<(), Error> {
        let mut transport = self.transport.take().ok_or(Error::Disconnected)?;
        self.coalition = None;
        self.radios = disabled_radios();
        self.publish_voice_authorization();
        transport
            .send(&self.message(MessageType::EXTERNAL_AWACS_MODE_DISCONNECT))
            .await?;
        transport
            .send(&self.message(MessageType::RADIO_UPDATE))
            .await?;
        self.transport = Some(transport);
        Ok(())
    }

    /// Drive incoming state and 60-second radio refreshes. Idle servers need not
    /// send TCP pings. Callers must keep polling; cancellation closes the session.
    pub async fn next_event(&mut self) -> Result<Event, Error> {
        self.drive(None).await
    }

    /// Like `next_event`, with bounded local edits selected against an internally
    /// cancellation-safe read. Cancelling this outer method still closes TCP.
    pub async fn next_event_with_updates(
        &mut self,
        updates: &mut commands::RadioUpdates,
    ) -> Result<Event, Error> {
        self.drive(Some(updates)).await
    }

    async fn drive(
        &mut self,
        mut updates: Option<&mut commands::RadioUpdates>,
    ) -> Result<Event, Error> {
        let mut transport = self.transport.take().ok_or(Error::Disconnected)?;
        loop {
            if Instant::now() >= self.refresh_at {
                transport
                    .send(&self.message(MessageType::RADIO_UPDATE))
                    .await?;
                self.refresh_at = Instant::now() + REFRESH_INTERVAL;
            }
            // Idle deadline from the last send stamp (computed
            // after the refresh above so a just-sent update pushes
            // it out, exactly as upstream's `_lastSent` behaves).
            let idle_at =
                tokio::time::Instant::from_std(transport.last_sent() + self.options.idle_timeout);
            // Local edits are polled before inbound messages: a continuously
            // ready socket must not starve a queued edit (see RadioControl).
            let message = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(self.refresh_at) => continue,
                _ = tokio::time::sleep_until(idle_at) => return Err(Error::Disconnected),
                request = async {
                    match updates.as_mut() {
                        Some(updates) => updates.0.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(request) = request else { updates = None; continue; };
                    if request.reply.is_closed() { continue; }
                    let radios = if Instant::now() >= request.expires { Err(Error::Timeout) }
                        else { self.edited_radios(request.change) };
                    match radios {
                        Err(error) => { let _ = request.reply.send(Err(error)); }
                        Ok(radios) => {
                            if let Err(error) = self.write_radios(&mut transport, radios).await {
                                let _ = request.reply.send(Err(error));
                                return Err(error);
                            }
                            let _ = request.reply.send(Ok(commands::RadioSnapshot { radios: self.radios.clone(), revision: self.voice_authorization.borrow().revision }));
                        }
                    }
                    self.transport = Some(transport);
                    return Ok(Event::LocalRadioUpdate);
                },
                message = transport.receive() => message,
            };

            let event = self.apply(message?)?;
            if event == Event::EamDisabled {
                // Revocation drops local authorization before any further await.
                transport
                    .send(&self.message(MessageType::EXTERNAL_AWACS_MODE_DISCONNECT))
                    .await?;
            }
            if matches!(event, Event::EamDisabled | Event::RadiosAdjusted) {
                transport
                    .send(&self.message(MessageType::RADIO_UPDATE))
                    .await?;
            }
            self.transport = Some(transport);
            return Ok(event);
        }
    }

    fn message(&self, kind: MessageType) -> ControlMessage {
        let mut message = ControlMessage::new(kind, &self.options.compatibility_version);
        message.client = Some(model::client_wire(
            &self.identity,
            self.coalition,
            &self.radios,
            &self.ambient,
            &self.transponder,
        ));
        message
    }

    fn setting_bool_in(
        settings: &BTreeMap<String, String>,
        key: &str,
        default: bool,
    ) -> Result<bool, Error> {
        match settings.get(key).map(|v| v.trim()) {
            None => Ok(default),
            Some(v) if v.eq_ignore_ascii_case("true") => Ok(true),
            Some(v) if v.eq_ignore_ascii_case("false") => Ok(false),
            _ => Err(Error::InvalidMessage),
        }
    }

    fn setting_bool(&self, key: &str, default: bool) -> Result<bool, Error> {
        Self::setting_bool_in(&self.settings, key, default)
    }

    /// One parser for both paths: trimmed, signed (upstream `int.TryParse`
    /// semantics), missing is `None`. Received values that fail to parse are
    /// session errors; local validation treats unparseable as denying
    /// retransmission (`retransmit_allowed`), never as enabling it.
    fn retransmit_limit(settings: &BTreeMap<String, String>) -> Result<Option<i64>, Error> {
        match settings.get("RETRANSMISSION_NODE_LIMIT") {
            None => Ok(None),
            Some(value) => value
                .trim()
                .parse::<i64>()
                .map(Some)
                .map_err(|_| Error::InvalidMessage),
        }
    }

    fn retransmit_allowed(settings: &BTreeMap<String, String>) -> bool {
        matches!(Self::retransmit_limit(settings), Ok(Some(limit)) if limit > 0)
    }

    fn validate_radios(&self, radios: &[Radio; RADIO_COUNT]) -> Result<(), Error> {
        if radios[0].modulation != Modulation::DISABLED
            && radios[0].modulation != Modulation::INTERCOM
        {
            return Err(Error::InvalidRadio);
        }
        for radio in radios {
            radio.validate()?;
            if (radio.encryption_key.is_some()
                && !self.setting_bool("ALLOW_RADIO_ENCRYPTION", true)?)
                || (radio.intercom_unit_id != 0
                    && !self.setting_bool("ALLOW_INSTRUCTOR_MODE", false)?)
                || (radio.retransmit && !Self::retransmit_allowed(&self.settings))
            {
                return Err(Error::PolicyDenied);
            }
        }
        Ok(())
    }

    fn apply(&mut self, message: ControlMessage) -> Result<Event, Error> {
        if message.message_type == MessageType::VERSION_MISMATCH {
            return Err(Error::IncompatibleVersion);
        }
        let was_authenticated = self.coalition.is_some();
        let mut radios_adjusted = false;
        let mut receive_changed = false;
        // Validate message-level invariants before committing any settings or
        // roster side effects below, so a rejected message leaves the last
        // good snapshot intact.
        if message.message_type == MessageType::SYNC {
            let text = message
                .version
                .as_deref()
                .ok_or(Error::IncompatibleVersion)?;
            if version(text)? < version(&self.options.minimum_server_version)? {
                return Err(Error::IncompatibleVersion);
            }
            if message
                .clients
                .as_ref()
                .is_some_and(|clients| clients.len() > MAX_CLIENTS)
            {
                return Err(Error::ResourceLimit);
            }
            if message.clients.is_none() {
                return Err(Error::InvalidMessage);
            }
        }
        if let Some(settings) = message.server_settings {
            // Upstream merges settings, including partial updates. Bound the
            // accumulated map as well as each frame to prevent incremental growth.
            let mut combined = self.settings.clone();
            combined.extend(settings);
            if combined.len() > 4096
                || serde_json::to_vec(&combined)
                    .map_err(|_| Error::InvalidMessage)?
                    .len()
                    > MAX_SETTINGS_BYTES
            {
                return Err(Error::ResourceLimit);
            }
            receive_changed = [
                "STRICT_RADIO_ENCRYPTION",
                "IRL_RADIO_TX",
                "GLOBAL_LOBBY_FREQUENCIES",
            ]
            .iter()
            .any(|key| self.settings.get(*key) != combined.get(*key));
            // Validate the staged map (and compute adjustments on a clone)
            // before committing anything, so invalid values cannot poison
            // the retained settings or radios.
            self.receive_policy_in(&combined, &self.radios)?;
            let eam_enabled = Self::setting_bool_in(&combined, "EXTERNAL_AWACS_MODE", false)?;
            let encryption = Self::setting_bool_in(&combined, "ALLOW_RADIO_ENCRYPTION", true)?;
            let instructor = Self::setting_bool_in(&combined, "ALLOW_INSTRUCTOR_MODE", false)?;
            let retransmit = Self::retransmit_limit(&combined)?.is_some_and(|limit| limit > 0);
            let mut radios = self.radios.clone();
            for radio in &mut radios {
                if !encryption && radio.encryption_key.take().is_some() {
                    radios_adjusted = true;
                }
                if !instructor && radio.intercom_unit_id != 0 {
                    radio.intercom_unit_id = 0;
                    radios_adjusted = true;
                }
                if !retransmit && radio.retransmit {
                    radio.retransmit = false;
                    radios_adjusted = true;
                }
            }
            self.settings = combined;
            if eam_enabled {
                self.radios = radios;
            } else {
                self.coalition = None;
                self.radios = disabled_radios();
                radios_adjusted = false;
            }
        }
        let event = match message.message_type {
            MessageType::SYNC => {
                let text = message.version.ok_or(Error::IncompatibleVersion)?;
                if version(&text)? < version(&self.options.minimum_server_version)? {
                    return Err(Error::IncompatibleVersion);
                }
                let clients = message.clients.ok_or(Error::InvalidMessage)?;
                if clients.len() > MAX_CLIENTS {
                    return Err(Error::ResourceLimit);
                }
                // Stage the whole roster, then swap it in atomically: an
                // invalid entry must not leave a cleared/partial roster.
                let mut staged_clients: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
                let mut staged_sizes: BTreeMap<String, usize> = BTreeMap::new();
                let mut staged_bytes = 0usize;
                for client in clients {
                    Self::store_client_into(
                        client,
                        false,
                        &mut staged_clients,
                        &mut staged_sizes,
                        &mut staged_bytes,
                    )?;
                }
                self.clients = staged_clients;
                self.client_sizes = staged_sizes;
                self.roster_bytes = staged_bytes;
                self.server_version = Some(text);
                Event::Synchronized
            }
            MessageType::UPDATE | MessageType::RADIO_UPDATE => {
                let id = self.store_client(
                    message.client.ok_or(Error::InvalidMessage)?,
                    message.message_type == MessageType::UPDATE,
                )?;
                Event::ClientUpdated(id)
            }
            MessageType::CLIENT_DISCONNECT => {
                let client = message.client.ok_or(Error::InvalidMessage)?;
                let (key, id) = client_id(&client)?;
                let removed = self.clients.remove(key).is_some();
                self.roster_bytes -= self.client_sizes.remove(key).unwrap_or(0);
                // Only report peers that were actually in the roster;
                // unknown disconnects must not trigger speaker teardown.
                if removed {
                    Event::ClientDisconnected(id)
                } else {
                    Event::Ignored(MessageType::CLIENT_DISCONNECT)
                }
            }
            MessageType::SERVER_SETTINGS => Event::SettingsUpdated,
            kind => Event::Ignored(kind),
        };
        // Event precedence for combined messages is intentional and ordered:
        // EAM revocation outranks a radio adjustment, which outranks the
        // transport message's own event. Callers needing the underlying
        // roster/settings state read `clients()`/`settings()` snapshots.
        if was_authenticated && self.coalition.is_none() {
            self.publish_voice_authorization();
            Ok(Event::EamDisabled)
        } else if radios_adjusted {
            self.publish_voice_authorization();
            Ok(Event::RadiosAdjusted)
        } else {
            if receive_changed {
                self.publish_voice_authorization();
            }
            Ok(event)
        }
    }

    fn store_client(
        &mut self,
        client: Map<String, Value>,
        metadata: bool,
    ) -> Result<ClientId, Error> {
        Self::store_client_into(
            client,
            metadata,
            &mut self.clients,
            &mut self.client_sizes,
            &mut self.roster_bytes,
        )
    }

    fn store_client_into(
        mut client: Map<String, Value>,
        metadata: bool,
        clients: &mut BTreeMap<String, Map<String, Value>>,
        client_sizes: &mut BTreeMap<String, usize>,
        roster_bytes: &mut usize,
    ) -> Result<ClientId, Error> {
        let (key, id) = client_id(&client)?;
        let key = key.to_owned();
        if metadata {
            client.remove("RadioInfo");
        }
        if (metadata || client.get("RadioInfo").is_none_or(Value::is_null))
            && let Some(radios) = clients.get(&key).and_then(|c| c.get("RadioInfo"))
        {
            client.insert("RadioInfo".into(), radios.clone());
        }
        let size = serde_json::to_vec(&client)
            .map_err(|_| Error::InvalidMessage)?
            .len();
        let total = *roster_bytes - client_sizes.get(&key).copied().unwrap_or(0) + size;
        if size > MAX_CLIENT_BYTES
            || total > MAX_ROSTER_BYTES
            || (!clients.contains_key(&key) && clients.len() >= MAX_CLIENTS)
        {
            return Err(Error::ResourceLimit);
        }
        clients.insert(key.clone(), client);
        client_sizes.insert(key, size);
        *roster_bytes = total;
        Ok(id)
    }
}

fn client_id(client: &Map<String, Value>) -> Result<(&str, ClientId), Error> {
    let text = client
        .get("ClientGuid")
        .and_then(Value::as_str)
        .ok_or(Error::InvalidMessage)?;
    let id = ClientId::from_bytes(text.as_bytes()).map_err(|_| Error::InvalidMessage)?;
    Ok((text, id))
}
