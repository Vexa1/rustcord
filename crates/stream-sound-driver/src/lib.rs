//! RustCord's own sound device on macOS: what makes the sound of a stream possible.
//!
//! Before macOS 14 no program may listen to the others, but a sound device sees what each of
//! them plays. While a stream has sound, RustCord makes this one the Mac's output, passes
//! everything on to the real speakers, and streams the programs it was told to
//! (`crates/macvideo/src/sound.rs` is RustCord's side of it).
//!
//! The device has a stereo output, and an input of four channels: everything that was played,
//! then only what is to be streamed. It is loaded by macOS's sound server from
//! `/Library/Audio/Plug-Ins/HAL`, where RustCord puts it when asked to. It keeps nothing,
//! writes no files and uses no network.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mix;
#[cfg(target_os = "macos")]
mod plugin;

/// Raised with every change to the driver. The same number stands in Info.plist.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn the_description_has_the_same_version() {
        let plist = include_str!("../Info.plist");
        let after = plist.split("<key>CFBundleVersion</key>").nth(1).unwrap();
        assert_eq!(after.split("<string>").nth(1).unwrap().split('<').next().unwrap(), super::VERSION.to_string());
    }
}
