// RustCord addition (not from Serein); MIT OR Apache-2.0 like the rest of the crate.
//! What a call costs the processor, stage by stage:
//! `cargo test -p voice --release -- --ignored --nocapture what_a_call_costs`.
use crate::Frame;
use std::time::{Duration, Instant};

const SECONDS: usize = 20;

/// The time `work` takes for each second of a call, over 20 ms frames.
fn per_second(name: &str, mut work: impl FnMut(usize)) -> Duration {
    let frames = SECONDS * 50;
    // (Warm caches and settled filters first.)
    for index in 0..50 {
        work(index);
    }
    let start = Instant::now();
    for index in 0..frames {
        work(index);
    }
    let each = start.elapsed() / SECONDS as u32;
    println!("{name:<44} {:>7.2} ms a second", each.as_secs_f64() * 1000.0);
    each
}

fn frame(samples: &[f32], index: usize) -> Frame {
    let start = index % (samples.len() / 960) * 960;
    samples[start..start + 960].try_into().unwrap()
}

fn settings(echo_cancellation: bool) {
    crate::set_audio_settings(&crate::AudioSettings { echo_cancellation, voice_isolation: true, automatic_gain_control: true, ..Default::default() });
}

#[test]
#[ignore = "a measurement"]
fn what_a_call_costs() {
    let (far, echo) = crate::echo::test_call(8, 80);
    let quiet = [0.0002f32; 960];
    let mut canceller = crate::echo::Canceller::default();
    per_second("echo cancellation, they talk", |i| {
        canceller.played(&frame(&far, i));
        canceller.capture(&mut frame(&echo, i));
    });
    let mut canceller = crate::echo::Canceller::default();
    per_second("echo cancellation, nobody talks", |_| {
        canceller.played(&[0.0; 960]);
        canceller.capture(&mut { quiet });
    });
    let mut processing = crate::settings::Processing::default();
    settings(false);
    per_second("noise suppression and gain, you talk", |i| {
        processing.apply(&mut frame(&far, i));
    });
    let mut processing = crate::settings::Processing::default();
    per_second("noise suppression and gain, silence", |_| {
        processing.apply(&mut { quiet });
    });
        let mut encoder = crate::transport::opus_encoder().unwrap();
    let mut encoded = [0; 1275];
    let mut packets = Vec::new();
    per_second("Opus, you talk", |i| {
        let length = encoder.encode_float(&frame(&far, i), &mut encoded).unwrap();
        packets.push(encoded[..length].to_vec());
    });
    let mut mixer = crate::mixer::Mixer::default();
    mixer.announce(1, 1).unwrap();
    per_second("one of them talks", |i| {
        mixer.push(1, i as u16, packets[i % packets.len()].clone());
        mixer.pop_with_volumes(&[]);
    });
    let mut mixer = crate::mixer::Mixer::default();
    for user in 1..=10 {
        mixer.announce(user, user as u32).unwrap();
    }
    per_second("ten people are there, nobody talks", |_| {
        mixer.pop_with_volumes(&[]);
    });
}
