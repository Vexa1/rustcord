//! What the Mac plays, for a shared screen, without what RustCord plays.
//!
//! Before macOS 14 no program may listen to the others. A virtual sound cable can: an output
//! whose sound comes back as an input (BlackHole, free and from its makers, installed once).
//! While a share has sound, the Mac's output is a "multi-output device" made here of the
//! speakers and the cable: everything is heard as before, and arrives in the cable too.
//! RustCord itself goes on playing to the speakers alone (`crates/vendor/cpal` and
//! [`own_output`]), so nobody hears themselves come back.
use crate::cf::{array, dictionary, int, Owned, Ref};
use objc2_foundation::NSString;
use std::ptr::{from_ref, null};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The multi-output device's lasting name. (`crates/vendor/cpal` knows it too.)
const OURS: &str = "dev.RustCord.StreamSound";
const NAME: &str = "RustCord Stream";

const SYSTEM: u32 = 1;
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const INPUT: u32 = u32::from_be_bytes(*b"inpt");
const OUTPUT: u32 = u32::from_be_bytes(*b"outp");
const DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"dOut");
const UID: u32 = u32::from_be_bytes(*b"uid ");
const OBJECT_NAME: u32 = u32::from_be_bytes(*b"lnam");
const STREAMS: u32 = u32::from_be_bytes(*b"stm#");
const MAIN_SUB_DEVICE: u32 = u32::from_be_bytes(*b"amst");

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(object: u32, address: *const Address, qualifier_size: u32, qualifier: Ref, size: *mut u32) -> i32;
    fn AudioObjectGetPropertyData(object: u32, address: *const Address, qualifier_size: u32, qualifier: Ref, size: *mut u32, data: *mut std::ffi::c_void) -> i32;
    fn AudioObjectSetPropertyData(object: u32, address: *const Address, qualifier_size: u32, qualifier: Ref, size: u32, data: Ref) -> i32;
    fn AudioHardwareCreateAggregateDevice(description: Ref, device: *mut u32) -> i32;
    fn AudioHardwareDestroyAggregateDevice(device: u32) -> i32;
}

fn size(object: u32, selector: u32, scope: u32) -> usize {
    let mut size = 0;
    let address = Address { selector, scope, element: 0 };
    // SAFETY: valid pointers for the length of the call.
    let status = unsafe { AudioObjectGetPropertyDataSize(object, &address, 0, null(), &mut size) };
    if status == 0 { size as usize } else { 0 }
}

/// A property that is a list of numbers (or one).
fn numbers(object: u32, selector: u32) -> Vec<u32> {
    let mut list = vec![0u32; size(object, selector, GLOBAL) / 4];
    let mut size = (list.len() * 4) as u32;
    let address = Address { selector, scope: GLOBAL, element: 0 };
    // SAFETY: room for `size` bytes; it comes back as how many were written.
    let status = unsafe { AudioObjectGetPropertyData(object, &address, 0, null(), &mut size, list.as_mut_ptr().cast()) };
    list.truncate(if status == 0 { size as usize / 4 } else { 0 });
    list
}

fn text(object: u32, selector: u32) -> Option<String> {
    let mut string: Ref = null();
    let mut size = size_of::<Ref>() as u32;
    let address = Address { selector, scope: GLOBAL, element: 0 };
    // SAFETY: these properties are CFStrings, which the caller releases (`Owned`), and a
    // CFString is an NSString.
    unsafe {
        if AudioObjectGetPropertyData(object, &address, 0, null(), &mut size, (&raw mut string).cast()) != 0 || string.is_null() {
            return None;
        }
        let string = Owned(string);
        Some((*string.0.cast::<NSString>()).to_string())
    }
}

fn devices() -> Vec<u32> {
    numbers(SYSTEM, DEVICES)
}

fn find(uid: &str) -> Option<u32> {
    devices().into_iter().find(|device| text(*device, UID).as_deref() == Some(uid))
}

fn default_output() -> Option<u32> {
    numbers(SYSTEM, DEFAULT_OUTPUT).first().copied().filter(|device| *device != 0)
}

fn set_default_output(device: u32) -> bool {
    let address = Address { selector: DEFAULT_OUTPUT, scope: GLOBAL, element: 0 };
    // SAFETY: the property is one device's number.
    unsafe { AudioObjectSetPropertyData(SYSTEM, &address, 0, null(), 4, from_ref(&device).cast()) == 0 }
}

/// Virtual cables by the start of their names, the best known first.
const CABLES: [&str; 4] = ["BlackHole 2ch", "BlackHole", "Soundflower (2ch)", "VB-Cable"];

/// A virtual cable that is installed: its lasting id.
pub fn cable() -> Option<String> {
    let there: Vec<(u32, String)> = devices().into_iter().filter_map(|device| Some((device, text(device, OBJECT_NAME)?))).collect();
    let (device, _) = CABLES.iter().find_map(|known| {
        there.iter().find(|(device, name)| name.starts_with(known) && size(*device, STREAMS, INPUT) > 0 && size(*device, STREAMS, OUTPUT) > 0)
    })?;
    text(*device, UID)
}

/// Where RustCord's own players play while a [`Tap`] is up, and how often that has changed.
static OWN: Mutex<Option<String>> = Mutex::new(None);
static CHANGES: AtomicU32 = AtomicU32::new(0);

fn set_own(speakers: Option<String>) {
    *OWN.lock().unwrap_or_else(PoisonError::into_inner) = speakers;
    CHANGES.fetch_add(1, Ordering::Release);
}

/// The output RustCord's own players use instead of the Mac's (`None`: that one), if it
/// changed since `seen`.
pub(crate) fn own_output(seen: &mut u32) -> Option<Option<String>> {
    let changes = CHANGES.load(Ordering::Acquire);
    (std::mem::replace(seen, changes) != changes).then(|| OWN.lock().unwrap_or_else(PoisonError::into_inner).clone())
}

/// Makes the device that plays to `speakers` and into `cable` at once.
fn join(speakers: &str, cable: &str) -> Option<u32> {
    let text = NSString::from_str;
    let string = |s: &NSString| from_ref(s).cast();
    let (uid, name, sub, main, stacked, drift) = (text("uid"), text("name"), text("subdevices"), text("master"), text("stacked"), text("drift"));
    let (ours, our_name, speakers, cable) = (text(OURS), text(NAME), text(speakers), text(cable));
    let one = int(1);
    // (The speakers keep the time; the cable follows them.)
    let first = dictionary(&[(string(&uid), string(&speakers))]);
    let second = dictionary(&[(string(&uid), string(&cable)), (string(&drift), one.0)]);
    let both = array(&[first.0, second.0]);
    let description = dictionary(&[
        (string(&uid), string(&ours)),
        (string(&name), string(&our_name)),
        (string(&sub), both.0),
        (string(&main), string(&speakers)),
        (string(&stacked), one.0),
    ]);
    let mut device = 0;
    // SAFETY: a dictionary as AudioHardware.h describes it, and room for the number.
    let status = unsafe { AudioHardwareCreateAggregateDevice(description.0, &mut device) };
    if status != 0 || device == 0 {
        return None;
    }
    // (It is put together a moment later, and can't be the output before that.)
    let start = Instant::now();
    while size(device, STREAMS, OUTPUT) == 0 {
        if start.elapsed() > Duration::from_secs(2) {
            // SAFETY: made above.
            unsafe { AudioHardwareDestroyAggregateDevice(device) };
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(device)
}

/// Gives the Mac its speakers back, also what an earlier RustCord that was stopped halfway
/// left behind.
pub fn tidy() {
    let Some(device) = find(OURS) else { return };
    if default_output() == Some(device) {
        if let Some(speakers) = text(device, MAIN_SUB_DEVICE).and_then(|uid| find(&uid)) {
            set_default_output(speakers);
        }
    }
    // SAFETY: a device made by RustCord.
    unsafe { AudioHardwareDestroyAggregateDevice(device) };
}

/// While it lives, what the Mac plays also arrives in the cable. Dropping it puts the
/// output back.
pub struct Tap {
    device: u32,
    cable: String,
}

impl Tap {
    pub fn start() -> Result<Self, &'static str> {
        let cable = cable().ok_or("no virtual sound cable (BlackHole) is installed")?;
        tidy();
        let output = default_output().ok_or("the Mac has no sound output")?;
        // (A multi-output device can't hold another: its main speakers, then.)
        let speakers = text(output, MAIN_SUB_DEVICE).or_else(|| text(output, UID)).ok_or("the Mac's sound output has no name")?;
        if speakers == cable {
            return Err("the Mac's sound output is the virtual cable itself; choose your speakers in Sound settings");
        }
        let device = join(&speakers, &cable).ok_or("macOS couldn't join the speakers and the cable")?;
        // (RustCord's players step aside first.)
        set_own(Some(speakers));
        let tap = Self { device, cable };
        if set_default_output(device) { Ok(tap) } else { Err("macOS didn't change the sound output") }
    }

    /// The input to record.
    pub fn cable(&self) -> &str {
        &self.cable
    }

    /// Whether the Mac still plays into it: not once other speakers were chosen or plugged in.
    pub fn in_use(&self) -> bool {
        default_output() == Some(self.device)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // (Another output chosen meanwhile stays chosen.)
        tidy();
        set_own(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a cable, one is stood in for by any second output; the Mac's own output isn't
    /// touched here.
    #[test]
    fn outputs_are_found_and_joined() {
        let outputs: Vec<(u32, String)> = devices().into_iter().filter(|d| size(*d, STREAMS, OUTPUT) > 0).filter_map(|d| Some((d, text(d, UID)?))).collect();
        println!("outputs: {outputs:?}, cable: {:?}", cable());
        let before = default_output();
        let Some((_, speakers)) = outputs.iter().find(|(d, _)| Some(*d) == before) else { return };
        if find(OURS).is_some() {
            return;
        }
        let second = outputs.iter().map(|(_, uid)| uid).find(|uid| *uid != speakers).unwrap_or(speakers);
        let device = join(speakers, second).expect("joined");
        assert_eq!(find(OURS), Some(device));
        assert_eq!(text(device, MAIN_SUB_DEVICE).as_deref(), Some(speakers.as_str()));
        tidy();
        let start = Instant::now();
        while find(OURS).is_some() {
            assert!(start.elapsed() < Duration::from_secs(3), "it stayed");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(default_output(), before);
    }
}
