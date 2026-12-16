use super::*;
use srs_protocol::voice::Modulation;
use tokio::time::timeout;

fn id() -> ClientId {
    ClientId::from_bytes(b"AAAAAAAAAAAAAAAAAAAAAA").unwrap()
}
fn authorization() -> Authorization {
    let mut auth = Authorization::disabled();
    auth.revision = 1;
    auth.channels[1] = Some(Channel {
        frequency: Frequency {
            hz: 251_000_000.0,
            modulation: Modulation::AM,
            encryption: 7,
        },
        unit_id: 100_000_001,
    });
    let mut radios = std::array::from_fn(|_| srs_core::ReceiveRadio::default());
    radios[1] = srs_core::ReceiveRadio {
        frequency_hz: 251_000_000.0,
        encryption_key: Some(7),
        modulation: Modulation::AM,
        ..srs_core::ReceiveRadio::default()
    };
    auth.receive = Some(std::sync::Arc::new(crate::receive::Policy {
        radios,
        unit: 100_000_001,
        strict: false,
        irl_tx: false,
        global: vec![],
        los_enabled: false,
        distance_enabled: false,
        irl_rx_interference: false,
        radio_effect_override: false,
        retransmit_node_limit: 0,
    }));
    auth
}
// Complete real UDP registration before pausing the clock for synthetic playout.
// Virtual-time auto-advance can otherwise beat OS socket readiness.
async fn registered() -> (
    VoiceConnection,
    UdpSocket,
    SocketAddr,
    watch::Sender<Authorization>,
    watch::Sender<bool>,
) {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let echo = tokio::spawn(async move {
        let mut bytes = [0; 65536];
        let (n, peer) = server.recv_from(&mut bytes).await.unwrap();
        assert_eq!(&bytes[..n], id().as_bytes());
        server.send_to(&bytes[..n], peer).await.unwrap();
        (server, peer)
    });
    let (auth, rx) = watch::channel(authorization());
    let (live, live_rx) = watch::channel(true);
    let connection = VoiceConnection::register(
        address,
        id(),
        rx,
        live_rx,
        Arc::new(AtomicU64::new(1)),
        1,
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    let (server, peer) = echo.await.unwrap();
    (connection, server, peer, auth, live)
}

#[tokio::test]
async fn transmit_requires_ptt_and_preserves_wire_identity_radio_and_sequence() {
    let (mut voice, server, _, _auth, _live) = registered().await;
    assert_eq!(
        voice.send_frame(&[1, 2]).await,
        Err(VoiceError::NotTransmitting)
    );
    assert_eq!(voice.press_ptt(0), Err(VoiceError::InvalidRadio));
    voice.press_ptt(1).unwrap();
    for sequence in 1..=2 {
        assert_eq!(voice.send_frame(&[1, 2]).await.unwrap(), sequence);
        let mut bytes = [0; 8192];
        let (n, _) = server.recv_from(&mut bytes).await.unwrap();
        let packet = VoicePacket::decode(&bytes[..n]).unwrap();
        assert_eq!(packet.packet_number, sequence);
        assert_eq!(packet.original_client_id, id());
        assert_eq!(packet.client_id, id());
        assert_eq!(packet.unit_id, 100_000_001);
        assert_eq!(packet.retransmission_count, 0);
        assert_eq!(packet.frequencies[0].hz, 251_000_000.0);
        assert_eq!(packet.frequencies[0].encryption, 7);
    }
    voice.release_ptt();
    assert!(!voice.is_transmitting());
    assert_eq!(
        voice.send_frame(&[1]).await,
        Err(VoiceError::NotTransmitting)
    );
}

#[tokio::test]
async fn authorization_changes_require_a_fresh_press_and_control_close_invalidates_immediately() {
    let (mut voice, _server, _, auth, live) = registered().await;
    voice.press_ptt(1).unwrap();
    let mut changed = authorization();
    changed.revision = 2;
    auth.send_replace(changed);
    assert!(!voice.is_transmitting());
    assert_eq!(
        voice.send_frame(&[1]).await,
        Err(VoiceError::NotTransmitting)
    );
    voice.press_ptt(1).unwrap();
    assert!(voice.is_transmitting());
    live.send_replace(false);
    assert!(!voice.is_transmitting());
    assert!(!voice.is_ready());
    assert_eq!(
        voice.send_frame(&[1]).await,
        Err(VoiceError::ControlDisconnected)
    );
    assert!(matches!(
        voice.next_event().await,
        Err(VoiceError::ControlDisconnected)
    ));
}

#[tokio::test]
async fn receive_is_cancel_safe_and_policy_notifications_release_ptt() {
    let (mut voice, _server, _, auth, _live) = registered().await;
    voice.press_ptt(1).unwrap();
    assert!(
        timeout(Duration::from_millis(20), voice.next_event())
            .await
            .is_err()
    );
    assert!(voice.is_ready());
    assert!(voice.is_transmitting());
    let mut disabled = Authorization::disabled();
    disabled.revision = 2;
    auth.send_replace(disabled);
    assert!(matches!(
        voice.next_event().await.unwrap(),
        VoiceEvent::AuthorizationChanged
    ));
    assert!(!voice.is_transmitting());
    assert_eq!(voice.press_ptt(1), Err(VoiceError::InvalidRadio));
}

#[tokio::test]
async fn keepalive_identity_and_datagram_bounds_are_checked_before_liveness() {
    let (mut voice, server, peer, _auth, _live) = registered().await;
    let old = voice.last_received;
    for bytes in [
        b"BBBBBBBBBBBBBBBBBBBBBB".to_vec(),
        vec![0; 4],
        vec![0; MAX_VOICE_DATAGRAM + 1],
    ] {
        server.send_to(&bytes, peer).await.unwrap();
        assert!(matches!(
            voice.next_event().await.unwrap(),
            VoiceEvent::Rejected
        ));
        assert_eq!(voice.last_received, old);
    }
    let packet = VoicePacket {
        audio: &[1, 2, 3],
        frequencies: vec![authorization().channels[1].unwrap().frequency],
        unit_id: 100_000_001,
        packet_number: 5,
        retransmission_count: 0,
        original_client_id: id(),
        client_id: id(),
    };
    server
        .send_to(&packet.encode().unwrap(), peer)
        .await
        .unwrap();
    let VoiceEvent::Voice(frame) = voice.next_event().await.unwrap() else {
        panic!("expected voice")
    };
    assert_eq!(frame.audio, [1, 2, 3]);
    assert_eq!(frame.packet_number, 5);
    assert!(voice.last_received >= old);
}

#[tokio::test]
async fn keepalive_and_timeout_follow_upstream_intervals() {
    let (mut voice, server, _, _auth, _live) = registered().await;
    tokio::time::pause();
    tokio::time::advance(KEEPALIVE_INTERVAL).await;
    tokio::time::resume();
    let echo = tokio::spawn(async move {
        let mut bytes = [0; 22];
        let (n, peer) = server.recv_from(&mut bytes).await.unwrap();
        assert_eq!(n, 22);
        assert_eq!(&bytes, id().as_bytes());
        server.send_to(&bytes, peer).await.unwrap();
    });
    assert!(matches!(
        voice.next_event().await.unwrap(),
        VoiceEvent::Keepalive
    ));
    echo.await.unwrap();
    voice.press_ptt(1).unwrap();
    tokio::time::pause();
    tokio::time::advance(VOICE_TIMEOUT).await;
    tokio::time::resume();
    assert!(!voice.is_ready());
    assert!(!voice.is_transmitting());
    assert!(matches!(voice.next_event().await, Err(VoiceError::Timeout)));
}

#[tokio::test]
async fn registration_requires_matching_echo_and_cannot_be_kept_alive_by_junk() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let echo = tokio::spawn(async move {
        let mut bytes = [0; 22];
        let (_, peer) = server.recv_from(&mut bytes).await.unwrap();
        server
            .send_to(b"BBBBBBBBBBBBBBBBBBBBBB", peer)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    let (_auth, rx) = watch::channel(authorization());
    let (_live, live_rx) = watch::channel(true);
    assert!(matches!(
        VoiceConnection::register(
            address,
            id(),
            rx,
            live_rx,
            Arc::new(AtomicU64::new(1)),
            1,
            Duration::from_millis(100)
        )
        .await,
        Err(VoiceError::Timeout)
    ));
    echo.await.unwrap();
}

#[tokio::test]
async fn invalid_audio_and_sequence_exhaustion_release_ptt() {
    let (mut voice, _server, _, _auth, _live) = registered().await;
    for bytes in [vec![], vec![0; MAX_AUDIO_BYTES + 1]] {
        voice.press_ptt(1).unwrap();
        assert_eq!(
            voice.send_frame(&bytes).await,
            Err(VoiceError::InvalidAudio)
        );
        assert!(!voice.is_transmitting());
    }
    voice.sequence = u64::MAX;
    voice.press_ptt(1).unwrap();
    assert_eq!(
        voice.send_frame(&[1]).await,
        Err(VoiceError::SequenceExhausted)
    );
    assert!(!voice.is_transmitting());
}

#[tokio::test]
async fn registration_retries_after_a_lost_initial_keepalive() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let echo = tokio::spawn(async move {
        let mut bytes = [0; 22];
        server.recv_from(&mut bytes).await.unwrap(); // Deliberately drop first ping.
        let (n, peer) = server.recv_from(&mut bytes).await.unwrap();
        assert_eq!(n, 22);
        server.send_to(&bytes, peer).await.unwrap();
    });
    let (_auth, rx) = watch::channel(authorization());
    let (_live, live_rx) = watch::channel(true);
    let voice = VoiceConnection::register(
        address,
        id(),
        rx,
        live_rx,
        Arc::new(AtomicU64::new(1)),
        1,
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert!(voice.is_ready());
    assert!(!voice.is_transmitting());
    echo.await.unwrap();
}

fn audio_packet(voice: &VoiceConnection, sequence: u64) -> ReceivedVoice {
    let mut encoder = srs_audio::Encoder::new().unwrap();
    let pcm = std::array::from_fn(|i| {
        (12000.0 * (std::f64::consts::TAU * 700.0 * i as f64 / 16000.0).sin()) as i16
    });
    let mut bytes = [0; srs_audio::MAX_OPUS_BYTES];
    let len = encoder.encode(&pcm, &mut bytes).unwrap();
    ReceivedVoice {
        generation: voice.authorization.borrow().revision,
        receiver: voice.id,
        audio: bytes[..len].to_vec(),
        frequencies: vec![Frequency {
            hz: 251_000_000.0,
            modulation: Modulation::AM,
            encryption: 7,
        }],
        unit_id: 100_000_001,
        packet_number: sequence,
        retransmission_count: 0,
        original_client_id: ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap(),
        client_id: ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap(),
        received_at: Instant::now(),
    }
}
fn update_policy(
    auth: &watch::Sender<Authorization>,
    change: impl FnOnce(&mut crate::receive::Policy),
) {
    auth.send_modify(|auth| {
        auth.revision += 1;
        change(std::sync::Arc::make_mut(auth.receive.as_mut().unwrap()));
    });
}

#[tokio::test]
async fn receive_gate_queues_wrong_keys_as_noise_and_allows_guard() {
    use crate::receive::QueueOutcome;
    let (mut voice, _server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 1);
    packet.frequencies[0].encryption = 8;
    // Wrong key no longer drops the frame: it queues to play as noise
    // (audibility covered by the dedicated noise test below).
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    packet.frequencies[0].encryption = 0;
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized | QueueOutcome::Duplicate
    ));
    update_policy(&auth, |p| p.strict = true);
    packet.generation = auth.borrow().revision;
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    packet.frequencies[0].encryption = 7;
    packet.frequencies[0].modulation = Modulation::FM;
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Ineligible
    );
    update_policy(&auth, |p| {
        p.radios[1].frequency_hz = 305_000_000.0;
        p.radios[1].guard_hz = 251_000_000.0;
    });
    packet.generation = auth.borrow().revision;
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    let frame = voice.poll_audio(&mut pcm).unwrap().unwrap();
    assert!(frame.secondary);
    assert_eq!(frame.radio, 1);
    assert!(pcm.iter().any(|&x| x != 0));
}

#[tokio::test]
async fn receive_priority_scoring_prefers_selected_then_audible_radio() {
    use crate::receive::{DEFAULT_MONITOR, QueueOutcome, RadioLevel};
    let (mut voice, _server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    update_policy(&auth, |p| {
        p.radios[2] = srs_core::ReceiveRadio {
            frequency_hz: 252_000_000.0,
            encryption_key: Some(7),
            modulation: Modulation::AM,
            ..srs_core::ReceiveRadio::default()
        };
    });
    let segment = |hz| Frequency {
        hz,
        modulation: Modulation::AM,
        encryption: 7,
    };
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    // Both segments decryptable and audible; selected radio 1 (score
    // 16+8+4) beats radio 2 (16+4) despite arriving second in the packet.
    let mut packet = audio_packet(&voice, 1);
    packet.frequencies = vec![segment(252_000_000.0), segment(251_000_000.0)];
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    tokio::time::advance(Duration::from_millis(80)).await;
    assert_eq!(voice.poll_audio(&mut pcm).unwrap().unwrap().radio, 1);
    // Volume bit: no candidate is selected, radio 1 is muted, so radio 2
    // (16+4) beats radio 1 (16) despite arriving second.
    voice.set_selected(9);
    let mut levels = DEFAULT_MONITOR;
    levels[1] = RadioLevel::new(100, true).unwrap();
    voice.set_monitor(levels);
    let mut packet = audio_packet(&voice, 2);
    packet.frequencies = vec![segment(251_000_000.0), segment(252_000_000.0)];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    assert_eq!(voice.poll_audio(&mut pcm).unwrap().unwrap().radio, 2);
    // Equal scores keep packet order: radio 2's segment comes first.
    voice.set_monitor(DEFAULT_MONITOR);
    let mut packet = audio_packet(&voice, 3);
    packet.frequencies = vec![segment(252_000_000.0), segment(251_000_000.0)];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    assert_eq!(voice.poll_audio(&mut pcm).unwrap().unwrap().radio, 2);
    // Out-of-range selections are ignored, keeping the previous slot.
    voice.set_selected(1);
    voice.set_selected(99);
    let mut packet = audio_packet(&voice, 4);
    packet.frequencies = vec![segment(252_000_000.0), segment(251_000_000.0)];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    assert_eq!(voice.poll_audio(&mut pcm).unwrap().unwrap().radio, 1);
}

#[tokio::test]
async fn wrong_key_plays_noise_and_clear_segment_wins_priority() {
    use crate::receive::QueueOutcome;
    let (mut voice, _server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    update_policy(&auth, |p| {
        p.radios[2] = srs_core::ReceiveRadio {
            frequency_hz: 252_000_000.0,
            encryption_key: Some(7),
            modulation: Modulation::AM,
            ..srs_core::ReceiveRadio::default()
        };
    });
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    let rms = |samples: &[i16]| {
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    };
    // Wrong key on radio 1 (the default selected radio): queues and
    // plays as bounded static, never as the clear 700 Hz voice.
    let mut packet = audio_packet(&voice, 1);
    packet.frequencies[0].encryption = 8;
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    tokio::time::advance(Duration::from_millis(80)).await;
    let frame = voice.poll_audio(&mut pcm).unwrap().unwrap();
    assert_eq!(frame.radio, 1);
    let noise_rms = rms(&pcm);
    assert!(
        (1200.0..3800.0).contains(&noise_rms),
        "noise rms {noise_rms} within uniform ±4096 expectation"
    );
    assert!(pcm.iter().all(|s| s.unsigned_abs() <= 4096));
    let crossings = pcm.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
    assert!(
        crossings > 300,
        "static crosses zero far more often than the 700 Hz voice: {crossings}"
    );
    // A clear segment on radio 2 (decryptable +16) outranks the
    // wrong-key segment on the selected radio 1 (8+4): voice plays.
    let mut packet = audio_packet(&voice, 2);
    packet.frequencies = vec![
        Frequency {
            hz: 251_000_000.0,
            modulation: Modulation::AM,
            encryption: 8,
        },
        Frequency {
            hz: 252_000_000.0,
            modulation: Modulation::AM,
            encryption: 7,
        },
    ];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    let frame = voice.poll_audio(&mut pcm).unwrap().unwrap();
    assert_eq!(frame.radio, 2);
    assert!(
        rms(&pcm) > 5000.0,
        "clear voice rms {} should dwarf noise",
        rms(&pcm)
    );
    // Strict mode does not change this: an unencrypted sender on a
    // keyed radio is still matched and plays as noise.
    update_policy(&auth, |p| p.strict = true);
    let mut packet = audio_packet(&voice, 3);
    packet.frequencies[0].encryption = 0;
    packet.generation = auth.borrow().revision;
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
}

#[tokio::test]
async fn irl_interference_duplicates_am_and_captures_fm() {
    use crate::receive::QueueOutcome;
    let (mut voice, _server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    let rms = |samples: &[i16]| {
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    };
    let segment = |hz, modulation| Frequency {
        hz,
        modulation,
        encryption: 7,
    };
    update_policy(&auth, |p| {
        p.radios[2] = srs_core::ReceiveRadio {
            frequency_hz: 252_000_000.0,
            encryption_key: Some(7),
            modulation: Modulation::AM,
            ..srs_core::ReceiveRadio::default()
        };
        p.irl_rx_interference = true;
    });
    // AM duplication: both matched segments play, doubling level.
    let mut packet = audio_packet(&voice, 1);
    packet.frequencies = vec![
        segment(251_000_000.0, Modulation::AM),
        segment(252_000_000.0, Modulation::AM),
    ];
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    tokio::time::advance(Duration::from_millis(80)).await;
    let mix = voice.poll_mix(&mut pcm).unwrap();
    assert_eq!(mix.speakers, 1, "one sender frame");
    assert_eq!(mix.audible_speakers, 2, "both AM segments audible");
    assert_ne!(mix.received_radios & (1 << 1), 0);
    assert_ne!(mix.received_radios & (1 << 2), 0);
    let duplicated_rms = rms(&pcm);
    // Interference off: only the priority winner plays (radio 1,
    // the selected radio), at single level.
    update_policy(&auth, |p| p.irl_rx_interference = false);
    let mut packet = audio_packet(&voice, 2);
    packet.frequencies = vec![
        segment(251_000_000.0, Modulation::AM),
        segment(252_000_000.0, Modulation::AM),
    ];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    let mix = voice.poll_mix(&mut pcm).unwrap();
    assert_eq!(mix.audible_speakers, 1);
    assert_eq!(mix.received_radios, 1 << 1);
    let single_rms = rms(&pcm);
    assert!(
        duplicated_rms > single_rms * 1.7,
        "duplicated {duplicated_rms} vs single {single_rms}"
    );
    // FM capture: with interference on, two FM segments collapse to
    // the captured one (equal powers → first in priority order,
    // radio 2 here since neither is the selected radio).
    update_policy(&auth, |p| {
        p.irl_rx_interference = true;
        p.radios[2].modulation = Modulation::FM;
        p.radios[3] = srs_core::ReceiveRadio {
            frequency_hz: 253_000_000.0,
            encryption_key: Some(7),
            modulation: Modulation::FM,
            ..srs_core::ReceiveRadio::default()
        };
    });
    let mut packet = audio_packet(&voice, 3);
    packet.frequencies = vec![
        segment(252_000_000.0, Modulation::FM),
        segment(253_000_000.0, Modulation::FM),
    ];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    let mix = voice.poll_mix(&mut pcm).unwrap();
    assert_eq!(mix.audible_speakers, 1, "FM capture collapses the pool");
    assert_ne!(mix.received_radios & (1 << 2), 0, "captured radio 2");
    assert_eq!(mix.received_radios & (1 << 3), 0, "radio 3 suppressed");
    // Mixed pool: the AM segment always mixes alongside the capture.
    let mut packet = audio_packet(&voice, 4);
    packet.frequencies = vec![
        segment(252_000_000.0, Modulation::FM),
        segment(251_000_000.0, Modulation::AM),
        segment(253_000_000.0, Modulation::FM),
    ];
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    let mix = voice.poll_mix(&mut pcm).unwrap();
    assert_eq!(mix.audible_speakers, 2, "AM segment plus FM capture");
    assert_ne!(mix.received_radios & (1 << 1), 0, "AM radio 1 mixes");
    assert_ne!(mix.received_radios & (1 << 2), 0, "captured FM radio 2");
    assert_eq!(
        mix.received_radios & (1 << 3),
        0,
        "radio 3 still captured out"
    );
}

#[tokio::test]
async fn retransmit_relay_reemits_on_other_retransmit_radios() {
    use crate::receive::QueueOutcome;
    let (mut voice, server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    let speaker_b = ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap();
    update_policy(&auth, |p| {
        p.retransmit_node_limit = 3;
        p.radios[1].retransmit = true;
        p.radios[2] = srs_core::ReceiveRadio {
            frequency_hz: 252_000_000.0,
            encryption_key: Some(7),
            modulation: Modulation::AM,
            retransmit: true,
            ..srs_core::ReceiveRadio::default()
        };
    });
    // Decryptable packet on retransmit radio 1 relays onto radio 2:
    // same audio/number/original sender, own client id, hop +1.
    let packet = audio_packet(&voice, 1);
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    let relay = voice.take_relay().expect("relay built");
    let decoded = srs_protocol::voice::VoicePacket::decode(&relay).unwrap();
    assert_eq!(decoded.frequencies.len(), 1);
    assert_eq!(decoded.frequencies[0].hz, 252_000_000.0);
    assert_eq!(decoded.frequencies[0].modulation, Modulation::AM);
    assert_eq!(decoded.frequencies[0].encryption, 7);
    assert_eq!(decoded.packet_number, 1);
    assert_eq!(decoded.retransmission_count, 1);
    assert_eq!(decoded.original_client_id, speaker_b);
    assert_eq!(decoded.client_id, voice.id);
    assert_eq!(decoded.audio, packet.audio.as_slice());
    assert!(voice.take_relay().is_none(), "relay taken once");
    // The async sender delivers it to the bound server socket.
    voice.send_relay(&relay).await;
    let mut buf = [0u8; 8192];
    let (n, _) = timeout(Duration::from_secs(10), server.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let sent = srs_protocol::voice::VoicePacket::decode(&buf[..n]).unwrap();
    assert_eq!(sent.client_id, voice.id);
    assert_eq!(sent.retransmission_count, 1);
    // Hop limit: count 4 > limit 3 never relays (audio still queues).
    let mut packet = audio_packet(&voice, 2);
    packet.retransmission_count = 4;
    voice.buffer_voice(&packet).unwrap();
    assert!(voice.take_relay().is_none(), "past hop limit");
    // Own packets never relay.
    let mut packet = audio_packet(&voice, 3);
    packet.client_id = voice.id;
    voice.buffer_voice(&packet).unwrap();
    assert!(voice.take_relay().is_none(), "own packet");
    // Receiving radio without the retransmit role never relays.
    update_policy(&auth, |p| p.radios[1].retransmit = false);
    let packet = audio_packet(&voice, 4);
    voice.buffer_voice(&packet).unwrap();
    assert!(voice.take_relay().is_none(), "receiver not a relay radio");
    // Wrong-key reception never relays (decryptable gate).
    update_policy(&auth, |p| p.radios[1].retransmit = true);
    let mut packet = audio_packet(&voice, 5);
    packet.frequencies[0].encryption = 8;
    voice.buffer_voice(&packet).unwrap();
    assert!(voice.take_relay().is_none(), "undecryptable");
    // Guard (secondary) reception never relays.
    update_policy(&auth, |p| {
        p.radios[1].frequency_hz = 305_000_000.0;
        p.radios[1].guard_hz = 251_000_000.0;
    });
    let packet = audio_packet(&voice, 6);
    voice.buffer_voice(&packet).unwrap();
    assert!(voice.take_relay().is_none(), "secondary reception");
}

#[tokio::test]
async fn simultaneous_press_sends_one_packet_on_all_slots() {
    let (mut voice, server, _peer, auth, _live) = registered().await;
    auth.send_modify(|auth| {
        auth.revision += 1;
        auth.channels[2] = Some(Channel {
            frequency: Frequency {
                hz: 252_000_000.0,
                modulation: Modulation::AM,
                encryption: 7,
            },
            unit_id: 100_000_001,
        });
        let policy = std::sync::Arc::make_mut(auth.receive.as_mut().unwrap());
        policy.radios[2] = srs_core::ReceiveRadio {
            frequency_hz: 252_000_000.0,
            encryption_key: Some(7),
            modulation: Modulation::AM,
            simul: true,
            ..srs_core::ReceiveRadio::default()
        };
    });
    // Toggle off: selected only. On: selected + simul members.
    assert_eq!(voice.transmit_slots(1, false), vec![1]);
    assert_eq!(voice.transmit_slots(1, true), vec![1, 2]);
    voice
        .press_ptt_many(&voice.transmit_slots(1, true))
        .unwrap();
    assert!(voice.is_transmitting());
    assert_eq!(voice.transmitting_radio(), Some(1), "primary is selected");
    voice.send_frame(&[1, 2]).await.unwrap();
    let mut bytes = [0; 8192];
    let (n, _) = server.recv_from(&mut bytes).await.unwrap();
    let packet = VoicePacket::decode(&bytes[..n]).unwrap();
    assert_eq!(packet.frequencies.len(), 2, "one packet, two segments");
    assert_eq!(packet.frequencies[0].hz, 251_000_000.0);
    assert_eq!(packet.frequencies[1].hz, 252_000_000.0);
    // Receive-only selected radio drops out; simul members remain.
    auth.send_modify(|auth| {
        auth.revision += 1;
        let policy = std::sync::Arc::make_mut(auth.receive.as_mut().unwrap());
        policy.radios[1].rx_only = true;
    });
    assert_eq!(voice.transmit_slots(1, true), vec![2]);
    // Duplicates collapse; release clears everything.
    voice.press_ptt_many(&[2, 2]).unwrap();
    assert_eq!(voice.transmitting_radio(), Some(2));
    voice.release_ptt();
    assert!(!voice.is_transmitting());
    assert_eq!(voice.transmitting_radio(), None);
}

#[tokio::test]
async fn los_and_distance_gate_and_scale_matched_audio() {
    use crate::receive::{LosEntry, LosState, QueueOutcome};
    let (mut voice, _server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    let speaker = ClientId::from_bytes(b"BBBBBBBBBBBBBBBBBBBBBB").unwrap();
    let own = [51.0, 0.001, 0.0];
    let peer_pos = [51.001, 0.002, 0.0];
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    let rms = |samples: &[i16]| {
        (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
    };
    // LOS on: unknown speaker (no entry) is excluded, upstream-style.
    update_policy(&auth, |p| p.los_enabled = true);
    let mut packet = audio_packet(&voice, 1);
    packet.generation = auth.borrow().revision;
    voice.set_los_state(LosState {
        own: Some(own),
        speakers: vec![],
    });
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Ineligible
    );
    // Known speaker without a valid position passes clear.
    voice.set_los_state(LosState {
        own: Some(own),
        speakers: vec![(
            speaker,
            LosEntry {
                position: None,
                los: 0.0,
            },
        )],
    });
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    tokio::time::advance(Duration::from_millis(80)).await;
    voice.poll_audio(&mut pcm).unwrap();
    assert!(
        rms(&pcm) > 5000.0,
        "clear voice at full gain: {}",
        rms(&pcm)
    );
    // Total LOS loss excludes the packet.
    voice.set_los_state(LosState {
        own: Some(own),
        speakers: vec![(
            speaker,
            LosEntry {
                position: Some(peer_pos),
                los: 1.0,
            },
        )],
    });
    let packet = audio_packet(&voice, 2);
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Ineligible
    );
    // Half LOS loss queues and scales the clear voice by ~0.5.
    voice.set_los_state(LosState {
        own: Some(own),
        speakers: vec![(
            speaker,
            LosEntry {
                position: Some(peer_pos),
                los: 0.5,
            },
        )],
    });
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    tokio::time::advance(Duration::from_millis(80)).await;
    voice.poll_audio(&mut pcm).unwrap();
    let halved = rms(&pcm);
    assert!(
        (3000.0..5500.0).contains(&halved),
        "half-loss rms {halved} vs clear ~8485"
    );
    // Distance on (LOS off): beyond Friis range at 251 MHz excludes.
    update_policy(&auth, |p| {
        p.los_enabled = false;
        p.distance_enabled = true;
    });
    voice.set_los_state(LosState {
        own: Some(own),
        speakers: vec![(
            speaker,
            LosEntry {
                position: Some([55.0, 5.0, 0.0]),
                los: 0.0,
            },
        )],
    });
    let mut packet = audio_packet(&voice, 3);
    packet.generation = auth.borrow().revision;
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Ineligible
    );
    // In range: queues (strength < 1), near-max range scales down only
    // past 85% strength, so a nearby peer stays essentially clear.
    voice.set_los_state(LosState {
        own: Some(own),
        speakers: vec![(
            speaker,
            LosEntry {
                position: Some(peer_pos),
                los: 0.0,
            },
        )],
    });
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
}

#[tokio::test]
async fn radio_effects_wet_chain_and_cvsd_change_playout() {
    use crate::receive::{QueueOutcome, RadioEffects};
    let (mut voice, _server, _peer, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    // Dry reference frame.
    voice.buffer_voice(&audio_packet(&voice, 1)).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    voice.poll_audio(&mut pcm).unwrap();
    let dry = pcm.to_vec();
    // Full wet amount with the Default preset alters samples.
    voice.set_radio_effects(RadioEffects {
        amount: 100,
        encryption: true,
    });
    voice.buffer_voice(&audio_packet(&voice, 2)).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    voice.poll_audio(&mut pcm).unwrap();
    assert_ne!(pcm.to_vec(), dry, "wet chain must alter playout");
    let wet_rms =
        (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
    assert!((3000.0..16000.0).contains(&wet_rms), "wet rms {wet_rms}");
    let wet = pcm.to_vec();
    // Encrypted frame (key 7 matches the tuned radio) engages CVSD
    // instead of the model chain: still clearly tracks (loud).
    let packet = audio_packet(&voice, 3);
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        QueueOutcome::Queued | QueueOutcome::Resynchronized
    ));
    tokio::time::advance(Duration::from_millis(80)).await;
    voice.poll_audio(&mut pcm).unwrap();
    let cvsd_rms =
        (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
    assert!(cvsd_rms > 3000.0, "CVSD track loud enough: {cvsd_rms}");
    assert_ne!(pcm.to_vec(), wet, "CVSD chain differs from model chain");
    // Amount 0 bypasses again (decoder state evolves per frame, so
    // compare loudness/shape rather than exact samples).
    voice.set_radio_effects(RadioEffects::default());
    voice.buffer_voice(&audio_packet(&voice, 4)).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    voice.poll_audio(&mut pcm).unwrap();
    let bypass_rms =
        (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
    assert!(
        (6000.0..10000.0).contains(&bypass_rms),
        "dry voice rms {bypass_rms} near the 700 Hz sine level"
    );
}

#[tokio::test]
async fn tune_and_control_revocation_clear_queued_audio_before_playout() {
    let (mut voice, _server, _peer, auth, live) = registered().await;
    tokio::time::pause();
    let packet = audio_packet(&voice, 1);
    voice.buffer_voice(&packet).unwrap();
    update_policy(&auth, |p| p.radios[1].frequency_hz = 305_000_000.0);
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Stale
    );
    tokio::time::advance(Duration::from_millis(80)).await;
    let mut pcm = [99; srs_audio::OUTPUT_SAMPLES];
    assert!(voice.poll_audio(&mut pcm).unwrap().is_none());
    assert!(pcm.iter().all(|&x| x == 0));
    update_policy(&auth, |p| p.radios[1].frequency_hz = 251_000_000.0);
    voice.buffer_voice(&audio_packet(&voice, 2)).unwrap();
    live.send_replace(false);
    assert_eq!(
        voice.poll_audio(&mut pcm),
        Err(VoiceError::ControlDisconnected)
    );
    assert!(pcm.iter().all(|&x| x == 0));
}

#[tokio::test]
async fn transmit_blocking_rechecks_backlog_and_global_exception() {
    let (mut voice, _server, _peer, auth, _live) = registered().await;
    tokio::time::pause();
    update_policy(&auth, |p| p.irl_tx = true);
    voice.buffer_voice(&audio_packet(&voice, 1)).unwrap();
    voice.press_ptt(1).unwrap();
    voice.release_ptt();
    assert_eq!(voice.audio_deadline().unwrap(), None);
    voice.press_ptt(1).unwrap();
    assert_eq!(
        voice.buffer_voice(&audio_packet(&voice, 2)).unwrap(),
        crate::receive::QueueOutcome::Ineligible
    );
    update_policy(&auth, |p| p.global.push(251_000_000.0));
    voice.press_ptt(1).unwrap();
    assert!(matches!(
        voice.buffer_voice(&audio_packet(&voice, 3)).unwrap(),
        crate::receive::QueueOutcome::Queued | crate::receive::QueueOutcome::Resynchronized
    ));
    // Client global matching is exact, unlike the frequency tolerance.
    let mut packet = audio_packet(&voice, 4);
    packet.frequencies[0].hz += 1.0;
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Ineligible
    );
}

#[tokio::test]
async fn duplicate_relays_decode_once_and_delayed_handoff_is_discarded() {
    let (mut voice, _server, _peer, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 10);
    voice.buffer_voice(&packet).unwrap();
    packet.client_id = ClientId::from_bytes(b"CCCCCCCCCCCCCCCCCCCCCC").unwrap();
    packet.retransmission_count = 1;
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Duplicate
    );
    tokio::time::advance(Duration::from_millis(80)).await;
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    assert_eq!(
        voice.poll_audio(&mut pcm).unwrap().unwrap().packet_number,
        10
    );
    assert!(voice.poll_audio(&mut pcm).unwrap().is_none());
    tokio::time::advance(Duration::from_millis(40)).await;
    packet.packet_number = 11;
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Stale
    );
}

#[tokio::test]
async fn speaker_capacity_rejects_newcomers_until_an_idle_slot_is_available() {
    let (mut voice, _server, _peer, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 1);
    for i in 0..crate::receive::MAX_SPEAKERS {
        let mut id = [b'A'; 22];
        id[0] += i as u8;
        packet.original_client_id = ClientId::from_bytes(&id).unwrap();
        assert!(matches!(
            voice.buffer_voice(&packet).unwrap(),
            crate::receive::QueueOutcome::Queued | crate::receive::QueueOutcome::Resynchronized
        ));
    }
    packet.original_client_id = ClientId::from_bytes(b"ZZZZZZZZZZZZZZZZZZZZZZ").unwrap();
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Capacity
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    packet.received_at = Instant::now();
    assert!(matches!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Queued | crate::receive::QueueOutcome::Resynchronized
    ));
}

#[tokio::test]
async fn voice_timeout_and_close_never_return_queued_audio() {
    let (mut voice, _server, _peer, _auth, _live) = registered().await;
    tokio::time::pause();
    voice.buffer_voice(&audio_packet(&voice, 1)).unwrap();
    tokio::time::advance(VOICE_TIMEOUT).await;
    let mut pcm = [99; srs_audio::OUTPUT_SAMPLES];
    assert_eq!(voice.poll_audio(&mut pcm), Err(VoiceError::Timeout));
    assert!(pcm.iter().all(|&x| x == 0));
    voice.close();
    assert_eq!(voice.audio_deadline(), Err(VoiceError::NotReady));
}

#[tokio::test]
async fn peer_disconnect_allows_sequence_restart_without_releasing_local_ptt() {
    let (mut voice, _server, _peer, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 1_000);
    voice.press_ptt(1).unwrap();
    voice.buffer_voice(&packet).unwrap();
    voice.forget_speaker(packet.original_client_id);
    assert!(voice.is_transmitting());
    assert!(voice.audio_deadline().unwrap().is_none());
    packet.packet_number = 1;
    assert_eq!(
        voice.buffer_voice(&packet).unwrap(),
        crate::receive::QueueOutcome::Queued
    );
}

#[tokio::test]
async fn mono_mix_sums_due_speakers_once_saturates_and_revokes_backlog() {
    let (mut voice, _server, _, auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 1);
    let mut decoder = srs_audio::Decoder::new().unwrap();
    let mut single = [0; srs_audio::OUTPUT_SAMPLES];
    decoder.decode(&packet.audio, &mut single).unwrap();
    for speaker in b'B'..=b'E' {
        packet.original_client_id = ClientId::from_bytes(&[speaker; 22]).unwrap();
        voice.buffer_voice(&packet).unwrap();
    }
    let mut output = [1; srs_audio::OUTPUT_SAMPLES];
    assert_eq!(voice.poll_mix(&mut output).unwrap().speakers, 0);
    assert!(output.iter().all(|x| *x == 0));
    tokio::time::advance(Duration::from_millis(80)).await;
    let mix = voice.poll_mix(&mut output).unwrap();
    assert_eq!(mix.speakers, 4);
    assert!(mix.clipped_samples > 0);
    for (actual, sample) in output.iter().zip(single) {
        assert_eq!(
            *actual,
            (i32::from(sample) * 4).clamp(i16::MIN as i32, i16::MAX as i32) as i16
        );
    }
    assert_eq!(voice.poll_mix(&mut output).unwrap().speakers, 0);
    update_policy(&auth, |p| p.radios[1].frequency_hz = 252e6);
    tokio::time::advance(Duration::from_millis(40)).await;
    assert_eq!(voice.poll_mix(&mut output).unwrap().speakers, 0);
    assert!(output.iter().all(|x| *x == 0));
}

#[tokio::test]
async fn mix_reports_last_speaker_radio_and_frequency() {
    use crate::receive::SpeakerTransmission;
    let (mut voice, _server, _, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 1);
    packet.original_client_id = ClientId::from_bytes(b"GGGGGGGGGGGGGGGGGGGGGG").unwrap();
    voice.buffer_voice(&packet).unwrap();
    let mut output = [0; srs_audio::OUTPUT_SAMPLES];
    assert_eq!(voice.poll_mix(&mut output).unwrap().last_speaker, None);
    tokio::time::advance(Duration::from_millis(80)).await;
    let mix = voice.poll_mix(&mut output).unwrap();
    assert_eq!(
        mix.last_speaker,
        Some(SpeakerTransmission {
            speaker: packet.original_client_id,
            radio: 1,
            frequency_hz: 251e6,
        })
    );
    // A concealed (PLC) tail frame does not replace the decoded speaker.
    tokio::time::advance(Duration::from_millis(40)).await;
    let mix = voice.poll_mix(&mut output).unwrap();
    assert_eq!(mix.speakers, 1);
    assert_eq!(mix.last_speaker, None);
}

#[tokio::test]
async fn receive_levels_scale_each_radio_and_mute_keeps_decoders_and_rx_current() {
    use crate::receive::{DEFAULT_MONITOR, RadioLevel};
    let (mut voice, _server, _, auth, _live) = registered().await;
    tokio::time::pause();
    update_policy(&auth, |p| {
        p.radios[2] = p.radios[1].clone();
        p.radios[2].frequency_hz = 252e6;
    });
    let mut levels = DEFAULT_MONITOR;
    assert_eq!(RadioLevel::new(101, false), None);
    levels[1] = RadioLevel::new(50, false).unwrap();
    levels[2] = RadioLevel::new(25, false).unwrap();
    voice.set_monitor(levels);
    voice.press_ptt(1).unwrap();
    let mut decoder = srs_audio::Decoder::new().unwrap();
    let mut expected = [0; srs_audio::OUTPUT_SAMPLES];
    let mut output = [0; srs_audio::OUTPUT_SAMPLES];
    for sequence in 1..=3 {
        for (speaker, hz) in [(b'B', 251e6), (b'C', 252e6)] {
            let mut packet = audio_packet(&voice, sequence);
            packet.original_client_id = ClientId::from_bytes(&[speaker; 22]).unwrap();
            packet.frequencies[0].hz = hz;
            assert_eq!(
                voice.buffer_voice(&packet).unwrap(),
                crate::receive::QueueOutcome::Queued
            );
            assert_eq!(
                voice.buffer_voice(&packet).unwrap(),
                crate::receive::QueueOutcome::Duplicate
            );
            if speaker == b'B' {
                decoder.decode(&packet.audio, &mut expected).unwrap();
            }
        }
        if sequence == 2 {
            levels[1] = RadioLevel::new(50, true).unwrap();
            levels[2] = RadioLevel::new(25, true).unwrap();
            voice.set_monitor(levels); // Applies to frames that are already queued.
        } else if sequence == 3 {
            levels[1] = RadioLevel::FULL;
            levels[2] = RadioLevel::new(0, false).unwrap();
            voice.set_monitor(levels);
        }
        tokio::time::advance(Duration::from_millis(if sequence == 1 { 80 } else { 40 })).await;
        let mix = voice.poll_mix(&mut output).unwrap();
        assert_eq!(
            mix.speakers, 2,
            "one decode per original speaker despite relays"
        );
        assert_eq!(mix.received_radios, (1 << 1) | (1 << 2));
        assert_eq!(
            mix.audible_speakers,
            match sequence {
                1 => 2,
                2 => 0,
                _ => 1,
            }
        );
        // Seq3 unmutes radio1 FULL: smoothed gain ramps 0 -> 50 this frame.
        let gain = match sequence {
            1 => 75,
            2 => 0,
            _ => 50,
        };
        for (actual, sample) in output.iter().zip(expected) {
            assert_eq!(*actual, (i32::from(sample) * gain / 100) as i16);
        }
        assert!(
            voice.is_transmitting(),
            "local receive controls must not alter TX authorization"
        );
    }
    tokio::time::advance(Duration::from_millis(40)).await;
    assert_eq!(
        voice.poll_mix(&mut output).unwrap().received_radios,
        0,
        "PLC must not invent new RX activity"
    );
}

#[tokio::test]
async fn single_speaker_playout_applies_local_gain_and_keeps_muted_metadata() {
    use crate::receive::{DEFAULT_MONITOR, RadioLevel};
    let (mut voice, _server, _, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut levels = DEFAULT_MONITOR;
    levels[1] = RadioLevel::new(25, false).unwrap();
    voice.set_monitor(levels);
    let packet = audio_packet(&voice, 1);
    let mut expected = [0; srs_audio::OUTPUT_SAMPLES];
    srs_audio::Decoder::new()
        .unwrap()
        .decode(&packet.audio, &mut expected)
        .unwrap();
    voice.buffer_voice(&packet).unwrap();
    tokio::time::advance(Duration::from_millis(80)).await;
    let mut pcm = [0; srs_audio::OUTPUT_SAMPLES];
    assert_eq!(voice.poll_audio(&mut pcm).unwrap().unwrap().radio, 1);
    for (actual, sample) in pcm.iter().zip(expected) {
        assert_eq!(*actual, (i32::from(sample) / 4) as i16);
    }
    voice.buffer_voice(&audio_packet(&voice, 2)).unwrap();
    levels[1] = RadioLevel::new(25, true).unwrap();
    voice.set_monitor(levels);
    tokio::time::advance(Duration::from_millis(40)).await;
    let frame = voice.poll_audio(&mut pcm).unwrap().unwrap();
    assert_eq!(frame.radio, 1);
    assert_eq!(frame.packet_number, 2);
    assert_eq!(frame.kind, srs_audio::jitter::FrameKind::Decoded);
    assert!(pcm.iter().all(|sample| *sample == 0));
}

#[tokio::test]
async fn stereo_routes_once_per_speaker_and_mono_preserves_all_radios() {
    use crate::receive::{DEFAULT_MONITOR, QueueOutcome, RadioLevel};
    let (mut voice, _server, _, auth, _live) = registered().await;
    tokio::time::pause();
    update_policy(&auth, |p| {
        p.radios[2] = p.radios[1].clone();
        p.radios[2].frequency_hz = 252e6;
    });
    let mut decoder = srs_audio::Decoder::new().unwrap();
    let mut expected = [0; srs_audio::OUTPUT_SAMPLES];
    let mut output = [[0; srs_audio::OUTPUT_SAMPLES]; 2];
    voice.press_ptt(1).unwrap();
    for sequence in 1..=4 {
        for (speaker, hz) in [(b'B', 251e6), (b'C', 252e6)] {
            let mut packet = audio_packet(&voice, sequence);
            packet.original_client_id = ClientId::from_bytes(&[speaker; 22]).unwrap();
            packet.frequencies[0].hz = hz;
            assert_eq!(voice.buffer_voice(&packet).unwrap(), QueueOutcome::Queued);
            assert_eq!(
                voice.buffer_voice(&packet).unwrap(),
                QueueOutcome::Duplicate
            );
            if speaker == b'B' {
                decoder.decode(&packet.audio, &mut expected).unwrap();
            }
        }
        let mut levels = DEFAULT_MONITOR;
        levels[1] = RadioLevel::new(50, false)
            .unwrap()
            .with_pan(match sequence {
                1 | 4 => -100,
                2 => 0,
                _ => 100,
            });
        levels[2] = RadioLevel::new(25, sequence == 3).unwrap().with_pan(100);
        voice.set_monitor(levels); // Applies to already buffered frames, without another decode.
        tokio::time::advance(Duration::from_millis(if sequence == 1 { 80 } else { 40 })).await;
        let mix = if sequence == 4 {
            voice.poll_mix(&mut output[0]).unwrap()
        } else {
            voice.poll_stereo(&mut output).unwrap()
        };
        assert_eq!(mix.speakers, 2);
        assert_eq!(mix.received_radios, (1 << 1) | (1 << 2));
        assert_eq!(mix.audible_speakers, if sequence == 3 { 1 } else { 2 });
        // Gains/pans slew 50/frame toward targets (snap on first poll):
        // seq2 radio1 pan is mid-ramp at -50 (right taper 1/2), seq3 at 0.
        let gains = match sequence {
            1 => [50, 25],
            2 => [50, 50],
            3 => [25, 50],
            _ => [75, 0],
        };
        for channel in 0..if sequence == 4 { 1 } else { 2 } {
            for (actual, sample) in output[channel].iter().zip(expected) {
                assert_eq!(*actual, (i32::from(sample) * gains[channel] / 100) as i16);
            }
        }
        assert!(
            voice.is_transmitting(),
            "local routing changed TX eligibility"
        );
        assert_eq!(voice.poll_stereo(&mut output).unwrap().speakers, 0);
        assert!(output.iter().flatten().all(|s| *s == 0));
    }
}

#[tokio::test]
async fn stereo_pan_tapers_opposite_channel_and_clamps() {
    use crate::receive::{DEFAULT_MONITOR, RadioLevel};
    let (mut voice, _server, _, _auth, _live) = registered().await;
    tokio::time::pause();
    let packet = audio_packet(&voice, 1);
    let mut expected = [0; srs_audio::OUTPUT_SAMPLES];
    srs_audio::Decoder::new()
        .unwrap()
        .decode(&packet.audio, &mut expected)
        .unwrap();
    voice.buffer_voice(&packet).unwrap();
    let mut levels = DEFAULT_MONITOR;
    levels[1] = RadioLevel::new(100, false).unwrap().with_pan(-50);
    voice.set_monitor(levels);
    tokio::time::advance(Duration::from_millis(80)).await;
    let mut output = [[0; srs_audio::OUTPUT_SAMPLES]; 2];
    voice.poll_stereo(&mut output).unwrap();
    for (actual, sample) in output[0].iter().zip(expected) {
        assert_eq!(*actual, sample, "left ear keeps full gain at pan -50");
    }
    for (actual, sample) in output[1].iter().zip(expected) {
        assert_eq!(
            *actual,
            (i32::from(sample) * 50 / 100) as i16,
            "right ear tapers to half at pan -50"
        );
    }
    // Out-of-range pan clamps to the extremes.
    assert_eq!(RadioLevel::FULL.with_pan(250).pan(), 100);
    assert_eq!(RadioLevel::FULL.with_pan(-250).pan(), -100);
}

#[tokio::test]
async fn stereo_clips_each_channel_only_after_summing() {
    let (mut voice, _server, _, _auth, _live) = registered().await;
    tokio::time::pause();
    let mut packet = audio_packet(&voice, 1);
    let mut expected = [0; srs_audio::OUTPUT_SAMPLES];
    srs_audio::Decoder::new()
        .unwrap()
        .decode(&packet.audio, &mut expected)
        .unwrap();
    for speaker in b'B'..=b'E' {
        packet.original_client_id = ClientId::from_bytes(&[speaker; 22]).unwrap();
        voice.buffer_voice(&packet).unwrap();
    }
    tokio::time::advance(Duration::from_millis(80)).await;
    let mut output = [[0; srs_audio::OUTPUT_SAMPLES]; 2];
    let mix = voice.poll_stereo(&mut output).unwrap();
    assert_eq!(mix.speakers, 4);
    assert_eq!(
        mix.clipped_samples,
        2 * expected
            .iter()
            .filter(|s| !(i16::MIN as i32..=i16::MAX as i32).contains(&(i32::from(**s) * 4)))
            .count()
    );
    assert!(mix.clipped_samples > 0);
    assert_eq!(output[0], output[1]);
    for (actual, sample) in output[0].iter().zip(expected) {
        assert_eq!(
            *actual,
            (i32::from(sample) * 4).clamp(i16::MIN as i32, i16::MAX as i32) as i16
        );
    }
}
