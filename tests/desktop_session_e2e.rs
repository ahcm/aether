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

use aether_client::{BrokerClient, CommitParams, CompositorClient, solid_shm_buffer};
use aether_compositor::DEFAULT_INDICATOR_COLOR;
use aether_kms::{fourcc, modifier};
use aether_shell::{STATUS_BAR_ACCENT, STATUS_BAR_BG};
use aether_wayland_bridge::{
    GLOBAL_WL_COMPOSITOR, GLOBAL_WL_DATA_DEVICE_MANAGER, GLOBAL_WL_OUTPUT, GLOBAL_WL_SEAT,
    GLOBAL_WL_SHM, GLOBAL_WL_SUBCOMPOSITOR, GLOBAL_XDG_WM_BASE, GLOBAL_ZWP_LINUX_DMABUF,
    GLOBAL_ZXDG_DECORATION_MANAGER, WL_DISPLAY_ID, WL_SHM_FORMAT_ARGB8888,
    ZXDG_DECORATION_MODE_SERVER_SIDE, wl_encode_msg, wl_put_i32, wl_put_str, wl_put_u32,
};
use aether_wire::{
    CapabilityScope, ColorMeta, ProtectionFlags, Rect, ShmMemfd, Stratum, SyncFence, Transform2D,
    UnixStreamFd, send_sigterm,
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

    // Verify wl_data_device(17)::selection(offer_id=0xFF00_0001) and receive clipboard via ShmMemfd/file!
    let offer_id = 0xFF00_0001u32;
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
