#![forbid(unsafe_code)]

//! Multi-process end-to-end test spawning real `aether-compositord` and `aether-brokerd`
//! daemons communicating over Unix `SOCK_SEQPACKET` sockets and verifying graceful SIGTERM shutdown.

use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use aether_client::{BrokerClient, CommitParams, CompositorClient, solid_shm_buffer};
use aether_wire::{
    CapabilityScope, ColorMeta, ProtectionFlags, Rect, Stratum, SyncFence, Transform2D,
    send_sigterm,
};

fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for socket {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn daemons_cross_process_session_and_graceful_shutdown() {
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("aether-daemon-test-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let comp_sock = dir.join("compositor.sock");
    let ctrl_sock = dir.join("control.sock");
    let broker_sock = dir.join("broker.sock");

    let mut comp_child = Command::new(env!("CARGO_BIN_EXE_aether-compositord"))
        .args([
            "--compositor-socket",
            comp_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
            "--width",
            "64",
            "--height",
            "64",
            "--tick-ms",
            "5",
        ])
        .spawn()
        .expect("spawn aether-compositord");

    wait_for_socket(&ctrl_sock, Duration::from_secs(2));
    wait_for_socket(&comp_sock, Duration::from_secs(2));

    let mut broker_child = Command::new(env!("CARGO_BIN_EXE_aether-brokerd"))
        .args([
            "--broker-socket",
            broker_sock.to_str().unwrap(),
            "--control-socket",
            ctrl_sock.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn aether-brokerd");

    wait_for_socket(&broker_sock, Duration::from_secs(2));

    // Real cross-process client session over Unix sockets + SCM_RIGHTS + shm rings.
    let mut bc = BrokerClient::connect(&broker_sock).expect("connect brokerd");
    let mut cc = CompositorClient::connect(&comp_sock).expect("connect compositord");

    let (_id, session_token) = bc.authenticate().expect("auth");
    let (_, _, surf_cap_tok) = bc
        .request_capability(
            CapabilityScope::CreateSurface {
                max_stratum: Stratum::Normal,
            },
            0,
        )
        .expect("grant surface cap");
    let (_, _, cap_out_tok) = bc
        .request_capability(CapabilityScope::CaptureOutput, 200)
        .expect("grant capture cap");

    // Brief yield so compositord ingests control push before client Hello.
    thread::sleep(Duration::from_millis(15));
    cc.hello(session_token).expect("hello");
    cc.enable_shm_rings(8192).expect("enable shm rings");
    let surf_cap_h = cc.activate_capability(surf_cap_tok).expect("activate surf");
    let cap_out_h = cc.activate_capability(cap_out_tok).expect("activate cap");
    let (surf_h, _sid) = cc
        .create_surface(surf_cap_h, Stratum::Normal)
        .expect("create surface");

    let buf = solid_shm_buffer(16, 16, 0xFF00_CCAA).unwrap();
    let acq = SyncFence::create().unwrap();
    let rel = SyncFence::create().unwrap();
    acq.signal().unwrap();

    cc.commit_surface(CommitParams {
        surface_handle: surf_h,
        width: 16,
        height: 16,
        stride: 64,
        pos_x: 0,
        pos_y: 0,
        damage: Rect {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
        },
        clip: None,
        transform: Transform2D::default(),
        color: ColorMeta::default(),
        protection: ProtectionFlags::default(),
        semantics: Vec::new(),
        buffer: Some(&buf),
        acquire_fence: Some(&acq),
        release_fence: Some(&rel),
    })
    .expect("commit");

    // Wait for compositord epoll tick to latch commit and signal release_fence across processes.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !rel.is_signaled().unwrap() {
        assert!(Instant::now() < deadline, "release fence not signaled");
        thread::sleep(Duration::from_millis(5));
    }

    let frame = cc
        .poll_capture(cap_out_h)
        .expect("poll_capture")
        .expect("frame present");
    assert_eq!(frame.pixel(4, 4).unwrap(), 0xFF00_CCAA);

    drop(cc);
    drop(bc);

    // Graceful SIGTERM shutdown must exit 0 and unlink Unix socket files.
    send_sigterm(broker_child.id()).unwrap();
    send_sigterm(comp_child.id()).unwrap();
    let b_status = broker_child.wait().unwrap();
    let c_status = comp_child.wait().unwrap();
    assert!(b_status.success(), "brokerd status: {b_status}");
    assert!(c_status.success(), "compositord status: {c_status}");
    assert!(!broker_sock.exists());
    assert!(!comp_sock.exists());
    assert!(!ctrl_sock.exists());

    let _ = std::fs::remove_dir_all(&dir);
}
