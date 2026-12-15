//! Phase-B voice-relay interop: two real `srs-client` voice
//! connections through the server's UDP router on loopback.
use srs_client::voice::{VoiceConnection, VoiceEvent};
use srs_client::{Identity, Options, Radio, Session, disabled_radios};
use srs_protocol::voice::{ClientId, Frequency, Modulation, VoicePacket};
use std::time::Duration;
use tokio::time::timeout;

const A_ID: &str = "AAAAAAAAAAAAAAAAAAAAAA";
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

async fn start(
    mutate: impl FnOnce(&mut srs_server::Config),
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let mut config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        blue_password: "bluepw".into(),
        red_password: "redpw".into(),
        ..srs_server::Config::default()
    };
    mutate(&mut config);
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    (addr, tokio::spawn(server.run()))
}

/// Connects, authenticates, tunes radio 1, and registers voice.
async fn joined(
    addr: std::net::SocketAddr,
    id: &str,
    name: &str,
    password: &str,
    freq_hz: f64,
) -> (Session, VoiceConnection) {
    let mut session = Session::connect(addr, identity(id, name), options())
        .await
        .unwrap();
    session.authenticate(password).await.unwrap();
    let mut radios = disabled_radios();
    radios[1] = Radio::tuned(freq_hz, Modulation::AM);
    session.set_radios(radios).await.unwrap();
    let voice = session.open_voice().await.unwrap();
    assert!(voice.is_ready(), "voice registration echoed");
    (session, voice)
}

async fn next_voice(voice: &mut VoiceConnection) -> srs_client::voice::ReceivedVoice {
    timeout(Duration::from_secs(3), async {
        loop {
            match voice.next_event().await.unwrap() {
                VoiceEvent::Voice(received) => return received,
                _ => continue,
            }
        }
    })
    .await
    .expect("voice packet within deadline")
}

async fn expect_silence(voice: &mut VoiceConnection) {
    let heard = timeout(Duration::from_millis(400), async {
        loop {
            match voice.next_event().await.unwrap() {
                VoiceEvent::Voice(received) => return received,
                _ => continue,
            }
        }
    })
    .await;
    assert!(heard.is_err(), "unexpected voice packet arrived");
}

#[tokio::test]
async fn voice_relays_to_tuned_peer_across_coalitions_by_default() {
    let (addr, server) = start(|_| {}).await;
    let (_sa, mut va) = joined(addr, A_ID, "Alpha", "bluepw", 251e6).await;
    let (_sb, mut vb) = joined(addr, B_ID, "Bravo", "redpw", 251e6).await;
    va.press_ptt(1).unwrap();
    va.send_frame(&[1, 2, 3]).await.unwrap();
    let received = next_voice(&mut vb).await;
    assert_eq!(received.audio, vec![1, 2, 3]);
    assert_eq!(
        received.original_client_id,
        ClientId::from_bytes(A_ID.as_bytes()).unwrap()
    );
    assert_eq!(received.frequencies[0].hz, 251e6);
    assert_eq!(received.frequencies[0].modulation, Modulation::AM);
    server.abort();
}

#[tokio::test]
async fn test_frequency_loops_back_to_sender_only() {
    let (addr, server) = start(|_| {}).await;
    let (_sa, mut va) = joined(addr, A_ID, "Alpha", "bluepw", 247.2e6).await;
    let (_sb, mut vb) = joined(addr, B_ID, "Bravo", "redpw", 251e6).await;
    va.press_ptt(1).unwrap();
    va.send_frame(&[9, 9]).await.unwrap();
    let received = next_voice(&mut va).await;
    assert_eq!(
        received.audio,
        vec![9, 9],
        "test frequency echoes to sender"
    );
    expect_silence(&mut vb).await;
    server.abort();
}

#[tokio::test]
async fn retransmission_hop_limit_drops_relayed_packets() {
    let (addr, server) = start(|_| {}).await;
    let (_sa, mut va) = joined(addr, A_ID, "Alpha", "bluepw", 251e6).await;
    let (_sb, mut vb) = joined(addr, B_ID, "Bravo", "redpw", 251e6).await;
    let craft = |count: u8| {
        VoicePacket {
            audio: &[7, 7],
            frequencies: vec![Frequency {
                hz: 251e6,
                modulation: Modulation::AM,
                encryption: 0,
            }],
            unit_id: 100_000_001,
            packet_number: 77,
            retransmission_count: count,
            original_client_id: ClientId::from_bytes(A_ID.as_bytes()).unwrap(),
            client_id: ClientId::from_bytes(A_ID.as_bytes()).unwrap(),
        }
        .encode()
        .unwrap()
    };
    va.send_relay(&craft(1)).await;
    expect_silence(&mut vb).await;
    va.send_relay(&craft(0)).await;
    let received = next_voice(&mut vb).await;
    assert_eq!(received.retransmission_count, 0);
    server.abort();
}

#[tokio::test]
async fn coalition_security_blocks_cross_coalition_audio() {
    let (addr, server) = start(|config| config.coalition_audio_security = true).await;
    let (_sa, mut va) = joined(addr, A_ID, "Alpha", "bluepw", 251e6).await;
    let (_sb, mut vb) = joined(addr, B_ID, "Bravo", "redpw", 251e6).await;
    va.press_ptt(1).unwrap();
    va.send_frame(&[5]).await.unwrap();
    expect_silence(&mut vb).await;
    // Same-coalition peer (new session as Blue) does hear it.
    let (_sc, mut vc) = joined(addr, "CCCCCCCCCCCCCCCCCCCCCC", "Carol", "bluepw", 251e6).await;
    va.send_frame(&[6]).await.unwrap();
    let received = next_voice(&mut vc).await;
    assert_eq!(received.audio, vec![6]);
    server.abort();
}

#[tokio::test]
async fn untuned_peer_does_not_hear() {
    let (addr, server) = start(|_| {}).await;
    let (_sa, mut va) = joined(addr, A_ID, "Alpha", "bluepw", 251e6).await;
    let (_sb, mut vb) = joined(addr, B_ID, "Bravo", "redpw", 253e6).await;
    va.press_ptt(1).unwrap();
    va.send_frame(&[4]).await.unwrap();
    expect_silence(&mut vb).await;
    server.abort();
}
