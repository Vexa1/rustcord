use std::{
    mem,
    ptr::{null, NonNull},
    vec::IntoIter as VecIntoIter,
};

use objc2_core_audio::{
    kAudioHardwareNoError, kAudioHardwarePropertyDefaultInputDevice,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    AudioDeviceID, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress,
};

use objc2_core_foundation::{CFRetained, CFString};

use super::{check_os_status, Device};
pub use crate::iter::{SupportedInputConfigs, SupportedOutputConfigs};
use crate::{traits::DeviceTrait, Error};

unsafe fn audio_devices() -> Result<Vec<AudioDeviceID>, Error> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDevices,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };

    macro_rules! try_status_or_return {
        ($status:expr) => {
            if $status != kAudioHardwareNoError as i32 {
                return Err(check_os_status($status).unwrap_err());
            }
        };
    }

    let mut data_size = 0u32;
    let status = AudioObjectGetPropertyDataSize(
        kAudioObjectSystemObject as AudioObjectID,
        NonNull::from(&property_address),
        0,
        null(),
        NonNull::from(&mut data_size),
    );
    try_status_or_return!(status);

    let device_count = data_size / mem::size_of::<AudioDeviceID>() as u32;
    let mut audio_devices = vec![];
    audio_devices.reserve_exact(device_count as usize);

    let status = AudioObjectGetPropertyData(
        kAudioObjectSystemObject as AudioObjectID,
        NonNull::from(&property_address),
        0,
        null(),
        NonNull::from(&mut data_size),
        NonNull::new(audio_devices.as_mut_ptr()).unwrap().cast(),
    );
    try_status_or_return!(status);

    audio_devices.set_len(device_count as usize);

    Ok(audio_devices)
}

pub struct Devices(VecIntoIter<AudioDeviceID>);

impl Devices {
    pub fn new() -> Result<Self, Error> {
        let mut devices = unsafe { audio_devices() }?;
        // RustCord: its own sound device, and what it joins with the speakers, aren't the
        // user's to choose.
        devices.retain(|id| {
            let device = Device { audio_device_id: *id, is_default_output: false };
            !device.id().is_ok_and(|id| id.id().starts_with(STREAM_SOUND_UID))
        });
        Ok(Self(devices.into_iter()))
    }
}

impl Iterator for Devices {
    type Item = Device;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|id| Self::Item {
            audio_device_id: id,
            is_default_output: false,
        })
    }
}

pub fn default_input_device() -> Option<Device> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultInputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };

    let mut audio_device_id: AudioDeviceID = 0;
    let data_size = mem::size_of::<AudioDeviceID>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&property_address),
            0,
            null(),
            NonNull::from(&data_size),
            NonNull::from(&mut audio_device_id).cast(),
        )
    };
    if status != kAudioHardwareNoError {
        return None;
    }

    let device = Device {
        audio_device_id,
        is_default_output: false,
    };
    Some(device)
}

/// RustCord: its own sound device (`crates/stream-sound-driver`), the Mac's output while a
/// stream has sound: what is played there goes to the speakers and to the stream.
const STREAM_SOUND_UID: &str = "dev.RustCord.StreamSound";

/// RustCord: the speakers behind [`STREAM_SOUND_UID`].
fn speakers_behind(device: &Device) -> Option<Device> {
    const SPEAKERS: u32 = u32::from_be_bytes(*b"rcsp");
    let address = AudioObjectPropertyAddress {
        mSelector: SPEAKERS,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut uid: *mut CFString = std::ptr::null_mut();
    let mut size = mem::size_of::<*mut CFString>() as u32;
    // SAFETY: the property is a CFString that the caller owns.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device.audio_device_id,
            NonNull::from(&address),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(&mut uid).cast(),
        )
    };
    if status != kAudioHardwareNoError {
        return None;
    }
    // SAFETY: as above.
    let uid = unsafe { CFRetained::from_raw(NonNull::new(uid)?) }.to_string();
    Devices::new().ok()?.find(|device| device.id().is_ok_and(|id| id.id() == uid))
}

pub fn default_output_device() -> Option<Device> {
    let device = system_default_output_device()?;
    // RustCord: its own sound (the call, above all) must not go into its stream, so
    // while that listens in, the default output is the speakers behind it.
    if device.id().is_ok_and(|id| id.id() == STREAM_SOUND_UID) {
        if let Some(speakers) = speakers_behind(&device) {
            return Some(Device { is_default_output: true, ..speakers });
        }
    }
    Some(device)
}

fn system_default_output_device() -> Option<Device> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };

    let mut audio_device_id: AudioDeviceID = 0;
    let data_size = mem::size_of::<AudioDeviceID>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&property_address),
            0,
            null(),
            NonNull::from(&data_size),
            NonNull::from(&mut audio_device_id).cast(),
        )
    };
    if status != kAudioHardwareNoError {
        return None;
    }

    let device = Device {
        audio_device_id,
        is_default_output: true,
    };
    Some(device)
}
