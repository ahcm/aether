#![forbid(unsafe_code)]

//! `aether-session`: Desktop session orchestrator launching `aether-compositord`,
//! `aether-brokerd`, `aether-shelld`, and `aether-wayland-bridge`.
//!
//! Usage:
//!   aether-session [--runtime-dir <dir>] [--kms /dev/dri/card0] [--evdev-auto] [--kb-layout de] [--kb-variant nodeadkeys] [--width W] [--height H]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use aether_wire::{install_termination_handler, send_sigterm};

fn wait_for_socket(path: &Path, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out waiting for {}", path.display()),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn sibling_bin(name: &str) -> PathBuf {
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(name));
    exe.parent()
        .map(|d| d.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn has_xwayland_bin() -> bool {
    if Path::new("/usr/bin/Xwayland").exists() {
        return true;
    }
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|dir| dir.join("Xwayland").is_file())
    })
}

fn x11_lock_is_stale(lock_path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(pid) = contents.trim().parse::<u32>() else {
        return true;
    };
    pid == 0 || !Path::new(&format!("/proc/{pid}")).exists()
}

fn resolve_dbus_session_address(xdg_runtime_dir: &Path) -> Option<String> {
    if let Ok(addr) = env::var("DBUS_SESSION_BUS_ADDRESS") {
        if !addr.is_empty() {
            return Some(addr);
        }
    }
    let bus_in_xdg = xdg_runtime_dir.join("bus");
    if bus_in_xdg.exists() {
        return Some(format!("unix:path={}", bus_in_xdg.display()));
    }
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(uid) = rest.split_whitespace().next() {
                    let p = PathBuf::from(format!("/run/user/{uid}/bus"));
                    if p.exists() {
                        return Some(format!("unix:path={}", p.display()));
                    }
                }
            }
        }
    }
    None
}

fn find_free_x11_display() -> Option<String> {
    for n in 1..=128u32 {
        let sock = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
        let lock = PathBuf::from(format!("/tmp/.X{n}-lock"));
        if lock.exists() && x11_lock_is_stale(&lock) {
            let _ = fs::remove_file(&lock);
            let _ = fs::remove_file(&sock);
        } else if !lock.exists() && sock.exists() {
            // Socket with no lockfile is orphaned unless another process is actively listening.
            if std::os::unix::net::UnixStream::connect(&sock).is_err() {
                let _ = fs::remove_file(&sock);
            }
        }
        if !sock.exists() && !lock.exists() {
            return Some(format!(":{n}"));
        }
    }
    None
}

fn print_help() {
    print!(
        "\
aether-session - Launch Aether desktop session (compositor, broker, shell, Wayland/X11 bridge)

USAGE:
    aether-session [OPTIONS]

OPTIONS:
    --runtime-dir <DIR>       Socket directory (default: $XDG_RUNTIME_DIR/aether or /tmp/aether-session)
    --kms <DEVICE>            DRM/KMS card node (e.g. /dev/dri/card0); omit for headless mode
    --width <PX>              Headless output width in pixels (default: 1280)
    --height <PX>             Headless output height in pixels (default: 720)
    --refresh <HZ>            Preferred KMS refresh rate in Hz (default: highest available)
    --vrr <auto|on|off>       Adaptive sync / VRR mode (default: auto; fullscreen only)
    --hdr <auto|on|off>       HDR10 BT.2020 PQ output mode (default: auto; Shift+H toggles live)
    --hdr-max-nits <NITS>     HDR10 mastering peak luminance in nits (default: 1000)
    --sdr-white-nits <NITS>   SDR reference white luminance in HDR mode (default: 203)
    --lock-dpms-secs <SECS>   DPMS display blank timeout while locked (default: 30, 0=off)
    --evdev-auto              Auto-open and grab all readable /dev/input/event* devices
    --evdev <DEVICE>          Attach an explicit /dev/input/event* device (repeatable)
    --natural-scroll          Reverse mouse wheel direction (or set AETHER_NATURAL_SCROLL=1)
    --kb-layout <LAYOUT>      XKB layout (default: $XKB_DEFAULT_LAYOUT or us)
    --kb-variant <VARIANT>    XKB variant (default: $XKB_DEFAULT_VARIANT)
    --kb-options <OPTIONS>    XKB options (default: $XKB_DEFAULT_OPTIONS)
    --mod-key <both|super|alt> WM hotkey modifier (default: $AETHER_MOD_KEY or both)
    --super-only              Use Super exclusively for WM hotkeys (frees Alt for apps)
    --wl-scale <1|2>          Override Wayland HiDPI integer scale (default: auto)
    --term-font <SPEC>        Default aether-term font name, path, or 'bitmap' (AETHER_TERM_FONT)
    --term-font-size <PX>     Default aether-term font size in pixels (AETHER_TERM_FONT_SIZE)
    --exec <CMD>              Launch startup command inside the session (repeatable)
    --gpu                     Enable Vulkan software-fallback acceleration path
    --no-direct-scanout       Disable zero-copy fullscreen KMS direct scanout
    --no-gpu-scanout          Disable Vulkan GPU-direct KMS scanout path
    --no-xwayland             Do not spawn rootless Xwayland
    -h, --help                Print this help text and exit

HOTKEYS (Alt or Super; configurable via --mod-key / --super-only):
    R / Space                 Open builtin application/command runner
    Enter                     Launch aether-term
    1..9 / Left / Right       Switch workspace (+Shift moves focused window)
    Tab / J / K               Cycle window focus
    H / L                     Shrink / grow master pane
    M                         Swap focused window with master (or next in monocle)
    F                         Toggle monocle layout
    Shift+F                   Toggle borderless fullscreen
    Shift+H                   Toggle live KMS HDR10 output
    Shift+L                   Lock session (PAM unix_chkpwd, OLED DPMS sleep)
    Q                         Close focused window
    PrintScreen / P           Save PNG screenshot to ~/Pictures
    Ctrl+Alt+F1..F12          Switch Linux VT
    Ctrl+Alt+Backspace        Terminate session
"
    );
}

fn main() -> std::io::Result<()> {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            print_help();
            return Ok(());
        }
    }
    let mut runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("aether"))
        .unwrap_or_else(|| PathBuf::from("/tmp/aether-session"));
    let mut kms_dev: Option<String> = None;
    let mut evdev_auto = false;
    let mut natural_scroll = env::var("AETHER_NATURAL_SCROLL")
        .ok()
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    let mut use_gpu = false;
    let mut no_direct_scanout = false;
    let mut no_gpu_scanout = false;
    let mut no_xwayland = false;
    let mut evdev_devs: Vec<String> = Vec::new();
    let mut exec_cmds: Vec<String> = Vec::new();
    let mut width = "1280".to_owned();
    let mut height = "720".to_owned();
    let mut kb_layout = env::var("XKB_DEFAULT_LAYOUT").unwrap_or_else(|_| "us".to_owned());
    let mut kb_variant = env::var("XKB_DEFAULT_VARIANT").unwrap_or_default();
    let mut kb_options = env::var("XKB_DEFAULT_OPTIONS").unwrap_or_default();
    let mut mod_key = env::var("AETHER_MOD_KEY").unwrap_or_else(|_| "both".to_owned());
    let mut wl_scale: Option<String> = None;
    let mut refresh_hz: Option<String> = None;
    let mut vrr_mode: Option<String> = None;
    let mut hdr_mode: Option<String> = None;
    let mut hdr_max_nits: Option<String> = None;
    let mut sdr_white_nits: Option<String> = None;
    let mut lock_dpms_secs: Option<String> = env::var("AETHER_LOCK_DPMS_SECS")
        .ok()
        .filter(|v| !v.is_empty());
    let mut term_font: Option<String> = env::var("AETHER_TERM_FONT").ok().filter(|v| !v.is_empty());
    let mut term_font_size: Option<String> = env::var("AETHER_TERM_FONT_SIZE").ok().filter(|v| !v.is_empty());

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runtime-dir" => {
                if let Some(v) = args.next() {
                    runtime_dir = PathBuf::from(v);
                }
            }
            "--kms" => kms_dev = args.next(),
            "--evdev-auto" => evdev_auto = true,
            "--natural-scroll" => natural_scroll = true,
            "--gpu" => use_gpu = true,
            "--no-direct-scanout" => no_direct_scanout = true,
            "--no-gpu-scanout" => no_gpu_scanout = true,
            "--no-xwayland" => no_xwayland = true,
            "--evdev" => {
                if let Some(v) = args.next() {
                    evdev_devs.push(v);
                }
            }
            "--exec" => {
                if let Some(v) = args.next() {
                    exec_cmds.push(v);
                }
            }
            "--width" => {
                if let Some(v) = args.next() {
                    width = v;
                }
            }
            "--height" => {
                if let Some(v) = args.next() {
                    height = v;
                }
            }
            "--kb-layout" => {
                if let Some(v) = args.next() {
                    kb_layout = v;
                }
            }
            "--kb-variant" => {
                if let Some(v) = args.next() {
                    kb_variant = v;
                }
            }
            "--kb-options" => {
                if let Some(v) = args.next() {
                    kb_options = v;
                }
            }
            "--mod-key" => {
                if let Some(v) = args.next() {
                    mod_key = v;
                }
            }
            "--super-only" => {
                mod_key = "super".to_owned();
            }
            "--wl-scale" => {
                wl_scale = args.next();
            }
            "--refresh" => {
                refresh_hz = args.next();
            }
            "--vrr" => {
                vrr_mode = args.next();
            }
            "--hdr" => {
                hdr_mode = args.next();
            }
            "--hdr-max-nits" => {
                hdr_max_nits = args.next();
            }
            "--sdr-white-nits" => {
                sdr_white_nits = args.next();
            }
            "--lock-dpms-secs" => {
                lock_dpms_secs = args.next();
            }
            "--term-font" => {
                term_font = args.next();
            }
            "--term-font-size" => {
                term_font_size = args.next();
            }
            _ => {}
        }
    }

    fs::create_dir_all(&runtime_dir)?;
    let comp_sock = runtime_dir.join("compositor.sock");
    let ctrl_sock = runtime_dir.join("control.sock");
    let broker_sock = runtime_dir.join("broker.sock");
    let trusted_sock = runtime_dir.join("trusted.sock");
    let wayland_sock = runtime_dir.join("wayland-0");
    // Remove stale sockets before spawning daemons so wait_for_socket observes fresh binds.
    for stale in [&comp_sock, &ctrl_sock, &broker_sock, &trusted_sock, &wayland_sock] {
        let _ = fs::remove_file(stale);
    }

    let terminate = install_termination_handler();
    let mut children: Vec<Child> = Vec::new();

    // 1. Compositor daemon (Data Plane).
    let mut comp_cmd = Command::new(sibling_bin("aether-compositord"));
    comp_cmd
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            &width,
            "--height",
            &height,
        ]);
    if let Some(ref dev) = kms_dev {
        comp_cmd.args(["--kms", dev]);
    }
    if evdev_auto {
        comp_cmd.arg("--evdev-auto");
    }
    if natural_scroll {
        comp_cmd.arg("--natural-scroll");
    }
    if use_gpu {
        comp_cmd.arg("--gpu");
    }
    if no_direct_scanout {
        comp_cmd.arg("--no-direct-scanout");
    }
    if no_gpu_scanout {
        comp_cmd.arg("--no-gpu-scanout");
    }
    if let Some(ref hz) = refresh_hz {
        comp_cmd.args(["--refresh", hz]);
    }
    if let Some(ref vrr) = vrr_mode {
        comp_cmd.args(["--vrr", vrr]);
    }
    if let Some(ref hdr) = hdr_mode {
        comp_cmd.args(["--hdr", hdr]);
    }
    if let Some(ref nits) = hdr_max_nits {
        comp_cmd.args(["--hdr-max-nits", nits]);
    }
    if let Some(ref white) = sdr_white_nits {
        comp_cmd.args(["--sdr-white-nits", white]);
    }
    if let Some(ref secs) = lock_dpms_secs {
        comp_cmd.args(["--lock-dpms-secs", secs]);
    }
    for dev in &evdev_devs {
        comp_cmd.args(["--evdev", dev]);
    }
    children.push(comp_cmd.spawn()?);
    wait_for_socket(&ctrl_sock, Duration::from_secs(3))?;
    wait_for_socket(&comp_sock, Duration::from_secs(3))?;

    // 2. Policy Broker daemon (Control Plane).
    children.push(
        Command::new(sibling_bin("aether-brokerd"))
            .args([
                "--broker-socket",
                broker_sock.to_str().unwrap(),
                "--control-socket",
                ctrl_sock.to_str().unwrap(),
                "--trusted-socket",
                trusted_sock.to_str().unwrap(),
            ])
            .spawn()?,
    );
    wait_for_socket(&broker_sock, Duration::from_secs(3))?;
    wait_for_socket(&trusted_sock, Duration::from_secs(3))?;

    // Preserve the host XDG_RUNTIME_DIR (for PipeWire/PulseAudio/D-Bus) by exposing a
    // symlink `$XDG_RUNTIME_DIR/wayland-aether -> <runtime_dir>/wayland-0` when possible.
    let (app_xdg_runtime_dir, app_wayland_display, wayland_symlink) =
        match env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(host_xdg) => {
                let host_dir = PathBuf::from(&host_xdg);
                if host_dir == runtime_dir {
                    (host_dir, "wayland-0".to_owned(), None)
                } else {
                    let link = host_dir.join("wayland-aether");
                    let _ = fs::remove_file(&link);
                    if std::os::unix::fs::symlink(&wayland_sock, &link).is_ok() {
                        (host_dir, "wayland-aether".to_owned(), Some(link))
                    } else {
                        (runtime_dir.clone(), "wayland-0".to_owned(), None)
                    }
                }
            }
            None => (runtime_dir.clone(), "wayland-0".to_owned(), None),
        };

    let x11_display = if !no_xwayland && has_xwayland_bin() {
        find_free_x11_display()
    } else {
        None
    };
    let dbus_addr = resolve_dbus_session_address(&app_xdg_runtime_dir);

    // 3. Trusted Shell + Master-Stack Tiling WM + Hotkey Launcher (Alt+Enter / Super+Enter).
    let mut shell_cmd = Command::new(sibling_bin("aether-shelld"));
    shell_cmd
        .args([
            "--broker-socket",
            trusted_sock.to_str().unwrap(),
            "--client-broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--runtime-dir",
            app_xdg_runtime_dir.to_str().unwrap(),
            "--mod-key",
            &mod_key,
        ])
        .env("XDG_RUNTIME_DIR", &app_xdg_runtime_dir)
        .env("WAYLAND_DISPLAY", &app_wayland_display)
        .env("XKB_DEFAULT_LAYOUT", &kb_layout)
        .env("XKB_DEFAULT_VARIANT", &kb_variant)
        .env("XKB_DEFAULT_OPTIONS", &kb_options);
    if let Some(ref disp) = x11_display {
        shell_cmd.env("DISPLAY", disp);
    }
    if let Some(ref addr) = dbus_addr {
        shell_cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
    }
    if let Some(ref f) = term_font {
        shell_cmd.env("AETHER_TERM_FONT", f);
    }
    if let Some(ref sz) = term_font_size {
        shell_cmd.env("AETHER_TERM_FONT_SIZE", sz);
    }
    children.push(shell_cmd.spawn()?);

    // 4. Isolated Rootless Wayland Compatibility Bridge (+ built-in rootless Xwayland XWM).
    let mut bridge_cmd = Command::new(sibling_bin("aether-wayland-bridge"));
    bridge_cmd.args([
        "--wayland-socket",
        wayland_sock.to_str().unwrap(),
        "--broker-socket",
        broker_sock.to_str().unwrap(),
        "--compositor-socket",
        comp_sock.to_str().unwrap(),
        "--kb-layout",
        &kb_layout,
        "--kb-variant",
        &kb_variant,
        "--kb-options",
        &kb_options,
    ]);
    if let Some(ref sc) = wl_scale {
        bridge_cmd.args(["--wl-scale", sc]);
    }
    if let Some(ref disp) = x11_display {
        bridge_cmd.args(["--x11-display", disp]);
    }
    if hdr_mode.as_deref().is_some_and(|m| matches!(m, "on" | "1" | "true")) {
        bridge_cmd.arg("--hdr-preferred");
        if let Some(ref nits) = hdr_max_nits {
            bridge_cmd.args(["--hdr-max-nits", nits]);
        }
    }
    children.push(bridge_cmd.spawn()?);
    wait_for_socket(&wayland_sock, Duration::from_secs(3))?;

    println!("aether-session ready:");
    println!("  AETHER_BROKER_SOCKET={}", broker_sock.display());
    println!("  AETHER_COMPOSITOR_SOCKET={}", comp_sock.display());
    println!("  XDG_RUNTIME_DIR={}", app_xdg_runtime_dir.display());
    println!("  WAYLAND_DISPLAY={app_wayland_display}");
    if let Some(ref disp) = x11_display {
        println!("  DISPLAY={disp} (rootless Xwayland)");
    }
    if let Some(ref addr) = dbus_addr {
        println!("  DBUS_SESSION_BUS_ADDRESS={addr}");
    }
    println!(
        "  Keyboard: layout={} variant={}",
        kb_layout,
        if kb_variant.is_empty() { "default" } else { &kb_variant }
    );
    if natural_scroll {
        println!("  Scroll: natural (reversed)");
    }
    if term_font.is_some() || term_font_size.is_some() {
        println!(
            "  Terminal font: {} size={}",
            term_font.as_deref().unwrap_or("monospace"),
            term_font_size.as_deref().unwrap_or("auto")
        );
    }
    let mod_desc = match mod_key.to_ascii_lowercase().as_str() {
        "super" | "meta" | "logo" | "win" => "Super",
        "alt" => "Alt",
        _ => "Alt/Super",
    };
    println!("  Hotkeys ({mod_desc}): R/Space (runner) | Enter (aether-term) | 1..9/Left/Right (workspaces, +Shift move) | Tab/J/K (focus) | H/L (resize) | Shift+H (HDR) | Shift+L (lock) | M (swap/next) | F (monocle) | Shift+F (fullscreen) | Q (close) | PrtSc/{mod_desc}+P (screenshot)");
    println!("  Session: Ctrl+Alt+Backspace to exit | Ctrl+Alt+F1..F12 to switch VT");

    // Launch any user-specified startup applications (--exec <cmd>).
    for cmd in &exec_cmds {
        let mut parts = cmd.split_whitespace();
        if let Some(prog) = parts.next() {
            let bin = if matches!(prog, "aether-term" | "aether-demo-app") {
                sibling_bin(prog).to_string_lossy().into_owned()
            } else {
                prog.to_owned()
            };
            let rest: Vec<&str> = parts.collect();
            let mut exec_cmd = Command::new(&bin);
            exec_cmd
                .args(&rest)
                .env("XDG_RUNTIME_DIR", &app_xdg_runtime_dir)
                .env("WAYLAND_DISPLAY", &app_wayland_display)
                .env("AETHER_BROKER_SOCKET", &broker_sock)
                .env("AETHER_COMPOSITOR_SOCKET", &comp_sock)
                .env("XKB_DEFAULT_LAYOUT", &kb_layout)
                .env("XKB_DEFAULT_VARIANT", &kb_variant)
                .env("XKB_DEFAULT_OPTIONS", &kb_options);
            if let Some(ref disp) = x11_display {
                exec_cmd.env("DISPLAY", disp);
            }
            if let Some(ref addr) = dbus_addr {
                exec_cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
            }
            if let Some(ref f) = term_font {
                exec_cmd.env("AETHER_TERM_FONT", f);
            }
            if let Some(ref sz) = term_font_size {
                exec_cmd.env("AETHER_TERM_FONT_SIZE", sz);
            }
            match exec_cmd.spawn()
            {
                Ok(child) => children.push(child),
                Err(e) => eprintln!("aether-session: failed to launch '{cmd}': {e}"),
            }
        }
    }

    let core_daemons = [
        (0usize, "aether-compositord"),
        (1usize, "aether-brokerd"),
        (3usize, "aether-wayland-bridge"),
    ];
    while !terminate.load(Ordering::Acquire) {
        let mut core_exited = false;
        for (idx, name) in core_daemons {
            if let Ok(Some(status)) = children[idx].try_wait() {
                if !status.success() {
                    eprintln!("aether-session: {name} exited with {status}");
                }
                core_exited = true;
                break;
            }
        }
        if core_exited {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Graceful shutdown in reverse startup order.
    for child in children.iter().rev() {
        let _ = send_sigterm(child.id());
    }
    for mut child in children.into_iter().rev() {
        let _ = child.wait();
    }
    if let Some(link) = wayland_symlink {
        let _ = fs::remove_file(link);
    }
    Ok(())
}
