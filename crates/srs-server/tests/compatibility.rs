//! Server-side compatibility policy: stock, mixed, and modern-only.
use srs_client::{Error, Identity, Options, Session};
use srs_protocol::voice::ClientId;
use srs_server::CompatibilityMode;
use std::time::Duration;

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

#[tokio::test]
async fn stock_and_mixed_accept_legacy_and_current_clients() {
    for mode in [CompatibilityMode::Stock, CompatibilityMode::Mixed] {
        let (addr, server) = start(mode).await;
        for (id, version) in [(LEGACY_ID, "2.3.8.0"), (CURRENT_ID, "2.4.1.0")] {
            let session = Session::connect(addr, identity(id), options(version))
                .await
                .unwrap_or_else(|error| panic!("{mode:?} rejected {version}: {error:?}"));
            assert_eq!(session.server_version(), Some("2.4.1.0"));
            drop(session);
        }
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
