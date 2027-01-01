#![forbid(unsafe_code)]

//! `aether-compositord`: epoll-driven Compositor daemon (Data Plane) supporting
//! both Deterministic Headless mode and live DRM/KMS scanout (`--kms /dev/dri/card0`).
//!
//! Usage:
//!   aether-compositord --compositor-socket <path> --control-socket <path> [--kms /dev/dri/card0] [--width W] [--height H] [--tick-ms M]

use std::env;
use std::fs;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use aether_compositor::{CompositorConfig, HeadlessCompositor};
use aether_gpu::GpuKmsCompositor;
use aether_input::{EvdevHub, InputAction, ThreadedEvdevHub};
use aether_kms::{DisplayColorCaps, DisplaySink, KmsScanoutSink};
use aether_wire::{ColorSpace, Epoll, UeventMonitor, install_termination_handler};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VrrMode {
    Auto,
    On,
    Off,
}

impl VrrMode {
    fn parse(s: &str) -> Self {
        match s {
            "on" | "1" | "true" => Self::On,
            "off" | "0" | "false" => Self::Off,
            _ => Self::Auto,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HdrMode {
    Auto,
    On,
    Off,
}

impl HdrMode {
    fn parse(s: &str) -> Self {
        match s {
            "on" | "1" | "true" => Self::On,
            "off" | "0" | "false" => Self::Off,
            _ => Self::Auto,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

struct DaemonArgs {
    comp_sock: PathBuf,
    control_sock: PathBuf,
    kms_device: Option<PathBuf>,
    evdev_paths: Vec<PathBuf>,
    evdev_auto: bool,
    natural_scroll: bool,
    use_gpu: bool,
    no_direct_scanout: bool,
    no_gpu_scanout: bool,
    refresh_hz: Option<u32>,
    vrr_mode: VrrMode,
    hdr_mode: HdrMode,
    hdr_max_nits: u32,
    sdr_white_nits: u32,
    lock_dpms_secs: u64,
    width: u32,
    height: u32,
    tick_ms: u64,
}

fn print_help() {
    print!(
        "\
aether-compositord - Aether Data Plane compositor daemon (headless or DRM/KMS)

USAGE:
    aether-compositord [OPTIONS]

OPTIONS:
    --compositor-socket <PATH>  Client SOCK_SEQPACKET path (default: /tmp/aether-compositor.sock)
    --control-socket <PATH>     Broker control socket path (default: /tmp/aether-control.sock)
    --kms <DEVICE>              DRM/KMS card node (e.g. /dev/dri/card0); omit for headless mode
    --width <PX>                Headless output width in pixels (default: 320)
    --height <PX>               Headless output height in pixels (default: 240)
    --tick-ms <MS>              Headless frame tick interval in ms (default: 16)
    --refresh <HZ>              Preferred KMS refresh rate in Hz (default: highest available)
    --vrr <auto|on|off>         Adaptive sync / VRR mode (default: auto)
    --hdr <auto|on|off>         HDR10 BT.2020 PQ output mode (default: auto)
    --hdr-max-nits <NITS>       HDR10 mastering peak luminance in nits (default: 1000)
    --sdr-white-nits <NITS>     SDR reference white luminance in HDR mode (default: 203)
    --lock-dpms-secs <SECS>     Blank display via DPMS after N idle seconds while locked (default: 30, 0=off)
    --evdev-auto                Open and grab all readable /dev/input/event* devices
    --evdev <DEVICE>            Attach an explicit /dev/input/event* device (repeatable)
    --natural-scroll            Reverse mouse wheel direction (or set AETHER_NATURAL_SCROLL=1)
    --gpu                       Enable Vulkan hybrid renderer fallback
    --no-direct-scanout         Disable zero-copy fullscreen KMS direct scanout
    --no-gpu-scanout            Disable Vulkan GPU-direct KMS scanout
    -h, --help                  Print this help text and exit
"
    );
}

fn parse_args() -> DaemonArgs {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            print_help();
            std::process::exit(0);
        }
    }
    let mut cfg = DaemonArgs {
        comp_sock: PathBuf::from("/tmp/aether-compositor.sock"),
        control_sock: PathBuf::from("/tmp/aether-control.sock"),
        kms_device: None,
        evdev_paths: Vec::new(),
        evdev_auto: false,
        natural_scroll: env::var("AETHER_NATURAL_SCROLL")
            .ok()
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
        use_gpu: false,
        no_direct_scanout: false,
        no_gpu_scanout: false,
        refresh_hz: None,
        vrr_mode: VrrMode::Auto,
        hdr_mode: HdrMode::Auto,
        hdr_max_nits: 1000,
        sdr_white_nits: 203,
        lock_dpms_secs: env::var("AETHER_LOCK_DPMS_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30),
        width: 320,
        height: 240,
        tick_ms: 16,
    };

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--compositor-socket" => {
                if let Some(v) = args.next() {
                    cfg.comp_sock = PathBuf::from(v);
                }
            }
            "--control-socket" => {
                if let Some(v) = args.next() {
                    cfg.control_sock = PathBuf::from(v);
                }
            }
            "--kms" => {
                if let Some(v) = args.next() {
                    cfg.kms_device = Some(PathBuf::from(v));
                }
            }
            "--evdev" => {
                if let Some(v) = args.next() {
                    cfg.evdev_paths.push(PathBuf::from(v));
                }
            }
            "--evdev-auto" => cfg.evdev_auto = true,
            "--natural-scroll" => cfg.natural_scroll = true,
            "--gpu" => cfg.use_gpu = true,
            "--no-direct-scanout" => cfg.no_direct_scanout = true,
            "--no-gpu-scanout" => cfg.no_gpu_scanout = true,
            "--refresh" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.refresh_hz = Some(v);
                }
            }
            "--vrr" => {
                if let Some(v) = args.next() {
                    cfg.vrr_mode = VrrMode::parse(&v);
                }
            }
            "--hdr" => {
                if let Some(v) = args.next() {
                    cfg.hdr_mode = HdrMode::parse(&v);
                }
            }
            "--hdr-max-nits" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.hdr_max_nits = v;
                }
            }
            "--sdr-white-nits" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.sdr_white_nits = v;
                }
            }
            "--lock-dpms-secs" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.lock_dpms_secs = v;
                }
            }
            "--width" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.width = v;
                }
            }
            "--height" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.height = v;
                }
            }
            "--tick-ms" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.tick_ms = v;
                }
            }
            _ => {}
        }
    }
    cfg
}

fn main() -> std::io::Result<()> {
    let mut args = parse_args();
    let terminate = install_termination_handler();

    let mut refresh_mhz = args
        .refresh_hz
        .map(|hz| hz.max(1).saturating_mul(1_000))
        .unwrap_or(60_000);
    let mut output_mm: Option<(u32, u32)> = None;
    let mut kms_sink: Option<KmsScanoutSink> = match args.kms_device {
        Some(ref path) => {
            let mut sink = KmsScanoutSink::open_with_refresh(path, args.refresh_hz)?;
            args.width = sink.width();
            args.height = sink.height();
            refresh_mhz = sink.refresh_mhz();
            let (mm_w, mm_h) = sink.physical_size_mm();
            output_mm = Some((mm_w, mm_h));
            let init_vrr = matches!(args.vrr_mode, VrrMode::On);
            let _ = sink.set_vrr_enabled(init_vrr);
            let init_hdr = matches!(args.hdr_mode, HdrMode::On);
            let _ = sink.set_hdr_enabled(init_hdr, args.hdr_max_nits);
            let avail: Vec<String> = sink
                .available_refresh_rates()
                .iter()
                .map(|hz| format!("{hz}Hz"))
                .collect();
            eprintln!(
                "aether-compositord: kms mode {}x{}@{}Hz ({}x{}mm, available: {}) vrr={} (capable={} active={}) hdr={} (capable={} active={}) hw_cursor={}",
                args.width,
                args.height,
                sink.refresh_hz(),
                mm_w,
                mm_h,
                avail.join(", "),
                args.vrr_mode.as_str(),
                sink.vrr_capable(),
                sink.vrr_enabled(),
                args.hdr_mode.as_str(),
                sink.hdr_capable(),
                sink.hdr_enabled(),
                sink.has_hardware_cursor()
            );
            Some(sink)
        }
        None => None,
    };

    let mut evdev = EvdevHub::new(args.width, args.height);
    evdev.set_natural_scroll(args.natural_scroll);
    if args.evdev_auto {
        let (opened, denied) = evdev.add_all_readable();
        let grabbed = if kms_sink.is_some() {
            evdev.set_grab(true)
        } else {
            0
        };
        eprintln!(
            "aether-compositord: evdev opened={opened} grabbed={grabbed} permission_denied={denied}"
        );
        if opened == 0 && denied > 0 {
            eprintln!(
                "aether-compositord: WARNING no input devices readable; add user to 'input' group (sudo usermod -aG input $USER) or run with sudo"
            );
        }
    }
    for path in &args.evdev_paths {
        match evdev.add_device(path) {
            Ok(()) => eprintln!("aether-compositord: opened input {}", path.display()),
            Err(e) => eprintln!("aether-compositord: failed input {}: {e}", path.display()),
        }
    }
    if kms_sink.is_some() && !args.evdev_paths.is_empty() {
        let _ = evdev.set_grab(true);
    }
    let evdev = ThreadedEvdevHub::start(evdev)?;

    let mut gpu_scanout: Option<GpuKmsCompositor> = None;
    if !args.no_gpu_scanout {
        if let Some(ref mut sink) = kms_sink {
            let mut last_err: Option<std::io::Error> = None;
            let try_10bit = sink.hdr_capable() || !matches!(args.hdr_mode, HdrMode::Off);
            let attempts: &[(bool, bool)] = if try_10bit {
                &[(true, false), (true, true), (false, false), (false, true)]
            } else {
                &[(false, false), (false, true)]
            };
            for &(prefer_10bit, force_linear) in attempts {
                match GpuKmsCompositor::try_new_with_format(
                    args.width,
                    args.height,
                    prefer_10bit,
                    force_linear,
                ) {
                    Ok(gpu) => {
                        let [t0, t1] = gpu.targets();
                        let bufs = [
                            (
                                t0.dmabuf_fd.as_fd(),
                                t0.width,
                                t0.height,
                                t0.fourcc,
                                t0.stride,
                                t0.offset,
                                t0.modifier,
                            ),
                            (
                                t1.dmabuf_fd.as_fd(),
                                t1.width,
                                t1.height,
                                t1.fourcc,
                                t1.stride,
                                t1.offset,
                                t1.modifier,
                            ),
                        ];
                        match sink.register_gpu_scanout_buffers(bufs) {
                            Ok(()) => {
                                eprintln!(
                                    "aether-compositord: gpu-direct-kms active {}x{} fmt=0x{:x} mod=0x{:x} stride={} hdr_compute={} ({})",
                                    t0.width,
                                    t0.height,
                                    t0.fourcc,
                                    t0.modifier,
                                    t0.stride,
                                    gpu.has_hdr_compute(),
                                    gpu.device_name()
                                );
                                gpu_scanout = Some(gpu);
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                            }
                        }
                    }
                    Err(e) => {
                        last_err = Some(e);
                    }
                }
            }
            if gpu_scanout.is_none() {
                if let Some(e) = last_err {
                    eprintln!(
                        "aether-compositord: gpu-direct-kms unavailable ({e}), using dumb-buffer scanout"
                    );
                }
            }
        }
    }

    let mut cfg = CompositorConfig::headless(args.width, args.height);
    cfg.cursor_visible = kms_sink.is_some() || evdev.has_devices();
    cfg.hardware_cursor = kms_sink.as_ref().is_some_and(|s| s.has_hardware_cursor());
    cfg.use_gpu_renderer = args.use_gpu;
    cfg.kms_direct_scanout = kms_sink.is_some() && !args.no_direct_scanout;
    cfg.gpu_direct_kms = gpu_scanout.is_some();
    cfg.fast_fullscreen_present = kms_sink.is_some();
    cfg.refresh_mhz = refresh_mhz;
    if let Some((mm_w, mm_h)) = output_mm {
        cfg.mm_width = mm_w;
        cfg.mm_height = mm_h;
    }
    cfg.frame_interval_ns = 1_000_000_000_000u64 / u64::from(refresh_mhz.max(1_000));
    let mut direct_scanout_active = false;
    let mut gpu_slot: usize = 0;
    let mut compositor =
        HeadlessCompositor::bind_daemons(cfg, &args.comp_sock, &args.control_sock)?;
    let mut epoll = Epoll::create()?;
    let uevent = if kms_sink.is_some() {
        UeventMonitor::open().ok()
    } else {
        None
    };
    let frame_period = if kms_sink.is_some() || args.refresh_hz.is_some() {
        Duration::from_micros((1_000_000_000u64 / u64::from(refresh_mhz.max(1_000))).max(1_000))
    } else {
        Duration::from_millis(args.tick_ms.max(1))
    };
    let mut next_frame = Instant::now() + frame_period;
    let mut session_vt = aether_wire::active_vt();
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VtState {
        Active,
        Leaving { started: Instant },
        Away,
    }
    let mut vt_state = VtState::Active;
    let mut last_watched_fds: Vec<i32> = Vec::new();
    let mut last_hotplug_check = Instant::now();
    let mut was_session_locked = false;
    let mut last_lock_activity = Instant::now();

    while !terminate.load(Ordering::Acquire) {
        {
            let mut watched = compositor.watched_fds();
            watched.push(evdev.wake_fd());
            if let Some(ref sink) = kms_sink {
                watched.push(sink.drm_fd());
            }
            if let Some(ref u) = uevent {
                watched.push(u.as_fd());
            }
            let raw_changed = watched.len() != last_watched_fds.len()
                || watched
                    .iter()
                    .zip(last_watched_fds.iter())
                    .any(|(fd, &prev)| fd.as_raw_fd() != prev);
            if raw_changed {
                epoll.sync_fds(&watched)?;
                last_watched_fds.clear();
                last_watched_fds.extend(watched.iter().map(|fd| fd.as_raw_fd()));
            }
        }
        let needs_frame = compositor.frame_seq() == 0
            || compositor.is_dirty()
            || compositor.has_pending_commits()
            || compositor.has_expiring_grants();
        let flip_pending = kms_sink.as_ref().is_some_and(|s| s.is_flip_pending());
        // Poll shorter timeout when clients have active zero-syscall shm rings.
        let wait_ms = if vt_state != VtState::Active {
            50
        } else if compositor.has_registered_shm_rings() {
            1
        } else if !needs_frame {
            50
        } else if flip_pending {
            // Wake immediately on DRM_EVENT_FLIP_COMPLETE via drm_fd; bound for safety timeout.
            16
        } else {
            next_frame
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 50) as i32
        };
        let _ = epoll.wait(wait_ms)?;

        if vt_state != VtState::Active {
            if let Some(ref mut sink) = kms_sink {
                let _ = sink.poll_flip_events();
            }
            evdev.set_paused(true);
            let _ = evdev.drain_actions();
            let _ = compositor.poll_once()?;
            let cur_vt = aether_wire::active_vt();
            match vt_state {
                VtState::Leaving { started } => {
                    // Wait until kernel actually leaves session_vt before watching for return.
                    if cur_vt.is_some() && cur_vt != session_vt {
                        vt_state = VtState::Away;
                    } else if started.elapsed() >= Duration::from_secs(1) {
                        // Kernel did not switch away; restore KMS and evdev grab so session is not stuck.
                        if let Some(ref mut sink) = kms_sink {
                            let _ = sink.resume_from_vt_switch();
                            evdev.set_grab(true);
                            compositor.mark_dirty();
                            if gpu_scanout.is_some() {
                                let _ = sink.present_gpu_fb(gpu_slot);
                            } else {
                                let _ = sink.present_argb8888(compositor.framebuffer());
                            }
                        }
                        evdev.reset_modifiers();
                        evdev.set_paused(false);
                        vt_state = VtState::Active;
                    }
                }
                VtState::Away => {
                    if session_vt.is_some() && cur_vt == session_vt {
                        if let Some(ref mut sink) = kms_sink {
                            if sink.resume_from_vt_switch().is_ok() {
                                evdev.set_grab(true);
                                evdev.reset_modifiers();
                                evdev.set_paused(false);
                                vt_state = VtState::Active;
                                compositor.mark_dirty();
                                if gpu_scanout.is_some() {
                                    let _ = sink.present_gpu_fb(gpu_slot);
                                } else {
                                    let _ = sink.present_argb8888(compositor.framebuffer());
                                }
                            }
                        } else {
                            evdev.reset_modifiers();
                            evdev.set_paused(false);
                            vt_state = VtState::Active;
                        }
                    }
                }
                VtState::Active => {}
            }
            next_frame = Instant::now() + frame_period;
            continue;
        }

        let locked_now = compositor.is_session_locked();
        for action in evdev.drain_actions() {
            if locked_now {
                last_lock_activity = Instant::now();
                if let Some(ref mut sink) = kms_sink {
                    if sink.is_dpms_off() {
                        if sink.set_dpms_on().is_ok() {
                            eprintln!("aether-compositord: display dpms on (lock wake)");
                        }
                        compositor.mark_dirty();
                    }
                }
            }
            match action {
                InputAction::Compositor(ev) => {
                    if !locked_now {
                        if let aether_wire::InputEvent::PointerMove { x, y } = ev {
                            if let Some(ref mut sink) = kms_sink {
                                sink.move_hardware_cursor(x, y);
                            }
                        }
                    }
                    compositor.inject_hardware_input(ev);
                }
                InputAction::SwitchVt(vt) => {
                    if locked_now {
                        continue;
                    }
                    let current = aether_wire::active_vt();
                    if session_vt.is_none() {
                        session_vt = current;
                    }
                    if current == Some(vt) {
                        continue;
                    }
                    evdev.release_all_keys();
                    if let Some(ref mut sink) = kms_sink {
                        evdev.set_grab(false);
                        sink.suspend_for_vt_switch();
                        compositor.release_scanout_fences();
                    }
                    match aether_wire::switch_vt(vt) {
                        Ok(()) => {
                            evdev.set_paused(true);
                            vt_state = VtState::Leaving {
                                started: Instant::now(),
                            };
                            break;
                        }
                        Err(e) => {
                            eprintln!("aether-compositord: switch_vt({vt}) failed: {e}");
                            if let Some(ref mut sink) = kms_sink {
                                let _ = sink.resume_from_vt_switch();
                                evdev.set_grab(true);
                                compositor.mark_dirty();
                            }
                        }
                    }
                }
                InputAction::TerminateSession => {
                    if locked_now {
                        continue;
                    }
                    terminate.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
        if vt_state != VtState::Active {
            continue;
        }
        let _ = compositor.poll_once()?;

        let flip_completed = kms_sink.as_mut().is_some_and(|sink| sink.poll_flip_events());
        let now = Instant::now();
        let dpms_sleeping = kms_sink.as_ref().is_some_and(|s| s.is_dpms_off());
        if !dpms_sleeping && uevent.as_ref().is_some_and(|u| u.poll_drm_hotplug()) {
            last_hotplug_check = now;
            if let Some(ref mut sink) = kms_sink {
                if sink.handle_hotplug_event() {
                    // Drain any self-triggered uevent generated by our own SetCrtc modeset.
                    if let Some(ref u) = uevent {
                        let _ = u.poll_drm_hotplug();
                    }
                    eprintln!("aether-compositord: kms connector recovered after hotplug uevent");
                    compositor.mark_dirty();
                } else if sink.is_connector_disconnected() {
                    eprintln!("aether-compositord: kms connector disconnected (awaiting display reconnect)");
                }
            }
        } else if !dpms_sleeping && last_hotplug_check.elapsed() >= Duration::from_millis(500) {
            last_hotplug_check = now;
            if let Some(ref mut sink) = kms_sink {
                if sink.check_hotplug_and_recover() {
                    eprintln!("aether-compositord: kms connector recovered after hotplug");
                    compositor.mark_dirty();
                }
            }
        }

        let locked_after_poll = compositor.is_session_locked();
        if locked_after_poll && !was_session_locked {
            was_session_locked = true;
            last_lock_activity = now;
            if let Some(ref mut sink) = kms_sink {
                sink.set_hardware_cursor_visible(false);
            }
        } else if !locked_after_poll && was_session_locked {
            was_session_locked = false;
            if let Some(ref mut sink) = kms_sink {
                if sink.is_dpms_off() {
                    let _ = sink.set_dpms_on();
                    compositor.mark_dirty();
                }
                sink.set_hardware_cursor_visible(true);
            }
        }
        if locked_after_poll
            && args.lock_dpms_secs > 0
            && last_lock_activity.elapsed() >= Duration::from_secs(args.lock_dpms_secs)
        {
            if let Some(ref mut sink) = kms_sink {
                if !sink.is_dpms_off() && !sink.is_connector_disconnected() {
                    if sink.set_dpms_off().is_ok() {
                        eprintln!("aether-compositord: display dpms off (session locked)");
                    }
                }
            }
        }

        let flip_blocked = kms_sink.as_ref().is_some_and(|sink| sink.is_flip_pending());
        if (now >= next_frame || flip_completed) && !flip_blocked {
            if compositor.frame_seq() == 0
                || compositor.is_dirty()
                || compositor.has_pending_commits()
                || compositor.has_expiring_grants()
            {
                let _ = compositor.step_frame();
                let locked_frame = compositor.is_session_locked();
                if locked_frame && !was_session_locked {
                    was_session_locked = true;
                    last_lock_activity = now;
                    if let Some(ref mut sink) = kms_sink {
                        sink.set_hardware_cursor_visible(false);
                    }
                } else if !locked_frame && was_session_locked {
                    was_session_locked = false;
                    if let Some(ref mut sink) = kms_sink {
                        if sink.is_dpms_off() {
                            let _ = sink.set_dpms_on();
                        }
                        sink.set_hardware_cursor_visible(true);
                    }
                }
                if let Some(ref mut sink) = kms_sink {
                    if sink.is_connector_disconnected() || sink.is_dpms_off() {
                        compositor.finish_gpu_direct_frame();
                        compositor.release_scanout_fences();
                    } else {
                    let want_vrr = match args.vrr_mode {
                        VrrMode::On => true,
                        VrrMode::Off => false,
                        VrrMode::Auto => compositor.is_single_fullscreen_surface(),
                    };
                    if let Ok(true) = sink.set_vrr_enabled(want_vrr) {
                        eprintln!(
                            "aether-compositord: vrr {}",
                            if want_vrr { "enabled (fullscreen)" } else { "disabled (desktop)" }
                        );
                    }
                    let (has_hdr_surf, surf_max_nits) = compositor.visible_hdr_state();
                    let want_hdr = match compositor.hdr_override() {
                        Some(v) => v,
                        None => match args.hdr_mode {
                            HdrMode::On => true,
                            HdrMode::Off => false,
                            HdrMode::Auto => has_hdr_surf,
                        },
                    };
                    let target_nits = if surf_max_nits >= 400 {
                        surf_max_nits.min(args.hdr_max_nits.max(1000))
                    } else {
                        args.hdr_max_nits
                    };
                    if let Ok(true) = sink.set_hdr_enabled(want_hdr, target_nits) {
                        eprintln!(
                            "aether-compositord: hdr10 {}",
                            if want_hdr {
                                format!("enabled ({target_nits} nits)")
                            } else {
                                "disabled (sdr)".to_owned()
                            }
                        );
                    }
                    compositor.set_output_hdr_state(sink.hdr_enabled(), target_nits);
                    let dst_caps = if sink.hdr_enabled() {
                        DisplayColorCaps {
                            color_space: ColorSpace::Bt2020Pq,
                            max_luminance_nits: target_nits,
                            sdr_white_nits: args.sdr_white_nits,
                            supports_hw_colorop: true,
                        }
                    } else {
                        DisplayColorCaps::sdr_srgb()
                    };
                    let mut scanned_out = false;
                    if let Some(cand) = compositor.direct_scanout_candidate() {
                        let (cw, ch, cfmt, cmod) =
                            (cand.width, cand.height, cand.fourcc, cand.modifier);
                        let res = sink.present_dmabuf(
                            cand.fd,
                            cw,
                            ch,
                            cfmt,
                            cand.stride,
                            cand.offset,
                            cmod,
                        );
                        match res {
                            Ok(flipped) => {
                                compositor.confirm_direct_scanout_flip(flipped);
                                if !direct_scanout_active {
                                    direct_scanout_active = true;
                                    eprintln!(
                                        "aether-compositord: direct-scanout active {cw}x{ch} fmt=0x{cfmt:x} mod=0x{cmod:x}"
                                    );
                                }
                                scanned_out = true;
                            }
                            Err(e) => {
                                eprintln!(
                                    "aether-compositord: direct-scanout fallback ({e}) mod=0x{cmod:x}"
                                );
                            }
                        }
                    }
                    if !scanned_out {
                        if let Some(ref mut gpu) = gpu_scanout {
                            if let Some((clear_color, layers, borders)) =
                                compositor.gpu_direct_scene()
                            {
                                let next_slot = 1 - gpu_slot;
                                match gpu.composite_frame_hdr(
                                    next_slot,
                                    clear_color,
                                    dst_caps,
                                    &layers,
                                    &borders,
                                ) {
                                    Ok(()) => match sink.present_gpu_fb(next_slot) {
                                        Ok(flipped) => {
                                            if flipped {
                                                gpu_slot = next_slot;
                                            }
                                            if direct_scanout_active {
                                                direct_scanout_active = false;
                                                eprintln!("aether-compositord: direct-scanout inactive");
                                            }
                                            compositor.finish_gpu_direct_frame();
                                            compositor.release_scanout_fences();
                                            scanned_out = true;
                                        }
                                        Err(e) => {
                                            if sink.is_connector_disconnected() {
                                                // Display is powered off / disconnected; preserve GPU-direct
                                                // pipeline so reconnect resumes immediately without fallback.
                                                compositor.finish_gpu_direct_frame();
                                                compositor.release_scanout_fences();
                                                scanned_out = true;
                                            } else {
                                                eprintln!(
                                                    "aether-compositord: gpu-direct-kms flip error ({e}), falling back"
                                                );
                                                compositor.disable_gpu_direct_kms();
                                            }
                                        }
                                    },
                                    Err(e) => {
                                        eprintln!(
                                            "aether-compositord: gpu-direct-kms composite error ({e}), falling back"
                                        );
                                        compositor.disable_gpu_direct_kms();
                                    }
                                }
                            }
                        }
                    }
                    if !scanned_out {
                        if direct_scanout_active {
                            direct_scanout_active = false;
                            eprintln!("aether-compositord: direct-scanout inactive");
                        }
                        compositor.fallback_composite_framebuffer();
                        if compositor.framebuffer_was_composited() {
                            let dmg = compositor.last_frame_damage();
                            let (pixels, cursor) = compositor.present_framebuffer();
                            let _ = sink.present_argb8888_damaged(pixels, dmg, cursor);
                            compositor.release_scanout_fences();
                        }
                    }
                    }
                }
                // Immediately drain any input + client IPC (such as Wayland bridge poll_input/sync)
                // that arrived while step_frame() or KMS present was executing.
                let locked_post = compositor.is_session_locked();
                for action in evdev.drain_actions() {
                    if locked_post {
                        last_lock_activity = Instant::now();
                        if let Some(ref mut sink) = kms_sink {
                            if sink.is_dpms_off() {
                                if sink.set_dpms_on().is_ok() {
                                    eprintln!("aether-compositord: display dpms on (lock wake)");
                                }
                                compositor.mark_dirty();
                            }
                        }
                    }
                    if let InputAction::Compositor(ev) = action {
                        if !locked_post {
                            if let aether_wire::InputEvent::PointerMove { x, y } = ev {
                                if let Some(ref mut sink) = kms_sink {
                                    sink.move_hardware_cursor(x, y);
                                }
                            }
                        }
                        compositor.inject_hardware_input(ev);
                    } else if matches!(action, InputAction::TerminateSession) && !locked_post {
                        terminate.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                let _ = compositor.poll_once()?;
                next_frame = Instant::now() + frame_period;
            } else if now >= next_frame {
                next_frame = now;
            }
        }
    }

    if kms_sink.is_some() {
        evdev.set_grab(false);
    }
    let _ = fs::remove_file(&args.comp_sock);
    let _ = fs::remove_file(&args.control_sock);
    Ok(())
}
