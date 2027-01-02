//! Keeping macOS from slowing RustCord down while pictures and sound have to
//! come on time. An app whose window is covered is put to "nap": its timers
//! come late and its threads run on what the others leave. That is just the
//! case of someone who streams a game.
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{class, msg_send};
use objc2_foundation::{NSObjectProtocol, NSString};
use std::sync::{Mutex, PoisonError};

extern "C" {
    fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
}

/// `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical`:
/// no nap and timers on time, while the Mac may still go to sleep.
const ON_TIME: u64 = 0x00EF_FFFF | 0xFF_0000_0000;

struct Activity(Retained<ProtocolObject<dyn NSObjectProtocol>>);
// SAFETY: a token, only ever given back to NSProcessInfo, which is thread-safe.
unsafe impl Send for Activity {}

/// How many are at work, and what macOS was told when the first began.
static AT_WORK: Mutex<(usize, Option<Activity>)> = Mutex::new((0, None));

/// While one of these is around, macOS keeps RustCord on time.
pub struct Awake(());

impl Awake {
    pub fn new() -> Self {
        let mut at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
        at_work.0 += 1;
        if at_work.1.is_none() {
            at_work.1 = autoreleasepool(|_| {
                let why = NSString::from_str("Voice and video");
                // SAFETY: both methods as NSProcessInfo.h declares them; thread-safe.
                let token: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>> = unsafe {
                    let process: Retained<AnyObject> = msg_send![class!(NSProcessInfo), processInfo];
                    msg_send![&*process, beginActivityWithOptions: ON_TIME, reason: &*why]
                };
                token.map(Activity)
            });
        }
        Self(())
    }
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        let mut at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
        at_work.0 -= 1;
        if at_work.0 > 0 {
            return;
        }
        if let Some(Activity(token)) = at_work.1.take() {
            // SAFETY: the token `beginActivityWithOptions:reason:` returned, ended once.
            unsafe {
                let process: Retained<AnyObject> = msg_send![class!(NSProcessInfo), processInfo];
                let _: () = msg_send![&*process, endActivity: &*token];
            }
        }
    }
}

/// The calling thread's work shows or is heard at once: it goes before other
/// work, also when a game keeps every core busy.
pub fn urgent_thread() {
    const USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: changes the calling thread's own scheduling class.
    let _ = unsafe { pthread_set_qos_class_self_np(USER_INTERACTIVE, 0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_one_lets_macos_rest_again() {
        let (first, second) = (Awake::new(), Awake::new());
        assert!(AT_WORK.lock().unwrap().1.is_some());
        drop(first);
        assert!(AT_WORK.lock().unwrap().1.is_some());
        drop(second);
        assert!(AT_WORK.lock().unwrap().1.is_none());
        urgent_thread();
    }
}
