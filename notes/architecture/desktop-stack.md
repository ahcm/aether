# Runnable Aether Desktop Stack

## Session Topology (`aether-session`)
- `aether-compositord`: Data-plane compositor (`epoll` loop). Runs headless (`--width/--height`) or on live hardware KMS (`--kms /dev/dri/card0`) with `/dev/input/event*` ingestion (`--evdev-auto` or `--evdev <path>`) and software pointer cursor.
- `aether-brokerd`: Control-plane Policy Broker exposing standard `--broker-socket` and restricted `--trusted-socket` (auto-elevates `TrustedShell` identity for `aether-shelld`).
- `aether-shelld`: Trusted Shell status bar (`Stratum::Overlay`, client-side 5x7 bitmap font) + Master-Stack Tiling WM (`CapabilityScope::LayoutControl` with `ListSurfaces` + `SetLayout(dry_run)`).
- `aether-wayland-bridge`: Zero-dependency native Wayland wire server (`AF_UNIX` `SOCK_STREAM` + `SCM_RIGHTS`) speaking `wl_display`, `wl_registry`, `wl_compositor`, `wl_shm`, `wl_surface`, `xdg_wm_base`/`xdg_surface`/`xdg_toplevel`, and `wl_seat`. Isolates every legacy Wayland client under an attenuated `Normal`-only Aether sub-identity.

## Live KMS Scanout (`crates/aether-kms/src/scanout.rs`)
- `KmsScanoutSink::open("/dev/dri/card0")` enables `DRM_CLIENT_CAP_UNIVERSAL_PLANES`, selects the preferred mode on the first connected connector, allocates double-buffered linear `XRGB8888` scanout buffers (`CREATE_DUMB` + `ADDFB2`), flips via `SETCRTC`/`PAGE_FLIP`, and restores the original CRTC mode on `Drop`.

## Hardware Input & Clipboard Security
- `aether-input` parses Linux 24-byte `struct input_event` streams (`EV_REL`, `EV_ABS`, `EV_KEY`, `EV_SYN`), tracks modifier state, translates US QWERTY keycodes, and detects `Ctrl+Alt+F1..F12` VT-switch chords.
- Brokered clipboard (`ClipboardRead`, `ClipboardWrite`) is capability-gated and blocked while `SecurePrompt` or `SessionLock` is active.

## Launch Commands
- Headless session: `aether-session --runtime-dir /tmp/aether-session --width 1280 --height 720`
- Hardware VT session: `aether-session --runtime-dir /run/user/$UID/aether --kms /dev/dri/card0 --evdev-auto`
