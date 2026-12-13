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
/// Output channels of the listener (session edits plus the cockpit
/// state watches consumed by the session drive loop).
pub struct ListenerSinks {
    pub edits: mpsc::Sender<Edit>,
    pub linked: watch::Sender<bool>,
    pub selected: watch::Sender<Option<usize>>,
    pub unit_id: watch::Sender<Option<u32>>,
    pub ptt: watch::Sender<bool>,
}

pub async fn listener(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    sinks: ListenerSinks,
    timing: Timing,
) {
    let ListenerSinks {
        edits,
        linked,
        selected,
        unit_id,
        ptt,
    } = sinks;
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
                                if state.unit_id.is_some() {
                                    unit_id.send_replace(state.unit_id);
                                }
                                if *ptt.borrow() != state.ptt {
                                    ptt.send_replace(state.ptt);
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
                            // A silent cockpit cannot hold PTT open.
                            if *ptt.borrow() {
                                ptt.send_replace(false);
                            }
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

/// Build one outbound combined-state payload from the live session
/// views. `selected` is the UI/Lua-selected slot; `unit_id` is the
/// last Lua-reported cockpit unit id (0 before any datagram).
pub(crate) fn build_payload(
    status: &srs_toc::Status,
    radios: &[Radio; srs_client::RADIO_COUNT],
    details: &srs_toc::observation::SessionDetails,
    selected: Option<usize>,
    unit_id: Option<u32>,
    now_ms: u64,
) -> String {
    let sending = status.transmitting_radio.map(usize::from).map(|slot| {
        let encrypted = radios
            .get(slot)
            .is_some_and(|radio| radio.encryption_key.is_some());
        (slot, encrypted)
    });
    let receiving: [srs_dcs::ReceivingMark; srs_client::RADIO_COUNT] =
        std::array::from_fn(|slot| srs_dcs::ReceivingMark {
            at_ms: status.receiving[slot].at_ms,
            secondary: status.receiving[slot].secondary,
        });
    srs_dcs::serialize_combined(&srs_dcs::CombinedInput {
        radios,
        selected,
        unit_id: unit_id.unwrap_or(0),
        sending,
        receiving: &receiving,
        tuned_counts: details.tuned_counts,
        client_count: details.total_clients.min(i32::MAX as usize) as i32,
        now_ms,
    })
}

/// Send combined state to DCS (7080) and flight panels (7082) on
/// change, with a 60 s forced resend mirroring upstream's ping
/// cadence. Runs only while a session is connected; the caller aborts
/// it when the session attempt ends.
pub async fn sender(
    socket: UdpSocket,
    mut stop: watch::Receiver<bool>,
    status: watch::Receiver<srs_toc::Status>,
    radios: watch::Receiver<[Radio; srs_client::RADIO_COUNT]>,
    details: watch::Receiver<srs_toc::observation::SessionDetails>,
    inputs: watch::Receiver<crate::input::Intent>,
    unit_id: watch::Receiver<Option<u32>>,
) {
    let mut last_payload: Option<String> = None;
    let mut last_sent_at: Option<Instant> = None;
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = ticker.tick() => {}
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let payload = build_payload(
            &status.borrow(),
            &radios.borrow(),
            &details.borrow(),
            Some(inputs.borrow().selected),
            *unit_id.borrow(),
            now_ms,
        );
        let forced = last_sent_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(60));
        if last_payload.as_ref() != Some(&payload) || forced {
            for port in [srs_dcs::DCS_OUTGOING_PORT, srs_dcs::DCS_OUTGOING_OTHER_PORT] {
                let _ = socket
                    .send_to(payload.as_bytes(), ("127.0.0.1", port))
                    .await;
            }
            last_payload = Some(payload);
            last_sent_at = Some(Instant::now());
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
    fn payload_ptt(freq: f64) -> String {
        serde_json::json!({
            "radios": [
                {"freq": 1, "modulation": 2},
                {"freq": freq, "modulation": 0, "secFreq": 243000000, "enc": true, "encKey": 7}
            ],
            "selected": 1,
            "ptt": true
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
        let (unit_tx, _unit_rx) = watch::channel(None);
        let (ptt_tx, mut ptt_rx) = watch::channel(false);
        let task = tokio::spawn(listener(
            socket,
            stop_rx,
            ListenerSinks {
                edits: edits_tx,
                linked: linked_tx,
                selected: selected_tx,
                unit_id: unit_tx,
                ptt: ptt_tx,
            },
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
        assert!(!*ptt_rx.borrow(), "no cockpit PTT reported yet");
        // Cockpit mic switch publishes PTT state (radios unchanged).
        sender
            .send_to(payload_ptt(252_000_000.0).as_bytes(), address)
            .await
            .unwrap();
        let pressed = timeout(Duration::from_secs(2), async {
            loop {
                if *ptt_rx.borrow() {
                    break;
                }
                ptt_rx.changed().await.unwrap();
            }
        })
        .await;
        assert!(pressed.is_ok(), "cockpit PTT should publish");
        // Silence past freshness unlinks (state stays applied) and
        // drops cockpit PTT with it.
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
        assert!(!*ptt_rx.borrow(), "stale cockpit is never held PTT");
        stop_tx.send_replace(true);
        let _ = timeout(Duration::from_secs(2), task).await;
    }

    #[test]
    fn build_payload_maps_status_marks_and_counts() {
        let mut radios = srs_client::disabled_radios();
        radios[2] = Radio::tuned(252_000_000.0, Modulation::FM);
        radios[2].encryption_key = Some(3);
        let status = srs_toc::Status {
            transmitting_radio: Some(2),
            receiving: std::array::from_fn(|slot| {
                if slot == 2 {
                    srs_toc::ReceiveMark {
                        at_ms: 49_900,
                        secondary: true,
                    }
                } else {
                    srs_toc::ReceiveMark::default()
                }
            }),
            ..srs_toc::Status::default()
        };
        let details = srs_toc::observation::SessionDetails {
            total_clients: 7,
            tuned_counts: std::array::from_fn(|slot| if slot == 2 { 5 } else { 0 }),
            ..srs_toc::observation::SessionDetails::default()
        };
        let payload = build_payload(&status, &radios, &details, Some(2), Some(4242), 50_000);
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["RadioInfo"]["unitId"], 4242);
        assert_eq!(value["RadioInfo"]["selected"], 2);
        assert_eq!(value["RadioSendingState"]["SendingOn"], 2);
        assert_eq!(value["RadioSendingState"]["IsEncrypted"], 1);
        assert_eq!(value["RadioReceivingState"][2]["IsSecondary"], true);
        assert_eq!(value["RadioReceivingState"][2]["IsReceiving"], true);
        assert_eq!(value["TunedClients"][2], 5);
        assert_eq!(value["ClientCountConnected"], 7);
    }
}
