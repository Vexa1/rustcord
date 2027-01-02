//! What the Mac plays, for a shared screen, without what RustCord plays.
//!
//! Before macOS 14 no program may listen to the others. RustCord's own sound device can
//! (`crates/stream-sound-driver`): it is installed once, from RustCord, with the Mac's
//! password. While a share has sound it is the Mac's output, and RustCord passes everything it
//! gets on to the real speakers, with the chosen programs' part going to the stream as well.
//! RustCord itself goes on playing to the speakers alone (`crates/vendor/cpal` and
//! [`own_output`]), so nobody hears themselves come back.
use crate::cf::{array, dictionary, int, Owned, Ref};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::{from_ref, null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The driver's device, by its lasting name. (`crates/vendor/cpal` knows it too.)
const OURS: &str = "dev.RustCord.StreamSound";
/// The device made of it and the speakers, which only RustCord sees.
const JOINED: &str = "dev.RustCord.StreamSound.Joined";
/// The driver as RustCord.app carries it, and as macOS looks for it.
const DRIVER: &str = "RustCord Sound.driver";
const DRIVERS: &str = "/Library/Audio/Plug-Ins/HAL";

const SYSTEM: u32 = 1;
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const INPUT: u32 = u32::from_be_bytes(*b"inpt");
const OUTPUT: u32 = u32::from_be_bytes(*b"outp");
const DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"dOut");
const UID: u32 = u32::from_be_bytes(*b"uid ");
const STREAMS: u32 = u32::from_be_bytes(*b"stm#");
const MAIN_SUB_DEVICE: u32 = u32::from_be_bytes(*b"amst");
const RATE: u32 = u32::from_be_bytes(*b"nsrt");
const TRANSPORT: u32 = u32::from_be_bytes(*b"tran");
const BUILT_IN: u32 = u32::from_be_bytes(*b"bltn");
const STREAM_USE: u32 = u32::from_be_bytes(*b"suse");
/// The volume the keys and the menu bar change, on any output that has one.
const MAIN_VOLUME: u32 = u32::from_be_bytes(*b"vmvc");
const VOLUME: u32 = u32::from_be_bytes(*b"volm");
const MUTE: u32 = u32::from_be_bytes(*b"mute");
/// The driver's own properties (`crates/stream-sound-driver/src/plugin.rs`).
const CHOICE: u32 = u32::from_be_bytes(*b"rcch");
const WHO: u32 = u32::from_be_bytes(*b"rcwh");
const SPEAKERS: u32 = u32::from_be_bytes(*b"rcsp");

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(object: u32, address: *const Address, qualifier_size: u32, qualifier: Ref, size: *mut u32) -> i32;
    fn AudioObjectGetPropertyData(object: u32, address: *const Address, qualifier_size: u32, qualifier: Ref, size: *mut u32, data: *mut c_void) -> i32;
    fn AudioObjectSetPropertyData(object: u32, address: *const Address, qualifier_size: u32, qualifier: Ref, size: u32, data: Ref) -> i32;
    fn AudioHardwareCreateAggregateDevice(description: Ref, device: *mut u32) -> i32;
    fn AudioHardwareDestroyAggregateDevice(device: u32) -> i32;
    fn AudioObjectAddPropertyListener(object: u32, address: *const Address, listener: Listener, context: *mut c_void) -> i32;
    fn AudioObjectRemovePropertyListener(object: u32, address: *const Address, listener: Listener, context: *mut c_void) -> i32;
    fn AudioDeviceCreateIOProcID(device: u32, turn: Turn, context: *mut c_void, id: *mut Ref) -> i32;
    fn AudioDeviceDestroyIOProcID(device: u32, id: Ref) -> i32;
    fn AudioDeviceStart(device: u32, id: Ref) -> i32;
    fn AudioDeviceStop(device: u32, id: Ref) -> i32;
}

// (The main volume is this framework's, which has to be loaded for it.)
#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {}

extern "C" {
    fn proc_pidpath(pid: i32, buffer: *mut c_void, size: u32) -> i32;
}

type Listener = extern "C" fn(u32, u32, *const Address, *mut c_void) -> i32;
type Turn = extern "C" fn(u32, Ref, *const Buffers, Ref, *mut Buffers, Ref, *mut c_void) -> i32;

/// `AudioBufferList`: as many buffers as it says follow.
#[repr(C)]
struct Buffers {
    count: u32,
    first: [Buffer; 1],
}

#[repr(C)]
struct Buffer {
    channels: u32,
    size: u32,
    data: *mut f32,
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

fn set<T>(object: u32, selector: u32, scope: u32, value: &T) -> bool {
    let address = Address { selector, scope, element: 0 };
    // SAFETY: as many bytes as the value has; the callers give what each property is.
    unsafe { AudioObjectSetPropertyData(object, &address, 0, null(), size_of::<T>() as u32, from_ref(value).cast()) == 0 }
}

fn set_text(object: u32, selector: u32, text: &str) -> bool {
    let text = NSString::from_str(text);
    let string: Ref = from_ref::<NSString>(&text).cast();
    set(object, selector, GLOBAL, &string)
}

fn read<T: Copy + Default>(object: u32, selector: u32, scope: u32) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    let address = Address { selector, scope, element: 0 };
    // SAFETY: room for `size` bytes; `T` is a plain number.
    let status = unsafe { AudioObjectGetPropertyData(object, &address, 0, null(), &mut size, (&raw mut value).cast()) };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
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
    set(SYSTEM, DEFAULT_OUTPUT, GLOBAL, &device)
}

/// Makes the driver the Mac's output. It may be since it was told the speakers, which macOS
/// takes a moment to notice.
fn become_output(ours: u32) -> bool {
    wait(Duration::from_secs(3), || {
        set_default_output(ours);
        default_output() == Some(ours)
    })
}

/// How many separate streams of sound a device has one way.
fn streams(device: u32, scope: u32) -> usize {
    size(device, STREAMS, scope) / 4
}

/// The driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    Missing,
    /// An earlier one than this RustCord carries.
    Old,
    Ready,
}

fn version(driver: &Path) -> Option<u32> {
    let plist = std::fs::read_to_string(driver.join("Contents/Info.plist")).ok()?;
    let (_, after) = plist.split_once("<key>CFBundleVersion</key>")?;
    after.split_once("<string>")?.1.split_once('<')?.0.parse().ok()
}

/// The driver in this RustCord.app.
fn carried() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    Some(program.parent()?.parent()?.join("Resources").join(DRIVER)).filter(|driver| driver.is_dir())
}

pub fn driver() -> Driver {
    if find(OURS).is_none() {
        return Driver::Missing;
    }
    let carried = carried().and_then(|driver| version(&driver));
    if carried > version(&Path::new(DRIVERS).join(DRIVER)) { Driver::Old } else { Driver::Ready }
}

/// Runs a line for the shell, `how` as AppleScript says it ("with administrator privileges").
/// `names` are the line's `$1`, `$2`, never part of it.
fn shell(line: &str, names: &[&str], how: &str, why: &str) -> Result<String, String> {
    // (AppleScript quotes each name for the shell. The line is an argument too.)
    let script = format!(
        "on run argv
set quotedNames to \"\"
repeat with i from 3 to count of argv
set quotedNames to quotedNames & \" \" & quoted form of item i of argv
end repeat
do shell script \"/bin/sh -c \" & quoted form of item 1 of argv & \" sh\" & quotedNames with prompt (item 2 of argv) {how}
end run"
    );
    let done = Command::new("/usr/bin/osascript").args(["-e", &script, line, why]).args(names).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if done.status.success() {
        return Ok(String::from_utf8_lossy(&done.stdout).trim().to_owned());
    }
    let said = String::from_utf8_lossy(&done.stderr);
    // (-128: Cancel was pressed.)
    Err(if said.contains("-128") { String::new() } else { said.trim().to_owned() })
}

/// As the administrator: macOS asks for the password in its own window.
fn as_administrator(line: &str, names: &[&str], why: &str) -> Result<(), String> {
    shell(line, names, "with administrator privileges", why).map(drop)
}

fn wait(limit: Duration, mut until: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !until() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Installs the driver, or replaces an earlier one. Blocks while macOS asks for the password;
/// an empty error is a "Cancel". All sound on the Mac stops for a moment at the end.
pub fn install(why: &str) -> Result<(), String> {
    let carried = carried().ok_or("this copy of RustCord doesn't carry the sound device")?;
    let from = carried.to_str().ok_or("RustCord is in a folder with an unusual name")?;
    // Copied next to its place first, so that a copy cut short is never loaded. Files only
    // the administrator can change, without the mark of a download. The sound server starts
    // again by itself, with the driver.
    let line = "set -e; mkdir -p \"$2\"; rm -rf \"$2/$3\" \"$2/.$3\"; /usr/bin/ditto --norsrc --noextattr --noqtn \"$1\" \"$2/.$3\"; /usr/sbin/chown -R root:wheel \"$2/.$3\"; /bin/chmod -R go-w \"$2/.$3\"; mv \"$2/.$3\" \"$2/$3\"; /usr/bin/killall coreaudiod";
    as_administrator(line, &[from, DRIVERS, DRIVER], why)?;
    if wait(Duration::from_secs(15), || find(OURS).is_some()) { Ok(()) } else { Err("macOS didn't load the sound device. Restart your Mac and look again.".into()) }
}

pub fn remove(why: &str) -> Result<(), String> {
    tidy();
    as_administrator("rm -rf \"$1/$2\"; /usr/bin/killall coreaudiod", &[DRIVERS, DRIVER], why)?;
    wait(Duration::from_secs(10), || find(OURS).is_none());
    Ok(())
}

/// The application a file is part of ("Safari" for anything inside Safari.app), or the
/// program's own name.
fn application(path: &str) -> Option<&str> {
    let parts = || path.split('/').filter(|part| !part.is_empty());
    parts().find_map(|part| part.strip_suffix(".app")).or_else(|| parts().next_back())
}

/// The process another one works for: Safari for the one that plays a page's sound.
fn responsible(pid: i32) -> i32 {
    // (In every macOS since 10.14, but in no header.)
    let Some(find) = crate::cf::symbol(c"responsibility_get_pid_responsible_for_pid") else { return pid };
    // SAFETY: how the function is known to be: a pid in, a pid or -1 out.
    let find: extern "C" fn(i32) -> i32 = unsafe { std::mem::transmute(find) };
    let found = find(pid);
    if found > 0 { found } else { pid }
}

fn name(pid: i32) -> Option<String> {
    let mut path = [0u8; 4096];
    // SAFETY: a buffer of the size given.
    let length = unsafe { proc_pidpath(responsible(pid), path.as_mut_ptr().cast(), path.len() as u32) };
    let path = std::str::from_utf8(path.get(..usize::try_from(length).ok()?)?).ok()?;
    // (Some versions count the end mark in the length, which would make another name of it.)
    application(path.trim_end_matches('\0')).map(str::to_owned)
}

/// The processes that have the driver open, and whether they play now.
fn who(ours: u32) -> Vec<(i32, bool)> {
    let list = text(ours, WHO).unwrap_or_default();
    list.split(',').filter_map(|pid| Some((pid.trim_end_matches('*').parse().ok()?, pid.ends_with('*')))).collect()
}

fn pids(who: Vec<(i32, bool)>) -> Vec<i32> {
    who.into_iter().map(|(pid, _)| pid).collect()
}

/// The applications whose sound can be chosen, by name: those that play now, then the others
/// that are open.
pub fn applications() -> Vec<String> {
    let me = std::process::id() as i32;
    let mut names: Vec<String> = find(OURS).map(who).unwrap_or_default().into_iter().filter(|(pid, plays)| *plays && responsible(*pid) != me).filter_map(|(pid, _)| name(pid)).collect();
    names.sort_by_key(|name| name.to_lowercase());
    let mut open = open_applications(me);
    open.sort_by_key(|name| name.to_lowercase());
    names.extend(open);
    let mut seen = std::collections::HashSet::new();
    // (The first spelling wins: the one that plays now, from the driver.)
    names.retain(|name| seen.insert(name.to_lowercase()));
    names
}

fn open_applications(me: i32) -> Vec<String> {
    // (AppKit is the application's to load.)
    let Some(workspace) = AnyClass::get(c"NSWorkspace") else { return Vec::new() };
    objc2::rc::autoreleasepool(|_| {
        // SAFETY: AppKit's own class; both calls may come from any thread, and each
        // `NSRunningApplication` in the array lives as long as the array.
        unsafe {
            let shared: Option<Retained<AnyObject>> = msg_send![workspace, sharedWorkspace];
            let Some(shared) = shared else { return Vec::new() };
            let running: Option<Retained<AnyObject>> = msg_send![&*shared, runningApplications];
            let Some(running) = running else { return Vec::new() };
            let count: usize = msg_send![&*running, count];
            let pids = (0..count).filter_map(|i| {
                let app: Option<Retained<AnyObject>> = msg_send![&*running, objectAtIndex: i];
                let app = app?;
                // (0: with an icon in the Dock.)
                let kind: isize = msg_send![&*app, activationPolicy];
                let pid: i32 = msg_send![&*app, processIdentifier];
                (kind == 0 && pid > 0 && pid != me).then_some(pid)
            });
            pids.filter_map(name).filter(|name| name != "Finder").collect()
        }
    })
}

/// The applications whose sound is streamed (`None`: all but RustCord).
static CHOSEN: Mutex<Option<Vec<String>>> = Mutex::new(None);

pub fn choose(applications: Option<Vec<String>>) {
    *CHOSEN.lock().unwrap_or_else(PoisonError::into_inner) = applications;
}

pub fn chosen() -> Option<Vec<String>> {
    CHOSEN.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The application whose window is streamed alone: only its sound goes along, unless others
/// were chosen.
static SHOWN: Mutex<Option<i32>> = Mutex::new(None);

pub fn show(pid: Option<i32>) {
    *SHOWN.lock().unwrap_or_else(PoisonError::into_inner) = pid;
}

fn wanted() -> Option<Vec<String>> {
    chosen().or_else(|| {
        let pid = (*SHOWN.lock().unwrap_or_else(PoisonError::into_inner))?;
        Some(vec![name(pid)?])
    })
}

/// The choice as the driver takes it, for the processes that have it open. RustCord, and what
/// works for it (a video's page), is never streamed.
fn choice(there: &[i32], mine: impl Fn(i32) -> bool, chosen: Option<&[String]>, name: impl Fn(i32) -> Option<String>) -> String {
    let list = |sign: char, pids: Vec<i32>| format!("{sign}{}", pids.iter().map(i32::to_string).collect::<Vec<_>>().join(","));
    match chosen {
        None => list('-', there.iter().copied().filter(|pid| mine(*pid)).collect()),
        Some(names) => list('+', there.iter().copied().filter(|pid| !mine(*pid) && name(*pid).is_some_and(|name| names.contains(&name))).collect()),
    }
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

/// Makes the device that plays to `speakers` and hears `source`, on the speakers' clock.
fn join(speakers: &str, source: &str) -> Option<u32> {
    let text = NSString::from_str;
    let string = |s: &NSString| from_ref(s).cast();
    let (uid, name, sub, main, private, drift) = (text("uid"), text("name"), text("subdevices"), text("master"), text("private"), text("drift"));
    let (joined, speakers, source) = (text(JOINED), text(speakers), text(source));
    let one = int(1);
    let first = dictionary(&[(string(&uid), string(&speakers))]);
    let second = dictionary(&[(string(&uid), string(&source)), (string(&drift), one.0)]);
    let both = array(&[first.0, second.0]);
    let description = dictionary(&[
        (string(&uid), string(&joined)),
        (string(&name), string(&joined)),
        (string(&sub), both.0),
        (string(&main), string(&speakers)),
        (string(&private), one.0),
    ]);
    let mut device = 0;
    // SAFETY: a dictionary as AudioHardware.h describes it, and room for the number.
    let status = unsafe { AudioHardwareCreateAggregateDevice(description.0, &mut device) };
    if status != 0 || device == 0 {
        return None;
    }
    // (It is put together a moment later.)
    if wait(Duration::from_secs(2), || streams(device, OUTPUT) > 0 && streams(device, INPUT) > 0) {
        return Some(device);
    }
    // SAFETY: made above.
    unsafe { AudioHardwareDestroyAggregateDevice(device) };
    None
}

/// Gives the Mac its speakers back, if the driver is its output: also after a RustCord that
/// was stopped halfway.
pub fn tidy() {
    let Some(ours) = find(OURS).filter(|ours| default_output() == Some(*ours)) else { return };
    let outputs = || devices().into_iter().filter(|device| *device != ours && streams(*device, OUTPUT) > 0);
    let before = text(ours, SPEAKERS).and_then(|uid| find(&uid));
    // (Unplugged since: the Mac's own.)
    let built_in = || outputs().find(|device| read::<u32>(*device, TRANSPORT, GLOBAL) == Some(BUILT_IN));
    if let Some(speakers) = before.or_else(built_in).or_else(|| outputs().next()) {
        set_default_output(speakers);
        wait(Duration::from_secs(1), || default_output() != Some(ours));
        // (Nobody can choose the driver until the next time.)
        set_text(ours, SPEAKERS, "");
    }
}

/// The argument RustCord starts itself with to watch over the sound: see [`watch`].
pub const WATCH: &str = "--watch-sound";

/// Waits until the RustCord that started this one is gone, however that came about, and gives
/// the Mac its speakers back: they would stay silent.
pub fn watch() {
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    tidy();
}

/// What the sound thread works with.
struct Passing {
    /// How many of the joined device's streams are the speakers'; the driver's come after.
    speakers: usize,
    /// Turns taken: standing still means the speakers are silent.
    turns: AtomicU64,
    streamed: Vec<f32>,
    sink: Box<dyn FnMut(&[f32]) + Send>,
}

/// # Safety
/// `buffers` is null or a list from Core Audio, whose buffers stay valid for `'a`.
unsafe fn buffers<'a>(buffers: *const Buffers) -> &'a [Buffer] {
    if buffers.is_null() {
        return &[];
    }
    // SAFETY: the list has as many as it says.
    unsafe { std::slice::from_raw_parts((&raw const (*buffers).first).cast(), (*buffers).count as usize) }
}

/// On the sound thread: everything goes to the speakers, the streamed part to the stream.
extern "C" fn turn(_: u32, _: Ref, input: *const Buffers, _: Ref, output: *mut Buffers, _: Ref, passing: *mut c_void) -> i32 {
    // SAFETY: the `Passing` lives until the device has stopped, and only this thread uses it;
    // the buffers are Core Audio's, each of `size` bytes.
    unsafe {
        let passing = &mut *passing.cast::<Passing>();
        passing.turns.fetch_add(1, Ordering::Relaxed);
        let Some(heard) = buffers(input).last().filter(|buffer| buffer.channels == 4 && !buffer.data.is_null()) else { return 0 };
        let heard = std::slice::from_raw_parts(heard.data.cast_const(), heard.size as usize / 4);
        let mut channel = 0;
        for buffer in buffers(output).iter().take(passing.speakers) {
            let channels = buffer.channels.max(1) as usize;
            if !buffer.data.is_null() {
                spread(heard, std::slice::from_raw_parts_mut(buffer.data, buffer.size as usize / 4), channels, channel);
            }
            channel += channels;
        }
        passing.streamed.clear();
        // (Within the room it was made with, except on a device with giant buffers.)
        passing.streamed.extend(heard.chunks_exact(4).flat_map(|frame| [frame[2], frame[3]]));
        (passing.sink)(&passing.streamed);
    }
    0
}

/// The first two of four channels, onto the speakers' first two (`first`: how many channels
/// came before this buffer's).
fn spread(heard: &[f32], out: &mut [f32], channels: usize, first: usize) {
    for (frame, to) in heard.chunks_exact(4).zip(out.chunks_exact_mut(channels)) {
        for (channel, sample) in (first..).zip(to) {
            *sample = if channel < 2 { frame[channel] } else { 0.0 };
        }
    }
}

/// The speakers whose volume follows the driver's.
static FOLLOWING: AtomicU32 = AtomicU32::new(0);

/// The volume keys change the output's volume, which is the driver's meanwhile: the speakers
/// do the same.
extern "C" fn volume_changed(ours: u32, _: u32, _: *const Address, _: *mut c_void) -> i32 {
    let speakers = FOLLOWING.load(Ordering::Acquire);
    if speakers != 0 {
        if let Some(volume) = read::<f32>(ours, VOLUME, OUTPUT) {
            set(speakers, MAIN_VOLUME, OUTPUT, &volume);
        }
        if let Some(mute) = read::<u32>(ours, MUTE, OUTPUT) {
            set(speakers, MUTE, OUTPUT, &mute);
        }
    }
    0
}

const FOLLOWED: [Address; 2] = [Address { selector: VOLUME, scope: OUTPUT, element: 0 }, Address { selector: MUTE, scope: OUTPUT, element: 0 }];

/// Uses only the speakers' outputs and the driver's input: a microphone in the same device
/// as the speakers stays off.
fn use_streams(device: u32, turn: Ref, scope: u32, used: impl Fn(usize) -> bool) {
    #[repr(C)]
    struct Use {
        turn: Ref,
        count: u32,
        on: [u32; 32],
    }
    let count = streams(device, scope).min(32);
    let mut on = [0; 32];
    for (i, on) in on.iter_mut().enumerate().take(count) {
        *on = u32::from(used(i));
    }
    let list = Use { turn, count: count as u32, on };
    let address = Address { selector: STREAM_USE, scope, element: 0 };
    let size = std::mem::offset_of!(Use, on) + count * 4;
    // SAFETY: `AudioHardwareIOProcStreamUsage`: as many numbers as it says.
    unsafe { AudioObjectSetPropertyData(device, &address, 0, null(), size as u32, from_ref(&list).cast()) };
}

/// Whether macOS lets RustCord hear: any sound at all counts as the microphone, and without
/// that everything would arrive, and go on to the speakers, as silence. Asks if nobody has.
fn may_hear() -> Result<(), &'static str> {
    let sound = NSString::from_str("soun");
    // SAFETY: AVFoundation's own names; the block takes what the method says.
    unsafe {
        let status: isize = msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: &*sound];
        match status {
            3 => Ok(()),
            0 => {
                let answered = RcBlock::new(|_: Bool| {});
                let _: () = msg_send![class!(AVCaptureDevice), requestAccessForMediaType: &*sound, completionHandler: &*answered];
                Err("macOS is asking whether RustCord may use the microphone, which the Mac's sound counts as")
            }
            _ => Err("macOS doesn't let RustCord use the microphone, which the Mac's sound counts as: allow it in Security & Privacy"),
        }
    }
}

/// While it lives, what the Mac plays goes through RustCord to the speakers. Dropping it puts
/// everything back.
pub struct Tap {
    ours: u32,
    speakers: String,
    joined: u32,
    turn: Ref,
    passing: *mut Passing,
    /// The turns taken when last looked.
    turns: u64,
    choice: String,
    rate: u32,
    watcher: Option<Child>,
}

impl Tap {
    /// `sink` gets the streamed applications' sound, two channels, on the sound thread; it is
    /// made for the rate it comes at.
    pub fn start<S: FnMut(&[f32]) + Send + 'static>(sink: impl FnOnce(u32) -> S) -> Result<Self, &'static str> {
        let ours = find(OURS).ok_or("RustCord's sound device isn't installed")?;
        may_hear()?;
        tidy();
        let output = default_output().filter(|output| *output != ours).ok_or("the Mac has no sound output")?;
        // (A multi-output device can't be part of another: its main speakers, then.)
        let speakers = text(output, MAIN_SUB_DEVICE).or_else(|| text(output, UID)).ok_or("the Mac's sound output has no name")?;
        let real = find(&speakers).ok_or("the Mac's sound output is gone")?;
        let rate = read::<f64>(real, RATE, GLOBAL).filter(|rate| *rate > 0.0).ok_or("the Mac's sound output has no rate")?;
        // (A rate the driver doesn't know is converted on the way.)
        if set(ours, RATE, GLOBAL, &rate) {
            wait(Duration::from_secs(1), || read::<f64>(ours, RATE, GLOBAL) == Some(rate));
        }
        let joined = join(&speakers, OURS).ok_or("macOS couldn't join the speakers and RustCord's sound device")?;
        let rate = read::<f64>(joined, RATE, GLOBAL).unwrap_or(rate) as u32;
        let count = streams(real, OUTPUT);
        let passing = Box::into_raw(Box::new(Passing { speakers: count, turns: AtomicU64::new(0), streamed: Vec::with_capacity(16_384), sink: Box::new(sink(rate)) }));
        // (From here on, dropping it undoes what was done so far.)
        let mut tap = Self { ours, speakers, joined, turn: null(), passing, turns: 0, choice: String::new(), rate, watcher: None };
        // SAFETY: a device made above, and a context that outlives the turns (`drop`).
        unsafe {
            if AudioDeviceCreateIOProcID(joined, turn, passing.cast(), &mut tap.turn) != 0 || tap.turn.is_null() {
                return Err("macOS didn't open the sound device");
            }
        }
        let inputs = streams(joined, INPUT);
        use_streams(joined, tap.turn, INPUT, |i| i + 1 == inputs);
        use_streams(joined, tap.turn, OUTPUT, |i| i < count);
        tap.settle();
        // SAFETY: as above.
        if unsafe { AudioDeviceStart(joined, tap.turn) } != 0 || !wait(Duration::from_secs(3), || tap.taken() > 0) {
            return Err("macOS didn't start the sound device");
        }
        if !set_text(ours, SPEAKERS, &tap.speakers) {
            return Err("RustCord's sound device doesn't answer");
        }
        // The volume stays where it is.
        if let Some(volume) = read::<f32>(real, MAIN_VOLUME, OUTPUT) {
            set(ours, VOLUME, OUTPUT, &volume);
        }
        set(ours, MUTE, OUTPUT, &read::<u32>(real, MUTE, OUTPUT).unwrap_or(0));
        FOLLOWING.store(real, Ordering::Release);
        for address in &FOLLOWED {
            // SAFETY: a function, which needs no context.
            unsafe { AudioObjectAddPropertyListener(ours, address, volume_changed, null_mut()) };
        }
        // RustCord's players step aside first.
        set_own(Some(tap.speakers.clone()));
        tap.watcher = std::env::current_exe().ok().and_then(|me| Command::new(me).arg(WATCH).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok());
        if tap.watcher.is_none() {
            return Err("RustCord couldn't start what gives the speakers back");
        }
        if !become_output(ours) {
            return Err("macOS didn't change the sound output");
        }
        Ok(tap)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    fn taken(&self) -> u64 {
        // SAFETY: lives until `drop`; an atomic, which the sound thread only adds to.
        unsafe { (*(&raw const (*self.passing).turns)).load(Ordering::Relaxed) }
    }

    /// Tells the driver which of the processes there are streamed.
    fn settle(&mut self) {
        let me = std::process::id() as i32;
        let choice = choice(&pids(who(self.ours)), |pid| pid == me || responsible(pid) == me, wanted().as_deref(), name);
        if choice != self.choice && set_text(self.ours, CHOICE, &choice) {
            self.choice = choice;
        }
    }

    /// To be called a few times a second: applications come and go. False once the Mac plays
    /// elsewhere (other speakers were chosen or plugged in) or the sound stands still: drop it
    /// then, and start again.
    pub fn look(&mut self) -> bool {
        self.settle();
        let turns = self.taken();
        let moving = std::mem::replace(&mut self.turns, turns) != turns;
        moving && default_output() == Some(self.ours) && find(&self.speakers).is_some()
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // The speakers first: another output chosen meanwhile stays chosen.
        tidy();
        set_text(self.ours, SPEAKERS, "");
        FOLLOWING.store(0, Ordering::Release);
        // SAFETY: what `start` made, each undone once. The device has stopped, and its turns
        // are over, before their context goes.
        unsafe {
            for address in &FOLLOWED {
                AudioObjectRemovePropertyListener(self.ours, address, volume_changed, null_mut());
            }
            if !self.turn.is_null() {
                AudioDeviceStop(self.joined, self.turn);
                AudioDeviceDestroyIOProcID(self.joined, self.turn);
            }
            AudioHardwareDestroyAggregateDevice(self.joined);
            drop(Box::from_raw(self.passing));
        }
        set_own(None);
        if let Some(mut watcher) = self.watcher.take() {
            // (Stopped, not told: it would see to the speakers of the next one.)
            let _ = watcher.kill();
            let _ = watcher.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustcord_is_never_streamed() {
        let name = |pid| Some(if pid == 3 { "Safari" } else { "Music" }.to_owned());
        let mine = |pid| pid < 3;
        assert_eq!(choice(&[1, 2, 3, 4], mine, None, name), "-1,2");
        assert_eq!(choice(&[1, 2, 3, 4], mine, Some(&["Safari".into()]), name), "+3");
        assert_eq!(choice(&[1], mine, Some(&["Music".into()]), name), "+");
    }

    #[test]
    fn helpers_have_their_applications_name() {
        assert_eq!(application("/Applications/Google Chrome.app/Contents/Frameworks/X.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"), Some("Google Chrome"));
        assert_eq!(application("/usr/bin/afplay"), Some("afplay"));
        let mine = name(std::process::id() as i32);
        println!("this program works for {mine:?}");
        assert!(mine.is_some());
    }

    #[test]
    fn names_reach_the_shell_whole() {
        let line = "printf '%s|' \"$1\" \"$2\"";
        assert_eq!(shell(line, &["/A b/it's \"$HOME\"", "RustCord Sound.driver"], "", "Why"), Ok("/A b/it's \"$HOME\"|RustCord Sound.driver|".into()));
    }

    #[test]
    fn stereo_goes_to_the_first_two_speakers() {
        let heard = [0.1, 0.2, 9.0, 9.0, 0.3, 0.4, 9.0, 9.0];
        let mut four = [7.0; 8];
        spread(&heard, &mut four, 4, 0);
        assert_eq!(four, [0.1, 0.2, 0.0, 0.0, 0.3, 0.4, 0.0, 0.0]);
        // Each side a stream of its own.
        let mut right = [7.0; 2];
        spread(&heard, &mut right, 1, 1);
        assert_eq!(right, [0.2, 0.4]);
    }

    /// A tone as a file: 48 kHz, 16 bits, one channel.
    fn wav(seconds: u32) -> Vec<u8> {
        let length = seconds * 48_000 * 2;
        let mut file = b"RIFF".to_vec();
        file.extend((36 + length).to_le_bytes());
        file.extend(b"WAVEfmt ");
        file.extend(16u32.to_le_bytes());
        file.extend([1u16, 1].iter().flat_map(|n| n.to_le_bytes()));
        file.extend([48_000u32, 96_000].iter().flat_map(|n| n.to_le_bytes()));
        file.extend([2u16, 16].iter().flat_map(|n| n.to_le_bytes()));
        file.extend(b"data");
        file.extend(length.to_le_bytes());
        file.extend((0..length / 2).flat_map(|i| (((i as f32 * 0.05).sin() * 8000.0) as i16).to_le_bytes()));
        file
    }

    /// With the driver installed (GitHub's Macs, see .github/workflows/macos.yml; it changes
    /// where the Mac plays for a few seconds): another program's sound arrives, only while
    /// it is chosen, and the speakers are given back.
    #[test]
    #[ignore = "needs the driver installed"]
    fn another_programs_sound_arrives() {
        use std::sync::Arc;
        let ours = find(OURS).expect("the driver is loaded");
        let outputs: Vec<_> = devices().into_iter().filter(|d| streams(*d, OUTPUT) > 0).map(|d| (d, text(d, UID))).collect();
        println!("outputs: {outputs:?}, output: {:?}", default_output());
        // The driver by itself: it keeps time, and hands back what was played.
        let peak = Arc::new(AtomicU32::new(0));
        let hears = peak.clone();
        let sink = move |samples: &[f32]| {
            let loudest = samples.iter().fold(0.0f32, |a, b| a.max(b.abs()));
            hears.fetch_max((loudest * 1000.0) as u32, Ordering::Relaxed);
        };
        let passing = Box::into_raw(Box::new(Passing { speakers: 0, turns: AtomicU64::new(0), streamed: Vec::with_capacity(16_384), sink: Box::new(sink) }));
        let mut id = null();
        // SAFETY: as in `Tap`.
        unsafe {
            assert_eq!(AudioDeviceCreateIOProcID(ours, turn, passing.cast(), &mut id), 0);
            assert_eq!(AudioDeviceStart(ours, id), 0);
        }
        let before = default_output();
        assert_ne!(before, Some(ours), "macOS chose it by itself");
        assert!(set_text(ours, SPEAKERS, "Test"));
        assert!(become_output(ours));
        let tone = std::env::temp_dir().join("rustcord-tone.wav");
        std::fs::write(&tone, wav(6)).unwrap();
        let loudest = |choice: &dyn Fn(&[i32]) -> String| {
            let mut player = Command::new("/usr/bin/afplay").arg("-d").arg(&tone).spawn().unwrap();
            let pid = player.id() as i32;
            let me = std::process::id() as i32;
            let there = wait(Duration::from_secs(10), || who(ours).contains(&(pid, true)));
            let now: Vec<_> = who(ours).into_iter().map(|(pid, plays)| (pid, plays, name(pid))).collect();
            println!("me: {me}, afplay: {pid} ({:?}), playing: {now:?}, peak: {}, choice: {:?}, output: {:?}", player.try_wait(), peak.load(Ordering::Relaxed), text(ours, CHOICE), default_output());
            assert!(there);
            assert!(set_text(ours, CHOICE, &choice(&pids(who(ours)))));
            // (What was on its way before that.)
            std::thread::sleep(Duration::from_millis(300));
            peak.store(0, Ordering::Relaxed);
            println!("{:?}", player.wait());
            peak.load(Ordering::Relaxed)
        };
        let all = loudest(&|_| "-".into());
        let none = loudest(&|there| choice(there, |_| true, None, |_| None));
        // SAFETY: as in `Tap`.
        unsafe {
            AudioDeviceStop(ours, id);
            AudioDeviceDestroyIOProcID(ours, id);
            drop(Box::from_raw(passing));
        }
        if let Some(before) = before {
            assert!(set_default_output(before));
        }
        println!("all: {all}, none: {none}");
        assert!(all > 20, "nothing arrived");
        assert_eq!(none, 0, "it was left out");
        // And with real speakers, all of it.
        let Some(before) = before else { return };
        assert!(wait(Duration::from_secs(3), || default_output() == Some(before)));
        let mut tap = Tap::start(|rate| {
            println!("passing on at {rate} Hz");
            |_: &[f32]| {}
        })
        .expect("a tap");
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(300));
            assert!(tap.look());
        }
        drop(tap);
        assert!(wait(Duration::from_secs(3), || default_output() == Some(before)));
    }
}
