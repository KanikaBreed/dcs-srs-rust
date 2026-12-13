#![forbid(unsafe_code)]
//! UI ownership and worker freshness; neither can revive an interrupted hold.
use srs_toc::held::{Action, HeldPtt, Input};
use std::time::{Duration, Instant, SystemTime};

pub const FRESHNESS: Duration = Duration::from_millis(150);
#[derive(Clone, Copy)]
pub struct Intent {
    pub generation: u64,
    pub radio: Option<usize>,
    pub at: Instant,
    /// Currently selected radio slot (1..=10), published even while no
    /// input is held so VOX can transmit on the selected radio.
    pub selected: usize,
}
pub struct UiInput {
    keys: [HeldPtt; 3],
    background: srs_input::Gate,
    /// Joystick modifier currently held with the background
    /// button: routes the background hold to the intercom radio.
    background_intercom: bool,
    owner: Option<usize>,
    generation: u64,
    last_tick: Instant,
    last_wall: SystemTime,
    quiet_since: Option<Instant>,
}
impl UiInput {
    pub fn new(now: Instant) -> Self {
        Self {
            keys: [HeldPtt::default(), HeldPtt::default(), HeldPtt::default()],
            background: srs_input::Gate::default(),
            background_intercom: false,
            owner: None,
            generation: 0,
            last_tick: now,
            last_wall: SystemTime::now(),
            quiet_since: Some(now),
        }
    }
    pub fn invalidate(&mut self, now: Instant) {
        self.background.invalidate_at(now);
        self.background_intercom = false;
        for key in &mut self.keys {
            key.event(Input::Invalidate, now);
        }
        self.owner = None;
        self.generation = self.generation.wrapping_add(1);
    }
    pub fn focus(&mut self, focused: bool, now: Instant) {
        self.invalidate_foreground(now);
        for key in &mut self.keys {
            key.event(
                if focused {
                    Input::FocusGained
                } else {
                    Input::FocusLost
                },
                now,
            );
        }
    }
    pub fn invalidate_foreground(&mut self, now: Instant) {
        for key in &mut self.keys {
            key.event(Input::Invalidate, now);
        }
        if self.owner.is_some_and(|source| source < 3) {
            self.owner = None;
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn invalidate_background(&mut self) {
        self.background.invalidate();
        self.background_intercom = false;
        if self.owner == Some(3) {
            self.owner = None;
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn background(&mut self, sample: &srs_input::Snapshot, now: Instant) {
        if self.quiet_since.is_some() {
            self.background.invalidate_at(now);
        } else {
            self.background
                .update(sample, now, std::time::SystemTime::now());
        }
        self.background_intercom = sample.intercom && self.background.held();
        if self.background.held() {
            match self.owner {
                None => {
                    self.owner = Some(3);
                    self.generation = self.generation.wrapping_add(1);
                }
                Some(3) => (),
                Some(_) => self.background.invalidate(),
            }
        } else if self.owner == Some(3) {
            self.owner = None;
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn event(&mut self, source: usize, input: Input, now: Instant) {
        if source >= self.keys.len() {
            return;
        }
        if now.saturating_duration_since(self.last_tick) >= FRESHNESS {
            // Only the transition into quiet invalidates: re-invalidating
            // while already quiet would destroy a Release calibration fed
            // during quiet (see below).
            if self.quiet_since.is_none() {
                self.invalidate(now);
            }
            self.quiet_since = Some(now);
        }
        if self.quiet_since.is_some() {
            self.quiet_since = Some(now);
            // Calibration still advances during quiet: a Release/FocusLost/
            // Invalidate teaches the key its physical state, so the user
            // does not need a second tap after a stall. Presses and repeats
            // remain suppressed, so nothing can transmit from queued events.
            if matches!(input, Input::Release | Input::FocusLost | Input::Invalidate) {
                self.keys[source].event(input, now);
            }
            return;
        }
        let action = self.keys[source].event(input, now);
        match action {
            Action::Press if self.owner.is_none() => {
                self.owner = Some(source);
                self.generation = self.generation.wrapping_add(1);
            }
            Action::Press => {
                // Do not switch owners while a different input is held.
                self.keys[source].event(Input::Invalidate, now);
            }
            Action::Release if self.owner == Some(source) => {
                self.owner = None;
                self.generation = self.generation.wrapping_add(1);
            }
            _ => (),
        }
    }
    pub fn tick(&mut self, now: Instant) {
        self.tick_at(now, SystemTime::now());
    }
    fn tick_at(&mut self, now: Instant, wall: SystemTime) {
        if now.saturating_duration_since(self.last_tick) >= FRESHNESS
            || !wall
                .duration_since(self.last_wall)
                .is_ok_and(|gap| gap < FRESHNESS)
        {
            // Transition-only invalidation, as in `event`: a stale tick
            // during quiet must not undo Release calibration.
            if self.quiet_since.is_none() {
                self.invalidate(now);
            }
            self.quiet_since = Some(now);
        } else if self
            .quiet_since
            .is_some_and(|at| now.saturating_duration_since(at) >= FRESHNESS)
        {
            self.quiet_since = None;
        }
        self.last_tick = now;
        self.last_wall = wall;
        if let Some(source) = self.owner
            && source < 3
            && self.keys[source].tick(now) == Action::Release
        {
            self.invalidate(now);
        }
    }
    pub fn intent(&self, radio: usize, now: Instant) -> Intent {
        // Joystick modifier + background button routes to the
        // intercom (slot 0), like the foreground intercom PTT.
        let held_radio = match self.owner {
            Some(3) if self.background_intercom => Some(0),
            Some(_) => Some(radio),
            None => None,
        };
        Intent {
            generation: self.generation,
            radio: held_radio,
            at: now,
            selected: radio,
        }
    }
    /// Foreground keys calibrated (pad/Space/F-key can start a hold).
    pub fn armed_foreground(&self) -> bool {
        self.keys.iter().any(HeldPtt::armed) && self.quiet_since.is_none()
    }
    /// Background binding calibrated (its own key/button can start a hold).
    pub fn armed_background(&self) -> bool {
        self.background.armed() && self.quiet_since.is_none()
    }
}

#[derive(Default)]
pub struct Lease {
    generation: Option<u64>,
    active: bool,
}
#[derive(Debug, PartialEq)]
pub enum Update {
    Press(usize),
    Renew,
    Release,
}
impl Lease {
    /// Consume even an ineligible generation, so readiness/freshness recovery
    /// cannot start a previously held action.
    pub fn update(&mut self, intent: Intent, ready: bool, now: Instant) -> Update {
        let fresh = now.saturating_duration_since(intent.at) < FRESHNESS;
        let new = self.generation != Some(intent.generation);
        self.generation = Some(intent.generation);
        if !fresh || !ready || intent.radio.is_none() {
            self.active = false;
            return Update::Release;
        }
        if new {
            self.active = true;
            Update::Press(intent.radio.unwrap_or(0))
        } else if self.active {
            Update::Renew
        } else {
            Update::Release
        }
    }
    pub fn revoke(&mut self) {
        self.active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_hold_survives_focus_change_but_edits_stale_samples_and_source_loss_release() {
        let start = Instant::now();
        let mut ui = UiInput::new(start);
        for ms in [50, 100, 150, 200] {
            ui.tick(start + Duration::from_millis(ms));
        }
        let mut now = start + Duration::from_millis(200);
        let mut sample = srs_input::Snapshot {
            at: now,
            state: srs_input::State::Ready,
            level: srs_input::Level::Released,
            ..Default::default()
        };
        ui.background(&sample, now);
        sample.level = srs_input::Level::Held;
        sample.sequence += 1;
        ui.background(&sample, now);
        assert_eq!(ui.intent(1, now).radio, Some(1));
        ui.focus(false, now);
        assert_eq!(ui.intent(1, now).radio, Some(1));
        for _ in 0..140 {
            now += Duration::from_millis(50);
            ui.tick(now);
            sample.at = now;
            sample.wall = std::time::SystemTime::now();
            ui.background(&sample, now);
            assert_eq!(ui.intent(1, now).radio, Some(1));
        }
        ui.invalidate(now);
        ui.background(&sample, now);
        assert_eq!(ui.intent(1, now).radio, None);
        sample.level = srs_input::Level::Released;
        sample.sequence += 1;
        sample.at = now - Duration::from_millis(1);
        ui.background(&sample, now);
        assert!(
            !ui.armed_foreground() && !ui.armed_background(),
            "pre-edit release sample cannot rearm"
        );
        sample.at = now;
        ui.background(&sample, now);
        sample.level = srs_input::Level::Held;
        sample.sequence += 1;
        ui.background(&sample, now);
        assert_eq!(ui.intent(1, now).radio, Some(1));
        ui.invalidate_background();
        assert_eq!(ui.intent(1, now).radio, None);
    }
    #[test]
    fn joystick_modifier_routes_background_hold_to_intercom() {
        let start = Instant::now();
        let mut ui = UiInput::new(start);
        for ms in [50, 100, 150, 200] {
            ui.tick(start + Duration::from_millis(ms));
        }
        let now = start + Duration::from_millis(200);
        let mut sample = srs_input::Snapshot {
            at: now,
            state: srs_input::State::Ready,
            level: srs_input::Level::Released,
            ..Default::default()
        };
        ui.background(&sample, now);
        sample.level = srs_input::Level::Held;
        sample.sequence += 1;
        ui.background(&sample, now);
        assert_eq!(
            ui.intent(2, now).radio,
            Some(2),
            "plain background hold uses the selected radio"
        );
        sample.intercom = true;
        sample.sequence += 1;
        ui.background(&sample, now);
        assert_eq!(
            ui.intent(2, now).radio,
            Some(0),
            "modifier held routes to the intercom"
        );
        sample.intercom = false;
        sample.sequence += 1;
        ui.background(&sample, now);
        assert_eq!(
            ui.intent(2, now).radio,
            Some(2),
            "modifier release returns to the selected radio"
        );
        ui.invalidate_background();
        assert_eq!(ui.intent(2, now).radio, None);
    }
    #[test]
    fn wall_clock_resume_releases_focused_keyboard_even_if_monotonic_did_not_advance() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let mut ui = UiInput::new(now);
        for ms in [50, 100, 150, 200] {
            ui.tick_at(now + Duration::from_millis(ms), wall);
        }
        let now = now + Duration::from_millis(200);
        ui.event(2, Input::Release, now);
        ui.event(2, Input::Press, now);
        assert_eq!(ui.intent(1, now).radio, Some(1));
        ui.tick_at(now, wall + Duration::from_secs(600));
        assert_eq!(ui.intent(1, now).radio, None);
        ui.event(2, Input::Press, now);
        assert_eq!(ui.intent(1, now).radio, None);
    }
    #[test]
    fn expired_or_pre_registration_hold_cannot_revive() {
        let now = Instant::now();
        let mut lease = Lease::default();
        let mut intent = Intent {
            generation: 1,
            radio: Some(2),
            at: now,
            selected: 2,
        };
        assert_eq!(lease.update(intent, false, now), Update::Release);
        assert_eq!(lease.update(intent, true, now), Update::Release);
        intent.generation += 1;
        assert_eq!(lease.update(intent, true, now), Update::Press(2));
        assert_eq!(lease.update(intent, true, now + FRESHNESS), Update::Release);
        intent.at = now + FRESHNESS;
        assert_eq!(lease.update(intent, true, intent.at), Update::Release);
        intent.generation += 1;
        assert_eq!(lease.update(intent, true, intent.at), Update::Press(2));
        lease.revoke();
        assert_eq!(lease.update(intent, true, intent.at), Update::Release);
    }
    #[test]
    fn stall_discards_queued_press_and_uses_quiet_release_to_calibrate() {
        let now = Instant::now();
        let mut ui = UiInput::new(now);
        for ms in [50, 100, 150, 200] {
            ui.tick(now + Duration::from_millis(ms));
        }
        let at = now + Duration::from_millis(200);
        ui.event(0, Input::Release, at);
        ui.event(0, Input::Press, at);
        assert_eq!(ui.intent(1, at).radio, Some(1));
        let at = at + Duration::from_secs(1);
        ui.event(0, Input::Release, at);
        ui.event(0, Input::Press, at);
        assert_eq!(ui.intent(1, at).radio, None);
        for ms in [0, 50, 100, 150, 200] {
            ui.tick(at + Duration::from_millis(ms));
        }
        let at = at + Duration::from_millis(200);
        // The Release observed during quiet calibrated the key, so the next
        // post-quiet press works without a second tap. A repeat still does
        // nothing on its own.
        ui.event(0, Input::Repeat, at);
        assert_eq!(ui.intent(1, at).radio, None);
        ui.event(0, Input::Press, at);
        assert_eq!(ui.intent(1, at).radio, Some(1));
        ui.focus(false, at);
        ui.focus(true, at);
        ui.event(0, Input::Repeat, at);
        assert_eq!(ui.intent(1, at).radio, None);
    }
}
