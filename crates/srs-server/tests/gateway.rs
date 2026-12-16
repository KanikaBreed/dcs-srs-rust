//! Gateway-proxied clients (upstream `HandleGatewayClientUpdate`
//! / disconnect cascade at d01f540c): registration on first sight
//! through a gateway session, metadata/full rebroadcasts (with
//! upstream's stored-state quirk on full updates), explicit
//! gateway disconnect, and cascade removal when the gateway
//! session itself drops.
use serde_json::{Value, json};
use srs_client::{Coalition, Identity, Options, Session};
use srs_protocol::control::{ControlMessage, MessageType};
use srs_protocol::voice::ClientId;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

const GW_ID: &str = "GGGGGGGGGGGGGGGGGGGGGG";
const P_ID: &str = "PPPPPPPPPPPPPPPPPPPPPP";
const B_ID: &str = "BBBBBBBBBBBBBBBBBBBBBB";

fn identity(id: &str, name: &str) -> Identity {
    Identity::new(ClientId::from_bytes(id.as_bytes()).unwrap(), name)
}

fn options() -> Options {
    Options {
        operation_timeout: Duration::from_secs(2),
        ..Options::default()
    }
}

fn radios(freq: f64) -> Value {
    (0..11)
        .map(|i| {
            json!({
                "enc": false, "encKey": 0,
                "freq": if i == 1 { freq } else { 1.0 },
                "modulation": if i == 1 { 0 } else { 3 },
                "retransmit": false, "secFreq": 1.0, "IntercomUnitId": 0,
                "Model": "", "Name": ""
            })
        })
        .collect::<Vec<_>>()
        .into()
}

fn proxied_client(name: &str, freq: f64) -> serde_json::Map<String, Value> {
    json!({
        "ClientGuid": P_ID,
        "Name": name,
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
            "radios": radios(freq),
            "unit": "Viper 1-1", "unitId": 4242,
        },
    })
    .as_object()
    .unwrap()
    .clone()
}

/// Observer snapshot for the proxied client as seen by B.
#[derive(Clone, Debug)]
struct Snap {
    present: bool,
    name: String,
    freq: f64,
    gateway_present: bool,
}

#[tokio::test]
async fn gateway_proxied_lifecycle_and_cascade() {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        blue_password: "bluepw".into(),
        red_password: "redpw".into(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());

    // Observer B (real session), pumped in the background because
    // Session::next_event is not cancellation-safe.
    let mut b = Session::connect(addr, identity(B_ID, "Bravo"), options())
        .await
        .unwrap();
    assert_eq!(b.authenticate("bluepw").await.unwrap(), Coalition::Blue);
    let (snap_tx, snap_rx) = tokio::sync::watch::channel(Snap {
        present: false,
        name: String::new(),
        freq: 0.0,
        gateway_present: false,
    });
    let pump = tokio::spawn(async move {
        loop {
            if b.next_event().await.is_err() {
                break;
            }
            let clients = b.clients();
            let snap = match clients.get(P_ID) {
                Some(peer) => Snap {
                    present: true,
                    name: peer["Name"].as_str().unwrap_or_default().to_owned(),
                    freq: peer["RadioInfo"]["radios"][1]["freq"]
                        .as_f64()
                        .unwrap_or(0.0),
                    gateway_present: clients.contains_key(GW_ID),
                },
                None => Snap {
                    present: false,
                    name: String::new(),
                    freq: 0.0,
                    gateway_present: clients.contains_key(GW_ID),
                },
            };
            if snap_tx.send(snap).is_err() {
                break;
            }
        }
    });
    async fn wait_snap(
        rx: &tokio::sync::watch::Receiver<Snap>,
        label: &str,
        mut done: impl FnMut(&Snap) -> bool,
    ) {
        timeout(Duration::from_secs(10), async {
            loop {
                if done(&rx.borrow()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}; last={:?}", rx.borrow()));
    }

    // Gateway session: registers itself, then announces the
    // proxied client with a full update.
    let mut gw = TcpStream::connect(addr).await.unwrap();
    let gateway_client = json!({
        "ClientGuid": GW_ID,
        "Name": "Gateway",
        "Coalition": 0,
        "Seat": 0,
        "AllowRecord": false,
        "Gateway": true,
        "GatewayClient": false,
        "DISEntityId": -1,
        "LatLngPosition": { "lat": 0.0, "lng": 0.0, "alt": 0.0 },
        "RadioInfo": { "radios": [], "unit": "", "unitId": 0 },
    })
    .as_object()
    .unwrap()
    .clone();
    let mut sync = ControlMessage::new(MessageType::SYNC, "2.4.1.0");
    sync.client = Some(gateway_client);
    gw.write_all(&sync.encode().unwrap()).await.unwrap();

    let mut full = ControlMessage::new(MessageType::GATEWAY_CLIENT_FULL_UPDATE, "2.4.1.0");
    full.client = Some(proxied_client("Proxied", 251e6));
    gw.write_all(&full.encode().unwrap()).await.unwrap();
    wait_snap(&snap_rx, "proxied registration", |snap| {
        snap.present && snap.freq == 251e6 && snap.gateway_present
    })
    .await;

    // Metadata update: name changes, radios retained.
    let mut meta = ControlMessage::new(MessageType::GATEWAY_CLIENT_METADATA_UPDATE, "2.4.1.0");
    meta.client = Some(proxied_client("ProxiedTwo", 251e6));
    gw.write_all(&meta.encode().unwrap()).await.unwrap();
    wait_snap(&snap_rx, "proxied metadata rename", |snap| {
        snap.present && snap.name == "ProxiedTwo" && snap.freq == 251e6
    })
    .await;

    // Full update with a new frequency: upstream rebroadcasts the
    // *stored* proxied state (the message radios are never copied
    // for a known client), so B must still see 251 MHz. This pins
    // the upstream quirk deliberately.
    let mut full2 = ControlMessage::new(MessageType::GATEWAY_CLIENT_FULL_UPDATE, "2.4.1.0");
    full2.client = Some(proxied_client("ProxiedTwo", 253e6));
    gw.write_all(&full2.encode().unwrap()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        snap_rx.borrow().freq,
        251e6,
        "full update for a known proxied client rebroadcasts stored state (upstream quirk)"
    );

    // Explicit gateway disconnect removes the proxied client.
    let mut disc = ControlMessage::new(MessageType::GATEWAY_CLIENT_DISCONNECT, "2.4.1.0");
    disc.client = Some(proxied_client("ProxiedTwo", 251e6));
    gw.write_all(&disc.encode().unwrap()).await.unwrap();
    wait_snap(&snap_rx, "proxied explicit disconnect", |snap| {
        !snap.present && snap.gateway_present
    })
    .await;

    // Re-announce (fresh registration picks up the new radios)…
    let mut full3 = ControlMessage::new(MessageType::GATEWAY_CLIENT_FULL_UPDATE, "2.4.1.0");
    full3.client = Some(proxied_client("ProxiedThree", 253e6));
    gw.write_all(&full3.encode().unwrap()).await.unwrap();
    wait_snap(&snap_rx, "proxied re-registration", |snap| {
        snap.present && snap.freq == 253e6
    })
    .await;

    // …then drop the gateway session: both it and its proxied
    // client cascade away.
    drop(gw);
    wait_snap(&snap_rx, "gateway cascade", |snap| {
        !snap.present && !snap.gateway_present
    })
    .await;

    pump.abort();
    handle.abort();
}
