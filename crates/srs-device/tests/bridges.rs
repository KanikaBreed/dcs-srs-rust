use srs_audio::{Decoder, Encoder, INPUT_SAMPLES, MAX_OPUS_BYTES, OUTPUT_SAMPLES};
use srs_device::{
    Error,
    bridge::*,
    native::{Direction, choose_config},
};
use std::time::{Duration, Instant};

fn time(start: Instant, ms: u64) -> Instant {
    start + Duration::from_millis(ms)
}
fn converted_tone(hz: f32, chunks: &[usize]) -> [i16; INPUT_SAMPLES] {
    let start = Instant::now();
    let (mut callback, mut reader, _) = capture_bridge(2, start).unwrap();
    let permit = reader.begin(start).unwrap();
    let mut offset = 0;
    let mut index = 0;
    let mut result = None;
    while offset < 1920 {
        let count = chunks[index % chunks.len()].min(1920 - offset);
        let samples: Vec<_> = (offset..offset + count)
            .flat_map(|i| {
                let sample = 0.5 * (std::f32::consts::TAU * hz * i as f32 / 48_000.0).sin();
                [sample, sample]
            })
            .collect();
        let now = start + Duration::from_secs_f64((offset + count) as f64 / 48_000.0);
        callback.process(&samples, now);
        result = reader.next_frame(&permit, now).unwrap().or(result);
        offset += count;
        index += 1;
    }
    result.unwrap().samples
}
fn rms(samples: &[i16]) -> f64 {
    (samples
        .iter()
        .map(|&s| (s as f64 / 32768.0).powi(2))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}

#[test]
fn callback_fragmentation_keeps_exact_frame_boundaries_and_antialias_filtering() {
    let regular = converted_tone(700.0, &[480]);
    let fragmented = converted_tone(700.0, &[7, 29, 81, 301, 2]);
    assert_eq!(regular, fragmented);
    assert!((0.34..0.36).contains(&rms(&regular[64..])));
    let high = converted_tone(12_000.0, &[79, 480, 333]);
    assert!(
        rms(&high[64..]) < 0.0004,
        "12 kHz must not alias into 4 kHz: {}",
        rms(&high[64..])
    );
    let passband = converted_tone(6000.0, &[480]);
    assert!((0.33..0.37).contains(&rms(&passband[64..])));
}
#[test]
fn oversized_well_formed_callbacks_are_chunked_not_stopped() {
    // Capture: a 200 ms mono callback (twice the chunk bound) must not latch
    // the bridge stopped. Most of its audio is legitimately stale by the
    // 80 ms age rule, so drain it, then prove a fresh callback still works.
    let start = Instant::now();
    let (mut callback, mut reader, signal) = capture_bridge(1, start).unwrap();
    let permit = reader.begin(start).unwrap();
    callback.process(&[0.5f32; 9600], time(start, 200));
    assert!(!signal.is_stopped(), "oversized callback latched stopped");
    for _ in 0..4 {
        let _ = reader.next_frame(&permit, time(start, 200)).unwrap();
    }
    callback.process(&[0.5f32; 1920], time(start, 210));
    let frame = reader
        .next_frame(&permit, time(start, 210))
        .unwrap()
        .expect("fresh callback after oversized one must produce a frame");
    assert!(frame.samples[100..].iter().all(|&s| s > 16_000));
    // Playback: a 200 ms mono output buffer plays the queued frame first,
    // then silence, without stopping.
    let (mut writer, mut playback, psignal) = playback_bridge(1).unwrap();
    writer.enqueue(&[1000; OUTPUT_SAMPLES], start).unwrap();
    let mut output = [7i16; 9600];
    playback.process(&mut output, start);
    assert!(!psignal.is_stopped());
    assert!(output[..OUTPUT_SAMPLES].iter().all(|&s| s == 1000));
    assert!(output[OUTPUT_SAMPLES..].iter().all(|&s| s == 0));
}
#[test]
fn capture_requires_a_fresh_permit_after_release_or_expiry() {
    let start = Instant::now();
    let (mut callback, mut reader, _) = capture_bridge(1, start).unwrap();
    callback.process(&[1.0f32; 1920], start);
    let permit = reader.begin(start).unwrap();
    assert!(reader.next_frame(&permit, start).unwrap().is_none());
    callback.process(&[0.5f32; 1920], time(start, 10));
    let frame = reader
        .next_frame(&permit, time(start, 10))
        .unwrap()
        .unwrap();
    reader.release();
    assert_eq!(
        reader.validate_frame(&frame, time(start, 11)),
        Err(Error::StaleFrame)
    );
    let fresh = reader.begin(time(start, 20)).unwrap();
    assert_eq!(
        reader.renew(&permit, time(start, 21)),
        Err(Error::StaleFrame)
    );
    callback.process(&[-0.5f32; 1920], time(start, 30));
    let fresh_frame = reader.next_frame(&fresh, time(start, 30)).unwrap().unwrap();
    assert!(fresh_frame.samples[100..].iter().all(|&s| s < -16_000));
    assert_eq!(
        reader.renew(&fresh, time(start, 270)),
        Err(Error::LeaseExpired)
    );
    assert_eq!(
        reader.renew(&fresh, time(start, 271)),
        Err(Error::StaleFrame)
    );
    assert!(reader.begin(time(start, 300)).is_ok());
}
#[test]
fn capture_overflow_discards_partial_frames_across_a_sequence_gap() {
    let start = Instant::now();
    let (mut callback, mut reader, signal) = capture_bridge(1, start).unwrap();
    let permit = reader.begin(start).unwrap();
    callback.process(&[0.5f32; 480], start);
    assert!(reader.next_frame(&permit, start).unwrap().is_none());
    for _ in 0..9 {
        callback.process(&[0.5f32; 480], time(start, 1));
    }
    assert_eq!(signal.statistics().dropped, 1);
    assert!(
        reader
            .next_frame(&permit, time(start, 2))
            .unwrap()
            .is_some()
    );
    assert!(
        reader
            .next_frame(&permit, time(start, 2))
            .unwrap()
            .is_some()
    );
    assert!(
        reader
            .next_frame(&permit, time(start, 2))
            .unwrap()
            .is_none()
    );
    for _ in 0..3 {
        callback.process(&[-0.5f32; 480], time(start, 3));
        assert!(
            reader
                .next_frame(&permit, time(start, 3))
                .unwrap()
                .is_none()
        );
    }
    callback.process(&[-0.5f32; 480], time(start, 4));
    let frame = reader.next_frame(&permit, time(start, 4)).unwrap().unwrap();
    assert!(frame.samples[100..].iter().all(|&s| s < -16_000));
}
#[test]
fn stale_capture_and_output_buffers_never_resume_after_a_worker_pause() {
    let start = Instant::now();
    let (mut callback, mut reader, _) = capture_bridge(1, start).unwrap();
    let permit = reader.begin(start).unwrap();
    callback.process(&[1.0f32; 1920], start);
    assert!(
        reader
            .next_frame(&permit, time(start, 80))
            .unwrap()
            .is_none()
    );
    let (mut writer, mut output, _) = playback_bridge(2).unwrap();
    writer.enqueue(&[16000; OUTPUT_SAMPLES], start).unwrap();
    let mut samples = [99.0f32; 960];
    output.process(&mut samples, time(start, 80));
    assert!(samples.iter().all(|&s| s == 0.0));
}
#[test]
fn output_overflow_and_flush_drop_old_audio_including_partial_frames() {
    let start = Instant::now();
    let (mut writer, mut callback, signal) = playback_bridge(2).unwrap();
    writer.enqueue(&[16384; OUTPUT_SAMPLES], start).unwrap();
    let mut pcm = [0.0f32; 222];
    callback.process(&mut pcm, start);
    assert!(pcm.iter().all(|&s| s == 0.5));
    writer.flush().unwrap();
    callback.process(&mut pcm, start);
    assert!(pcm.iter().all(|&s| s == 0.0));
    for _ in 0..PLAYBACK_FRAMES {
        writer.enqueue(&[16384; OUTPUT_SAMPLES], start).unwrap();
    }
    assert_eq!(
        writer.enqueue(&[100; OUTPUT_SAMPLES], start),
        Err(Error::QueueFull)
    );
    callback.process(&mut pcm, start);
    assert!(pcm.iter().all(|&s| s == 0.0));
    writer.enqueue(&[8192; OUTPUT_SAMPLES], start).unwrap();
    callback.process(&mut pcm, start);
    assert!(pcm.iter().all(|&s| s == 0.25));
    assert!(signal.statistics().dropped >= 4);
}
#[test]
fn sample_formats_are_bounded_and_nonfinite_input_is_silent() {
    let start = Instant::now();
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let (mut callback, mut reader, _) = capture_bridge(1, start).unwrap();
        let permit = reader.begin(start).unwrap();
        callback.process(&[value; 1920], start);
        assert!(
            reader
                .next_frame(&permit, start)
                .unwrap()
                .unwrap()
                .samples
                .iter()
                .all(|&s| s == 0)
        );
    }
    let (mut callback, mut reader, _) = capture_bridge(2, start).unwrap();
    let permit = reader.begin(start).unwrap();
    callback.process(&[u16::MAX; 3840], start);
    let frame = reader.next_frame(&permit, start).unwrap().unwrap();
    assert!(frame.samples[100..].iter().all(|&s| s > 32000));
    let (mut callback, mut reader, _) = capture_bridge(2, start).unwrap();
    let permit = reader.begin(start).unwrap();
    let stereo: [i16; 3840] = std::array::from_fn(|i| if i % 2 == 0 { 16384 } else { -16384 });
    callback.process(&stereo, start);
    assert!(
        reader
            .next_frame(&permit, start)
            .unwrap()
            .unwrap()
            .samples
            .iter()
            .all(|&s| s == 0)
    );
    let (mut writer, mut output, _) = playback_bridge(1).unwrap();
    let mut pcm = [0u16; 17];
    output.process(&mut pcm, start);
    assert_eq!(pcm, [32768; 17]);
    writer.enqueue(&[i16::MIN; OUTPUT_SAMPLES], start).unwrap();
    output.process(&mut pcm, start);
    assert_eq!(pcm, [0; 17]);
}
#[test]
fn failures_and_owner_drop_stop_capture_and_silence_output() {
    let start = Instant::now();
    let (mut input, mut reader, signal) = capture_bridge(1, start).unwrap();
    let permit = reader.begin(start).unwrap();
    input.process(&[0.5f32; 1920], start);
    signal.stop();
    assert!(matches!(
        reader.next_frame(&permit, start),
        Err(Error::Stopped)
    ));
    assert_eq!(reader.begin(start), Err(Error::Stopped));
    let (mut writer, mut output, signal) = playback_bridge(1).unwrap();
    writer.enqueue(&[16384; OUTPUT_SAMPLES], start).unwrap();
    drop(writer);
    let mut pcm = [99i16; 480];
    output.process(&mut pcm, start);
    assert!(signal.is_stopped());
    assert_eq!(pcm, [0; 480]);
    let (mut input, reader, signal) = capture_bridge(1, start).unwrap();
    drop(reader);
    input.process(&[1.0f32; 480], start);
    assert!(signal.is_stopped());
}
#[test]
fn malformed_callback_shapes_fail_closed() {
    let start = Instant::now();
    assert!(capture_bridge(0, start).is_err());
    assert!(playback_bridge(3).is_err());
    let (mut callback, mut reader, signal) = capture_bridge(2, start).unwrap();
    reader.begin(start).unwrap();
    callback.process(&[1.0f32; 3], start);
    assert!(signal.is_stopped());
    let (_writer, mut output, signal) = playback_bridge(1).unwrap();
    // Oversized but well-formed: chunked, silence (empty queue), not stopped.
    let mut too_large = [99.0f32; MAX_CALLBACK_FRAMES + 1];
    output.process(&mut too_large, start);
    assert!(!signal.is_stopped());
    assert!(too_large.iter().all(|&s| s == 0.0));
    // Non-channel-aligned playback buffers still fail closed (and silence).
    let (_writer, mut stereo, signal) = playback_bridge(2).unwrap();
    let mut odd = [99.0f32; 3];
    stereo.process(&mut odd, start);
    assert!(signal.is_stopped());
    assert!(odd.iter().all(|&s| s == 0.0));
}
#[test]
fn callback_normal_overflow_flush_and_stop_paths_do_not_allocate_or_free() {
    let start = Instant::now();
    let (mut input, mut reader, input_signal) = capture_bridge(2, start).unwrap();
    reader.begin(start).unwrap();
    let (mut writer, mut output, output_signal) = playback_bridge(2).unwrap();
    writer.enqueue(&[1000; OUTPUT_SAMPLES], start).unwrap();
    let mut pcm = [0.0f32; 960];
    let measure = allocation_counter::measure(|| {
        for _ in 0..1000 {
            input.process(&[0.25f32; 960], start);
            output.process(&mut pcm, start);
        }
    });
    assert_eq!((measure.count_total, measure.count_current), (0, 0));
    writer.enqueue(&[1000; OUTPUT_SAMPLES], start).unwrap();
    output.process(&mut pcm, start); // Retain a partly consumed frame.
    writer.flush().unwrap();
    let measure = allocation_counter::measure(|| {
        output.process(&mut pcm, start);
    });
    assert_eq!((measure.count_total, measure.count_current), (0, 0));
    input_signal.stop();
    output_signal.stop();
    let measure = allocation_counter::measure(|| {
        input.process(&[0.25f32; 960], start);
        output.process(&mut pcm, start);
    });
    assert_eq!((measure.count_total, measure.count_current), (0, 0));
}
#[test]
fn generated_audio_crosses_capture_conversion_opus_and_output_bridge() {
    let input = converted_tone(700.0, &[113, 480, 71]);
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut bytes = [0; MAX_OPUS_BYTES];
    let len = encoder.encode(&input, &mut bytes).unwrap();
    let mut decoded = [0; OUTPUT_SAMPLES];
    decoder.decode(&bytes[..len], &mut decoded).unwrap();
    let start = Instant::now();
    let (mut writer, mut callback, _) = playback_bridge(2).unwrap();
    writer.enqueue(&decoded, start).unwrap();
    let mut output = [0.0f32; 3840];
    callback.process(&mut output, start);
    let energy = output.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / output.len() as f64;
    assert!(energy > 0.05);
    assert!(output.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]));
}
#[test]
fn device_config_selection_has_no_silent_rate_or_channel_fallback() {
    use cpal::{SampleFormat as F, SupportedBufferSize as B, SupportedStreamConfigRange as R};
    let range = |channels, rate, format| R::new(channels, rate, rate, B::Unknown, format);
    let configs = vec![
        range(8, 48000, F::F32),
        range(2, 44100, F::F32),
        range(1, 48000, F::I16),
        range(2, 48000, F::F32),
        range(1, 48000, F::F32),
    ];
    let input = choose_config(configs.clone().into_iter(), Direction::Input).unwrap();
    let output = choose_config(configs.into_iter(), Direction::Output).unwrap();
    assert_eq!(
        (input.channels(), input.sample_rate(), input.sample_format()),
        (1, 48000, F::F32)
    );
    assert_eq!(output.channels(), 2);
    // A higher-ranked mono sample format must not discard available stereo.
    for stereo_format in [F::I16, F::U16] {
        let output = choose_config(
            [range(1, 48000, F::F32), range(2, 48000, stereo_format)].into_iter(),
            Direction::Output,
        )
        .unwrap();
        assert_eq!(
            (output.channels(), output.sample_format()),
            (2, stereo_format)
        );
    }
    let mono = choose_config([range(1, 48000, F::F32)].into_iter(), Direction::Output).unwrap();
    assert_eq!(mono.channels(), 1);
    // 44.1 kHz is not a silent fallback when a usable 48 kHz config exists
    // (covered above). It is accepted when 48 kHz is absent or unusable.
    let fallback = choose_config(
        [
            range(2, 44100, F::F32),
            range(8, 48000, F::F32),
            range(1, 48000, F::I24),
        ]
        .into_iter(),
        Direction::Output,
    )
    .unwrap();
    assert_eq!(
        (
            fallback.channels(),
            fallback.sample_rate(),
            fallback.sample_format()
        ),
        (2, 44100, F::F32)
    );
    // 96 kHz outranks 22.05 when 48 kHz is unusable. Unlisted rates stay rejected.
    let higher = choose_config(
        [
            range(2, 22050, F::F32),
            range(1, 96000, F::F32),
            range(8, 48000, F::F32),
            range(1, 48000, F::I24),
        ]
        .into_iter(),
        Direction::Input,
    )
    .unwrap();
    assert_eq!((higher.channels(), higher.sample_rate()), (1, 96000));
    assert!(
        choose_config(
            [
                range(1, 11025, F::F32),
                range(2, 192000, F::F32),
                range(8, 48000, F::F32),
            ]
            .into_iter(),
            Direction::Output
        )
        .is_err()
    );
}

#[test]
fn a_new_device_cannot_validate_an_old_devices_capture_frame() {
    let start = Instant::now();
    let (mut callback, mut old, _) = capture_bridge(1, start).unwrap();
    let permit = old.begin(start).unwrap();
    callback.process(&[0.5f32; 1920], start);
    let frame = old.next_frame(&permit, start).unwrap().unwrap();
    drop(old);
    let (_callback, mut new, _) = capture_bridge(1, start).unwrap();
    new.begin(start).unwrap();
    assert_eq!(new.validate_frame(&frame, start), Err(Error::StaleFrame));
}
#[test]
fn a_stalled_device_stops_even_if_the_controller_keeps_renewing() {
    let start = Instant::now();
    let (mut callback, mut reader, signal) = capture_bridge(1, start).unwrap();
    let permit = reader.begin(start).unwrap();
    callback.process(&[0.5f32; 480], start);
    callback.process::<f32>(&[], time(start, 100));
    reader.renew(&permit, time(start, 100)).unwrap();
    callback.process::<f32>(&[], time(start, 200));
    reader.renew(&permit, time(start, 200)).unwrap();
    assert_eq!(reader.renew(&permit, time(start, 250)), Err(Error::Stopped));
    assert!(signal.is_stopped());
    assert_eq!(reader.begin(time(start, 251)), Err(Error::Stopped));
}

#[test]
fn concurrent_producer_timestamps_newer_than_the_consumers_snapshot_are_fresh() {
    let start = Instant::now();
    let (mut input, mut reader, _) = capture_bridge(1, start).unwrap();
    let permit = reader.begin(start).unwrap();
    // Model a producer enqueue between the consumer's clock read and queue pop.
    input.process(&[0.5f32; 1920], time(start, 1));
    let frame = reader.next_frame(&permit, start).unwrap().unwrap();
    reader.validate_frame(&frame, time(start, 2)).unwrap();
    let (mut writer, mut output, _) = playback_bridge(1).unwrap();
    writer
        .enqueue(&[16384; OUTPUT_SAMPLES], time(start, 1))
        .unwrap();
    let mut pcm = [0.0f32; 480];
    output.process(&mut pcm, start);
    assert!(pcm.iter().all(|&s| s == 0.5));
}

#[test]
fn stereo_interleaves_and_flushes_both_channels_without_callback_allocations() {
    let start = Instant::now();
    let (mut writer, mut output, _) = playback_bridge(2).unwrap();
    assert_eq!(writer.channels(), 2);
    writer
        .enqueue_stereo(&[16384; OUTPUT_SAMPLES], &[-8192; OUTPUT_SAMPLES], start)
        .unwrap();
    let mut pcm = [0.0_f32; 222];
    let allocation = allocation_counter::measure(|| output.process(&mut pcm, start));
    assert_eq!(allocation.count_total, 0);
    assert_eq!(allocation.bytes_total, 0);
    for &pair in pcm.as_chunks::<2>().0 {
        assert_eq!(pair, [0.5, -0.25]);
    }
    writer.flush().unwrap();
    output.process(&mut pcm, start);
    assert!(pcm.iter().all(|s| *s == 0.0));
    writer
        .enqueue_stereo(&[0; OUTPUT_SAMPLES], &[16384; OUTPUT_SAMPLES], start)
        .unwrap();
    let mut pcm = [0_i16; 222];
    output.process(&mut pcm, start);
    for &pair in pcm.as_chunks::<2>().0 {
        assert_eq!(pair, [0, 16384]);
    }
    output.process(&mut pcm, time(start, 80));
    assert!(pcm.iter().all(|s| *s == 0), "stale stereo frame survived");
}

#[test]
fn mono_bridge_preserves_mono_gain_and_averages_explicit_stereo_input() {
    let start = Instant::now();
    let (mut writer, mut output, _) = playback_bridge(1).unwrap();
    assert_eq!(writer.channels(), 1);
    writer.enqueue(&[16384; OUTPUT_SAMPLES], start).unwrap();
    let mut pcm = [0_f32; 120];
    output.process(&mut pcm, start);
    assert!(pcm.iter().all(|s| *s == 0.5));
    writer.flush().unwrap();
    writer
        .enqueue_stereo(&[16384; OUTPUT_SAMPLES], &[-8192; OUTPUT_SAMPLES], start)
        .unwrap();
    output.process(&mut pcm, start);
    assert!(pcm.iter().all(|s| *s == 0.125));
}

#[test]
fn playback_stats_distinguish_explicit_invalidation_from_stale_loss() {
    let now = Instant::now();
    let (mut writer, mut callback, signal) = playback_bridge(1).unwrap();
    writer.enqueue(&[100; OUTPUT_SAMPLES], now).unwrap();
    writer.flush().unwrap();
    callback.process(&mut [0f32; 480], now);
    assert_eq!(signal.statistics().dropped, 1);
    assert_eq!(signal.statistics().invalidated, 1);
    writer.enqueue(&[100; OUTPUT_SAMPLES], now).unwrap();
    callback.process(&mut [0f32; 480], now + Duration::from_millis(100));
    assert_eq!(signal.statistics().dropped, 2);
    assert_eq!(signal.statistics().invalidated, 1);
}

#[test]
fn native_watchdog_detects_idle_input_and_output_stalls_without_error_callbacks() {
    let start = Instant::now();
    let (mut input, _reader, input_signal) = capture_bridge(1, start).unwrap();
    let (mut writer, mut output, output_signal) = playback_bridge(1).unwrap();
    let start = Instant::now();
    for signal in [&input_signal, &output_signal] {
        signal.monitor_callbacks(start).unwrap();
    }
    // Healthy silence counts as progress even without PTT or queued speech.
    let allocation = allocation_counter::measure(|| {
        for ms in [0, 100, 200] {
            input.process(&[0f32; 480], time(start, ms));
            output.process(&mut [0f32; 480], time(start, ms));
            input_signal.check_health(time(start, ms)).unwrap();
            output_signal.check_health(time(start, ms)).unwrap();
        }
    });
    assert_eq!((allocation.count_total, allocation.count_current), (0, 0));
    input.process::<f32>(&[], time(start, 400));
    output.process::<f32>(&mut [], time(start, 400));
    for signal in [&input_signal, &output_signal] {
        signal.check_health(time(start, 449)).unwrap();
        // Calling start again must not extend an already running watchdog.
        signal.monitor_callbacks(time(start, 449)).unwrap();
        assert_eq!(signal.check_health(time(start, 450)), Err(Error::Stopped));
        assert_eq!(
            signal.monitor_callbacks(time(start, 451)),
            Err(Error::Stopped)
        );
    }
    let mut pcm = [1f32; 480];
    output.process(&mut pcm, time(start, 451));
    assert!(pcm.iter().all(|s| *s == 0.0));
    assert_eq!(
        writer.enqueue(&[100; OUTPUT_SAMPLES], time(start, 451)),
        Err(Error::Stopped)
    );
}

#[test]
fn native_watchdog_bounds_startup_and_late_callback_cannot_revive_output() {
    let (mut writer, mut output, signal) = playback_bridge(1).unwrap();
    let now = Instant::now();
    // A paused stream does not time out before its explicit start.
    signal.check_health(time(now, 1000)).unwrap();
    signal.monitor_callbacks(time(now, 1000)).unwrap();
    signal.check_health(time(now, 1249)).unwrap();
    writer
        .enqueue(&[100; OUTPUT_SAMPLES], time(now, 1249))
        .unwrap();
    let mut pcm = [1f32; 480];
    // No worker poll intervenes: the late callback itself must fail closed.
    output.process(&mut pcm, time(now, 1250));
    assert!(signal.is_stopped());
    assert!(pcm.iter().all(|s| *s == 0.0));
}

#[test]
fn rated_bridges_accept_the_fallback_set_and_reject_the_rest() {
    let now = Instant::now();
    for rate in [
        8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 88_200, 96_000,
    ] {
        assert!(capture_bridge_rated(1, rate, now).is_ok(), "{rate}");
        assert!(playback_bridge_rated(2, rate).is_ok(), "{rate}");
    }
    assert!(capture_bridge_rated(1, 11_025, now).is_err());
    assert!(playback_bridge_rated(1, 192_000).is_err());
}

#[test]
fn capture_at_44100_reaches_a_16khz_codec_frame() {
    let start = Instant::now();
    let (mut callback, mut reader, _) = capture_bridge_rated(1, 44_100, start).unwrap();
    let permit = reader.begin(start).unwrap();
    reader.renew(&permit, time(start, 10)).unwrap();
    let mut frame = None;
    // Five 10 ms blocks cover one 40 ms codec frame plus the converter delay.
    for block in 0..5 {
        let now = time(start, block * 10);
        reader.renew(&permit, now).unwrap();
        let pcm: Vec<f32> = (0..441)
            .map(|i| {
                let n = block * 441 + i;
                (std::f32::consts::TAU * 700.0 * n as f32 / 44_100.0).sin() * 0.5
            })
            .collect();
        callback.process(&pcm, now);
        if let Some(ready) = reader.next_frame(&permit, now).unwrap() {
            frame = Some(ready);
            break;
        }
    }
    let frame = frame.expect("44.1 kHz capture did not yield a codec frame");
    let energy = frame
        .samples
        .iter()
        .map(|s| i64::from(*s) * i64::from(*s))
        .sum::<i64>()
        / INPUT_SAMPLES as i64;
    assert!(energy > 1_000_000, "energy {energy}");
    let crossings = frame
        .samples
        .windows(2)
        .filter(|w| (w[0] >= 0) != (w[1] >= 0))
        .count();
    // 700 Hz over 40 ms is 28 cycles, about 56 zero crossings.
    assert!((40..=70).contains(&crossings), "crossings {crossings}");
}

#[test]
fn capture_at_16khz_and_96khz_reaches_a_codec_frame() {
    for rate in [16_000u32, 96_000] {
        let start = Instant::now();
        let (mut callback, mut reader, _) = capture_bridge_rated(1, rate, start).unwrap();
        let permit = reader.begin(start).unwrap();
        let block = (rate / 100).min(480) as usize;
        let mut frame = None;
        for index in 0..12u32 {
            let now = time(start, u64::from(index) * 5);
            reader.renew(&permit, now).unwrap();
            let pcm: Vec<f32> = (0..block)
                .map(|i| {
                    let n = u64::from(index) * block as u64 + i as u64;
                    (std::f32::consts::TAU * 700.0 * n as f32 / rate as f32).sin() * 0.5
                })
                .collect();
            callback.process(&pcm, now);
            if let Some(ready) = reader.next_frame(&permit, now).unwrap() {
                frame = Some(ready);
                break;
            }
        }
        let frame = frame.expect("codec frame");
        let energy = frame
            .samples
            .iter()
            .map(|s| i64::from(*s) * i64::from(*s))
            .sum::<i64>()
            / INPUT_SAMPLES as i64;
        assert!(energy > 1_000_000, "{rate} energy {energy}");
    }
}

#[test]
fn playback_at_44100_emits_device_rate_frames_without_allocating() {
    let start = Instant::now();
    let (mut writer, mut callback, _) = playback_bridge_rated(2, 44_100).unwrap();
    let tone: [i16; OUTPUT_SAMPLES] = std::array::from_fn(|i| {
        (0.4 * (std::f32::consts::TAU * 700.0 * i as f32 / 48_000.0).sin() * 32767.0) as i16
    });
    let enqueue = allocation_counter::measure(|| {
        writer.enqueue(&tone, start).unwrap();
        writer.enqueue(&tone, time(start, 40)).unwrap();
    });
    assert_eq!((enqueue.count_total, enqueue.count_current), (0, 0));
    // Second frame is the steady 40 ms device quantum: 1764 stereo frames.
    let mut output = [0.0f32; 1764 * 2];
    let playback = allocation_counter::measure(|| {
        callback.process(&mut output, start);
    });
    assert_eq!((playback.count_total, playback.count_current), (0, 0));
    // The first queued frame is short by the group delay, so this callback
    // finishes it and starts the full second frame. Energy must be the tone,
    // not silence and not a stretched 48 kHz buffer.
    let energy = output.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / output.len() as f64;
    assert!(energy > 0.02, "energy {energy}");
    assert!(output.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]));
}
