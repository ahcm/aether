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
use aether_shell::{STATUS_BAR_ACCENT, STATUS_BAR_BG};
use aether_wayland_bridge::{
    WL_DISPLAY_ID, WL_SHM_FORMAT_ARGB8888, wl_encode_msg, wl_put_i32, wl_put_str, wl_put_u32,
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
