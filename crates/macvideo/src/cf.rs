//! The little of Core Foundation the rest needs.
use std::ffi::{c_void, CStr};
use std::ptr::null;

pub(crate) type Ref = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;
    static kCFTypeArrayCallBacks: u8;
    pub(crate) static kCFBooleanTrue: Ref;
    pub(crate) static kCFBooleanFalse: Ref;
    pub(crate) fn CFRetain(value: Ref) -> Ref;
    fn CFRelease(value: Ref);
    fn CFNumberCreate(allocator: Ref, kind: isize, value: *const c_void) -> Ref;
    fn CFDictionaryCreate(allocator: Ref, keys: *const Ref, values: *const Ref, count: isize, key_calls: *const u8, value_calls: *const u8) -> Ref;
    fn CFArrayCreate(allocator: Ref, values: *const Ref, count: isize, calls: *const u8) -> Ref;
    pub(crate) fn CFBooleanGetValue(value: Ref) -> u8;
    pub(crate) fn CFEqual(a: Ref, b: Ref) -> u8;
}

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
}

/// A Core Foundation object this crate owns one reference to (or null).
pub(crate) struct Owned(pub Ref);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: created or retained by whoever made this `Owned`, released once.
            unsafe { CFRelease(self.0) }
        }
    }
}

/// `value` as a `CFNumber`.
pub(crate) fn int(value: i32) -> Owned {
    const SINT32: isize = 3;
    // SAFETY: the pointer is valid for the call, which copies the number.
    Owned(unsafe { CFNumberCreate(null(), SINT32, std::ptr::from_ref(&value).cast()) })
}

pub(crate) fn float(value: f64) -> Owned {
    const FLOAT64: isize = 6;
    // SAFETY: as in `int`.
    Owned(unsafe { CFNumberCreate(null(), FLOAT64, std::ptr::from_ref(&value).cast()) })
}

pub(crate) fn boolean(value: bool) -> Ref {
    // SAFETY: immutable constants of the framework.
    unsafe { if value { kCFBooleanTrue } else { kCFBooleanFalse } }
}

/// A dictionary, which keeps its own references to the keys and values.
pub(crate) fn dictionary(pairs: &[(Ref, Ref)]) -> Owned {
    let (keys, values): (Vec<Ref>, Vec<Ref>) = pairs.iter().copied().unzip();
    // SAFETY: `count` live objects in each array, retained by the dictionary.
    Owned(unsafe {
        CFDictionaryCreate(null(), keys.as_ptr(), values.as_ptr(), pairs.len() as isize, &raw const kCFTypeDictionaryKeyCallBacks, &raw const kCFTypeDictionaryValueCallBacks)
    })
}

pub(crate) fn array(values: &[Ref]) -> Owned {
    // SAFETY: as in `dictionary`.
    Owned(unsafe { CFArrayCreate(null(), values.as_ptr(), values.len() as isize, &raw const kCFTypeArrayCallBacks) })
}

/// A function or constant that some macOS versions lack, looked up while
/// running: naming it directly would keep RustCord from starting on those.
pub(crate) fn symbol(name: &CStr) -> Option<*mut c_void> {
    /// Every library the process has loaded.
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    // SAFETY: a plain lookup by a nul-terminated name.
    let found = unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) };
    (!found.is_null()).then_some(found)
}

/// A framework's string constant, by [`symbol`].
pub(crate) fn constant(name: &CStr) -> Option<Ref> {
    // SAFETY: the symbol is a `CFStringRef` variable that lives as long as the process.
    symbol(name).map(|variable| unsafe { *variable.cast::<Ref>() }).filter(|value| !value.is_null())
}
