#![forbid(unsafe_code)]
//! Loopback UDP listener for DCS World Lua Export radio state
//! (phase 1: cockpit→this-client radio/selection sync only; see
//! docs/DCS_INTEGRATION.md). Binds loopback only, drops non-loopback
//! sources, oversized/malformed datagrams and stale duplicates, and
//! forwards changes as ordinary session edits through the same
//! validated path as GUI edits. Edit ids live above 2^63 so they can
//! never collide with GUI edit ids (which count up from 0).

use crate::session::Edit;
use srs_client::{Radio, commands::RadioEdit};
use srs_dcs::CockpitState;
use std::time::{Duration, Instant};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
};

/// Listener cadence knobs, parameterized for tests.
#[derive(Clone, Copy)]
pub struct Timing {
    /// Wakeup period when idle (freshness checks, coalesced sends).
    pub tick: Duration,
    /// Minimum spacing between applied cockpit edits (coalescing).
    pub min_interval: Duration,
    /// Silence after which the link is reported down.
    pub fresh_after: Duration,
}
impl Timing {
    pub const PRODUCTION: Self = Self {
        tick: Duration::from_millis(250),
        min_interval: Duration::from_millis(250),
        fresh_after: Duration::from_secs(3),
    };
}

const FIRST_DCS_EDIT_ID: u64 = 1 << 63;
const MAX_DATAGRAM_BYTES: usize = srs_dcs::MAX_DATAGRAM_BYTES + 1024;

fn quantized(radio: &Radio) -> (i64, i64, u8, Option<u8>, bool, u32, String, String) {
    (
        radio.frequency_hz.round() as i64,
        radio.guard_hz.round() as i64,
        radio.modulation.0,
        radio.encryption_key,
        radio.retransmit,
        radio.intercom_unit_id,
        radio.name.clone(),
        radio.model.clone(),
    )
}
fn same_radios(a: &[Radio; srs_client::RADIO_COUNT], b: &[Radio; srs_client::RADIO_COUNT]) -> bool {
    a.iter()
        .zip(b.iter())
        .all(|(x, y)| quantized(x) == quantized(y))
}

/// Run the listener until `stop` fires or the edit channel closes.
/// `edits` is the session edit channel (non-blocking sends; a full
/// channel coalesces into the next tick rather than stalling intake).
pub async fn listener(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    edits: mpsc::Sender<Edit>,
    linked: watch::Sender<bool>,
    selected: watch::Sender<Option<usize>>,
    timing: Timing,
) {
    let mut buffer = vec![0u8; MAX_DATAGRAM_BYTES];
    let mut last_sent: Option<[Radio; srs_client::RADIO_COUNT]> = None;
    let mut pending: Option<CockpitState> = None;
    let mut last_edit_at: Option<Instant> = None;
    let mut last_valid: Option<Instant> = None;
    let mut next_id = FIRST_DCS_EDIT_ID;
    loop {
        let recv = socket.recv_from(&mut buffer);
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            result = tokio::time::timeout(timing.tick, recv) => {
                match result {
                    Ok(Ok((count, peer))) => {
                        if peer.ip().is_loopback()
                            && let Some(state) =
                                srs_dcs::parse_player_radio_info(&buffer[..count])
                        {
                                last_valid = Some(Instant::now());
                                if !*linked.borrow() {
                                    linked.send_replace(true);
                                }
                                if state.selected.is_some() {
                                    selected.send_replace(state.selected);
                                }
                                let unchanged = last_sent
                                    .as_ref()
                                    .is_none_or(|sent| same_radios(sent, &state.radios));
                                if last_sent.is_none() || !unchanged {
                                    pending = Some(state);
                                }
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(_) => {
                        if *linked.borrow()
                            && last_valid.is_some_and(|at| at.elapsed() > timing.fresh_after)
                        {
                            linked.send_replace(false);
                        }
                    }
                }
            }
        }
        // Coalesced send: at most one edit per min_interval, and only
        // when the channel accepts it without blocking intake.
        let due = last_edit_at.is_none_or(|at| at.elapsed() >= timing.min_interval);
        if due && pending.is_some() {
            let state = pending.take().expect("checked above");
            let edit = Edit {
                id: next_id,
                at: Instant::now(),
                change: RadioEdit::Replace(Box::new(state.radios.clone())),
                monitor: None,
            };
            match edits.try_send(edit) {
                Ok(()) => {
                    next_id = next_id.wrapping_add(1);
                    last_sent = Some(state.radios);
                    last_edit_at = Some(Instant::now());
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    pending = Some(state);
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use srs_protocol::voice::Modulation;
    use tokio::time::timeout;

    fn payload(freq: f64) -> String {
        serde_json::json!({
            "radios": [
                {"freq": 1, "modulation": 2},
                {"freq": freq, "modulation": 0, "secFreq": 243000000, "enc": true, "encKey": 7}
            ],
            "selected": 1
        })
        .to_string()
    }

    #[tokio::test]
    async fn applies_changes_dedupes_and_expires_link() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (edits_tx, mut edits_rx) = mpsc::channel(1);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (linked_tx, mut linked_rx) = watch::channel(false);
        let (selected_tx, mut selected_rx) = watch::channel(None);
        let task = tokio::spawn(listener(
            socket,
            stop_rx,
            edits_tx,
            linked_tx,
            selected_tx,
            Timing {
                tick: Duration::from_millis(20),
                min_interval: Duration::from_millis(50),
                fresh_after: Duration::from_millis(300),
            },
        ));
        // Malformed datagrams are ignored without linking.
        sender.send_to(b"not json", address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!*linked_rx.borrow());
        assert!(edits_rx.try_recv().is_err());
        // Valid datagram applies radios and selection.
        sender
            .send_to(payload(251_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(edit.id >= FIRST_DCS_EDIT_ID);
        let RadioEdit::Replace(radios) = edit.change else {
            panic!("expected Replace edit");
        };
        assert_eq!(radios[1].frequency_hz, 251_000_000.0);
        assert_eq!(radios[1].modulation, Modulation::AM);
        assert_eq!(radios[1].encryption_key, Some(7));
        assert!(
            timeout(Duration::from_secs(1), async {
                loop {
                    if *linked_rx.borrow() && *selected_rx.borrow() == Some(1) {
                        break;
                    }
                    linked_rx.changed().await.unwrap();
                    selected_rx.changed().await.unwrap();
                }
            })
            .await
            .is_ok()
        );
        // Identical resend is deduped.
        sender
            .send_to(payload(251_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            edits_rx.try_recv().is_err(),
            "duplicate state re-sent as edit"
        );
        // A changed frequency applies again.
        sender
            .send_to(payload(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let edit = timeout(Duration::from_secs(2), edits_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let RadioEdit::Replace(radios) = edit.change else {
            panic!("expected Replace edit");
        };
        assert_eq!(radios[1].frequency_hz, 252_000_000.0);
        // Silence past freshness unlinks (state stays applied).
        let unlinked = timeout(Duration::from_secs(2), async {
            loop {
                if !*linked_rx.borrow() {
                    break;
                }
                linked_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(unlinked.is_ok(), "link should expire after silence");
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
    }
}
