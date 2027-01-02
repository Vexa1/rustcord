//! The device as macOS's sound server sees it: `AudioServerPlugIn.h`, by hand.
//!
//! The server asks for everything by property. A property is read here as a [`Value`], and
//! its size and its bytes both come from that.
use crate::mix::{Choice, FRAMES, Mix};
use std::ffi::{c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

type Ref = *const c_void;
type Status = i32;

const OK: Status = 0;
const UNKNOWN_PROPERTY: Status = code(b"who?") as Status;
const BAD_OBJECT: Status = code(b"!obj") as Status;
const BAD_VALUE: Status = code(b"nope") as Status;
const WRONG_SIZE: Status = code(b"!siz") as Status;

const fn code(text: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*text)
}

const PLUGIN: u32 = 1;
const DEVICE: u32 = 2;
const HEARD: u32 = 3;
const PLAYED: u32 = 4;
const VOLUME: u32 = 5;
const MUTE: u32 = 6;

const NAME: &str = "RustCord Stream";
const MAKER: &str = "RustCord";
/// The device's lasting name (`crates/vendor/cpal` and `macvideo::sound` know it).
const UID: &str = "dev.RustCord.StreamSound";
const GLOBAL: u32 = code(b"glob");
const INPUT: u32 = code(b"inpt");
const OUTPUT: u32 = code(b"outp");

/// RustCord's own properties, all text. Which programs are streamed ([`Choice`]), the
/// processes that have the device open (`1*`: and play now), and the real speakers' lasting name, kept here so that they can
/// be given back whatever happened to RustCord.
const CHOICE: u32 = code(b"rcch");
const WHO: u32 = code(b"rcwh");
const SPEAKERS: u32 = code(b"rcsp");
const OWN: [u32; 3] = [CHOICE, WHO, SPEAKERS];

/// What speakers run at, so that nothing has to be converted on the way to them.
const RATES: [u32; 9] = [48_000, 44_100, 96_000, 88_200, 192_000, 176_400, 32_000, 24_000, 16_000];
/// How often the clock is told, in frames.
const PERIOD: u64 = FRAMES as u64;
/// The volume's bottom, in decibels.
const QUIETEST: f32 = -64.0;

#[repr(C)]
#[derive(Clone, Copy)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Uuid([u8; 16]);

const UNKNOWN: Uuid = Uuid([0, 0, 0, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
/// `kAudioServerPlugInTypeUUID`
const TYPE: Uuid = Uuid([0x44, 0x3A, 0xBA, 0xB8, 0xE7, 0xB3, 0x49, 0x1A, 0xB9, 0x85, 0xBE, 0xB9, 0x18, 0x70, 0x30, 0xDB]);
/// `kAudioServerPlugInDriverInterfaceUUID`
const DRIVER: Uuid = Uuid([0xEE, 0xA5, 0x77, 0x3D, 0xCC, 0x43, 0x49, 0xF1, 0x8E, 0x00, 0x8F, 0x96, 0xE7, 0xD2, 0x3B, 0x17]);

#[repr(C)]
struct ClientInfo {
    client: u32,
    pid: i32,
    native_endian: u8,
    bundle: Ref,
}

#[repr(C)]
struct TimeStamp {
    sample: f64,
    host: u64,
    rate: f64,
    word_clock: u64,
    smpte: [u32; 6],
    flags: u32,
    reserved: u32,
}

#[repr(C)]
struct Cycle {
    counter: u64,
    frames: u32,
    now: TimeStamp,
    input: TimeStamp,
    output: TimeStamp,
    main_ticks: f64,
    device_ticks: f64,
}

#[repr(C)]
struct Host {
    changed: extern "C" fn(*const Host, u32, u32, *const Address) -> Status,
    copy: *const c_void,
    write: *const c_void,
    delete: *const c_void,
    reconfigure: extern "C" fn(*const Host, u32, u64, *mut c_void) -> Status,
}

type This = *mut c_void;
type Configure = extern "C" fn(This, u32, u64, *mut c_void) -> Status;
type ForClient = extern "C" fn(This, u32, *const ClientInfo) -> Status;
type Operation = extern "C" fn(This, u32, u32, u32, u32, *const Cycle) -> Status;

#[repr(C)]
struct Interface {
    reserved: *const c_void,
    query: extern "C" fn(This, Uuid, *mut This) -> i32,
    retain: extern "C" fn(This) -> u32,
    release: extern "C" fn(This) -> u32,
    initialize: extern "C" fn(This, *const Host) -> Status,
    create: extern "C" fn(This, Ref, *const ClientInfo, *mut u32) -> Status,
    destroy: extern "C" fn(This, u32) -> Status,
    add_client: ForClient,
    remove_client: ForClient,
    perform: Configure,
    abort: Configure,
    has: extern "C" fn(This, u32, i32, *const Address) -> u8,
    settable: extern "C" fn(This, u32, i32, *const Address, *mut u8) -> Status,
    size: extern "C" fn(This, u32, i32, *const Address, u32, Ref, *mut u32) -> Status,
    get: extern "C" fn(This, u32, i32, *const Address, u32, Ref, u32, *mut u32, *mut c_void) -> Status,
    set: extern "C" fn(This, u32, i32, *const Address, u32, Ref, u32, Ref) -> Status,
    start: extern "C" fn(This, u32, u32) -> Status,
    stop: extern "C" fn(This, u32, u32) -> Status,
    zero_time: extern "C" fn(This, u32, u32, *mut f64, *mut u64, *mut u64) -> Status,
    will_do: extern "C" fn(This, u32, u32, u32, *mut u8, *mut u8) -> Status,
    begin: Operation,
    operate: extern "C" fn(This, u32, u32, u32, u32, u32, *const Cycle, *mut c_void, *mut c_void) -> Status,
    end: Operation,
}
// SAFETY: functions, and a null pointer nobody follows.
unsafe impl Sync for Interface {}

static INTERFACE: Interface = Interface {
    reserved: null(),
    query,
    retain,
    release,
    initialize,
    create,
    destroy,
    add_client,
    remove_client,
    perform,
    abort,
    has,
    settable,
    size,
    get,
    set,
    start,
    stop,
    zero_time,
    will_do,
    begin,
    operate,
    end: begin,
};

/// What the server holds: a pointer to a pointer to the functions.
#[allow(dead_code)] // (Read by the server alone.)
struct Handle(&'static Interface);
static HANDLE: Handle = Handle(&INTERFACE);

fn handle() -> This {
    (&raw const HANDLE).cast_mut().cast()
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(allocator: Ref, bytes: *const u8, length: isize, encoding: u32, external: u8) -> Ref;
    fn CFStringGetCString(string: Ref, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFGetTypeID(value: Ref) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFEqual(a: Ref, b: Ref) -> u8;
    fn CFRelease(value: Ref);
    fn CFUUIDCreateFromUUIDBytes(allocator: Ref, bytes: Uuid) -> Ref;
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
}

const UTF8: u32 = 0x0800_0100;

fn string(text: &str) -> Ref {
    // SAFETY: `text` is valid UTF-8 of that length, copied by the call.
    unsafe { CFStringCreateWithBytes(null(), text.as_ptr(), text.len() as isize, UTF8, 0) }
}

/// # Safety
/// `value` is null or a Core Foundation object.
unsafe fn read_string(value: Ref) -> Option<String> {
    let mut buffer = [0u8; 2048];
    // SAFETY: a CFString (checked), and a buffer of the size given, which is nul-terminated.
    let ok = !value.is_null() && unsafe { CFGetTypeID(value) == CFStringGetTypeID() && CFStringGetCString(value, buffer.as_mut_ptr().cast(), buffer.len() as isize, UTF8) != 0 };
    let end = buffer.iter().position(|b| *b == 0)?;
    ok.then(|| String::from_utf8_lossy(&buffer[..end]).into_owned())
}

static MIX: Mix = Mix::new();
static HOST: AtomicPtr<Host> = AtomicPtr::new(null_mut());
static RATE: AtomicU32 = AtomicU32::new(RATES[0]);
static LEVEL: AtomicU32 = AtomicU32::new(0x3f80_0000);
static MUTED: AtomicBool = AtomicBool::new(false);
static REAL_SPEAKERS: Mutex<String> = Mutex::new(String::new());

/// The device's clock: how many use it, when it began, and which period was told last.
static RUNNING: Mutex<u32> = Mutex::new(0);
static BEGAN: AtomicU64 = AtomicU64::new(0);
static PERIODS: AtomicU64 = AtomicU64::new(0);
/// `f64`: ticks of the Mac's clock in one frame.
static TICKS: AtomicU64 = AtomicU64::new(0);

fn ticks_per_frame() -> f64 {
    let mut base = [1u32, 1];
    // SAFETY: room for the two numbers of `mach_timebase_info_data_t`.
    unsafe { mach_timebase_info(&mut base) };
    1e9 * f64::from(base[1]) / f64::from(base[0].max(1)) / f64::from(RATE.load(Ordering::Relaxed))
}

fn told(object: u32, changed: &[Address]) {
    let host = HOST.load(Ordering::Acquire);
    if !host.is_null() {
        // SAFETY: the server's functions, valid as long as the plug-in.
        unsafe { ((*host).changed)(host, object, changed.len() as u32, changed.as_ptr()) };
    }
}

fn changed(object: u32, selectors: &[u32]) {
    let list: Vec<Address> = selectors.iter().map(|selector| Address { selector: *selector, scope: GLOBAL, element: 0 }).collect();
    told(object, &list);
}

/// A property's value.
enum Value {
    Numbers(Vec<u32>),
    Floats(Vec<f32>),
    Doubles(Vec<f64>),
    Text(String),
    /// `AudioStreamBasicDescription`s, each with the rates it goes with.
    Formats(Vec<Format>, bool),
}
use Value::{Doubles, Floats, Numbers, Text};

#[repr(C)]
#[derive(Clone, Copy)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

impl Format {
    fn of(stream: u32, rate: u32) -> Self {
        let channels = if stream == HEARD { 4 } else { 2 };
        // (Floats, packed, in this Mac's order.)
        Self { rate: f64::from(rate), id: code(b"lpcm"), flags: 1 | 8, bytes_per_packet: channels * 4, frames_per_packet: 1, bytes_per_frame: channels * 4, channels, bits: 32, reserved: 0 }
    }
}

impl Value {
    fn size(&self) -> usize {
        match self {
            Numbers(list) => list.len() * 4,
            Floats(list) => list.len() * 4,
            Doubles(list) => list.len() * 8,
            Text(_) => size_of::<Ref>(),
            Self::Formats(list, ranged) => list.len() * (size_of::<Format>() + if *ranged { 16 } else { 0 }),
        }
    }

    /// The bytes, and the size of one item. A text becomes a CFString the reader releases.
    fn bytes(self) -> (Vec<u8>, usize) {
        match self {
            Numbers(list) => (list.iter().flat_map(|n| n.to_ne_bytes()).collect(), 4),
            Floats(list) => (list.iter().flat_map(|n| n.to_ne_bytes()).collect(), 4),
            Doubles(list) => (list.iter().flat_map(|n| n.to_ne_bytes()).collect(), 8),
            Text(text) => ((string(&text) as usize).to_ne_bytes().to_vec(), size_of::<Ref>()),
            Self::Formats(list, ranged) => {
                let mut bytes = Vec::new();
                for format in list {
                    // SAFETY: 40 bytes of plain numbers without padding.
                    bytes.extend(unsafe { std::mem::transmute::<Format, [u8; size_of::<Format>()]>(format) });
                    if ranged {
                        bytes.extend(format.rate.to_ne_bytes().repeat(2));
                    }
                }
                (bytes, size_of::<Format>() + if ranged { 16 } else { 0 })
            }
        }
    }
}

fn decibels(scalar: f32) -> f32 {
    QUIETEST * (1.0 - scalar.clamp(0.0, 1.0))
}

fn scalar(decibels: f32) -> f32 {
    1.0 - decibels.clamp(QUIETEST, 0.0) / QUIETEST
}

/// The property, or `None` where the object has no such one.
fn property(object: u32, address: Address, qualifier: Option<&str>, asked: Option<f32>) -> Option<Value> {
    let selector = address.selector.to_be_bytes();
    let number = |n: u32| Some(Numbers(vec![n]));
    let text = |t: &str| Some(Text(t.to_owned()));
    // What every object answers.
    let (class, base, owner) = match object {
        PLUGIN => (code(b"aplg"), code(b"aobj"), 0),
        DEVICE => (code(b"adev"), code(b"aobj"), PLUGIN),
        HEARD | PLAYED => (code(b"astr"), code(b"aobj"), DEVICE),
        VOLUME => (code(b"vlme"), code(b"levl"), DEVICE),
        MUTE => (code(b"mute"), code(b"togl"), DEVICE),
        _ => return None,
    };
    match &selector {
        b"clas" => return number(class),
        b"bcls" => return number(base),
        b"stdv" => return number(owner),
        b"lnam" if object != PLUGIN => return text(NAME),
        b"lmak" => return text(MAKER),
        _ => {}
    }
    let rates = || RATES.iter().map(|rate| f64::from(*rate));
    let streams: Vec<u32> = match address.scope {
        INPUT => vec![HEARD],
        OUTPUT => vec![PLAYED],
        _ => vec![HEARD, PLAYED],
    };
    let controls: &[u32] = if address.scope == INPUT { &[] } else { &[VOLUME, MUTE] };
    match (object, &selector) {
        (PLUGIN, b"ownd" | b"dev#") => number(DEVICE),
        (PLUGIN, b"box#" | b"clk#") => Some(Numbers(Vec::new())),
        (PLUGIN, b"uidd") => number(if qualifier == Some(UID) { DEVICE } else { 0 }),
        (PLUGIN, b"piid") => text(UID),
        (PLUGIN, b"rsrc") => text(""),

        (DEVICE, b"ownd") => Some(Numbers([&streams, controls].concat())),
        (DEVICE, b"uid ") => text(UID),
        (DEVICE, b"muid") => text("dev.RustCord.StreamSound.Model"),
        (DEVICE, b"tran") => number(code(b"virt")),
        (DEVICE, b"akin") => number(DEVICE),
        (DEVICE, b"clkd") => number(0),
        (DEVICE, b"livn") => number(1),
        (DEVICE, b"goin") => number(u32::from(*RUNNING.lock().unwrap_or_else(|e| e.into_inner()) > 0)),
        // The Mac's output, but only while RustCord passes the sound on (it has said to where):
        // chosen at any other time, by hand or by macOS, it would be silence. Never its
        // microphone, nor where alerts go.
        (DEVICE, b"dflt") => number(u32::from(address.scope != INPUT && !REAL_SPEAKERS.lock().unwrap_or_else(|e| e.into_inner()).is_empty())),
        (DEVICE, b"sflt" | b"ltnc" | b"saft" | b"hidn") => number(0),
        (DEVICE, b"stm#") => Some(Numbers(streams)),
        (DEVICE, b"ctrl") => Some(Numbers(controls.to_vec())),
        (DEVICE, b"nsrt") => Some(Doubles(vec![f64::from(RATE.load(Ordering::Relaxed))])),
        (DEVICE, b"nsr#") => Some(Doubles(rates().flat_map(|rate| [rate, rate]).collect())),
        (DEVICE, b"dch2") => Some(Numbers(vec![1, 2])),
        (DEVICE, b"ring") => number(PERIOD as u32),
        // Text (`cfst`) without a qualifier, each.
        (DEVICE, b"cust") => Some(Numbers(OWN.iter().flat_map(|own| [*own, code(b"cfst"), 0]).collect())),
        (DEVICE, _) if address.selector == CHOICE => text(&MIX.choice().write()),
        (DEVICE, _) if address.selector == WHO => text(&MIX.who().iter().map(|(pid, plays)| format!("{pid}{}", if *plays { "*" } else { "" })).collect::<Vec<_>>().join(",")),
        (DEVICE, _) if address.selector == SPEAKERS => text(&REAL_SPEAKERS.lock().unwrap_or_else(|e| e.into_inner())),

        (HEARD | PLAYED, b"ownd") => Some(Numbers(Vec::new())),
        (HEARD | PLAYED, b"sact" | b"schn") => number(1),
        (HEARD | PLAYED, b"sdir") => number(u32::from(object == HEARD)),
        (HEARD | PLAYED, b"term") => number(code(if object == HEARD { b"line" } else { b"spkr" })),
        (HEARD | PLAYED, b"ltnc") => number(0),
        (HEARD | PLAYED, b"sfmt" | b"pft ") => Some(Value::Formats(vec![Format::of(object, RATE.load(Ordering::Relaxed))], false)),
        (HEARD | PLAYED, b"sfma" | b"pfta") => Some(Value::Formats(RATES.iter().map(|rate| Format::of(object, *rate)).collect(), true)),

        (VOLUME | MUTE, b"ownd") => Some(Numbers(Vec::new())),
        (VOLUME | MUTE, b"cscp") => number(OUTPUT),
        (VOLUME | MUTE, b"celm") => number(0),
        (VOLUME, b"lcsv") => Some(Floats(vec![f32::from_bits(LEVEL.load(Ordering::Relaxed))])),
        (VOLUME, b"lcdv") => Some(Floats(vec![decibels(f32::from_bits(LEVEL.load(Ordering::Relaxed)))])),
        (VOLUME, b"lcdr") => Some(Doubles(vec![f64::from(QUIETEST), 0.0])),
        (VOLUME, b"lcsd") => Some(Floats(vec![decibels(asked.unwrap_or(1.0))])),
        (VOLUME, b"lcds") => Some(Floats(vec![scalar(asked.unwrap_or(0.0))])),
        (MUTE, b"bcvl") => number(u32::from(MUTED.load(Ordering::Relaxed))),
        _ => None,
    }
}

fn may_set(object: u32, selector: u32) -> bool {
    match (object, &selector.to_be_bytes()) {
        (DEVICE, b"nsrt") | (HEARD | PLAYED, b"sfmt" | b"pft " | b"sact") | (VOLUME, b"lcsv" | b"lcdv") | (MUTE, b"bcvl") => true,
        (DEVICE, _) => selector == CHOICE || selector == SPEAKERS,
        _ => false,
    }
}

/// Called by macOS, by the name in Info.plist.
#[unsafe(no_mangle)]
pub extern "C" fn rustcord_sound_create(_allocator: Ref, kind: Ref) -> *mut c_void {
    // SAFETY: a UUID object of our own, compared with the one asked for and released.
    unsafe {
        let ours = CFUUIDCreateFromUUIDBytes(null(), TYPE);
        let same = !kind.is_null() && CFEqual(kind, ours) != 0;
        CFRelease(ours);
        if same { handle() } else { null_mut() }
    }
}

extern "C" fn query(_: This, id: Uuid, out: *mut This) -> i32 {
    const NO_INTERFACE: i32 = 0x8000_0004_u32 as i32;
    if out.is_null() {
        return code(b"what") as i32;
    }
    let known = id == UNKNOWN || id == DRIVER;
    // SAFETY: checked above.
    unsafe { *out = if known { handle() } else { null_mut() } };
    if known { OK } else { NO_INTERFACE }
}

// (There is one of it, for as long as the sound server runs.)
extern "C" fn retain(_: This) -> u32 {
    1
}

extern "C" fn release(_: This) -> u32 {
    1
}

extern "C" fn initialize(_: This, host: *const Host) -> Status {
    HOST.store(host.cast_mut(), Ordering::Release);
    TICKS.store(ticks_per_frame().to_bits(), Ordering::Relaxed);
    OK
}

extern "C" fn create(_: This, _: Ref, _: *const ClientInfo, _: *mut u32) -> Status {
    code(b"unop") as Status
}

extern "C" fn destroy(_: This, _: u32) -> Status {
    code(b"unop") as Status
}

extern "C" fn add_client(_: This, _: u32, info: *const ClientInfo) -> Status {
    // SAFETY: the server's, valid for the call.
    if let Some(info) = unsafe { info.as_ref() } {
        MIX.opened(info.client, info.pid);
    }
    OK
}

extern "C" fn remove_client(_: This, _: u32, info: *const ClientInfo) -> Status {
    // SAFETY: as above.
    if let Some(info) = unsafe { info.as_ref() } {
        MIX.closed(info.client);
    }
    OK
}

/// The new rate, once the server has stopped everybody for it.
extern "C" fn perform(_: This, device: u32, rate: u64, _: *mut c_void) -> Status {
    let Some(rate) = RATES.iter().find(|known| u64::from(**known) == rate) else { return BAD_VALUE };
    if device != DEVICE {
        return BAD_OBJECT;
    }
    RATE.store(*rate, Ordering::Relaxed);
    TICKS.store(ticks_per_frame().to_bits(), Ordering::Relaxed);
    OK
}

extern "C" fn abort(_: This, _: u32, _: u64, _: *mut c_void) -> Status {
    OK
}

/// # Safety
/// `address` is null or valid; `qualifier` is null or `size` bytes.
unsafe fn look(object: u32, address: *const Address, size: u32, qualifier: Ref) -> Option<Value> {
    // SAFETY: the caller's word.
    let address = unsafe { *address.as_ref()? };
    // (The one question with a qualifier: which device has this lasting name?)
    let name = (address.selector == code(b"uidd") && size as usize == size_of::<Ref>() && !qualifier.is_null())
        // SAFETY: the qualifier is a CFString there.
        .then(|| unsafe { read_string(qualifier.cast::<Ref>().read_unaligned()) })
        .flatten();
    property(object, address, name.as_deref(), None)
}

extern "C" fn has(_: This, object: u32, _: i32, address: *const Address) -> u8 {
    // SAFETY: the server's address.
    u8::from(unsafe { look(object, address, 0, null()) }.is_some())
}

extern "C" fn settable(_: This, object: u32, _: i32, address: *const Address, out: *mut u8) -> Status {
    // SAFETY: the server's pointers, valid for the call.
    unsafe {
        if look(object, address, 0, null()).is_none() {
            return UNKNOWN_PROPERTY;
        }
        if !out.is_null() {
            *out = u8::from(may_set(object, (*address).selector));
        }
    }
    OK
}

extern "C" fn size(_: This, object: u32, _: i32, address: *const Address, qualifier_size: u32, qualifier: Ref, out: *mut u32) -> Status {
    // SAFETY: the server's pointers, valid for the call.
    let Some(value) = (unsafe { look(object, address, qualifier_size, qualifier) }) else { return UNKNOWN_PROPERTY };
    if out.is_null() {
        return BAD_VALUE;
    }
    // SAFETY: as above.
    unsafe { *out = value.size() as u32 };
    OK
}

#[allow(clippy::too_many_arguments)]
extern "C" fn get(_: This, object: u32, _: i32, address: *const Address, qualifier_size: u32, qualifier: Ref, room: u32, written: *mut u32, out: *mut c_void) -> Status {
    // SAFETY: the server's pointers, valid for the call, `out` with `room` bytes.
    unsafe {
        let Some(mut value) = look(object, address, qualifier_size, qualifier) else { return UNKNOWN_PROPERTY };
        if written.is_null() || out.is_null() {
            return BAD_VALUE;
        }
        // (The volume to translate comes in where the answer goes.)
        if matches!(&(*address).selector.to_be_bytes(), b"lcsd" | b"lcds") {
            if room < 4 {
                return WRONG_SIZE;
            }
            match property(object, *address, None, Some(out.cast::<f32>().read_unaligned())) {
                Some(translated) => value = translated,
                None => return UNKNOWN_PROPERTY,
            }
        }
        let room = room as usize;
        if matches!(value, Text(_)) && room < size_of::<Ref>() {
            return WRONG_SIZE;
        }
        // (A list is cut to the room there is, whole items only.)
        let (bytes, item) = value.bytes();
        let length = bytes.len().min(room / item * item);
        if length == 0 && !bytes.is_empty() {
            return WRONG_SIZE;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), length);
        *written = length as u32;
    }
    OK
}

/// Another rate: the server stops everybody, then calls [`perform`].
fn change_rate(rate: f64) -> Status {
    let Some(known) = RATES.iter().find(|known| f64::from(**known) == rate) else { return BAD_VALUE };
    let host = HOST.load(Ordering::Acquire);
    if *known != RATE.load(Ordering::Relaxed) && !host.is_null() {
        // SAFETY: the server's functions, valid as long as the plug-in.
        unsafe { ((*host).reconfigure)(host, DEVICE, u64::from(*known), null_mut()) };
    }
    OK
}

extern "C" fn set(_: This, object: u32, _: i32, address: *const Address, _: u32, _: Ref, size: u32, data: Ref) -> Status {
    // SAFETY: the server's pointers, valid for the call, `data` with `size` bytes; each read
    // below is no longer than that.
    unsafe {
        if look(object, address, 0, null()).is_none() {
            return UNKNOWN_PROPERTY;
        }
        let selector = (*address).selector;
        if !may_set(object, selector) || data.is_null() {
            return BAD_VALUE;
        }
        let size = size as usize;
        if object == DEVICE && (selector == CHOICE || selector == SPEAKERS) {
            if size < size_of::<Ref>() {
                return WRONG_SIZE;
            }
            let Some(text) = read_string(data.cast::<Ref>().read_unaligned()) else { return BAD_VALUE };
            if selector == SPEAKERS {
                *REAL_SPEAKERS.lock().unwrap_or_else(|e| e.into_inner()) = text;
                let address = Address { selector: code(b"dflt"), scope: OUTPUT, element: 0 };
                told(DEVICE, &[address]);
            } else {
                let Some(choice) = Choice::parse(&text) else { return BAD_VALUE };
                MIX.choose(choice);
            }
            return OK;
        }
        if object == DEVICE || object == HEARD || object == PLAYED {
            if selector == code(b"sact") {
                return OK;
            }
            // (A format begins with its rate, the only thing that can differ.)
            return if size < 8 { WRONG_SIZE } else { change_rate(data.cast::<f64>().read_unaligned()) };
        }
        if size < 4 {
            return WRONG_SIZE;
        }
        if object == MUTE {
            MUTED.store(data.cast::<u32>().read_unaligned() != 0, Ordering::Relaxed);
            changed(MUTE, &[code(b"bcvl")]);
        } else {
            let value = data.cast::<f32>().read_unaligned();
            let level = if selector == code(b"lcdv") { scalar(value) } else { value.clamp(0.0, 1.0) };
            LEVEL.store(level.to_bits(), Ordering::Relaxed);
            changed(VOLUME, &[code(b"lcsv"), code(b"lcdv")]);
        }
    }
    OK
}

extern "C" fn start(_: This, device: u32, _: u32) -> Status {
    if device != DEVICE {
        return BAD_OBJECT;
    }
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    if *running == 0 {
        MIX.began();
        PERIODS.store(0, Ordering::Relaxed);
        // SAFETY: reads the clock.
        BEGAN.store(unsafe { mach_absolute_time() }, Ordering::Relaxed);
    }
    *running += 1;
    OK
}

extern "C" fn stop(_: This, device: u32, _: u32) -> Status {
    if device != DEVICE {
        return BAD_OBJECT;
    }
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    *running = running.saturating_sub(1);
    OK
}

/// The last whole period that has begun, by the Mac's own clock.
extern "C" fn zero_time(_: This, device: u32, _: u32, sample: *mut f64, host: *mut u64, seed: *mut u64) -> Status {
    if device != DEVICE {
        return BAD_OBJECT;
    }
    let period = f64::from_bits(TICKS.load(Ordering::Relaxed)) * PERIOD as f64;
    let began = BEGAN.load(Ordering::Relaxed);
    // SAFETY: reads the clock.
    let now = unsafe { mach_absolute_time() };
    let periods = (now.saturating_sub(began) as f64 / period) as u64;
    // (Never backwards.)
    let periods = PERIODS.fetch_max(periods, Ordering::Relaxed).max(periods);
    // SAFETY: the server's pointers, valid for the call.
    unsafe {
        *sample = (periods * PERIOD) as f64;
        *host = began + (periods as f64 * period) as u64;
        *seed = 1;
    }
    OK
}

const READ: u32 = code(b"read");
const EACH: u32 = code(b"pout");
const WRITE: u32 = code(b"rite");

extern "C" fn will_do(_: This, _: u32, _: u32, operation: u32, will: *mut u8, in_place: *mut u8) -> Status {
    // SAFETY: the server's pointers, valid for the call where not null.
    unsafe {
        if !will.is_null() {
            *will = u8::from(matches!(operation, READ | EACH | WRITE));
        }
        if !in_place.is_null() {
            *in_place = 1;
        }
    }
    OK
}

extern "C" fn begin(_: This, _: u32, _: u32, _: u32, _: u32, _: *const Cycle) -> Status {
    OK
}

/// On the sound thread: nothing here allocates or waits.
#[allow(clippy::too_many_arguments)]
extern "C" fn operate(_: This, _: u32, stream: u32, client: u32, operation: u32, frames: u32, cycle: *const Cycle, buffer: *mut c_void, _: *mut c_void) -> Status {
    // SAFETY: the server's pointers, valid for the call.
    let Some(cycle) = (unsafe { cycle.as_ref() }) else { return BAD_VALUE };
    if buffer.is_null() {
        return OK;
    }
    let moment = |stamp: &TimeStamp| stamp.sample.max(0.0) as u64;
    let frames = frames as usize;
    // SAFETY: `frames` of the stream's format (`Format::of`): four floats each when recorded,
    // two when played.
    unsafe {
        match (stream, operation) {
            (HEARD, READ) => MIX.read(moment(&cycle.input), std::slice::from_raw_parts_mut(buffer.cast(), frames * 4)),
            (PLAYED, EACH) => MIX.played(client, moment(&cycle.output), std::slice::from_raw_parts(buffer.cast_const().cast(), frames * 2)),
            (PLAYED, WRITE) => MIX.mixed(moment(&cycle.output), std::slice::from_raw_parts(buffer.cast_const().cast(), frames * 2)),
            _ => {}
        }
    }
    OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(object: u32, selector: &[u8; 4], scope: u32) -> Vec<u8> {
        let address = Address { selector: code(selector), scope, element: 0 };
        let (mut length, mut written) = (0, 0);
        assert_eq!(size(handle(), object, 0, &address, 0, null(), &mut length), OK);
        let mut bytes = vec![0u8; length as usize];
        assert_eq!(get(handle(), object, 0, &address, 0, null(), length, &mut written, bytes.as_mut_ptr().cast()), OK);
        assert_eq!(length, written);
        bytes
    }

    #[test]
    fn it_describes_itself() {
        assert_eq!(size_of::<TimeStamp>(), 64);
        assert_eq!(size_of::<Cycle>(), 224);
        assert_eq!(read(PLUGIN, b"dev#", GLOBAL), DEVICE.to_ne_bytes());
        assert_eq!(read(DEVICE, b"stm#", INPUT), HEARD.to_ne_bytes());
        assert_eq!(read(HEARD, b"sfmt", GLOBAL).len(), 40);
        assert_eq!(read(PLAYED, b"sfma", GLOBAL).len(), 56 * RATES.len());
        assert_eq!(read(DEVICE, b"cust", GLOBAL).len(), 12 * OWN.len());
        let address = Address { selector: code(b"what"), scope: GLOBAL, element: 0 };
        assert_eq!(has(handle(), DEVICE, 0, &address), 0);
    }

    #[test]
    fn text_goes_both_ways() {
        let address = Address { selector: SPEAKERS, scope: GLOBAL, element: 0 };
        let speakers = string("AppleHDA:é");
        assert_eq!(set(handle(), DEVICE, 0, &address, 0, null(), 8, (&raw const speakers).cast()), OK);
        // SAFETY: made above; `read` gives a CFString of its own.
        unsafe {
            CFRelease(speakers);
            let back = usize::from_ne_bytes(read(DEVICE, b"rcsp", GLOBAL).try_into().unwrap()) as Ref;
            assert_eq!(read_string(back).as_deref(), Some("AppleHDA:é"));
            CFRelease(back);
        }
    }

    #[test]
    fn the_volume_translates() {
        for level in [0.0, 0.3, 1.0] {
            assert!((scalar(decibels(level)) - level).abs() < 1e-5);
        }
    }
}
