#![forbid(unsafe_code)]
//! SRS-compatible control-plane server binary (phase A: TCP only,
//! no UDP voice relay yet — see the `srs-server` library docs).

use std::net::IpAddr;
use std::str::FromStr;

const USAGE: &str = "\
Usage: srs-server [--bind <ip>] [--port <n>] [--eam] [--no-eam]
                  [--blue-password <pw>] [--red-password <pw>]
                  [--version <srs-version>] [--help]

Defaults match upstream server-setting defaults: bind 0.0.0.0,
port 5002, External AWACS Mode disabled, declared version 2.4.1.0.
Run on loopback for tests; coalition passwords are join secrets,
not transport encryption (SRS traffic is plaintext).";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config = srs_server::Config::default();
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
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
        eprintln!("srs-server listening on {addr} (control plane, phase A)");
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
