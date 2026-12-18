//! Platform-neutral mobile lifecycle preparation.
//!
//! This crate contains no Android or iOS SDK calls and opens no devices or
//! network connections. Native adapters will translate platform events into
//! [`Event`] values and use the session state to release audio and PTT on
//! interruptions. Physical-device behavior is intentionally not claimed.

mod lifecycle;
pub use lifecycle::{AudioFocus, Error, Event, Lifecycle, MobileSession, Network, Permission, Ptt};
