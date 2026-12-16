//! Transmission logging (upstream `TransmissionLoggingQueue`):
//! enable EVENT line, per-transmission completion lines in the
//! daily file, retention pruning, and the disabled path — all
//! loopback with real `srs-client` voice.
use srs_client::{Identity, Options, Radio, Session, disabled_radios};
use srs_protocol::voice::{ClientId, Modulation};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "srs-server-txlog-test-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn start(dir: &Path, enabled: bool) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        blue_password: "bluepw".into(),
        red_password: "redpw".into(),
        transmission_log_enabled: enabled,
        transmission_log_dir: dir.to_path_buf(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    (addr, tokio::spawn(server.run()))
}

async fn tuned_session(addr: SocketAddr, id: &str, name: &str) -> Session {
    let mut session = Session::connect(addr, identity(id, name), options())
        .await
        .unwrap();
    session.authenticate("bluepw").await.unwrap();
    let mut radios = disabled_radios();
    radios[1] = Radio::tuned(251e6, Modulation::AM);
    session.set_radios(radios).await.unwrap();
    session
}

/// A transmits three frames; B receiving proves the server routed
/// them (the log hook fires only when someone received).
async fn transmit(addr: SocketAddr) {
    let a = tuned_session(addr, A_ID, "Alpha").await;
    let b = tuned_session(addr, B_ID, "Bravo").await;
    let mut a_voice = a.open_voice().await.unwrap();
    let mut b_voice = b.open_voice().await.unwrap();
    a_voice.press_ptt(1).unwrap();
    for _ in 0..3 {
        a_voice.send_frame(b"txlog-marker").await.unwrap();
    }
    a_voice.release_ptt();
    timeout(Duration::from_secs(5), async {
        loop {
            if let srs_client::voice::VoiceEvent::Voice(packet) =
                b_voice.next_event().await.unwrap()
                && packet.audio == b"txlog-marker"
            {
                return;
            }
        }
    })
    .await
    .expect("peer did not receive the transmission");
}

fn log_contents(dir: &Path) -> String {
    let mut text = String::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with("-transmissionlog.csv")
                && let Ok(content) = std::fs::read_to_string(entry.path())
            {
                text.push_str(&content);
                text.push('\n');
            }
        }
    }
    text
}

async fn wait_for_log(dir: &Path, needle: &str) -> String {
    timeout(Duration::from_secs(15), async {
        loop {
            let text = log_contents(dir);
            if text.contains(needle) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("log never contained {needle:?}; got: {}", log_contents(dir)))
}

#[tokio::test]
async fn transmission_log_writes_events_and_completed_transmissions() {
    let dir = temp_dir("main");
    // Prune target: an ancient day file must be removed when
    // logging enables (retention default 2 days).
    let ancient = dir.join("2000-01-01-transmissionlog.csv");
    std::fs::write(&ancient, "stale\n").unwrap();

    let (addr, server) = start(&dir, true).await;
    transmit(addr).await;

    let text = wait_for_log(&dir, "TRANSMISSION,").await;
    assert!(
        text.contains("EVENT, TRANSMISSION LOGGING ENABLED"),
        "enable event logged: {text:?}"
    );
    assert!(
        text.contains(&format!("TRANSMISSION, {A_ID}, Alpha, 2, 251.000 AM.")),
        "transmission line fields: {text:?}"
    );
    timeout(Duration::from_secs(5), async {
        while ancient.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("ancient day file was not pruned");

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transmission_log_disabled_writes_nothing() {
    let dir = temp_dir("disabled");
    let (addr, server) = start(&dir, false).await;
    transmit(addr).await;
    // Completion needs 0.4 s quiet + a 500 ms poll; give it room.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().all(|n| !n.ends_with("-transmissionlog.csv")),
        "disabled logging wrote files: {names:?}"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transmission_log_config_keys_are_typed() {
    let config = srs_server::parse_config_str(
        "TRANSMISSION_LOG_ENABLED = true\nTRANSMISSION_LOG_RETENTION = 7\n",
        srs_server::Config::default(),
    )
    .unwrap();
    assert!(config.transmission_log_enabled);
    assert_eq!(config.transmission_log_retention_days, 7);
    assert!(
        !config
            .settings_overrides
            .contains_key("TRANSMISSION_LOG_ENABLED")
    );
    assert!(
        srs_server::parse_config_str(
            "TRANSMISSION_LOG_ENABLED = maybe\n",
            srs_server::Config::default()
        )
        .is_err()
    );
}
