#![forbid(unsafe_code)]
//! Optional SRS-compatible server: TCP control plane plus the UDP
//! voice relay (phases A/B).
//!
//! Behaviour mirrors upstream `ServerSync`/`SRSClientSession`
//! (`Common/Network/Server` at pinned `d01f540c`): first-message
//! registration with the 1.9.0.0 minimum-version gate, SYNC replies
//! with the full roster + settings dict, metadata/radio update
//! merging with the 175 s forced-refresh suppression window,
//! External AWACS Mode coalition passwords (Blue = 2, Red = 1,
//! spectator/rejected = 0), and disconnect broadcasts. Client state
//! is retained as generic JSON (the upstream `SRClientBase` object
//! verbatim, mutated field-wise like upstream) and re-broadcast in
//! upstream's subset shapes.
//!
//! Deliberate limits:
//! gateway message types are ignored; a slow client's bounded
//! outbox (256 frames) disconnects it instead of upstream's 50 MB
//! pending-buffer rule; malformed frames are dropped like upstream
//! but an oversized (>1 MiB) frame disconnects (fail-closed here,
//! upstream has no cap); coalition passwords are never sent in the
//! settings dict (upstream's `ToDictionary` includes them — we send
//! empty strings instead); no administration, persistence, UPnP,
//! HTTP, or transmission logging.

use serde_json::{Map, Value, json};
use srs_protocol::control::{ControlMessage, MAX_FRAME_BYTES, MessageType};
use srs_protocol::voice::{Frequency, VoicePacket};
use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};

/// Compatibility version declared to clients (separate from the
/// Rust package version, like upstream's `UpdaterChecker.VERSION`).
pub const DEFAULT_VERSION: &str = "2.4.1.0";
const MINIMUM_VERSION: &str = "1.9.0.0";
const MAX_CLIENTS: usize = 1024;
const OUTBOX_FRAMES: usize = 256;
/// Upstream `CLIENT_UPDATE_INTERVAL_LIMIT - 5` (180 s - 5 s): a
/// forced full/meta rebroadcast at most this often per client.
const FORCED_REFRESH: Duration = Duration::from_secs(175);

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: IpAddr,
    pub port: u16,
    pub eam_enabled: bool,
    pub blue_password: String,
    pub red_password: String,
    pub version: String,
    /// Frequencies (Hz) looped back to the sender (upstream
    /// `TEST_FREQUENCIES`).
    pub test_frequencies_hz: Vec<f64>,
    /// Frequencies (Hz) every voice endpoint may hear regardless
    /// of tuning/coalition (upstream `GLOBAL_LOBBY_FREQUENCIES`).
    pub global_frequencies_hz: Vec<f64>,
    /// Maximum retransmission hop count; packets with a higher
    /// relay count are dropped (upstream
    /// `RETRANSMISSION_NODE_LIMIT`; 0 = originals only).
    pub retransmission_node_limit: i64,
    /// Coalition-mismatched audio is dropped when true (upstream
    /// `COALITION_AUDIO_SECURITY`, default false).
    pub coalition_audio_security: bool,
    /// Only exact key matches count as decryptable for routing
    /// preference (upstream `STRICT_RADIO_ENCRYPTION`); routing
    /// still forwards undecryptable matches either way.
    pub strict_radio_encryption: bool,
    /// Spectator (coalition 0) transmissions are dropped when
    /// true (upstream `SPECTATORS_AUDIO_DISABLED`, default false).
    pub spectators_audio_disabled: bool,
    /// Extra settings-dict entries from a config file (upstream
    /// `server.cfg` keys this server does not enforce), sent to
    /// clients verbatim. Secret keys (coalition passwords, HTTP
    /// API key) are never included.
    pub settings_overrides: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: IpAddr::from([0, 0, 0, 0]),
            port: 5002,
            eam_enabled: false,
            blue_password: String::new(),
            red_password: String::new(),
            version: DEFAULT_VERSION.into(),
            test_frequencies_hz: vec![247.2e6, 120.3e6],
            global_frequencies_hz: vec![248.22e6],
            retransmission_node_limit: 0,
            coalition_audio_security: false,
            strict_radio_encryption: false,
            spectators_audio_disabled: false,
            settings_overrides: BTreeMap::new(),
        }
    }
}

struct ClientState {
    client: Map<String, Value>,
    outbox: mpsc::Sender<Vec<u8>>,
    last_full: Instant,
    last_meta: Instant,
}

struct Shared {
    /// RwLock so the config watcher can swap settings live
    /// (bind/port/version-of-listener are fixed at bind time;
    /// reloaded values apply to auth/routing/settings only).
    config: std::sync::RwLock<Config>,
    bound_port: u16,
    clients: Mutex<BTreeMap<String, ClientState>>,
    /// Voice endpoints by client guid (upstream `VoipPort`),
    /// learned from identity/voice datagrams.
    voice: Mutex<BTreeMap<String, SocketAddr>>,
}

fn config_snapshot(shared: &Arc<Shared>) -> Config {
    shared
        .config
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub struct Server {
    listener: TcpListener,
    udp: Arc<tokio::net::UdpSocket>,
    shared: Arc<Shared>,
}

impl Server {
    pub async fn bind(config: Config) -> std::io::Result<(Self, SocketAddr)> {
        let listener = TcpListener::bind((config.bind, config.port)).await?;
        let addr = listener.local_addr()?;
        // SRS voice shares the control port number (UDP).
        let udp = Arc::new(tokio::net::UdpSocket::bind(addr).await?);
        Ok((
            Self {
                listener,
                udp,
                shared: Arc::new(Shared {
                    bound_port: addr.port(),
                    config: std::sync::RwLock::new(config),
                    clients: Mutex::new(BTreeMap::new()),
                    voice: Mutex::new(BTreeMap::new()),
                }),
            },
            addr,
        ))
    }

    /// Watch a stock-format config file for changes (mtime+size
    /// poles every 2 s): on change, re-parse onto the current
    /// config, swap it in, and rebroadcast the settings dict
    /// (upstream `HandleServerSettingsMessage` role). Parse
    /// failures keep the previous config and are reported on
    /// stderr. Bind/port of the live listeners never change.
    pub fn watch_config(&self, path: std::path::PathBuf) {
        let shared = self.shared.clone();
        tokio::spawn(async move {
            fn signature(path: &std::path::Path) -> Option<(u64, std::time::SystemTime)> {
                let meta = std::fs::metadata(path).ok()?;
                Some((meta.len(), meta.modified().ok()?))
            }
            let mut last = signature(&path);
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(sig) = signature(&path) else {
                    continue;
                };
                if Some(sig) == last {
                    continue;
                }
                last = Some(sig);
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                match parse_config_str(&text, config_snapshot(&shared)) {
                    Ok(new_config) => {
                        *shared
                            .config
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = new_config;
                        eprintln!("srs-server: reloaded config from {}", path.display());
                        let mut settings = outgoing(&shared, MessageType::SERVER_SETTINGS);
                        settings.server_settings = Some(settings_dict(&shared));
                        broadcast(&shared, &settings, None).await;
                    }
                    Err(error) => {
                        eprintln!("srs-server: config reload ignored ({error})");
                    }
                }
            }
        });
    }

    pub async fn run(self) {
        let shared = self.shared.clone();
        let udp = self.udp.clone();
        tokio::spawn(async move {
            voice_loop(shared, udp).await;
        });
        loop {
            let Ok((stream, _)) = self.listener.accept().await else {
                continue;
            };
            let shared = self.shared.clone();
            tokio::spawn(async move {
                let _ = handle_connection(shared, stream).await;
            });
        }
    }
}

struct Conn {
    /// Registered guid for this connection (None until first
    /// successful registration, and forever for duplicate-guid
    /// connections, mirroring upstream's session state).
    guid: Option<String>,
    outbox: mpsc::Sender<Vec<u8>>,
}

async fn handle_connection(shared: Arc<Shared>, stream: TcpStream) -> std::io::Result<()> {
    let (mut read_half, mut write_half) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(OUTBOX_FRAMES);
    let writer = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if write_half.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let mut conn = Conn {
        guid: None,
        outbox: tx,
    };
    let mut reader = BufReader::new(&mut read_half);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        let n = match reader.read_until(b'\n', &mut line).await {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        if line.len() > MAX_FRAME_BYTES + 2 {
            break;
        }
        let Ok(message) = ControlMessage::decode_json(&line) else {
            // Upstream drops unparseable lines and keeps the session.
            continue;
        };
        if !handle_message(&shared, &mut conn, message).await {
            break;
        }
    }
    cleanup(&shared, &conn).await;
    drop(conn);
    // Flush queued frames (e.g. VERSION_MISMATCH sent just before
    // closing) instead of aborting the writer mid-write; the
    // writer ends once every outbox sender is dropped.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}

async fn cleanup(shared: &Arc<Shared>, conn: &Conn) {
    let Some(guid) = &conn.guid else {
        return;
    };
    let removed = {
        let mut clients = shared.clients.lock().await;
        clients.remove(guid)
    };
    shared.voice.lock().await.remove(guid);
    if let Some(state) = removed {
        let mut message = outgoing(shared, MessageType::CLIENT_DISCONNECT);
        message.client = Some(state.client);
        broadcast(shared, &message, None).await;
    }
}

/// Snapshot outboxes (minus `except`), then queue the encoded frame
/// to each. Full outboxes are evicted (their sessions then end and
/// their own cleanup broadcasts the disconnect).
async fn broadcast(shared: &Arc<Shared>, message: &ControlMessage, except: Option<&str>) {
    let Ok(bytes) = message.encode() else {
        return;
    };
    let targets: Vec<(String, mpsc::Sender<Vec<u8>>)> = {
        let clients = shared.clients.lock().await;
        clients
            .iter()
            .filter(|(guid, _)| Some(guid.as_str()) != except)
            .map(|(guid, state)| (guid.clone(), state.outbox.clone()))
            .collect()
    };
    let mut evict = Vec::new();
    for (guid, tx) in targets {
        if tx.try_send(bytes.clone()).is_err() {
            // Full (slow consumer) or closed: evict; its handler
            // then ends and cleanup finds it already gone.
            evict.push(guid);
        }
    }
    if !evict.is_empty() {
        let mut clients = shared.clients.lock().await;
        for guid in evict {
            clients.remove(&guid);
        }
    }
}

/// Fresh outgoing envelope with this server's declared version
/// (upstream stamps `Version` on every encode).
fn outgoing(shared: &Arc<Shared>, message_type: MessageType) -> ControlMessage {
    let version = shared
        .config
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .version
        .clone();
    ControlMessage::new(message_type, version)
}

fn send_conn(conn: &Conn, message: &ControlMessage) {
    if let Ok(bytes) = message.encode() {
        let _ = conn.outbox.try_send(bytes);
    }
}

/// Returns false when the connection must close.
async fn handle_message(shared: &Arc<Shared>, conn: &mut Conn, message: ControlMessage) -> bool {
    if conn.guid.is_none() && !register(shared, conn, &message).await.unwrap_or(true) {
        return false;
    }
    let msg_client = message.client.clone().unwrap_or_default();
    let msg_guid = msg_client
        .get("ClientGuid")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match message.message_type {
        MessageType::PING => {}
        MessageType::UPDATE => {
            if let Some(guid) = &conn.guid {
                let changed = meta_merge(shared, guid, &msg_client, true).await;
                if !changed && full_stale(shared, guid).await {
                    send_full_update(shared, guid).await;
                }
            }
        }
        MessageType::RADIO_UPDATE => {
            if let Some(guid) = &conn.guid {
                handle_radio_update(shared, guid, &msg_client).await;
            }
        }
        MessageType::SYNC => {
            let clients: Vec<Map<String, Value>> = {
                let clients = shared.clients.lock().await;
                clients.values().map(|state| state.client.clone()).collect()
            };
            let mut reply = outgoing(shared, MessageType::SYNC);
            reply.clients = Some(clients);
            reply.server_settings = Some(settings_dict(shared));
            send_conn(conn, &reply);
            // Rebroadcast the joining client's state to everyone.
            let mut subset = subset_client(&msg_client, true);
            if !subset.contains_key("RadioInfo") {
                subset.insert("RadioInfo".into(), empty_radio_info());
            }
            let mut update = outgoing(shared, MessageType::RADIO_UPDATE);
            update.client = Some(subset);
            broadcast(shared, &update, None).await;
        }
        MessageType::SERVER_SETTINGS => {
            let mut settings = outgoing(shared, MessageType::SERVER_SETTINGS);
            settings.server_settings = Some(settings_dict(shared));
            broadcast(shared, &settings, None).await;
        }
        MessageType::EXTERNAL_AWACS_MODE_PASSWORD => {
            handle_eam_password(shared, conn, &message, &msg_client, msg_guid.as_deref()).await;
        }
        MessageType::EXTERNAL_AWACS_MODE_DISCONNECT => {
            handle_eam_disconnect(shared, conn, &msg_client, msg_guid.as_deref()).await;
        }
        _ => {}
    }
    true
}

/// Mirrors upstream `HandleConnectedClient`. Returns Ok(false) when
/// the connection must close (unversioned or below minimum).
async fn register(
    shared: &Arc<Shared>,
    conn: &mut Conn,
    message: &ControlMessage,
) -> std::io::Result<bool> {
    let Some(client) = &message.client else {
        return Ok(true);
    };
    let Some(guid) = client.get("ClientGuid").and_then(Value::as_str) else {
        return Ok(true);
    };
    {
        let clients = shared.clients.lock().await;
        if clients.contains_key(guid) {
            // Duplicate-guid connection: upstream leaves its session
            // guid unset; messages still flow (SYNC/EAM by message
            // guid) but meta/radio handlers no-op.
            return Ok(true);
        }
    }
    let Some(version) = &message.version else {
        return Ok(false);
    };
    let Some(parts) = version_parts(version) else {
        return Ok(true);
    };
    if parts < version_parts(MINIMUM_VERSION).unwrap_or([0; 4]) {
        send_conn(conn, &outgoing(shared, MessageType::VERSION_MISMATCH));
        return Ok(false);
    }
    let mut clients = shared.clients.lock().await;
    if clients.len() >= MAX_CLIENTS {
        return Ok(false);
    }
    let stale = Instant::now()
        .checked_sub(Duration::from_secs(400))
        .unwrap_or_else(Instant::now);
    clients.insert(
        guid.to_owned(),
        ClientState {
            client: client.clone(),
            outbox: conn.outbox.clone(),
            last_full: stale,
            last_meta: stale,
        },
    );
    conn.guid = Some(guid.to_owned());
    Ok(true)
}

fn version_parts(value: &str) -> Option<[i32; 4]> {
    let mut result = [-1; 4];
    let mut count = 0;
    for (i, part) in value.split('.').enumerate() {
        if i >= 4 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        result[i] = part.parse().ok()?;
        count += 1;
    }
    (count >= 2).then_some(result)
}

fn meta_equal(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    [
        "Coalition",
        "Seat",
        "Name",
        "DISEntityId",
        "AllowRecord",
        "ClientGuid",
    ]
    .iter()
    .all(|key| a.get(*key) == b.get(*key))
        && a.get("LatLngPosition") == b.get("LatLngPosition")
}

/// Copies metadata fields into the stored client (upstream
/// `HandleClientMetaDataUpdate`); broadcasts the UPDATE subset
/// when `send` and the change/staleness gate passes. Returns the
/// metadata-changed flag upstream's callers use.
async fn meta_merge(
    shared: &Arc<Shared>,
    guid: &str,
    msg_client: &Map<String, Value>,
    send: bool,
) -> bool {
    let mut pending_subset: Option<Map<String, Value>> = None;
    let changed = {
        let mut clients = shared.clients.lock().await;
        let Some(state) = clients.get_mut(guid) else {
            return false;
        };
        let changed = !meta_equal(&state.client, msg_client);
        if changed || state.last_meta.elapsed() > FORCED_REFRESH {
            for field in [
                "Name",
                "Coalition",
                "LatLngPosition",
                "Seat",
                "AllowRecord",
                "DISEntityId",
            ] {
                match msg_client.get(field) {
                    Some(value) => {
                        state.client.insert(field.to_string(), value.clone());
                    }
                    None => {
                        if field == "LatLngPosition" {
                            state.client.insert(field.to_string(), json!({}));
                        } else {
                            state.client.remove(field);
                        }
                    }
                }
            }
            if send {
                state.last_meta = Instant::now();
                pending_subset = Some(subset_client(&state.client, false));
            }
        }
        changed
    };
    if let Some(client) = pending_subset {
        let mut update = outgoing(shared, MessageType::UPDATE);
        update.client = Some(client);
        broadcast(shared, &update, None).await;
    }
    changed
}

async fn full_stale(shared: &Arc<Shared>, guid: &str) -> bool {
    let clients = shared.clients.lock().await;
    clients
        .get(guid)
        .is_some_and(|state| state.last_full.elapsed() > FORCED_REFRESH)
}

async fn send_full_update(shared: &Arc<Shared>, guid: &str) {
    let subset = {
        let mut clients = shared.clients.lock().await;
        let Some(state) = clients.get_mut(guid) else {
            return;
        };
        state.last_full = Instant::now();
        state.last_meta = Instant::now();
        subset_client(&state.client, true)
    };
    let mut update = outgoing(shared, MessageType::RADIO_UPDATE);
    update.client = Some(subset);
    broadcast(shared, &update, None).await;
}

async fn handle_radio_update(shared: &Arc<Shared>, guid: &str, msg_client: &Map<String, Value>) {
    let meta_changed = meta_merge(shared, guid, msg_client, false).await;
    let incoming = msg_client
        .get("RadioInfo")
        .cloned()
        .unwrap_or_else(empty_radio_info);
    let (radio_changed, stale) = {
        let mut clients = shared.clients.lock().await;
        let Some(state) = clients.get_mut(guid) else {
            return;
        };
        let stored = state
            .client
            .get("RadioInfo")
            .cloned()
            .unwrap_or_else(empty_radio_info);
        let changed = !radio_info_equal(&stored, &incoming);
        state.client.insert("RadioInfo".into(), incoming);
        let stale = state.last_full.elapsed() > FORCED_REFRESH;
        (changed, stale)
    };
    if meta_changed || radio_changed || stale {
        send_full_update(shared, guid).await;
    }
}

/// Upstream's rebroadcast subset (`SRClientBase` fields listed in
/// `SendFullRadioUpdate`/metadata replies; nulls are omitted).
fn subset_client(client: &Map<String, Value>, include_radios: bool) -> Map<String, Value> {
    let mut subset = Map::new();
    for field in [
        "ClientGuid",
        "Coalition",
        "Name",
        "LatLngPosition",
        "Seat",
        "AllowRecord",
        "Gateway",
        "DISEntityId",
    ] {
        if let Some(value) = client.get(field) {
            subset.insert(field.to_string(), value.clone());
        }
    }
    if include_radios {
        let info = client
            .get("RadioInfo")
            .cloned()
            .unwrap_or_else(empty_radio_info);
        subset.insert("RadioInfo".into(), info);
    }
    subset
}

/// Default `PlayerRadioInfoBase` JSON (11 default radios).
fn empty_radio_info() -> Value {
    let radio = || {
        json!({
            "enc": false,
            "encKey": 0,
            "freq": 1.0,
            "modulation": 3,
            "retransmit": false,
            "secFreq": 1.0,
            "IntercomUnitId": 0,
            "Model": "",
            "Name": ""
        })
    };
    json!({
        "ambient": { "vol": 0.0, "abType": "" },
        "iff": { "control": 2, "mic": -1, "mode1": -1, "mode2": -1, "mode3": -1, "mode4": false, "status": 0 },
        "radios": (0..11).map(|_| radio()).collect::<Vec<_>>(),
        "unit": "",
        "unitId": 0
    })
}

fn num(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(0.0)
}

fn radio_info_equal(a: &Value, b: &Value) -> bool {
    let close = |x: Option<&Value>, y: Option<&Value>| (num(x) - num(y)).abs() < 500.0;
    if a.get("unit") != b.get("unit") || num(a.get("unitId")) != num(b.get("unitId")) {
        return false;
    }
    if a.get("iff") != b.get("iff") || a.get("ambient") != b.get("ambient") {
        return false;
    }
    let (Some(radios_a), Some(radios_b)) = (
        a.get("radios").and_then(Value::as_array),
        b.get("radios").and_then(Value::as_array),
    ) else {
        return a.get("radios") == b.get("radios");
    };
    radios_a.len() == radios_b.len()
        && radios_a.iter().zip(radios_b).all(|(x, y)| {
            close(x.get("freq"), y.get("freq"))
                && close(x.get("secFreq"), y.get("secFreq"))
                && x.get("modulation") == y.get("modulation")
                && x.get("enc") == y.get("enc")
                && num(x.get("encKey")) == num(y.get("encKey"))
                && x.get("retransmit") == y.get("retransmit")
                && x.get("Model") == y.get("Model")
                && num(x.get("IntercomUnitId")) == num(y.get("IntercomUnitId"))
        })
}

async fn handle_eam_password(
    shared: &Arc<Shared>,
    conn: &Conn,
    message: &ControlMessage,
    msg_client: &Map<String, Value>,
    msg_guid: Option<&str>,
) {
    let config = config_snapshot(shared);
    let mut coalition = 0;
    if config.eam_enabled
        && let Some(password) = &message.external_awacs_mode_password
        && !password.trim().is_empty()
    {
        if password == &config.blue_password && !config.blue_password.is_empty() {
            coalition = 2;
        } else if password == &config.red_password && !config.red_password.is_empty() {
            coalition = 1;
        }
    }
    let mut stored_subset: Option<Map<String, Value>> = None;
    if let Some(guid) = msg_guid {
        let mut clients = shared.clients.lock().await;
        if let Some(state) = clients.get_mut(guid) {
            state
                .client
                .insert("Coalition".into(), Value::from(coalition));
            if let Some(name) = msg_client.get("Name") {
                state.client.insert("Name".into(), name.clone());
            }
            stored_subset = Some(subset_client(&state.client, false));
        }
    }
    let mut reply_client = Map::new();
    reply_client.insert("Coalition".into(), Value::from(coalition));
    let mut reply = outgoing(shared, MessageType::EXTERNAL_AWACS_MODE_PASSWORD);
    reply.client = Some(reply_client);
    send_conn(conn, &reply);
    if let Some(client) = stored_subset {
        let mut update = outgoing(shared, MessageType::UPDATE);
        update.client = Some(client);
        broadcast(shared, &update, None).await;
    }
}

async fn handle_eam_disconnect(
    shared: &Arc<Shared>,
    conn: &Conn,
    msg_client: &Map<String, Value>,
    msg_guid: Option<&str>,
) {
    let Some(guid) = msg_guid else {
        return;
    };
    {
        let mut clients = shared.clients.lock().await;
        let Some(state) = clients.get_mut(guid) else {
            return;
        };
        state.client.insert("Coalition".into(), Value::from(0));
        state
            .client
            .insert("Name".into(), Value::String(String::new()));
    }
    let mut subset = subset_client(msg_client, false);
    subset.insert("RadioInfo".into(), empty_radio_info());
    let mut update = outgoing(shared, MessageType::RADIO_UPDATE);
    update.client = Some(subset);
    broadcast(shared, &update, conn.guid.as_deref()).await;
}

/// UDP voice router (upstream `UDPVoiceRouter`): 22-byte identity
/// datagrams register the sender endpoint and are echoed back;
/// voice packets are forwarded verbatim to every endpoint whose
/// stored radios can hear any carried frequency segment (plus
/// global/test-frequency and gateway rules).
async fn voice_loop(shared: Arc<Shared>, socket: Arc<tokio::net::UdpSocket>) {
    let mut buf = vec![0u8; 65536];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            continue;
        };
        let raw = &buf[..n];
        if n == 22 {
            let guid = String::from_utf8_lossy(raw).into_owned();
            if shared.clients.lock().await.contains_key(&guid) {
                shared.voice.lock().await.insert(guid, from);
            }
            let _ = socket.send_to(raw, from).await;
        } else if n > 22 {
            route_voice_packet(&shared, &socket, raw, from).await;
        }
    }
}

fn flag(client: &Map<String, Value>, key: &str) -> bool {
    client.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn freq_close(a: f64, b: f64) -> bool {
    (a - b).abs() < 500.0
}

/// Upstream `PlayerRadioInfoBase.CanHearTransmission` (non-null
/// result only; undecryptable matches still count as hearing —
/// the receiving client renders those as noise).
fn can_hear(info: &Value, segment: &Frequency, packet_unit_id: u32, strict: bool) -> bool {
    let Some(radios) = info.get("radios").and_then(Value::as_array) else {
        return false;
    };
    let own_unit = num(info.get("unitId")) as u32;
    let mut best_match = false;
    for radio in radios {
        let recv_mod = num(radio.get("modulation")) as u8;
        if segment.modulation == srs_protocol::voice::Modulation::DISABLED
            || recv_mod == srs_protocol::voice::Modulation::DISABLED.0
        {
            continue;
        }
        if recv_mod == srs_protocol::voice::Modulation::INTERCOM.0
            && segment.modulation == srs_protocol::voice::Modulation::INTERCOM
        {
            let intercom_unit = num(radio.get("IntercomUnitId")) as u32;
            if packet_unit_id > 0 && (own_unit == packet_unit_id || intercom_unit == packet_unit_id)
            {
                return true;
            }
            continue;
        }
        let recv_freq = num(radio.get("freq"));
        let recv_secondary = num(radio.get("secFreq"));
        let decryptable = (if radio.get("enc").and_then(Value::as_bool).unwrap_or(false) {
            num(radio.get("encKey"))
        } else {
            0.0
        }) == f64::from(segment.encryption)
            || (!strict && segment.encryption == 0);
        if freq_close(recv_freq, segment.hz)
            && recv_mod == segment.modulation.0
            && recv_freq > 10_000.0
        {
            if decryptable {
                return true;
            }
            best_match = true;
        }
        if freq_close(recv_secondary, segment.hz) && recv_secondary > 10_000.0 {
            if decryptable {
                return true;
            }
            best_match = true;
        }
    }
    best_match
}

async fn route_voice_packet(
    shared: &Arc<Shared>,
    socket: &Arc<tokio::net::UdpSocket>,
    raw: &[u8],
    from: SocketAddr,
) {
    let guid = String::from_utf8_lossy(&raw[raw.len() - 22..]).into_owned();
    let (sender_coalition, gateway_client, muted) = {
        let clients = shared.clients.lock().await;
        let Some(state) = clients.get(&guid) else {
            return;
        };
        (
            state
                .client
                .get("Coalition")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            flag(&state.client, "GatewayClient"),
            flag(&state.client, "Muted"),
        )
    };
    if !gateway_client {
        shared.voice.lock().await.insert(guid.clone(), from);
    }
    let config = config_snapshot(shared);
    if (sender_coalition == 0 && config.spectators_audio_disabled) || muted {
        return;
    }
    let Ok(packet) = VoicePacket::decode(raw) else {
        return;
    };
    if i64::from(packet.retransmission_count) > config.retransmission_node_limit {
        return;
    }
    struct Peer {
        guid: String,
        coalition: i64,
        gateway: bool,
        radio_info: Option<Value>,
    }
    let peers: Vec<Peer> = {
        let clients = shared.clients.lock().await;
        clients
            .iter()
            .filter(|(peer_guid, _)| peer_guid.as_str() != guid)
            .map(|(peer_guid, state)| Peer {
                guid: peer_guid.clone(),
                coalition: state
                    .client
                    .get("Coalition")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                gateway: flag(&state.client, "Gateway"),
                radio_info: state.client.get("RadioInfo").cloned(),
            })
            .collect()
    };
    let endpoints = shared.voice.lock().await.clone();
    let mut targets: HashSet<SocketAddr> = HashSet::new();
    // Test frequencies loop back to the sender.
    if let Some(endpoint) = endpoints.get(&guid)
        && packet.frequencies.iter().any(|segment| {
            config
                .test_frequencies_hz
                .iter()
                .any(|test| freq_close(*test, segment.hz))
        })
    {
        targets.insert(*endpoint);
    }
    for peer in &peers {
        let Some(endpoint) = endpoints.get(&peer.guid) else {
            continue;
        };
        let global = packet.frequencies.iter().any(|segment| {
            config
                .global_frequencies_hz
                .iter()
                .any(|global| freq_close(*global, segment.hz))
        });
        if global || peer.gateway {
            targets.insert(*endpoint);
            continue;
        }
        if config.coalition_audio_security && peer.coalition != sender_coalition {
            continue;
        }
        if let Some(info) = &peer.radio_info
            && packet.frequencies.iter().any(|segment| {
                can_hear(
                    info,
                    segment,
                    packet.unit_id,
                    config.strict_radio_encryption,
                )
            })
        {
            targets.insert(*endpoint);
        }
    }
    for endpoint in targets {
        let _ = socket.send_to(raw, endpoint).await;
    }
}

/// Parses stock-format `server.cfg` text (`[section]` headers,
/// `KEY = value` lines, `;`/`#` comments) onto `base`. Typed keys
/// map to fields; every other key lands in `settings_overrides`
/// for verbatim dict passthrough. Section names are ignored (the
/// stock keys are unambiguous across its sections). Errors name
/// the offending line.
pub fn parse_config_str(text: &str, base: Config) -> Result<Config, String> {
    let mut config = base;
    let parse_bool = |key: &str, value: &str, line: usize| -> Result<bool, String> {
        match value.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(format!("line {line}: {key} is not a boolean: {value:?}")),
        }
    };
    let parse_mhz = |key: &str, value: &str, line: usize| -> Result<Vec<f64>, String> {
        let mut out = Vec::new();
        for part in value.split(',') {
            match part.trim().parse::<f64>() {
                Ok(mhz) => out.push(mhz * 1e6),
                Err(_) => {
                    return Err(format!(
                        "line {line}: {key} entry is not a number: {part:?}"
                    ));
                }
            }
        }
        Ok(out)
    };
    for (index, raw_line) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with(';')
            || line.starts_with('#')
            || line.starts_with('[')
        {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {line_no}: expected KEY = value: {line:?}"));
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "SERVER_PORT" => {
                config.port = value
                    .parse()
                    .map_err(|_| format!("line {line_no}: SERVER_PORT is not a port: {value:?}"))?;
            }
            "SERVER_IP" => {
                config.bind = value
                    .parse()
                    .map_err(|_| format!("line {line_no}: SERVER_IP is not an IP: {value:?}"))?;
            }
            "EXTERNAL_AWACS_MODE" => config.eam_enabled = parse_bool(key, value, line_no)?,
            "EXTERNAL_AWACS_MODE_BLUE_PASSWORD" => config.blue_password = value.to_owned(),
            "EXTERNAL_AWACS_MODE_RED_PASSWORD" => config.red_password = value.to_owned(),
            "TEST_FREQUENCIES" => config.test_frequencies_hz = parse_mhz(key, value, line_no)?,
            "GLOBAL_LOBBY_FREQUENCIES" => {
                config.global_frequencies_hz = parse_mhz(key, value, line_no)?;
            }
            "RETRANSMISSION_NODE_LIMIT" => {
                config.retransmission_node_limit = value.parse().map_err(|_| {
                    format!(
                        "line {line_no}: RETRANSMISSION_NODE_LIMIT is not an integer: {value:?}"
                    )
                })?;
            }
            "COALITION_AUDIO_SECURITY" => {
                config.coalition_audio_security = parse_bool(key, value, line_no)?;
            }
            "STRICT_RADIO_ENCRYPTION" => {
                config.strict_radio_encryption = parse_bool(key, value, line_no)?;
            }
            "SPECTATORS_AUDIO_DISABLED" => {
                config.spectators_audio_disabled = parse_bool(key, value, line_no)?;
            }
            _ => {
                config
                    .settings_overrides
                    .insert(key.to_owned(), value.to_owned());
            }
        }
    }
    Ok(config)
}

/// Upstream `DefaultServerSettings.Defaults` with this server's
/// overrides. Password values and the per-process HTTP API key are
/// sent empty (see module docs); absent keys stay absent.
fn settings_dict(shared: &Arc<Shared>) -> BTreeMap<String, String> {
    let config = config_snapshot(shared);
    let port = shared.bound_port.to_string();
    let eam = config.eam_enabled.to_string();
    let defaults: [(&str, &str); 36] = [
        ("CLIENT_EXPORT_ENABLED", "false"),
        ("COALITION_AUDIO_SECURITY", "false"),
        ("DISTANCE_ENABLED", "false"),
        ("EXTERNAL_AWACS_MODE", "false"),
        ("EXTERNAL_AWACS_MODE_BLUE_PASSWORD", ""),
        ("EXTERNAL_AWACS_MODE_RED_PASSWORD", ""),
        ("IRL_RADIO_RX_INTERFERENCE", "false"),
        ("IRL_RADIO_STATIC", "false"),
        ("IRL_RADIO_TX", "false"),
        ("LOS_ENABLED", "false"),
        ("RADIO_EXPANSION", "false"),
        ("SERVER_PORT", "5002"),
        ("SPECTATORS_AUDIO_DISABLED", "false"),
        ("CLIENT_EXPORT_FILE_PATH", "clients-list.json"),
        ("CHECK_FOR_BETA_UPDATES", "false"),
        ("ALLOW_RADIO_ENCRYPTION", "true"),
        ("TEST_FREQUENCIES", "247.2,120.3"),
        ("SHOW_TUNED_COUNT", "true"),
        ("GLOBAL_LOBBY_FREQUENCIES", "248.22"),
        ("LOTATC_EXPORT_ENABLED", "false"),
        ("LOTATC_EXPORT_PORT", "10712"),
        ("LOTATC_EXPORT_IP", "127.0.0.1"),
        ("UPNP_ENABLED", "true"),
        ("SHOW_TRANSMITTER_NAME", "false"),
        ("RETRANSMISSION_NODE_LIMIT", "0"),
        ("STRICT_RADIO_ENCRYPTION", "false"),
        ("TRANSMISSION_LOG_ENABLED", "false"),
        ("TRANSMISSION_LOG_RETENTION", "2"),
        ("RADIO_EFFECT_OVERRIDE", "false"),
        ("SERVER_IP", "0.0.0.0"),
        ("SERVER_PRESETS_ENABLED", "false"),
        ("HTTP_SERVER_ENABLED", "false"),
        ("HTTP_SERVER_PORT", "8080"),
        ("SERVER_EAM_RADIO_PRESET_ENABLED", "false"),
        ("ALLOW_INSTRUCTOR_MODE", "false"),
        ("HTTP_SERVER_ADDRESS", "localhost"),
    ];
    let mut dict: BTreeMap<String, String> = defaults
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    // Config-file extras first (secret keys never leave the
    // server); typed fields below win over same-named entries.
    for (key, value) in &config.settings_overrides {
        if !matches!(
            key.as_str(),
            "EXTERNAL_AWACS_MODE_BLUE_PASSWORD"
                | "EXTERNAL_AWACS_MODE_RED_PASSWORD"
                | "HTTP_SERVER_API_KEY"
        ) {
            dict.insert(key.clone(), value.clone());
        }
    }
    dict.insert("SERVER_PORT".into(), port);
    dict.insert("EXTERNAL_AWACS_MODE".into(), eam);
    let mhz_list = |hz: &[f64]| {
        hz.iter()
            .map(|f| format!("{}", f / 1e6))
            .collect::<Vec<_>>()
            .join(",")
    };
    dict.insert(
        "TEST_FREQUENCIES".into(),
        mhz_list(&config.test_frequencies_hz),
    );
    dict.insert(
        "GLOBAL_LOBBY_FREQUENCIES".into(),
        mhz_list(&config.global_frequencies_hz),
    );
    dict.insert(
        "RETRANSMISSION_NODE_LIMIT".into(),
        config.retransmission_node_limit.to_string(),
    );
    dict.insert(
        "COALITION_AUDIO_SECURITY".into(),
        config.coalition_audio_security.to_string(),
    );
    dict.insert(
        "STRICT_RADIO_ENCRYPTION".into(),
        config.strict_radio_encryption.to_string(),
    );
    dict.insert(
        "SPECTATORS_AUDIO_DISABLED".into(),
        config.spectators_audio_disabled.to_string(),
    );
    dict
}
