#!/bin/sh
# Makes dist/RustCord-<version>-macos-universal.dmg (RustCord.app for Apple
# Silicon and Intel Macs, next to a link to Applications) and its .sha256.
# Run on a Mac from the repository root, after
#   cargo build --release -p rustcord -p nowplaying-mac-helper -p stream-sound-driver --target aarch64-apple-darwin
#   cargo build --release -p rustcord -p nowplaying-mac-helper -p stream-sound-driver --target x86_64-apple-darwin
# or give the two programs: package.sh <arm64 rustcord> <x86_64 rustcord>. The
# Now Playing helper (libnowplaying_mac_helper.dylib) and the sound device
# (libstream_sound_driver.dylib) are taken from next to each.
# "package.sh --intel <x86_64 rustcord>" makes one for Intel Macs alone, a
# smaller file: RustCord-<version>-macos10.15-intel.dmg.
set -eu

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
helper=libnowplaying_mac_helper.dylib
if [ "${1:-}" = "--intel" ]; then
    name="RustCord-$version-macos10.15-intel"
    set -- "${2:-target/x86_64-apple-darwin/release/rustcord}"
else
    name="RustCord-$version-macos-universal"
    set -- "${1:-target/aarch64-apple-darwin/release/rustcord}" "${2:-target/x86_64-apple-darwin/release/rustcord}"
fi
stage="dist/macos"
identifier=$(sed -n '/CFBundleIdentifier/{n;s:.*<string>\(.*\)</string>.*:\1:p;}' packaging/macos/Info.plist)
app="$stage/RustCord.app"

rm -rf "$stage"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/rustcord" "$@"
chmod 755 "$app/Contents/MacOS/rustcord"
# What reads macOS's Now Playing for RustCord: Apple's /usr/bin/perl loads it
# (see crates/nowplaying-mac-helper).
beside() {
    file=$1
    out=$2
    shift 2
    for program in "$@"; do
        set -- "$@" "$(dirname "$program")/$file"
        shift
    done
    lipo -create -output "$out" "$@"
    chmod 755 "$out"
}
beside "$helper" "$app/Contents/Frameworks/$helper" "$@"
# RustCord's sound device for streams, which it installs when asked to (see
# crates/stream-sound-driver).
driver="$app/Contents/Resources/RustCord Sound.driver"
mkdir -p "$driver/Contents/MacOS"
cp crates/stream-sound-driver/Info.plist "$driver/Contents/Info.plist"
beside libstream_sound_driver.dylib "$driver/Contents/MacOS/stream_sound_driver" "$@"
sed "s/@VERSION@/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
cp LICENSE THIRD_PARTY_NOTICES.md "$app/Contents/Resources/"
sh packaging/macos/fonts.sh "$app/Contents/Resources/Fonts"

# The icon in the sizes the Finder and the Dock ask for (on Apple's grid:
# smaller in its square than the other systems' icon, with a shadow).
iconset="$stage/RustCord.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" packaging/macos/icon.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
    sips -z "$((size * 2))" "$((size * 2))" packaging/macos/icon.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/RustCord.icns"
rm -rf "$iconset"

# Signed ad hoc (Apple Silicon runs nothing unsigned), not with a Developer
# ID: the first start needs "Open Anyway", see the README. What is inside
# first, as a bundle's own code is signed before the bundle.
codesign --force --sign - "$app/Contents/Frameworks/$helper"
codesign --force --sign - "$driver"
# (macOS knows a program without a Developer ID by its exact bytes, so each
# version would have to be allowed to record the screen, use the microphone
# and so on again. Told to go by the identifier, it keeps what it was allowed.)
codesign --force --sign - --requirements '=designated => identifier "'"$identifier"'"' "$app"

ln -s /Applications "$stage/Applications"
rm -f "dist/$name.dmg"
# hdiutil now and then finds the disk image busy on GitHub's Macs: try again.
for attempt in 1 2 3; do
    hdiutil create -volname RustCord -srcfolder "$stage" -fs HFS+ -format UDZO "dist/$name.dmg" >/dev/null && break
    echo "hdiutil failed (attempt $attempt), trying again"
    sleep 10
done
[ -f "dist/$name.dmg" ]
(cd dist && shasum -a 256 "$name.dmg" > "$name.dmg.sha256")
rm -rf "$stage"
echo "dist/$name.dmg"
