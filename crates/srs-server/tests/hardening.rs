//! Hardening regressions: EAM messages naming another guid are
//! ignored, oversized newline-free frames disconnect instead of
//! growing memory, and HTTP kick/ban by name percent-decodes the
//! route suffix.
use serde_json::json;
use srs_client::{Identity, Options, Session};
use srs_protocol::control::{ControlMessage, MessageType};
use srs_protocol::voice::ClientId;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const A_ID: &str = "AAAAAAAAAAAAAAAAAAAAAA";
const ATTACKER_ID: &str = "XXXXXXXXXXXXXXXXXXXXXX";
const API_KEY: &str = "fixture-admin-key";

fn identity(id: &str, name: &str) -> Identity {
    Identity::new(ClientId::from_bytes(id.as_bytes()).unwrap(), name)
}

fn options() -> Options {
    Options {
        operation_timeout: Duration::from_secs(2),
        ..Options::default()
    }
}

async fn start() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        blue_password: "bluepw".into(),
        red_password: "redpw".into(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    (addr, tokio::spawn(server.run()))
}

fn client_json(guid: &str, name: &str) -> serde_json::Map<String, serde_json::Value> {
    json!({
        "ClientGuid": guid,
        "Name": name,
        "Coalition": 0,
        "Seat": 0,
        "AllowRecord": false,
        "Gateway": false,
        "GatewayClient": false,
        "DISEntityId": -1,
        "LatLngPosition": { "lat": 0.0, "lng": 0.0, "alt": 0.0 },
        "RadioInfo": { "radios": [], "unit": "", "unitId": 0 },
    })
    .as_object()
    .unwrap()
    .clone()
}

#[tokio::test]
async fn eam_password_naming_another_guid_is_ignored() {
    let (addr, server) = start().await;
    let mut victim = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    assert_eq!(
        victim.authenticate("bluepw").await.unwrap(),
        srs_client::Coalition::Blue
    );

    // Attacker registers under its own guid, then sends an EAM
    // password naming the victim's guid with the red password.
    let mut attacker = TcpStream::connect(addr).await.unwrap();
    let mut sync = ControlMessage::new(MessageType::SYNC, "2.4.1.0");
    sync.client = Some(client_json(ATTACKER_ID, "Attacker"));
    attacker.write_all(&sync.encode().unwrap()).await.unwrap();
    let mut eam = ControlMessage::new(MessageType::EXTERNAL_AWACS_MODE_PASSWORD, "2.4.1.0");
    eam.client = Some(client_json(A_ID, "Alpha"));
    eam.external_awacs_mode_password = Some("redpw".into());
    attacker.write_all(&eam.encode().unwrap()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;

    // A fresh observer still sees the victim as Blue (2).
    let observer = Session::connect(addr, identity(B_ID, "Observer"), options())
        .await
        .unwrap();
    let coalition = observer
        .clients()
        .get(A_ID)
        .and_then(|client| client.get("Coalition"))
        .and_then(serde_json::Value::as_u64);
    assert_eq!(coalition, Some(2), "victim coalition must be unchanged");
    drop(attacker);
    server.abort();
}

const B_ID: &str = "BBBBBBBBBBBBBBBBBBBBBB";

#[tokio::test]
async fn oversized_newline_free_frame_disconnects() {
    let (addr, server) = start().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    // One MiB plus slack, with no newline: the bounded reader must
    // refuse this instead of accumulating it.
    stream
        .write_all(&vec![b'x'; 1024 * 1024 + 16])
        .await
        .unwrap();
    let mut buf = [0u8; 1];
    let closed = timeout(Duration::from_secs(5), stream.read(&mut buf)).await;
    assert!(
        matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
        "oversized frame must disconnect, got {closed:?}"
    );
    // The server is still usable for a legitimate client.
    let _session = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn http_kick_by_percent_encoded_name() {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        http_enabled: true,
        http_address: "127.0.0.1".into(),
        http_port: 0,
        http_api_key: API_KEY.into(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let http_addr = server.http_addr().expect("HTTP listener bound");
    let server = tokio::spawn(server.run());

    let victim = Session::connect(addr, identity(A_ID, "Red Leader"), options())
        .await
        .unwrap();

    let mut stream = TcpStream::connect(http_addr).await.unwrap();
    stream
        .write_all(
            format!(
                "POST /client/kick/nameRed%20Leader HTTP/1.1\r\nHost: 127.0.0.1\r\nX-API-KEY: {API_KEY}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("HTTP response timed out")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&response).contains("200"),
        "percent-encoded name must kick, got: {}",
        String::from_utf8_lossy(&response)
    );
    // The kicked client leaves the roster.
    timeout(Duration::from_secs(5), async {
        loop {
            let mut probe = TcpStream::connect(http_addr).await.unwrap();
            probe
                .write_all(
                    format!(
                        "GET /clients HTTP/1.1\r\nHost: 127.0.0.1\r\nX-API-KEY: {API_KEY}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = Vec::new();
            probe.read_to_end(&mut response).await.unwrap();
            let body = String::from_utf8_lossy(&response)
                .split("\r\n\r\n")
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            if !body.contains(A_ID) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("kicked client never left the roster");
    drop(victim);
    server.abort();
}
