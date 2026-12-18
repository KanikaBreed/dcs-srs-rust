use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Foreground,
    Background,
    Suspended,
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    NotGranted,
    Granted,
    Denied,
    Revoked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioFocus {
    Gained,
    Lost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Network {
    Online,
    Offline,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ptt {
    Released,
    Held,
}

/// Events supplied by a native Android or iOS adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Lifecycle(Lifecycle),
    Permission(Permission),
    AudioFocus(AudioFocus),
    Network(Network),
    DeviceReady(bool),
    BackgroundPtt(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    PermissionRequired,
    NotReady,
    Stopped,
    PttNotAllowed,
    GenerationExhausted,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PermissionRequired => "microphone permission has not been granted",
            Self::NotReady => "audio focus, network, or output device is not ready",
            Self::Stopped => "session has not been started or has stopped",
            Self::PttNotAllowed => "PTT is not allowed in the current lifecycle state",
            Self::GenerationExhausted => "session generation exhausted; start again",
        })
    }
}
impl std::error::Error for Error {}

/// Lifecycle and audio ownership policy shared by future native adapters.
///
/// Starting and resuming are explicit user/adapter actions. Background entry
/// releases PTT and capture but may keep receive playback. Suspension, permission
/// loss, audio-focus loss, network changes, and device loss silence everything
/// and require an explicit resume or fresh user start. PTT presses, releases,
/// and audio-stopping interruptions advance a generation counter; no event can
/// revive an old PTT hold.
pub struct MobileSession {
    lifecycle: Lifecycle,
    permission: Permission,
    audio_focus: AudioFocus,
    network: Network,
    device_ready: bool,
    user_started: bool,
    background_ptt: bool,
    resume_required: bool,
    ptt: Ptt,
    capture: bool,
    playback: bool,
    generation: u64,
}

impl Default for MobileSession {
    fn default() -> Self {
        Self {
            lifecycle: Lifecycle::Foreground,
            permission: Permission::NotGranted,
            audio_focus: AudioFocus::Gained,
            network: Network::Online,
            device_ready: true,
            user_started: false,
            background_ptt: false,
            resume_required: true,
            ptt: Ptt::Released,
            capture: false,
            playback: false,
            generation: 0,
        }
    }
}

impl MobileSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, event: Event) -> Result<(), Error> {
        match event {
            Event::Lifecycle(lifecycle) => self.set_lifecycle(lifecycle),
            Event::Permission(permission) => self.set_permission(permission),
            Event::AudioFocus(focus) => self.set_audio_focus(focus),
            Event::Network(network) => self.set_network(network),
            Event::DeviceReady(ready) => self.set_device_ready(ready),
            Event::BackgroundPtt(enabled) => self.set_background_ptt(enabled),
        }
    }

    /// Start only after an explicit user action and microphone grant.
    pub fn start_user_session(&mut self) -> Result<(), Error> {
        if self.permission != Permission::Granted {
            return Err(Error::PermissionRequired);
        }
        if !self.ready() {
            return Err(Error::NotReady);
        }
        self.user_started = true;
        self.lifecycle = Lifecycle::Foreground;
        self.resume_required = false;
        self.ptt = Ptt::Released;
        self.capture = false;
        self.playback = self.can_play();
        self.bump()
    }

    /// Resume receive audio after an interruption. This never resumes PTT.
    pub fn resume(&mut self) -> Result<(), Error> {
        if !self.user_started || self.lifecycle == Lifecycle::Stopped {
            return Err(Error::Stopped);
        }
        if self.permission != Permission::Granted {
            return Err(Error::PermissionRequired);
        }
        if !self.ready() {
            return Err(Error::NotReady);
        }
        if self.lifecycle == Lifecycle::Suspended {
            self.lifecycle = Lifecycle::Foreground;
        }
        self.resume_required = false;
        self.ptt = Ptt::Released;
        self.capture = false;
        self.playback = self.can_play();
        self.bump()
    }

    pub fn press_ptt(&mut self) -> Result<(), Error> {
        if !self.can_ptt() {
            return Err(Error::PttNotAllowed);
        }
        self.ptt = Ptt::Held;
        self.capture = true;
        self.bump()
    }

    pub fn release_ptt(&mut self) -> Result<(), Error> {
        if self.ptt == Ptt::Held || self.capture {
            self.ptt = Ptt::Released;
            self.capture = false;
            self.bump()?;
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), Error> {
        self.user_started = false;
        self.lifecycle = Lifecycle::Stopped;
        self.resume_required = true;
        self.silence();
        self.bump()
    }

    fn set_lifecycle(&mut self, lifecycle: Lifecycle) -> Result<(), Error> {
        match lifecycle {
            Lifecycle::Stopped => self.stop(),
            Lifecycle::Suspended => {
                if self.lifecycle == Lifecycle::Suspended {
                    return Ok(());
                }
                self.silence();
                self.lifecycle = Lifecycle::Suspended;
                self.resume_required = true;
                self.bump()
            }
            Lifecycle::Foreground | Lifecycle::Background => {
                self.invalidate_ptt()?;
                self.lifecycle = lifecycle;
                self.playback = self.user_started && !self.resume_required && self.can_play();
                Ok(())
            }
        }
    }

    fn set_permission(&mut self, permission: Permission) -> Result<(), Error> {
        if permission == Permission::Granted {
            self.permission = permission;
            if self.user_started && !self.resume_required {
                self.playback = self.can_play();
            }
            return Ok(());
        }
        self.permission = permission;
        self.user_started = false;
        self.lifecycle = Lifecycle::Stopped;
        self.resume_required = true;
        self.silence();
        self.bump()
    }

    fn set_audio_focus(&mut self, focus: AudioFocus) -> Result<(), Error> {
        if self.audio_focus == focus {
            return Ok(());
        }
        self.audio_focus = focus;
        if focus == AudioFocus::Lost {
            self.silence();
            self.resume_required = true;
            self.bump()?;
        }
        // Regaining focus does not implicitly resume playback or PTT.
        Ok(())
    }

    fn set_network(&mut self, network: Network) -> Result<(), Error> {
        if self.network == network {
            return Ok(());
        }
        self.network = network;
        if network != Network::Online {
            self.silence();
            self.resume_required = true;
            self.bump()?;
        }
        // Returning online likewise requires an explicit resume.
        Ok(())
    }

    fn set_device_ready(&mut self, ready: bool) -> Result<(), Error> {
        if self.device_ready == ready {
            return Ok(());
        }
        self.device_ready = ready;
        if !ready {
            self.silence();
            self.resume_required = true;
            self.bump()?;
        }
        // A replacement device does not implicitly resume audio or PTT.
        Ok(())
    }

    fn set_background_ptt(&mut self, enabled: bool) -> Result<(), Error> {
        if self.background_ptt == enabled {
            return Ok(());
        }
        self.background_ptt = enabled;
        if !enabled && self.lifecycle == Lifecycle::Background {
            self.invalidate_ptt()?;
        }
        Ok(())
    }

    fn invalidate_ptt(&mut self) -> Result<(), Error> {
        if self.ptt == Ptt::Held || self.capture {
            self.ptt = Ptt::Released;
            self.capture = false;
            self.bump()?;
        }
        Ok(())
    }

    fn silence(&mut self) {
        self.ptt = Ptt::Released;
        self.capture = false;
        self.playback = false;
    }

    fn ready(&self) -> bool {
        self.audio_focus == AudioFocus::Gained
            && self.network == Network::Online
            && self.device_ready
    }

    fn can_play(&self) -> bool {
        self.user_started
            && self.permission == Permission::Granted
            && self.ready()
            && !self.resume_required
            && !matches!(self.lifecycle, Lifecycle::Stopped | Lifecycle::Suspended)
    }

    fn can_ptt(&self) -> bool {
        self.can_play()
            && self.ptt == Ptt::Released
            && (self.lifecycle == Lifecycle::Foreground
                || (self.lifecycle == Lifecycle::Background && self.background_ptt))
    }

    fn bump(&mut self) -> Result<(), Error> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(Error::GenerationExhausted)?;
        Ok(())
    }

    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    pub fn permission(&self) -> Permission {
        self.permission
    }
    pub fn audio_focus(&self) -> AudioFocus {
        self.audio_focus
    }
    pub fn network(&self) -> Network {
        self.network
    }
    pub fn device_ready(&self) -> bool {
        self.device_ready
    }
    pub fn user_started(&self) -> bool {
        self.user_started
    }
    pub fn background_ptt(&self) -> bool {
        self.background_ptt
    }
    pub fn resume_required(&self) -> bool {
        self.resume_required
    }
    pub fn ptt(&self) -> Ptt {
        self.ptt
    }
    pub fn capture_active(&self) -> bool {
        self.capture
    }
    pub fn playback_active(&self) -> bool {
        self.playback
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> MobileSession {
        let mut session = MobileSession::new();
        session
            .apply(Event::Permission(Permission::Granted))
            .unwrap();
        session.start_user_session().unwrap();
        session
    }

    #[test]
    fn start_requires_permission_and_explicit_user_action() {
        let mut session = MobileSession::new();
        assert_eq!(session.press_ptt(), Err(Error::PttNotAllowed));
        assert_eq!(session.start_user_session(), Err(Error::PermissionRequired));
        session
            .apply(Event::Permission(Permission::Granted))
            .unwrap();
        session.start_user_session().unwrap();
        assert!(session.playback_active());
        assert!(!session.capture_active());
        assert_eq!(session.ptt(), Ptt::Released);
    }

    #[test]
    fn background_releases_ptt_but_can_keep_receiving() {
        let mut session = started();
        session.press_ptt().unwrap();
        session
            .apply(Event::Lifecycle(Lifecycle::Background))
            .unwrap();
        assert_eq!(session.ptt(), Ptt::Released);
        assert!(!session.capture_active());
        assert!(session.playback_active());
        assert_eq!(session.press_ptt(), Err(Error::PttNotAllowed));
        session.apply(Event::BackgroundPtt(true)).unwrap();
        session.press_ptt().unwrap();
        assert!(session.capture_active());
    }

    #[test]
    fn suspension_requires_resume_and_never_restores_old_ptt() {
        let mut session = started();
        session.press_ptt().unwrap();
        session
            .apply(Event::Lifecycle(Lifecycle::Suspended))
            .unwrap();
        assert!(!session.playback_active());
        assert!(!session.capture_active());
        assert!(session.resume_required());
        assert_eq!(session.press_ptt(), Err(Error::PttNotAllowed));
        session
            .apply(Event::Lifecycle(Lifecycle::Foreground))
            .unwrap();
        assert_eq!(session.press_ptt(), Err(Error::PttNotAllowed));
        session.resume().unwrap();
        assert!(session.playback_active());
        assert_eq!(session.ptt(), Ptt::Released);
        session.press_ptt().unwrap();
        assert!(session.capture_active());
    }

    #[test]
    fn permission_loss_stops_the_session_until_a_fresh_start() {
        let mut session = started();
        session.press_ptt().unwrap();
        session
            .apply(Event::Permission(Permission::Revoked))
            .unwrap();
        assert!(!session.user_started());
        assert_eq!(session.lifecycle(), Lifecycle::Stopped);
        assert!(!session.playback_active());
        assert!(!session.capture_active());
        assert_eq!(session.resume(), Err(Error::Stopped));
        session
            .apply(Event::Permission(Permission::Granted))
            .unwrap();
        session.start_user_session().unwrap();
        session.press_ptt().unwrap();
        assert!(session.capture_active());
    }

    #[test]
    fn focus_network_and_device_loss_require_explicit_resume() {
        for event in [
            Event::AudioFocus(AudioFocus::Lost),
            Event::Network(Network::Changed),
            Event::DeviceReady(false),
        ] {
            let mut session = started();
            session.press_ptt().unwrap();
            session.apply(event).unwrap();
            assert!(!session.playback_active());
            assert!(!session.capture_active());
            assert!(session.resume_required());
            session.resume().unwrap_err();
            session
                .apply(match event {
                    Event::AudioFocus(_) => Event::AudioFocus(AudioFocus::Gained),
                    Event::Network(_) => Event::Network(Network::Online),
                    Event::DeviceReady(_) => Event::DeviceReady(true),
                    _ => unreachable!(),
                })
                .unwrap();
            assert!(!session.playback_active());
            session.resume().unwrap();
            assert!(session.playback_active());
            assert_eq!(session.ptt(), Ptt::Released);
        }
    }

    #[test]
    fn suspension_before_first_start_does_not_block_a_fresh_start() {
        let mut session = MobileSession::new();
        session
            .apply(Event::Permission(Permission::Granted))
            .unwrap();
        session
            .apply(Event::Lifecycle(Lifecycle::Suspended))
            .unwrap();
        session.start_user_session().unwrap();
        assert_eq!(session.lifecycle(), Lifecycle::Foreground);
        assert!(session.playback_active());
        session.press_ptt().unwrap();
        assert!(session.capture_active());
    }

    #[test]
    fn stop_and_generation_invalidate_old_input() {
        let mut session = started();
        let initial = session.generation();
        session.press_ptt().unwrap();
        assert!(session.generation() > initial);
        session.release_ptt().unwrap();
        assert_eq!(session.ptt(), Ptt::Released);
        session.stop().unwrap();
        assert!(!session.user_started());
        assert_eq!(session.press_ptt(), Err(Error::PttNotAllowed));
        assert_eq!(session.resume(), Err(Error::Stopped));
        session.start_user_session().unwrap();
        session.press_ptt().unwrap();
        assert!(session.capture_active());
    }
}
