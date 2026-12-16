//! HTTP administration (upstream `HttpServer`): `X-API-KEY` auth,
//! `GET /clients` export, POST kick/ban by guid/name, and
//! `banned.txt` persistence/enforcement — loopback raw-HTTP drives
//! against the real server with a real `srs-client` peer.
use srs_client::{Identity, Options, Session};
use srs_protocol::voice::ClientId;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const A_ID: &str = "AAAAAAAAAAAAAAAAAAAAAA";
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

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "srs-server-admin-test-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn start_http(
    dir: &std::path::Path,
) -> (SocketAddr, SocketAddr, tokio::task::JoinHandle<()>) {
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        blue_password: "bluepw".into(),
        red_password: "redpw".into(),
        http_enabled: true,
        http_address: "127.0.0.1".into(),
        http_port: 0,
        http_api_key: API_KEY.into(),
        banned_file: dir.join("banned.txt"),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let http_addr = server.http_addr().expect("HTTP listener bound");
    (addr, http_addr, tokio::spawn(server.run()))
}

/// Raw loopback HTTP/1.1 exchange; returns (status, body).
async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(key) = key {
        request.push_str(&format!("X-API-KEY: {key}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("HTTP response timed out")
        .unwrap();
    let text = String::from_utf8_lossy(&response).into_owned();
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|part| part.parse().ok())
        .unwrap_or_else(|| panic!("no status in response: {text:?}"));
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .map_or_else(Vec::new, |body| body.as_bytes().to_vec());
    (status, body)
}

async fn clients_count(http_addr: SocketAddr) -> usize {
    let (status, body) = http_request(http_addr, "GET", "/clients", Some(API_KEY)).await;
    assert_eq!(status, 200);
    let export: serde_json::Value = serde_json::from_slice(&body).unwrap();
    export["Clients"].as_array().unwrap().len()
}

async fn wait_clients_empty(http_addr: SocketAddr) {
    timeout(Duration::from_secs(5), async {
        while clients_count(http_addr).await > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("kicked/banned client never left the roster");
}

#[tokio::test]
async fn http_admin_auth_roster_kick_and_ban() {
    let dir = temp_dir("main");
    let (addr, http_addr, server) = start_http(&dir).await;

    let mut a = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    a.authenticate("bluepw").await.unwrap();

    // Auth gate: missing and wrong keys are 401 before routing.
    assert_eq!(
        http_request(http_addr, "GET", "/clients", None).await.0,
        401
    );
    assert_eq!(
        http_request(http_addr, "GET", "/clients", Some("wrong"))
            .await
            .0,
        401
    );

    // Roster export: upstream ClientListExport shape.
    let (status, body) = http_request(http_addr, "GET", "/clients", Some(API_KEY)).await;
    assert_eq!(status, 200);
    let export: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(export["ServerVersion"], "2.4.1.0");
    let clients = export["Clients"].as_array().unwrap();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0]["ClientGuid"], A_ID);
    assert_eq!(clients[0]["Name"], "Alpha");

    // Routing/status discipline.
    assert_eq!(
        http_request(http_addr, "POST", "/clients", Some(API_KEY))
            .await
            .0,
        404,
        "POST on the GET route is 404 like upstream"
    );
    assert_eq!(
        http_request(
            http_addr,
            "POST",
            "/client/kick/guid/BBBBBBBBBBBBBBBBBBBBBB",
            Some(API_KEY),
        )
        .await
        .0,
        404,
        "kicking an unknown guid is 404"
    );
    assert_eq!(clients_count(http_addr).await, 1, "404s changed nothing");

    // Kick by guid: 200, the session is disconnected (roster empties
    // through the normal cleanup broadcast path).
    let (status, _) = http_request(
        http_addr,
        "POST",
        &format!("/client/kick/guid{A_ID}"),
        Some(API_KEY),
    )
    .await;
    assert_eq!(status, 200);
    wait_clients_empty(http_addr).await;
    drop(a);

    // Reconnect, then ban by (case-insensitive) name. Like upstream,
    // the name is appended directly to the route prefix (no slash
    // separator); a slash would become part of the compared name.
    let mut a = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    a.authenticate("bluepw").await.unwrap();
    let (status, _) = http_request(http_addr, "POST", "/client/ban/namealpha", Some(API_KEY)).await;
    assert_eq!(status, 200);
    wait_clients_empty(http_addr).await;
    drop(a);

    // The ban persisted to banned.txt and now refuses new sessions
    // from the same IP at connect.
    let banned = std::fs::read_to_string(dir.join("banned.txt")).unwrap();
    assert!(banned.contains("127.0.0.1"), "banned.txt: {banned:?}");
    assert!(
        Session::connect(addr, identity(A_ID, "Alpha"), options())
            .await
            .is_err(),
        "banned IP still connected"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn http_disabled_by_default_and_key_required() {
    // Default config: no HTTP listener.
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        ..srs_server::Config::default()
    };
    let (server, _addr) = srs_server::Server::bind(config).await.unwrap();
    assert!(server.http_addr().is_none());

    // Enabled without a key: bind refuses (upstream auto-generates
    // and logs a key; we fail closed instead of inventing one).
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        http_enabled: true,
        http_port: 0,
        ..srs_server::Config::default()
    };
    assert!(srs_server::Server::bind(config).await.is_err());

    // Enabled with a key but an unresolvable address: bind refuses.
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        http_enabled: true,
        http_address: "example.invalid".into(),
        http_port: 0,
        http_api_key: API_KEY.into(),
        ..srs_server::Config::default()
    };
    assert!(srs_server::Server::bind(config).await.is_err());
}

#[tokio::test]
async fn client_export_file_writes_roster_periodically() {
    let dir = temp_dir("export");
    let path = dir.join("nested").join("clients-list.json");
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        eam_enabled: true,
        blue_password: "bluepw".into(),
        red_password: "redpw".into(),
        client_export_enabled: true,
        client_export_path: path.clone(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());

    let mut a = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    a.authenticate("bluepw").await.unwrap();

    // Poll (the writer runs immediately, then every 5 s); parent
    // directories are created by the writer itself.
    let text = timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&path)
                && text.contains(A_ID)
            {
                break text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("client export file never contained the connected client");
    let export: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(export["ServerVersion"], "2.4.1.0");
    assert_eq!(export["Clients"][0]["Name"], "Alpha");
    assert!(text.ends_with('\n'), "export ends with a newline");
    drop(a);
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_export_disabled_writes_nothing() {
    let dir = temp_dir("export-off");
    let path = dir.join("clients-list.json");
    let config = srs_server::Config {
        bind: std::net::IpAddr::from([127, 0, 0, 1]),
        port: 0,
        client_export_enabled: false,
        client_export_path: path.clone(),
        ..srs_server::Config::default()
    };
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());
    let _session = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !path.exists(),
        "disabled client export must not write the file"
    );

    // Typed config keys land on the fields (and leave the
    // passthrough overrides).
    let parsed = srs_server::parse_config_str(
        "CLIENT_EXPORT_ENABLED = true\nCLIENT_EXPORT_FILE_PATH = out/list.json\n",
        srs_server::Config::default(),
    )
    .unwrap();
    assert!(parsed.client_export_enabled);
    assert_eq!(parsed.client_export_path, PathBuf::from("out/list.json"));
    assert!(
        !parsed
            .settings_overrides
            .contains_key("CLIENT_EXPORT_ENABLED")
    );
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn preseeded_banned_file_refuses_connect() {
    let dir = temp_dir("preseeded");
    std::fs::write(dir.join("banned.txt"), "127.0.0.1\nnot-an-ip\n").unwrap();
    let (addr, _http_addr, server) = start_http(&dir).await;
    assert!(
        Session::connect(addr, identity(A_ID, "Alpha"), options())
            .await
            .is_err(),
        "pre-banned IP connected"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn config_http_keys_are_typed_and_key_stays_secret() {
    let text = "\
[Server Settings]
HTTP_SERVER_ENABLED = true
HTTP_SERVER_PORT = 18080
HTTP_SERVER_ADDRESS = 127.0.0.1
HTTP_SERVER_API_KEY = fixture-admin-key
";
    let config = srs_server::parse_config_str(text, srs_server::Config::default()).unwrap();
    assert!(config.http_enabled);
    assert_eq!(config.http_port, 18080);
    assert_eq!(config.http_address, "127.0.0.1");
    assert_eq!(config.http_api_key, "fixture-admin-key");
    assert!(
        !config
            .settings_overrides
            .contains_key("HTTP_SERVER_API_KEY"),
        "typed secret must not leak into the passthrough dict"
    );

    // And the settings dict a client receives reports the HTTP
    // posture but never the key.
    let dir = temp_dir("dict");
    let mut config = config;
    config.bind = std::net::IpAddr::from([127, 0, 0, 1]);
    config.port = 0;
    config.http_port = 0;
    config.banned_file = dir.join("banned.txt");
    let (server, addr) = srs_server::Server::bind(config).await.unwrap();
    let handle = tokio::spawn(server.run());
    let session = Session::connect(addr, identity(A_ID, "Alpha"), options())
        .await
        .unwrap();
    let settings = session.settings();
    assert_eq!(
        settings.get("HTTP_SERVER_ENABLED").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        settings.get("HTTP_SERVER_PORT").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        settings.get("HTTP_SERVER_ADDRESS").map(String::as_str),
        Some("127.0.0.1")
    );
    assert!(
        !settings.contains_key("HTTP_SERVER_API_KEY"),
        "API key leaked into the client settings dict"
    );
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
