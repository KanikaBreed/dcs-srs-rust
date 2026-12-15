#![forbid(unsafe_code)]
//! Optional SRS-compatible server, phase A: the TCP control plane.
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
//! Deliberate phase-A limits (phase B adds UDP voice relay):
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
use std::collections::BTreeMap;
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
    config: Config,
    bound_port: u16,
    clients: Mutex<BTreeMap<String, ClientState>>,
}

pub struct Server {
    listener: TcpListener,
    shared: Arc<Shared>,
}

impl Server {
    pub async fn bind(config: Config) -> std::io::Result<(Self, SocketAddr)> {
        let listener = TcpListener::bind((config.bind, config.port)).await?;
        let addr = listener.local_addr()?;
        Ok((
            Self {
                listener,
                shared: Arc::new(Shared {
                    bound_port: addr.port(),
                    config,
                    clients: Mutex::new(BTreeMap::new()),
                }),
            },
            addr,
        ))
    }

    pub async fn run(self) {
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
    ControlMessage::new(message_type, shared.config.version.clone())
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
        send_conn(
            conn,
            &ControlMessage::new(MessageType::VERSION_MISMATCH, shared.config.version.clone()),
        );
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
            "modulation": 0,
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
    let mut coalition = 0;
    if shared.config.eam_enabled
        && let Some(password) = &message.external_awacs_mode_password
        && !password.trim().is_empty()
    {
        if password == &shared.config.blue_password && !shared.config.blue_password.is_empty() {
            coalition = 2;
        } else if password == &shared.config.red_password && !shared.config.red_password.is_empty()
        {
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

/// Upstream `DefaultServerSettings.Defaults` with this server's
/// overrides. Password values and the per-process HTTP API key are
/// sent empty (see module docs); absent keys stay absent.
fn settings_dict(shared: &Arc<Shared>) -> BTreeMap<String, String> {
    let port = shared.bound_port.to_string();
    let eam = shared.config.eam_enabled.to_string();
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
    dict.insert("SERVER_PORT".into(), port);
    dict.insert("EXTERNAL_AWACS_MODE".into(), eam);
    dict
}
