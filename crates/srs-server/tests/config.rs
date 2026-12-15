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
