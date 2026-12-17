//! Loopback TCP/UDP and synthetic callbacks only. No physical devices.
use serde_json::{Value, json};
use srs_audio::{Decoder, Encoder, MAX_OPUS_BYTES, OUTPUT_SAMPLES};
use srs_client::{Identity, Options, Radio, Session, disabled_radios};
use srs_device::bridge::{
    CaptureCallback, PlaybackCallback, StopSignal, capture_bridge, playback_bridge,
};
use srs_protocol::voice::{ClientId, Frequency, Modulation, VoicePacket};
use srs_toc::{Controller, Error, MasterLevels, Phase, Status, VoxSettings};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
const ID: &[u8] = b"TTTTTTTTTTTTTTTTTTTTTT";
async fn read(peer: &mut BufReader<TcpStream>) -> Value {
    let mut text = String::new();
    timeout(Duration::from_secs(3), peer.read_line(&mut text))
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&text).unwrap()
}
async fn send(peer: &mut BufReader<TcpStream>, value: Value) {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    peer.get_mut().write_all(&bytes).await.unwrap();
}
/// Serializes the heavy session tests within this binary: each worker
/// enforces a deliberate 250 ms wall-clock stall guard, and running
/// all of these audio/timing loops concurrently on a 2-core CI runner
/// starves worker threads past that guard (seen as `Interrupted` or
/// missed timing windows on windows-latest). Tests remain independent;
/// only their execution is serialized.
static HARNESS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
struct Harness {
    _serial: tokio::sync::MutexGuard<'static, ()>,
    owner: Option<Controller>,
    status: watch::Receiver<Status>,
    radios: watch::Receiver<[Radio; srs_client::RADIO_COUNT]>,
    details: watch::Receiver<srs_toc::observation::SessionDetails>,
    task: JoinHandle<Result<Status, Error>>,
    input: CaptureCallback,
    output: PlaybackCallback,
    input_signal: StopSignal,
    output_signal: StopSignal,
    tcp: BufReader<TcpStream>,
    udp: UdpSocket,
    address: SocketAddr,
}
impl Harness {
    async fn new(held_before_ready: bool) -> Self {
        Self::with_channels(held_before_ready, 1).await
    }
    async fn with_intercom(held_before_ready: bool) -> Self {
        Self::build(held_before_ready, 1, true, false).await
    }
    async fn with_simul(held_before_ready: bool) -> Self {
        Self::build(held_before_ready, 1, false, true).await
    }
    async fn with_channels(held_before_ready: bool, channels: u16) -> Self {
        Self::build(held_before_ready, channels, false, false).await
    }
    async fn build(held_before_ready: bool, channels: u16, intercom: bool, simul: bool) -> Self {
        let serial = HARNESS_LOCK.lock().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let udp = UdpSocket::bind(address).await.unwrap();
        let accept = async {
            let mut peer = BufReader::new(listener.accept().await.unwrap().0);
            assert_eq!(read(&mut peer).await["MsgType"], 2);
            send(&mut peer, json!({"MsgType":2,"Version":"2.4.1.0","Clients":[],"ServerSettings":{"EXTERNAL_AWACS_MODE":"true"}})).await;
            assert_eq!(read(&mut peer).await["MsgType"], 7);
            send(&mut peer, json!({"MsgType":7,"Client":{"Coalition":2}})).await;
            assert_eq!(read(&mut peer).await["MsgType"], 3);
            peer
        };
        let connect = async {
            let mut s = Session::connect(
                address,
                Identity::new(ClientId::from_bytes(ID).unwrap(), "Generated TOC test"),
                Options::default(),
            )
            .await
            .unwrap();
            s.authenticate("fixture").await.unwrap();
            let mut radios = disabled_radios();
            radios[1] = Radio::tuned(251e6, Modulation::AM);
            if intercom {
                radios[0] = Radio::tuned(30e6, Modulation::INTERCOM);
            }
            if simul {
                let mut radio2 = Radio::tuned(252e6, Modulation::AM);
                radio2.simul = true;
                radios[2] = radio2;
            }
            s.set_radios(radios).await.unwrap();
            s
        };
        let (tcp, session) = tokio::join!(accept, connect);
        let (input, mut capture, input_signal) =
            capture_bridge(1, Instant::now().into_std()).unwrap();
        let (mut playback, output, output_signal) = playback_bridge(channels).unwrap();
        let (mut owner, inputs) = srs_toc::controls();
        if held_before_ready {
            owner.press(1).unwrap();
        }
        let (status_tx, status) = srs_toc::status_channel();
        let (radios_tx, radios) = watch::channel(disabled_radios());
        let (details_tx, details) = watch::channel(srs_toc::observation::SessionDetails::default());
        let task = tokio::spawn(async move {
            srs_toc::run_with_views(
                session,
                &mut capture,
                &mut playback,
                inputs,
                status_tx,
                Some(radios_tx),
                Some(details_tx),
            )
            .await
        });
        let mut bytes = [0; 8192];
        let (n, address) = timeout(Duration::from_secs(3), udp.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes[..n], ID);
        udp.send_to(&bytes[..n], address).await.unwrap();
        let mut h = Self {
            _serial: serial,
            owner: Some(owner),
            status,
            radios,
            details,
            task,
            input,
            output,
            input_signal,
            output_signal,
            tcp,
            udp,
            address,
        };
        h.phase(Phase::Receiving).await;
        h
    }
    async fn phase(&mut self, phase: Phase) {
        timeout(Duration::from_secs(3), async {
            loop {
                if self.status.borrow_and_update().phase == phase {
                    break;
                }
                self.status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
    async fn press(&mut self) {
        self.owner.as_mut().unwrap().press(1).unwrap();
        self.phase(Phase::Transmitting).await;
    }
    async fn feed(&mut self, blocks: usize) {
        self.feed_amplitude(blocks, 0.3).await;
    }
    async fn feed_amplitude(&mut self, blocks: usize, amplitude: f32) {
        let pcm: [f32; 480] = std::array::from_fn(|i| {
            amplitude * (std::f32::consts::TAU * 700.0 * i as f32 / 48000.0).sin()
        });
        for _ in 0..blocks {
            self.input.process(&pcm, Instant::now().into_std());
            sleep(Duration::from_millis(10)).await;
        }
    }
    async fn packet(&self) -> Vec<u8> {
        let mut bytes = [0; 8192];
        let (n, _) = timeout(Duration::from_secs(3), self.udp.recv_from(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        bytes[..n].to_vec()
    }
    async fn stop(mut self) {
        drop(self.owner.take());
        timeout(Duration::from_secs(3), &mut self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(self.input_signal.is_stopped() && self.output_signal.is_stopped());
        assert_eq!(self.status.borrow().phase, Phase::Stopped);
    }
    async fn remote_frame(&self, sequence: u64, speaker: u8) {
        let mut encoder = Encoder::new().unwrap();
        let pcm = std::array::from_fn(|i| {
            (12000.0 * (std::f64::consts::TAU * 700.0 * i as f64 / 16000.0).sin()) as i16
        });
        let mut encoded = [0; MAX_OPUS_BYTES];
        let n = encoder.encode(&pcm, &mut encoded).unwrap();
        let id = ClientId::from_bytes(&[speaker; 22]).unwrap();
        let packet = VoicePacket {
            audio: &encoded[..n],
            frequencies: vec![Frequency {
                hz: 251e6,
                modulation: Modulation::AM,
                encryption: 0,
            }],
            unit_id: 100000001,
            packet_number: sequence,
            retransmission_count: 0,
            original_client_id: id,
            client_id: id,
        }
        .encode()
        .unwrap();
        self.udp.send_to(&packet, self.address).await.unwrap();
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn capture_reaches_wire_only_during_fresh_ptt_and_repress_discards_partial_audio() {
    let mut h = Harness::new(true).await;
    h.feed(4).await;
    let mut byte = [0; 8192];
    assert!(h.udp.try_recv_from(&mut byte).is_err());
    h.press().await;
    h.feed(4).await;
    let packet = h.packet().await;
    let wire = VoicePacket::decode(&packet).unwrap();
    assert_eq!(wire.client_id.as_bytes(), ID);
    assert_eq!(wire.frequencies[0].hz, 251e6);
    let mut decoder = Decoder::new().unwrap();
    let mut pcm = [0; OUTPUT_SAMPLES];
    decoder.decode(wire.audio, &mut pcm).unwrap();
    assert!(pcm.iter().any(|n| n.unsigned_abs() > 1000));
    h.feed(2).await;
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    h.press().await;
    h.feed(2).await;
    assert!(
        h.udp.try_recv_from(&mut byte).is_err(),
        "old partial capture crossed presses"
    );
    h.feed(2).await;
    let packet = h.packet().await;
    assert_eq!(VoicePacket::decode(&packet).unwrap().packet_number, 2);
    h.stop().await;
}
#[tokio::test]
async fn lease_expires_without_reviving_on_renew_and_stall_stops_both_devices() {
    let mut h = Harness::new(false).await;
    h.press().await;
    h.feed(28).await; // callbacks remain healthy, input owner does not renew
    assert_eq!(h.status.borrow().phase, Phase::Receiving);
    assert_eq!(h.owner.as_mut().unwrap().renew(), Err(Error::InputExpired));
    h.press().await;
    for _ in 0..4 {
        sleep(Duration::from_millis(90)).await;
        h.owner.as_mut().unwrap().renew().unwrap();
    }
    assert!(
        timeout(Duration::from_secs(3), &mut h.task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(h.input_signal.is_stopped() && h.output_signal.is_stopped());
}
#[tokio::test]
async fn policy_change_releases_capture_and_held_renewal_cannot_restart_it() {
    let mut h = Harness::new(false).await;
    h.press().await;
    h.feed(2).await;
    send(
        &mut h.tcp,
        json!({"MsgType":4,"ServerSettings":{"IRL_RADIO_TX":"true"}}),
    )
    .await;
    h.phase(Phase::Receiving).await;
    h.owner.as_mut().unwrap().renew().unwrap();
    h.feed(4).await;
    let mut bytes = [0; 8192];
    assert!(h.udp.try_recv_from(&mut bytes).is_err());
    h.press().await;
    h.feed(4).await;
    h.packet().await;
    h.stop().await;
}
#[tokio::test]
async fn radio_observer_tracks_server_policy_adjustments() {
    let mut h = Harness::new(false).await;
    assert_eq!(h.radios.borrow()[1].frequency_hz, 251e6);
    h.owner
        .as_mut()
        .unwrap()
        .change_radio(srs_client::commands::RadioChange::Key {
            slot: 1,
            key: Some(7),
        })
        .await
        .unwrap();
    assert_eq!(h.radios.borrow()[1].encryption_key, Some(7));
    send(
        &mut h.tcp,
        json!({"MsgType":4,"ServerSettings":{"ALLOW_RADIO_ENCRYPTION":"false"}}),
    )
    .await;
    timeout(Duration::from_secs(3), async {
        loop {
            if h.radios.borrow_and_update()[1].encryption_key.is_none() {
                break;
            }
            h.radios.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(h.radios.borrow()[1].frequency_hz, 251e6);
    h.stop().await;
}
#[tokio::test]
async fn received_speakers_mix_and_policy_revocation_flushes_partial_playback() {
    let mut h = Harness::new(false).await;
    h.remote_frame(1, b'A').await;
    h.remote_frame(1, b'B').await;
    timeout(Duration::from_secs(3), async {
        while h.status.borrow_and_update().peak_speakers < 2 {
            h.status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let speaker = h
        .status
        .borrow()
        .last_speaker
        .expect("last speaker recorded");
    assert!(
        &speaker.id == b"AAAAAAAAAAAAAAAAAAAAAA" || &speaker.id == b"BBBBBBBBBBBBBBBBBBBBBB",
        "unexpected speaker id {:?}",
        String::from_utf8_lossy(&speaker.id)
    );
    assert_eq!(speaker.radio, 1);
    assert_eq!(speaker.frequency_hz, 251_000_000);
    let per_radio = h.status.borrow().radio_speakers[1].expect("per-radio speaker recorded");
    assert_eq!(per_radio.id, speaker.id);
    assert_eq!(per_radio.radio, 1);
    assert_eq!(per_radio.frequency_hz, 251_000_000);
    assert!(
        h.status.borrow().radio_speakers[2].is_none(),
        "silent radios stay empty"
    );
    let mut pcm = [0f32; 480];
    h.output.process(&mut pcm, Instant::now().into_std());
    assert!(pcm.iter().any(|n| n.abs() > 0.05));
    send(
        &mut h.tcp,
        json!({"MsgType":4,"ServerSettings":{"IRL_RADIO_TX":"true"}}),
    )
    .await;
    // Processing the settings update clears authorization even while TCP stays open.
    sleep(Duration::from_millis(30)).await;
    pcm.fill(1.0);
    h.output.process(&mut pcm, Instant::now().into_std());
    assert!(pcm.iter().all(|n| *n == 0.0));
    h.stop().await;
}
#[tokio::test]
async fn tcp_loss_device_failure_and_future_cancellation_stop_capture_and_playback() {
    for case in 0..5 {
        let mut h = Harness::new(false).await;
        h.press().await;
        h.feed(1).await;
        match case {
            0 => h.tcp.get_mut().shutdown().await.unwrap(),
            1 => h.input_signal.stop(),
            2 => h.output_signal.stop(),
            3 => h.task.abort(),
            _ => {
                send(
                    &mut h.tcp,
                    json!({"MsgType":4,"ServerSettings":{"EXTERNAL_AWACS_MODE":"false"}}),
                )
                .await
            }
        }
        let result = timeout(Duration::from_secs(3), &mut h.task).await.unwrap();
        assert!(result.is_err() || result.unwrap().is_err());
        assert!(h.input_signal.is_stopped() && h.output_signal.is_stopped());
        assert_eq!(h.status.borrow().phase, Phase::Stopped);
        let mut pcm = [1f32; 480];
        h.output.process(&mut pcm, Instant::now().into_std());
        assert!(pcm.iter().all(|n| *n == 0.0));
    }
}

#[tokio::test]
async fn retuning_held_transmit_requires_new_press_and_new_wire_channel() {
    use srs_client::commands::RadioChange;
    let mut h = Harness::new(false).await;
    h.press().await;
    h.feed(2).await;
    let radios = h
        .owner
        .as_mut()
        .unwrap()
        .change_radio(RadioChange::Tune {
            slot: 1,
            hz: 252e6,
            modulation: Modulation::FM,
        })
        .await
        .unwrap();
    assert_eq!(radios[1].frequency_hz, 252e6);
    h.phase(Phase::Receiving).await;
    assert_eq!(h.radios.borrow()[1].frequency_hz, 252e6);
    assert_eq!(h.radios.borrow()[1].modulation, Modulation::FM);
    h.feed(4).await;
    let mut bytes = [0; 8192];
    assert!(h.udp.try_recv_from(&mut bytes).is_err());
    // Exercise an immediate press after another write acknowledgement; the
    // worker must not swallow it while observing that local policy revision.
    h.owner
        .as_mut()
        .unwrap()
        .change_radio(RadioChange::Tune {
            slot: 2,
            hz: 253e6,
            modulation: Modulation::AM,
        })
        .await
        .unwrap();
    h.owner.as_mut().unwrap().press(2).unwrap();
    h.phase(Phase::Transmitting).await;
    h.feed(4).await;
    let bytes = h.packet().await;
    let packet = VoicePacket::decode(&bytes).unwrap();
    assert_eq!(packet.frequencies[0].hz, 253e6);
    assert_eq!(packet.frequencies[0].modulation, Modulation::AM);
    h.stop().await;
}
#[tokio::test]
async fn cancelled_radio_edit_inhibits_press_until_a_new_edit_is_acknowledged() {
    let (mut owner, _events) = srs_toc::controls();
    let change = srs_client::commands::RadioChange::Disable { slot: 1 };
    assert!(
        timeout(Duration::from_millis(2), owner.change_radio(change))
            .await
            .is_err()
    );
    assert_eq!(owner.press(1), Err(Error::InvalidInput));
    assert_eq!(owner.renew(), Err(Error::InputExpired));
}

#[tokio::test]
async fn rejected_edit_does_not_clear_an_abandoned_edits_input_inhibition() {
    use srs_client::commands::RadioChange;
    let mut h = Harness::new(false).await;
    send(
        &mut h.tcp,
        json!({"MsgType":4,"ServerSettings":{"ALLOW_RADIO_ENCRYPTION":"false"}}),
    )
    .await;
    sleep(Duration::from_millis(20)).await;
    // Poll the request once, then abandon it before the independent worker can
    // run. This checks cancellation without depending on timer granularity.
    let mut request = Box::pin(
        h.owner
            .as_mut()
            .unwrap()
            .change_radio(RadioChange::Disable { slot: 2 }),
    );
    std::future::poll_fn(|cx| {
        assert!(request.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(request);
    assert!(matches!(
        h.owner
            .as_mut()
            .unwrap()
            .change_radio(RadioChange::Key {
                slot: 1,
                key: Some(7)
            })
            .await,
        Err(Error::Control(srs_client::Error::PolicyDenied))
    ));
    assert_eq!(h.owner.as_mut().unwrap().press(1), Err(Error::InvalidInput));
    h.owner
        .as_mut()
        .unwrap()
        .change_radio(RadioChange::Tune {
            slot: 1,
            hz: 251e6,
            modulation: Modulation::AM,
        })
        .await
        .unwrap();
    h.press().await;
    h.feed(4).await;
    h.packet().await;
    h.stop().await;
}

#[tokio::test]
async fn complete_preset_releases_held_ptt_and_publishes_one_validated_update() {
    use srs_client::commands::RadioEdit;
    let mut h = Harness::new(false).await;
    h.press().await;
    h.feed(2).await;
    let mut preset = disabled_radios();
    preset[1] = Radio {
        name: "Command Net".into(),
        ..Radio::tuned(252e6, Modulation::FM)
    };
    preset[2] = Radio {
        guard_hz: 243e6,
        encryption_key: Some(7),
        ..Radio::tuned(253e6, Modulation::AM)
    };
    let snapshot = h
        .owner
        .as_mut()
        .unwrap()
        .edit_radios(RadioEdit::Replace(Box::new(preset.clone())))
        .await
        .unwrap();
    assert!(snapshot == preset);
    h.phase(Phase::Receiving).await;
    assert!(*h.radios.borrow() == preset);
    let update = read(&mut h.tcp).await;
    assert_eq!(update["MsgType"], 3);
    let wire = &update["Client"]["RadioInfo"]["radios"];
    assert_eq!(wire[1]["freq"], 252e6);
    assert_eq!(wire[1]["Name"], "commandnet");
    assert_eq!(wire[2]["freq"], 253e6);
    assert_eq!(wire[2]["encKey"], 7);
    assert!(
        timeout(Duration::from_millis(30), h.tcp.fill_buf())
            .await
            .is_err(),
        "preset emitted more than one update"
    );
    assert_eq!(h.owner.as_mut().unwrap().renew(), Err(Error::InputExpired));
    h.feed(4).await;
    let mut bytes = [0; 8192];
    assert!(
        h.udp.try_recv_from(&mut bytes).is_err(),
        "old held audio crossed preset change"
    );
    h.owner.as_mut().unwrap().press(2).unwrap();
    h.phase(Phase::Transmitting).await;
    h.feed(4).await;
    let bytes = h.packet().await;
    let packet = VoicePacket::decode(&bytes).unwrap();
    assert_eq!(packet.frequencies[0].hz, 253e6);
    assert_eq!(packet.frequencies[0].encryption, 7);
    h.stop().await;
}

#[tokio::test]
async fn monitor_mute_flushes_partial_playback_and_tracks_muted_rx_without_tcp_edits() {
    use srs_client::receive::{DEFAULT_MONITOR, RadioLevel};
    let mut h = Harness::new(false).await;
    h.remote_frame(1, b'B').await;
    timeout(Duration::from_secs(3), async {
        while h.status.borrow_and_update().received_frames[1] == 0 {
            h.status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let mut pcm = [0f32; 480];
    h.output.process(&mut pcm, Instant::now().into_std());
    assert!(pcm.iter().any(|n| n.abs() > 0.05));
    let mut levels = DEFAULT_MONITOR;
    levels[1] = RadioLevel::new(35, true).unwrap();
    h.owner.as_mut().unwrap().set_monitor(levels);
    sleep(Duration::from_millis(15)).await;
    pcm.fill(1.);
    h.output.process(&mut pcm, Instant::now().into_std());
    assert!(
        pcm.iter().all(|n| *n == 0.),
        "mute must discard the partial native frame"
    );
    let count = h.status.borrow().received_frames[1];
    // A new original speaker avoids depending on real-time PLC sequence timing.
    h.remote_frame(1, b'C').await;
    timeout(Duration::from_secs(3), async {
        while h.status.borrow_and_update().received_frames[1] == count {
            h.status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(h.status.borrow().received_frames[2], 0);
    pcm.fill(1.);
    h.output.process(&mut pcm, Instant::now().into_std());
    assert!(pcm.iter().all(|n| *n == 0.), "muted RX must stay silent");
    assert!(
        timeout(Duration::from_millis(20), h.tcp.fill_buf())
            .await
            .is_err(),
        "local monitor change wrote to TCP"
    );
    let count = h.status.borrow().received_frames[1];
    h.owner.as_mut().unwrap().set_monitor(DEFAULT_MONITOR);
    h.remote_frame(1, b'D').await;
    // Unmuting may expose a remaining C concealment tail before D's new frame.
    // Keep consuming 10 ms callbacks while D traverses its jitter delay, as a
    // real output device does. One callback is not a promise of new voice.
    timeout(Duration::from_secs(3), async {
        loop {
            h.output.process(&mut pcm, Instant::now().into_std());
            if h.status.borrow().received_frames[1] > count && pcm.iter().any(|n| n.abs() > 0.05) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(h.status.borrow().playback_overflows, 0);
    h.stop().await;
}

#[tokio::test]
async fn session_details_follow_roster_and_policy_without_private_fields() {
    let mut h = Harness::new(false).await;
    assert_eq!(h.details.borrow().version, "2.4.1.0");
    assert_eq!(
        h.details.borrow().coalition,
        Some(srs_client::Coalition::Blue)
    );
    let peers: Vec<_> = (0..257).map(|index| json!({"ClientGuid":format!("{index:022}"),"Name":"Alpha\n\u{202e}Bravo", "Coalition":2, "LatLngPosition":{"lat":1.0}, "Private":"sensitive"})).collect();
    send(&mut h.tcp, json!({"MsgType":2,"Version":"2.4.1.0","Clients":peers,
        "ServerSettings":{"EXTERNAL_AWACS_MODE":"true", "ALLOW_RADIO_ENCRYPTION":"FALSE", "SHOW_TUNED_COUNT":"nonsense", "RETRANSMISSION_NODE_LIMIT":"3", "ADMIN_PASSWORD":"never-display"}})).await;
    timeout(Duration::from_secs(3), async {
        loop {
            if h.details.borrow_and_update().total_clients == 257 {
                break;
            }
            h.details.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    {
        let details = h.details.borrow();
        assert_eq!(details.clients.len(), 256);
        assert_eq!(details.clients[0].name, "AlphaBravo");
        assert_eq!(details.clients[0].coalition, Some(2));
        assert_eq!(details.policy[8], Some(false));
        assert_eq!(details.policy[10], None);
        assert_eq!(details.retransmission_limit, Some(3));
        let display = format!("{details:?}");
        for excluded in ["sensitive", "never-display", "LatLngPosition", "ClientGuid"] {
            assert!(!display.contains(excluded));
        }
    }
    h.stop().await;
}

#[tokio::test]
async fn stereo_worker_routes_and_flushes_partial_output_and_mono_keeps_right_radio() {
    use srs_client::receive::{DEFAULT_MONITOR, RadioLevel};
    for channels in [1, 2] {
        let mut h = Harness::with_channels(false, channels).await;
        let mut levels = DEFAULT_MONITOR;
        levels[1] = RadioLevel::FULL.with_pan(100);
        h.owner.as_mut().unwrap().set_monitor(levels);
        h.remote_frame(1, b'B').await;
        timeout(Duration::from_secs(10), async {
            while h.status.borrow_and_update().received_frames[1] == 0 {
                h.status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let mut pcm = vec![0_f32; 480 * channels as usize];
        h.output.process(&mut pcm, Instant::now().into_std());
        assert!(pcm.iter().any(|s| s.abs() > 0.05));
        if channels == 2 {
            assert!(pcm.as_chunks::<2>().0.iter().all(|p| p[0] == 0.0));
        }
        levels[1] = RadioLevel::FULL.with_pan(-100);
        h.status.borrow_and_update();
        h.owner.as_mut().unwrap().set_monitor(levels);
        // In this receive-only worker, each publication follows processing the
        // latest monitor command. Await that boundary rather than an OS sleep.
        timeout(Duration::from_secs(10), h.status.changed())
            .await
            .unwrap()
            .unwrap();
        // Old partial right-channel audio must be invalidated by the flush.
        // Pan slews toward Left over ~4 mix ticks, and the previous
        // speaker's PLC tail may still carry ramped right audio briefly;
        // poll (rather than a fixed sleep) until PLC exhausts (2 frames)
        // and the right ear is silent, so loaded runners cannot race it.
        if channels == 2 {
            timeout(Duration::from_secs(10), async {
                loop {
                    h.output.process(&mut pcm, Instant::now().into_std());
                    if pcm.as_chunks::<2>().0.iter().all(|p| p[1] == 0.0) {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        let received = h.status.borrow().received_frames[1];
        h.remote_frame(1, b'C').await;
        timeout(Duration::from_secs(10), async {
            loop {
                h.output.process(&mut pcm, Instant::now().into_std());
                if h.status.borrow().received_frames[1] > received
                    && pcm.iter().any(|s| s.abs() > 0.05)
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if channels == 2 {
            // Pan slews 50/frame toward Left, so the first ramped frames
            // still carry right-channel audio; after convergence (a few
            // more mixed frames) the right ear must be silent.
            for seq in 2..=5 {
                h.remote_frame(seq, b'C').await;
                sleep(Duration::from_millis(40)).await;
                // Keep draining so the bounded playback queue cannot overflow.
                h.output.process(&mut pcm, Instant::now().into_std());
            }
            timeout(Duration::from_secs(10), async {
                loop {
                    h.output.process(&mut pcm, Instant::now().into_std());
                    if pcm.as_chunks::<2>().0.iter().any(|p| p[0].abs() > 0.05) {
                        assert!(pcm.as_chunks::<2>().0.iter().all(|p| p[1] == 0.0));
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        assert!(
            timeout(Duration::from_millis(20), h.tcp.fill_buf())
                .await
                .is_err(),
            "routing wrote to TCP"
        );
        assert_eq!(h.status.borrow().playback_overflows, 0);
        h.stop().await;
    }
}

#[tokio::test]
async fn worker_suspension_stops_audio_even_if_input_renews_on_resume() {
    let mut h = Harness::new(false).await;
    h.press().await;
    h.feed(1).await;
    // Suspend this owned runtime only. No system sleep or shared process signal.
    std::thread::sleep(Duration::from_millis(350));
    let _ = h.owner.as_mut().unwrap().renew();
    // Model an audio callback arriving immediately after resume, before the
    // worker gets scheduled. It must not complete the pre-sleep partial frame.
    h.input.process(&[0.5f32; 1920], Instant::now().into_std());
    let result = timeout(Duration::from_secs(3), &mut h.task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(Error::Interrupted)));
    assert!(h.input_signal.is_stopped() && h.output_signal.is_stopped());
    assert_eq!(h.status.borrow().phase, Phase::Stopped);
    assert_eq!(h.status.borrow().sent_frames, 0);
    let mut bytes = [0; 8192];
    assert!(h.udp.try_recv_from(&mut bytes).is_err());
    let mut pcm = [1f32; 480];
    h.output.process(&mut pcm, Instant::now().into_std());
    assert!(pcm.iter().all(|sample| *sample == 0.0));
}

#[tokio::test]
async fn device_failure_discards_buffered_audio_and_reconnect_requires_fresh_ptt() {
    for fail_input in [true, false] {
        for transmitting in [false, true] {
            let mut h = Harness::new(false).await;
            if transmitting {
                h.press().await;
                h.feed(2).await; // Half a codec frame must never escape after failure.
            } else {
                h.remote_frame(1, b'B').await;
                timeout(Duration::from_secs(3), async {
                    while h.status.borrow_and_update().mixed_frames == 0 {
                        h.status.changed().await.unwrap();
                    }
                })
                .await
                .unwrap();
                let mut partial = [0f32; 480];
                h.output.process(&mut partial, Instant::now().into_std());
                assert!(partial.iter().any(|s| s.abs() > 0.01));
            }
            if fail_input {
                h.input_signal.stop();
            } else {
                h.output_signal.stop();
            }
            // Late native callbacks and a still-held input cannot complete TX.
            h.input.process(&[0.5f32; 1920], Instant::now().into_std());
            if transmitting {
                let _ = h.owner.as_mut().unwrap().renew();
            }
            let result = timeout(Duration::from_secs(3), &mut h.task)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                result,
                Err(Error::Device(srs_device::Error::Stopped))
            ));
            assert!(h.input_signal.is_stopped() && h.output_signal.is_stopped());
            assert_eq!(h.status.borrow().phase, Phase::Stopped);
            assert_eq!(h.status.borrow().sent_frames, 0);
            let mut pcm = [1f32; 480];
            h.output.process(&mut pcm, Instant::now().into_std());
            assert!(
                pcm.iter().all(|s| *s == 0.0),
                "buffered playback survived failure"
            );
            let mut bytes = [0; 8192];
            assert!(
                h.udp.try_recv_from(&mut bytes).is_err(),
                "capture escaped after failure"
            );
            drop(h);

            // Explicit reconnection constructs new streams and a new session.
            // A hold already present at registration must remain receive-only.
            let mut reopened = Harness::new(true).await;
            reopened.owner.as_mut().unwrap().renew().unwrap();
            reopened.feed(4).await;
            assert_eq!(reopened.status.borrow().phase, Phase::Receiving);
            assert!(reopened.udp.try_recv_from(&mut bytes).is_err());
            reopened.owner.as_mut().unwrap().release().unwrap();
            reopened.press().await;
            reopened.feed(4).await;
            let packet = reopened.packet().await;
            assert!(!VoicePacket::decode(&packet).unwrap().audio.is_empty());
            reopened.stop().await;
        }
    }
}

#[tokio::test]
async fn silent_native_callback_stalls_end_receive_only_sessions() {
    for input in [true, false] {
        let mut h = Harness::new(false).await;
        let signal = if input {
            &h.input_signal
        } else {
            &h.output_signal
        };
        signal.monitor_callbacks(Instant::now().into_std()).unwrap();
        // The runtime keeps running, no native error is delivered, and PTT
        // remains released. Lack of callbacks alone must end this session.
        let result = timeout(Duration::from_secs(3), &mut h.task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(Error::Device(srs_device::Error::Stopped))
        ));
        assert_eq!(h.status.borrow().phase, Phase::Stopped);
        assert!(h.input_signal.is_stopped() && h.output_signal.is_stopped());
    }
}

#[tokio::test]
async fn stalled_output_stops_transmission_despite_healthy_capture_and_held_input() {
    let mut h = Harness::new(false).await;
    h.output_signal
        .monitor_callbacks(Instant::now().into_std())
        .unwrap();
    h.press().await;
    timeout(Duration::from_secs(3), async {
        while !h.task.is_finished() {
            h.feed(1).await;
            let _ = h.owner.as_mut().unwrap().renew();
        }
    })
    .await
    .unwrap();
    let result = (&mut h.task).await.unwrap();
    assert!(matches!(
        result,
        Err(Error::Device(srs_device::Error::Stopped))
    ));
    assert_eq!(h.status.borrow().phase, Phase::Stopped);
    assert!(h.input_signal.is_stopped() && h.output_signal.is_stopped());
    assert!(h.status.borrow().sent_frames > 0);
    let mut bytes = [0; 8192];
    while h.udp.try_recv_from(&mut bytes).is_ok() {}
    h.feed(4).await;
    assert!(h.udp.try_recv_from(&mut bytes).is_err());
}
#[tokio::test]
async fn vox_triggers_on_loud_frames_holds_then_releases() {
    let mut h = Harness::new(false).await;
    let owner = h.owner.as_mut().unwrap();
    owner.set_selected(1);
    owner.set_vox(VoxSettings::new(true, -40, 300).unwrap());
    // Silence must not trigger transmission. Feed enough blocks for
    // several frames to assemble while feeding (the first feeds before
    // the monitor permit begins are discarded by design).
    h.feed_amplitude(12, 0.0).await;
    // No sleep here: keep feeding continuous so partially assembled frames
    // stay within the 80 ms capture-age bound, as with real callbacks.
    let mut byte = [0; 8192];
    assert_eq!(h.status.borrow().phase, Phase::Receiving);
    assert!(h.udp.try_recv_from(&mut byte).is_err());
    // A loud frame starts VOX transmission on the selected radio.
    h.feed(4).await;
    let packet = h.packet().await;
    let wire = VoicePacket::decode(&packet).unwrap();
    assert_eq!(wire.frequencies[0].hz, 251e6);
    assert_eq!(wire.packet_number, 1);
    h.phase(Phase::Transmitting).await;
    // Continued loud frames keep sending; silence past the hold releases.
    h.feed(8).await;
    h.feed_amplitude(40, 0.0).await;
    h.phase(Phase::Receiving).await;
    // Manual PTT still works while VOX is enabled.
    h.press().await;
    h.feed(4).await;
    let packet = h.packet().await;
    assert_eq!(VoicePacket::decode(&packet).unwrap().packet_number, 2);
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    // Disabling VOX stops monitoring entirely.
    h.owner.as_mut().unwrap().set_vox(VoxSettings::default());
    while h.udp.try_recv_from(&mut byte).is_ok() {}
    h.feed(8).await;
    sleep(Duration::from_millis(100)).await;
    assert!(h.udp.try_recv_from(&mut byte).is_err());
    h.stop().await;
}
#[tokio::test]
async fn hot_mic_transmits_on_intercom_when_voice_detected() {
    let mut h = Harness::with_intercom(false).await;
    let owner = h.owner.as_mut().unwrap();
    owner.set_selected(1);
    owner.set_hot_mic(true);
    // VOX stays disabled: hot-mic alone must not transmit on
    // silence, and loud audio opens the intercom (slot 0), not the
    // selected radio 1.
    h.feed_amplitude(12, 0.0).await;
    let mut byte = [0; 8192];
    assert_eq!(h.status.borrow().phase, Phase::Receiving);
    assert!(h.udp.try_recv_from(&mut byte).is_err());
    h.feed(4).await;
    let packet = h.packet().await;
    let wire = VoicePacket::decode(&packet).unwrap();
    assert_eq!(wire.frequencies[0].modulation, Modulation::INTERCOM);
    assert_eq!(wire.frequencies[0].hz, 30e6);
    h.phase(Phase::Transmitting).await;
    assert_eq!(h.status.borrow().transmitting_radio, Some(0));
    // Silence past the hold releases the intercom transmission.
    h.feed_amplitude(40, 0.0).await;
    h.phase(Phase::Receiving).await;
    // Hot-mic capability gone + VOX off: loud audio no longer triggers.
    h.owner.as_mut().unwrap().set_hot_mic(false);
    while h.udp.try_recv_from(&mut byte).is_ok() {}
    // Let the worker observe the capability drop on silent frames
    // before the loud ones (watch application is tick-based).
    h.feed_amplitude(4, 0.0).await;
    while h.udp.try_recv_from(&mut byte).is_ok() {}
    h.feed(8).await;
    sleep(Duration::from_millis(100)).await;
    assert!(h.udp.try_recv_from(&mut byte).is_err());
    h.stop().await;
}

#[tokio::test]
async fn simultaneous_toggle_sends_one_packet_on_selected_and_simul_radios() {
    let mut h = Harness::with_simul(false).await;
    let owner = h.owner.as_mut().unwrap();
    owner.set_selected(1);
    owner.set_simultaneous(true);
    h.press().await;
    h.feed(4).await;
    let packet = h.packet().await;
    let wire = VoicePacket::decode(&packet).unwrap();
    assert_eq!(wire.frequencies.len(), 2, "selected + simul member");
    assert_eq!(wire.frequencies[0].hz, 251e6, "selected first");
    assert_eq!(wire.frequencies[1].hz, 252e6, "then simul radio");
    h.phase(Phase::Transmitting).await;
    assert_eq!(h.status.borrow().transmitting_radio, Some(1));
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    // Toggle off: single-frequency transmission resumes.
    h.owner.as_mut().unwrap().set_simultaneous(false);
    h.press().await;
    h.feed(4).await;
    let packet = h.packet().await;
    let wire = VoicePacket::decode(&packet).unwrap();
    assert_eq!(wire.frequencies.len(), 1);
    assert_eq!(wire.frequencies[0].hz, 251e6);
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    h.stop().await;
}

#[tokio::test]
async fn rx_agc_boosts_quiet_speaker_toward_target() {
    async fn collect_rms(h: &mut Harness, millis: u64) -> f64 {
        let mut sum = 0.0f64;
        let mut count = 0u64;
        let mut pcm = [0f32; 480];
        let mut elapsed = 0;
        while elapsed < millis {
            h.output.process(&mut pcm, Instant::now().into_std());
            for s in &pcm {
                sum += f64::from(*s) * f64::from(*s);
                count += 1;
            }
            sleep(Duration::from_millis(10)).await;
            elapsed += 10;
        }
        (sum / count as f64).sqrt()
    }
    let mut h = Harness::new(false).await;
    // Baseline with AGC off (the default): quiet remote speaker passes at
    // its own level (~-12 dBFS RMS).
    for seq in 1..=4 {
        h.remote_frame(seq, b'A').await;
        sleep(Duration::from_millis(40)).await;
    }
    let baseline = collect_rms(&mut h, 200).await;
    assert!(baseline > 0.05, "baseline rms {baseline}");
    // Enable AGC toward -7 dBFS: the same speaker converges upward
    // (+1 dB/frame slew), reaching roughly +4-5 dB after several frames.
    h.owner
        .as_mut()
        .unwrap()
        .set_master_levels(MasterLevels::new(100, 100, 0, true, -7, false, -30).unwrap());
    // The +1 dB/frame slew needs several processed frames to converge,
    // and under parallel CI load the worker may lag the wall-clock
    // sleeps, so keep feeding (and draining) in rounds until the boost
    // is actually measured instead of assuming a fixed frame count.
    let mut boosted = 0.0;
    let mut sequence = 5;
    for _ in 0..24 {
        for _ in 0..4 {
            h.remote_frame(sequence, b'A').await;
            sequence += 1;
            sleep(Duration::from_millis(40)).await;
        }
        boosted = collect_rms(&mut h, 200).await;
        if boosted > baseline * 1.3 {
            break;
        }
    }
    assert!(
        boosted > baseline * 1.3,
        "AGC should boost quiet speaker: baseline {baseline} boosted {boosted}"
    );
    h.stop().await;
}

#[tokio::test]
async fn tx_tones_are_audible_locally_without_rx_audio() {
    fn goertzel(samples: &[f32], frequency: f64) -> f64 {
        let omega = 2.0 * std::f64::consts::PI * frequency / 48_000.0;
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (index, sample) in samples.iter().enumerate() {
            re += f64::from(*sample) * (omega * index as f64).cos();
            im -= f64::from(*sample) * (omega * index as f64).sin();
        }
        (re * re + im * im) / (samples.len() as f64).powi(2)
    }
    async fn collect(h: &mut Harness, millis: u64) -> Vec<f32> {
        let mut samples = Vec::new();
        let mut pcm = [0f32; 480];
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(millis) {
            // Keep the capture callback healthy while a permit is held.
            h.input.process(&[0f32; 480], Instant::now().into_std());
            h.output.process(&mut pcm, Instant::now().into_std());
            samples.extend_from_slice(&pcm);
            sleep(Duration::from_millis(10)).await;
        }
        samples
    }
    /// Strongest windowed Goertzel power at `frequency` (50 ms windows),
    /// plus the 700 Hz power of that same window for contrast.
    fn best_window(samples: &[f32], frequency: f64) -> (f64, f64) {
        let window = 2400;
        let mut best = (0.0f64, 0.0f64);
        let mut start = 0;
        while start + window <= samples.len() {
            let slice = &samples[start..start + window];
            let power = goertzel(slice, frequency);
            if power > best.0 {
                best = (power, goertzel(slice, 700.0));
            }
            start += window / 2;
        }
        best
    }
    /// Collect until the expected tone dominates a window (bounded
    /// 10 s deadline) instead of a fixed wall-clock window: under a
    /// loaded runner the worker's first tick can land well after
    /// 600 ms, so a fixed window misses the tone entirely.
    async fn wait_for_tone(h: &mut Harness, frequency: f64) -> (f64, f64) {
        let mut samples = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut best = (0.0f64, 0.0f64);
        while Instant::now() < deadline {
            samples.extend_from_slice(&collect(h, 120).await);
            let candidate = best_window(&samples, frequency);
            if candidate.0 > best.0 {
                best = candidate;
            }
            if best.0 > best.1 * 4.0 && best.0 > 0.002 {
                return best;
            }
        }
        best
    }
    let mut h = Harness::new(false).await;
    h.owner.as_mut().unwrap().set_tones(srs_toc::ToneSettings {
        tx_start: true,
        tx_end: true,
        ..srs_toc::ToneSettings::default()
    });
    h.press().await;
    let (power, contrast) = wait_for_tone(&mut h, 1568.0).await;
    assert!(
        power > contrast * 4.0 && power > 0.002,
        "TX start tone should dominate its window: power {power} contrast {contrast}"
    );
    // Press again and release promptly: the first press's intent lease
    // may already have ended (firing its end tone inside the window
    // above), so give this transmission its own observed start edge.
    h.press().await;
    sleep(Duration::from_millis(150)).await;
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    let (power, contrast) = wait_for_tone(&mut h, 1174.7).await;
    assert!(
        power > contrast * 4.0 && power > 0.002,
        "TX end tone should dominate its window: power {power} contrast {contrast}"
    );
    h.stop().await;
}

#[tokio::test]
async fn status_reports_transmitting_radio_and_receiving_marks() {
    let mut h = Harness::new(false).await;
    assert_eq!(h.status.borrow().transmitting_radio, None);
    h.press().await;
    assert_eq!(h.status.borrow().transmitting_radio, Some(1));
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    assert_eq!(h.status.borrow().transmitting_radio, None);
    // A decoded frame on radio 1 stamps its receive mark.
    h.remote_frame(1, b'A').await;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while h.status.borrow().receiving[1].at_ms == 0 && std::time::Instant::now() < deadline {
        let mut pcm = [0f32; 480];
        h.output.process(&mut pcm, Instant::now().into_std());
        sleep(Duration::from_millis(20)).await;
    }
    let mark = h.status.borrow().receiving[1];
    assert!(mark.at_ms > 0, "receive mark stamped");
    assert!(!mark.secondary, "primary-frequency frame is not secondary");
    h.stop().await;
}

#[tokio::test]
async fn recording_writes_consenting_audio_and_tone_for_others() {
    use srs_protocol::voice::ClientId as WireId;
    fn wav_rms(path: &std::path::Path) -> f64 {
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.len() > 44, "wav has data: {}", bytes.len());
        let samples: Vec<i16> = bytes[44..]
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    }
    async fn wait_recording(h: &mut Harness, active: bool) {
        timeout(Duration::from_secs(5), async {
            loop {
                if h.status.borrow().recording_dir.is_some() == active {
                    break;
                }
                h.status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
    async fn drain(h: &mut Harness, millis: u64) {
        let mut pcm = [0f32; 480];
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(millis) {
            h.output.process(&mut pcm, Instant::now().into_std());
            sleep(Duration::from_millis(10)).await;
        }
    }
    let speaker_b = WireId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap();
    // Consenting speaker B is recorded; speaker A is excluded.
    let base = std::env::temp_dir().join(format!("srs-rec-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let mut h = Harness::new(false).await;
    h.owner
        .as_mut()
        .unwrap()
        .set_record_allowed(vec![speaker_b]);
    h.owner
        .as_mut()
        .unwrap()
        .set_recording_settings(srs_toc::RecordingSettings {
            enabled: true,
            disallowed_tone: false,
            mixdown: false,
            format: srs_toc::RecordingFormat::Wav,
            bitrate_kbps: 64,
            per_speaker: false,
            base_dir: base.to_string_lossy().into_owned(),
        });
    wait_recording(&mut h, true).await;
    h.remote_frame(1, b'A').await;
    h.remote_frame(2, b'B').await;
    drain(&mut h, 400).await;
    h.owner
        .as_mut()
        .unwrap()
        .set_recording_settings(srs_toc::RecordingSettings::default());
    wait_recording(&mut h, false).await;
    h.stop().await;
    let dir = std::fs::read_dir(&base)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let wav = dir.join("radio-1.wav");
    assert!(wav.exists(), "consenting speaker recorded: {wav:?}");
    assert!(
        wav_rms(&wav) > 3000.0,
        "recorded voice level {}",
        wav_rms(&wav)
    );
    let _ = std::fs::remove_dir_all(&base);
    // Tone mode: non-consenting audio becomes the 175 Hz tone.
    let base2 = std::env::temp_dir().join(format!("srs-rec-test-tone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base2);
    let mut h = Harness::new(false).await;
    h.owner.as_mut().unwrap().set_record_allowed(Vec::new());
    h.owner
        .as_mut()
        .unwrap()
        .set_recording_settings(srs_toc::RecordingSettings {
            enabled: true,
            disallowed_tone: true,
            mixdown: false,
            format: srs_toc::RecordingFormat::Wav,
            bitrate_kbps: 64,
            per_speaker: false,
            base_dir: base2.to_string_lossy().into_owned(),
        });
    wait_recording(&mut h, true).await;
    h.remote_frame(1, b'A').await;
    drain(&mut h, 400).await;
    h.owner
        .as_mut()
        .unwrap()
        .set_recording_settings(srs_toc::RecordingSettings::default());
    wait_recording(&mut h, false).await;
    h.stop().await;
    let dir = std::fs::read_dir(&base2)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let wav = dir.join("radio-1.wav");
    let tone_rms = wav_rms(&wav);
    assert!(
        (4000.0..8000.0).contains(&tone_rms),
        "175 Hz tone at 0.25 FS rms {tone_rms}"
    );
    let _ = std::fs::remove_dir_all(&base2);
}

#[tokio::test]
async fn recording_captures_own_transmissions() {
    let base = std::env::temp_dir().join(format!("srs-rec-own-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let mut h = Harness::new(false).await;
    h.owner
        .as_mut()
        .unwrap()
        .set_recording_settings(srs_toc::RecordingSettings {
            enabled: true,
            disallowed_tone: false,
            mixdown: false,
            format: srs_toc::RecordingFormat::Wav,
            bitrate_kbps: 64,
            per_speaker: false,
            base_dir: base.to_string_lossy().into_owned(),
        });
    timeout(Duration::from_secs(3), async {
        loop {
            if h.status.borrow().recording_dir.is_some() {
                break;
            }
            h.status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    // No remote audio at all: only our own transmitted mic frames.
    h.press().await;
    h.feed(6).await;
    h.owner.as_mut().unwrap().release().unwrap();
    h.phase(Phase::Receiving).await;
    h.owner
        .as_mut()
        .unwrap()
        .set_recording_settings(srs_toc::RecordingSettings::default());
    timeout(Duration::from_secs(3), async {
        loop {
            if h.status.borrow().recording_dir.is_none() {
                break;
            }
            h.status.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    h.stop().await;
    let dir = std::fs::read_dir(&base)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let wav = dir.join("radio-1.wav");
    let bytes = std::fs::read(&wav).expect("own TX recorded to radio-1.wav");
    assert!(
        bytes.len() > 44 + 960,
        "own TX samples recorded: {}",
        bytes.len()
    );
    let peak = bytes[44..]
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
        .max()
        .unwrap();
    assert!(peak > 3000, "mic level present in recording: {peak}");
    let _ = std::fs::remove_dir_all(&base);
}
