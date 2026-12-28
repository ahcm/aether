#![forbid(unsafe_code)]

use std::thread::{self, JoinHandle};
use std::time::Duration;

use aether_broker::{PolicyBroker, PolicyConfig};
use aether_client::{
    BrokerClient, ClientError, CommitParams, CompositorClient, solid_shm_buffer,
};
use aether_compositor::{
    CompositorConfig, DEFAULT_CLEAR_COLOR, DEFAULT_INDICATOR_COLOR, HeadlessCompositor,
    REDACTED_PIXEL,
};
use aether_wire::{
    CapabilityScope, ClientQuotas, ColorMeta, ErrorCode, Handle, InputEvent, ProtectionFlags, Rect,
    SemanticNode, SemanticRole, SeqPacketStream, ShmMemfd, Stratum, SyncFence, Transform2D,
};

/// Deterministic single-threaded test harness pairing a PolicyBroker and HeadlessCompositor
/// over real `AF_UNIX` `SOCK_SEQPACKET` sockets.
struct TestRig {
    broker: PolicyBroker,
    compositor: HeadlessCompositor,
}

impl TestRig {
    fn new(policy: PolicyConfig, config: CompositorConfig) -> Self {
        let (broker_ctl, comp_ctl) = SeqPacketStream::pair().expect("control socketpair");
        let broker = PolicyBroker::new(None, Some(broker_ctl), policy).expect("broker");
        let compositor = HeadlessCompositor::new(config, None, Some(comp_ctl)).expect("compositor");
        Self { broker, compositor }
    }

    fn connect_broker(&mut self) -> BrokerClient {
        let (c, s) = SeqPacketStream::pair().expect("broker client pair");
        self.broker.add_client_stream(s).expect("add broker client");
        BrokerClient::from_stream(c)
    }

    fn connect_compositor(&mut self) -> CompositorClient {
        let (c, s) = SeqPacketStream::pair().expect("compositor client pair");
        self.compositor
            .add_client_stream(s)
            .expect("add compositor client");
        CompositorClient::from_stream(c)
    }

    /// Runs a blocking client closure on a helper thread while pumping Broker and Compositor
    /// deterministically on the test thread so both control and data planes stay lock-free.
    fn drive<R: Send + 'static>(&mut self, f: impl FnOnce() -> R + Send + 'static) -> R {
        let handle: JoinHandle<R> = thread::spawn(f);

        while !handle.is_finished() {
            let b = self.broker.poll_once().expect("broker poll");
            let c = self.compositor.poll_once().expect("compositor poll");
            if b == 0 && c == 0 {
                thread::sleep(Duration::from_micros(200));
            }
        }
        // Final drain for any trailing control-plane pushes/acks.
        let _ = self.broker.poll_once();
        let _ = self.compositor.poll_once();
        let _ = self.broker.poll_once();
        handle.join().expect("client thread panicked")
    }
}

#[test]
fn explicit_sync_commit_latch_release_and_hang_recovery() {
    let mut cfg = CompositorConfig::headless(64, 64);
    cfg.max_fence_wait_frames = 3;
    let mut rig = TestRig::new(PolicyConfig::default(), cfg);

    let mut b1 = rig.connect_broker();
    let mut c1 = rig.connect_compositor();
    let mut b2 = rig.connect_broker();
    let mut c2 = rig.connect_compositor();

    let (b1, mut c1, surf1, b2, mut c2, surf2) = rig.drive(move || {
        let (_, tok1) = b1.authenticate().unwrap();
        let (_, _, cap1) = b1
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        c1.hello(tok1).unwrap();
        let cap1_h = c1.activate_capability(cap1).unwrap();
        let (surf1, _) = c1.create_surface(cap1_h, Stratum::Normal).unwrap();

        let (_, tok2) = b2.authenticate().unwrap();
        let (_, _, cap2) = b2
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        c2.hello(tok2).unwrap();
        let cap2_h = c2.activate_capability(cap2).unwrap();
        let (surf2, _) = c2.create_surface(cap2_h, Stratum::Normal).unwrap();
        (b1, c1, surf1, b2, c2, surf2)
    });
    let _ = (b1, b2);

    // Client 1 commits with an UNSIGNALED acquire fence; Client 2 commits ready immediately.
    let buf1 = solid_shm_buffer(16, 16, 0xFFFF_0000).unwrap();
    let acq1 = SyncFence::create().unwrap();
    let rel1 = SyncFence::create().unwrap();
    let buf2 = solid_shm_buffer(16, 16, 0xFF00_FF00).unwrap();
    let rel2 = SyncFence::create().unwrap();

    let (mut c1, c2, acq1, rel1, rel2) = rig.drive(move || {
        c1.commit_surface(CommitParams {
            surface_handle: surf1,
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
            buffer: Some(&buf1),
            acquire_fence: Some(&acq1),
            release_fence: Some(&rel1),
        })
        .unwrap();

        c2.commit_surface(CommitParams {
            surface_handle: surf2,
            width: 16,
            height: 16,
            stride: 64,
            pos_x: 32,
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
            buffer: Some(&buf2),
            acquire_fence: None,
            release_fence: Some(&rel2),
        })
        .unwrap();
        (c1, c2, acq1, rel1, rel2)
    });

    // Frame 1: Client 2 latches; Client 1 remains pending without blocking Client 2.
    let f1 = rig.compositor.step_frame();
    assert_eq!(f1.frame_seq, 1);
    assert_eq!(f1.latched_commits, 1);
    assert_eq!(rig.compositor.pixel(4, 4), DEFAULT_CLEAR_COLOR);
    assert_eq!(rig.compositor.pixel(36, 4), 0xFF00_FF00);
    assert!(!rel1.is_signaled().unwrap());
    assert!(rel2.is_signaled().unwrap());

    // Signal Client 1's acquire fence -> Frame 2 latches it and signals release fence.
    acq1.signal().unwrap();
    let f2 = rig.compositor.step_frame();
    assert_eq!(f2.frame_seq, 2);
    assert_eq!(f2.latched_commits, 1);
    assert_eq!(rig.compositor.pixel(4, 4), 0xFFFF_0000);
    assert!(rel1.is_signaled().unwrap());

    // Verify presentation feedback timestamp is deterministic.
    let (mut c1, fb1) = rig.drive(move || {
        let fb = c1.poll_feedback(surf1).unwrap();
        (c1, fb)
    });
    assert_eq!(fb1, Some((2, 2 * 16_666_666, 1, false)));

    // Commit a hung frame (never signaled); verify deadline drop recovery.
    let hung_buf = solid_shm_buffer(16, 16, 0xFF00_00FF).unwrap();
    let hung_acq = SyncFence::create().unwrap();
    let hung_rel = SyncFence::create().unwrap();
    let (mut c1, _hung_acq, hung_rel) = rig.drive(move || {
        c1.commit_surface(CommitParams {
            surface_handle: surf1,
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
            buffer: Some(&hung_buf),
            acquire_fence: Some(&hung_acq),
            release_fence: Some(&hung_rel),
        })
        .unwrap();
        (c1, hung_acq, hung_rel)
    });

    rig.compositor.step_frame(); // frame 3 (+1)
    rig.compositor.step_frame(); // frame 4 (+2)
    let f5 = rig.compositor.step_frame(); // frame 5 (+3 == max_fence_wait_frames)
    assert_eq!(f5.dropped_hung_commits, 1);
    assert!(hung_rel.is_signaled().unwrap());
    // Previous valid frame remains displayed.
    assert_eq!(rig.compositor.pixel(4, 4), 0xFFFF_0000);

    let (_, fb_hung) = rig.drive(move || {
        let fb = c1.poll_feedback(surf1).unwrap();
        (c1, fb)
    });
    assert_eq!(fb_hung, Some((5, 5 * 16_666_666, 3, true)));
    let _ = c2;
}

#[test]
fn ocap_isolation_revocation_and_forced_capture_indicator() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));

    let mut ba = rig.connect_broker();
    let mut ca = rig.connect_compositor();
    let mut bb = rig.connect_broker();
    let mut cb = rig.connect_compositor();

    let (surf_a_id, _ca, mut bb, mut cb) = rig.drive(move || {
        // Client A renders a green surface.
        let (_, tok_a) = ba.authenticate().unwrap();
        let (_, _, cap_a) = ba
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        ca.hello(tok_a).unwrap();
        let cap_a_h = ca.activate_capability(cap_a).unwrap();
        let (surf_h, surf_id) = ca.create_surface(cap_a_h, Stratum::Normal).unwrap();
        let buf = solid_shm_buffer(16, 16, 0xFF11_CC22).unwrap();
        ca.commit_surface(CommitParams {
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
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();

        // Client B authenticates and attempts forged capture handle -> Unauthorized.
        let (_, tok_b) = bb.authenticate().unwrap();
        cb.hello(tok_b).unwrap();
        let err = cb.poll_capture(Handle(1)).unwrap_err();
        assert!(matches!(
            err,
            ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
        (surf_id, ca, bb, cb)
    });

    // Step frame with no capture grant -> indicator must be OFF.
    let f1 = rig.compositor.step_frame();
    assert!(!f1.capture_indicator_active);
    assert_eq!(rig.compositor.pixel(60, 2), DEFAULT_CLEAR_COLOR);

    // Non-ephemeral capture request (ttl=0) must be denied by policy.
    let (bb, mut cb, cap_id, cap_h) = rig.drive(move || {
        let non_ephemeral = bb.request_capability(
            CapabilityScope::CaptureSurface {
                target_surface_id: surf_a_id,
            },
            0,
        );
        assert!(matches!(
            non_ephemeral,
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));

        let (cap_id, _, tok) = bb
            .request_capability(
                CapabilityScope::CaptureSurface {
                    target_surface_id: surf_a_id,
                },
                10,
            )
            .unwrap();
        let cap_h = cb.activate_capability(tok).unwrap();
        (bb, cb, cap_id, cap_h)
    });

    // Next frame forces tamper-evident indicator onto Indicator stratum (top-right).
    let f2 = rig.compositor.step_frame();
    assert!(f2.capture_indicator_active);
    assert_eq!(rig.compositor.pixel(60, 2), DEFAULT_INDICATOR_COLOR);

    // Client B captures exact green pixels via newly-minted ShmMemfd.
    let (mut bb, mut cb, captured) = rig.drive(move || {
        let frame = cb.poll_capture(cap_h).unwrap().expect("captured frame");
        (bb, cb, frame)
    });
    assert!(!captured.redacted);
    assert_eq!(captured.pixel(4, 4).unwrap(), 0xFF11_CC22);

    // Revoke capability -> immediate compositor handle invalidation + indicator cleared.
    rig.drive(move || {
        bb.revoke_capability(cap_id).unwrap();
        let err = cb.poll_capture(cap_h).unwrap_err();
        assert!(matches!(
            err,
            ClientError::Denied {
                code: ErrorCode::Revoked,
                ..
            }
        ));
    });

    let f3 = rig.compositor.step_frame();
    assert!(!f3.capture_indicator_active);
    assert_eq!(rig.compositor.pixel(60, 2), DEFAULT_CLEAR_COLOR);
}

#[test]
fn stratum_redressing_protection_and_layout_invariants() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));

    let mut b_app = rig.connect_broker();
    let mut c_app = rig.connect_compositor();
    let mut b_shell = rig.connect_broker();
    let mut c_shell = rig.connect_compositor();

    let (shell_id, shell_tok, mut b_shell, mut c_shell, mut b_app, mut c_app) =
        rig.drive(move || {
            let (shell_id, shell_tok) = b_shell.authenticate().unwrap();
            let (_, app_tok) = b_app.authenticate().unwrap();
            // Ordinary app denied SecurePrompt by Broker.
            let denied = b_app.request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::SecurePrompt,
                },
                0,
            );
            assert!(matches!(
                denied,
                Err(ClientError::Denied {
                    code: ErrorCode::Unauthorized,
                    ..
                })
            ));
            c_app.hello(app_tok).unwrap();
            c_shell.hello(shell_tok).unwrap();
            (shell_id, shell_tok, b_shell, c_shell, b_app, c_app)
        });
    let _ = shell_tok;

    // Elevate Trusted Shell identity in Broker.
    assert!(rig.broker.elevate_trusted_shell(shell_id));

    let (app_sid, shell_sid, _c_shell, mut b_app, mut c_app) = rig.drive(move || {
        // Trusted Shell creates SecurePrompt surface at (8,8,16,16) in yellow.
        let (_, _, shell_cap_tok) = b_shell
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::SecurePrompt,
                },
                0,
            )
            .unwrap();
        let shell_cap_h = c_shell.activate_capability(shell_cap_tok).unwrap();
        let (shell_surf, shell_sid) = c_shell
            .create_surface(shell_cap_h, Stratum::SecurePrompt)
            .unwrap();
        let yellow = solid_shm_buffer(16, 16, 0xFFFF_DD00).unwrap();
        c_shell
            .commit_surface(CommitParams {
                surface_handle: shell_surf,
                width: 16,
                height: 16,
                stride: 64,
                pos_x: 8,
                pos_y: 8,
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
                buffer: Some(&yellow),
                acquire_fence: None,
                release_fence: None,
            })
            .unwrap();

        // App gets Floating cap; Compositor denies creating Overlay; creates Floating covering (0,0,32,32) AFTER shell commit.
        let (_, _, app_cap_tok) = b_app
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Floating,
                },
                0,
            )
            .unwrap();
        let app_cap_h = c_app.activate_capability(app_cap_tok).unwrap();
        assert!(matches!(
            c_app.create_surface(app_cap_h, Stratum::Overlay),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        let (app_surf, app_sid) = c_app
            .create_surface(app_cap_h, Stratum::Floating)
            .unwrap();
        let blue = solid_shm_buffer(32, 32, 0xFF00_44FF).unwrap();
        c_app
            .commit_surface(CommitParams {
                surface_handle: app_surf,
                width: 32,
                height: 32,
                stride: 128,
                pos_x: 0,
                pos_y: 0,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                },
                clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&blue),
                acquire_fence: None,
                release_fence: None,
            })
            .unwrap();
        (app_sid, shell_sid, c_shell, b_app, c_app)
    });

    rig.compositor.step_frame();
    // SecurePrompt strictly occludes Floating regardless of commit order.
    assert_eq!(rig.compositor.pixel(2, 2), 0xFF00_44FF);
    assert_eq!(rig.compositor.pixel(12, 12), 0xFFFF_DD00);

    // Declarative LayoutControl: dry-run validates Floating move, rejects SecurePrompt move.
    let _c_app = rig.drive(move || {
        let (_, _, lay_tok) = b_app
            .request_capability(CapabilityScope::LayoutControl, 0)
            .unwrap();
        let lay_h = c_app.activate_capability(lay_tok).unwrap();

        let (applied, valid, _) = c_app
            .set_layout(
                lay_h,
                shell_sid,
                Rect {
                    x: 40,
                    y: 40,
                    width: 16,
                    height: 16,
                },
                false,
            )
            .unwrap();
        assert!(!applied && !valid);

        let (applied, valid, _) = c_app
            .set_layout(
                lay_h,
                app_sid,
                Rect {
                    x: 32,
                    y: 32,
                    width: 32,
                    height: 32,
                },
                true,
            )
            .unwrap();
        assert!(!applied && valid);

        let (applied, valid, _) = c_app
            .set_layout(
                lay_h,
                app_sid,
                Rect {
                    x: 32,
                    y: 32,
                    width: 32,
                    height: 32,
                },
                false,
            )
            .unwrap();
        assert!(applied && valid);
        c_app
    });

    rig.compositor.step_frame();
    assert_eq!(rig.compositor.pixel(2, 2), DEFAULT_CLEAR_COLOR);
    assert_eq!(rig.compositor.pixel(36, 36), 0xFF00_44FF);
}

#[test]
fn protected_surface_capture_blackout() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut b = rig.connect_broker();
    let mut c = rig.connect_compositor();

    let (cap_out_h, mut c) = rig.drive(move || {
        let (_, tok) = b.authenticate().unwrap();
        let (_, _, surf_cap) = b
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        let (_, _, cap_out) = b
            .request_capability(CapabilityScope::CaptureOutput, 10)
            .unwrap();
        c.hello(tok).unwrap();
        let surf_cap_h = c.activate_capability(surf_cap).unwrap();
        let cap_out_h = c.activate_capability(cap_out).unwrap();
        let (surf_h, _) = c.create_surface(surf_cap_h, Stratum::Normal).unwrap();
        let magenta = solid_shm_buffer(20, 20, 0xFFFF_00FF).unwrap();
        c.commit_surface(CommitParams {
            surface_handle: surf_h,
            width: 20,
            height: 20,
            stride: 80,
            pos_x: 0,
            pos_y: 0,
            damage: Rect {
                x: 0,
                y: 0,
                width: 20,
                height: 20,
            },
            clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags {
                capture_excluded: true,
                secure_heap: false,
            },
            semantics: Vec::new(),
            buffer: Some(&magenta),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        (cap_out_h, c)
    });

    rig.compositor.step_frame();
    // Display framebuffer shows magenta normally.
    assert_eq!(rig.compositor.pixel(5, 5), 0xFFFF_00FF);

    // Output capture blacks out protected surface pixels and sets redacted=true.
    let frame = rig.drive(move || c.poll_capture(cap_out_h).unwrap().expect("capture"));
    assert!(frame.redacted);
    assert_eq!(frame.pixel(5, 5).unwrap(), REDACTED_PIXEL);
}

#[test]
fn multi_tenant_sub_identity_attenuation() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut b_parent = rig.connect_broker();
    let mut b_tab = rig.connect_broker();
    let mut c_tab = rig.connect_compositor();

    rig.drive(move || {
        b_parent.authenticate().unwrap();
        let (_, tab_tok) = b_parent
            .delegate_sub_identity(
                "browser-tab-1",
                vec![CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                }],
            )
            .unwrap();

        b_tab.authenticate_sub_identity(tab_tok).unwrap();

        // Tab can obtain Normal surface capability.
        let (_, _, ok_tok) = b_tab
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        c_tab.hello(tab_tok).unwrap();
        let h = c_tab.activate_capability(ok_tok).unwrap();
        c_tab.create_surface(h, Stratum::Normal).unwrap();

        // Tab denied Floating stratum, CaptureOutput, and scope widening on delegation.
        assert!(matches!(
            b_tab.request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Floating
                },
                0
            ),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        assert!(matches!(
            b_tab.request_capability(CapabilityScope::CaptureOutput, 5),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        assert!(matches!(
            b_tab.delegate_sub_identity("escape", vec![CapabilityScope::LayoutControl]),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
    });
}

#[test]
fn control_plane_disconnect_resilience_and_ttl_expiry() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut b = rig.connect_broker();
    let mut c = rig.connect_compositor();

    let (mut b, mut c, surf_h, cap_out_h) = rig.drive(move || {
        let (_, tok) = b.authenticate().unwrap();
        let (_, _, surf_cap) = b
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        let (_, _, cap_out) = b
            .request_capability(CapabilityScope::CaptureOutput, 3)
            .unwrap();
        c.hello(tok).unwrap();
        let surf_cap_h = c.activate_capability(surf_cap).unwrap();
        let cap_out_h = c.activate_capability(cap_out).unwrap();
        let (surf_h, _) = c.create_surface(surf_cap_h, Stratum::Normal).unwrap();
        (b, c, surf_h, cap_out_h)
    });

    // Disconnect Broker control plane (simulating broker crash/restart).
    rig.broker.disconnect_compositor();

    // Data plane keeps running: client commits and compositor presents frames 1 & 2.
    let buf = solid_shm_buffer(16, 16, 0xFF33_6699).unwrap();
    let (b, mut c) = rig.drive(move || {
        c.commit_surface(CommitParams {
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
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        // New broker grants fail closed while control link is down.
        assert!(matches!(
            b.request_capability(CapabilityScope::LayoutControl, 0),
            Err(ClientError::Denied {
                code: ErrorCode::ProtocolError,
                ..
            })
        ));
        (b, c)
    });

    assert!(rig.compositor.step_frame().capture_indicator_active); // frame 1
    assert_eq!(rig.compositor.pixel(4, 4), 0xFF33_6699);
    assert!(rig.compositor.step_frame().capture_indicator_active); // frame 2

    // Frame 3 reaches TTL=3 -> expires deterministically even without Broker connected.
    let f3 = rig.compositor.step_frame();
    assert!(!f3.capture_indicator_active);

    let (mut b, mut c) = rig.drive(move || {
        let err = c.poll_capture(cap_out_h).unwrap_err();
        assert!(matches!(
            err,
            ClientError::Denied {
                code: ErrorCode::Expired,
                ..
            }
        ));
        (b, c)
    });

    // Reconnect control plane -> EpochSync restores Broker control mutations.
    let (new_b, new_c) = SeqPacketStream::pair().unwrap();
    rig.compositor.attach_control_link(new_c).unwrap();
    rig.broker.reconnect_compositor(new_b).unwrap();
    rig.compositor.poll_once().unwrap();

    rig.drive(move || {
        let (_, _, lay_tok) = b
            .request_capability(CapabilityScope::LayoutControl, 0)
            .unwrap();
        c.activate_capability(lay_tok).unwrap();
    });
}

#[test]
fn quota_enforcement_and_native_semantics() {
    let mut cfg = CompositorConfig::headless(64, 64);
    cfg.quotas = ClientQuotas {
        max_handles: 16,
        max_surfaces: 2,
        max_pending_commits: 4,
        max_semantic_nodes: 2,
    };
    let mut rig = TestRig::new(PolicyConfig::default(), cfg);

    let mut b = rig.connect_broker();
    let mut c = rig.connect_compositor();

    let (sem_h, s1_id, mut c) = rig.drive(move || {
        let (_, tok) = b.authenticate().unwrap();
        let (_, _, surf_cap) = b
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        let (_, _, sem_cap) = b
            .request_capability(CapabilityScope::ReadSemantics, 0)
            .unwrap();
        c.hello(tok).unwrap();
        let surf_cap_h = c.activate_capability(surf_cap).unwrap();
        let sem_h = c.activate_capability(sem_cap).unwrap();

        let (s1, s1_id) = c.create_surface(surf_cap_h, Stratum::Normal).unwrap();
        let (_s2, _) = c.create_surface(surf_cap_h, Stratum::Normal).unwrap();
        // 3rd surface hits max_surfaces=2 quota.
        assert!(matches!(
            c.create_surface(surf_cap_h, Stratum::Normal),
            Err(ClientError::Denied {
                code: ErrorCode::QuotaExceeded,
                ..
            })
        ));

        let buf = solid_shm_buffer(16, 16, 0xFFAA_BBCC).unwrap();
        c.commit_surface(CommitParams {
            surface_handle: s1,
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
            semantics: vec![SemanticNode {
                id: 7,
                role: SemanticRole::Button,
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 16,
                },
                focusable: true,
                label: "Confirm".to_owned(),
            }],
            buffer: Some(&buf),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        (sem_h, s1_id, c)
    });

    rig.compositor.step_frame();

    let snapshot = rig.drive(move || c.query_semantics(sem_h).unwrap());
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].0, s1_id);
    assert_eq!(snapshot[0].1.label, "Confirm");
    assert_eq!(snapshot[0].1.role, SemanticRole::Button);
}

#[test]
fn shm_ring_transport_roundtrips() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut b = rig.connect_broker();
    let mut c = rig.connect_compositor();

    rig.drive(move || {
        let (_, tok) = b.authenticate().unwrap();
        let (_, _, surf_cap) = b
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        let (_, _, lay_cap) = b
            .request_capability(CapabilityScope::LayoutControl, 0)
            .unwrap();

        c.hello(tok).unwrap();
        c.enable_shm_rings(16 * 1024).unwrap();
        let surf_cap_h = c.activate_capability(surf_cap).unwrap();
        let lay_cap_h = c.activate_capability(lay_cap).unwrap();
        let (_sh, sid) = c.create_surface(surf_cap_h, Stratum::Normal).unwrap();

        // Execute 200 zero-syscall shared-memory ring roundtrips across wraparounds.
        for i in 0..200i32 {
            let (applied, valid, _) = c
                .set_layout(
                    lay_cap_h,
                    sid,
                    Rect {
                        x: i % 32,
                        y: (i * 2) % 32,
                        width: 16,
                        height: 16,
                    },
                    true,
                )
                .unwrap();
            assert!(!applied && valid);
        }
    });
}

#[test]
fn broker_rate_limiting_and_semantic_node_quotas() {
    let mut policy = PolicyConfig::default();
    policy.max_requests_per_window = 3;
    policy.rate_limit_window_ms = 500;
    let mut cfg = CompositorConfig::headless(64, 64);
    cfg.quotas.max_semantic_nodes = 2;

    let mut rig = TestRig::new(policy, cfg);
    let mut b = rig.connect_broker();
    let mut c = rig.connect_compositor();

    let (mut b, c) = rig.drive(move || {
        // Unauthenticated Authenticate consumes unauth bucket; authenticated requests use identity bucket.
        let (_, tok) = b.authenticate().unwrap();
        c.hello(tok).unwrap();
        // 3 requests in window succeed:
        let (_, _, s_tok) = b
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        let _ = b
            .request_capability(CapabilityScope::LayoutControl, 0)
            .unwrap();
        let _ = b
            .request_capability(CapabilityScope::ReadSemantics, 0)
            .unwrap();
        // 4th request within window hits RateLimited.
        assert!(matches!(
            b.request_capability(CapabilityScope::LayoutControl, 0),
            Err(ClientError::Denied {
                code: ErrorCode::RateLimited,
                ..
            })
        ));

        // Activate surface cap and attempt committing 3 semantic nodes (> max_semantic_nodes=2).
        let cap_h = c.activate_capability(s_tok).unwrap();
        let (surf_h, _) = c.create_surface(cap_h, Stratum::Normal).unwrap();
        let buf = solid_shm_buffer(8, 8, 0xFF11_2233).unwrap();
        let make_node = |id| SemanticNode {
            id,
            role: SemanticRole::Button,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            focusable: true,
            label: format!("btn-{id}"),
        };
        assert!(matches!(
            c.commit_surface(CommitParams {
                surface_handle: surf_h,
                width: 8,
                height: 8,
                stride: 32,
                pos_x: 0,
                pos_y: 0,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8
                },
                clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: vec![make_node(1), make_node(2), make_node(3)],
                buffer: Some(&buf),
                acquire_fence: None,
                release_fence: None,
            }),
            Err(ClientError::Denied {
                code: ErrorCode::QuotaExceeded,
                ..
            })
        ));
        (b, c)
    });

    // Audit log recorded the rate-limit event.
    assert!(rig
        .broker
        .audit_log()
        .iter()
        .any(|e| matches!(e, aether_broker::AuditEvent::RateLimitExceeded { .. })));

    // Advance broker clock past rate-limit window -> requests succeed again.
    rig.broker.advance_clock_ms(600);
    rig.drive(move || {
        b.request_capability(CapabilityScope::LayoutControl, 0)
            .unwrap();
        let _ = c;
    });
}

#[test]
fn subsurface_hierarchy_sync_commit_clip_and_transform() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut b = rig.connect_broker();
    let mut c = rig.connect_compositor();

    let (mut c, parent_h, sync_child_h, back_child_h) = rig.drive(move || {
        let (_, tok) = b.authenticate().unwrap();
        let (_, _, cap_tok) = b
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        c.hello(tok).unwrap();
        let cap_h = c.activate_capability(cap_tok).unwrap();
        let (parent_h, _) = c.create_surface(cap_h, Stratum::Normal).unwrap();
        let (sync_child_h, _) = c
            .create_subsurface(cap_h, parent_h, 1, true)
            .unwrap();
        let (back_child_h, _) = c
            .create_subsurface(cap_h, parent_h, -1, false)
            .unwrap();
        (c, parent_h, sync_child_h, back_child_h)
    });

    // Create 2x2 asymmetric pattern for 90-degree rotation + 2x scale test:
    // top-left=RED, top-right=GREEN, bottom-left=BLUE, bottom-right=WHITE.
    // After 90 deg CW rotation: top-left becomes BLUE, top-right becomes RED.
    let pat = ShmMemfd::create(2 * 2 * 4).unwrap();
    {
        let mut map = pat.map_mut().unwrap();
        let dst = map.as_mut_slice();
        let px = [0xFFFF_0000u32, 0xFF00_FF00, 0xFF00_00FF, 0xFFFF_FFFF];
        for (i, p) in px.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&p.to_le_bytes());
        }
    }
    let back_buf = solid_shm_buffer(8, 8, 0xFF88_4422).unwrap();

    // Commit synchronized child and desynchronized back-child BEFORE parent commits.
    let mut c = rig.drive(move || {
        c.commit_surface(CommitParams {
            surface_handle: sync_child_h,
            width: 2,
            height: 2,
            stride: 8,
            pos_x: 4,
            pos_y: 4,
            damage: Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            },
            clip: None,
            transform: Transform2D {
                scale_x_fp16: 2 * 65_536,
                scale_y_fp16: 2 * 65_536,
                rotation_deg: 90,
            },
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&pat),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();

        c.commit_surface(CommitParams {
            surface_handle: back_child_h,
            width: 8,
            height: 8,
            stride: 32,
            pos_x: 0,
            pos_y: 0,
            damage: Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&back_buf),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        c
    });

    // Frame 1: desync back_child latches; sync_child MUST remain held until parent commits.
    let f1 = rig.compositor.step_frame();
    assert_eq!(f1.latched_commits, 1);

    // Commit parent at (10, 10) with size 32x32 clipped to local (0, 0, 16, 16).
    let parent_buf = solid_shm_buffer(32, 32, 0xFF20_2020).unwrap();
    let _c = rig.drive(move || {
        c.commit_surface(CommitParams {
            surface_handle: parent_h,
            width: 32,
            height: 32,
            stride: 128,
            pos_x: 10,
            pos_y: 10,
            damage: Rect {
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            },
            clip: Some(Rect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            }),
            transform: Transform2D::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&parent_buf),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        c
    });

    // Frame 2: parent + synchronized child latch atomically together!
    let f2 = rig.compositor.step_frame();
    assert_eq!(f2.latched_commits, 2);
    // Parent occludes back_child (z_index = -1) at (11, 11).
    assert_eq!(rig.compositor.pixel(11, 11), 0xFF20_2020);
    // Parent clip (16x16 at 10,10 -> ends at 26,26) clips out (28, 12).
    assert_eq!(rig.compositor.pixel(28, 12), DEFAULT_CLEAR_COLOR);
    // Synchronized child at parent(10,10) + rel(4,4) = (14,14), 2x2 rotated 90 CW scaled 2x -> 4x4:
    // top-left 2x2 is BLUE (0xFF00_00FF), top-right 2x2 is RED (0xFFFF_0000).
    assert_eq!(rig.compositor.pixel(14, 14), 0xFF00_00FF);
    assert_eq!(rig.compositor.pixel(15, 15), 0xFF00_00FF);
    assert_eq!(rig.compositor.pixel(16, 14), 0xFFFF_0000);
    assert_eq!(rig.compositor.pixel(17, 15), 0xFFFF_0000);
}

#[test]
fn input_routing_focus_hotkeys_and_secure_prompt_exclusive_grab() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut ba = rig.connect_broker();
    let mut ca = rig.connect_compositor();
    let mut bb = rig.connect_broker();
    let mut cb = rig.connect_compositor();
    let mut bs = rig.connect_broker();
    let mut cs = rig.connect_compositor();

    let (shell_id, mut bs, mut cs, mut ca, mut bb, mut cb, surf_a_id, hk_cap_id, hk_h, inj_h) =
        rig.drive(move || {
            let (shell_id, shell_tok) = bs.authenticate().unwrap();
            cs.hello(shell_tok).unwrap();

            // App A: left half [0..32, 0..32].
            let (_, tok_a) = ba.authenticate().unwrap();
            let (_, _, cap_a) = ba
                .request_capability(
                    CapabilityScope::CreateSurface {
                        max_stratum: Stratum::Normal,
                    },
                    0,
                )
                .unwrap();
            ca.hello(tok_a).unwrap();
            let cap_a_h = ca.activate_capability(cap_a).unwrap();
            let (surf_a_h, surf_a_id) = ca.create_surface(cap_a_h, Stratum::Normal).unwrap();
            let buf_a = solid_shm_buffer(32, 32, 0xFF11_1111).unwrap();
            ca.commit_surface(CommitParams {
                surface_handle: surf_a_h,
                width: 32,
                height: 32,
                stride: 128,
                pos_x: 0,
                pos_y: 0,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                },
                clip: None,
                transform: Transform2D::default(),
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&buf_a),
                acquire_fence: None,
                release_fence: None,
            })
            .unwrap();

            // App B: right half [32..64, 0..32], plus scoped hotkey (Ctrl+A: key 65, mod 4) & InjectInput.
            let (_, tok_b) = bb.authenticate().unwrap();
            let (_, _, cap_b) = bb
                .request_capability(
                    CapabilityScope::CreateSurface {
                        max_stratum: Stratum::Normal,
                    },
                    0,
                )
                .unwrap();
            let (hk_cap_id, _, hk_tok) = bb
                .request_capability(
                    CapabilityScope::RegisterHotkey {
                        keycode: 65,
                        modifiers: 4,
                    },
                    0,
                )
                .unwrap();
            let (_, _, inj_tok) = bb
                .request_capability(
                    CapabilityScope::InjectInput {
                        target_surface_id: surf_a_id,
                    },
                    20,
                )
                .unwrap();
            cb.hello(tok_b).unwrap();
            let cap_b_h = cb.activate_capability(cap_b).unwrap();
            let hk_h = cb.activate_capability(hk_tok).unwrap();
            let inj_h = cb.activate_capability(inj_tok).unwrap();
            let (surf_b_h, _) = cb.create_surface(cap_b_h, Stratum::Normal).unwrap();
            let buf_b = solid_shm_buffer(32, 32, 0xFF22_2222).unwrap();
            cb.commit_surface(CommitParams {
                surface_handle: surf_b_h,
                width: 32,
                height: 32,
                stride: 128,
                pos_x: 32,
                pos_y: 0,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: 32,
                    height: 32,
                },
                clip: None,
                transform: Transform2D::default(),
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&buf_b),
                acquire_fence: None,
                release_fence: None,
            })
            .unwrap();

            (shell_id, bs, cs, ca, bb, cb, surf_a_id, hk_cap_id, hk_h, inj_h)
        });

    rig.compositor.step_frame();
    // Active InjectInput lease forces Indicator badge.
    assert!(rig.compositor.capture_indicator_active());

    // Click inside App A -> focuses App A.
    rig.compositor
        .inject_hardware_input(InputEvent::PointerMove { x: 10, y: 12 });
    rig.compositor
        .inject_hardware_input(InputEvent::PointerButton {
            button: 1,
            pressed: true,
        });
    // Ordinary key goes only to focused App A; hotkey Ctrl+A goes only to App B.
    rig.compositor.inject_hardware_input(InputEvent::Key {
        keycode: 30,
        modifiers: 0,
        pressed: true,
    });
    rig.compositor.inject_hardware_input(InputEvent::Key {
        keycode: 65,
        modifiers: 4,
        pressed: true,
    });
    assert_eq!(rig.compositor.focused_surface(), Some(surf_a_id));

    let (mut ca, mut cb) = rig.drive(move || {
        let ev1 = ca.poll_input().unwrap().unwrap();
        assert_eq!(ev1.event, InputEvent::PointerMove { x: 10, y: 12 });
        let ev2 = ca.poll_input().unwrap().unwrap();
        assert_eq!(
            ev2.event,
            InputEvent::PointerButton {
                button: 1,
                pressed: true
            }
        );
        let ev3 = ca.poll_input().unwrap().unwrap();
        assert_eq!(
            ev3.event,
            InputEvent::Key {
                keycode: 30,
                modifiers: 0,
                pressed: true
            }
        );
        assert!(ca.poll_input().unwrap().is_none());

        // App B received ONLY its scoped hotkey, never key 30.
        let hk_ev = cb.poll_input().unwrap().unwrap();
        assert_eq!(hk_ev.hotkey_cap_handle, Some(hk_h));
        assert_eq!(
            hk_ev.event,
            InputEvent::Key {
                keycode: 65,
                modifiers: 4,
                pressed: true
            }
        );
        assert!(cb.poll_input().unwrap().is_none());
        (ca, cb)
    });

    // Elevate Trusted Shell and present a SecurePrompt surface.
    assert!(rig.broker.elevate_trusted_shell(shell_id));
    let (mut cs, shell_sid) = rig.drive(move || {
        let (_, _, s_cap) = bs
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::SecurePrompt,
                },
                0,
            )
            .unwrap();
        let s_cap_h = cs.activate_capability(s_cap).unwrap();
        let (sh, sid) = cs.create_surface(s_cap_h, Stratum::SecurePrompt).unwrap();
        let buf = solid_shm_buffer(16, 16, 0xFFFF_EE00).unwrap();
        cs.commit_surface(CommitParams {
            surface_handle: sh,
            width: 16,
            height: 16,
            stride: 64,
            pos_x: 24,
            pos_y: 24,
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
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        (cs, sid)
    });
    rig.compositor.step_frame();

    // While SecurePrompt is active: even Ctrl+A hotkey routes exclusively to SecurePrompt!
    rig.compositor.inject_hardware_input(InputEvent::Key {
        keycode: 65,
        modifiers: 4,
        pressed: true,
    });

    rig.drive(move || {
        // Synthetic input injection is blocked while SecurePrompt is active.
        assert!(matches!(
            cb.inject_input(
                inj_h,
                InputEvent::Key {
                    keycode: 99,
                    modifiers: 0,
                    pressed: true
                }
            ),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        // Neither App A nor App B received keystrokes during SecurePrompt.
        assert!(ca.poll_input().unwrap().is_none());
        assert!(cb.poll_input().unwrap().is_none());
        // Trusted Shell received the exclusive-grab keystroke.
        let s_ev = cs.poll_input().unwrap().unwrap();
        assert_eq!(s_ev.target_surface_id, shell_sid);
        assert_eq!(
            s_ev.event,
            InputEvent::Key {
                keycode: 65,
                modifiers: 4,
                pressed: true
            }
        );
        // Revoke hotkey cleanly.
        bb.revoke_capability(hk_cap_id).unwrap();
    });
}

#[test]
fn brokered_clipboard_isolation_and_secure_prompt_block() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));
    let mut ba = rig.connect_broker();
    let mut ca = rig.connect_compositor();
    let mut bs = rig.connect_broker();
    let mut cs = rig.connect_compositor();

    let (shell_id, mut bs, mut cs, mut ca, cw_h, cr_h) = rig.drive(move || {
        let (shell_id, shell_tok) = bs.authenticate().unwrap();
        cs.hello(shell_tok).unwrap();

        let (_, tok_a) = ba.authenticate().unwrap();
        let (_, _, cw_tok) = ba
            .request_capability(CapabilityScope::ClipboardWrite, 0)
            .unwrap();
        let (_, _, cr_tok) = ba
            .request_capability(CapabilityScope::ClipboardRead, 0)
            .unwrap();
        ca.hello(tok_a).unwrap();
        let cw_h = ca.activate_capability(cw_tok).unwrap();
        let cr_h = ca.activate_capability(cr_tok).unwrap();

        // Reading empty clipboard returns None; writing & reading works when authorized.
        assert_eq!(ca.get_clipboard(cr_h).unwrap(), None);
        ca.set_clipboard(cw_h, "text/plain", b"hello-aether".to_vec())
            .unwrap();
        assert_eq!(
            ca.get_clipboard(cr_h).unwrap(),
            Some(("text/plain".to_owned(), b"hello-aether".to_vec()))
        );
        // Wrong capability handle cannot read clipboard.
        assert!(matches!(
            ca.get_clipboard(cw_h),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        (shell_id, bs, cs, ca, cw_h, cr_h)
    });

    // Activate Trusted Shell SecurePrompt -> clipboard read & write MUST be blocked.
    assert!(rig.broker.elevate_trusted_shell(shell_id));
    let _cs = rig.drive(move || {
        let (_, _, cap) = bs
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::SecurePrompt,
                },
                0,
            )
            .unwrap();
        let h = cs.activate_capability(cap).unwrap();
        let (sh, _) = cs.create_surface(h, Stratum::SecurePrompt).unwrap();
        let buf = solid_shm_buffer(16, 16, 0xFFFF_EE00).unwrap();
        cs.commit_surface(CommitParams {
            surface_handle: sh,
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
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        cs
    });
    rig.compositor.step_frame();

    rig.drive(move || {
        assert!(matches!(
            ca.get_clipboard(cr_h),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        assert!(matches!(
            ca.set_clipboard(cw_h, "text/plain", b"overwrite".to_vec()),
            Err(ClientError::Denied {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
    });
}

#[test]
fn ephemeral_capture_after_many_frames_uses_synced_frame_seq() {
    let mut rig = TestRig::new(PolicyConfig::default(), CompositorConfig::headless(64, 64));

    // Advance compositor 100 frames before any ephemeral capture request is made.
    for _ in 0..100 {
        rig.compositor.step_frame();
        rig.broker.poll_once().unwrap();
    }

    let mut bc = rig.connect_broker();
    let mut cc = rig.connect_compositor();
    let (mut bc, mut cc, cap_id, cap_h) = rig.drive(move || {
        let (_, tok) = bc.authenticate().unwrap();
        let (cap_id, _, ctok) = bc
            .request_capability(CapabilityScope::CaptureOutput, 10)
            .unwrap();
        cc.hello(tok).unwrap();
        let cap_h = cc.activate_capability(ctok).unwrap();
        (bc, cc, cap_id, cap_h)
    });

    rig.compositor.step_frame();

    rig.drive(move || {
        let frame = cc
            .poll_capture(cap_h)
            .expect("ephemeral capture must not expire prematurely")
            .expect("captured frame");
        assert_eq!((frame.width, frame.height), (64, 64));
        bc.revoke_capability(cap_id).unwrap();
    });
}
