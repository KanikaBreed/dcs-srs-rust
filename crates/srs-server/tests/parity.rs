//! Control/voice parity details ported from upstream at d01f540c:
//! `PlayerRadioInfoBase.Equals` broadcast gating (retransmit- and
//! iff mic/control-only changes do not rebroadcast until a real
//! change or the forced refresh), gateway-proxied clients skipped
//! as voice recipients, and malformed-version messages dropped
//! without disconnecting.
use srs_client::{Coalition, Identity, Options, Radio, Session, TransponderState, disabled_radios};
use srs_protocol::control::{ControlMessage, MessageType};
use srs_protocol::voice::{ClientId, Modulation};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

const A_ID: &str = "AAAAAAAAAAAAAAAAAAAAAA";
const B_ID: &str = "BBBBBBBBBBBBBBBBBBBBBB";
const G_ID: &str = "GGGGGGGGGGGGGGGGGGGGGG";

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
        // Non-zero so the client-side policy accepts retransmit=true
        // edits (the equality test toggles the flag).
        retransmission_node_limit: 2,
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    (addr, tokio::spawn(server.run()))
}

async fn wait_peer<F: FnMut(&serde_json::Map<String, serde_json::Value>) -> bool>(
    session: &mut Session,
    peer: &str,
    mut done: F,
    label: &str,
) {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(client) = session.clients().get(peer)
                && done(client)
            {
                return;
            }
            session.next_event().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

fn radio_field<'a>(
    peer: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> &'a serde_json::Value {
    &peer["RadioInfo"]["radios"][1][field]
}

#[tokio::test]
async fn equality_ignores_retransmit_and_iff_mic_until_real_change() {
    let (addr, server) = start().await;
    let mut a = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    assert_eq!(a.authenticate("bluepw").await.unwrap(), Coalition::Blue);
    let mut radios = disabled_radios();
    radios[1] = Radio::tuned(251e6, Modulation::AM);
    a.set_radios(radios.clone()).await.unwrap();

    let mut b = Session::connect(addr, identity(B_ID, "Bravo"), options())
        .await
        .unwrap();
    assert_eq!(b.authenticate("bluepw").await.unwrap(), Coalition::Blue);
    wait_peer(
        &mut b,
        A_ID,
        |peer| radio_field(peer, "freq") == 251e6 && radio_field(peer, "retransmit") == false,
        "initial sync",
    )
    .await;

    // Move B into a background pump task publishing peer snapshots
    // (Session::next_event is not cancellation-safe, so timeouts
    // must never wrap it directly).
    let initial = b.clients().get(A_ID).cloned();
    let (snap_tx, snap_rx) =
        tokio::sync::watch::channel::<Option<serde_json::Map<String, serde_json::Value>>>(initial);
    let pump = tokio::spawn(async move {
        let mut b = b;
        loop {
            if b.next_event().await.is_err() {
                break;
            }
            let snap = b.clients().get(A_ID).cloned();
            if snap_tx.send(snap).is_err() {
                break;
            }
        }
    });
    let snapshot = |rx: &tokio::sync::watch::Receiver<
        Option<serde_json::Map<String, serde_json::Value>>,
    >| { rx.borrow().clone() };
    let mut peer = snapshot(&snap_rx).expect("initial peer snapshot");

    // Retransmit-only change: upstream RadioBase.Equals ignores
    // retransmit, so no rebroadcast happens (the stored state does
    // update and rides the next real change).
    radios[1].retransmit = true;
    a.set_radios(radios.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    if let Some(current) = snapshot(&snap_rx) {
        peer = current;
    }
    assert_eq!(
        radio_field(&peer, "retransmit"),
        false,
        "retransmit-only change must not rebroadcast (upstream Equals)"
    );

    // Establish an iff baseline first (mode/status change is a real
    // change and does broadcast).
    a.set_transponder(Some(TransponderState {
        control: 1,
        mic: 3,
        mode1: 51,
        mode2: -1,
        mode3: 7700,
        mode4: true,
        status: 1,
    }))
    .unwrap();
    a.set_radios(radios.clone()).await.unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(current) = snapshot(&snap_rx)
                && current["RadioInfo"]["iff"]["mic"] == 3
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("iff baseline broadcast timed out");

    // Mic-only change rides a radio update but Transponder.Equals
    // ignores mic (and control), so still no broadcast.
    a.set_transponder(Some(TransponderState {
        control: 0,
        mic: 4,
        mode1: 51,
        mode2: -1,
        mode3: 7700,
        mode4: true,
        status: 1,
    }))
    .unwrap();
    a.set_radios(radios.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    if let Some(current) = snapshot(&snap_rx) {
        peer = current;
    }
    assert_eq!(
        peer["RadioInfo"]["iff"]["mic"], 3,
        "iff mic/control-only change must not rebroadcast (upstream Transponder.Equals)"
    );

    // A real change (frequency) rebroadcasts the whole stored
    // RadioInfo, including the previously suppressed fields.
    radios[1] = Radio::tuned(253e6, Modulation::AM);
    radios[1].retransmit = true;
    a.set_radios(radios).await.unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(current) = snapshot(&snap_rx)
                && radio_field(&current, "freq") == 253e6
                && radio_field(&current, "retransmit") == true
            {
                return current;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map(|current| {
        assert_eq!(current["RadioInfo"]["iff"]["mic"], 4);
    })
    .expect("frequency change broadcast timed out");

    pump.abort();
    server.abort();
}

#[tokio::test]
async fn gateway_proxied_clients_are_skipped_as_voice_recipients() {
    let (addr, server) = start().await;

    // Gateway-proxied peer: registered by a crafted SYNC with
    // GatewayClient=true and a tuned radio; its voice endpoint is
    // learned from its identity datagram like everyone else's.
    let gateway_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let gateway_client = serde_json::json!({
        "ClientGuid": G_ID,
        "Name": "GatewayUnit",
        "Coalition": 2,
        "Seat": 0,
        "AllowRecord": false,
        "Gateway": false,
        "GatewayClient": true,
        "DISEntityId": -1,
        "LatLngPosition": { "lat": 0.0, "lng": 0.0, "alt": 0.0 },
        "RadioInfo": {
            "ambient": { "vol": 0.0, "abType": "" },
            "iff": { "control": 2, "mic": -1, "mode1": -1, "mode2": -1, "mode3": -1, "mode4": false, "status": 0 },
            "radios": (0..11).map(|i| serde_json::json!({
                "enc": false, "encKey": 0,
                "freq": if i == 1 { 251e6 } else { 1.0 },
                "modulation": if i == 1 { 0 } else { 3 },
                "retransmit": false, "secFreq": 1.0, "IntercomUnitId": 0,
                "Model": "", "Name": ""
            })).collect::<Vec<_>>(),
            "unit": "", "unitId": 0,
        },
    })
    .as_object()
    .unwrap()
    .clone();
    let mut raw = TcpStream::connect(addr).await.unwrap();
    let mut sync = ControlMessage::new(MessageType::SYNC, "2.4.1.0");
    sync.client = Some(gateway_client);
    raw.write_all(&sync.encode().unwrap()).await.unwrap();
    gateway_udp.send_to(G_ID.as_bytes(), addr).await.unwrap();
    // Drain the identity echo so the later silence check only sees
    // possible voice relays.
    let mut echo = vec![0u8; 64];
    let (n, _) = timeout(Duration::from_secs(5), gateway_udp.recv_from(&mut echo))
        .await
        .expect("identity echo timed out")
        .unwrap();
    assert_eq!(&echo[..n], G_ID.as_bytes(), "identity echo mismatch");

    // Normal peers A (sender) and B (receiver), both tuned 251 AM.
    let mut a = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    a.authenticate("bluepw").await.unwrap();
    let mut b = Session::connect(addr, identity(B_ID, "Bravo"), options())
        .await
        .unwrap();
    b.authenticate("bluepw").await.unwrap();
    for session in [&mut a, &mut b] {
        let mut radios = disabled_radios();
        radios[1] = Radio::tuned(251e6, Modulation::AM);
        session.set_radios(radios).await.unwrap();
    }
    let mut a_voice = a.open_voice().await.unwrap();
    let mut b_voice = b.open_voice().await.unwrap();

    a_voice.press_ptt(1).unwrap();
    a_voice.send_frame(b"parity-marker").await.unwrap();
    a_voice.release_ptt();

    // B receives the relay (proves routing happened)…
    let received = timeout(Duration::from_secs(5), async {
        loop {
            if let srs_client::voice::VoiceEvent::Voice(packet) =
                b_voice.next_event().await.unwrap()
                && packet.audio == b"parity-marker"
            {
                return;
            }
        }
    })
    .await;
    assert!(
        received.is_ok(),
        "normal peer did not receive relayed voice"
    );

    // …while the gateway-proxied peer's endpoint gets nothing.
    let mut buf = vec![0u8; 4096];
    assert!(
        timeout(Duration::from_millis(500), gateway_udp.recv_from(&mut buf))
            .await
            .is_err(),
        "gateway-proxied client received a direct voice relay"
    );

    server.abort();
}

#[tokio::test]
async fn malformed_version_message_is_dropped_session_kept() {
    let (addr, server) = start().await;
    let stream = TcpStream::connect(addr).await.unwrap();
    let (read_half, mut stream) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let client = serde_json::json!({
        "ClientGuid": A_ID,
        "Name": "Alpha",
        "Coalition": 0,
        "Seat": 0,
        "RadioInfo": { "radios": [], "unit": "", "unitId": 0 },
    })
    .as_object()
    .unwrap()
    .clone();

    // Malformed version: upstream Version.Parse throws; the message
    // is dropped with no reply and no disconnect.
    let mut bad = ControlMessage::new(MessageType::SYNC, "banana");
    bad.client = Some(client.clone());
    stream.write_all(&bad.encode().unwrap()).await.unwrap();
    let mut line = String::new();
    assert!(
        timeout(Duration::from_millis(500), reader.read_line(&mut line))
            .await
            .is_err(),
        "malformed-version SYNC must not be answered"
    );

    // A well-formed SYNC on the same connection registers and syncs.
    let mut good = ControlMessage::new(MessageType::SYNC, "2.4.1.0");
    good.client = Some(client);
    stream.write_all(&good.encode().unwrap()).await.unwrap();
    timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("no SYNC reply after malformed version")
        .unwrap();
    let reply = ControlMessage::decode_json(line.as_bytes()).unwrap();
    assert_eq!(reply.message_type, MessageType::SYNC);

    server.abort();
}
