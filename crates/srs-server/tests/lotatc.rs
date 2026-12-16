//! LotATC export (upstream `StartExport` second task): every 2 s a
//! UDP datagram carries only IFF-bearing clients in the export
//! shape, with upstream's two-seat merge. Raw crafted wire clients
//! drive the stored-JSON state the export reads.
use serde_json::{Value, json};
use srs_protocol::control::{ControlMessage, MessageType};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

const A: &str = "AAAAAAAAAAAAAAAAAAAAAA";
const B: &str = "BBBBBBBBBBBBBBBBBBBBBB";
const C: &str = "CCCCCCCCCCCCCCCCCCCCCC";
const D: &str = "DDDDDDDDDDDDDDDDDDDDDD";
const E: &str = "EEEEEEEEEEEEEEEEEEEEEE";
const F: &str = "FFFFFFFFFFFFFFFFFFFFFF";

async fn raw_client(
    addr: SocketAddr,
    guid: &str,
    name: &str,
    seat: i64,
    unit: &str,
    unit_id: u64,
    iff: Option<Value>,
) -> TcpStream {
    let mut info = json!({
        "ambient": { "vol": 0.0, "abType": "" },
        "radios": [],
        "unit": unit,
        "unitId": unit_id,
    });
    if let Some(iff) = iff {
        info["iff"] = iff;
    }
    let client = json!({
        "ClientGuid": guid,
        "Name": name,
        "Coalition": 2,
        "Seat": seat,
        "AllowRecord": false,
        "Gateway": false,
        "DISEntityId": -1,
        "LatLngPosition": { "lat": 1.0, "lng": 2.0, "alt": 3.0 },
        "RadioInfo": info,
    })
    .as_object()
    .unwrap()
    .clone();
    let mut message = ControlMessage::new(MessageType::SYNC, "2.4.1.0");
    message.client = Some(client);
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&message.encode().unwrap()).await.unwrap();
    stream
}

fn iff_of(clients: &[Value], guid: &str) -> Option<Value> {
    clients
        .iter()
        .find(|client| client["ClientGuid"] == guid)
        .map(|client| client["RadioInfo"]["iff"].clone())
}

fn export_matches(export: &Value) -> bool {
    let Some(clients) = export["Clients"].as_array() else {
        return false;
    };
    let guids: Vec<&str> = clients
        .iter()
        .filter_map(|client| client["ClientGuid"].as_str())
        .collect();
    // F (no iff) is excluded; the five IFF clients are present.
    if guids.len() != 5 || guids.contains(&F) {
        return false;
    }
    // F-14 pair (unitId 555): first seat takes the second seat's iff
    // (upstream Copy(): control resets to DISABLED = 2).
    let a = iff_of(clients, A).unwrap();
    let b = iff_of(clients, B).unwrap();
    if !(a["mode1"] == 77 && a["mic"] == 4 && a["status"] == 2 && a["control"] == 2) {
        return false;
    }
    if !(b["mode1"] == 77 && b["control"] == 2) {
        return false;
    }
    // Non-F-14 pair (unitId 777): second seat takes the first's iff.
    let c = iff_of(clients, C).unwrap();
    let d = iff_of(clients, D).unwrap();
    if !(c["mode1"] == 44 && d["mode1"] == 44) {
        return false;
    }
    // OFF transponder is hidden behind a default one.
    let e = iff_of(clients, E).unwrap();
    if !(e["mode1"] == -1 && e["mode2"] == -1 && e["status"] == 0 && e["control"] == 2) {
        return false;
    }
    // Radios are nulled in the export shape.
    clients
        .iter()
        .all(|client| client["RadioInfo"]["radios"].is_null())
}

#[tokio::test]
async fn lotatc_export_merges_seats_and_hides_off() {
    let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let lotatc_port = listener.local_addr().unwrap().port();
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        lotatc_export_enabled: true,
        lotatc_export_ip: std::net::IpAddr::from([127, 0, 0, 1]),
        lotatc_export_port: lotatc_port,
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());

    let _streams = [
        raw_client(
            addr,
            A,
            "Alpha",
            0,
            "F-14 Tomcat",
            555,
            Some(json!({ "control": 1, "mic": 3, "mode1": 11, "mode2": 22, "mode3": 33, "mode4": true, "status": 1 })),
        )
        .await,
        raw_client(
            addr,
            B,
            "Bravo",
            1,
            "F-14 Tomcat",
            555,
            Some(json!({ "control": 1, "mic": 4, "mode1": 77, "mode2": 66, "mode3": 55, "mode4": false, "status": 2 })),
        )
        .await,
        raw_client(
            addr,
            C,
            "Charlie",
            0,
            "F/A-18C",
            777,
            Some(json!({ "control": 0, "mic": 2, "mode1": 44, "mode2": -1, "mode3": -1, "mode4": false, "status": 1 })),
        )
        .await,
        raw_client(
            addr,
            D,
            "Delta",
            1,
            "F/A-18C",
            777,
            Some(json!({ "control": 0, "mic": 2, "mode1": 55, "mode2": -1, "mode3": -1, "mode4": false, "status": 1 })),
        )
        .await,
        raw_client(
            addr,
            E,
            "Echo",
            0,
            "Other",
            999,
            Some(json!({ "control": 1, "mic": 1, "mode1": 51, "mode2": -1, "mode3": -1, "mode4": false, "status": 0 })),
        )
        .await,
        raw_client(addr, F, "Foxtrot", 0, "NoIff", 111, None).await,
    ];

    let mut buf = vec![0u8; 65536];
    let matched = timeout(Duration::from_secs(15), async {
        loop {
            let (n, _) = listener.recv_from(&mut buf).await.unwrap();
            let export: Value = serde_json::from_slice(&buf[..n]).unwrap();
            if export_matches(&export) {
                break export;
            }
        }
    })
    .await
    .expect("no LotATC datagram matched the merged export");
    assert_eq!(matched["ServerVersion"], "2.4.1.0");

    handle.abort();
}

#[tokio::test]
async fn lotatc_disabled_sends_nothing() {
    let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let lotatc_port = listener.local_addr().unwrap().port();
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        lotatc_export_enabled: false,
        lotatc_export_port: lotatc_port,
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());
    let _stream = raw_client(
        addr,
        A,
        "Alpha",
        0,
        "Other",
        999,
        Some(json!({ "status": 1, "mode1": 12 })),
    )
    .await;
    let mut buf = vec![0u8; 4096];
    assert!(
        timeout(Duration::from_millis(2500), listener.recv_from(&mut buf))
            .await
            .is_err(),
        "disabled LotATC export sent a datagram"
    );
    handle.abort();
}

#[test]
fn lotatc_config_keys_are_typed() {
    let config = srs_server::parse_config_str(
        "LOTATC_EXPORT_ENABLED = true\nLOTATC_EXPORT_IP = 127.0.0.2\nLOTATC_EXPORT_PORT = 9999\n",
        srs_server::Config::default(),
    )
    .unwrap();
    assert!(config.lotatc_export_enabled);
    assert_eq!(config.lotatc_export_ip.to_string(), "127.0.0.2");
    assert_eq!(config.lotatc_export_port, 9999);
    assert!(
        !config
            .settings_overrides
            .contains_key("LOTATC_EXPORT_ENABLED")
    );
    assert!(
        srs_server::parse_config_str("LOTATC_EXPORT_IP = nope\n", srs_server::Config::default())
            .is_err()
    );
}
