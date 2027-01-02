//! RustCord: recording what another device plays isn't built in. It takes the process taps of
//! macOS 14.2, and naming those functions keeps a program from starting on anything older;
//! RustCord doesn't offer it on macOS.
use super::device::Device;
use crate::{Error, ErrorKind};

#[derive(PartialEq, Eq)]
pub struct LoopbackDevice {
    pub aggregate_device: Device,
}

impl LoopbackDevice {
    pub fn from_device(_device: &Device) -> Result<Self, Error> {
        Err(ErrorKind::UnsupportedOperation.into())
    }
}
