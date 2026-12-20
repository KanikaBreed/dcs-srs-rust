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
//! Optional HTTP administration (upstream `HttpServer` at the same
//! revision), off by default: `X-API-KEY`-authenticated
//! `GET /clients` (the `ClientListExport` JSON shape), plus
//! `POST /client/kick/guid|name/...` and `POST /client/ban/guid|name/...`
//! with upstream's status codes. Bans persist as IPs in a
//! `banned.txt` file (loaded at startup, appended on ban) and are
//! refused at connect. Enabling HTTP requires an explicit non-empty
//! API key (upstream auto-generates one and logs it; we refuse to
//! invent or print a secret instead). The HTTP listener binds once
//! at bind time (config reloads rotate the effective API key but
//! never rebind), matching the live-reload listener rule.
//!
//! Gateway-proxied clients (`GATEWAY_CLIENT_*` updates from a
//! gateway session, upstream `HandleGatewayClientUpdate`): a
//! proxied client is registered into the roster on first sight,
//! metadata/full updates rebroadcast in upstream's subset shapes
//! (including upstream's quirk that a full update for an already
//! known proxied client rebroadcasts the *stored* state rather
//! than the message's radios), explicit gateway disconnects and
//! the gateway session's own disconnect cascade remove them.
//! Proxied entries share the gateway connection's outbox (deduped
//! per connection in broadcasts, like upstream's per-session
//! multicast) and are skipped as voice recipients.
//!
//! Transmission logging (upstream `TransmissionLoggingQueue`):
//! opt-in (`TRANSMISSION_LOG_ENABLED`); forwarded original
//! transmissions (hop count 0, first frequency > 0) open/extend a
//! per-client transmission record that completes after 0.4 s of
//! quiet and is appended as a `TRANSMISSION, ...` line to the
//! daily `{yyyy-MM-dd}-transmissionlog.csv` file (enable/disable
//! transitions log `EVENT, ...` lines). Retention prunes day
//! files older than the configured day count. Timestamps are UTC
//! (upstream NLog longdate is local time); day-file pruning replaces
//! upstream's archive-file rotation.
//!
//! Deliberate limits:
//! a slow client's bounded
//! outbox (256 frames) disconnects it instead of upstream's 50 MB
//! pending-buffer rule; malformed frames are dropped like upstream
//! but an oversized (>1 MiB) frame disconnects (fail-closed here,
//! upstream has no cap); coalition passwords are never sent in the
//! settings dict (upstream's `ToDictionary` includes them — we send
//! empty strings instead); no UPnP. Control connections are capped
//! (1024, HTTP 256) and reaped after 600 s idle; frame reads are
//! bounded before the length check so a newline-free stream cannot
//! grow memory without limit. EAM password/disconnect and gateway
//! disconnect messages only act for the connection that owns the
//! guid (registered guid, or the gateway session that announced a
//! proxied client); messages naming another guid are ignored, so a
//! peer cannot change another client's coalition. UDP voice
//! endpoints are learned from the trailing 22-byte guid alone, as
//! in upstream: SRS datagrams carry no authentication, so anyone
//! who learns a guid can redirect that client's voice endpoint —
//! an inherent protocol limitation, not something this server can
//! fix without breaking stock clients.

use serde_json::{Map, Value, json};
use srs_protocol::control::{ControlMessage, MAX_FRAME_BYTES, MessageType};
use srs_protocol::voice::{Frequency, VoicePacket};
use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore, mpsc, watch};

/// Compatibility version declared to clients (separate from the
/// Rust package version, like upstream's `UpdaterChecker.VERSION`).
pub const DEFAULT_VERSION: &str = "2.4.1.0";
const MINIMUM_VERSION: &str = "1.9.0.0";

/// Server-side compatibility policy. The wire protocol remains the stock
/// SRS protocol in every mode; `modern-only` additionally requires clients
/// to meet `modern_client_version`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompatibilityMode {
    Stock,
    Mixed,
    ModernOnly,
}
impl CompatibilityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stock => "stock",
            Self::Mixed => "mixed",
            Self::ModernOnly => "modern-only",
        }
    }
}
impl std::str::FromStr for CompatibilityMode {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "stock" => Ok(Self::Stock),
            "mixed" => Ok(Self::Mixed),
            "modern-only" | "modern_only" | "modernonly" => Ok(Self::ModernOnly),
            _ => Err(format!(
                "unknown compatibility mode {value:?}; expected stock, mixed, or modern-only"
            )),
        }
    }
}

const MAX_CLIENTS: usize = 1024;
/// Concurrent control connections, registered or not. Caps task
/// growth from idle/unregistered peers; `MAX_CLIENTS` only bounds
/// registered roster entries.
const MAX_CONNECTIONS: usize = 1024;
/// Concurrent HTTP administration connections.
const MAX_HTTP_CONNECTIONS: usize = 256;
/// Close a control connection with no complete line for this long.
/// Legitimate clients refresh every 60 s, so this only reaps
/// abandoned or stalled connections.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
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
    /// Server-side compatibility policy (stock, mixed, or modern-only).
    pub compatibility_mode: CompatibilityMode,
    /// Minimum client version required by `ModernOnly` mode.
    pub modern_client_version: String,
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
    /// HTTP administration listener enabled (upstream
    /// `HTTP_SERVER_ENABLED`, default false). Bound once at bind;
    /// reloads never rebind it.
    pub http_enabled: bool,
    /// HTTP bind address as configured (upstream
    /// `HTTP_SERVER_ADDRESS`, default `localhost` → 127.0.0.1;
    /// other hostnames are refused at bind, IPs accepted).
    pub http_address: String,
    /// HTTP port (upstream `HTTP_SERVER_PORT`, default 8080;
    /// 0 = ephemeral, see `Server::http_addr`).
    pub http_port: u16,
    /// HTTP `X-API-KEY` value (upstream `HTTP_SERVER_API_KEY`).
    /// Must be non-empty when `http_enabled` (bind fails otherwise)
    /// and is never sent in the settings dict or logged.
    pub http_api_key: String,
    /// Ban-list file (upstream `banned.txt` beside the server
    /// executable; ours is this path, default `banned.txt` in the
    /// working directory). Loaded at bind, appended on ban.
    pub banned_file: std::path::PathBuf,
    /// Periodic client-list export enabled (upstream
    /// `CLIENT_EXPORT_ENABLED`, default false): while enabled, the
    /// roster export JSON is rewritten to `client_export_path`
    /// every 5 s (upstream `StartExport` cadence).
    pub client_export_enabled: bool,
    /// LotATC export enabled (upstream `LOTATC_EXPORT_ENABLED`,
    /// default false): every 2 s the IFF-bearing roster is sent as
    /// one UDP datagram to `lotatc_export_ip:lotatc_export_port`
    /// (upstream `StartExport` second task).
    pub lotatc_export_enabled: bool,
    /// LotATC export destination IP (upstream
    /// `LOTATC_EXPORT_IP`, default 127.0.0.1).
    pub lotatc_export_ip: IpAddr,
    /// LotATC export destination port (upstream
    /// `LOTATC_EXPORT_PORT`, default 10712).
    pub lotatc_export_port: u16,
    /// Client-export file path (upstream
    /// `CLIENT_EXPORT_FILE_PATH`, default `clients-list.json`;
    /// upstream resolves bare names beside the executable, ours is
    /// used as given relative to the working directory). Parent
    /// directories are created as needed.
    pub client_export_path: std::path::PathBuf,
    /// Transmission logging enabled (upstream
    /// `TRANSMISSION_LOG_ENABLED`, default false).
    pub transmission_log_enabled: bool,
    /// Transmission-log retention in days (upstream
    /// `TRANSMISSION_LOG_RETENTION`, default 2): day files older
    /// than this many days are pruned when logging enables.
    pub transmission_log_retention_days: u16,
    /// Directory holding the daily `*-transmissionlog.csv` files
    /// (upstream writes beside the executable; ours is this path,
    /// default the working directory).
    pub transmission_log_dir: std::path::PathBuf,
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
            compatibility_mode: CompatibilityMode::Stock,
            modern_client_version: DEFAULT_VERSION.into(),
            test_frequencies_hz: vec![247.2e6, 120.3e6],
            global_frequencies_hz: vec![248.22e6],
            retransmission_node_limit: 0,
            coalition_audio_security: false,
            strict_radio_encryption: false,
            spectators_audio_disabled: false,
            settings_overrides: BTreeMap::new(),
            http_enabled: false,
            http_address: "localhost".into(),
            http_port: 8080,
            http_api_key: String::new(),
            banned_file: std::path::PathBuf::from("banned.txt"),
            client_export_enabled: false,
            transmission_log_enabled: false,
            transmission_log_retention_days: 2,
            transmission_log_dir: std::path::PathBuf::from("."),
            lotatc_export_enabled: false,
            lotatc_export_ip: IpAddr::from([127, 0, 0, 1]),
            lotatc_export_port: 10712,
            client_export_path: std::path::PathBuf::from("clients-list.json"),
        }
    }
}

/// Validate the compatibility fields for both startup and config reloads.
/// Keep the baseline invariant even when a stock-format file is edited live.
fn validate_compatibility(config: &Config) -> Result<(), String> {
    let modern = version_parts(&config.modern_client_version)
        .ok_or_else(|| "SRS_MODERN_CLIENT_VERSION must be a dotted numeric version".to_owned())?;
    if config.compatibility_mode == CompatibilityMode::ModernOnly {
        let minimum = version_parts(MINIMUM_VERSION).unwrap_or([0; 4]);
        if modern < minimum {
            return Err(format!(
                "SRS_MODERN_CLIENT_VERSION must be >= {MINIMUM_VERSION}"
            ));
        }
    }
    Ok(())
}

/// One physical connection's outbox plus the roster guids on it.
type OutboxGroup = (Arc<mpsc::Sender<Vec<u8>>>, Vec<String>);

struct ClientState {
    client: Map<String, Value>,
    /// Session outbox; Arc-shared so a gateway session and its
    /// proxied entries dedupe to one physical connection.
    outbox: Arc<mpsc::Sender<Vec<u8>>>,
    /// TCP peer address (upstream ban-by-IP source).
    remote: SocketAddr,
    /// Kick signal (upstream `KickClient`): setting it closes the
    /// session's read loop, whose cleanup broadcasts the disconnect.
    kick_tx: watch::Sender<bool>,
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
    /// Banned peer IPs (upstream `_bannedIps`, loaded from
    /// `banned.txt` at bind and appended on HTTP ban).
    banned: Mutex<HashSet<IpAddr>>,
    /// In-flight transmission records by guid (upstream
    /// `_currentTransmissionLog`); completed by the drain task.
    transmissions: Mutex<BTreeMap<String, TransmissionEntry>>,
}

/// One in-progress transmission (upstream `TransmissionLog` plus
/// the sender identity snapshot refreshed per packet, which
/// upstream reads live from the client object at log time).
struct TransmissionEntry {
    start: std::time::SystemTime,
    end: std::time::SystemTime,
    frequency: String,
    name: String,
    coalition: i64,
    endpoint: Option<SocketAddr>,
}

/// Load the ban list (upstream `PopulateBanList`): each trimmed
/// line that parses as an IP is banned; unparsable lines are
/// skipped. A missing/unreadable file yields an empty list.
fn load_bans(path: &std::path::Path) -> HashSet<IpAddr> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashSet::new();
    };
    text.lines()
        .filter_map(|line| line.trim().parse::<IpAddr>().ok())
        .collect()
}

/// Resolve the configured HTTP address for binding: `localhost`
/// (upstream's default) maps to 127.0.0.1; IPs bind directly;
/// other hostnames are refused (no DNS in the server).
fn resolve_http_bind(address: &str) -> std::io::Result<IpAddr> {
    let address = address.trim();
    if address.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::from([127, 0, 0, 1]));
    }
    address.parse::<IpAddr>().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("HTTP_SERVER_ADDRESS {address:?} is not an IP or localhost"),
        )
    })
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
    http_listener: Option<TcpListener>,
    shared: Arc<Shared>,
}

impl Server {
    pub async fn bind(config: Config) -> std::io::Result<(Self, SocketAddr)> {
        validate_compatibility(&config)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        let listener = TcpListener::bind((config.bind, config.port)).await?;
        let addr = listener.local_addr()?;
        // SRS voice shares the control port number (UDP).
        let udp = Arc::new(tokio::net::UdpSocket::bind(addr).await?);
        let http_listener = if config.http_enabled {
            if config.http_api_key.trim().is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "HTTP administration is enabled but the API key is empty \
                     (set HTTP_SERVER_API_KEY / --http-api-key)",
                ));
            }
            let ip = resolve_http_bind(&config.http_address)?;
            Some(TcpListener::bind((ip, config.http_port)).await?)
        } else {
            None
        };
        let banned = Mutex::new(load_bans(&config.banned_file));
        Ok((
            Self {
                listener,
                udp,
                http_listener,
                shared: Arc::new(Shared {
                    bound_port: addr.port(),
                    config: std::sync::RwLock::new(config),
                    clients: Mutex::new(BTreeMap::new()),
                    voice: Mutex::new(BTreeMap::new()),
                    banned,
                    transmissions: Mutex::new(BTreeMap::new()),
                }),
            },
            addr,
        ))
    }

    /// Bound HTTP administration address, when HTTP is enabled.
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.http_listener
            .as_ref()
            .and_then(|listener| listener.local_addr().ok())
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
        spawn_client_export(self.shared.clone());
        spawn_lotatc_export(self.shared.clone());
        spawn_transmission_log(self.shared.clone());
        if let Some(http) = self.http_listener {
            let shared = self.shared.clone();
            let permits = Arc::new(Semaphore::new(MAX_HTTP_CONNECTIONS));
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = http.accept().await else {
                        continue;
                    };
                    let Ok(permit) = permits.clone().try_acquire_owned() else {
                        continue;
                    };
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        // Held for the connection's lifetime.
                        let _permit = permit;
                        handle_http_connection(shared, stream).await;
                    });
                }
            });
        }
        let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let Ok((stream, peer)) = self.listener.accept().await else {
                continue;
            };
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                // At capacity: drop the accepted stream so the
                // peer sees a disconnect instead of a hanging
                // connection.
                continue;
            };
            let shared = self.shared.clone();
            tokio::spawn(async move {
                // Held for the connection's lifetime.
                let _permit = permit;
                let _ = handle_connection(shared, stream, peer).await;
            });
        }
    }
}

struct Conn {
    /// Registered guid for this connection (None until first
    /// successful registration, and forever for duplicate-guid
    /// connections, mirroring upstream's session state).
    guid: Option<String>,
    outbox: Arc<mpsc::Sender<Vec<u8>>>,
    remote: SocketAddr,
    kick_tx: watch::Sender<bool>,
    kick_rx: watch::Receiver<bool>,
    /// Proxied client guids announced through this gateway session
    /// (upstream session `GatewayClients`), cascaded on disconnect.
    gateway_clients: HashSet<String>,
}

/// Read one newline-terminated line, refusing to accumulate more
/// than `MAX_FRAME_BYTES + 2` bytes. Returns the number of bytes
/// read (0 at EOF with no partial line). Oversized input is an
/// error, not a silently truncated line.
async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<usize> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(line.len());
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if line.len() + pos + 1 > MAX_FRAME_BYTES + 2 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "control frame too large",
                ));
            }
            line.extend_from_slice(&available[..=pos]);
            reader.consume(pos + 1);
            return Ok(line.len());
        }
        if line.len() + available.len() > MAX_FRAME_BYTES + 2 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "control frame too large",
            ));
        }
        let n = available.len();
        line.extend_from_slice(available);
        reader.consume(n);
    }
}

async fn handle_connection(
    shared: Arc<Shared>,
    stream: TcpStream,
    peer: SocketAddr,
) -> std::io::Result<()> {
    // Banned peers are refused before any registration traffic
    // (upstream disconnects banned IPs at session start).
    if shared.banned.lock().await.contains(&peer.ip()) {
        return Ok(());
    }
    let (mut read_half, mut write_half) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(OUTBOX_FRAMES);
    let writer = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if write_half.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let (kick_tx, kick_rx) = watch::channel(false);
    let mut conn = Conn {
        guid: None,
        outbox: Arc::new(tx),
        remote: peer,
        kick_tx,
        kick_rx,
        gateway_clients: HashSet::new(),
    };
    // Reader task feeds complete lines over a bounded channel so the
    // dispatch loop can also react to an administrative kick
    // (upstream `KickClient`) while blocked waiting for input.
    let (line_tx, mut line_rx) = mpsc::channel::<Vec<u8>>(4);
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(&mut read_half);
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            // The read itself is bounded (see `read_bounded_line`)
            // so a newline-free stream cannot grow memory without
            // limit, and the idle deadline reaps connections that
            // send nothing.
            let read = tokio::time::timeout(
                CONNECTION_IDLE_TIMEOUT,
                read_bounded_line(&mut reader, &mut line),
            )
            .await;
            match read {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(_)) => {
                    if line_tx.send(line.clone()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    loop {
        let line = tokio::select! {
            biased;
            kicked = conn.kick_rx.wait_for(|kicked| *kicked) => {
                if kicked.is_ok() {
                    break;
                }
                // Sender dropped (unreachable while this Conn holds
                // one clone): treat as a plain disconnect.
                break;
            }
            next = line_rx.recv() => match next {
                Some(line) => line,
                None => break,
            },
        };
        let Ok(message) = ControlMessage::decode_json(&line) else {
            // Upstream drops unparseable lines and keeps the session.
            continue;
        };
        if !handle_message(&shared, &mut conn, message).await {
            break;
        }
    }
    reader_task.abort();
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
    // Gateway cascade (upstream `HandleClientDisconnect`): proxied
    // clients announced through this session leave with it.
    for proxied in &conn.gateway_clients {
        let removed = {
            let mut clients = shared.clients.lock().await;
            clients.remove(proxied)
        };
        shared.voice.lock().await.remove(proxied);
        if let Some(state) = removed {
            let mut message = outgoing(shared, MessageType::CLIENT_DISCONNECT);
            message.client = Some(state.client);
            broadcast(shared, &message, None).await;
        }
    }
}

/// Kick a registered client (upstream `KickClient`): signals its
/// dispatch loop, whose cleanup removes it and broadcasts the
/// disconnect. Returns false when the guid is not connected.
async fn kick_client(shared: &Arc<Shared>, guid: &str) -> bool {
    let clients = shared.clients.lock().await;
    match clients.get(guid) {
        Some(state) => {
            let _ = state.kick_tx.send(true);
            true
        }
        None => false,
    }
}

/// First connected guid whose stored client name matches
/// (trimmed, case-insensitive — upstream's name lookup).
async fn find_guid_by_name(shared: &Arc<Shared>, name: &str) -> Option<String> {
    let wanted = name.trim().to_lowercase();
    let clients = shared.clients.lock().await;
    clients
        .iter()
        .find(|(_, state)| {
            state
                .client
                .get("Name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.trim().to_lowercase() == wanted)
        })
        .map(|(guid, _)| guid.clone())
}

/// Ban a connected client's peer IP and kick it (upstream
/// `WriteBanIP`): the IP joins the in-memory ban set, is appended
/// to the ban file, and the session is kicked. Unlike upstream —
/// where a failed append skips the kick — persistence here is
/// best-effort (logged) so the in-memory ban and kick still apply.
/// Returns false when the guid is not connected.
async fn ban_client(shared: &Arc<Shared>, guid: &str) -> bool {
    let ip = {
        let clients = shared.clients.lock().await;
        clients.get(guid).map(|state| state.remote.ip())
    };
    let Some(ip) = ip else {
        return false;
    };
    shared.banned.lock().await.insert(ip);
    let path = config_snapshot(shared).banned_file;
    let append = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| {
            use std::io::Write as _;
            writeln!(file, "{ip}\r")
        });
    if let Err(error) = append {
        eprintln!(
            "srs-server: could not append banned IP to {}: {error}",
            path.display()
        );
    }
    kick_client(shared, guid).await
}

const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;
const HTTP_CLIENTS: &str = "/clients";
const HTTP_BAN_GUID: &str = "/client/ban/guid";
const HTTP_BAN_NAME: &str = "/client/ban/name";
const HTTP_KICK_GUID: &str = "/client/kick/guid";
const HTTP_KICK_NAME: &str = "/client/kick/name";

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Internal Server Error",
    }
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: Option<&str>,
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        http_reason(status),
        body.len()
    );
    if let Some(content_type) = content_type {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.shutdown().await;
}

/// Serialize the current roster as upstream's `ClientListExport`
/// JSON (plus trailing newline), in this server's rebroadcast
/// client-subset form. Shared by `GET /clients` and the periodic
/// client-export file.
async fn clients_export_json(shared: &Arc<Shared>) -> Vec<u8> {
    let config = config_snapshot(shared);
    let clients: Vec<Value> = {
        let clients = shared.clients.lock().await;
        clients
            .values()
            .map(|state| Value::Object(subset_client(&state.client, true)))
            .collect()
    };
    let export = json!({
        "Clients": clients,
        "ServerVersion": config.version,
    });
    let mut body = serde_json::to_string(&export)
        .unwrap_or_default()
        .into_bytes();
    body.push(b'\n');
    body
}

/// Default upstream `Transponder` JSON (`new Transponder()`).
fn default_iff_json() -> Value {
    json!({
        "control": 2,
        "mic": -1,
        "mode1": -1,
        "mode2": -1,
        "mode3": -1,
        "mode4": false,
        "status": 0,
    })
}

/// Upstream `Transponder.Copy()` for export: copies mic/modes/status
/// but not `control` (resets to DISABLED = 2) or `expansion`
/// (not serialized). An OFF transponder is then replaced wholesale
/// by a default one (`StartExport`'s hide-off rule).
fn exported_iff(stored: &Value) -> Value {
    let num = |field: &str, default: i64| {
        stored
            .get(field)
            .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|v| v as i64)))
            .unwrap_or(default)
    };
    let status = num("status", 0);
    if status == 0 {
        return default_iff_json();
    }
    json!({
        "control": 2,
        "mic": num("mic", -1),
        "mode1": num("mode1", -1),
        "mode2": num("mode2", -1),
        "mode3": num("mode3", -1),
        "mode4": stored.get("mode4").and_then(Value::as_bool).unwrap_or(false),
        "status": status,
    })
}

/// Build the LotATC export datagram payload (upstream `StartExport`
/// second task): only clients whose stored `RadioInfo.iff` exists,
/// projected to the export client shape (radios nulled), with the
/// two-seat merge (same unitId: F-14 first seat takes the second
/// seat's iff, everyone else's second seat takes the first's).
async fn lotatc_export_json(shared: &Arc<Shared>) -> Vec<u8> {
    let config = config_snapshot(shared);
    let stored: Vec<Map<String, Value>> = {
        let clients = shared.clients.lock().await;
        clients
            .values()
            .filter_map(|state| {
                let info = state.client.get("RadioInfo")?;
                info.get("iff")?;
                Some(state.client.clone())
            })
            .collect()
    };
    #[derive(Clone)]
    struct Entry {
        client: Map<String, Value>,
        unit: String,
    }
    let mut first_seat: BTreeMap<u64, usize> = BTreeMap::new();
    let mut second_seat: BTreeMap<u64, usize> = BTreeMap::new();
    let mut entries: Vec<Entry> = Vec::new();
    for client in stored {
        let info = client
            .get("RadioInfo")
            .cloned()
            .unwrap_or_else(empty_radio_info);
        let unit = info
            .get("unit")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let unit_id = info
            .get("unitId")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let export_info = json!({
            "ambient": info.get("ambient").cloned().unwrap_or_else(|| json!({ "vol": 0.0, "abType": "" })),
            "iff": exported_iff(info.get("iff").unwrap_or(&Value::Null)),
            "radios": Value::Null,
            "unit": unit.clone(),
            "unitId": unit_id,
        });
        let mut export = Map::new();
        for field in [
            "ClientGuid",
            "Name",
            "Coalition",
            "Seat",
            "AllowRecord",
            "Gateway",
            "GatewayClient",
            "DISEntityId",
            "LatLngPosition",
        ] {
            export.insert(
                field.to_string(),
                client.get(field).cloned().unwrap_or(Value::Null),
            );
        }
        export.insert("RadioInfo".into(), export_info);
        let index = entries.len();
        let seat = client.get("Seat").and_then(Value::as_i64).unwrap_or(0);
        if seat == 0 {
            first_seat.insert(unit_id, index);
        } else {
            second_seat.insert(unit_id, index);
        }
        entries.push(Entry {
            client: export,
            unit,
        });
    }
    for (unit_id, second_index) in &second_seat {
        let Some(first_index) = first_seat.get(unit_id) else {
            continue;
        };
        let (first, second) = if first_index < second_index {
            let (a, b) = entries.split_at_mut(*second_index);
            (&mut a[*first_index], &mut b[0])
        } else {
            let (a, b) = entries.split_at_mut(*first_index);
            (&mut b[0], &mut a[*second_index])
        };
        let first_iff = first.client["RadioInfo"]["iff"].clone();
        let second_iff = second.client["RadioInfo"]["iff"].clone();
        if first.unit.starts_with("F-14") {
            if let Some(info) = first
                .client
                .get_mut("RadioInfo")
                .and_then(Value::as_object_mut)
            {
                info.insert("iff".into(), second_iff);
            }
        } else if let Some(info) = second
            .client
            .get_mut("RadioInfo")
            .and_then(Value::as_object_mut)
        {
            info.insert("iff".into(), first_iff);
        }
    }
    let export = json!({
        "Clients": entries.into_iter().map(|entry| entry.client).collect::<Vec<_>>(),
        "ServerVersion": config.version,
    });
    let mut body = serde_json::to_string(&export)
        .unwrap_or_default()
        .into_bytes();
    body.push(b'\n');
    body
}

/// LotATC export sender (upstream `StartExport` second task):
/// every 2 s, while the live config enables it, send the IFF
/// roster as one UDP datagram. Send failures are logged and the
/// loop continues.
fn spawn_lotatc_export(shared: Arc<Shared>) {
    tokio::spawn(async move {
        let socket = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("srs-server: LotATC export socket failed: {error}");
                return;
            }
        };
        loop {
            let config = config_snapshot(&shared);
            if config.lotatc_export_enabled {
                let body = lotatc_export_json(&shared).await;
                let dest = (config.lotatc_export_ip, config.lotatc_export_port);
                if let Err(error) = socket.send_to(&body, dest).await {
                    eprintln!("srs-server: LotATC export send failed: {error}");
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

/// Days-from-civil inverse pair (Howard Hinnant's algorithms) for
/// UTC date stamps without a date library.
fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y_in: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y_in - 1 } else { y_in };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Split a SystemTime into (days since epoch, seconds of day,
/// millis) in UTC.
fn utc_parts(t: std::time::SystemTime) -> (i64, u32, u32) {
    let duration = t
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    (
        (duration.as_secs() / 86_400) as i64,
        (duration.as_secs() % 86_400) as u32,
        duration.subsec_millis(),
    )
}

/// NLog-longdate-shaped UTC stamp (`yyyy-MM-dd HH:mm:ss.fff`).
fn format_longdate(t: std::time::SystemTime) -> String {
    let (days, secs, millis) = utc_parts(t);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        millis
    )
}

/// Daily transmission-log file name for an instant (UTC date).
fn transmission_day_file_name(t: std::time::SystemTime) -> String {
    let (year, month, day) = civil_from_days(utc_parts(t).0);
    format!("{year:04}-{month:02}-{day:02}-transmissionlog.csv")
}

/// Parse the leading `yyyy-MM-dd` of a day-file name to epoch days.
fn transmission_day_from_name(name: &str) -> Option<i64> {
    let mut parts = name.splitn(4, '-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.split('-').next()?.parse().ok()?;
    (1..=12)
        .contains(&month)
        .then(|| days_from_civil(year, month, day))
}

fn modulation_name(value: u8) -> String {
    match value {
        0 => "AM".into(),
        1 => "FM".into(),
        2 => "INTERCOM".into(),
        3 => "DISABLED".into(),
        4 => "HAVEQUICK".into(),
        5 => "SATCOM".into(),
        6 => "MIDS".into(),
        7 => "SINCGARS".into(),
        other => other.to_string(),
    }
}

/// Append lines to today's transmission-log file, creating the
/// directory if needed. Failures are logged and lines dropped
/// (upstream's async wrapper discards on overflow similarly).
fn append_transmission_lines(dir: &std::path::Path, lines: &[String], now: std::time::SystemTime) {
    if lines.is_empty() {
        return;
    }
    if let Err(error) = std::fs::create_dir_all(dir) {
        eprintln!(
            "srs-server: could not create transmission log directory {}: {error}",
            dir.display()
        );
        return;
    }
    let path = dir.join(transmission_day_file_name(now));
    let mut text = String::new();
    for line in lines {
        text.push_str(&format!("{}, {}\n", format_longdate(now), line));
    }
    if let Err(error) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(text.as_bytes())
        })
    {
        eprintln!(
            "srs-server: could not write transmission log {}: {error}",
            path.display()
        );
    }
}

/// Delete day files older than the retention window (whole days
/// including today; upstream keeps MaxArchiveFiles archive files).
fn prune_transmission_files(
    dir: &std::path::Path,
    retention_days: u16,
    now: std::time::SystemTime,
) {
    let today = utc_parts(now).0;
    let keep_from = today - i64::from(retention_days.saturating_sub(1));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(day) = transmission_day_from_name(&name)
            && day < keep_from
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Transmission-log drain task (upstream `LogCompleteTransmissions`
/// poll): syncs the enabled flag from live config (logging EVENT
/// transitions), completes records quiet for >0.4 s, and prunes
/// old day files when logging enables.
fn spawn_transmission_log(shared: Arc<Shared>) {
    tokio::spawn(async move {
        let mut enabled = false;
        loop {
            let config = config_snapshot(&shared);
            if config.transmission_log_enabled != enabled {
                enabled = config.transmission_log_enabled;
                let now = std::time::SystemTime::now();
                append_transmission_lines(
                    &config.transmission_log_dir,
                    &[format!(
                        "EVENT, TRANSMISSION LOGGING {}",
                        if enabled { "ENABLED" } else { "DISABLED" }
                    )],
                    now,
                );
                if enabled {
                    prune_transmission_files(
                        &config.transmission_log_dir,
                        config.transmission_log_retention_days,
                        now,
                    );
                }
            }
            if enabled {
                let now = std::time::SystemTime::now();
                let completed: Vec<(String, TransmissionEntry)> = {
                    let mut txs = shared.transmissions.lock().await;
                    let guids: Vec<String> = txs
                        .iter()
                        .filter(|(_, entry)| {
                            now.duration_since(entry.end)
                                .is_ok_and(|idle| idle > Duration::from_millis(400))
                        })
                        .map(|(guid, _)| guid.clone())
                        .collect();
                    guids
                        .into_iter()
                        .filter_map(|guid| txs.remove(&guid).map(|e| (guid, e)))
                        .collect()
                };
                if !completed.is_empty() {
                    let mut lines = Vec::with_capacity(completed.len());
                    for (guid, entry) in completed {
                        // Refresh identity from the live roster when
                        // still connected (upstream reads the live
                        // client object at log time).
                        let (name, coalition, endpoint) = {
                            let clients = shared.clients.lock().await;
                            match clients.get(&guid) {
                                Some(state) => (
                                    state
                                        .client
                                        .get("Name")
                                        .and_then(Value::as_str)
                                        .map_or_else(|| entry.name.clone(), str::to_owned),
                                    state
                                        .client
                                        .get("Coalition")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(entry.coalition),
                                    shared
                                        .voice
                                        .lock()
                                        .await
                                        .get(&guid)
                                        .copied()
                                        .or(entry.endpoint),
                                ),
                                None => (entry.name.clone(), entry.coalition, entry.endpoint),
                            }
                        };
                        lines.push(format!(
                            "TRANSMISSION, {guid}, {name}, {coalition}, {}. {}, {}, {}",
                            entry.frequency,
                            format_longdate(entry.start),
                            format_longdate(entry.end),
                            endpoint.map_or_else(|| "None".to_owned(), |ep| ep.to_string()),
                        ));
                    }
                    append_transmission_lines(&config.transmission_log_dir, &lines, now);
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

/// Periodic client-export writer (upstream `StartExport`): every
/// 5 s, while the live config enables it, rewrite the roster
/// export to the configured path (creating parent directories).
/// Runs unconditionally so a config reload can toggle it; write
/// failures are logged and the loop continues.
fn spawn_client_export(shared: Arc<Shared>) {
    tokio::spawn(async move {
        loop {
            let config = config_snapshot(&shared);
            if config.client_export_enabled {
                let body = clients_export_json(&shared).await;
                let path = &config.client_export_path;
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
                    && let Err(error) = std::fs::create_dir_all(parent)
                {
                    eprintln!(
                        "srs-server: could not create client-export directory {}: {error}",
                        parent.display()
                    );
                }
                if let Err(error) = std::fs::write(path, &body) {
                    eprintln!(
                        "srs-server: could not write client export {}: {error}",
                        path.display()
                    );
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

/// Constant-time string equality for the HTTP API key: the
/// comparison always walks the longer input, so timing does not
/// reveal a matching prefix.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |=
            a.as_bytes().get(i).copied().unwrap_or(0) ^ b.as_bytes().get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// Percent-decode a route suffix (`%20` → space, etc.) so kick/ban
/// by name can match callsigns that contain spaces. Invalid `%`
/// sequences are kept literally; `+` is not a space in a path.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One bounded HTTP admin request (upstream `HttpServer`): the
/// `X-API-KEY` header is verified before routing (401), then
/// `GET /clients` exports the roster and the POST kick/ban routes
/// act by guid or name (200, or 404 when nothing matches).
async fn handle_http_connection(shared: Arc<Shared>, mut stream: TcpStream) {
    // Read the request head (request line + headers) with a hard
    // bound and deadline; request bodies carry no meaning on these
    // routes and are ignored (the connection closes after reply).
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let complete = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                return true;
            }
            if buf.len() > MAX_HTTP_HEAD_BYTES {
                return false;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return false,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await
    .unwrap_or(false);
    if !complete {
        write_http_response(&mut stream, 400, None, &[]).await;
        return;
    }
    let head = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        write_http_response(&mut stream, 400, None, &[]).await;
        return;
    };
    let path = target.split('?').next().unwrap_or_default();
    let api_key = lines
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            name.trim()
                .eq_ignore_ascii_case("X-API-KEY")
                .then(|| value.trim().to_owned())
        });
    let expected = config_snapshot(&shared).http_api_key.trim().to_owned();
    if !api_key.is_some_and(|key| constant_time_eq(key.as_str(), &expected)) {
        write_http_response(&mut stream, 401, None, &[]).await;
        return;
    }
    let (status, body, content_type) = match (method, path) {
        ("GET", HTTP_CLIENTS) => {
            let body = clients_export_json(&shared).await;
            (200, body, Some("application/json"))
        }
        ("POST", path) if path.starts_with(HTTP_BAN_GUID) => {
            let guid = percent_decode(&path[HTTP_BAN_GUID.len()..]);
            let found = ban_client(&shared, &guid).await;
            (if found { 200 } else { 404 }, Vec::new(), None)
        }
        ("POST", path) if path.starts_with(HTTP_BAN_NAME) => {
            let name = percent_decode(&path[HTTP_BAN_NAME.len()..]);
            let found = match find_guid_by_name(&shared, &name).await {
                Some(guid) => ban_client(&shared, &guid).await,
                None => false,
            };
            (if found { 200 } else { 404 }, Vec::new(), None)
        }
        ("POST", path) if path.starts_with(HTTP_KICK_GUID) => {
            let guid = percent_decode(&path[HTTP_KICK_GUID.len()..]);
            let found = kick_client(&shared, &guid).await;
            (if found { 200 } else { 404 }, Vec::new(), None)
        }
        ("POST", path) if path.starts_with(HTTP_KICK_NAME) => {
            let name = percent_decode(&path[HTTP_KICK_NAME.len()..]);
            let found = match find_guid_by_name(&shared, &name).await {
                Some(guid) => kick_client(&shared, &guid).await,
                None => false,
            };
            (if found { 200 } else { 404 }, Vec::new(), None)
        }
        _ => (404, Vec::new(), None),
    };
    write_http_response(&mut stream, status, content_type, &body).await;
}

/// Snapshot outboxes (minus `except`), then queue the encoded frame
/// to each physical connection once (gateway-proxied entries share
/// their gateway session's outbox, like upstream's per-session
/// multicast; an `except` guid suppresses its whole connection).
/// Full outboxes are evicted (their sessions then end and their
/// own cleanup broadcasts the disconnect).
async fn broadcast(shared: &Arc<Shared>, message: &ControlMessage, except: Option<&str>) {
    let Ok(bytes) = message.encode() else {
        return;
    };
    // Group guids by shared outbox identity.
    let mut groups: Vec<OutboxGroup> = Vec::new();
    {
        let clients = shared.clients.lock().await;
        for (guid, state) in clients.iter() {
            match groups
                .iter_mut()
                .find(|(tx, _)| Arc::ptr_eq(tx, &state.outbox))
            {
                Some((_, guids)) => guids.push(guid.clone()),
                None => groups.push((state.outbox.clone(), vec![guid.clone()])),
            }
        }
    }
    let mut evict = Vec::new();
    for (tx, guids) in &groups {
        if guids.iter().any(|guid| Some(guid.as_str()) == except) {
            continue;
        }
        if tx.try_send(bytes.clone()).is_err() {
            // Full (slow consumer) or closed: evict every entry on
            // this connection; its handler then ends and cleanup
            // finds them already gone.
            evict.extend(guids.iter().cloned());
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
    // Gateway-proxied updates bypass session registration entirely
    // (upstream `HandleMessage`): the proxied client is registered
    // into the roster by the gateway handler itself.
    if matches!(
        message.message_type,
        MessageType::GATEWAY_CLIENT_FULL_UPDATE | MessageType::GATEWAY_CLIENT_METADATA_UPDATE
    ) {
        if config_snapshot(shared).compatibility_mode == CompatibilityMode::ModernOnly {
            // A gateway update does not carry an independently verifiable
            // version for each proxied client. Fail closed rather than
            // letting a modern gateway smuggle legacy clients through.
            send_conn(conn, &outgoing(shared, MessageType::VERSION_MISMATCH));
            return false;
        }
        let msg_client = message.client.clone().unwrap_or_default();
        let msg_guid = msg_client
            .get("ClientGuid")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(guid) = &msg_guid {
            conn.gateway_clients.insert(guid.clone());
        }
        handle_gateway_update(shared, conn, &message, &msg_client, msg_guid.as_deref()).await;
        return true;
    }
    if conn.guid.is_none() {
        match register(shared, conn, &message).await {
            Ok(Register::Close) => return false,
            // Malformed version string: upstream's Version.Parse
            // throws and the message is dropped, session retained.
            Ok(Register::Drop) => return true,
            _ => {}
        }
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
            // Only the registered connection may change its own
            // coalition: a message naming another guid (or sent by
            // an unregistered/duplicate-guid connection) is ignored
            // entirely, so a peer cannot strip or promote another
            // client's coalition.
            if let Some(guid) = &conn.guid
                && msg_guid.as_deref() == Some(guid.as_str())
            {
                handle_eam_password(shared, conn, &message, &msg_client, msg_guid.as_deref()).await;
            }
        }
        MessageType::EXTERNAL_AWACS_MODE_DISCONNECT => {
            if let Some(guid) = &conn.guid
                && msg_guid.as_deref() == Some(guid.as_str())
            {
                handle_eam_disconnect(shared, conn, &msg_client, msg_guid.as_deref()).await;
            }
        }
        MessageType::GATEWAY_CLIENT_DISCONNECT => {
            // Only the gateway session that announced the proxied
            // client may disconnect it.
            if let Some(guid) = &msg_guid
                && conn.gateway_clients.contains(guid)
            {
                conn.gateway_clients.remove(guid);
                let removed = {
                    let mut clients = shared.clients.lock().await;
                    clients.remove(guid)
                };
                shared.voice.lock().await.remove(guid);
                if removed.is_some() {
                    // Upstream broadcasts the disconnect message's
                    // own client object (not the stored one).
                    let mut disconnect = outgoing(shared, MessageType::CLIENT_DISCONNECT);
                    disconnect.client = Some(msg_client.clone());
                    broadcast(shared, &disconnect, None).await;
                }
            }
        }
        _ => {}
    }
    true
}

/// Gateway-proxied client update (upstream
/// `HandleGatewayClientUpdate`): register on first sight (sharing
/// the gateway connection's outbox), then metadata updates copy
/// name/coalition/position/seat/allow-record and rebroadcast the
/// UPDATE subset when changed, while full updates rebroadcast the
/// *stored* client subset (upstream quirk: for an already-known
/// proxied client the message's radios are never copied in, so
/// its rebroadcast — and stored state — stays at first sight).
async fn handle_gateway_update(
    shared: &Arc<Shared>,
    conn: &Conn,
    message: &ControlMessage,
    msg_client: &Map<String, Value>,
    msg_guid: Option<&str>,
) {
    let Some(guid) = msg_guid else {
        return;
    };
    let stale = Instant::now()
        .checked_sub(Duration::from_secs(400))
        .unwrap_or_else(Instant::now);
    let mut pending_subset: Option<Map<String, Value>> = None;
    {
        let mut clients = shared.clients.lock().await;
        if !clients.contains_key(guid) {
            clients.insert(
                guid.to_owned(),
                ClientState {
                    client: msg_client.clone(),
                    outbox: conn.outbox.clone(),
                    remote: conn.remote,
                    // No receiver: proxied entries have no session
                    // dispatch loop to kick (upstream's kick lookup
                    // by session id likewise finds none for them);
                    // the gateway disconnect cascade removes them.
                    kick_tx: watch::channel(false).0,
                    last_full: stale,
                    last_meta: stale,
                },
            );
        }
        if message.message_type == MessageType::GATEWAY_CLIENT_METADATA_UPDATE {
            let Some(state) = clients.get_mut(guid) else {
                return;
            };
            if !meta_equal(&state.client, msg_client) {
                for field in ["Name", "Coalition", "LatLngPosition", "Seat", "AllowRecord"] {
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
                pending_subset = Some(subset_client(&state.client, false));
            }
        } else {
            let Some(state) = clients.get(guid) else {
                return;
            };
            pending_subset = Some(subset_client(&state.client, true));
        }
    }
    if let Some(subset) = pending_subset {
        let mut update = outgoing(
            shared,
            if message.message_type == MessageType::GATEWAY_CLIENT_METADATA_UPDATE {
                MessageType::UPDATE
            } else {
                MessageType::RADIO_UPDATE
            },
        );
        update.client = Some(subset);
        broadcast(shared, &update, None).await;
    }
}

enum Register {
    /// Registration resolved (or already registered/duplicate):
    /// handle the message.
    Proceed,
    /// Close after any queued mismatch frame (unversioned, below
    /// minimum, or the client cap).
    Close,
    /// Drop only this message, keep the session (malformed
    /// version string — upstream `Version.Parse` throws).
    Drop,
}

/// Mirrors upstream `HandleConnectedClient`.
async fn register(
    shared: &Arc<Shared>,
    conn: &mut Conn,
    message: &ControlMessage,
) -> std::io::Result<Register> {
    let Some(client) = &message.client else {
        return Ok(Register::Proceed);
    };
    let Some(guid) = client.get("ClientGuid").and_then(Value::as_str) else {
        return Ok(Register::Proceed);
    };
    let config = config_snapshot(shared);
    let required = match config.compatibility_mode {
        CompatibilityMode::Stock | CompatibilityMode::Mixed => {
            version_parts(MINIMUM_VERSION).unwrap_or([0; 4])
        }
        CompatibilityMode::ModernOnly => {
            version_parts(&config.modern_client_version).unwrap_or([i32::MAX; 4])
        }
    };
    let parsed_version = message.version.as_deref().and_then(version_parts);
    if config.compatibility_mode == CompatibilityMode::ModernOnly {
        // Check policy before the duplicate-GUID early return, or an old
        // client could bypass modern-only by reusing a connected GUID.
        match (message.version.as_deref(), parsed_version) {
            (None, _) => {
                send_conn(conn, &outgoing(shared, MessageType::VERSION_MISMATCH));
                return Ok(Register::Close);
            }
            (Some(_), None) => {
                send_conn(conn, &outgoing(shared, MessageType::VERSION_MISMATCH));
                return Ok(Register::Close);
            }
            (Some(_), Some(parts)) if parts < required => {
                send_conn(conn, &outgoing(shared, MessageType::VERSION_MISMATCH));
                return Ok(Register::Close);
            }
            _ => {}
        }
    }
    {
        let clients = shared.clients.lock().await;
        if clients.contains_key(guid) {
            // Duplicate-guid connection: upstream leaves its session
            // guid unset; messages still flow (SYNC/EAM by message
            // guid) but meta/radio handlers no-op.
            return Ok(Register::Proceed);
        }
    }
    if message.version.is_none() {
        return Ok(Register::Close);
    }
    let Some(parts) = parsed_version else {
        return Ok(Register::Drop);
    };
    if parts < required {
        // VERSION_MISMATCH is the existing stock control message. It gives
        // legacy clients an explicit upgrade signal before the close.
        send_conn(conn, &outgoing(shared, MessageType::VERSION_MISMATCH));
        return Ok(Register::Close);
    }
    let mut clients = shared.clients.lock().await;
    if clients.len() >= MAX_CLIENTS {
        return Ok(Register::Close);
    }
    let stale = Instant::now()
        .checked_sub(Duration::from_secs(400))
        .unwrap_or_else(Instant::now);
    clients.insert(
        guid.to_owned(),
        ClientState {
            client: client.clone(),
            outbox: conn.outbox.clone(),
            remote: conn.remote,
            kick_tx: conn.kick_tx.clone(),
            last_full: stale,
            last_meta: stale,
        },
    );
    conn.guid = Some(guid.to_owned());
    Ok(Register::Proceed)
}

/// Parse a dotted numeric SRS version (two to four components).
pub fn version_parts(value: &str) -> Option<[i32; 4]> {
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

/// Upstream `PlayerRadioInfoBase.Equals` semantics (d01f540c),
/// which decide when a RADIO_UPDATE is rebroadcast: unit/unitId,
/// iff by Transponder.Equals (mode1/2/3/4 + status only — mic and
/// control changes alone do not count), ambient by vol + abType,
/// and per-radio `RadioBase.Equals` (freq/secFreq within 500 Hz,
/// modulation, enc, encKey, Model, IntercomUnitId — notably not
/// Name or retransmit, so toggling only those rebroadcasts only
/// at the 175 s forced refresh). A missing iff on either side is
/// never equal (upstream returns false when either is null).
fn radio_info_equal(a: &Value, b: &Value) -> bool {
    let close = |x: Option<&Value>, y: Option<&Value>| (num(x) - num(y)).abs() < 500.0;
    if a.get("unit") != b.get("unit") || num(a.get("unitId")) != num(b.get("unitId")) {
        return false;
    }
    let (Some(iff_a), Some(iff_b)) = (a.get("iff"), b.get("iff")) else {
        return false;
    };
    let iff_equal = ["mode1", "mode2", "mode3", "mode4", "status"]
        .iter()
        .all(|field| iff_a.get(*field) == iff_b.get(*field));
    if !iff_equal {
        return false;
    }
    let ambient_equal = |x: Option<&Value>, y: Option<&Value>| {
        num(x.and_then(|v| v.get("vol"))) == num(y.and_then(|v| v.get("vol")))
            && x.and_then(|v| v.get("abType")) == y.and_then(|v| v.get("abType"))
    };
    if !ambient_equal(a.get("ambient"), b.get("ambient")) {
        return false;
    }
    let (Some(radios_a), Some(radios_b)) = (
        a.get("radios").and_then(Value::as_array),
        b.get("radios").and_then(Value::as_array),
    ) else {
        return a.get("radios") == b.get("radios");
    };
    fn model(radio: &Value) -> &str {
        radio.get("Model").and_then(Value::as_str).unwrap_or("")
    }
    radios_a.len() == radios_b.len()
        && radios_a.iter().zip(radios_b).all(|(x, y)| {
            close(x.get("freq"), y.get("freq"))
                && close(x.get("secFreq"), y.get("secFreq"))
                && x.get("modulation") == y.get("modulation")
                && x.get("enc") == y.get("enc")
                && num(x.get("encKey")) == num(y.get("encKey"))
                && model(x) == model(y)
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
    if let Some(guid) = msg_guid {
        let mut clients = shared.clients.lock().await;
        if let Some(state) = clients.get_mut(guid) {
            state
                .client
                .insert("Coalition".into(), Value::from(coalition));
            if let Some(name) = msg_client.get("Name") {
                state.client.insert("Name".into(), name.clone());
            }
        }
    }
    let mut reply_client = Map::new();
    reply_client.insert("Coalition".into(), Value::from(coalition));
    let mut reply = outgoing(shared, MessageType::EXTERNAL_AWACS_MODE_PASSWORD);
    reply.client = Some(reply_client);
    send_conn(conn, &reply);
    // Upstream broadcasts the UPDATE subset built from the
    // *message* client (with the computed coalition), to everyone.
    let mut subset = subset_client(msg_client, false);
    subset.insert("Coalition".into(), Value::from(coalition));
    let mut update = outgoing(shared, MessageType::UPDATE);
    update.client = Some(subset);
    broadcast(shared, &update, None).await;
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
    let (sender_coalition, sender_name, gateway_client, muted) = {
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
            state
                .client
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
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
        gateway_client: bool,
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
                gateway_client: flag(&state.client, "GatewayClient"),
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
        // Upstream skips gateway-proxied clients as recipients
        // entirely (their audio arrives via the gateway session).
        if peer.gateway_client {
            continue;
        }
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
    let has_targets = !targets.is_empty();
    for endpoint in targets {
        let _ = socket.send_to(raw, endpoint).await;
    }
    // Transmission logging (upstream `LogTransmission` call site):
    // only received transmissions (someone got the packet) with a
    // real first frequency and hop count 0 open/extend a record.
    if has_targets
        && packet.retransmission_count == 0
        && let Some(first) = packet.frequencies.first()
        && first.hz > 0.0
    {
        let frequency = if first.modulation == srs_protocol::voice::Modulation::INTERCOM {
            "INTERCOM".to_owned()
        } else {
            format!(
                "{:.3} {}",
                first.hz / 1e6,
                modulation_name(first.modulation.0)
            )
        };
        let now = std::time::SystemTime::now();
        let mut transmissions = shared.transmissions.lock().await;
        match transmissions.get_mut(&guid) {
            Some(entry) => {
                entry.end = now;
                entry.name.clone_from(&sender_name);
                entry.coalition = sender_coalition;
                entry.endpoint = Some(from);
            }
            None => {
                transmissions.insert(
                    guid.clone(),
                    TransmissionEntry {
                        start: now,
                        end: now,
                        frequency,
                        name: sender_name,
                        coalition: sender_coalition,
                        endpoint: Some(from),
                    },
                );
            }
        }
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
            "SRS_COMPATIBILITY_MODE" => {
                config.compatibility_mode = value
                    .parse()
                    .map_err(|error: String| format!("line {line_no}: {error}"))?;
                config.settings_overrides.remove(key);
            }
            "SRS_MODERN_CLIENT_VERSION" => {
                if version_parts(value).is_none() {
                    return Err(format!(
                        "line {line_no}: SRS_MODERN_CLIENT_VERSION is not a dotted numeric version: {value:?}"
                    ));
                }
                config.modern_client_version = value.to_owned();
                config.settings_overrides.remove(key);
            }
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
            "HTTP_SERVER_ENABLED" => {
                config.http_enabled = parse_bool(key, value, line_no)?;
            }
            "HTTP_SERVER_PORT" => {
                config.http_port = value.parse().map_err(|_| {
                    format!("line {line_no}: HTTP_SERVER_PORT is not a port: {value:?}")
                })?;
            }
            "HTTP_SERVER_ADDRESS" => {
                config.http_address = value.to_owned();
            }
            "HTTP_SERVER_API_KEY" => {
                config.http_api_key = value.to_owned();
            }
            "CLIENT_EXPORT_ENABLED" => {
                config.client_export_enabled = parse_bool(key, value, line_no)?;
            }
            "CLIENT_EXPORT_FILE_PATH" => {
                config.client_export_path = std::path::PathBuf::from(value);
            }
            "LOTATC_EXPORT_ENABLED" => {
                config.lotatc_export_enabled = parse_bool(key, value, line_no)?;
            }
            "LOTATC_EXPORT_IP" => {
                config.lotatc_export_ip = value.parse().map_err(|_| {
                    format!("line {line_no}: LOTATC_EXPORT_IP is not an IP: {value:?}")
                })?;
            }
            "LOTATC_EXPORT_PORT" => {
                config.lotatc_export_port = value.parse().map_err(|_| {
                    format!("line {line_no}: LOTATC_EXPORT_PORT is not a port: {value:?}")
                })?;
            }
            "TRANSMISSION_LOG_ENABLED" => {
                config.transmission_log_enabled = parse_bool(key, value, line_no)?;
            }
            "TRANSMISSION_LOG_RETENTION" => {
                config.transmission_log_retention_days = value.parse().map_err(|_| {
                    format!(
                        "line {line_no}: TRANSMISSION_LOG_RETENTION is not a day count: {value:?}"
                    )
                })?;
            }
            _ => {
                config
                    .settings_overrides
                    .insert(key.to_owned(), value.to_owned());
            }
        }
    }
    validate_compatibility(&config)?;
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
    dict.insert(
        "HTTP_SERVER_ENABLED".into(),
        config.http_enabled.to_string(),
    );
    dict.insert("HTTP_SERVER_PORT".into(), config.http_port.to_string());
    dict.insert("HTTP_SERVER_ADDRESS".into(), config.http_address.clone());
    dict.insert(
        "CLIENT_EXPORT_ENABLED".into(),
        config.client_export_enabled.to_string(),
    );
    dict.insert(
        "CLIENT_EXPORT_FILE_PATH".into(),
        config.client_export_path.to_string_lossy().into_owned(),
    );
    dict.insert(
        "LOTATC_EXPORT_ENABLED".into(),
        config.lotatc_export_enabled.to_string(),
    );
    dict.insert(
        "LOTATC_EXPORT_IP".into(),
        config.lotatc_export_ip.to_string(),
    );
    dict.insert(
        "LOTATC_EXPORT_PORT".into(),
        config.lotatc_export_port.to_string(),
    );
    dict.insert(
        "TRANSMISSION_LOG_ENABLED".into(),
        config.transmission_log_enabled.to_string(),
    );
    dict.insert(
        "TRANSMISSION_LOG_RETENTION".into(),
        config.transmission_log_retention_days.to_string(),
    );
    dict
}

#[cfg(test)]
mod tests {
    use super::{
        civil_from_days, days_from_civil, format_longdate, transmission_day_file_name,
        transmission_day_from_name,
    };
    use std::time::{Duration, SystemTime};

    #[test]
    fn civil_conversions_roundtrip_known_dates() {
        for (days, ymd) in [
            (0, (1970, 1, 1)),
            (19_782, (2024, 2, 29)),
            (20_000, (2024, 10, 4)),
            (20_803, (2026, 12, 16)),
        ] {
            assert_eq!(civil_from_days(days), ymd, "civil_from_days({days})");
            assert_eq!(days_from_civil(ymd.0, ymd.1, ymd.2), days);
        }
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(format_longdate(epoch), "1970-01-01 00:00:00.000");
        let t = epoch + Duration::from_secs(1_700_000_000);
        assert_eq!(format_longdate(t), "2023-11-14 22:13:20.000");
        assert_eq!(
            transmission_day_file_name(t),
            "2023-11-14-transmissionlog.csv"
        );
        assert_eq!(
            transmission_day_from_name("2023-11-14-transmissionlog.csv"),
            Some(days_from_civil(2023, 11, 14))
        );
        assert_eq!(transmission_day_from_name("not-a-date.csv"), None);
        assert_eq!(transmission_day_from_name("2023-13-01-x.csv"), None);
    }
}
