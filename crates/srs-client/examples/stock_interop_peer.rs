//! Rust peer for the stock-client interop probe (`scripts/test_stock_client.py`).
//! Connects a real `srs-client` Session/VoiceConnection to the Rust SRS server
//! on loopback, verifies the upstream stock-wire client's SYNC/EAM/radio
//! state arrives intact, receives its marker voice packets, and replies with
//! marker packets of its own. Invoked only by that script; no devices opened.
use srs_client::{Identity, Options, Radio, Session, disabled_radios, voice::VoiceEvent};
use srs_protocol::voice::{ClientId, Modulation};
use std::{error::Error, net::SocketAddr, time::Duration};
use tokio::time::timeout;

const PEER_ID: &str = "RUSTINTEROPPEER0000001";
const FREQ_HZ: f64 = 251_000_000.0;

fn check(ok: bool, label: &str) -> Result<(), Box<dyn Error>> {
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::other(label).into())
    }
}

async fn observed_stock_radio(session: &mut Session, stock_id: &str) -> Result<(), Box<dyn Error>> {
    timeout(Duration::from_secs(15), async {
        loop {
            if let Some(peer) = session.clients().get(stock_id) {
                let radio = &peer["RadioInfo"]["radios"][1];
                if radio["freq"] == FREQ_HZ
                    && radio["modulation"] == Modulation::AM.0
                    && peer["Coalition"] == 2
                {
                    return Ok::<_, srs_client::Error>(());
                }
            }
            session.next_event().await?;
        }
    })
    .await??;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let address: SocketAddr = args
        .next()
        .ok_or("usage: stock_interop_peer loopback-address:port <stock-guid22> <blue-password>")?
        .parse()?;
    check(address.ip().is_loopback(), "peer requires loopback")?;
    let stock_id: String = args.next().ok_or("missing stock guid")?;
    let password: String = args.next().ok_or("missing blue password")?;
    let expected_stock = ClientId::from_bytes(stock_id.as_bytes())?;

    let identity = Identity::new(
        ClientId::from_bytes(PEER_ID.as_bytes())?,
        "Rust interop peer",
    );
    let mut session = Session::connect(
        address,
        identity,
        Options {
            operation_timeout: Duration::from_secs(5),
            ..Options::default()
        },
    )
    .await?;
    let coalition = session.authenticate(&password).await?;
    let mut radios = disabled_radios();
    radios[1] = Radio::tuned(FREQ_HZ, Modulation::AM);
    session.set_radios(radios).await?;
    println!("{{\"step\":\"peer-authenticated\",\"coalition\":{coalition:?}}}");

    observed_stock_radio(&mut session, &stock_id).await?;
    println!(
        "{{\"step\":\"stock-radio-observed\",\"freq\":{FREQ_HZ},\"modulation\":\"AM\",\"coalition\":2}}"
    );

    let mut voice = session.open_voice().await?;
    let mut received = 0usize;
    let mut sent = false;
    timeout(Duration::from_secs(20), async {
        while received < 3 {
            let event = voice.next_event().await?;
            if let VoiceEvent::Voice(packet) = event {
                if packet.original_client_id != expected_stock {
                    continue;
                }
                check(
                    packet.audio.starts_with(b"STOCKVOICE"),
                    "stock voice marker bytes mismatch",
                )?;
                check(
                    packet.frequencies.len() == 1
                        && packet.frequencies[0].hz == FREQ_HZ
                        && packet.frequencies[0].modulation == Modulation::AM
                        && packet.frequencies[0].encryption == 0,
                    "stock voice segment mismatch",
                )?;
                received += 1;
                println!("{{\"step\":\"stock-voice-received\",\"count\":{received}}}");
                if !sent {
                    // Reply only after the stock client's voice endpoint is
                    // proven by a packet the server relayed to us.
                    voice.press_ptt(1)?;
                    for i in 0..3 {
                        voice.send_frame(format!("RUSTVOICE{i}").as_bytes()).await?;
                    }
                    voice.release_ptt();
                    sent = true;
                    println!("{{\"step\":\"voice-sent\",\"packets\":3}}");
                }
            }
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;

    println!(
        "PASS: Rust peer observed stock SYNC/EAM/radio state and exchanged 3+3 marker voice packets"
    );
    Ok(())
}
