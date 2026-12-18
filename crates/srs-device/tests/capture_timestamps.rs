use srs_device::bridge::capture_bridge_rated;
use std::time::{Duration, Instant};

fn assert_frame_timeline(rate: u32, callback_frames: usize, iterations: usize) {
    let start = Instant::now();
    let (mut callback, mut reader, _) = capture_bridge_rated(1, rate, start).unwrap();
    let permit = reader.begin(start).unwrap();
    let mut frames = Vec::new();
    for index in 0..iterations {
        let now =
            start + Duration::from_secs_f64((index * callback_frames) as f64 / f64::from(rate));
        reader.renew(&permit, now).unwrap();
        let pcm: Vec<f32> = (0..callback_frames)
            .map(|i| {
                let n = index * callback_frames + i;
                (std::f32::consts::TAU * 700.0 * n as f32 / rate as f32).sin() * 0.2
            })
            .collect();
        callback.process(&pcm, now);
        while let Some(frame) = reader.next_frame(&permit, now).unwrap() {
            frames.push(frame.captured_at);
        }
    }
    assert!(
        frames.len() >= 10,
        "rate {rate}: only {} frames",
        frames.len()
    );
    for pair in frames.windows(2).skip(2) {
        let actual = pair[1].duration_since(pair[0]);
        let expected = Duration::from_millis(40);
        let error = actual.abs_diff(expected);
        assert!(
            error <= Duration::from_millis(1),
            "rate {rate}, callback {callback_frames}: frame interval {:?} (error {:?})",
            actual,
            error
        );
    }
}

#[test]
fn captured_frame_timestamps_track_the_audio_timeline() {
    for rate in [
        8_000u32, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000,
    ] {
        assert_frame_timeline(rate, (rate / 100) as usize, 2000);
        assert_frame_timeline(rate, (rate / 300 + 7) as usize, 1200);
    }
}
