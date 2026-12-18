#![forbid(unsafe_code)]
//! SRS-compatible server binary (TCP control plane + UDP voice
//! relay — see the `srs-server` library docs).

use std::net::IpAddr;
use std::str::FromStr;

const USAGE: &str = "\
Usage: srs-server [--config <server.cfg>] [--bind <ip>] [--port <n>] [--eam] [--no-eam]
                  [--blue-password <pw>] [--red-password <pw>]
                  [--version <srs-version>]
                  [--compatibility-mode <stock|mixed|modern-only>]
                  [--modern-client-version <srs-version>]
                  [--test-frequencies <csv-mhz>] [--global-frequencies <csv-mhz>]
                  [--retransmission-node-limit <n>] [--coalition-security]
                  [--strict-encryption] [--spectators-audio-disabled]
                  [--http] [--http-bind <ip|localhost>] [--http-port <n>]
                  [--http-api-key <key>] [--banned-file <path>]
                  [--client-export] [--client-export-file <path>]
                  [--lotatc-export] [--lotatc-ip <ip>] [--lotatc-port <n>]
                  [--transmission-log [--transmission-log-retention <days>]
                   [--transmission-log-dir <path>]] [--help]

Defaults match upstream server-setting defaults: bind 0.0.0.0,
port 5002, External AWACS Mode disabled, declared version 2.4.1.0.
Run on loopback for tests; coalition passwords are join secrets,
not transport encryption (SRS traffic is plaintext). The HTTP
administration API (--http) requires --http-api-key.";

fn parse_mhz_list(value: &str) -> Result<Vec<f64>, Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    for part in value.split(',') {
        let mhz: f64 = part.trim().parse()?;
        out.push(mhz * 1e6);
    }
    Ok(out)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut config = srs_server::Config::default();
    // Config file first (stock server.cfg format); CLI flags then
    // override it, mirroring flag-over-file precedence.
    let mut config_path: Option<std::path::PathBuf> = None;
    if let Some(pos) = argv.iter().position(|arg| arg == "--config") {
        let path = argv.get(pos + 1).ok_or("missing value for --config")?;
        config_path = Some(std::path::PathBuf::from(path));
        let text = std::fs::read_to_string(path)?;
        config = srs_server::parse_config_str(&text, config)
            .map_err(|error| format!("{path}: {error}"))?;
    }
    let mut args = argv.into_iter().peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                args.next();
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" => {
                // Binary version (distinct from --version's declared
                // SRS compatibility version).
                println!("srs-server {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--bind" => {
                let value = args.next().ok_or("missing value for --bind")?;
                config.bind = IpAddr::from_str(&value)?;
            }
            "--port" => {
                let value = args.next().ok_or("missing value for --port")?;
                config.port = value.parse()?;
            }
            "--eam" => config.eam_enabled = true,
            "--no-eam" => config.eam_enabled = false,
            "--blue-password" => {
                config.blue_password = args.next().ok_or("missing value for --blue-password")?;
            }
            "--red-password" => {
                config.red_password = args.next().ok_or("missing value for --red-password")?;
            }
            "--version" => {
                config.version = args.next().ok_or("missing value for --version")?;
            }
            "--compatibility-mode" => {
                let value = args
                    .next()
                    .ok_or("missing value for --compatibility-mode")?;
                config.compatibility_mode = value.parse()?;
            }
            "--modern-client-version" => {
                let value = args
                    .next()
                    .ok_or("missing value for --modern-client-version")?;
                if srs_server::version_parts(&value).is_none() {
                    return Err("--modern-client-version must be a dotted numeric version".into());
                }
                config.modern_client_version = value;
            }
            "--test-frequencies" => {
                let value = args.next().ok_or("missing value for --test-frequencies")?;
                config.test_frequencies_hz = parse_mhz_list(&value)?;
            }
            "--global-frequencies" => {
                let value = args
                    .next()
                    .ok_or("missing value for --global-frequencies")?;
                config.global_frequencies_hz = parse_mhz_list(&value)?;
            }
            "--retransmission-node-limit" => {
                let value = args
                    .next()
                    .ok_or("missing value for --retransmission-node-limit")?;
                config.retransmission_node_limit = value.parse()?;
            }
            "--coalition-security" => config.coalition_audio_security = true,
            "--strict-encryption" => config.strict_radio_encryption = true,
            "--spectators-audio-disabled" => config.spectators_audio_disabled = true,
            "--http" => config.http_enabled = true,
            "--http-bind" => {
                config.http_address = args.next().ok_or("missing value for --http-bind")?;
            }
            "--http-port" => {
                config.http_port = args
                    .next()
                    .ok_or("missing value for --http-port")?
                    .parse()?;
            }
            "--http-api-key" => {
                config.http_api_key = args.next().ok_or("missing value for --http-api-key")?;
            }
            "--banned-file" => {
                config.banned_file =
                    std::path::PathBuf::from(args.next().ok_or("missing value for --banned-file")?);
            }
            "--lotatc-export" => config.lotatc_export_enabled = true,
            "--lotatc-ip" => {
                let value = args.next().ok_or("missing value for --lotatc-ip")?;
                config.lotatc_export_ip = IpAddr::from_str(&value)?;
            }
            "--lotatc-port" => {
                config.lotatc_export_port = args
                    .next()
                    .ok_or("missing value for --lotatc-port")?
                    .parse()?;
            }
            "--transmission-log" => config.transmission_log_enabled = true,
            "--transmission-log-retention" => {
                config.transmission_log_retention_days = args
                    .next()
                    .ok_or("missing value for --transmission-log-retention")?
                    .parse()?;
            }
            "--transmission-log-dir" => {
                config.transmission_log_dir = std::path::PathBuf::from(
                    args.next()
                        .ok_or("missing value for --transmission-log-dir")?,
                );
            }
            "--client-export" => config.client_export_enabled = true,
            "--client-export-file" => {
                config.client_export_path = std::path::PathBuf::from(
                    args.next()
                        .ok_or("missing value for --client-export-file")?,
                );
            }
            other => {
                eprintln!("unknown argument: {other}\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (server, addr) = srs_server::Server::bind(config).await?;
        if let Some(path) = &config_path {
            server.watch_config(path.clone());
        }
        eprintln!("srs-server listening on {addr} (TCP control + UDP voice)");
        if let Some(http_addr) = server.http_addr() {
            eprintln!("srs-server HTTP administration on {http_addr}");
        }
        tokio::select! {
            () = server.run() => {}
            result = tokio::signal::ctrl_c() => {
                let _ = result;
                eprintln!("srs-server shutting down");
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}
