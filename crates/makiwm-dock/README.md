# makiwm-dock

makiwm's Dock plug-in payload (MAKI-65). `payload.c` is compiled with clang as an **arm64e** dylib
and loaded into `Dock.app` by `makiwm plugin load`. The Dock only loads arm64e libraries, which is
why this is C rather than Rust (stable Rust can't emit arm64e).

Once loaded, it opens `~/Library/Application Support/makiwm/dock.sock`, speaks the
`makiwm-dock-ipc` wire protocol, and moves windows through the Dock's own privileged SkyLight
connection — with no Accessibility round trip and no on-screen/menu-bar clamping.

## Build

```sh
crates/makiwm-dock/build.sh            # -> target/debug/libmakiwm_dock.dylib (arm64e, ad-hoc signed)
crates/makiwm-dock/build.sh release
crates/makiwm-dock/build.sh --selftest # also runs the wire-protocol self-test off the Dock
```

## Load / unload (needs a SIP-relaxed Mac; see `makiwm plugin status`)

```sh
sudo makiwm plugin load     # injects the dylib into the Dock via lldb + dlopen
makiwm plugin unload        # restarts the Dock to drop it (injection isn't persistent)
```

If the Dock ever misbehaves, `killall Dock` restores a clean one — nothing here persists across a
Dock restart.

## Protocol

The wire format lives in `crates/makiwm-dock-ipc`. `payload.c` mirrors its opcode and capability
constants; they must be kept in step.
