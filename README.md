# Aether

Capability-based Linux display server, compositor, and desktop environment implemented in Rust with zero external crate dependencies (`std` only; dynamic `dlopen` for `libvulkan.so.1` and `libfreetype.so.6`).

Architecture specification: [ARCHITECTURE.md](ARCHITECTURE.md).

## Design

- **Split Control / Data Plane**: `aether-brokerd` mints and revokes unforgeable object capabilities (OCaps) with epoch ordering; `aether-compositord` enforces grants locally on the hot path.
- **Explicit Synchronization**: per-commit `eventfd` acquire/release fences and kernel `dma_resv` readiness polling; stalled clients never block frame pacing.
- **GPU-Direct KMS Scanout**: Vulkan 1.2+ DMA-BUF composition (`VK_EXT_external_memory_dma_buf`, `VK_EXT_image_drm_format_modifier`) directly into double-buffered KMS scanout framebuffers, plus zero-copy fullscreen direct scanout and hardware cursor plane.
- **HDR10 & VRR**: atomic DRM modesetting for `BT2020_RGB`, `max bpc=10`, `HDR_OUTPUT_METADATA`, and `VRR_ENABLED`, with a precompiled SPIR-V compute shader for BT.2020 PQ / HLG / scRGB / SDR-in-HDR composition and live `Alt+Shift+H` switching.
- **Isolated Compatibility**: `aether-wayland-bridge` isolates each Wayland client into its own delegated sub-identity and hosts rootless `Xwayland` with a built-in EWMH XWM (`aether-xwm`).
- **Low-Latency Input**: dedicated `aether-evdev` reader thread with pointer coalescing, `EVIOCGKEY` `SYN_DROPPED` reconciliation, and symmetric hotkey release routing for up to 8000 Hz gaming mice and keyboards.

## Workspace Crates

| Crate | Role |
|---|---|
| `aether-wire` | `SOCK_SEQPACKET` + `SCM_RIGHTS` binary framing (`AETH` v1), OCap handles, `epoll`, `ShmMemfd`, `SyncFence`, `UeventMonitor` |
| `aether-broker` | Policy Broker, identity/sub-identity delegation, capability grants, epoch revocation |
| `aether-compositor` | Retained scene graph, explicit-sync commit latch, strata, focus, damage tracking, capture redaction |
| `aether-client` | Native client SDK (`BrokerClient`, `CompositorClient`) |
| `aether-kms` | Raw DRM/KMS ioctls, atomic commits, VRR, HDR10 metadata, hardware cursor, hotplug recovery |
| `aether-gpu` | Dynamic Vulkan DMA-BUF import, GPU-direct KMS compositor, HDR/alpha SPIR-V compute pipeline |
| `aether-input` | Real-time threaded `evdev` ingestion, pointer clamping, VT chords, natural scroll |
| `aether-shell` | 9-workspace master-stack / monocle / fullscreen tiler, status bar renderer, PNG encoder |
| `aether-wayland-bridge` | Wayland protocol bridge (`wl_compositor`, `xdg_shell`, `zwp_linux_dmabuf_v1`, `wp_viewporter`, `wp_color_manager_v1`, clipboard/primary selection) + `aether-xwm` |
| `aether-term` | VT100/ANSI grid, PTY wrapper, FreeType2 + geometric box/braille glyph renderer |
| `aether-profiles` | Optional protocol profiles (network delta, VM boundary, TEE protected bounce, XR lease) |

## Binaries

Run any binary with `--help` for its full option list.

| Binary | Purpose |
|---|---|
| `aether-session` | Orchestrates a complete desktop session (`compositord`, `brokerd`, `shelld`, `wayland-bridge`) |
| `aether-compositord` | Data-plane compositor daemon (headless or `--kms /dev/dri/card0`) |
| `aether-brokerd` | Control-plane capability policy broker daemon |
| `aether-shelld` | Trusted HiDPI status bar, tiling WM, global hotkeys, builtin runner, `SessionLock` screenlock, MPRIS2/volume control, native `org.freedesktop.Notifications` toast overlay, screenshots |
| `aether-wayland-bridge` | Isolated Wayland compatibility bridge and rootless Xwayland XWM |
| `aether-term` | Native HiDPI PTY terminal emulator (zero Wayland overhead) |
| `aether-demo-app` | Minimal interactive native Aether client |
| `aether-bench` | Subsystem micro-benchmarks |

## Build & Test

```sh
cargo test --workspace
cargo build --release --bins
```

All binaries are built into `target/release/`.

## Running a Desktop Session

Prerequisites:
- User in `video` and `input` groups (`sudo usermod -aG video,input $USER`).
- Run from a Linux virtual console (VT) with no other DRM master active on `/dev/dri/card0`.
- Optional: `Xwayland` for X11 apps and games; `xkbcli` (`libxkbcommon`) for non-US keyboard layouts.

Example 4K@120 Hz session with German layout, natural scroll, and startup terminal:

```sh
./target/release/aether-session \
  --kms /dev/dri/card0 \
  --evdev-auto \
  --natural-scroll \
  --super-only \
  --kb-layout de \
  --kb-variant nodeadkeys \
  --exec aether-term
```

Session environment variables exported to launched apps:
- `AETHER_BROKER_SOCKET`, `AETHER_COMPOSITOR_SOCKET`: native Aether OCap clients (`aether-term`, `aether-demo-app`, `medias`).
- `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY=wayland-aether`: native Wayland clients (`firefox`, `foot`, `kitty`, `alacritty`, `wezterm`, `mpv`).
- `DISPLAY=:<N>`: rootless Xwayland clients (`steam`, X11 apps/games).

## Keybindings

Modifier is `Alt` or `Super` by default (pass `--super-only` or `--mod-key super` to use `Super` exclusively and leave `Alt` free for apps/games):

| Shortcut | Action |
|---|---|
| `Mod + R` / `Mod + Space` | Open builtin application/command runner (`Enter` runs, `Esc` closes) |
| `Mod + Enter` | Launch `aether-term` (fallbacks: `$TERMINAL`, `foot`, `aether-demo-app`) |
| `Mod + 1..9` | Switch to workspace `1..9` |
| `Mod + Shift + 1..9` | Move focused window to workspace `1..9` |
| `Mod + Left / Right` | Previous / next workspace (`+Shift` moves focused window) |
| `Mod + Tab / J / K` | Cycle focus |
| `Mod + H / L` | Shrink / grow master pane |
| `Mod + M` | Swap focused window with master (or cycle next in monocle) |
| `Mod + F` | Toggle monocle layout |
| `Mod + Shift + F` | Toggle borderless fullscreen (enables VRR in `--vrr auto`) |
| `Mod + Shift + H` | Toggle live KMS HDR10 output (`HDR` badge in status bar) |
| `Mod + Shift + L` / `XF86ScreenSaver` | Lock session (`Stratum::SessionLock`, PAM `unix_chkpwd`, auto-DPMS sleep & `logind` suspend lock) |
| `Mod + Q` | Close focused window |
| `PrintScreen` / `Mod + P` | Save PNG screenshot to `~/Pictures` |
| `Volume Up / Down / Mute / MicMute` | PipeWire (`wpctl`) / PulseAudio (`pactl`) volume control with OSD |
| `Play/Pause / Next / Prev / Stop` | Native D-Bus MPRIS2 media player control with OSD |
| `Ctrl + Alt + F1..F12` | Switch Linux VT |
| `Ctrl + Alt + Backspace` | Terminate session |

## HDR10 & Media Playback

- Default mode is `--hdr auto` (desktop stays SDR at max refresh rate; no SDR blanking).
- Press `Alt+Shift+H` / `Super+Shift+H` (or start with `--hdr on`) to switch KMS to HDR10 (`BT2020_RGB`, 10-bit) and notify Wayland `wp_color_manager_v1` clients dynamically.
- `mpv` native Wayland HDR10:
  ```sh
  mpv --vo=gpu-next --gpu-context=waylandvk --target-colorspace-hint=yes <video>
  ```
- Native Wayland / Proton HDR games:
  ```sh
  PROTON_ENABLE_WAYLAND=1 PROTON_ENABLE_HDR=1
  ```
- Native Aether clients (such as `../medias`) connect directly via `AETHER_BROKER_SOCKET` / `AETHER_COMPOSITOR_SOCKET` and submit zero-copy GPU DMA-BUFs with `ColorMeta`.

## Terminal (`aether-term`)

- Configure via `--font <name|path|bitmap>` / `--font-size <px>` or `AETHER_TERM_FONT` / `AETHER_TERM_FONT_SIZE`.
- List available system monospace fonts: `aether-term --list-fonts`.
- Shortcuts: `Ctrl++` / `Ctrl+-` / `Ctrl+0` (zoom), `Ctrl+Shift+F` / `B` (cycle fonts), `Ctrl+Shift+C` / `V` & middle-click (clipboard), `Shift+PageUp/PageDown` & mouse wheel (scrollback).
