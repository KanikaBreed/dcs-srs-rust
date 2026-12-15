//! Bounded loopback load probe for `srs-server` (S01 phase D).
//!
//! Connects N synthetic clients (deterministic identities), each
//! authenticates, tunes radio 1 to 251 MHz AM, registers voice and
//! sends M frames 40 ms apart. Client 0 additionally counts voice
//! packets heard from distinct senders. Prints one summary line;
//! exits non-zero when no relayed voice was observed. Loopback
//! only by default; this probe never opens audio devices.
use srs_client::voice::VoiceEvent;
use srs_client::{Identity, Options, Radio, Session, disabled_radios};
use srs_protocol::voice::{ClientId, Modulation};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::time::sleep;

fn client_id(index: usize) -> ClientId {
    // 22 ASCII digits: valid URL-safe identity shape, unique per index.
    let text = format!("{index:022}");
    ClientId::from_bytes(text.as_bytes()).expect("generated identity is valid")
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut addr: SocketAddr = "127.0.0.1:5002".parse()?;
    let mut clients = 25usize;
    let mut frames = 25usize;
    let mut password = String::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => addr = args.next().ok_or("missing --addr value")?.parse()?,
            "--clients" => clients = args.next().ok_or("missing --clients value")?.parse()?,
            "--frames" => frames = args.next().ok_or("missing --frames value")?.parse()?,
            "--password" => password = args.next().ok_or("missing --password value")?,
            "--help" | "-h" => {
                println!(
                    "Usage: load_probe [--addr <ip:port>] [--clients <n>] [--frames <n>] [--password <pw>]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    if !(1..=200).contains(&clients) || !(1..=250).contains(&frames) {
        return Err("--clients must be 1..=200 and --frames 1..=250".into());
    }

    let started = Instant::now();
    let mut sessions = Vec::new();
    let mut voices = Vec::new();
    for index in 0..clients {
        let mut session = Session::connect(
            addr,
            Identity::new(client_id(index), format!("Load{index}")),
            Options {
                operation_timeout: Duration::from_secs(5),
                ..Options::default()
            },
        )
        .await?;
        if !password.is_empty() {
            session.authenticate(&password).await?;
        }
        let mut radios = disabled_radios();
        radios[1] = Radio::tuned(251e6, Modulation::AM);
        session.set_radios(radios).await?;
        let voice = session.open_voice().await?;
        sessions.push(session);
        voices.push(voice);
    }
    let connected = started.elapsed();
    eprintln!("connected {clients} clients in {connected:?}");

    // Client 0 listens while everyone else transmits.
    let mut listener = voices.remove(0);
    let heard = tokio::spawn(async move {
        let mut senders: HashSet<String> = HashSet::new();
        let mut packets = 0u64;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), listener.next_event()).await {
                Ok(Ok(VoiceEvent::Voice(received))) => {
                    packets += 1;
                    senders.insert(
                        String::from_utf8_lossy(received.original_client_id.as_bytes())
                            .into_owned(),
                    );
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    if senders.len() >= clients.saturating_sub(1) {
                        break;
                    }
                }
            }
        }
        (packets, senders.len())
    });

    let mut sent = 0u64;
    for voice in &mut voices {
        voice.press_ptt(1)?;
    }
    for _ in 0..frames {
        for voice in &mut voices {
            voice.send_frame(&[7u8; 160]).await?;
            sent += 1;
        }
        sleep(Duration::from_millis(40)).await;
    }
    for voice in &mut voices {
        voice.release_ptt();
    }
    let (received, distinct) = heard.await?;
    let elapsed = started.elapsed();
    println!(
        "load_probe clients={clients} frames_per_client={frames} sent={sent} \
         received_by_client0={received} distinct_senders={distinct} elapsed_ms={}",
        elapsed.as_millis()
    );
    if received == 0 && clients > 1 {
        return Err("no relayed voice observed".into());
    }
    Ok(())
}
