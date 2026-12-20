//! Fixed-size SPSC exchanges. Data callbacks do format conversion, bounded
//! copying, atomic loads/stores, and queue operations only. No codec, I/O,
//! allocation, logging, mutex, or runtime entry occurs in these callbacks.
use crate::{
    Error,
    resample::{Decimator, RateConverter, supported_rate},
};
use cpal::{FromSample, Sample};
use rtrb::{Consumer, Producer, RingBuffer};
use srs_audio::{INPUT_SAMPLES, OUTPUT_SAMPLES, jitter::FRAME_DURATION};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const BLOCK_SAMPLES: usize = 480;
/// One 40 ms playback frame at the highest supported device rate (96 kHz).
/// The worker still enqueues 48 kHz `OUTPUT_SAMPLES`; the writer resamples
/// into this bound before the callback copies.
pub const DEVICE_FRAME_SAMPLES: usize = 3840;
pub const CAPTURE_BLOCKS: usize = 8;
pub const PLAYBACK_FRAMES: usize = 3;
/// Chunk bound for one callback processing pass, not a rejection limit:
/// well-formed backend buffers larger than this are processed in consecutive
/// chunks of at most this many frames, preserving partial-block and
/// current-frame state across chunks.
pub const MAX_CALLBACK_FRAMES: usize = 4800;
/// How far a frame timestamp may lie in the future (writer enqueued after
/// the callback sampled its clock) before it counts as stale instead of fresh.
pub const AUDIO_FUTURE_TOLERANCE: Duration = Duration::from_millis(10);
pub const CALLBACK_STALL: Duration = Duration::from_millis(250);
pub const CAPTURE_STALL: Duration = Duration::from_millis(250);
pub const CAPTURE_LEASE: Duration = Duration::from_millis(250);
pub const CAPTURE_MAX_AGE: Duration = Duration::from_millis(80);
pub const PLAYBACK_MAX_AGE: Duration = Duration::from_millis(80);
/// The 97-tap speech decimator has 48 input samples of group delay at 48 kHz.
const DECIMATOR_DELAY: Duration = Duration::from_micros(1_000);

struct Shared {
    origin: Instant,
    monitoring_since: AtomicU64,
    stopped: AtomicBool,
    generation: AtomicU64,
    lease_ms: AtomicU64,
    last_callback_ms: AtomicU64,
    dropped: AtomicU64,
    invalidated: AtomicU64,
    underruns: AtomicU64,
}
impl Shared {
    fn new(origin: Instant) -> Self {
        Self {
            origin,
            monitoring_since: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            lease_ms: AtomicU64::new(0),
            last_callback_ms: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            invalidated: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
        }
    }
    fn check_health(&self, now: Instant) -> Result<(), Error> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }
        let since = self.monitoring_since.load(Ordering::Acquire);
        if since != 0 {
            let now_ms = millis(self.origin, now).inspect_err(|_| {
                self.stopped.store(true, Ordering::Release);
            })?;
            let last = self.last_callback_ms.load(Ordering::Acquire).max(since - 1);
            if now_ms.saturating_sub(last) >= CALLBACK_STALL.as_millis() as u64 {
                self.stopped.store(true, Ordering::Release);
                return Err(Error::Stopped);
            }
        }
        Ok(())
    }
    fn callback(&self, now: Instant) -> Result<(), Error> {
        self.check_health(now)?;
        let now_ms = millis(self.origin, now).inspect_err(|_| {
            self.stopped.store(true, Ordering::Release);
        })?;
        self.last_callback_ms.store(now_ms, Ordering::Release);
        Ok(())
    }
}
/// Terminal signal, usable by native error callbacks or a platform interruption.
/// Recovery always constructs new streams/bridges; it never resumes capture.
#[derive(Clone)]
pub struct StopSignal(Arc<Shared>);
impl StopSignal {
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
    }
    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }
    /// Enable once, immediately before starting a native stream. Synthetic
    /// bridges stay unmonitored unless their owner explicitly enables this.
    pub fn monitor_callbacks(&self, now: Instant) -> Result<(), Error> {
        self.0.check_health(now)?;
        let since = millis(self.0.origin, now)?
            .checked_add(1)
            .ok_or(Error::GenerationExhausted)?;
        let _ =
            self.0
                .monitoring_since
                .compare_exchange(0, since, Ordering::AcqRel, Ordering::Acquire);
        Ok(())
    }
    /// Worker-side health poll, independent of PTT or received speech.
    pub fn check_health(&self, now: Instant) -> Result<(), Error> {
        self.0.check_health(now)
    }
    pub fn statistics(&self) -> Statistics {
        Statistics {
            dropped: self.0.dropped.load(Ordering::Relaxed),
            invalidated: self.0.invalidated.load(Ordering::Relaxed),
            underruns: self.0.underruns.load(Ordering::Relaxed),
            stopped: self.is_stopped(),
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Statistics {
    pub dropped: u64,
    /// Playback frames discarded by an explicit flush (a subset of dropped).
    pub invalidated: u64,
    pub underruns: u64,
    pub stopped: bool,
}
#[derive(Clone)]
pub struct CapturePermit {
    generation: u64,
    owner: Arc<Shared>,
}
impl std::fmt::Debug for CapturePermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CapturePermit(..)")
    }
}
impl PartialEq for CapturePermit {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation && Arc::ptr_eq(&self.owner, &other.owner)
    }
}
impl Eq for CapturePermit {}
/// Audio is never valid for a later press. Recheck with `validate_frame` after
/// encoding and immediately before handing a captured frame to the network.
pub struct CapturedFrame {
    pub samples: [i16; INPUT_SAMPLES],
    pub captured_at: Instant,
    permit: CapturePermit,
}
#[derive(Clone, Copy)]
struct CaptureBlock {
    samples: [f32; BLOCK_SAMPLES],
    /// Valid prefix. About 10 ms at the device rate, capped at 480 samples.
    count: u16,
    at: Instant,
    generation: u64,
    sequence: u64,
}
pub struct CaptureCallback {
    producer: Producer<CaptureBlock>,
    shared: Arc<Shared>,
    origin: Instant,
    channels: usize,
    sample_rate: u32,
    block_len: usize,
    partial: [f32; BLOCK_SAMPLES],
    used: usize,
    generation: u64,
    sequence: u64,
    first_at: Instant,
}
pub struct CaptureReader {
    consumer: Consumer<CaptureBlock>,
    shared: Arc<Shared>,
    origin: Instant,
    generation: u64,
    armed: bool,
    began_at_ms: u64,
    decimator: Decimator,
    /// Worker-side device-rate -> 48 kHz stage. Absent at 48 kHz, so that
    /// path never touches the converter.
    upsampler: Option<RateConverter>,
    sample_rate: u32,
    samples: [i16; INPUT_SAMPLES],
    used: usize,
    expected: Option<u64>,
}
fn millis(origin: Instant, now: Instant) -> Result<u64, Error> {
    let elapsed = now
        .checked_duration_since(origin)
        .ok_or(Error::ClockReversed)?;
    u64::try_from(elapsed.as_millis()).map_err(|_| Error::GenerationExhausted)
}
/// True when `at` is at least `max_age` before `now`, or implausibly far in
/// the future (beyond `AUDIO_FUTURE_TOLERANCE`) relative to it.
fn aged_out(at: Instant, now: Instant, max_age: Duration) -> bool {
    match now.checked_duration_since(at) {
        Some(age) => age >= max_age,
        None => at.duration_since(now) > AUDIO_FUTURE_TOLERANCE,
    }
}
fn offset_time(at: Instant, offset: usize, rate: u32) -> Instant {
    at + Duration::from_micros(offset as u64 * 1_000_000 / u64::from(rate))
}
fn frame_start(sample_at: Instant, sample_rate: u32, resampled: bool) -> Instant {
    // A codec frame is 40 ms. Subtract the decimator's group delay and, when
    // present, the converter's 24-input-sample lookahead. This keeps the
    // timestamp from becoming younger than the represented audio while still
    // tracking the audio timeline across non-aligned capture blocks.
    let converter_delay = if resampled {
        Duration::from_micros(24 * 1_000_000 / u64::from(sample_rate))
    } else {
        Duration::ZERO
    };
    sample_at
        .checked_sub(FRAME_DURATION + DECIMATOR_DELAY + converter_delay)
        .unwrap_or(sample_at)
}
fn bump(shared: &Shared) -> Result<u64, Error> {
    // CAS loop, not load+store: `Shared` sits behind an `Arc`, so a future
    // `&self` caller must not be able to lose an increment or reuse a
    // generation. Current callers hold `&mut`, but do not rely on that.
    let mut generation = shared.generation.load(Ordering::Acquire);
    loop {
        let Some(next) = generation.checked_add(1) else {
            shared.stopped.store(true, Ordering::Release);
            return Err(Error::GenerationExhausted);
        };
        match shared.generation.compare_exchange_weak(
            generation,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(next),
            Err(actual) => generation = actual,
        }
    }
}
fn clean(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn capture_block_len(rate: u32) -> Option<usize> {
    if !supported_rate(rate) {
        return None;
    }
    let ten_ms = (rate / 100) as usize;
    Some(ten_ms.clamp(1, BLOCK_SAMPLES))
}
pub fn capture_bridge(
    channels: u16,
    now: Instant,
) -> Result<(CaptureCallback, CaptureReader, StopSignal), Error> {
    capture_bridge_rated(channels, 48_000, now)
}
/// `sample_rate` is 48 kHz, or another supported device rate when that is
/// all the device offers. Non-48 blocks are about 10 ms (capped at
/// [`BLOCK_SAMPLES`], so 96 kHz is 5 ms). The reader resamples them to 48 kHz
/// before the speech decimator. Callbacks do not run the converter.
pub fn capture_bridge_rated(
    channels: u16,
    sample_rate: u32,
    now: Instant,
) -> Result<(CaptureCallback, CaptureReader, StopSignal), Error> {
    let Some(block_len) = capture_block_len(sample_rate) else {
        return Err(Error::UnsupportedConfig);
    };
    if !(1..=2).contains(&channels) {
        return Err(Error::UnsupportedConfig);
    }
    let upsampler = if sample_rate == 48_000 {
        None
    } else {
        Some(RateConverter::new(sample_rate, 48_000).ok_or(Error::UnsupportedConfig)?)
    };
    let (producer, consumer) = RingBuffer::new(CAPTURE_BLOCKS);
    let shared = Arc::new(Shared::new(now));
    Ok((
        CaptureCallback {
            producer,
            shared: shared.clone(),
            origin: now,
            channels: channels as usize,
            sample_rate,
            block_len,
            partial: [0.0; BLOCK_SAMPLES],
            used: 0,
            generation: 0,
            sequence: 0,
            first_at: now,
        },
        CaptureReader {
            consumer,
            shared: shared.clone(),
            origin: now,
            generation: 0,
            armed: false,
            began_at_ms: 0,
            decimator: Decimator::new(),
            upsampler,
            sample_rate,
            samples: [0; INPUT_SAMPLES],
            used: 0,
            expected: None,
        },
        StopSignal(shared),
    ))
}
impl CaptureCallback {
    pub fn process<T: Sample>(&mut self, input: &[T], now: Instant)
    where
        f32: FromSample<T>,
    {
        if self.shared.stopped.load(Ordering::Acquire) {
            self.used = 0;
            return;
        }
        // Malformed (non-channel-aligned) buffers fail closed. A well-formed
        // buffer larger than the chunk bound is processed in consecutive
        // bounded chunks instead of latching the bridge stopped: backends
        // whose minimum/default callback exceeds the bound are legitimate,
        // and partial-block state carries across chunks.
        if !input.len().is_multiple_of(self.channels) {
            self.shared.stopped.store(true, Ordering::Release);
            self.used = 0;
            return;
        }
        // Empty notifications do not prove that a stalled device is producing data.
        if input.is_empty() {
            return;
        }
        // The first sample of each chunk was captured one remaining-buffer
        // duration before the callback ran; stamp conservatively early so
        // age/lease checks never understate acoustic age. (The native
        // adapter supplies callback invocation time; see native.rs.)
        let total_frames = (input.len() / self.channels) as u64;
        for (index, chunk) in input
            .chunks(self.channels * MAX_CALLBACK_FRAMES)
            .enumerate()
        {
            let remaining = total_frames - index as u64 * MAX_CALLBACK_FRAMES as u64;
            let stamp = now
                .checked_sub(Duration::from_micros(
                    remaining * 1_000_000 / u64::from(self.sample_rate),
                ))
                .unwrap_or(now);
            self.process_chunk(chunk, stamp, now);
            if self.shared.stopped.load(Ordering::Acquire) {
                self.used = 0;
                return;
            }
        }
    }

    fn process_chunk<T: Sample>(&mut self, input: &[T], stamp: Instant, now: Instant)
    where
        f32: FromSample<T>,
    {
        if self.shared.stopped.load(Ordering::Acquire) {
            self.used = 0;
            return;
        }
        if self.shared.callback(now).is_err() {
            self.used = 0;
            return;
        }
        let Ok(now_ms) = millis(self.origin, now) else {
            return;
        };
        let generation = self.shared.generation.load(Ordering::Acquire);
        let lease = self.shared.lease_ms.load(Ordering::Acquire);
        if lease == 0 || now_ms >= lease {
            self.used = 0;
            return;
        }
        if generation != self.generation {
            self.used = 0;
            self.generation = generation;
        }
        for (frame_index, frame) in input.chunks_exact(self.channels).enumerate() {
            if self.used == 0 {
                // A chunk can contain several capture blocks. Stamp each
                // block at its own position instead of giving the whole
                // chunk the timestamp of its first sample.
                self.first_at = stamp
                    + Duration::from_micros(
                        frame_index as u64 * 1_000_000 / u64::from(self.sample_rate),
                    );
            }
            if self.used >= self.block_len {
                // Invariant guard: `used` resets at block_len below.
                // Fail closed rather than panicking on the realtime thread.
                self.shared.stopped.store(true, Ordering::Release);
                self.used = 0;
                return;
            }
            self.partial[self.used] = frame
                .iter()
                .map(|&x| clean(x.to_sample::<f32>()))
                .sum::<f32>()
                / self.channels as f32;
            self.used += 1;
            if self.used == self.block_len {
                let block = CaptureBlock {
                    samples: self.partial,
                    count: self.block_len as u16,
                    at: self.first_at,
                    generation,
                    sequence: self.sequence,
                };
                if self.producer.push(block).is_err() {
                    self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                }
                let Some(next) = self.sequence.checked_add(1) else {
                    self.shared.stopped.store(true, Ordering::Release);
                    return;
                };
                self.sequence = next;
                self.used = 0;
            }
        }
    }
}
impl CaptureReader {
    fn reset_partial(&mut self) {
        self.decimator.reset();
        if let Some(upsampler) = self.upsampler.as_mut() {
            upsampler.reset();
        }
        self.used = 0;
        self.expected = None;
    }
    fn clear_queue(&mut self) {
        for _ in 0..CAPTURE_BLOCKS {
            if self.consumer.pop().is_err() {
                break;
            }
        }
        self.reset_partial();
    }
    pub fn stop_signal(&self) -> StopSignal {
        StopSignal(self.shared.clone())
    }
    pub fn begin(&mut self, now: Instant) -> Result<CapturePermit, Error> {
        self.release();
        if self.shared.stopped.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }
        let lease = millis(self.origin, now)?
            .checked_add(CAPTURE_LEASE.as_millis() as u64)
            .ok_or(Error::GenerationExhausted)?;
        self.generation = bump(&self.shared)?;
        self.armed = true;
        self.began_at_ms = millis(self.origin, now)?;
        self.shared.lease_ms.store(lease, Ordering::Release);
        Ok(CapturePermit {
            generation: self.generation,
            owner: self.shared.clone(),
        })
    }
    pub fn renew(&mut self, permit: &CapturePermit, now: Instant) -> Result<(), Error> {
        self.check(permit, now)?;
        let lease = millis(self.origin, now)?
            .checked_add(CAPTURE_LEASE.as_millis() as u64)
            .ok_or(Error::GenerationExhausted)?;
        self.shared.lease_ms.store(lease, Ordering::Release);
        Ok(())
    }
    pub fn release(&mut self) {
        self.shared.lease_ms.store(0, Ordering::Release);
        self.armed = false;
        self.clear_queue();
    }
    fn check(&mut self, permit: &CapturePermit, now: Instant) -> Result<(), Error> {
        if let Err(error) = self.shared.check_health(now) {
            self.release();
            return Err(error);
        }
        if !self.armed
            || permit.generation != self.generation
            || !Arc::ptr_eq(&permit.owner, &self.shared)
        {
            return Err(Error::StaleFrame);
        }
        let now_ms = match millis(self.origin, now) {
            Ok(now) => now,
            Err(error) => {
                self.shared.stopped.store(true, Ordering::Release);
                self.release();
                return Err(error);
            }
        };
        let last_callback = self
            .shared
            .last_callback_ms
            .load(Ordering::Acquire)
            .max(self.began_at_ms);
        if now_ms.saturating_sub(last_callback) >= CAPTURE_STALL.as_millis() as u64 {
            self.shared.stopped.store(true, Ordering::Release);
            self.release();
            return Err(Error::Stopped);
        }
        if now_ms >= self.shared.lease_ms.load(Ordering::Acquire) {
            self.release();
            return Err(Error::LeaseExpired);
        }
        Ok(())
    }
    pub fn validate_frame(&mut self, frame: &CapturedFrame, now: Instant) -> Result<(), Error> {
        self.check(&frame.permit, now)?;
        if now
            .checked_duration_since(frame.captured_at)
            .is_none_or(|age| age >= CAPTURE_MAX_AGE)
        {
            return Err(Error::StaleFrame);
        }
        Ok(())
    }
    pub fn next_frame(
        &mut self,
        permit: &CapturePermit,
        now: Instant,
    ) -> Result<Option<CapturedFrame>, Error> {
        self.check(permit, now)?;
        // Limit work even if the producer runs continuously during this call.
        for _ in 0..CAPTURE_BLOCKS {
            let Ok(block) = self.consumer.pop() else {
                break;
            };
            if block.generation != self.generation
                // A concurrent producer may timestamp a block after this
                // call sampled its clock. `aged_out` tolerates that small
                // future skew for assembly; the public pre-send check uses
                // the caller's fresh clock and the strict captured-age rule.
                || aged_out(block.at, now, CAPTURE_MAX_AGE)
            {
                self.reset_partial();
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if self.expected.is_some_and(|n| n != block.sequence) {
                self.reset_partial();
            }
            self.expected = block.sequence.checked_add(1);
            // Any rate can complete a codec frame mid-block. Keep feeding
            // the rest of the block into the next partial frame before
            // returning, and timestamp from the completing sample position.
            let mut ready = None;
            let count = usize::from(block.count).min(BLOCK_SAMPLES);
            if self.upsampler.is_some() {
                for (index, sample) in block.samples.into_iter().take(count).enumerate() {
                    let mut produced = [0.0f32; 16];
                    let mut n = 0;
                    // Scope the borrow so `accept_48k` can take
                    // `&mut self` again below.
                    if let Some(upsampler) = self.upsampler.as_mut() {
                        upsampler.push(sample, |y| {
                            if n < produced.len() {
                                produced[n] = y;
                                n += 1;
                            }
                        });
                    }
                    // The widest upsample is 8 → 48 kHz (6 outputs per input).
                    // Sixteen is a bound, not a normal count; overflow
                    // resynchronizes.
                    if n == produced.len() {
                        self.reset_partial();
                        break;
                    }
                    for sample in produced.into_iter().take(n) {
                        let frame = self.accept_48k(sample, permit, now, block.at, index)?;
                        if ready.is_none() {
                            ready = frame;
                        }
                    }
                }
            } else {
                for (index, sample) in block.samples.into_iter().take(count).enumerate() {
                    let frame = self.accept_48k(sample, permit, now, block.at, index)?;
                    if ready.is_none() {
                        ready = frame;
                    }
                }
            }
            if let Some(frame) = ready {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }
    /// Feed one 48 kHz sample to the speech decimator. Returns a completed
    /// codec frame, after which further samples start the next frame.
    fn accept_48k(
        &mut self,
        sample: f32,
        permit: &CapturePermit,
        now: Instant,
        block_at: Instant,
        index: usize,
    ) -> Result<Option<CapturedFrame>, Error> {
        if let Some(sample) = self.decimator.sample(sample) {
            // Invariant guard: `used` resets at INPUT_SAMPLES below.
            // Resynchronize instead of ever panicking here.
            let Some(slot) = self.samples.get_mut(self.used) else {
                self.reset_partial();
                return Ok(None);
            };
            *slot = sample;
            self.used += 1;
        }
        if self.used != INPUT_SAMPLES {
            return Ok(None);
        }
        self.used = 0;
        let captured_at = frame_start(
            offset_time(block_at, index, self.sample_rate),
            self.sample_rate,
            self.upsampler.is_some(),
        );
        let frame = CapturedFrame {
            samples: self.samples,
            captured_at,
            permit: permit.clone(),
        };
        self.check(permit, now)?;
        if aged_out(frame.captured_at, now, CAPTURE_MAX_AGE) {
            return Err(Error::StaleFrame);
        }
        Ok(Some(frame))
    }
}
impl Drop for CaptureReader {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
struct PlaybackFrame {
    samples: [[i16; DEVICE_FRAME_SAMPLES]; 2],
    /// Valid prefix. 1920 at 48 kHz. Other rates are 40 ms at the device
    /// rate once the converter is primed (the first frame after open/flush
    /// is shorter by the group delay). 96 kHz is 3840, the array bound.
    len: u16,
    at: Instant,
    generation: u64,
}
pub struct PlaybackWriter {
    channels: u16,
    producer: Producer<PlaybackFrame>,
    shared: Arc<Shared>,
    /// Worker-side 48 kHz -> device-rate stages, one per ear. Absent at 48 kHz.
    left: Option<RateConverter>,
    right: Option<RateConverter>,
    pending_left: [i16; DEVICE_FRAME_SAMPLES],
    pending_right: [i16; DEVICE_FRAME_SAMPLES],
}
pub struct PlaybackCallback {
    consumer: Consumer<PlaybackFrame>,
    shared: Arc<Shared>,
    channels: usize,
    current: Option<PlaybackFrame>,
    position: usize,
}
pub fn playback_bridge(
    channels: u16,
) -> Result<(PlaybackWriter, PlaybackCallback, StopSignal), Error> {
    playback_bridge_rated(channels, 48_000)
}
/// `sample_rate` is 48 kHz, or another supported device rate when that is
/// all the device offers. The writer resamples 48 kHz frames before they
/// are queued, so the callback only copies device-rate samples.
pub fn playback_bridge_rated(
    channels: u16,
    sample_rate: u32,
) -> Result<(PlaybackWriter, PlaybackCallback, StopSignal), Error> {
    if !(1..=2).contains(&channels) || !supported_rate(sample_rate) {
        return Err(Error::UnsupportedConfig);
    }
    let (left, right) = if sample_rate == 48_000 {
        (None, None)
    } else {
        (
            Some(RateConverter::new(48_000, sample_rate).ok_or(Error::UnsupportedConfig)?),
            Some(RateConverter::new(48_000, sample_rate).ok_or(Error::UnsupportedConfig)?),
        )
    };
    let (producer, consumer) = RingBuffer::new(PLAYBACK_FRAMES);
    let shared = Arc::new(Shared::new(Instant::now()));
    Ok((
        PlaybackWriter {
            channels,
            producer,
            shared: shared.clone(),
            left,
            right,
            pending_left: [0; DEVICE_FRAME_SAMPLES],
            pending_right: [0; DEVICE_FRAME_SAMPLES],
        },
        PlaybackCallback {
            consumer,
            shared: shared.clone(),
            channels: channels as usize,
            current: None,
            position: 0,
        },
        StopSignal(shared),
    ))
}
impl PlaybackWriter {
    pub fn channels(&self) -> u16 {
        self.channels
    }
    pub fn stop_signal(&self) -> StopSignal {
        StopSignal(self.shared.clone())
    }
    pub fn flush(&mut self) -> Result<(), Error> {
        if let Some(left) = self.left.as_mut() {
            left.reset();
        }
        if let Some(right) = self.right.as_mut() {
            right.reset();
        }
        bump(&self.shared).map(|_| ())
    }
    /// All-or-nothing 40 ms frame enqueue; overflow invalidates the backlog.
    pub fn enqueue(&mut self, samples: &[i16; OUTPUT_SAMPLES], now: Instant) -> Result<(), Error> {
        self.enqueue_stereo(samples, samples, now)
    }
    /// Planar stereo queued atomically, with the same stale/flush bounds as mono.
    /// A one-channel callback averages stereo input; enqueue(mono) is unchanged.
    pub fn enqueue_stereo(
        &mut self,
        left: &[i16; OUTPUT_SAMPLES],
        right: &[i16; OUTPUT_SAMPLES],
        now: Instant,
    ) -> Result<(), Error> {
        self.shared.check_health(now)?;
        let frame = if self.left.is_some() {
            let len = self.resample_frame(left, right);
            if len == 0 {
                // Group delay still filling. The next enqueue emits these
                // samples; queueing a zero-length frame would underrun.
                return Ok(());
            }
            let mut samples = [[0; DEVICE_FRAME_SAMPLES]; 2];
            samples[0][..len].copy_from_slice(&self.pending_left[..len]);
            samples[1][..len].copy_from_slice(&self.pending_right[..len]);
            PlaybackFrame {
                samples,
                len: len as u16,
                at: now,
                generation: self.shared.generation.load(Ordering::Acquire),
            }
        } else {
            let mut samples = [[0; DEVICE_FRAME_SAMPLES]; 2];
            samples[0][..OUTPUT_SAMPLES].copy_from_slice(left);
            samples[1][..OUTPUT_SAMPLES].copy_from_slice(right);
            PlaybackFrame {
                samples,
                len: OUTPUT_SAMPLES as u16,
                at: now,
                generation: self.shared.generation.load(Ordering::Acquire),
            }
        };
        if self.producer.push(frame).is_err() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            self.flush()?;
            return Err(Error::QueueFull);
        }
        Ok(())
    }
    /// 48 kHz planar frame -> device-rate pending buffers. Returns the
    /// number of samples ready to queue (0 while the window fills).
    fn resample_frame(
        &mut self,
        left: &[i16; OUTPUT_SAMPLES],
        right: &[i16; OUTPUT_SAMPLES],
    ) -> usize {
        let mut left_conv = self.left.take();
        let mut right_conv = self.right.take();
        let n = match (left_conv.as_mut(), right_conv.as_mut()) {
            (Some(left_conv), Some(right_conv)) => {
                let left_n = convert_channel(left_conv, left, &mut self.pending_left);
                let right_n = convert_channel(right_conv, right, &mut self.pending_right);
                left_n.min(right_n)
            }
            _ => 0,
        };
        self.left = left_conv;
        self.right = right_conv;
        n
    }
}
fn convert_channel(
    converter: &mut RateConverter,
    input: &[i16; OUTPUT_SAMPLES],
    output: &mut [i16; DEVICE_FRAME_SAMPLES],
) -> usize {
    let mut n = 0;
    for &sample in input {
        converter.push(sample as f32 / 32768.0, |y| {
            if n < DEVICE_FRAME_SAMPLES {
                output[n] = (y.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                n += 1;
            }
        });
    }
    n
}
impl Drop for PlaybackWriter {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
    }
}
impl PlaybackCallback {
    pub fn process<T: Sample + FromSample<f32>>(&mut self, output: &mut [T], now: Instant) {
        // Silence first: every exit path below leaves valid silence behind,
        // including the malformed-buffer path.
        output.fill(T::EQUILIBRIUM);
        if self.shared.stopped.load(Ordering::Acquire) {
            self.current = None;
            return;
        }
        // Malformed buffers fail closed; well-formed oversized buffers are
        // processed in bounded chunks (as in capture), preserving the
        // current frame/position and one total pop bound across chunks.
        if !output.len().is_multiple_of(self.channels) {
            self.shared.stopped.store(true, Ordering::Release);
            self.current = None;
            return;
        }
        if output.is_empty() {
            return;
        }
        let mut pops = 0;
        let mut missing = false;
        for chunk in output.chunks_mut(self.channels * MAX_CALLBACK_FRAMES) {
            missing |= self.process_chunk(chunk, now, &mut pops);
            if self.shared.stopped.load(Ordering::Acquire) {
                self.current = None;
                break;
            }
        }
        if missing {
            self.shared.underruns.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn process_chunk<T: Sample + FromSample<f32>>(
        &mut self,
        output: &mut [T],
        now: Instant,
        pops: &mut usize,
    ) -> bool {
        if self.shared.monitoring_since.load(Ordering::Acquire) != 0
            && self.shared.callback(now).is_err()
        {
            self.current = None;
            return false;
        }
        let mut missing = false;
        for frame in output.chunks_exact_mut(self.channels) {
            loop {
                // Observe concurrent flush/stop before consuming another sample,
                // including a fresh frame enqueued while this callback runs.
                if self.shared.stopped.load(Ordering::Acquire) {
                    self.current = None;
                    return missing;
                }
                let generation = self.shared.generation.load(Ordering::Acquire);
                if self.current.as_ref().is_some_and(|f| {
                    f.generation != generation
                        // The writer can enqueue after the callback samples
                        // its clock; `aged_out` tolerates that small future
                        // skew but not unbounded future timestamps.
                        || aged_out(f.at, now, PLAYBACK_MAX_AGE)
                }) {
                    if self
                        .current
                        .as_ref()
                        .is_some_and(|f| f.generation != generation)
                    {
                        self.shared.invalidated.fetch_add(1, Ordering::Relaxed);
                    }
                    self.current = None;
                    self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                }
                if self.current.is_some()
                    || *pops == PLAYBACK_FRAMES + MAX_CALLBACK_FRAMES / OUTPUT_SAMPLES + 1
                {
                    break;
                }
                *pops += 1;
                match self.consumer.pop() {
                    Ok(packet) => {
                        self.current = Some(packet);
                        self.position = 0;
                    }
                    Err(_) => break,
                }
            }
            // Invariant guard: `position` resets at OUTPUT_SAMPLES when a
            // frame completes. Fail closed to prefilled silence instead of
            // ever panicking on this thread if that ever breaks.
            let sample = self.current.as_ref().and_then(|current| {
                (self.position < usize::from(current.len)).then_some((
                    current.samples[0][self.position],
                    current.samples[1][self.position],
                ))
            });
            if let Some((left, right)) = sample {
                let left = i32::from(left);
                let right = i32::from(right);
                if self.channels == 1 {
                    frame[0] = T::from_sample((left + right) as f32 / 65536.0);
                } else {
                    frame[0] = T::from_sample(left as f32 / 32768.0);
                    frame[1] = T::from_sample(right as f32 / 32768.0);
                }
                self.position += 1;
                if self
                    .current
                    .as_ref()
                    .is_some_and(|current| self.position == usize::from(current.len))
                {
                    self.current = None;
                }
            } else {
                self.current = None;
                missing = true;
                break; // Remaining output was prefilled with silence.
            }
        }
        missing
    }
}
