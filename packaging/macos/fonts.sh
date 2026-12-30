#!/bin/sh
# Puts the fonts in fonts.txt into the folder given (RustCord.app's
# Resources/Fonts): Google's Noto fonts for the scripts, symbols and styled
# letters macOS's own fonts lack, above all macOS 10.15's. RustCord asks them
# in the order of `MAC_FONTS` (apps/rustcord/src/style.rs) and only reads the
# parts it draws with. Kept in target/mac-fonts between runs.
set -eu

out=$1
kept=target/mac-fonts
from=https://raw.githubusercontent.com/google/fonts/ba5b6e57f9ba58c967fbe54dafb5eaa12fcc77c9/ofl
mkdir -p "$out" "$kept"

have() {
    [ -f "$kept/$2" ] && [ "$(shasum -a 256 "$kept/$2" | cut -d ' ' -f 1)" = "$1" ]
}

while read -r sum name path; do
    if ! have "$sum" "$name"; then
        curl --fail --silent --show-error --location --retry 4 --output "$kept/$name" "$from/$path"
        have "$sum" "$name" || { echo "$name isn't the file expected"; exit 1; }
    fi
    cp "$kept/$name" "$out/"
done < packaging/macos/fonts.txt
# (The licence is the same for all of them.)
curl --fail --silent --show-error --location --retry 4 --output "$out/OFL.txt" "$from/notosans/OFL.txt"
