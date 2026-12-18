//! Server-side compatibility policy: stock, mixed, and modern-only.
use serde_json::{Map, Value, json};
use srs_client::{Error, Identity, Options, Session};
use srs_protocol::control::{ControlMessage, MessageType};
use srs_protocol::voice::ClientId;
use srs_server::CompatibilityMode;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const LEGACY_ID: &str = "AAAAAAAAAAAAAAAAAAAAAA";
const CURRENT_ID: &str = "BBBBBBBBBBBBBBBBBBBBBB";

fn identity(id: &str) -> Identity {
    Identity::new(ClientId::from_bytes(id.as_bytes()).unwrap(), id)
}

fn options(version: &str) -> Options {
    Options {
        compatibility_version: version.into(),
        operation_timeout: Duration::from_secs(2),
        ..Options::default()
    }
}

async fn start(mode: CompatibilityMode) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        compatibility_mode: mode,
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    (addr, tokio::spawn(server.run()))
}

async fn write_message<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, message: &ControlMessage) {
    writer.write_all(&message.encode().unwrap()).await.unwrap();
}

async fn read_message<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> ControlMessage {
    let mut line = String::new();
    let count = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(count > 0, "connection closed before a control message");
    ControlMessage::decode_json(line.as_bytes()).unwrap()
}

fn client_message(message_type: MessageType, version: &str, guid: &str) -> ControlMessage {
    let mut message = ControlMessage::new(message_type, version);
    message.client = Some(Map::from_iter([
        ("ClientGuid".into(), Value::String(guid.into())),
        ("Name".into(), Value::String("fixture".into())),
        ("GatewayClient".into(), json!(true)),
    ]));
    message
}

#[tokio::test]
async fn stock_and_mixed_accept_legacy_and_current_clients() {
    for mode in [CompatibilityMode::Stock, CompatibilityMode::Mixed] {
        let (addr, server) = start(mode).await;
        let legacy = Session::connect(addr, identity(LEGACY_ID), options("2.3.8.0"))
            .await
            .unwrap_or_else(|error| panic!("{mode:?} rejected legacy client: {error:?}"));
        let current = Session::connect(addr, identity(CURRENT_ID), options("2.4.1.0"))
            .await
            .unwrap_or_else(|error| panic!("{mode:?} rejected current client: {error:?}"));
        assert_eq!(legacy.server_version(), Some("2.4.1.0"));
        assert_eq!(current.server_version(), Some("2.4.1.0"));
        assert!(
            current.clients().contains_key(LEGACY_ID),
            "{mode:?} did not retain the simultaneous legacy client"
        );
        drop(legacy);
        drop(current);
        server.abort();
    }
}

#[tokio::test]
async fn modern_only_rejects_legacy_with_stock_mismatch_and_accepts_current() {
    let (addr, server) = start(CompatibilityMode::ModernOnly).await;
    let legacy = Session::connect(addr, identity(LEGACY_ID), options("2.3.8.0")).await;
    match legacy {
        Err(Error::IncompatibleVersion) => {}
        _ => panic!("legacy client was not rejected with VERSION_MISMATCH"),
    }
    let current = Session::connect(addr, identity(CURRENT_ID), options("2.4.1.0"))
        .await
        .unwrap();
    assert_eq!(current.server_version(), Some("2.4.1.0"));
    // A duplicate GUID must not bypass the modern-only policy either.
    let duplicate_legacy = Session::connect(addr, identity(CURRENT_ID), options("2.3.8.0")).await;
    assert!(matches!(duplicate_legacy, Err(Error::IncompatibleVersion)));
    drop(current);
    server.abort();
}

#[tokio::test]
async fn modern_threshold_is_configurable_and_validated() {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        compatibility_mode: CompatibilityMode::ModernOnly,
        modern_client_version: "2.4.0.0".into(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());
    assert!(matches!(
        Session::connect(addr, identity(LEGACY_ID), options("2.3.8.0")).await,
        Err(Error::IncompatibleVersion)
    ));
    Session::connect(addr, identity(CURRENT_ID), options("2.4.0.0"))
        .await
        .unwrap();
    handle.abort();

    let invalid = srs_server::Config {
        compatibility_mode: CompatibilityMode::ModernOnly,
        modern_client_version: "1.0.0.0".into(),
        ..srs_server::Config::default()
    };
    assert!(srs_server::Server::bind(invalid).await.is_err());
}

#[tokio::test]
async fn modern_only_rejects_malformed_versions_and_gateway_clients() {
    let (addr, server) = start(CompatibilityMode::ModernOnly).await;
    let stream = TcpStream::connect(addr).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    write_message(
        &mut write,
        &client_message(MessageType::SYNC, "not-a-version", LEGACY_ID),
    )
    .await;
    let mismatch = read_message(&mut reader).await;
    assert_eq!(mismatch.message_type, MessageType::VERSION_MISMATCH);
    drop(reader);
    server.abort();

    let (addr, server) = start(CompatibilityMode::ModernOnly).await;
    let stream = TcpStream::connect(addr).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    write_message(
        &mut write,
        &client_message(MessageType::SYNC, "2.4.1.0", CURRENT_ID),
    )
    .await;
    write_message(
        &mut write,
        &client_message(
            MessageType::GATEWAY_CLIENT_FULL_UPDATE,
            "2.4.1.0",
            LEGACY_ID,
        ),
    )
    .await;
    let mut saw_mismatch = false;
    for _ in 0..20 {
        let message = read_message(&mut reader).await;
        if message.message_type == MessageType::VERSION_MISMATCH {
            saw_mismatch = true;
            break;
        }
    }
    assert!(saw_mismatch, "gateway client was not rejected");
    drop(reader);
    server.abort();
}

#[test]
fn compatibility_config_is_typed_and_not_broadcast_as_an_override() {
    let base = srs_server::Config {
        settings_overrides: std::collections::BTreeMap::from([
            ("SRS_COMPATIBILITY_MODE".into(), "modern-only".into()),
            ("SRS_MODERN_CLIENT_VERSION".into(), "2.3.8.0".into()),
        ]),
        ..srs_server::Config::default()
    };
    let config = srs_server::parse_config_str(
        "SRS_COMPATIBILITY_MODE = mixed\nSRS_MODERN_CLIENT_VERSION = 2.4.0.0\n",
        base,
    )
    .unwrap();
    assert_eq!(config.compatibility_mode, CompatibilityMode::Mixed);
    assert_eq!(config.modern_client_version, "2.4.0.0");
    assert!(
        !config
            .settings_overrides
            .contains_key("SRS_COMPATIBILITY_MODE")
    );
    assert!(
        !config
            .settings_overrides
            .contains_key("SRS_MODERN_CLIENT_VERSION")
    );
    assert!(
        srs_server::parse_config_str(
            "SRS_COMPATIBILITY_MODE = sometimes\n",
            srs_server::Config::default()
        )
        .is_err()
    );
    assert!(
        srs_server::parse_config_str(
            "SRS_MODERN_CLIENT_VERSION = latest\n",
            srs_server::Config::default()
        )
        .is_err()
    );
}
