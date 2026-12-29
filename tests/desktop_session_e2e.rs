#![forbid(unsafe_code)]

//! Full multi-process Aether Desktop Session E2E test:
//! Spawns `aether-compositord`, `aether-brokerd`, `aether-shelld`, and `aether-wayland-bridge`,
//! connects both a native Aether client and a raw Wayland wire protocol client simultaneously,
//! and verifies status bar rendering, master-stack tiling across both clients, forced capture
//! indicator stratum ordering, Wayland buffer release, and graceful SIGTERM teardown.

use std::os::fd::AsFd;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use aether_broker::{PolicyBroker, PolicyConfig};
use aether_client::{BrokerClient, CommitParams, CompositorClient, solid_shm_buffer};
use aether_compositor::{CompositorConfig, DEFAULT_INDICATOR_COLOR, HeadlessCompositor};
use aether_kms::{fourcc, modifier};
use aether_shell::{STATUS_BAR_ACCENT, STATUS_BAR_BG};
use aether_wayland_bridge::{
    GLOBAL_WL_COMPOSITOR, GLOBAL_WL_DATA_DEVICE_MANAGER, GLOBAL_WL_OUTPUT, GLOBAL_WL_SEAT,
    GLOBAL_WL_SHM, GLOBAL_WL_SUBCOMPOSITOR, GLOBAL_WP_COLOR_MANAGER,
    GLOBAL_WP_CURSOR_SHAPE_MANAGER, GLOBAL_WP_FRACTIONAL_SCALE_MANAGER, GLOBAL_WP_VIEWPORTER,
    GLOBAL_XDG_ACTIVATION,
    GLOBAL_XDG_TOPLEVEL_ICON_MANAGER, GLOBAL_XDG_WM_BASE, GLOBAL_XWAYLAND_SHELL,
    GLOBAL_ZWP_LINUX_DMABUF, GLOBAL_ZWP_PRIMARY_SELECTION_MANAGER, GLOBAL_ZXDG_DECORATION_MANAGER,
    GLOBAL_ZXDG_OUTPUT_MANAGER, WL_DISPLAY_ID, WL_SERVER_ID_START, WL_SHM_FORMAT_ARGB8888,
    WaylandBridgeServer, ZXDG_DECORATION_MODE_SERVER_SIDE, wl_encode_msg, wl_put_i32, wl_put_str,
    wl_put_u32,
};
use aether_wire::{
    CapabilityScope, ColorMeta, ColorSpace, ProtectionFlags, Rect, SeqPacketListener,
    SeqPacketStream, ShmMemfd, Stratum, SyncFence, Transform2D, UnixStreamFd, send_sigterm,
};

fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
    // Allow the daemon's listen() syscall to complete after bind() creates the socket inode.
    thread::sleep(Duration::from_millis(10));
}

#[test]
fn full_desktop_session_tiles_native_and_wayland_clients() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-desktop-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "320",
            "--height",
            "240",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut shell = Command::new(env!("CARGO_BIN_EXE_aether-shelld"))
        .args([
            "--broker-socket",
            trusted_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn shelld");

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    // --- Client 1: Native Aether app (green 120x120 window) + CaptureOutput ---
    let mut bc = BrokerClient::connect(&broker_sock).unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, surf_cap) = bc
        .request_capability(
            CapabilityScope::CreateSurface {
                max_stratum: Stratum::Normal,
            },
            0,
        )
        .unwrap();
    let (_, _, cap_out_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 400)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    cc.hello(tok).unwrap();
    let surf_cap_h = cc.activate_capability(surf_cap).unwrap();
    let cap_out_h = cc.activate_capability(cap_out_tok).unwrap();
    let (native_sh, _) = cc.create_surface(surf_cap_h, Stratum::Normal).unwrap();
    let green_buf = solid_shm_buffer(120, 120, 0xFF22_DD44).unwrap();
    let acq = SyncFence::create().unwrap();
    let rel = SyncFence::create().unwrap();
    acq.signal().unwrap();
    cc.commit_surface(CommitParams {
        surface_handle: native_sh,
        width: 120,
        height: 120,
        stride: 120 * 4,
        pos_x: 0,
        pos_y: 0,
        damage: Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 120,
        },
        clip: None,
        transform: Transform2D::default(),
        color: ColorMeta::default(),
        protection: ProtectionFlags::default(),
        semantics: Vec::new(),
        buffer: Some(&green_buf),
        acquire_fence: Some(&acq),
        release_fence: Some(&rel),
    })
    .unwrap();

    // --- Client 2: Raw Wayland wire protocol client (orange 120x120 window) ---
    let wl = UnixStreamFd::connect(&wl_sock).expect("connect wayland-0");
    // 1. wl_display::get_registry(id=2)
    let mut args = Vec::new();
    wl_put_u32(&mut args, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &args), &[])
        .unwrap();

    // 2. Bind wl_compositor (global 1 -> id 3), wl_shm (global 2 -> id 4), xdg_wm_base (global 3 -> id 5)
    for (name, iface, ver, id) in [
        (1u32, "wl_compositor", 4u32, 3u32),
        (2, "wl_shm", 1, 4),
        (3, "xdg_wm_base", 2, 5),
    ] {
        let mut b = Vec::new();
        wl_put_u32(&mut b, name);
        wl_put_str(&mut b, iface);
        wl_put_u32(&mut b, ver);
        wl_put_u32(&mut b, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &b), &[]).unwrap();
    }

    // 3. wl_compositor::create_surface(id=6), xdg_wm_base::get_xdg_surface(id=7, surf=6), xdg_surface::get_toplevel(id=8)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 6);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();

    let mut b = Vec::new();
    wl_put_u32(&mut b, 7);
    wl_put_u32(&mut b, 6);
    wl.send_bytes(&wl_encode_msg(5, 2, &b), &[]).unwrap();

    let mut b = Vec::new();
    wl_put_u32(&mut b, 8);
    wl.send_bytes(&wl_encode_msg(7, 1, &b), &[]).unwrap();

    // 4. Create wl_shm pool (id=9) with 120x120 orange ARGB8888 buffer (id=10) and commit to wl_surface(6).
    let wl_shm_bytes = 120 * 120 * 4;
    let wl_shm = ShmMemfd::create(wl_shm_bytes).unwrap();
    {
        let mut map = wl_shm.map_mut().unwrap();
        let orange = 0xFFFF_8800u32.to_le_bytes();
        for px in map.as_mut_slice().chunks_exact_mut(4) {
            px.copy_from_slice(&orange);
        }
    }
    let mut b = Vec::new();
    wl_put_u32(&mut b, 9);
    wl_put_i32(&mut b, wl_shm_bytes as i32);
    wl.send_bytes(&wl_encode_msg(4, 0, &b), &[wl_shm.as_fd()])
        .unwrap();

    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 120);
    wl_put_i32(&mut b, 120);
    wl_put_i32(&mut b, 120 * 4);
    wl_put_u32(&mut b, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(9, 0, &b), &[]).unwrap();

    // wl_surface::attach(buf=10, 0, 0), wl_surface::frame(cb=11), wl_surface::commit()
    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 0);
    wl.send_bytes(&wl_encode_msg(6, 1, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 11);
    wl.send_bytes(&wl_encode_msg(6, 3, &b), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(6, 6, &[]), &[]).unwrap();

    // Poll compositor output capture until status bar + both tiled windows + capture indicator appear!
    // MasterStackTiler on 320x240 (bar=24, gap=4):
    //   - Status bar: y in [0..24), bottom accent line at y=23
    //   - Master pane (left, native green):  x=4..158, y=28..236
    //   - Stack pane (right, Wayland orange): x=162..316, y=28..236
    //   - Forced capture indicator (Stratum::Indicator): top-right x=312..320, y=0..8
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut verified = false;
    while Instant::now() < deadline {
        if let Ok(Some(frame)) = cc.poll_capture(cap_out_h) {
            let bar_bg = frame.pixel(2, 2).unwrap();
            let bar_accent = frame.pixel(2, 23).unwrap();
            let indicator = frame.pixel(316, 2).unwrap();
            let left_px = frame.pixel(20, 40).unwrap();
            let right_px = frame.pixel(180, 40).unwrap();
            if bar_bg == STATUS_BAR_BG
                && bar_accent == STATUS_BAR_ACCENT
                && indicator == DEFAULT_INDICATOR_COLOR
                && left_px == 0xFF22_DD44
                && right_px == 0xFFFF_8800
            {
                verified = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        verified,
        "desktop framebuffer did not converge to status bar + tiled native & Wayland windows + indicator"
    );

    // Verify Wayland client received events back (globals + xdg configure + wl_buffer::release).
    wl.set_nonblocking(true).unwrap();
    let mut wl_rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    for _ in 0..20 {
        match wl.recv_bytes(&mut tmp, &mut fds) {
            Ok(n) if n > 0 => wl_rx.extend_from_slice(&tmp[..n]),
            _ => thread::sleep(Duration::from_millis(5)),
        }
    }
    // Check that wl_buffer(10)::release (obj_id=10, opcode=0, size=8) is present in Wayland stream!
    let expected_release = wl_encode_msg(10, 0, &[]);
    assert!(
        wl_rx.windows(8).any(|w| w == expected_release.as_slice()),
        "Wayland client did not receive wl_buffer::release after Aether presentation"
    );

    drop(wl);
    drop(cc);
    drop(bc);

    // Graceful shutdown of entire 4-daemon desktop session.
    for child in [&bridge, &shell, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(shell.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    assert!(!wl_sock.exists());
    assert!(!broker_sock.exists());
    assert!(!trusted_sock.exists());
    assert!(!comp_sock.exists());
    assert!(!ctrl_sock.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn extended_wayland_protocols_dmabuf_xkb_output_decoration_clipboard() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-ext-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "320",
            "--height",
            "240",
            "--tick-ms",
            "5",
            "--gpu",
        ])
        .spawn()
        .expect("spawn compositord --gpu");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    // Native client populates brokered clipboard + holds CaptureOutput lease.
    let mut bc = BrokerClient::connect(&broker_sock).unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, cw_tok) = bc
        .request_capability(CapabilityScope::ClipboardWrite, 0)
        .unwrap();
    let (_, _, cap_out_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 400)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    cc.hello(tok).unwrap();
    let cw_h = cc.activate_capability(cw_tok).unwrap();
    let cap_out_h = cc.activate_capability(cap_out_tok).unwrap();
    cc.set_clipboard(cw_h, "text/plain", b"from-aether-clipboard".to_vec())
        .unwrap();

    // Wayland client binds extended globals: compositor(3), xdg_wm_base(4), seat(5), output(6),
    // decoration_manager(7), linux_dmabuf(8), data_device_manager(9).
    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 4),
        (GLOBAL_WL_SEAT, "wl_seat", 5, 5),
        (GLOBAL_WL_OUTPUT, "wl_output", 4, 6),
        (
            GLOBAL_ZXDG_DECORATION_MANAGER,
            "zxdg_decoration_manager_v1",
            1,
            7,
        ),
        (GLOBAL_ZWP_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 3, 8),
        (GLOBAL_WL_DATA_DEVICE_MANAGER, "wl_data_device_manager", 3, 9),
        (GLOBAL_WL_SUBCOMPOSITOR, "wl_subcompositor", 1, 19),
    ] {
        let mut a = Vec::new();
        wl_put_u32(&mut a, name);
        wl_put_str(&mut a, iface);
        wl_put_u32(&mut a, ver);
        wl_put_u32(&mut a, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &a), &[]).unwrap();
    }

    // 1. wl_seat::get_keyboard(id=10) -> expects XKB v1 keymap memfd via SCM_RIGHTS.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap();

    // 2. Create surface(11) + xdg_surface(12) + xdg_toplevel(13) + zxdg_toplevel_decoration(14).
    let mut a = Vec::new();
    wl_put_u32(&mut a, 11);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 12);
    wl_put_u32(&mut a, 11);
    wl.send_bytes(&wl_encode_msg(4, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 13);
    wl.send_bytes(&wl_encode_msg(12, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 14);
    wl_put_u32(&mut a, 13);
    wl.send_bytes(&wl_encode_msg(7, 1, &a), &[]).unwrap();

    // 3. zwp_linux_dmabuf_v1::create_params(15) -> add(plane=0, purple 64x64 fd) -> create_immed(buf=16) -> commit!
    let mut a = Vec::new();
    wl_put_u32(&mut a, 15);
    wl.send_bytes(&wl_encode_msg(8, 1, &a), &[]).unwrap();

    let dmabuf_shm = solid_shm_buffer(64, 64, 0xFFAA_22FF).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 0); // plane_idx
    wl_put_u32(&mut a, 0); // offset
    wl_put_u32(&mut a, 64 * 4); // stride
    wl_put_u32(&mut a, (modifier::LINEAR >> 32) as u32);
    wl_put_u32(&mut a, modifier::LINEAR as u32);
    wl.send_bytes(&wl_encode_msg(15, 1, &a), &[dmabuf_shm.as_fd()])
        .unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 16); // new buffer id
    wl_put_i32(&mut a, 64);
    wl_put_i32(&mut a, 64);
    wl_put_u32(&mut a, fourcc::ARGB8888);
    wl_put_u32(&mut a, 0); // flags
    wl.send_bytes(&wl_encode_msg(15, 3, &a), &[]).unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 16);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(11, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(11, 6, &[]), &[]).unwrap();

    // 4. wl_data_device_manager::get_data_device(id=17, seat=5) + wl_subcompositor::get_subsurface(21, surf=20, parent=11)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 17);
    wl_put_u32(&mut a, 5);
    wl.send_bytes(&wl_encode_msg(9, 1, &a), &[]).unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 20);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 21);
    wl_put_u32(&mut a, 20);
    wl_put_u32(&mut a, 11);
    wl.send_bytes(&wl_encode_msg(19, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_i32(&mut a, 4);
    wl_put_i32(&mut a, 4);
    wl.send_bytes(&wl_encode_msg(21, 1, &a), &[]).unwrap();

    // 5. wl_display::sync(cb=18) barrier so we know all prior replies have been flushed.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 18);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &a), &[]).unwrap();

    let mut sync_del_args = Vec::new();
    wl_put_u32(&mut sync_del_args, 18);
    let sync_done_marker = wl_encode_msg(WL_DISPLAY_ID, 1, &sync_del_args);

    // Read Wayland replies and SCM_RIGHTS fds until sync barrier completes.
    wl.set_nonblocking(true).unwrap();
    let mut wl_rx = Vec::new();
    let mut rx_fds = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds_chunk = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match wl.recv_bytes(&mut tmp, &mut fds_chunk) {
            Ok(n) if n > 0 => {
                wl_rx.extend_from_slice(&tmp[..n]);
                rx_fds.extend(fds_chunk.drain(..));
            }
            _ => thread::sleep(Duration::from_millis(5)),
        }
        if wl_rx
            .windows(sync_done_marker.len())
            .any(|w| w == sync_done_marker.as_slice())
        {
            break;
        }
    }

    // Verify XKB keymap memfd received and contains "xkb_keymap {".
    assert!(!rx_fds.is_empty(), "expected XKB keymap fd over SCM_RIGHTS");
    let km_shm = ShmMemfd::from_owned_fd(rx_fds.remove(0), 64).unwrap();
    let km_map = km_shm.map_read_only().unwrap();
    let km_text = std::str::from_utf8(km_map.as_slice()).unwrap();
    assert!(km_text.starts_with("xkb_keymap {"), "unexpected keymap: {km_text}");

    // Verify wl_output(6)::mode(3, 320, 240, 60000) and zxdg_toplevel_decoration(14)::configure(SERVER_SIDE).
    let mut mode_args = Vec::new();
    wl_put_u32(&mut mode_args, 3);
    wl_put_i32(&mut mode_args, 320);
    wl_put_i32(&mut mode_args, 240);
    wl_put_i32(&mut mode_args, 60_000);
    let expected_mode = wl_encode_msg(6, 1, &mode_args);
    assert!(
        wl_rx
            .windows(expected_mode.len())
            .any(|w| w == expected_mode.as_slice()),
        "missing wl_output::mode(320x240)"
    );

    let mut dec_args = Vec::new();
    wl_put_u32(&mut dec_args, ZXDG_DECORATION_MODE_SERVER_SIDE);
    let expected_dec = wl_encode_msg(14, 0, &dec_args);
    assert!(
        wl_rx
            .windows(expected_dec.len())
            .any(|w| w == expected_dec.as_slice()),
        "missing zxdg_toplevel_decoration::configure(SERVER_SIDE)"
    );

    // Verify wl_data_device(17)::selection(offer_id=WL_SERVER_ID_START) and receive clipboard via ShmMemfd/file!
    let offer_id = WL_SERVER_ID_START;
    let mut sel_args = Vec::new();
    wl_put_u32(&mut sel_args, offer_id);
    let expected_sel = wl_encode_msg(17, 5, &sel_args);
    assert!(
        wl_rx
            .windows(expected_sel.len())
            .any(|w| w == expected_sel.as_slice()),
        "missing wl_data_device::selection offer"
    );

    let clip_sink = ShmMemfd::create(64).unwrap();
    let mut rargs = Vec::new();
    wl_put_str(&mut rargs, "text/plain");
    wl.send_bytes(&wl_encode_msg(offer_id, 1, &rargs), &[clip_sink.as_fd()])
        .unwrap();

    let clip_deadline = Instant::now() + Duration::from_secs(2);
    let mut clip_ok = false;
    while Instant::now() < clip_deadline {
        let map = clip_sink.map_read_only().unwrap();
        if map.as_slice().starts_with(b"from-aether-clipboard") {
            clip_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(clip_ok, "Wayland wl_data_offer::receive did not deliver Aether clipboard");

    // Verify zwp_linux_dmabuf_v1 purple buffer composited into live compositor output!
    let px_deadline = Instant::now() + Duration::from_secs(2);
    let mut dmabuf_visible = false;
    while Instant::now() < px_deadline {
        if let Ok(Some(frame)) = cc.poll_capture(cap_out_h) {
            if frame.pixel(16, 16).unwrap() == 0xFFAA_22FF {
                dmabuf_visible = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(dmabuf_visible, "zwp_linux_dmabuf_v1 surface pixels not visible on output");

    drop(wl);
    drop(cc);
    drop(bc);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_bridge_emits_pointer_and_keyboard_enter_before_input_and_delete_id() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-enter-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "320",
            "--height",
            "240",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    let wl = UnixStreamFd::connect(&wl_sock).expect("connect wayland-0");
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_SHM, "wl_shm", 1, 4),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 5),
        (GLOBAL_WL_SEAT, "wl_seat", 5, 6),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    // Bind pointer (7) and keyboard (8).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 7);
    wl.send_bytes(&wl_encode_msg(6, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 8);
    wl.send_bytes(&wl_encode_msg(6, 1, &b), &[]).unwrap();

    // Create wl_surface(9), xdg_surface(10), xdg_toplevel(11), commit 64x64 buffer(13) from pool(12).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(5, 2, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 11);
    wl.send_bytes(&wl_encode_msg(10, 1, &b), &[]).unwrap();

    let shm = ShmMemfd::create(64 * 64 * 4).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 12);
    wl_put_i32(&mut b, (64 * 64 * 4) as i32);
    wl.send_bytes(&wl_encode_msg(4, 0, &b), &[shm.as_fd()])
        .unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 13);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 64);
    wl_put_i32(&mut b, 64);
    wl_put_i32(&mut b, 64 * 4);
    wl_put_u32(&mut b, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(12, 0, &b), &[]).unwrap();

    let mut b = Vec::new();
    wl_put_u32(&mut b, 13);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 0);
    wl.send_bytes(&wl_encode_msg(9, 1, &b), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(9, 6, &[]), &[]).unwrap();

    // Inject pointer motion + key via trusted broker InjectInput capability targeting the Wayland surface.
    let mut tbc = BrokerClient::connect(&trusted_sock).unwrap();
    let mut tcc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, ttok) = tbc.authenticate().unwrap();
    let (_, _, lay_tok) = tbc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    tcc.hello(ttok).unwrap();
    let lay_h = tcc.activate_capability(lay_tok).unwrap();

    let mut wl_aether_sid = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(list) = tcc.list_surfaces(lay_h) {
            if let Some(info) = list.first() {
                wl_aether_sid = Some(info.surface_id);
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let sid = wl_aether_sid.expect("Wayland surface registered in compositor");

    let (_, _, inj_tok) = tbc
        .request_capability(
            CapabilityScope::InjectInput {
                target_surface_id: sid,
            },
            200,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    let inj_h = tcc.activate_capability(inj_tok).unwrap();
    tcc.inject_input(inj_h, aether_wire::InputEvent::PointerMove { x: 10, y: 12 })
        .unwrap();
    tcc.inject_input(
        inj_h,
        aether_wire::InputEvent::Key {
            keycode: 30,
            modifiers: 0,
            pressed: true,
        },
    )
    .unwrap();

    // Also destroy wl_buffer(13) and verify wl_display::delete_id(13).
    wl.send_bytes(&wl_encode_msg(13, 0, &[]), &[]).unwrap();

    // Collect Wayland wire messages and verify enter precedes motion and key, plus delete_id(13).
    wl.set_nonblocking(true).unwrap();
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events: Vec<(u32, u16, Vec<u8>)> = Vec::new();
    while Instant::now() < deadline {
        match wl.recv_bytes(&mut tmp, &mut fds) {
            Ok(n) if n > 0 => rx.extend_from_slice(&tmp[..n]),
            _ => thread::sleep(Duration::from_millis(5)),
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            events.push((oid, op, rx[8..sz].to_vec()));
            rx.drain(..sz);
        }
        let has_motion = events.iter().any(|(o, op, _)| *o == 7 && *op == 2);
        let has_key = events.iter().any(|(o, op, _)| *o == 8 && *op == 3);
        let has_del13 = events
            .iter()
            .any(|(o, op, p)| *o == WL_DISPLAY_ID && *op == 1 && p == &13u32.to_le_bytes());
        if has_motion && has_key && has_del13 {
            break;
        }
    }

    let ptr_enter_idx = events
        .iter()
        .position(|(o, op, _)| *o == 7 && *op == 0)
        .expect("missing wl_pointer::enter");
    let ptr_motion_idx = events
        .iter()
        .position(|(o, op, _)| *o == 7 && *op == 2)
        .expect("missing wl_pointer::motion");
    assert!(
        ptr_enter_idx < ptr_motion_idx,
        "wl_pointer::enter must precede wl_pointer::motion"
    );

    let kbd_enter_idx = events
        .iter()
        .position(|(o, op, _)| *o == 8 && *op == 1)
        .expect("missing wl_keyboard::enter");
    let kbd_key_idx = events
        .iter()
        .position(|(o, op, _)| *o == 8 && *op == 3)
        .expect("missing wl_keyboard::key");
    assert!(
        kbd_enter_idx < kbd_key_idx,
        "wl_keyboard::enter must precede wl_keyboard::key"
    );

    assert!(
        events
            .iter()
            .any(|(o, op, p)| *o == WL_DISPLAY_ID && *op == 1 && p == &13u32.to_le_bytes()),
        "missing wl_display::delete_id(13) after wl_buffer::destroy"
    );

    drop(wl);
    drop(tcc);
    drop(tbc);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wm_focus_layout_query_and_close_surface_protocol() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wm-ops-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "640",
            "--height",
            "480",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bc = BrokerClient::connect(&broker_sock).unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, sc_tok) = bc
        .request_capability(
            CapabilityScope::CreateSurface {
                max_stratum: Stratum::Normal,
            },
            0,
        )
        .unwrap();
    let (_, _, lay_tok) = bc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    cc.hello(tok).unwrap();
    let sc_h = cc.activate_capability(sc_tok).unwrap();
    let lay_h = cc.activate_capability(lay_tok).unwrap();

    let (sh1, sid1) = cc.create_surface(sc_h, Stratum::Normal).unwrap();
    let (sh2, sid2) = cc.create_surface(sc_h, Stratum::Normal).unwrap();

    let tile = Rect {
        x: 10,
        y: 30,
        width: 300,
        height: 400,
    };
    cc.set_layout(lay_h, sid1, tile, false).unwrap();
    cc.focus_surface(lay_h, sid1).unwrap();

    let (r1, f1) = cc.get_surface_layout(sh1).unwrap();
    assert_eq!(r1, Some(tile));
    assert!(f1);

    cc.focus_surface(lay_h, sid2).unwrap();
    assert!(!cc.get_surface_layout(sh1).unwrap().1);
    assert!(cc.get_surface_layout(sh2).unwrap().1);

    // Closing sid2 causes get_surface_layout(sh2) to return NotFound.
    cc.close_surface(lay_h, sid2).unwrap();
    assert!(cc.get_surface_layout(sh2).is_err());

    drop(cc);
    drop(bc);
    for child in [&broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_bridge_respects_bound_output_and_seat_versions() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-ver-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "320",
            "--height",
            "240",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    // Bind wl_output at v2 (like GTK3/Firefox) and wl_seat at v3, then sync barrier.
    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_OUTPUT, "wl_output", 2u32, 3u32),
        (GLOBAL_WL_SEAT, "wl_seat", 3u32, 4u32),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }
    // wl_seat::get_keyboard(5), then wl_display::sync(6).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 5);
    wl.send_bytes(&wl_encode_msg(4, 1, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 6);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &b), &[])
        .unwrap();

    wl.set_nonblocking(true).unwrap();
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut events: Vec<(u32, u16)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match wl.recv_bytes(&mut tmp, &mut fds) {
            Ok(n) if n > 0 => rx.extend_from_slice(&tmp[..n]),
            _ => thread::sleep(Duration::from_millis(5)),
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            events.push((oid, op));
            rx.drain(..sz);
        }
        if events.iter().any(|&(o, op)| o == 6 && op == 0) {
            break;
        }
    }

    // wl_output(3) bound at v2 must NOT receive v4 events name(4) or description(5).
    assert!(events.contains(&(3, 0))); // geometry
    assert!(events.contains(&(3, 1))); // mode
    assert!(events.contains(&(3, 2))); // done
    assert!(events.contains(&(3, 3))); // scale
    assert!(!events.contains(&(3, 4)), "v4 wl_output::name sent to v2 client");
    assert!(!events.contains(&(3, 5)), "v4 wl_output::description sent to v2 client");
    // wl_keyboard(5) under wl_seat v3 must NOT receive v4 repeat_info(5).
    assert!(events.contains(&(5, 0))); // keymap
    assert!(
        !events.contains(&(5, 5)),
        "v4 wl_keyboard::repeat_info sent to v3 seat client"
    );

    drop(wl);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_bridge_forwards_empty_input_region_subsurface_and_scales_hidpi_pointer() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-sub-input-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "640",
            "--height",
            "480",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_SUBCOMPOSITOR, "wl_subcompositor", 1, 4),
        (GLOBAL_WL_SHM, "wl_shm", 1, 5),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 6),
        (GLOBAL_WL_SEAT, "wl_seat", 5, 7),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }
    // Bind wl_pointer(8) and a second temporary wl_pointer(15) + release(15) (Firefox/GTK3 pattern).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 8);
    wl.send_bytes(&wl_encode_msg(7, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 15);
    wl.send_bytes(&wl_encode_msg(7, 0, &b), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(15, 1, &[]), &[]).unwrap(); // wl_pointer::release(15)

    // Parent toplevel wl_surface(9) with buffer_scale=2, xdg_surface(10), xdg_toplevel(11).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_i32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(9, 8, &b), &[]).unwrap(); // set_buffer_scale(2)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(6, 2, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 11);
    wl.send_bytes(&wl_encode_msg(10, 1, &b), &[]).unwrap();

    // Child subsurface wl_surface(12), wl_subsurface(13) at (10, 20) logical with empty wl_region(14).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 12);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 13);
    wl_put_u32(&mut b, 12);
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(4, 1, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_i32(&mut b, 10);
    wl_put_i32(&mut b, 20);
    wl.send_bytes(&wl_encode_msg(13, 1, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 14);
    wl.send_bytes(&wl_encode_msg(3, 1, &b), &[]).unwrap(); // create_region(14) empty
    let mut b = Vec::new();
    wl_put_u32(&mut b, 14);
    wl.send_bytes(&wl_encode_msg(12, 5, &b), &[]).unwrap(); // set_input_region(14)
    // Commit a buffer on the subsurface so it maps in the compositor.
    let sub_shm = solid_shm_buffer(8, 8, 0xFF11_2233).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 16);
    wl_put_i32(&mut b, 8 * 8 * 4);
    wl.send_bytes(&wl_encode_msg(5, 0, &b), &[sub_shm.as_fd()])
        .unwrap(); // wl_shm::create_pool(16)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 17);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 8);
    wl_put_i32(&mut b, 8);
    wl_put_i32(&mut b, 8 * 4);
    wl_put_u32(&mut b, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(16, 0, &b), &[]).unwrap(); // create_buffer(17)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 17);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 0);
    wl.send_bytes(&wl_encode_msg(12, 1, &b), &[]).unwrap(); // attach(17)
    wl.send_bytes(&wl_encode_msg(12, 6, &[]), &[]).unwrap(); // commit(12)

    // Inject PointerMove(x=40, y=60 physical) targeting the subsurface's Aether ID.
    let mut tbc = BrokerClient::connect(&trusted_sock).unwrap();
    let mut tcc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, ttok) = tbc.authenticate().unwrap();
    let (_, _, lay_tok) = tbc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    tcc.hello(ttok).unwrap();
    let lay_h = tcc.activate_capability(lay_tok).unwrap();

    let mut sub_aether_sid = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(list) = tcc.list_surfaces(lay_h) {
            if let Some(sub) = list.iter().find(|s| s.parent_id.is_some()) {
                sub_aether_sid = Some(sub.surface_id);
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    let sub_sid = sub_aether_sid.expect("subsurface registered in compositor");

    let (_, _, inj_tok) = tbc
        .request_capability(
            CapabilityScope::InjectInput {
                target_surface_id: sub_sid,
            },
            200,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    let inj_h = tcc.activate_capability(inj_tok).unwrap();
    tcc.inject_input(inj_h, aether_wire::InputEvent::PointerMove { x: 40, y: 60 })
        .unwrap();

    // Expect wl_pointer(8)::enter on PARENT surface(9), NOT subsurface(12),
    // with logical fixed coords: ((40 + 10*2) / 2) << 8 = 30 << 8, ((60 + 20*2) / 2) << 8 = 50 << 8.
    wl.set_nonblocking(true).unwrap();
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut enter_payload: Option<Vec<u8>> = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match wl.recv_bytes(&mut tmp, &mut fds) {
            Ok(n) if n > 0 => rx.extend_from_slice(&tmp[..n]),
            _ => thread::sleep(Duration::from_millis(5)),
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            if oid == 8 && op == 0 {
                enter_payload = Some(rx[8..sz].to_vec());
            }
            rx.drain(..sz);
        }
        if enter_payload.is_some() {
            break;
        }
    }
    let p = enter_payload.expect("missing wl_pointer::enter");
    let entered_surf = u32::from_le_bytes(p[4..8].try_into().unwrap());
    let fixed_x = i32::from_le_bytes(p[8..12].try_into().unwrap());
    let fixed_y = i32::from_le_bytes(p[12..16].try_into().unwrap());
    assert_eq!(entered_surf, 9, "must forward input-transparent subsurface pointer to parent");
    assert_eq!(fixed_x, 30 << 8);
    assert_eq!(fixed_y, 50 << 8);

    drop(wl);
    drop(tcc);
    drop(tbc);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn xwayland_destroyed_shm_pool_buffer_renders_and_german_keymap_loads() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-xwl-de-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "320",
            "--height",
            "240",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--kb-layout",
            "de",
            "--kb-variant",
            "nodeadkeys",
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    let mut bc = BrokerClient::connect(&broker_sock).unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, cap_out_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 400)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    cc.hello(tok).unwrap();
    let cap_out_h = cc.activate_capability(cap_out_tok).unwrap();

    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_SHM, "wl_shm", 1, 4),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 5),
        (GLOBAL_WL_SEAT, "wl_seat", 5, 6),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    // Request keyboard(7) to inspect German nodeadkeys XKB keymap.
    let mut b = Vec::new();
    wl_put_u32(&mut b, 7);
    wl.send_bytes(&wl_encode_msg(6, 1, &b), &[]).unwrap();

    // Create wl_surface(8), xdg_surface(9), xdg_toplevel(10).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 8);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 9);
    wl_put_u32(&mut b, 8);
    wl.send_bytes(&wl_encode_msg(5, 2, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl.send_bytes(&wl_encode_msg(9, 1, &b), &[]).unwrap();

    // Xwayland pattern: create pool(11) -> create buffer(12) -> DESTROY pool(11) -> attach(12) -> commit()!
    let shm = solid_shm_buffer(64, 64, 0xFF00_EE77).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 11);
    wl_put_i32(&mut b, (64 * 64 * 4) as i32);
    wl.send_bytes(&wl_encode_msg(4, 0, &b), &[shm.as_fd()])
        .unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 12);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 64);
    wl_put_i32(&mut b, 64);
    wl_put_i32(&mut b, 64 * 4);
    wl_put_u32(&mut b, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(11, 0, &b), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(11, 1, &[]), &[]).unwrap(); // wl_shm_pool::destroy BEFORE commit!

    let mut b = Vec::new();
    wl_put_u32(&mut b, 12);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 0);
    wl.send_bytes(&wl_encode_msg(8, 1, &b), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(8, 6, &[]), &[]).unwrap();

    // Sync barrier to receive keymap fd.
    let mut b = Vec::new();
    wl_put_u32(&mut b, 13);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &b), &[])
        .unwrap();

    wl.set_nonblocking(true).unwrap();
    let mut rx_fds = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds_chunk = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && rx_fds.is_empty() {
        if wl.recv_bytes(&mut tmp, &mut fds_chunk).is_ok() {
            rx_fds.extend(fds_chunk.drain(..));
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!rx_fds.is_empty(), "expected German XKB keymap fd");
    let km = ShmMemfd::from_owned_fd(rx_fds.remove(0), 64).unwrap();
    let km_map = km.map_read_only().unwrap();
    let km_str = std::str::from_utf8(km_map.as_slice()).unwrap();
    assert!(km_str.starts_with("xkb_keymap {"));
    if km_str.contains("evdev_aliases") {
        assert!(
            km_str.contains("ISO_Level3_Shift") && km_str.contains("odiaeresis"),
            "expected German nodeadkeys symbols in xkbcli keymap"
        );
    }

    // Verify pixels from buffer whose wl_shm_pool was destroyed before commit appear on screen!
    let px_deadline = Instant::now() + Duration::from_secs(2);
    let mut visible = false;
    while Instant::now() < px_deadline {
        if let Ok(Some(frame)) = cc.poll_capture(cap_out_h) {
            if frame.pixel(16, 16).unwrap() == 0xFF00_EE77 {
                visible = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        visible,
        "buffer whose wl_shm_pool was destroyed before commit must still render"
    );

    drop(wl);
    drop(cc);
    drop(bc);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zwp_linux_dmabuf_v4_feedback_and_xdg_fullscreen() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-dmabuf-v4-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "1920",
            "--height",
            "1080",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 4),
        (GLOBAL_ZWP_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 4, 5),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    // Request zwp_linux_dmabuf_v1::get_default_feedback(id=6).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 6);
    wl.send_bytes(&wl_encode_msg(5, 2, &b), &[]).unwrap();

    // Create wl_surface(7) -> xdg_surface(8) -> xdg_toplevel(9) -> set_fullscreen(output=0).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 7);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 8);
    wl_put_u32(&mut b, 7);
    wl.send_bytes(&wl_encode_msg(4, 2, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(8, 1, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 0);
    wl.send_bytes(&wl_encode_msg(9, 11, &b), &[]).unwrap(); // xdg_toplevel::set_fullscreen

    // Sync barrier(10).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &b), &[])
        .unwrap();

    wl.set_nonblocking(true).unwrap();
    let mut rx = Vec::new();
    let mut rx_fds = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds_chunk = Vec::new();
    let mut msgs: Vec<(u32, u16, Vec<u8>)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match wl.recv_bytes(&mut tmp, &mut fds_chunk) {
            Ok(n) if n > 0 => {
                rx.extend_from_slice(&tmp[..n]);
                rx_fds.extend(fds_chunk.drain(..));
            }
            _ => thread::sleep(Duration::from_millis(5)),
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            msgs.push((oid, op, rx[8..sz].to_vec()));
            rx.drain(..sz);
        }
        if msgs.iter().any(|(o, op, _)| *o == 10 && *op == 0) {
            break;
        }
    }

    // v4 binding must NOT emit deprecated v3 format(0)/modifier(1) events on global id 5.
    assert!(!msgs.iter().any(|(o, _, _)| *o == 5));
    // Feedback object 6 must receive main_device(2), format_table(1), tranche events, and done(0).
    let main_dev_payload = msgs
        .iter()
        .find(|(o, op, _)| *o == 6 && *op == 2)
        .map(|(_, _, p)| p.clone())
        .expect("missing main_device event");
    let dev_arr_len = u32::from_le_bytes(main_dev_payload[0..4].try_into().unwrap());
    assert_eq!(dev_arr_len, 8);
    let dev_t = u64::from_ne_bytes(main_dev_payload[4..12].try_into().unwrap());
    assert_ne!(dev_t, 0);

    let ft_payload = msgs
        .iter()
        .find(|(o, op, _)| *o == 6 && *op == 1)
        .map(|(_, _, p)| p.clone())
        .expect("missing format_table event");
    let ft_size = u32::from_le_bytes(ft_payload[0..4].try_into().unwrap()) as usize;
    assert!(ft_size >= 32 && ft_size % 16 == 0);
    assert!(!rx_fds.is_empty(), "missing format_table memfd");
    let ft_shm = ShmMemfd::from_owned_fd(rx_fds.remove(0), ft_size).unwrap();
    let ft_map = ft_shm.map_read_only().unwrap();
    let mut found_argb_linear = false;
    for entry in ft_map.as_slice()[..ft_size].chunks_exact(16) {
        let fmt = u32::from_le_bytes(entry[0..4].try_into().unwrap());
        let pad = u32::from_le_bytes(entry[4..8].try_into().unwrap());
        let m = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        assert_eq!(pad, 0);
        if fmt == fourcc::ARGB8888 && m == modifier::LINEAR {
            found_argb_linear = true;
        }
    }
    assert!(found_argb_linear, "format_table must advertise ARGB8888 LINEAR");

    assert!(msgs.iter().any(|(o, op, _)| *o == 6 && *op == 4)); // tranche_target_device
    assert!(msgs.iter().any(|(o, op, _)| *o == 6 && *op == 5)); // tranche_formats
    assert!(msgs.iter().any(|(o, op, _)| *o == 6 && *op == 3)); // tranche_done
    assert!(msgs.iter().any(|(o, op, _)| *o == 6 && *op == 0)); // done

    // xdg_toplevel::set_fullscreen must trigger a configure with (1920, 1080) and FULLSCREEN(2).
    let fs_cfg = msgs
        .iter()
        .filter(|(o, op, _)| *o == 9 && *op == 0)
        .last()
        .map(|(_, _, p)| p.clone())
        .expect("missing xdg_toplevel::configure");
    let cfg_w = i32::from_le_bytes(fs_cfg[0..4].try_into().unwrap());
    let cfg_h = i32::from_le_bytes(fs_cfg[4..8].try_into().unwrap());
    assert_eq!((cfg_w, cfg_h), (1920, 1080));
    let states_len = u32::from_le_bytes(fs_cfg[8..12].try_into().unwrap()) as usize;
    let states: Vec<u32> = fs_cfg[12..12 + states_len]
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert!(states.contains(&2), "expected XDG_TOPLEVEL_STATE_FULLSCREEN");
    assert!(states.contains(&4), "expected XDG_TOPLEVEL_STATE_ACTIVATED");

    drop(wl);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn direct_scanout_candidate_and_fallback_composite() {
    let (ctrl_comp, ctrl_broker) = aether_wire::SeqPacketStream::pair().unwrap();
    let mut cfg = CompositorConfig::headless(64, 64);
    cfg.kms_direct_scanout = true;
    let mut comp = HeadlessCompositor::new(cfg, None, Some(ctrl_comp)).unwrap();
    let mut broker = PolicyBroker::new(None, Some(ctrl_broker), PolicyConfig::default()).unwrap();

    let (b_srv, b_cli) = aether_wire::SeqPacketStream::pair().unwrap();
    let (c_srv, c_cli) = aether_wire::SeqPacketStream::pair().unwrap();
    broker.add_client_stream(b_srv).unwrap();
    comp.add_client_stream(c_srv).unwrap();

    let mut bc = BrokerClient::from_stream(b_cli);
    let mut cc = CompositorClient::from_stream(c_cli);

    let th = thread::spawn(move || {
        let (_, tok) = bc.authenticate().unwrap();
        let (_, _, sc_tok) = bc
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Floating,
                },
                0,
            )
            .unwrap();
        let (_, _, lay_tok) = bc
            .request_capability(CapabilityScope::LayoutControl, 0)
            .unwrap();
        thread::sleep(Duration::from_millis(20));
        cc.hello(tok).unwrap();
        let sc_h = cc.activate_capability(sc_tok).unwrap();
        let lay_h = cc.activate_capability(lay_tok).unwrap();

        let (game_h, game_sid) = cc.create_surface(sc_h, Stratum::Normal).unwrap();
        let (bar_h, _bar_sid) = cc.create_surface(sc_h, Stratum::Floating).unwrap();

        cc.set_layout(
            lay_h,
            game_sid,
            Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            false,
        )
        .unwrap();

        let game_shm = solid_shm_buffer(64, 64, 0xFF33_CC66).unwrap();
        let rel_fence = SyncFence::create().unwrap();
        cc.commit_surface(CommitParams {
            surface_handle: game_h,
            width: 64,
            height: 64,
            stride: 64 * 4,
            pos_x: 0,
            pos_y: 0,
            damage: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&game_shm),
            acquire_fence: None,
            release_fence: Some(&rel_fence),
        })
        .unwrap();

        // Hide status bar off-screen above display (y = -16, height = 16).
        let bar_shm = solid_shm_buffer(64, 16, 0xFF11_2233).unwrap();
        cc.commit_surface(CommitParams {
            surface_handle: bar_h,
            width: 64,
            height: 16,
            stride: 64 * 4,
            pos_x: 0,
            pos_y: -16,
            damage: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 16,
            },
            clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&bar_shm),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();

        (bc, cc, bar_h, bar_shm, rel_fence)
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while !th.is_finished() && Instant::now() < deadline {
        let _ = broker.poll_once();
        let _ = comp.poll_once();
        thread::sleep(Duration::from_millis(2));
    }
    assert!(th.is_finished(), "client setup thread timed out");
    let (_bc, _cc, _bar_h, _bar_shm, rel_fence) = th.join().unwrap();
    let _ = broker.poll_once();
    let _ = comp.poll_once();
    comp.step_frame();

    let cand = comp
        .direct_scanout_candidate()
        .expect("fullscreen 1:1 surface with off-screen bar must be eligible for direct KMS scanout");
    assert_eq!((cand.width, cand.height), (64, 64));
    assert_eq!(cand.stride, 64 * 4);
    // Direct scanout must NOT prematurely release the client buffer before CRTC retirement.
    assert!(!rel_fence.is_signaled().unwrap());

    // Fallback composition must materialize exact surface pixels and release the fence.
    comp.fallback_composite_framebuffer();
    assert!(comp.direct_scanout_candidate().is_none());
    assert!(rel_fence.is_signaled().unwrap());
    assert_eq!(comp.pixel(32, 32), 0xFF33_CC66);
}

#[test]
fn wp_viewporter_scales_buffer_and_xdg_output_reports_logical_4k() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-vp-xout-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "3840",
            "--height",
            "2160",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    let mut bc = BrokerClient::connect(&broker_sock).unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, cap_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 600)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    cc.hello(tok).unwrap();
    let cap_h = cc.activate_capability(cap_tok).unwrap();

    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_SHM, "wl_shm", 1, 4),
        (GLOBAL_WL_OUTPUT, "wl_output", 4, 5),
        (GLOBAL_WP_VIEWPORTER, "wp_viewporter", 1, 6),
        (GLOBAL_ZXDG_OUTPUT_MANAGER, "zxdg_output_manager_v1", 3, 7),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 14),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    // Request zxdg_output_v1(id=8) for wl_output(5).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 8);
    wl_put_u32(&mut b, 5);
    wl.send_bytes(&wl_encode_msg(7, 1, &b), &[]).unwrap();

    // Create wl_surface(9) with xdg_toplevel role, wp_viewport(10), set_destination(100, 80) -> physical 200x160 on 4K!
    let mut b = Vec::new();
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 15);
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(14, 2, &b), &[]).unwrap(); // get_xdg_surface(15, 9)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 16);
    wl.send_bytes(&wl_encode_msg(15, 1, &b), &[]).unwrap(); // get_toplevel(16)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 10);
    wl_put_u32(&mut b, 9);
    wl.send_bytes(&wl_encode_msg(6, 1, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_i32(&mut b, 100);
    wl_put_i32(&mut b, 80);
    wl.send_bytes(&wl_encode_msg(10, 2, &b), &[]).unwrap();

    // Attach 20x20 orange buffer and commit -> must stretch to 200x160 physical pixels.
    let shm = solid_shm_buffer(20, 20, 0xFFFF_8800).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 11);
    wl_put_i32(&mut b, (20 * 20 * 4) as i32);
    wl.send_bytes(&wl_encode_msg(4, 0, &b), &[shm.as_fd()])
        .unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 12);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 20);
    wl_put_i32(&mut b, 20);
    wl_put_i32(&mut b, 20 * 4);
    wl_put_u32(&mut b, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(11, 0, &b), &[]).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 12);
    wl_put_i32(&mut b, 0);
    wl_put_i32(&mut b, 0);
    wl.send_bytes(&wl_encode_msg(9, 1, &b), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(9, 6, &[]), &[]).unwrap();

    // Sync barrier(13).
    let mut b = Vec::new();
    wl_put_u32(&mut b, 13);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &b), &[])
        .unwrap();

    wl.set_nonblocking(true).unwrap();
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut logical_size = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut synced = false;
    while Instant::now() < deadline && !synced {
        if let Ok(n) = wl.recv_bytes(&mut tmp, &mut fds) {
            if n > 0 {
                rx.extend_from_slice(&tmp[..n]);
            }
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            if oid == 8 && op == 1 && sz >= 16 {
                let lw = i32::from_le_bytes(rx[8..12].try_into().unwrap());
                let lh = i32::from_le_bytes(rx[12..16].try_into().unwrap());
                logical_size = Some((lw, lh));
            }
            if oid == 13 && op == 0 {
                synced = true;
            }
            rx.drain(..sz);
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(logical_size, Some((1920, 1080)));

    // Verify wp_viewport destination stretched 20x20 buffer to 200x160 physical (pixel (180,140) lit, (210,170) clear).
    let px_deadline = Instant::now() + Duration::from_secs(2);
    let mut stretched_ok = false;
    while Instant::now() < px_deadline {
        if let Ok(Some(frame)) = cc.poll_capture(cap_h) {
            if frame.pixel(180, 140).unwrap() == 0xFFFF_8800
                && frame.pixel(210, 170).unwrap() != 0xFFFF_8800
            {
                stretched_ok = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(stretched_ok, "wp_viewport::set_destination did not scale buffer to physical bounds");

    drop(wl);
    drop(cc);
    drop(bc);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_bridge_wl_scale_1_reports_native_4k_logical_size() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-scale1-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "3840",
            "--height",
            "2160",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = Command::new(env!("CARGO_BIN_EXE_aether-wayland-bridge"))
        .args([
            "--wayland-socket",
            wl_sock.to_str().unwrap(),
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--wl-scale",
            "1",
        ])
        .spawn()
        .expect("spawn wayland-bridge");
    wait_for_socket(&wl_sock, Duration::from_secs(2));

    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    for (name, iface, ver, id) in [
        (GLOBAL_WL_OUTPUT, "wl_output", 4u32, 3u32),
        (GLOBAL_ZXDG_OUTPUT_MANAGER, "zxdg_output_manager_v1", 3, 4),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    let mut b = Vec::new();
    wl_put_u32(&mut b, 5);
    wl_put_u32(&mut b, 3);
    wl.send_bytes(&wl_encode_msg(4, 1, &b), &[]).unwrap();

    let mut b = Vec::new();
    wl_put_u32(&mut b, 6);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &b), &[])
        .unwrap();

    wl.set_nonblocking(true).unwrap();
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut out_scale = None;
    let mut logical_size = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut synced = false;
    while Instant::now() < deadline && !synced {
        if let Ok(n) = wl.recv_bytes(&mut tmp, &mut fds) {
            if n > 0 {
                rx.extend_from_slice(&tmp[..n]);
            }
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            if oid == 3 && op == 3 && sz >= 12 {
                out_scale = Some(i32::from_le_bytes(rx[8..12].try_into().unwrap()));
            }
            if oid == 5 && op == 1 && sz >= 16 {
                let lw = i32::from_le_bytes(rx[8..12].try_into().unwrap());
                let lh = i32::from_le_bytes(rx[12..16].try_into().unwrap());
                logical_size = Some((lw, lh));
            }
            if oid == 6 && op == 0 {
                synced = true;
            }
            rx.drain(..sz);
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(out_scale, Some(1));
    assert_eq!(logical_size, Some((3840, 2160)));

    drop(wl);
    for child in [&bridge, &broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(bridge.wait().unwrap().success());
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rootless_xwayland_shell_pairs_managed_and_override_redirect_windows_with_xwm() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-rootless-xwm-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "800",
            "--height",
            "600",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bridge = WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock).unwrap();
    let (wm_sock, mock_x11_srv) = UnixStreamFd::pair().unwrap();
    mock_x11_srv.set_nonblocking(true).unwrap();
    bridge.attach_xwm_stream(wm_sock).unwrap();

    let mut bc = BrokerClient::connect(&broker_sock).unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, lay_tok) = bc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .unwrap();
    let (_, _, cap_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 600)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    cc.hello(tok).unwrap();
    let lay_h = cc.activate_capability(lay_tok).unwrap();
    let cap_h = cc.activate_capability(cap_tok).unwrap();

    // Complete X11 setup + Composite + 15 InternAtom replies on mock Xwayland server.
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut x11_rx = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while x11_rx.len() < 12 && Instant::now() < deadline {
        bridge.poll_once().unwrap();
        if let Ok(n) = mock_x11_srv.recv_bytes(&mut tmp, &mut fds) {
            x11_rx.extend_from_slice(&tmp[..n]);
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(&x11_rx[..4], &[b'l', 0, 11, 0]);
    x11_rx.clear();

    let mut setup_rep = vec![0u8; 80];
    setup_rep[0] = 1;
    setup_rep[6..8].copy_from_slice(&18u16.to_le_bytes());
    setup_rep[12..16].copy_from_slice(&0x0020_0000u32.to_le_bytes());
    setup_rep[28] = 1;
    setup_rep[40..44].copy_from_slice(&0x0000_0100u32.to_le_bytes());
    mock_x11_srv.send_bytes(&setup_rep, &[]).unwrap();
    bridge.poll_once().unwrap();

    let mut comp_rep = [0u8; 32];
    comp_rep[0] = 1;
    comp_rep[8] = 1;
    comp_rep[9] = 142;
    mock_x11_srv.send_bytes(&comp_rep, &[]).unwrap();
    for idx in 0..aether_wayland_bridge::xwm::INIT_ATOM_COUNT as u32 {
        let mut rep = [0u8; 32];
        rep[0] = 1;
        rep[8..12].copy_from_slice(&(100 + idx).to_le_bytes());
        mock_x11_srv.send_bytes(&rep, &[]).unwrap();
    }
    bridge.poll_once().unwrap();

    // Connect mock rootless Xwayland Wayland client and bind xwayland_shell_v1.
    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();
    for (name, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_SHM, "wl_shm", 1, 4),
        (GLOBAL_XWAYLAND_SHELL, "xwayland_shell_v1", 1, 5),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, name);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    // Create managed surface(6) with serial=0x100000001 and override-redirect popup(7) with serial=0x100000002.
    for (sid, xws_id, ser_lo, ser_hi, pool_id, buf_id, color) in [
        (6u32, 8u32, 1u32, 1u32, 10u32, 11u32, 0xFF00_CCAAu32),
        (7u32, 9u32, 2u32, 1u32, 12u32, 13u32, 0xFFFF_EE00u32),
    ] {
        let mut b = Vec::new();
        wl_put_u32(&mut b, sid);
        wl.send_bytes(&wl_encode_msg(3, 0, &b), &[]).unwrap();

        let mut b = Vec::new();
        wl_put_u32(&mut b, xws_id);
        wl_put_u32(&mut b, sid);
        wl.send_bytes(&wl_encode_msg(5, 1, &b), &[]).unwrap();

        let mut b = Vec::new();
        wl_put_u32(&mut b, ser_lo);
        wl_put_u32(&mut b, ser_hi);
        wl.send_bytes(&wl_encode_msg(xws_id, 0, &b), &[]).unwrap();

        let shm = solid_shm_buffer(64, 64, color).unwrap();
        let mut b = Vec::new();
        wl_put_u32(&mut b, pool_id);
        wl_put_i32(&mut b, (64 * 64 * 4) as i32);
        wl.send_bytes(&wl_encode_msg(4, 0, &b), &[shm.as_fd()])
            .unwrap();

        let mut b = Vec::new();
        wl_put_u32(&mut b, buf_id);
        wl_put_i32(&mut b, 0);
        wl_put_i32(&mut b, 64);
        wl_put_i32(&mut b, 64);
        wl_put_i32(&mut b, 64 * 4);
        wl_put_u32(&mut b, WL_SHM_FORMAT_ARGB8888);
        wl.send_bytes(&wl_encode_msg(pool_id, 0, &b), &[]).unwrap();

        let mut b = Vec::new();
        wl_put_u32(&mut b, buf_id);
        wl_put_i32(&mut b, 0);
        wl_put_i32(&mut b, 0);
        wl.send_bytes(&wl_encode_msg(sid, 1, &b), &[]).unwrap();
        wl.send_bytes(&wl_encode_msg(sid, 6, &[]), &[]).unwrap();
    }

    // Send X11 CreateNotify + WL_SURFACE_SERIAL (atom 104) for managed 0x5001 and popup 0x5002 at (120, 80).
    for (win, x, y, or_flag, ser_lo, ser_hi) in [
        (0x5001u32, 0i16, 0i16, 0u8, 1u32, 1u32),
        (0x5002u32, 120i16, 80i16, 1u8, 2u32, 1u32),
    ] {
        let mut cr = [0u8; 32];
        cr[0] = 16; // CreateNotify
        cr[8..12].copy_from_slice(&win.to_le_bytes());
        cr[12..14].copy_from_slice(&x.to_le_bytes());
        cr[14..16].copy_from_slice(&y.to_le_bytes());
        cr[16..18].copy_from_slice(&64u16.to_le_bytes());
        cr[18..20].copy_from_slice(&64u16.to_le_bytes());
        cr[22] = or_flag;
        mock_x11_srv.send_bytes(&cr, &[]).unwrap();

        let mut cm = [0u8; 32];
        cm[0] = 33; // ClientMessage
        cm[1] = 32;
        cm[4..8].copy_from_slice(&win.to_le_bytes());
        cm[8..12].copy_from_slice(&104u32.to_le_bytes()); // WL_SURFACE_SERIAL
        cm[12..16].copy_from_slice(&ser_lo.to_le_bytes());
        cm[16..20].copy_from_slice(&ser_hi.to_le_bytes());
        mock_x11_srv.send_bytes(&cm, &[]).unwrap();
    }

    // Pump bridge until both surfaces are created on compositor (Normal + Floating).
    let mut managed_sid = None;
    let mut floating_sid = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && (managed_sid.is_none() || floating_sid.is_none()) {
        bridge.poll_once().unwrap();
        if let Ok(surfs) = cc.list_surfaces(lay_h) {
            for s in surfs {
                if s.stratum == Stratum::Normal {
                    managed_sid = Some(s.surface_id);
                } else if s.stratum == Stratum::Floating {
                    floating_sid = Some(s.surface_id);
                }
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    let managed_sid = managed_sid.expect("managed X11 window must map to Stratum::Normal");
    assert!(
        floating_sid.is_some(),
        "override-redirect X11 popup must map to Stratum::Floating"
    );

    // Drain prior X11 init bytes, then tile the managed X11 window and confirm ConfigureWindow arrives!
    while mock_x11_srv.recv_bytes(&mut tmp, &mut fds).unwrap_or(0) > 0 {}
    let tile = Rect {
        x: 20,
        y: 40,
        width: 500,
        height: 400,
    };
    cc.set_layout(lay_h, managed_sid, tile, false).unwrap();

    let mut cfg_seen = false;
    let mut popup_visible = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && (!cfg_seen || !popup_visible) {
        bridge.poll_once().unwrap();
        if let Ok(n) = mock_x11_srv.recv_bytes(&mut tmp, &mut fds) {
            x11_rx.extend_from_slice(&tmp[..n]);
            // Look for ConfigureWindow (opcode 12) targeting 0x5001 with width=500, height=400.
            let needle = 0x5001u32.to_le_bytes();
            let w_bytes = 500u32.to_le_bytes();
            let h_bytes = 400u32.to_le_bytes();
            if x11_rx.windows(4).any(|w| w == needle)
                && x11_rx.windows(4).any(|w| w == w_bytes)
                && x11_rx.windows(4).any(|w| w == h_bytes)
            {
                cfg_seen = true;
            }
        }
        if let Ok(Some(frame)) = cc.poll_capture(cap_h) {
            if frame.pixel(130, 90).unwrap() == 0xFFFF_EE00 {
                popup_visible = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cfg_seen,
        "tiling managed X11 surface must emit X11 ConfigureWindow with exact tile dimensions"
    );
    assert!(
        popup_visible,
        "override-redirect Floating X11 popup must render at exact X11 (120, 80) position"
    );

    drop(wl);
    drop(bridge);
    drop(cc);
    drop(bc);
    for child in [&broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_server_id_dmabuf_create_and_terminal_protocols() {
    use std::io::Write;

    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wl-term-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");
    let trusted_sock = dir.join("trusted.sock");
    let wl_sock = dir.join("wayland-0");

    let mut comp = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "320",
            "--height",
            "240",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn compositord");
    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--trusted-socket",
            trusted_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn brokerd");
    wait_for_socket(&broker_sock, Duration::from_secs(2));
    wait_for_socket(&trusted_sock, Duration::from_secs(2));

    let mut bc = BrokerClient::connect(&trusted_sock).unwrap();
    let (_, tok) = bc.authenticate().unwrap();
    let (_, _, cap_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 300)
        .unwrap();
    let mut cc = CompositorClient::connect(&comp_sock).unwrap();
    cc.hello(tok).unwrap();
    let cap_h = cc.activate_capability(cap_tok).unwrap();

    let mut bridge = WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock).unwrap();

    let wl1 = UnixStreamFd::connect(&wl_sock).unwrap();
    wl1.set_nonblocking(true).unwrap();

    // Client A binds registry and terminal globals.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 2);
    wl1.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &a), &[])
        .unwrap();
    for (global, iface, ver, new_id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_SEAT, "wl_seat", 5, 4),
        (GLOBAL_ZWP_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 4, 5),
        (
            GLOBAL_WP_FRACTIONAL_SCALE_MANAGER,
            "wp_fractional_scale_manager_v1",
            1,
            6,
        ),
        (
            GLOBAL_WP_CURSOR_SHAPE_MANAGER,
            "wp_cursor_shape_manager_v1",
            1,
            7,
        ),
        (GLOBAL_XDG_ACTIVATION, "xdg_activation_v1", 1, 8),
        (
            GLOBAL_ZWP_PRIMARY_SELECTION_MANAGER,
            "zwp_primary_selection_device_manager_v1",
            1,
            9,
        ),
        (
            GLOBAL_XDG_TOPLEVEL_ICON_MANAGER,
            "xdg_toplevel_icon_manager_v1",
            1,
            10,
        ),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 11),
    ] {
        let mut b = Vec::new();
        wl_put_u32(&mut b, global);
        wl_put_str(&mut b, iface);
        wl_put_u32(&mut b, ver);
        wl_put_u32(&mut b, new_id);
        wl1.send_bytes(&wl_encode_msg(2, 0, &b), &[]).unwrap();
    }

    // 1. Failed zwp_linux_buffer_params_v1::create(params=20, 0x0) must emit failed() and NOT consume WL_SERVER_ID_START.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 20);
    wl1.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl_put_u32(&mut a, fourcc::ARGB8888);
    wl_put_u32(&mut a, 0);
    wl1.send_bytes(&wl_encode_msg(20, 2, &a), &[]).unwrap();

    // 2. Valid zwp_linux_buffer_params_v1::create(params=21) with ABGR8888 (R=0x11, G=0x22, B=0x33, A=0xFF) -> ARGB8888 0xFF11_2233!
    let abgr_shm = ShmMemfd::create(64 * 64 * 4).unwrap();
    {
        let mut map = abgr_shm.map_mut().unwrap();
        for px in map.as_mut_slice().chunks_exact_mut(4) {
            px.copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]); // ABGR8888 little-endian: R, G, B, A
        }
    }
    let mut a = Vec::new();
    wl_put_u32(&mut a, 21);
    wl1.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 0); // plane_idx
    wl_put_u32(&mut a, 0); // offset
    wl_put_u32(&mut a, 64 * 4); // stride
    wl_put_u32(&mut a, 0); // mod_hi (LINEAR)
    wl_put_u32(&mut a, 0); // mod_lo
    wl1.send_bytes(&wl_encode_msg(21, 1, &a), &[abgr_shm.as_fd()])
        .unwrap();
    let mut a = Vec::new();
    wl_put_i32(&mut a, 64);
    wl_put_i32(&mut a, 64);
    wl_put_u32(&mut a, fourcc::ABGR8888);
    wl_put_u32(&mut a, 0);
    wl1.send_bytes(&wl_encode_msg(21, 2, &a), &[]).unwrap();

    // Create surface(30), xdg_surface(31), xdg_toplevel(32), attach WL_SERVER_ID_START, commit.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 30);
    wl1.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 31);
    wl_put_u32(&mut a, 30);
    wl1.send_bytes(&wl_encode_msg(11, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 32);
    wl1.send_bytes(&wl_encode_msg(31, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, WL_SERVER_ID_START);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl1.send_bytes(&wl_encode_msg(30, 1, &a), &[]).unwrap();
    wl1.send_bytes(&wl_encode_msg(30, 6, &[]), &[]).unwrap();

    // 3. Exercise fractional_scale(50), cursor_shape(51,52), xdg_activation(53), toplevel_icon(54).
    let mut a = Vec::new();
    wl_put_u32(&mut a, 50);
    wl_put_u32(&mut a, 30);
    wl1.send_bytes(&wl_encode_msg(6, 1, &a), &[]).unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 51);
    wl1.send_bytes(&wl_encode_msg(4, 0, &a), &[]).unwrap(); // wl_seat::get_pointer(51)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 52);
    wl_put_u32(&mut a, 51);
    wl1.send_bytes(&wl_encode_msg(7, 1, &a), &[]).unwrap(); // get_pointer(52, 51)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 1);
    wl_put_u32(&mut a, 9); // text shape
    wl1.send_bytes(&wl_encode_msg(52, 1, &a), &[]).unwrap(); // set_shape
    wl1.send_bytes(&wl_encode_msg(52, 0, &[]), &[]).unwrap(); // destroy

    let mut a = Vec::new();
    wl_put_u32(&mut a, 53);
    wl1.send_bytes(&wl_encode_msg(8, 1, &a), &[]).unwrap(); // get_activation_token(53)
    wl1.send_bytes(&wl_encode_msg(53, 3, &[]), &[]).unwrap(); // commit -> done(token)

    let mut a = Vec::new();
    wl_put_u32(&mut a, 54);
    wl1.send_bytes(&wl_encode_msg(10, 1, &a), &[]).unwrap(); // create_icon(54)
    wl1.send_bytes(&wl_encode_msg(54, 0, &[]), &[]).unwrap(); // destroy

    // Destroy server-allocated wl_buffer(WL_SERVER_ID_START), then create another buffer(params=22) -> must reuse WL_SERVER_ID_START without delete_id!
    wl1.send_bytes(&wl_encode_msg(WL_SERVER_ID_START, 0, &[]), &[])
        .unwrap();
    let abgr_shm2 = ShmMemfd::create(64 * 64 * 4).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 22);
    wl1.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 0);
    wl_put_u32(&mut a, 0);
    wl_put_u32(&mut a, 64 * 4);
    wl_put_u32(&mut a, 0);
    wl_put_u32(&mut a, 0);
    wl1.send_bytes(&wl_encode_msg(22, 1, &a), &[abgr_shm2.as_fd()])
        .unwrap();
    let mut a = Vec::new();
    wl_put_i32(&mut a, 64);
    wl_put_i32(&mut a, 64);
    wl_put_u32(&mut a, fourcc::XBGR8888);
    wl_put_u32(&mut a, 0);
    wl1.send_bytes(&wl_encode_msg(22, 2, &a), &[]).unwrap();

    // Sync barrier(40)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 40);
    wl1.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &a), &[])
        .unwrap();

    let mut sync_del_args = Vec::new();
    wl_put_u32(&mut sync_del_args, 40);
    let sync40_marker = wl_encode_msg(WL_DISPLAY_ID, 1, &sync_del_args);

    let mut rx1 = Vec::new();
    let mut fds1 = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds_chunk = Vec::new();
    let mut abgr_pixel_ok = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl1.recv_bytes(&mut tmp, &mut fds_chunk) {
            if n > 0 {
                rx1.extend_from_slice(&tmp[..n]);
                fds1.extend(fds_chunk.drain(..));
            }
        }
        if let Ok(Some(frame)) = cc.poll_capture(cap_h) {
            if frame.pixel(10, 10).unwrap() == 0xFF11_2233 {
                abgr_pixel_ok = true;
            }
        }
        if abgr_pixel_ok && rx1.windows(sync40_marker.len()).any(|w| w == sync40_marker.as_slice()) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    assert!(abgr_pixel_ok, "ABGR8888 DMA-BUF must swap R/B to canonical ARGB8888 0xFF112233");

    // Verify params(20)::failed()
    let expected_failed = wl_encode_msg(20, 1, &[]);
    assert!(
        rx1.windows(expected_failed.len())
            .any(|w| w == expected_failed.as_slice()),
        "invalid dmabuf params must emit failed()"
    );
    // Verify params(21)::created(WL_SERVER_ID_START)
    let mut created_args = Vec::new();
    wl_put_u32(&mut created_args, WL_SERVER_ID_START);
    let expected_created1 = wl_encode_msg(21, 0, &created_args);
    assert!(
        rx1.windows(expected_created1.len())
            .any(|w| w == expected_created1.as_slice()),
        "first valid dmabuf create must allocate WL_SERVER_ID_START (0xFF000000)"
    );
    // Verify wl_display::delete_id(WL_SERVER_ID_START) was NEVER emitted.
    let mut bad_del_args = Vec::new();
    wl_put_u32(&mut bad_del_args, WL_SERVER_ID_START);
    let forbidden_del = wl_encode_msg(WL_DISPLAY_ID, 1, &bad_del_args);
    assert!(
        !rx1.windows(forbidden_del.len())
            .any(|w| w == forbidden_del.as_slice()),
        "server-allocated IDs must never receive wl_display::delete_id"
    );
    // Verify params(22)::created(WL_SERVER_ID_START) recycled destroyed server ID.
    let expected_created2 = wl_encode_msg(22, 0, &created_args);
    assert!(
        rx1.windows(expected_created2.len())
            .any(|w| w == expected_created2.as_slice()),
        "destroyed server-allocated wl_buffer ID must be recycled"
    );
    // Verify wp_fractional_scale_v1(50)::preferred_scale(120)
    let mut fs_args = Vec::new();
    wl_put_u32(&mut fs_args, 120);
    let expected_fs = wl_encode_msg(50, 0, &fs_args);
    assert!(
        rx1.windows(expected_fs.len())
            .any(|w| w == expected_fs.as_slice()),
        "wp_fractional_scale_v1 must emit preferred_scale(120)"
    );
    // Verify xdg_toplevel_icon_manager_v1(10)::done()
    let expected_icon_done = wl_encode_msg(10, 1, &[]);
    assert!(
        rx1.windows(expected_icon_done.len())
            .any(|w| w == expected_icon_done.as_slice()),
        "xdg_toplevel_icon_manager_v1 must emit done() on bind"
    );
    // Verify xdg_activation_token_v1(53)::done("aether-act-...")
    assert!(
        rx1.windows(b"aether-act-".len()).any(|w| w == b"aether-act-"),
        "xdg_activation_token_v1::commit must emit done(token)"
    );

    // 4. Cross-client zwp_primary_selection_device_manager_v1 pipe transfer (Client A -> Client B).
    let mut a = Vec::new();
    wl_put_u32(&mut a, 60);
    wl1.send_bytes(&wl_encode_msg(9, 0, &a), &[]).unwrap(); // create_source(60)
    let mut a = Vec::new();
    wl_put_str(&mut a, "text/plain;charset=utf-8");
    wl1.send_bytes(&wl_encode_msg(60, 0, &a), &[]).unwrap(); // offer(mime)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 61);
    wl_put_u32(&mut a, 4);
    wl1.send_bytes(&wl_encode_msg(9, 1, &a), &[]).unwrap(); // get_device(61, seat=4)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 60);
    wl_put_u32(&mut a, 1);
    wl1.send_bytes(&wl_encode_msg(61, 0, &a), &[]).unwrap(); // set_selection(60, 1)

    for _ in 0..10 {
        bridge.poll_once().unwrap();
        thread::sleep(Duration::from_millis(5));
    }

    let wl2 = UnixStreamFd::connect(&wl_sock).unwrap();
    wl2.set_nonblocking(true).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 2);
    wl2.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &a), &[])
        .unwrap();
    for (global, iface, ver, new_id) in [
        (GLOBAL_WL_SEAT, "wl_seat", 5u32, 4u32),
        (
            GLOBAL_ZWP_PRIMARY_SELECTION_MANAGER,
            "zwp_primary_selection_device_manager_v1",
            1,
            5,
        ),
    ] {
        let mut b = Vec::new();
        wl_put_u32(&mut b, global);
        wl_put_str(&mut b, iface);
        wl_put_u32(&mut b, ver);
        wl_put_u32(&mut b, new_id);
        wl2.send_bytes(&wl_encode_msg(2, 0, &b), &[]).unwrap();
    }
    let mut a = Vec::new();
    wl_put_u32(&mut a, 6);
    wl_put_u32(&mut a, 4);
    wl2.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap(); // get_device(6, seat=4) -> emits data_offer(WL_SERVER_ID_START) + selection

    let mut sel_args = Vec::new();
    wl_put_u32(&mut sel_args, WL_SERVER_ID_START);
    let expected_prim_sel = wl_encode_msg(6, 1, &sel_args);

    let mut rx2 = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl2.recv_bytes(&mut tmp, &mut fds_chunk) {
            if n > 0 {
                rx2.extend_from_slice(&tmp[..n]);
                fds_chunk.clear();
            }
        }
        if rx2
            .windows(expected_prim_sel.len())
            .any(|w| w == expected_prim_sel.as_slice())
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        rx2.windows(expected_prim_sel.len())
            .any(|w| w == expected_prim_sel.as_slice()),
        "Client B must receive zwp_primary_selection_device_v1::selection(WL_SERVER_ID_START)"
    );

    // Client B requests primary selection transfer over a socket pair; Client A receives the fd and writes text.
    let (pipe_r, pipe_w) = UnixStreamFd::pair().unwrap();
    let mut rargs = Vec::new();
    wl_put_str(&mut rargs, "text/plain;charset=utf-8");
    wl2.send_bytes(
        &wl_encode_msg(WL_SERVER_ID_START, 0, &rargs),
        &[pipe_w.as_fd()],
    )
    .unwrap();
    drop(pipe_w);

    fds1.clear();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && fds1.is_empty() {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl1.recv_bytes(&mut tmp, &mut fds_chunk) {
            if n > 0 {
                fds1.extend(fds_chunk.drain(..));
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!fds1.is_empty(), "Client A must receive primary selection send fd");
    {
        let mut f = std::fs::File::from(fds1.remove(0));
        f.write_all(b"hello-primary-paste").unwrap();
    }
    let mut got = Vec::new();
    let mut rbuf = [0u8; 64];
    let mut rfds = Vec::new();
    while let Ok(n) = pipe_r.recv_bytes(&mut rbuf, &mut rfds) {
        if n == 0 {
            break;
        }
        got.extend_from_slice(&rbuf[..n]);
    }
    assert_eq!(got, b"hello-primary-paste");

    drop(wl2);
    drop(wl1);
    drop(bridge);
    drop(cc);
    drop(bc);
    for child in [&broker, &comp] {
        send_sigterm(child.id()).unwrap();
    }
    assert!(broker.wait().unwrap().success());
    assert!(comp.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_color_manager_v1_hdr10_metadata_and_10bit_dmabuf() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-hdr-cm-e2e-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let broker_sock = dir.join("broker.sock");
    let wl_sock = dir.join("wayland-0");

    let (comp_ctrl, broker_ctrl) = SeqPacketStream::pair().unwrap();
    let comp_listener = SeqPacketListener::bind(&comp_sock).unwrap();
    let broker_listener = SeqPacketListener::bind(&broker_sock).unwrap();

    let mut cfg = CompositorConfig::headless(320, 240);
    cfg.gpu_direct_kms = true;
    let mut comp = HeadlessCompositor::new(cfg, Some(comp_listener), Some(comp_ctrl)).unwrap();
    let mut broker = PolicyBroker::new(
        Some(broker_listener),
        Some(broker_ctrl),
        PolicyConfig::default(),
    )
    .unwrap();

    // Run broker + compositor on a background pump thread while WaylandBridgeServer runs here.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = std::sync::Arc::clone(&stop);
    let (hdr_tx, hdr_rx) = std::sync::mpsc::channel::<(bool, u32, Option<(ColorSpace, u32)>)>();
    let bg = thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = broker.poll_once();
            let _ = comp.poll_once();
            let _ = comp.step_frame();
            let (any_hdr, peak) = comp.visible_hdr_state();
            let first_layer = comp.gpu_direct_scene().and_then(|(_, layers, _)| {
                layers.first().map(|l| {
                    let fmt = match &l.source {
                        aether_gpu::GpuLayerSource::DmaBuf { desc, .. } => desc.fourcc,
                        _ => 0,
                    };
                    (l.color.color_space, fmt)
                })
            });
            let _ = hdr_tx.send((any_hdr, peak, first_layer));
            thread::sleep(Duration::from_millis(2));
        }
    });

    let mut bridge = WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock).unwrap();

    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    wl.set_nonblocking(true).unwrap();

    // wl_display::get_registry(2)
    let mut b = Vec::new();
    wl_put_u32(&mut b, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &b), &[])
        .unwrap();

    // Bind wl_compositor(3), wl_output(4), zwp_linux_dmabuf_v1(5), wp_color_manager_v1(6).
    for (global, iface, ver, id) in [
        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32, 3u32),
        (GLOBAL_WL_OUTPUT, "wl_output", 4u32, 4u32),
        (GLOBAL_ZWP_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 4u32, 5u32),
        (GLOBAL_WP_COLOR_MANAGER, "wp_color_manager_v1", 1u32, 6u32),
        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2u32, 17u32),
    ] {
        let mut args = Vec::new();
        wl_put_u32(&mut args, global);
        wl_put_str(&mut args, iface);
        wl_put_u32(&mut args, ver);
        wl_put_u32(&mut args, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &args), &[]).unwrap();
    }

    // Query output HDR image description + info:
    // wp_color_manager_v1::get_output(7, output=4)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 7);
    wl_put_u32(&mut a, 4);
    wl.send_bytes(&wl_encode_msg(6, 1, &a), &[]).unwrap();
    // wp_color_management_output_v1::get_image_description(8)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 8);
    wl.send_bytes(&wl_encode_msg(7, 1, &a), &[]).unwrap();
    // wp_image_description_v1::get_information(9)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 9);
    wl.send_bytes(&wl_encode_msg(8, 1, &a), &[]).unwrap();

    // Create surface(10) with xdg_toplevel role, color_management_surface(11), parametric creator(12) -> 1200-nit BT.2020 PQ desc(13).
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 18);
    wl_put_u32(&mut a, 10);
    wl.send_bytes(&wl_encode_msg(17, 2, &a), &[]).unwrap(); // get_xdg_surface(18, 10)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 19);
    wl.send_bytes(&wl_encode_msg(18, 1, &a), &[]).unwrap(); // get_toplevel(19)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 11);
    wl_put_u32(&mut a, 10);
    wl.send_bytes(&wl_encode_msg(6, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 12);
    wl.send_bytes(&wl_encode_msg(6, 5, &a), &[]).unwrap(); // create_parametric_creator(12)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 11); // st2084_pq
    wl.send_bytes(&wl_encode_msg(12, 1, &a), &[]).unwrap(); // set_tf_named
    let mut a = Vec::new();
    wl_put_u32(&mut a, 6); // bt2020
    wl.send_bytes(&wl_encode_msg(12, 3, &a), &[]).unwrap(); // set_primaries_named
    let mut a = Vec::new();
    wl_put_u32(&mut a, 50); // 0.005 nits
    wl_put_u32(&mut a, 1200); // 1200 nits mastering peak
    wl.send_bytes(&wl_encode_msg(12, 7, &a), &[]).unwrap(); // set_mastering_luminance
    let mut a = Vec::new();
    wl_put_u32(&mut a, 13);
    wl.send_bytes(&wl_encode_msg(12, 0, &a), &[]).unwrap(); // create(13)
    // set_image_description(13, intent=0)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 13);
    wl_put_u32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(11, 1, &a), &[]).unwrap();

    // Commit a 10-bit ABGR2101010 tiled DMA-BUF via zwp_linux_dmabuf_v1::create_params(14) -> create_immed(15).
    const TILED_MOD: u64 = 0x0300_0000_0060_6014;
    let dma_shm = ShmMemfd::create(64 * 64 * 4).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 14);
    wl.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap(); // create_params(14)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 0); // plane_idx
    wl_put_u32(&mut a, 0); // offset
    wl_put_u32(&mut a, 64 * 4); // stride
    wl_put_u32(&mut a, (TILED_MOD >> 32) as u32);
    wl_put_u32(&mut a, TILED_MOD as u32);
    wl.send_bytes(&wl_encode_msg(14, 1, &a), &[dma_shm.as_fd()])
        .unwrap(); // add
    let mut a = Vec::new();
    wl_put_u32(&mut a, 15); // buffer_id
    wl_put_i32(&mut a, 64);
    wl_put_i32(&mut a, 64);
    wl_put_u32(&mut a, fourcc::ABGR2101010);
    wl_put_u32(&mut a, 0); // flags
    wl.send_bytes(&wl_encode_msg(14, 3, &a), &[]).unwrap(); // create_immed(15)
    // wl_surface::attach(15, 0, 0) + commit()
    let mut a = Vec::new();
    wl_put_u32(&mut a, 15);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(10, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(10, 6, &[]), &[]).unwrap();
    // wl_display::sync(16)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 16);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 0, &a), &[])
        .unwrap();

    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut events: Vec<(u32, u16)> = Vec::new();
    let mut seen_hdr = false;
    let mut last_obs = (false, 0u32, None);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl.recv_bytes(&mut tmp, &mut fds) {
            if n > 0 {
                rx.extend_from_slice(&tmp[..n]);
                fds.clear();
            }
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            events.push((oid, op));
            rx.drain(..sz);
        }
        while let Ok((any_hdr, peak, first_layer)) = hdr_rx.try_recv() {
            last_obs = (any_hdr, peak, first_layer);
            if any_hdr
                && peak == 1200
                && first_layer == Some((ColorSpace::Bt2020Pq, fourcc::ABGR2101010))
            {
                seen_hdr = true;
            }
        }
        if seen_hdr && events.iter().any(|&(o, op)| o == 16 && op == 0) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Verify wp_color_manager_v1 capability events, image_description ready, info events, and compositor HDR state.
    assert!(events.contains(&(6, 4)), "wp_color_manager_v1::done expected");
    assert!(events.contains(&(8, 1)), "output image_description::ready expected");
    assert!(events.contains(&(9, 2)), "image_description_info::primaries expected");
    assert!(events.contains(&(9, 3)), "image_description_info::primaries_named expected");
    assert!(events.contains(&(9, 5)), "image_description_info::tf_named expected");
    assert!(events.contains(&(9, 6)), "image_description_info::luminances expected");
    assert!(events.contains(&(9, 7)), "image_description_info::target_primaries expected");
    assert!(events.contains(&(9, 8)), "image_description_info::target_luminance expected");
    assert!(events.contains(&(9, 0)), "image_description_info::done expected");
    assert!(events.contains(&(13, 1)), "parametric image_description::ready expected");
    assert!(
        seen_hdr,
        "compositor must observe Bt2020Pq 1200-nit ABGR2101010 surface from wp_color_manager_v1 (last_obs={last_obs:?})"
    );

    // Unset image description and recommit -> compositor HDR state must drop back to SDR.
    wl.send_bytes(&wl_encode_msg(11, 2, &[]), &[]).unwrap(); // unset_image_description
    let mut a = Vec::new();
    wl_put_u32(&mut a, 15);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(10, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(10, 6, &[]), &[]).unwrap();

    let mut back_to_sdr = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        while let Ok((any_hdr, _, _)) = hdr_rx.try_recv() {
            if !any_hdr {
                back_to_sdr = true;
            }
        }
        if back_to_sdr {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(back_to_sdr, "unset_image_description must return compositor to SDR");

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(wl);
    drop(bridge);
    bg.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_background_commit_preserves_keyboard_focus() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-bg-kbd-focus-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let broker_sock = dir.join("broker.sock");
    let wl_sock = dir.join("wayland-0");

    let (comp_ctrl, broker_ctrl) = SeqPacketStream::pair().unwrap();
    let comp_listener = SeqPacketListener::bind(&comp_sock).unwrap();
    let broker_listener = SeqPacketListener::bind(&broker_sock).unwrap();

    let cfg = CompositorConfig::headless(640, 480);
    let mut comp = HeadlessCompositor::new(cfg, Some(comp_listener), Some(comp_ctrl)).unwrap();
    let mut broker = PolicyBroker::new(
        Some(broker_listener),
        Some(broker_ctrl),
        PolicyConfig::default(),
    )
    .unwrap();

    let (inj_tx, inj_rx) = std::sync::mpsc::channel::<aether_wire::InputEvent>();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = stop.clone();
    let bg = thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = broker.poll_once();
            let _ = comp.poll_once();
            while let Ok(ev) = inj_rx.try_recv() {
                comp.inject_hardware_input(ev);
            }
            if comp.has_pending_commits() || comp.is_dirty() {
                comp.step_frame();
            }
            thread::sleep(Duration::from_millis(2));
        }
    });

    let mut bridge = WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock).unwrap();
    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    wl.set_nonblocking(true).unwrap();

    // Bind wl_registry(2), wl_compositor(3), wl_shm(4), xdg_wm_base(5), wl_seat(6), wl_keyboard(7).
    let mut a = Vec::new();
    wl_put_u32(&mut a, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &a), &[]).unwrap();
    let bind = |name: u32, iface: &str, ver: u32, id: u32| {
        let mut p = Vec::new();
        wl_put_u32(&mut p, name);
        wl_put_str(&mut p, iface);
        wl_put_u32(&mut p, ver);
        wl_put_u32(&mut p, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &p), &[]).unwrap();
    };
    bind(1, "wl_compositor", 4, 3);
    bind(2, "wl_shm", 1, 4);
    bind(3, "xdg_wm_base", 2, 5);
    bind(4, "wl_seat", 5, 6);
    let mut a = Vec::new();
    wl_put_u32(&mut a, 7);
    wl.send_bytes(&wl_encode_msg(6, 1, &a), &[]).unwrap(); // wl_seat::get_keyboard(7)

    // Shared 16x16 ARGB8888 SHM buffer (id=10).
    let shm = ShmMemfd::create(16 * 16 * 4).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 9);
    wl_put_i32(&mut a, (16 * 16 * 4) as i32);
    wl.send_bytes(&wl_encode_msg(4, 0, &a), &[shm.as_fd()])
        .unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 16);
    wl_put_i32(&mut a, 16);
    wl_put_i32(&mut a, 64);
    wl_put_u32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(9, 0, &a), &[]).unwrap();

    // Helper to create and map a managed toplevel (simulating two Xwayland windows in one session).
    let create_toplevel = |surf_id: u32, xdg_id: u32, top_id: u32| {
        let mut p = Vec::new();
        wl_put_u32(&mut p, surf_id);
        wl.send_bytes(&wl_encode_msg(3, 0, &p), &[]).unwrap(); // create_surface
        let mut p = Vec::new();
        wl_put_u32(&mut p, xdg_id);
        wl_put_u32(&mut p, surf_id);
        wl.send_bytes(&wl_encode_msg(5, 2, &p), &[]).unwrap(); // get_xdg_surface
        let mut p = Vec::new();
        wl_put_u32(&mut p, top_id);
        wl.send_bytes(&wl_encode_msg(xdg_id, 1, &p), &[]).unwrap(); // get_toplevel
        let mut p = Vec::new();
        wl_put_u32(&mut p, 10);
        wl_put_i32(&mut p, 0);
        wl_put_i32(&mut p, 0);
        wl.send_bytes(&wl_encode_msg(surf_id, 1, &p), &[]).unwrap(); // attach
        wl.send_bytes(&wl_encode_msg(surf_id, 6, &[]), &[]).unwrap(); // commit
    };

    // Map background window A (surf=20), then foreground window B (surf=30).
    create_toplevel(20, 21, 22);
    for _ in 0..30 {
        bridge.poll_once().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    create_toplevel(30, 31, 32);

    // Wait until compositor focuses surface B (30) and bridge emits wl_keyboard::enter(30).
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut entered_b = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl.recv_bytes(&mut tmp, &mut fds) {
            if n > 0 {
                rx.extend_from_slice(&tmp[..n]);
                fds.clear();
            }
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            if oid == 7 && op == 1 && sz >= 16 {
                let surf = u32::from_le_bytes(rx[12..16].try_into().unwrap());
                if surf == 30 {
                    entered_b = true;
                }
            }
            rx.drain(..sz);
        }
        if entered_b {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(entered_b, "focused surface B (30) must receive wl_keyboard::enter");

    // Hold key W (17) down on B, commit 3 background frames on A (20), then release W.
    inj_tx
        .send(aether_wire::InputEvent::Key {
            keycode: 17,
            modifiers: 0,
            pressed: true,
        })
        .unwrap();
    for _ in 0..3 {
        let mut p = Vec::new();
        wl_put_u32(&mut p, 10);
        wl_put_i32(&mut p, 0);
        wl_put_i32(&mut p, 0);
        wl.send_bytes(&wl_encode_msg(20, 1, &p), &[]).unwrap();
        wl.send_bytes(&wl_encode_msg(20, 6, &[]), &[]).unwrap();
        for _ in 0..10 {
            bridge.poll_once().unwrap();
            thread::sleep(Duration::from_millis(3));
        }
    }
    inj_tx
        .send(aether_wire::InputEvent::Key {
            keycode: 17,
            modifiers: 0,
            pressed: false,
        })
        .unwrap();

    let mut kbd_events: Vec<(u16, Vec<u8>)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl.recv_bytes(&mut tmp, &mut fds) {
            if n > 0 {
                rx.extend_from_slice(&tmp[..n]);
                fds.clear();
            }
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            if oid == 7 {
                kbd_events.push((op, rx[8..sz].to_vec()));
            }
            rx.drain(..sz);
        }
        let saw_release = kbd_events.iter().any(|(op, p)| {
            *op == 3
                && p.len() >= 16
                && u32::from_le_bytes(p[8..12].try_into().unwrap()) == 17
                && u32::from_le_bytes(p[12..16].try_into().unwrap()) == 0
        });
        if saw_release {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let spurious_leave = kbd_events.iter().any(|(op, _)| *op == 2);
    let spurious_enter_a = kbd_events.iter().any(|(op, p)| {
        *op == 1 && p.len() >= 8 && u32::from_le_bytes(p[4..8].try_into().unwrap()) == 20
    });
    let saw_press = kbd_events.iter().any(|(op, p)| {
        *op == 3
            && p.len() >= 16
            && u32::from_le_bytes(p[8..12].try_into().unwrap()) == 17
            && u32::from_le_bytes(p[12..16].try_into().unwrap()) == 1
    });
    let saw_release = kbd_events.iter().any(|(op, p)| {
        *op == 3
            && p.len() >= 16
            && u32::from_le_bytes(p[8..12].try_into().unwrap()) == 17
            && u32::from_le_bytes(p[12..16].try_into().unwrap()) == 0
    });
    assert!(
        !spurious_leave,
        "background surface commit must never trigger wl_keyboard::leave on focused surface"
    );
    assert!(
        !spurious_enter_a,
        "background surface commit must never steal wl_keyboard::enter"
    );
    assert!(saw_press && saw_release, "focused surface must receive press and release cleanly");

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(wl);
    drop(bridge);
    bg.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_xdg_popup_and_roleless_surface_do_not_open_tiles() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-popup-roles-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let broker_sock = dir.join("broker.sock");
    let wl_sock = dir.join("wayland-0");

    let (comp_ctrl, broker_ctrl) = SeqPacketStream::pair().unwrap();
    let comp_listener = SeqPacketListener::bind(&comp_sock).unwrap();
    let broker_listener = SeqPacketListener::bind(&broker_sock).unwrap();

    let cfg = CompositorConfig::headless(1280, 720);
    let mut comp = HeadlessCompositor::new(cfg, Some(comp_listener), Some(comp_ctrl)).unwrap();
    let mut broker = PolicyBroker::new(
        Some(broker_listener),
        Some(broker_ctrl),
        PolicyConfig::default(),
    )
    .unwrap();

    let (snap_tx, snap_rx) = std::sync::mpsc::channel::<Vec<(u64, Option<u64>, i32, i32, u32, u32)>>();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = stop.clone();
    let bg = thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = broker.poll_once();
            let _ = comp.poll_once();
            if comp.has_pending_commits() || comp.is_dirty() {
                comp.step_frame();
            }
            if let Some((_, layers, _)) = comp.gpu_direct_scene() {
                let _ = layers.len();
            }
            let _ = snap_tx.send(Vec::new());
            thread::sleep(Duration::from_millis(2));
        }
    });
    drop(snap_rx);

    let mut bridge = WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock).unwrap();
    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    wl.set_nonblocking(true).unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &a), &[]).unwrap();
    let bind = |name: u32, iface: &str, ver: u32, id: u32| {
        let mut p = Vec::new();
        wl_put_u32(&mut p, name);
        wl_put_str(&mut p, iface);
        wl_put_u32(&mut p, ver);
        wl_put_u32(&mut p, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &p), &[]).unwrap();
    };
    bind(GLOBAL_WL_COMPOSITOR, "wl_compositor", 4, 3);
    bind(GLOBAL_WL_SHM, "wl_shm", 1, 4);
    bind(GLOBAL_XDG_WM_BASE, "xdg_wm_base", 3, 5);
    bind(GLOBAL_WL_SUBCOMPOSITOR, "wl_subcompositor", 1, 6);

    // 32x32 SHM buffer (id=10).
    let shm = solid_shm_buffer(32, 32, 0xFF33_6699).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 9);
    wl_put_i32(&mut a, 32 * 32 * 4);
    wl.send_bytes(&wl_encode_msg(4, 0, &a), &[shm.as_fd()]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 32);
    wl_put_i32(&mut a, 32);
    wl_put_i32(&mut a, 32 * 4);
    wl_put_u32(&mut a, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(9, 0, &a), &[]).unwrap();

    // 1. Roleless cursor/probe surface(20) commits a buffer -> must NOT create any Aether tile.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 20);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(20, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(20, 6, &[]), &[]).unwrap();

    // 2. Hidden GTK dummy toplevel(21) with uncommitted subsurface(24) -> must NOT create a tile.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 21);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 22);
    wl_put_u32(&mut a, 21);
    wl.send_bytes(&wl_encode_msg(5, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 23);
    wl.send_bytes(&wl_encode_msg(22, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 24);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 25);
    wl_put_u32(&mut a, 24);
    wl_put_u32(&mut a, 21);
    wl.send_bytes(&wl_encode_msg(6, 1, &a), &[]).unwrap();

    // 3. Real Firefox main toplevel(30, xdg=31, top=32) commits buffer -> 1 root tile.
    let mut a = Vec::new();
    wl_put_u32(&mut a, 30);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 31);
    wl_put_u32(&mut a, 30);
    wl.send_bytes(&wl_encode_msg(5, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 32);
    wl.send_bytes(&wl_encode_msg(31, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(30, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(30, 6, &[]), &[]).unwrap();

    // 4. Dropdown xdg_popup(42) on xdg_surface(41, wl_surface=40) anchored at (100, 40, 200, 30)
    // with bottom-left anchor(6) + bottom-right gravity(8) + size(180, 120) -> must be child subsurface, not root tile!
    let mut a = Vec::new();
    wl_put_u32(&mut a, 39);
    wl.send_bytes(&wl_encode_msg(5, 1, &a), &[]).unwrap(); // create_positioner(39)
    let mut a = Vec::new();
    wl_put_i32(&mut a, 180);
    wl_put_i32(&mut a, 120);
    wl.send_bytes(&wl_encode_msg(39, 1, &a), &[]).unwrap(); // set_size
    let mut a = Vec::new();
    wl_put_i32(&mut a, 100);
    wl_put_i32(&mut a, 40);
    wl_put_i32(&mut a, 200);
    wl_put_i32(&mut a, 30);
    wl.send_bytes(&wl_encode_msg(39, 2, &a), &[]).unwrap(); // set_anchor_rect
    let mut a = Vec::new();
    wl_put_u32(&mut a, 6); // bottom_left
    wl.send_bytes(&wl_encode_msg(39, 3, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 8); // bottom_right
    wl.send_bytes(&wl_encode_msg(39, 4, &a), &[]).unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 40);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 41);
    wl_put_u32(&mut a, 40);
    wl.send_bytes(&wl_encode_msg(5, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 42);
    wl_put_u32(&mut a, 31); // parent = main xdg_surface(31)
    wl_put_u32(&mut a, 39); // positioner(39)
    wl.send_bytes(&wl_encode_msg(41, 2, &a), &[]).unwrap(); // get_popup(42)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(40, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(40, 6, &[]), &[]).unwrap();

    // Verify xdg_popup::configure reports exact resolved rect (100, 70, 180, 120).
    let mut rx = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut fds = Vec::new();
    let mut popup_cfg = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && popup_cfg.is_none() {
        bridge.poll_once().unwrap();
        if let Ok(n) = wl.recv_bytes(&mut tmp, &mut fds) {
            if n > 0 {
                rx.extend_from_slice(&tmp[..n]);
                fds.clear();
            }
        }
        while rx.len() >= 8 {
            let oid = u32::from_le_bytes(rx[0..4].try_into().unwrap());
            let w1 = u32::from_le_bytes(rx[4..8].try_into().unwrap());
            let op = (w1 & 0xFFFF) as u16;
            let sz = (w1 >> 16) as usize;
            if rx.len() < sz {
                break;
            }
            if oid == 42 && op == 0 && sz >= 24 {
                popup_cfg = Some((
                    i32::from_le_bytes(rx[8..12].try_into().unwrap()),
                    i32::from_le_bytes(rx[12..16].try_into().unwrap()),
                    i32::from_le_bytes(rx[16..20].try_into().unwrap()),
                    i32::from_le_bytes(rx[20..24].try_into().unwrap()),
                ));
            }
            rx.drain(..sz);
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(popup_cfg, Some((100, 70, 180, 120)));

    // Inspect compositor surface list via LayoutControl: must have ONLY 1 root Normal surface
    // (main toplevel 30) and 1 child subsurface (popup 40), and destroying popup removes the child.
    let mut lbc = BrokerClient::connect(&broker_sock).unwrap();
    let mut lcc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, ltok) = lbc.authenticate().unwrap();
    let (_, _, lay_tok) = lbc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    lcc.hello(ltok).unwrap();
    let lay_h = lcc.activate_capability(lay_tok).unwrap();

    let mut list = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        list = lcc.list_surfaces(lay_h).unwrap();
        if list.iter().any(|s| s.parent_id.is_some()) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let roots: Vec<_> = list
        .iter()
        .filter(|s| s.stratum == Stratum::Normal && s.parent_id.is_none())
        .collect();
    let children: Vec<_> = list.iter().filter(|s| s.parent_id.is_some()).collect();
    assert_eq!(
        roots.len(),
        1,
        "roleless surface, uncommitted dummy toplevel, and xdg_popup must not open extra root tiles (list={list:?})"
    );
    assert_eq!(children.len(), 1, "xdg_popup must attach as child subsurface of parent");
    assert_eq!(children[0].parent_id, Some(roots[0].surface_id));

    // Destroy popup(42) -> child subsurface disappears immediately.
    wl.send_bytes(&wl_encode_msg(42, 0, &[]), &[]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut gone = false;
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        list = lcc.list_surfaces(lay_h).unwrap();
        if list.iter().all(|s| s.parent_id.is_none()) {
            gone = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(gone, "destroying xdg_popup must remove its Aether subsurface");

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(lcc);
    drop(lbc);
    drop(wl);
    drop(bridge);
    bg.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wayland_xdg_window_geometry_aligns_csd_parent_and_subsurface_flush() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-wgeom-align-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let broker_sock = dir.join("broker.sock");
    let wl_sock = dir.join("wayland-0");

    let (comp_ctrl, broker_ctrl) = SeqPacketStream::pair().unwrap();
    let comp_listener = SeqPacketListener::bind(&comp_sock).unwrap();
    let broker_listener = SeqPacketListener::bind(&broker_sock).unwrap();

    let cfg = CompositorConfig::headless(640, 480);
    let mut comp = HeadlessCompositor::new(cfg, Some(comp_listener), Some(comp_ctrl)).unwrap();
    let mut broker = PolicyBroker::new(
        Some(broker_listener),
        Some(broker_ctrl),
        PolicyConfig::default(),
    )
    .unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = stop.clone();
    let bg = thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = broker.poll_once();
            let _ = comp.poll_once();
            if comp.has_pending_commits() || comp.is_dirty() {
                comp.step_frame();
            }
            thread::sleep(Duration::from_millis(2));
        }
    });

    let mut bridge = WaylandBridgeServer::bind(&wl_sock, &broker_sock, &comp_sock).unwrap();
    let wl = UnixStreamFd::connect(&wl_sock).unwrap();
    wl.set_nonblocking(true).unwrap();

    let mut a = Vec::new();
    wl_put_u32(&mut a, 2);
    wl.send_bytes(&wl_encode_msg(WL_DISPLAY_ID, 1, &a), &[]).unwrap();
    let bind = |name: u32, iface: &str, ver: u32, id: u32| {
        let mut p = Vec::new();
        wl_put_u32(&mut p, name);
        wl_put_str(&mut p, iface);
        wl_put_u32(&mut p, ver);
        wl_put_u32(&mut p, id);
        wl.send_bytes(&wl_encode_msg(2, 0, &p), &[]).unwrap();
    };
    bind(GLOBAL_WL_COMPOSITOR, "wl_compositor", 4, 3);
    bind(GLOBAL_WL_SHM, "wl_shm", 1, 4);
    bind(GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2, 5);
    bind(GLOBAL_WL_SUBCOMPOSITOR, "wl_subcompositor", 1, 6);

    // Parent 120x100 buffer with 10px left/top CSD shadow margin; window_geometry = (10, 10, 100, 80).
    let parent_shm = solid_shm_buffer(120, 100, 0xFF22_4466).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 9);
    wl_put_i32(&mut a, 120 * 100 * 4);
    wl.send_bytes(&wl_encode_msg(4, 0, &a), &[parent_shm.as_fd()])
        .unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 120);
    wl_put_i32(&mut a, 100);
    wl_put_i32(&mut a, 120 * 4);
    wl_put_u32(&mut a, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(9, 0, &a), &[]).unwrap();

    // Child 100x80 subsurface positioned at (10, 10) inside parent (Firefox MozContainer pattern).
    let sub_shm = solid_shm_buffer(100, 80, 0xFFAA_BBCC).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 11);
    wl_put_i32(&mut a, 100 * 80 * 4);
    wl.send_bytes(&wl_encode_msg(4, 0, &a), &[sub_shm.as_fd()])
        .unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 12);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 100);
    wl_put_i32(&mut a, 80);
    wl_put_i32(&mut a, 100 * 4);
    wl_put_u32(&mut a, WL_SHM_FORMAT_ARGB8888);
    wl.send_bytes(&wl_encode_msg(11, 0, &a), &[]).unwrap();

    // Parent wl_surface(20), xdg_surface(21), xdg_toplevel(22), set_window_geometry(10, 10, 100, 80).
    let mut a = Vec::new();
    wl_put_u32(&mut a, 20);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 21);
    wl_put_u32(&mut a, 20);
    wl.send_bytes(&wl_encode_msg(5, 2, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 22);
    wl.send_bytes(&wl_encode_msg(21, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_i32(&mut a, 10);
    wl_put_i32(&mut a, 10);
    wl_put_i32(&mut a, 100);
    wl_put_i32(&mut a, 80);
    wl.send_bytes(&wl_encode_msg(21, 3, &a), &[]).unwrap(); // set_window_geometry
    let mut a = Vec::new();
    wl_put_u32(&mut a, 10);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(20, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(20, 6, &[]), &[]).unwrap();

    // Child subsurface(30, sub=31) at (10, 10) inside parent -> must align at (0, 0) relative to tile!
    let mut a = Vec::new();
    wl_put_u32(&mut a, 30);
    wl.send_bytes(&wl_encode_msg(3, 0, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_u32(&mut a, 31);
    wl_put_u32(&mut a, 30);
    wl_put_u32(&mut a, 20);
    wl.send_bytes(&wl_encode_msg(6, 1, &a), &[]).unwrap();
    let mut a = Vec::new();
    wl_put_i32(&mut a, 10);
    wl_put_i32(&mut a, 10);
    wl.send_bytes(&wl_encode_msg(31, 1, &a), &[]).unwrap(); // set_position(10, 10)
    let mut a = Vec::new();
    wl_put_u32(&mut a, 12);
    wl_put_i32(&mut a, 0);
    wl_put_i32(&mut a, 0);
    wl.send_bytes(&wl_encode_msg(30, 1, &a), &[]).unwrap();
    wl.send_bytes(&wl_encode_msg(30, 6, &[]), &[]).unwrap();

    let mut lbc = BrokerClient::connect(&broker_sock).unwrap();
    let mut lcc = CompositorClient::connect(&comp_sock).unwrap();
    let (_, ltok) = lbc.authenticate().unwrap();
    let (_, _, lay_tok) = lbc
        .request_capability(CapabilityScope::LayoutControl, 0)
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    lcc.hello(ltok).unwrap();
    let lay_h = lcc.activate_capability(lay_tok).unwrap();

    let mut list = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        bridge.poll_once().unwrap();
        list = lcc.list_surfaces(lay_h).unwrap();
        if list.len() == 2 && list.iter().all(|s| s.width > 0) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let root = list.iter().find(|s| s.parent_id.is_none()).expect("root surface");
    let child = list.iter().find(|s| s.parent_id.is_some()).expect("child subsurface");
    assert_eq!((root.width, root.height), (100, 80), "parent SHM must crop to window_geometry");
    assert_eq!(
        (child.pos_x, child.pos_y),
        (root.pos_x, root.pos_y),
        "child MozContainer subsurface at (geom_x, geom_y) must sit flush at parent origin"
    );

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(lcc);
    drop(lbc);
    drop(wl);
    drop(bridge);
    bg.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
