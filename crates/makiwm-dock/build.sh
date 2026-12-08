#!/bin/sh
# Build makiwm's Dock plug-in payload (MAKI-65).
#
# The Dock is arm64e and only loads arm64e libraries, so the payload is C compiled with clang
# (stable Rust can't emit arm64e). Output goes next to the makiwm binary so `makiwm plugin load`
# finds it.
#
#   crates/makiwm-dock/build.sh [debug|release]   (default: debug)
#
# --selftest also builds a host-arch test binary (SkyLight stubbed) and runs the wire-protocol
# self-test against crates/makiwm-dock-ipc's `send` example.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
profile=debug
selftest=0
for arg in "$@"; do
    case "$arg" in
        debug|release) profile=$arg ;;
        --selftest) selftest=1 ;;
        *) echo "usage: build.sh [debug|release] [--selftest]" >&2; exit 2 ;;
    esac
done

out="$root/target/$profile/libmakiwm_dock.dylib"
mkdir -p "$root/target/$profile"

echo "building $out (arm64e)"
clang -arch arm64e -dynamiclib -O2 -Wall -Wextra \
    -install_name @rpath/libmakiwm_dock.dylib \
    -framework CoreFoundation -framework SkyLight -F /System/Library/PrivateFrameworks \
    -o "$out" "$here/payload.c"
# Ad-hoc sign so the Dock's library validation accepts it on a SIP-relaxed Mac.
codesign -f -s - "$out" >/dev/null 2>&1 || true
echo "ok: $(lipo -archs "$out")"

if [ "$selftest" -eq 1 ]; then
    echo "running wire-protocol self-test"
    tb="$root/target/$profile/makiwm-dock-selftest"
    clang -DMAKIWM_DOCK_STANDALONE -O0 -Wall -Wextra -o "$tb" "$here/payload.c"
    ( cd "$root" && cargo build -q -p makiwm-dock-ipc --example send )
    tmp="/tmp/mkdock-selftest-$$"
    mkdir -p "$tmp/Library/Application Support/makiwm"
    HOME="$tmp" "$tb" &
    pid=$!
    trap 'kill "$pid" 2>/dev/null || true; rm -rf "$tmp"' EXIT INT TERM
    sleep 0.3
    HOME="$tmp" "$root/target/debug/examples/send" 42 -1767 1200
    kill "$pid" 2>/dev/null || true
    rm -rf "$tmp"
    trap - EXIT INT TERM
    echo "self-test done"
fi
