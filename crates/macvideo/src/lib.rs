//! Video on a Mac's own hardware, from macOS 10.15 on: H.264 decoding and
//! encoding (VideoToolbox), screen capture, and video files (AVFoundation).
//!
//! Every picture is a [`PixelBuffer`]: memory the graphics card and the video
//! hardware share. The screen's pictures go to the encoder, and decoded ones
//! to the window, without the processor copying or converting a pixel.
#![cfg(target_os = "macos")]
// Calls into Apple's C and Objective-C frameworks: each block says what it relies on.
#![allow(unsafe_code)]

pub mod awake;
mod cf;
pub mod clip;
pub mod decode;
pub mod encode;
pub mod export;
mod pixel;
pub mod player;
pub mod screen;
pub mod sound;
pub mod window;

pub use pixel::{Layout, Matrix, PixelBuffer, Planes};
