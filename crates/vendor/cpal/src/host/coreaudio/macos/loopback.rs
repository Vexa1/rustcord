//! Loopback recording (recording system audio output).
//!
//! RustCord patch: upstream cpal 0.18.2 creates a Core Audio process tap
//! (`AudioHardwareCreateProcessTap` and `CATapDescription`), which macOS added
//! in 14.2. The calls are linked into every macOS build, so on macOS 10.15
//! (Catalina) dyld cannot load RustCord at all. RustCord does not offer
//! system-audio capture on macOS, so this reports it as unsupported instead.

use super::device::Device;
use crate::{Error, ErrorKind};

/// An aggregate device with tap for recording system output.
///
/// Its main difference with [`Device`] is that it's destroyed when dropped.
///
/// It also doesn't implement the [`DeviceTrait`] as users shouldn't be using it. Its
/// main purpose is to destroy the created aggregate device when loopback recording
/// is done.
#[derive(PartialEq, Eq)]
pub struct LoopbackDevice {
    pub aggregate_device: Device,
}

impl LoopbackDevice {
    /// Create a [`LoopbackDevice`] that records the sound
    /// output of `device`.
    ///
    /// Unsupported: process taps need macOS 14.2 or newer.
    pub fn from_device(_device: &Device) -> Result<Self, Error> {
        Err(ErrorKind::UnsupportedOperation.into())
    }
}
