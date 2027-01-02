//! Plays a clip for real. AVFoundation talks to the main thread, which cargo's
//! own test runner keeps waiting: this one runs its event loop there instead.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn main() {
    use macvideo::player::{Player, State};
    use std::time::{Duration, Instant};

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopDefaultMode: *const std::ffi::c_void;
        fn CFRunLoopRunInMode(mode: *const std::ffi::c_void, seconds: f64, once: u8) -> i32;
    }

    let work = std::thread::spawn(|| {
        let until = |what: &str, mut done: Box<dyn FnMut() -> bool + '_>| {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(20), "waited too long: {what}");
                std::thread::sleep(Duration::from_millis(4));
            }
        };
        let player = Player::open(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/clip.mp4")).expect("opens");
        player.set_volume(0.0);
        until("ready", Box::new(|| player.state() == State::Ready));
        assert!((player.duration().unwrap() - 2.0).abs() < 0.1, "{:?}", player.duration());
        until("a first picture while paused", Box::new(|| player.picture().is_some()));
        let mut times = Vec::new();
        player.play(1.0);
        let start = Instant::now();
        until("the end", Box::new(|| {
            if let Some((picture, at)) = player.picture() {
                assert_eq!((picture.width(), picture.height()), (320, 180));
                assert!(picture.surface().is_some());
                times.push(at);
            }
            !player.running()
        }));
        println!("{} pictures in {:?}", times.len(), start.elapsed());
        assert!(times.len() >= 20, "{times:?}");
        assert!(times.windows(2).all(|t| t[0] <= t[1]), "{times:?}");
        player.seek(1.0);
        until("the picture at one second", Box::new(|| player.picture().is_some_and(|(_, at)| (at - 1.0).abs() < 0.06)));
        assert!(!player.running());
        // Picture by picture, both ways.
        let mut at = player.position();
        for by in [1, 1, -1] {
            player.step(by);
            until("the next picture", Box::new(|| player.picture().is_some()));
            let now = player.position();
            println!("step {by}: {at:.4} to {now:.4}");
            assert!((now - at) * f64::from(by) > 0.001 && (now - at).abs() < 0.1, "{at} to {now}");
            at = now;
        }
        // The second that is left, twice as fast.
        player.play(2.0);
        let start = Instant::now();
        until("the end again", Box::new(|| !player.running()));
        println!("a second at double speed took {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_millis(950), "{:?}", start.elapsed());
        // A slider dragged along: each jump is over before the next, and shows a picture.
        for at in [0.3, 1.6, 0.9] {
            let start = Instant::now();
            player.seek_near(at);
            until("a jump", Box::new(|| !player.seeking()));
            until("its picture", Box::new(|| player.picture().is_some_and(|(_, shown)| (shown - at).abs() < 1.1)));
            println!("near {at}: {:?}", start.elapsed());
        }
        drop(player);
        let missing = Player::open("/nonexistent.mp4").expect("opens later");
        until("a failure", Box::new(|| matches!(missing.state(), State::Failed(_))));
    });
    while !work.is_finished() {
        // SAFETY: runs this (main) thread's own event loop for a moment.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 0) };
    }
    if work.join().is_err() {
        std::process::exit(1);
    }
    println!("ok");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
