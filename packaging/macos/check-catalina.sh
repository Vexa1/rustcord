#!/bin/sh
# Fails if the program given can't start on macOS 10.15: it names a function or
# a framework that isn't there and isn't optional.
set -eu

bin=$1
otool -l "$bin" | awk '/LC_BUILD_VERSION|LC_VERSION_MIN/{f=1} f && /minos|version/{print "minimum macOS: " $2; exit}'

# Frameworks newer than 10.15 (a weak one is optional).
if otool -l "$bin" | grep -A2 "cmd LC_LOAD_DYLIB" | grep -E "UniformTypeIdentifiers|ScreenCaptureKit"; then
    echo "needs a framework macOS 10.15 doesn't have"
    exit 1
fi
if nm -u "$bin" | grep -E "ProcessTap|_SCStream"; then
    echo "needs functions macOS 10.15 doesn't have"
    exit 1
fi
echo "nothing newer than macOS 10.15 is required"
