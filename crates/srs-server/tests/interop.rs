//! Phase-A control-plane interop: the real `srs-client` Session
//! against the real server binary logic on loopback.
use srs_client::{Coalition, Error, Identity, Options, Radio, Session, State, disabled_radios};
use srs_protocol::voice::{ClientId, Modulation};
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

async fn start() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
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

fn radio_freq(client: &serde_json::Map<String, serde_json::Value>, slot: usize) -> Option<f64> {
    client
        .get("RadioInfo")?
        .get("radios")?
        .get(slot)?
        .get("freq")?
        .as_f64()
}

async fn wait_event<F: FnMut(&Session) -> bool>(
    session: &mut Session,
    mut done: F,
) -> Result<(), Error> {
    timeout(Duration::from_secs(5), async {
        loop {
            if done(session) {
                return Ok(());
            }
            match session.next_event().await {
                Ok(_) => {}
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| Error::Timeout)?
}

#[tokio::test]
async fn eam_auth_roster_and_radio_exchange_between_two_clients() {
    let (addr, server) = start().await;
    let mut a = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    assert_eq!(a.server_version(), Some("2.4.1.0"));
    // Wrong password: rejected, spectator session survives for retry.
    assert_eq!(
        a.authenticate("wrongpw").await,
        Err(Error::AuthenticationRejected)
    );
    assert_eq!(a.state(), State::Connected);
    assert_eq!(a.authenticate("bluepw").await.unwrap(), Coalition::Blue);
    assert_eq!(a.state(), State::Authenticated(Coalition::Blue));

    let mut radios = disabled_radios();
    radios[1] = Radio {
        encryption_key: Some(7),
        guard_hz: 243e6,
        ..Radio::tuned(251e6, Modulation::AM)
    };
    a.set_radios(radios).await.unwrap();

    // B syncs after A's update: A's stored state rides the SYNC reply.
    let mut b = Session::connect(addr, identity(B_ID, "Bravo"), options())
        .await
        .unwrap();
    assert_eq!(b.authenticate("redpw").await.unwrap(), Coalition::Red);
    let peer = b.clients().get(A_ID).expect("A in B's sync roster");
    assert_eq!(radio_freq(peer, 1), Some(251e6));
    assert_eq!(
        peer.get("Name").and_then(serde_json::Value::as_str),
        Some("Alpha")
    );
    assert_eq!(
        peer.get("Coalition").and_then(serde_json::Value::as_u64),
        Some(2),
        "A joined as Blue"
    );

    // Live update: B observes A's retune.
    let mut radios = disabled_radios();
    radios[1] = Radio::tuned(253e6, Modulation::FM);
    a.set_radios(radios).await.unwrap();
    wait_event(&mut b, |session| {
        session
            .clients()
            .get(A_ID)
            .is_some_and(|peer| radio_freq(peer, 1) == Some(253e6))
    })
    .await
    .unwrap();

    // EAM leave: A drops to spectator with reset radios for B.
    a.leave_eam().await.unwrap();
    assert_eq!(a.state(), State::Connected);
    wait_event(&mut b, |session| {
        session.clients().get(A_ID).is_some_and(|peer| {
            peer.get("Coalition").and_then(serde_json::Value::as_u64) == Some(0)
                && radio_freq(peer, 1) == Some(1.0)
        })
    })
    .await
    .unwrap();

    // Disconnect broadcast removes A from B's roster.
    drop(a);
    wait_event(&mut b, |session| !session.clients().contains_key(A_ID))
        .await
        .unwrap();
    assert!(!matches!(b.state(), State::Disconnected));
    server.abort();
}

#[tokio::test]
async fn old_protocol_version_is_rejected_with_mismatch() {
    let (addr, server) = start().await;
    let result = Session::connect(
        addr,
        identity(A_ID, "Alpha"),
        Options {
            compatibility_version: "1.0.0.0".into(),
            ..options()
        },
    )
    .await;
    match result {
        Err(error) => assert!(
            matches!(error, Error::IncompatibleVersion),
            "expected IncompatibleVersion, got {error:?}"
        ),
        Ok(_) => panic!("old-version client connected"),
    }
    server.abort();
}

#[tokio::test]
async fn disabled_eam_rejects_all_coalitions() {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: false,
        blue_password: "bluepw".into(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());
    let mut client = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    // Client refuses to send credentials at all when EAM is disabled
    // in the settings dict (stock client behaviour, also ours).
    assert_eq!(client.authenticate("bluepw").await, Err(Error::EamDisabled));
    assert_eq!(client.state(), State::Connected);
    handle.abort();
}
