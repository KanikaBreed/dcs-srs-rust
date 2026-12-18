//! CPAL desktop adapter. Uses default host (WASAPI, ALSA, CoreAudio), no automatic
//! device switching/restart. Error or route-change callbacks stop the bridge.
//!
//! Callback closures sample `Instant::now()` at invocation. That is a fast
//! monotonic-clock read on supported platforms (no allocation, locking, or
//! I/O), used because CPAL callback-information timestamps live in a
//! backend-specific domain. The bridge compensates by stamping the first
//! sample of a chunk one chunk-duration early (see `bridge`), so capture
//! age/lease checks stay conservative.
use crate::{
    Error,
    bridge::{self, CaptureReader, PlaybackWriter, StopSignal},
};
use cpal::{
    SampleFormat, Stream, StreamConfig, SupportedStreamConfig, SupportedStreamConfigRange,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub enum Direction {
    Input,
    Output,
}
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}
#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub channels: u16,
    pub sample_rate: u32,
    pub sample_format: SampleFormat,
}

pub fn devices(direction: Direction) -> Result<Vec<DeviceInfo>, Error> {
    let host = cpal::default_host();
    let devices: Vec<_> = match direction {
        Direction::Input => host.input_devices()?.collect(),
        Direction::Output => host.output_devices()?.collect(),
    };
    // One broken virtual device must not hide every other device: skip
    // entries whose id/description cannot be read.
    Ok(devices
        .into_iter()
        .filter_map(|device| {
            Some(DeviceInfo {
                id: device.id().ok()?.to_string(),
                name: device.description().ok()?.name().to_owned(),
            })
        })
        .collect())
}
fn select(selection: &str, direction: Direction) -> Result<cpal::Device, Error> {
    let host = cpal::default_host();
    if selection == "default" {
        return match direction {
            Direction::Input => host.default_input_device(),
            Direction::Output => host.default_output_device(),
        }
        .ok_or(Error::MissingDevice);
    }
    let id = selection
        .parse::<cpal::DeviceId>()
        .map_err(|_| Error::MissingDevice)?;
    host.device_by_id(&id).ok_or(Error::MissingDevice)
}
// Small pure selection function also tested without opening a native device.
pub fn choose_config(
    ranges: impl Iterator<Item = SupportedStreamConfigRange>,
    direction: Direction,
) -> Result<SupportedStreamConfig, Error> {
    let ranges: Vec<_> = ranges.collect();
    // 48 kHz is the mix rate. Other supported rates are accepted only when
    // no 48 kHz mono/stereo f32/i16/u16 config exists, so a device that
    // offers 48 kHz is never silently opened at another rate.
    for rate in crate::resample::PREFERRED_RATES {
        if let Some(best) = best_config(ranges.iter().copied(), direction, rate) {
            return Ok(best);
        }
    }
    Err(Error::UnsupportedConfig)
}
fn best_config(
    ranges: impl Iterator<Item = SupportedStreamConfigRange>,
    direction: Direction,
    rate: u32,
) -> Option<SupportedStreamConfig> {
    ranges
        .filter(|r| (1..=2).contains(&r.channels()))
        .filter(|r| {
            matches!(
                r.sample_format(),
                SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
            )
        })
        .filter_map(|r| r.try_with_sample_rate(rate))
        .max_by_key(|r| {
            let preferred_channels = match direction {
                Direction::Input => 1,
                Direction::Output => 2,
            };
            let format = match r.sample_format() {
                SampleFormat::F32 => 4,
                SampleFormat::I16 => 2,
                _ => 0,
            };
            // Buffer feasibility: prefer ranges that include the preferred
            // 10 ms callback, then ranges whose maximum stays within the
            // bridge chunk bound. Unknown sizes rank last. (Oversized
            // well-formed callbacks are chunked by the bridge, so an
            // infeasible range is a preference, never a rejection.)
            let period = r.sample_rate() / 100;
            let buffer_rank = match r.buffer_size() {
                cpal::SupportedBufferSize::Range { min, max }
                    if *min <= period && *max >= period =>
                {
                    2
                }
                cpal::SupportedBufferSize::Range { max, .. }
                    if *max <= bridge::MAX_CALLBACK_FRAMES as u32 =>
                {
                    1
                }
                _ => 0,
            };
            // Playback must preserve headphone routing when any supported stereo
            // format exists. Capture retains its format-first selection policy.
            (
                u8::from(matches!(direction, Direction::Output) && r.channels() == 2),
                buffer_rank,
                format + u8::from(r.channels() == preferred_channels),
            )
        })
}
fn stream_config(supported: &SupportedStreamConfig) -> StreamConfig {
    let mut config = supported.config();
    // Request 10 ms only if the backend advertises that exact size. Otherwise
    // use its default; the bridge processes oversized well-formed callbacks
    // in bounded chunks rather than rejecting them. The period is 10 ms at
    // the selected rate, subject to the backend's advertised range.
    let period = supported.sample_rate() / 100;
    if let cpal::SupportedBufferSize::Range { min, max } = *supported.buffer_size()
        && min <= period
        && max >= period
    {
        config.buffer_size = cpal::BufferSize::Fixed(period);
    }
    config
}
fn format(config: &SupportedStreamConfig) -> Format {
    Format {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        sample_format: config.sample_format(),
    }
}

pub struct Input {
    stream: Stream,
    reader: CaptureReader,
    signal: StopSignal,
    format: Format,
    started: AtomicBool,
}
impl Input {
    /// Build a paused stream; `start` explicitly activates the device. Capture
    /// samples are discarded until the caller obtains/renews a capture permit.
    pub fn open(selection: &str) -> Result<Self, Error> {
        let device = select(selection, Direction::Input)?;
        let supported = choose_config(device.supported_input_configs()?, Direction::Input)?;
        let config = stream_config(&supported);
        let (mut callback, reader, signal) =
            bridge::capture_bridge_rated(config.channels, supported.sample_rate(), Instant::now())?;
        let error_signal = signal.clone();
        let on_error = move |_error: cpal::Error| error_signal.stop();
        let timeout = Some(Duration::from_secs(3));
        let stream = match supported.sample_format() {
            SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _| callback.process(data, Instant::now()),
                on_error,
                timeout,
            ),
            SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _| callback.process(data, Instant::now()),
                on_error,
                timeout,
            ),
            SampleFormat::U16 => device.build_input_stream(
                config,
                move |data: &[u16], _| callback.process(data, Instant::now()),
                on_error,
                timeout,
            ),
            _ => return Err(Error::UnsupportedConfig),
        }?;
        Ok(Self {
            stream,
            reader,
            signal,
            format: format(&supported),
            started: AtomicBool::new(false),
        })
    }
    /// Idempotent: a repeat call on an already-started stream is a no-op
    /// success, never a second native `play()` that could spuriously fail.
    pub fn start(&self) -> Result<(), Error> {
        if self.signal.is_stopped() {
            return Err(Error::Stopped);
        }
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.signal.monitor_callbacks(Instant::now())?;
        if let Err(error) = self.stream.play() {
            self.signal.stop();
            self.started.store(false, Ordering::SeqCst);
            return Err(error.into());
        }
        Ok(())
    }
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }
    /// Stop the bridge and pause the native stream without dropping this
    /// handle (which would also release the device). Terminal bridge errors
    /// still require dropping and recreating the stream to recover.
    pub fn stop(&self) {
        self.signal.stop();
        let _ = self.stream.pause();
        self.started.store(false, Ordering::SeqCst);
    }
    pub fn reader(&mut self) -> &mut CaptureReader {
        &mut self.reader
    }
    pub fn signal(&self) -> StopSignal {
        self.signal.clone()
    }
    pub fn format(&self) -> Format {
        self.format
    }
}
impl Drop for Input {
    fn drop(&mut self) {
        self.signal.stop();
    }
}

pub struct Output {
    stream: Stream,
    writer: PlaybackWriter,
    signal: StopSignal,
    format: Format,
    started: AtomicBool,
}
impl Output {
    pub fn open(selection: &str) -> Result<Self, Error> {
        let device = select(selection, Direction::Output)?;
        let supported = choose_config(device.supported_output_configs()?, Direction::Output)?;
        let config = stream_config(&supported);
        let (writer, mut callback, signal) =
            bridge::playback_bridge_rated(config.channels, supported.sample_rate())?;
        let error_signal = signal.clone();
        let on_error = move |_error: cpal::Error| error_signal.stop();
        let timeout = Some(Duration::from_secs(3));
        let stream = match supported.sample_format() {
            SampleFormat::F32 => device.build_output_stream(
                config,
                move |data: &mut [f32], _| callback.process(data, Instant::now()),
                on_error,
                timeout,
            ),
            SampleFormat::I16 => device.build_output_stream(
                config,
                move |data: &mut [i16], _| callback.process(data, Instant::now()),
                on_error,
                timeout,
            ),
            SampleFormat::U16 => device.build_output_stream(
                config,
                move |data: &mut [u16], _| callback.process(data, Instant::now()),
                on_error,
                timeout,
            ),
            _ => return Err(Error::UnsupportedConfig),
        }?;
        Ok(Self {
            stream,
            writer,
            signal,
            format: format(&supported),
            started: AtomicBool::new(false),
        })
    }
    /// Idempotent: see `Input::start`.
    pub fn start(&self) -> Result<(), Error> {
        if self.signal.is_stopped() {
            return Err(Error::Stopped);
        }
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.signal.monitor_callbacks(Instant::now())?;
        if let Err(error) = self.stream.play() {
            self.signal.stop();
            self.started.store(false, Ordering::SeqCst);
            return Err(error.into());
        }
        Ok(())
    }
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }
    /// Stop the bridge and pause the native stream; see `Input::stop`.
    pub fn stop(&self) {
        self.signal.stop();
        let _ = self.stream.pause();
        self.started.store(false, Ordering::SeqCst);
    }
    pub fn writer(&mut self) -> &mut PlaybackWriter {
        &mut self.writer
    }
    pub fn signal(&self) -> StopSignal {
        self.signal.clone()
    }
    pub fn format(&self) -> Format {
        self.format
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        self.signal.stop();
    }
}
