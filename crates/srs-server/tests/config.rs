//! Stock `server.cfg` parsing: typed fields, dict passthrough,
//! secret-key handling, and error reporting.
use srs_client::{Coalition, Identity, Options, Session};
use srs_protocol::voice::ClientId;
use std::time::Duration;

const STOCK_CFG: &str = "\
[General Settings]
EXTERNAL_AWACS_MODE = true
COALITION_AUDIO_SECURITY = true
ALLOW_RADIO_ENCRYPTION = true
CLIENT_EXPORT_ENABLED = false
; a comment
[Server Settings]
SERVER_PORT = 0
SERVER_IP = 127.0.0.1
UPNP_ENABLED = false
TEST_FREQUENCIES = 247.2,120.3
[External AWACS Mode Settings]
EXTERNAL_AWACS_MODE_BLUE_PASSWORD = fixture-blue
EXTERNAL_AWACS_MODE_RED_PASSWORD = fixture-red
SHOW_TRANSMITTER_NAME = true
RETRANSMISSION_NODE_LIMIT = 2
";

#[test]
fn parses_typed_keys_and_keeps_extras() {
    let config = srs_server::parse_config_str(STOCK_CFG, srs_server::Config::default()).unwrap();
    assert_eq!(config.port, 0);
    assert_eq!(config.bind.to_string(), "127.0.0.1");
    assert!(config.eam_enabled);
    assert!(config.coalition_audio_security);
    assert_eq!(config.blue_password, "fixture-blue");
    assert_eq!(config.red_password, "fixture-red");
    assert_eq!(config.retransmission_node_limit, 2);
    assert_eq!(config.test_frequencies_hz, vec![247.2e6, 120.3e6]);
    assert_eq!(config.global_frequencies_hz, vec![248.22e6]);
    assert_eq!(
        config
            .settings_overrides
            .get("SHOW_TRANSMITTER_NAME")
            .map(String::as_str),
        Some("true")
    );
    assert_eq!(
        config
            .settings_overrides
            .get("UPNP_ENABLED")
            .map(String::as_str),
        Some("false")
    );
}

#[test]
fn rejects_malformed_lines_and_bad_typed_values() {
    let base = || srs_server::Config::default();
    let err = srs_server::parse_config_str("NOT A KEY VALUE LINE\n", base()).unwrap_err();
    assert!(err.contains("line 1"), "{err}");
    let err = srs_server::parse_config_str("EXTERNAL_AWACS_MODE = maybe\n", base()).unwrap_err();
    assert!(err.contains("EXTERNAL_AWACS_MODE"), "{err}");
    let err = srs_server::parse_config_str("SERVER_PORT = nope\n", base()).unwrap_err();
    assert!(err.contains("SERVER_PORT"), "{err}");
    let err = srs_server::parse_config_str("TEST_FREQUENCIES = 1,x\n", base()).unwrap_err();
    assert!(err.contains("TEST_FREQUENCIES"), "{err}");
}

#[test]
fn parser_never_panics_on_arbitrary_input() {
    // Deterministic byte-soup sweep (LCG): the parser must return
    // Ok/Err for every input — never panic — including mutations
    // seeded from valid stock-format lines.
    let seeds = [
        "SERVER_PORT = 5002\n",
        "EXTERNAL_AWACS_MODE = true\n",
        "TEST_FREQUENCIES = 247.2,120.3\n",
        "RETRANSMISSION_NODE_LIMIT = 3\n",
        "SERVER_IP = 127.0.0.1\n",
        "COALITION_AUDIO_SECURITY = false\n",
    ];
    let mut state: u64 = 0x853c_49e6_748f_ea9b;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };
    for _ in 0..2000 {
        let mut text = String::new();
        for _ in 0..(next() % 6 + 1) {
            let seed = seeds[next() % seeds.len()];
            let mut bytes: Vec<u8> = seed.bytes().collect();
            for _ in 0..(next() % 5) {
                if bytes.is_empty() {
                    break;
                }
                let at = next() % bytes.len();
                bytes[at] = (next() % 128) as u8;
            }
            text.push_str(&String::from_utf8_lossy(&bytes));
        }
        let _ = srs_server::parse_config_str(&text, srs_server::Config::default());
    }
}

#[tokio::test]
async fn config_reload_rotates_password_and_rebroadcasts_settings() {
    let dir = std::env::temp_dir().join(format!("srs-server-reload-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("server.cfg");
    let initial = "[Server Settings]\nSERVER_PORT = 0\nSERVER_IP = 127.0.0.1\n\
                   EXTERNAL_AWACS_MODE = true\nEXTERNAL_AWACS_MODE_BLUE_PASSWORD = oldpw\n\
                   SHOW_TRANSMITTER_NAME = false\n";
    std::fs::write(&path, initial).unwrap();
    let config = srs_server::parse_config_str(
        &std::fs::read_to_string(&path).unwrap(),
        srs_server::Config::default(),
    )
    .unwrap();
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    server.watch_config(path.clone());
    let handle = tokio::spawn(server.run());
    let mut session = Session::connect(
        addr,
        Identity::new(
            ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
            "Alpha",
        ),
        Options {
            operation_timeout: Duration::from_secs(2),
            ..Options::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        session
            .settings()
            .get("SHOW_TRANSMITTER_NAME")
            .map(String::as_str),
        Some("false")
    );
    std::fs::write(
        &path,
        initial.replace("oldpw", "newpw").replace(
            "SHOW_TRANSMITTER_NAME = false",
            "SHOW_TRANSMITTER_NAME = true",
        ),
    )
    .unwrap();
    // The watcher polls every 2 s; wait for the rebroadcast inside
    // one long timeout (cancelling next_event() would close the
    // session, per the client contract).
    let updated = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            session.next_event().await?;
            if session
                .settings()
                .get("SHOW_TRANSMITTER_NAME")
                .map(String::as_str)
                == Some("true")
            {
                return Ok::<(), srs_client::Error>(());
            }
        }
    })
    .await;
    assert!(
        updated.is_ok_and(|r| r.is_ok()),
        "reload rebroadcast never arrived"
    );
    // New password works (retry across the reload boundary).
    let mut authed = false;
    for _ in 0..20 {
        if session.authenticate("newpw").await.is_ok() {
            authed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(authed, "rotated password accepted after reload");
    assert_eq!(
        session.state(),
        srs_client::State::Authenticated(Coalition::Blue)
    );
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn config_driven_server_authenticates_and_publishes_overrides() {
    let config = srs_server::parse_config_str(STOCK_CFG, srs_server::Config::default()).unwrap();
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());
    let mut session = Session::connect(
        addr,
        Identity::new(
            ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
            "Alpha",
        ),
        Options {
            operation_timeout: Duration::from_secs(2),
            ..Options::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        session
            .settings()
            .get("SHOW_TRANSMITTER_NAME")
            .map(String::as_str),
        Some("true"),
        "config override reaches clients"
    );
    assert_eq!(
        session
            .settings()
            .get("EXTERNAL_AWACS_MODE_BLUE_PASSWORD")
            .map(String::as_str),
        Some(""),
        "passwords are never broadcast (empty placeholder only)"
    );
    assert_eq!(
        session.authenticate("fixture-blue").await.unwrap(),
        Coalition::Blue
    );
    handle.abort();
}
