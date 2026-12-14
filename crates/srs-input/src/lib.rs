//! Desktop input only. No audio, recording, keyboard text, or network session.
mod joystick;
#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows;
mod worker;
#[cfg(target_os = "linux")]
mod x11;
use std::time::{Duration, Instant, SystemTime};
pub use worker::Worker;

/// Shared desktop/portal identity; matches the development launcher's filename.
pub const APPLICATION_ID: &str = "io.github.KanikaBreed.DcsSrsRust";

pub const POLL: Duration = Duration::from_millis(20);
pub const FRESHNESS: Duration = Duration::from_millis(150);
pub const PORTAL_HOLD_LIMIT: Duration = Duration::from_secs(120);
/// Maximum continuous background hold for every adapter (portal edges and
/// polled state alike). A wedged key/button can therefore never transmit
/// indefinitely; re-arming requires a freshly observed release.
pub const MAX_BACKGROUND_HOLD: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    ScanJoysticks,
    Keyboard {
        key: u8,
        modifiers: u8,
        description: String,
        /// Optional second chord `(key, modifiers)` routing to the
        /// intercom radio while held (background-keyboard mirror of
        /// the joystick modifier). Must differ from the main chord.
        intercom: Option<(u8, u8)>,
    },
    Joystick {
        instance: u32,
        button: u32,
        /// Optional modifier button: while it is held together
        /// with `button`, the press routes to the intercom radio
        /// (upstream modifier-binding role, e.g. ModifierIntercomPTT).
        modifier: Option<u32>,
        /// Optional axis trigger (ORed with the button): the press
        /// also holds while this axis exceeds +0.5.
        axis: Option<u32>,
        /// Optional POV-hat trigger `(hat index, SDL direction
        /// bitmask)` (ORed with the button/axis): the press also
        /// holds while the hat reports every bit in the mask
        /// (upstream binds POV directions like buttons,
        /// `InputDeviceManager` at d01f540c).
        pov: Option<(u32, u8)>,
    },
}
impl Mode {
    fn valid(&self) -> bool {
        match self {
            Self::Keyboard {
                key,
                modifiers,
                description,
                intercom,
            } => {
                (1..=12).contains(key)
                    && *modifiers < 16
                    && !description.is_empty()
                    && description.len() <= 512
                    && intercom.is_none_or(|(ikey, imods)| {
                        (1..=12).contains(&ikey)
                            && imods < 16
                            && (ikey, imods) != (*key, *modifiers)
                    })
            }
            Self::Joystick {
                button,
                modifier,
                axis,
                pov,
                ..
            } => {
                *button < 128
                    && modifier.is_none_or(|modifier| modifier < 128 && modifier != *button)
                    && axis.is_none_or(|axis| axis < 128)
                    && pov.is_none_or(|(hat, mask)| hat < 128 && (1..=15).contains(&mask))
            }
            _ => true,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Level {
    #[default]
    Unknown,
    Released,
    Held,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Off,
    Starting,
    Ready,
    Unavailable,
    Denied,
    Disconnected,
    Failed,
}
#[derive(Clone, Debug)]
pub struct Device {
    pub instance: u32,
    pub guid: String,
    pub name: String,
    pub buttons: u32,
    pub axes: u32,
    pub hats: u32,
}
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub revision: u64,
    pub epoch: u64,
    pub sequence: u64,
    pub level: Level,
    pub state: State,
    pub at: Instant,
    pub wall: SystemTime,
    pub devices: Vec<Device>,
    pub trigger: String,
    /// Joystick modifier currently held with the PTT button
    /// (intercom routing); adapters without modifiers report false.
    pub intercom: bool,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            epoch: 0,
            sequence: 0,
            level: Level::Unknown,
            state: State::Off,
            at: Instant::now(),
            wall: SystemTime::now(),
            devices: vec![],
            trigger: String::new(),
            intercom: false,
        }
    }
}
/// Accept physical state only after release; stalls and skipped edges cannot
/// resume a hold. This policy has no dependence on window focus or audio APIs.
#[derive(Default)]
pub struct Gate {
    epoch: Option<(u64, u64)>,
    sequence: u64,
    armed: bool,
    held: bool,
    held_since: Option<Instant>,
    after: Option<Instant>,
}
impl Gate {
    pub fn invalidate(&mut self) {
        self.invalidate_at(Instant::now());
    }
    pub fn invalidate_at(&mut self, now: Instant) {
        self.after = Some(now);
        self.clear();
    }
    fn clear(&mut self) {
        self.armed = false;
        self.held = false;
        self.held_since = None;
    }
    pub fn held(&self) -> bool {
        self.held
    }
    pub fn armed(&self) -> bool {
        self.armed
    }
    pub fn update(&mut self, sample: &Snapshot, now: Instant, wall: SystemTime) {
        let age_ok = now
            .checked_duration_since(sample.at)
            .is_some_and(|age| age < FRESHNESS)
            && wall
                .duration_since(sample.wall)
                .is_ok_and(|age| age < FRESHNESS);
        let epoch = (sample.revision, sample.epoch);
        if self.epoch != Some(epoch) || sample.sequence > self.sequence.saturating_add(1) {
            self.clear();
        }
        self.epoch = Some(epoch);
        self.sequence = sample.sequence;
        if !age_ok
            || sample.state != State::Ready
            || sample.level == Level::Unknown
            || self.after.is_some_and(|after| sample.at < after)
        {
            self.clear();
        } else if sample.level == Level::Released {
            self.after = None;
            self.armed = true;
            self.held = false;
            self.held_since = None;
        } else {
            if self.armed && !self.held {
                self.held_since = Some(now);
            }
            if self
                .held_since
                .is_some_and(|since| now.saturating_duration_since(since) >= MAX_BACKGROUND_HOLD)
            {
                // Cap reached: drop the hold and require a freshly observed
                // release before another can start (via `after` + `armed`).
                self.after = Some(now);
                self.clear();
            } else {
                self.held = self.armed;
            }
        }
    }
}

pub(crate) fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
        .take(80)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_hold_outlives_foreground_cap_but_not_stale_or_interrupted_input() {
        let mut sample = Snapshot {
            state: State::Ready,
            level: Level::Held,
            ..Snapshot::default()
        };
        let mut gate = Gate::default();
        gate.update(&sample, sample.at, sample.wall);
        assert!(!gate.held());
        sample.level = Level::Released;
        sample.sequence += 1;
        gate.update(&sample, sample.at, sample.wall);
        sample.level = Level::Held;
        sample.sequence += 1;
        for _ in 0..1000 {
            sample.at += POLL;
            sample.wall += POLL;
            gate.update(&sample, sample.at, sample.wall);
            assert!(gate.held());
        }
        gate.update(&sample, sample.at + FRESHNESS, sample.wall + FRESHNESS);
        assert!(!gate.held());
        sample.at += FRESHNESS;
        sample.wall += FRESHNESS;
        gate.update(&sample, sample.at, sample.wall);
        assert!(!gate.held());
        sample.level = Level::Released;
        sample.sequence += 1;
        gate.update(&sample, sample.at, sample.wall);
        sample.level = Level::Held;
        sample.sequence += 1;
        gate.update(&sample, sample.at, sample.wall);
        assert!(gate.held());
        sample.sequence += 2;
        gate.update(&sample, sample.at, sample.wall);
        assert!(
            !gate.held(),
            "unseen release/press must not restart transmission"
        );
    }
    #[test]
    fn background_hold_is_capped_and_needs_a_fresh_release() {
        let mut gate = Gate::default();
        let mut sample = Snapshot {
            state: State::Ready,
            level: Level::Released,
            ..Snapshot::default()
        };
        gate.update(&sample, sample.at, sample.wall);
        sample.level = Level::Held;
        sample.sequence += 1;
        let steps = (MAX_BACKGROUND_HOLD.as_millis() / POLL.as_millis()) as usize;
        for _ in 0..steps {
            sample.at += POLL;
            sample.wall += POLL;
            gate.update(&sample, sample.at, sample.wall);
            assert!(gate.held(), "hold dropped before the cap");
        }
        // One more poll crosses the cap: the hold must drop and stay down
        // while the (wedged) input still reports Held.
        sample.at += POLL;
        sample.wall += POLL;
        gate.update(&sample, sample.at, sample.wall);
        assert!(!gate.held(), "hold outlived the background cap");
        sample.at += POLL;
        sample.wall += POLL;
        gate.update(&sample, sample.at, sample.wall);
        assert!(!gate.held());
        // A freshly observed release re-arms the gate.
        sample.level = Level::Released;
        sample.sequence += 1;
        gate.update(&sample, sample.at, sample.wall);
        sample.level = Level::Held;
        sample.sequence += 1;
        gate.update(&sample, sample.at, sample.wall);
        assert!(gate.held());
    }
    #[test]
    fn sleep_wall_clock_and_backend_restarts_invalidate_even_with_fresh_monotonic_time() {
        let mut gate = Gate::default();
        let mut sample = Snapshot {
            state: State::Ready,
            level: Level::Released,
            ..Snapshot::default()
        };
        gate.update(&sample, sample.at, sample.wall);
        sample.level = Level::Held;
        sample.sequence += 1;
        gate.update(&sample, sample.at, sample.wall);
        assert!(gate.held());
        gate.update(&sample, sample.at, sample.wall + Duration::from_secs(600));
        assert!(!gate.held());
        sample.epoch += 1;
        gate.update(&sample, sample.at, sample.wall);
        assert!(!gate.held());
    }
}
