#![forbid(unsafe_code)]

//! Reproducible micro-benchmarks for Aether Core subsystems.

use std::os::fd::AsFd;
use std::time::Instant;

use aether_broker::{PolicyBroker, PolicyConfig};
use aether_client::{BrokerClient, CommitParams, CompositorClient, solid_shm_buffer};
use aether_compositor::{CompositorConfig, HeadlessCompositor};
use aether_gpu::{CompositeLayer, FrameRenderer, HybridRenderer, SoftwareRenderer};
use aether_input::{EV_REL, EV_SYN, EvdevTranslator, REL_X, REL_Y, RawEvdevEvent};
use aether_kms::{
    ColorPipeline, DisplayColorCaps, DmaBufDesc, DmaBufHeap, DmaBufPlane, FormatModifierPair,
    KmsOutput, KmsPlane, MockKmsBackend, PlanePromoter, PlaneType, ScanoutCandidate, fourcc,
    modifier,
};
use aether_profiles::{
    BoundaryBroker, CaptureInput, ConfidentialBounceChannel, DeltaStreamDecoder,
    DeltaStreamEncoder, HopMetadata, KeyedQuoteVerifier, PosePredictor, PoseSample,
    ReprojectionScheduler, TeeKind, VideoEncoder, VirtioSceneFragment, VmBoundaryPolicy, VmId,
};
use aether_shell::MasterStackTiler;
use aether_wire::{
    CapabilityScope, ColorMeta, ColorSpace, CompositorMsg, Handle, IdentityId, InputEvent,
    ProtectionFlags, Rect, SeqPacketStream, ShmRingConsumer, ShmRingProducer, Stratum, SurfaceInfo,
    Transform2D,
};

fn bench_compositor_frame_and_input(frames: usize) {
    let (b_ctl, c_ctl) = SeqPacketStream::pair().unwrap();
    let mut broker = PolicyBroker::new(None, Some(b_ctl), PolicyConfig::default()).unwrap();
    let mut comp =
        HeadlessCompositor::new(CompositorConfig::headless(640, 480), None, Some(c_ctl)).unwrap();
    let (bc_fd, bs_fd) = SeqPacketStream::pair().unwrap();
    let (cc_fd, cs_fd) = SeqPacketStream::pair().unwrap();
    broker.add_client_stream(bs_fd).unwrap();
    comp.add_client_stream(cs_fd).unwrap();

    let h = std::thread::spawn(move || {
        let mut bc = BrokerClient::from_stream(bc_fd);
        let mut cc = CompositorClient::from_stream(cc_fd);
        let (_, tok) = bc.authenticate().unwrap();
        let (_, _, cap) = bc
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .unwrap();
        cc.hello(tok).unwrap();
        let cap_h = cc.activate_capability(cap).unwrap();
        let (parent, _) = cc.create_surface(cap_h, Stratum::Normal).unwrap();
        let (child, _) = cc.create_subsurface(cap_h, parent, 1, true).unwrap();
        let pbuf = solid_shm_buffer(320, 240, 0xFF30_4050).unwrap();
        let cbuf = solid_shm_buffer(160, 120, 0xCC90_A0B0).unwrap();
        cc.commit_surface(CommitParams {
            surface_handle: parent,
            width: 320,
            height: 240,
            stride: 320 * 4,
            pos_x: 40,
            pos_y: 40,
            damage: Rect {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
            },
            clip: None,
            transform: Transform2D::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&pbuf),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        cc.commit_surface(CommitParams {
            surface_handle: child,
            width: 160,
            height: 120,
            stride: 160 * 4,
            pos_x: 16,
            pos_y: 16,
            damage: Rect {
                x: 0,
                y: 0,
                width: 160,
                height: 120,
            },
            clip: None,
            transform: Transform2D {
                scale_x_fp16: 65_536,
                scale_y_fp16: 65_536,
                rotation_deg: 0,
            },
            color: ColorMeta::default(),
            protection: ProtectionFlags::default(),
            semantics: Vec::new(),
            buffer: Some(&cbuf),
            acquire_fence: None,
            release_fence: None,
        })
        .unwrap();
        cc
    });
    while !h.is_finished() {
        let _ = broker.poll_once();
        let _ = comp.poll_once();
    }
    let _cc = h.join().unwrap();

    let t0 = Instant::now();
    for _ in 0..frames {
        let _ = comp.step_frame();
    }
    let frame_us = t0.elapsed().as_micros() as f64 / frames as f64;

    let input_iters = 50_000usize;
    let t1 = Instant::now();
    for i in 0..input_iters {
        comp.inject_hardware_input(InputEvent::PointerMove {
            x: 60 + (i as i32 % 100),
            y: 60 + (i as i32 % 100),
        });
    }
    let input_ns = t1.elapsed().as_nanos() as f64 / input_iters as f64;
    println!(
        "[bench] headless_640x480_subsurface ({frames} frames): {frame_us:.1} us/frame ({:.0} fps) | input_route={input_ns:.1} ns/ev",
        1e6 / frame_us
    );
}

fn bench_shm_ring_vs_seqpacket(iters: usize) {
    let msg = CompositorMsg::SetLayout {
        cap_handle: Handle(1),
        target_surface_id: 1,
        rect: Rect {
            x: 10,
            y: 20,
            width: 640,
            height: 480,
        },
        dry_run: true,
    };
    let encoded = msg.encode().unwrap();

    // 1. ShmRing push + pop + decode (zero syscall).
    let mut prod = ShmRingProducer::create(64 * 1024).unwrap();
    let fd = prod.as_fd().try_clone_to_owned().unwrap();
    let mut cons = ShmRingConsumer::attach(fd, 64 * 1024).unwrap();
    let mut out = Vec::with_capacity(256);

    let t0 = Instant::now();
    for _ in 0..iters {
        prod.try_push(&encoded).unwrap();
        cons.try_pop(&mut out).unwrap();
        let _ = CompositorMsg::decode(&out, 0).unwrap();
    }
    let ring_ns = t0.elapsed().as_nanos() as f64;

    // 2. SOCK_SEQPACKET send + recv + decode.
    let (a, b) = SeqPacketStream::pair().unwrap();
    let mut rx = [0u8; 256];
    let mut fds = Vec::new();
    let t1 = Instant::now();
    for _ in 0..iters {
        a.send_packet(&encoded, &[]).unwrap();
        let n = b.recv_packet(&mut rx, &mut fds).unwrap();
        let _ = CompositorMsg::decode(&rx[..n], fds.len()).unwrap();
    }
    let sock_ns = t1.elapsed().as_nanos() as f64;

    let ring_per_op = ring_ns / iters as f64;
    let sock_per_op = sock_ns / iters as f64;
    println!(
        "[bench] ipc_transport ({iters} iters): shm_ring={ring_per_op:.1} ns/op ({:.2} Mops/s) | seqpacket={sock_per_op:.1} ns/op ({:.2} Mops/s) | speedup={:.2}x",
        1e3 / ring_per_op,
        1e3 / sock_per_op,
        sock_per_op / ring_per_op
    );
}

fn bench_kms_color_and_plane_promotion() {
    let pipe = ColorPipeline::build(
        ColorMeta {
            color_space: ColorSpace::Bt2020Pq,
            max_luminance_nits: 1000,
            sdr_white_nits: 203,
        },
        DisplayColorCaps::sdr_srgb(),
    );
    let n = 640 * 480;
    let src = vec![0xFFA0_8060u32; n];
    let mut dst = vec![0u32; n];
    let iters = 10;
    let t0 = Instant::now();
    for _ in 0..iters {
        pipe.apply_argb8888(&src, &mut dst);
    }
    let ms_per_frame = t0.elapsed().as_secs_f64() * 1e3 / iters as f64;
    let mpix_per_s = (n as f64 / 1e6) / (ms_per_frame / 1e3);

    let fmt = FormatModifierPair {
        fourcc: fourcc::XRGB8888,
        modifier: modifier::LINEAR,
    };
    let output = KmsOutput {
        crtc_id: 1,
        connector_id: 2,
        width: 1920,
        height: 1080,
        refresh_mhz: 120_000,
        vrr_capable: true,
        planes: (10..14)
            .map(|id| KmsPlane {
                plane_id: id,
                kind: if id == 10 {
                    PlaneType::Primary
                } else {
                    PlaneType::Overlay
                },
                supported_formats: vec![fmt],
                supports_protected: id == 11,
                supports_scaling: true,
            })
            .collect(),
    };
    let cands: Vec<ScanoutCandidate> = (1..=4u64)
        .map(|sid| ScanoutCandidate {
            surface_id: sid,
            stratum: Stratum::Normal,
            dst_rect: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            buffer: DmaBufDesc {
                fourcc: fourcc::XRGB8888,
                modifier: modifier::LINEAR,
                width: 1920,
                height: 1080,
                planes: vec![DmaBufPlane {
                    offset: 0,
                    stride: 1920 * 4,
                    size_bytes: 1920 * 1080 * 4,
                }],
                heap: if sid == 2 {
                    DmaBufHeap::ProtectedSecure
                } else {
                    DmaBufHeap::DeviceLocal
                },
                provenance_identity: IdentityId(sid),
            },
        })
        .collect();
    let mut backend = MockKmsBackend::new(3);
    let plan_iters = 10_000;
    let t1 = Instant::now();
    for _ in 0..plan_iters {
        let _ = PlanePromoter::plan_frame(&output, &cands, &mut backend);
    }
    let plan_ns = t1.elapsed().as_nanos() as f64 / plan_iters as f64;
    println!(
        "[bench] kms_color_pq_to_sdr (640x480): {ms_per_frame:.2} ms/frame ({mpix_per_s:.1} Mpix/s) | plane_promote={plan_ns:.1} ns/frame"
    );
}

fn bench_profile_a_delta_capture() {
    let (w, h) = (640u32, 480u32);
    let mut enc = DeltaStreamEncoder::new(w, h);
    let mut dec = DeltaStreamDecoder::new(w, h);
    let mut frame = vec![0xFF18_2028u32; (w * h) as usize];
    let key = enc
        .encode_frame(&CaptureInput {
            frame_seq: 1,
            pts_ns: 0,
            width: w,
            height: h,
            pixels: &frame,
            damage: &[],
            redacted: false,
            force_keyframe: true,
        })
        .unwrap();
    dec.decode_packet(&key).unwrap();

    let dmg = [Rect {
        x: 64,
        y: 64,
        width: 128,
        height: 64,
    }];
    let iters = 1_000usize;
    let mut total_bytes = 0usize;
    let t0 = Instant::now();
    for i in 0..iters {
        let color = 0xFF00_0000 | ((i as u32) << 8) | 0x55;
        for y in 64..128 {
            for x in 64..192 {
                frame[y * w as usize + x] = color;
            }
        }
        let pkt = enc
            .encode_frame(&CaptureInput {
                frame_seq: (i + 2) as u64,
                pts_ns: ((i + 2) as u64) * 16_666_666,
                width: w,
                height: h,
                pixels: &frame,
                damage: &dmg,
                redacted: false,
                force_keyframe: false,
            })
            .unwrap();
        total_bytes += pkt.payload.len();
        dec.decode_packet(&pkt).unwrap();
    }
    let us_per_frame = t0.elapsed().as_micros() as f64 / iters as f64;
    let avg_bytes = total_bytes as f64 / iters as f64;
    let raw_bytes = (w * h * 4) as f64;
    println!(
        "[bench] profile_a_delta_640x480 ({iters} frames): {us_per_frame:.1} us/frame | avg_payload={avg_bytes:.0} B (ratio {:.0}x)",
        raw_bytes / avg_bytes.max(1.0)
    );
}

fn bench_profile_b_boundary_broker() {
    let mut bb = BoundaryBroker::new();
    let vm = VmId(1);
    bb.register_vm(vm, VmBoundaryPolicy::default());
    bb.bind_guest_surface(vm, 1).unwrap();

    let frag = VirtioSceneFragment {
        vm_id: vm,
        guest_surface_id: 1,
        resource_id: 7,
        acquire_point: 1,
        release_point: 2,
        rect: Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        color: ColorMeta::default(),
        protection: ProtectionFlags::default(),
        hop: HopMetadata {
            hop_depth: 0,
            max_hops: 3,
            remaining_budget_ns: 16_000_000,
            direct_passthrough_preferred: false,
        },
    };
    let iters = 50_000usize;
    let t0 = Instant::now();
    for i in 0..iters {
        let wire = frag.encode();
        let dec = VirtioSceneFragment::decode(&wire).unwrap();
        let _ = dec.hop.advance(1_000_000).unwrap();
        let cap_id = aether_wire::CapabilityId((i + 1) as u64);
        let _ = bb
            .translate_guest_capability(
                vm,
                cap_id,
                CapabilityScope::CaptureSurface {
                    target_surface_id: 1,
                },
            )
            .unwrap();
        let _ = bb.revoke_guest_capability(vm, cap_id).unwrap();
    }
    let ns_per_op = t0.elapsed().as_nanos() as f64 / iters as f64;
    println!("[bench] profile_b_virtio_boundary ({iters} iters): {ns_per_op:.1} ns/op");
}

fn bench_profile_c_and_d() {
    let meas = [0x42u8; 32];
    let att_key = [0x77u8; 32];
    let sess_key = [0x99u8; 32];
    let nonce = [0x11u8; 16];
    let verifier = KeyedQuoteVerifier::new(TeeKind::AmdSevSnp, meas, att_key);
    let quote = KeyedQuoteVerifier::sign_quote(TeeKind::AmdSevSnp, meas, nonce, &att_key);

    let mut tx = ConfidentialBounceChannel::new(sess_key);
    let mut rx = ConfidentialBounceChannel::new(sess_key);
    tx.attest(&verifier, &quote, &nonce).unwrap();
    rx.attest(&verifier, &quote, &nonce).unwrap();

    let payload = vec![0x5Au8; 64 * 1024];
    let c_iters = 500usize;
    let t0 = Instant::now();
    for _ in 0..c_iters {
        let env = tx.seal(&payload).unwrap();
        let _ = rx.open(&env).unwrap();
    }
    let c_us = t0.elapsed().as_micros() as f64 / c_iters as f64;
    let mb_s = (payload.len() as f64 / (1024.0 * 1024.0)) / (c_us / 1e6);

    let mut pred = PosePredictor::new(8, 50_000_000);
    pred.push_sample(PoseSample {
        timestamp_ns: 1_000_000_000,
        position: [0.0, 1.6, 0.0],
        orientation: [0.0, 0.0, 0.0, 1.0],
        linear_velocity: [1.5, 0.0, -0.5],
        angular_velocity: [0.1, 0.8, -0.2],
    });
    let sched = ReprojectionScheduler::new(90, 1_500_000, 3_000_000);
    let d_iters = 100_000usize;
    let t1 = Instant::now();
    for i in 0..d_iters {
        let timing = sched.plan_next_frame(1_000_000_000 + (i as u64) * 1_000);
        let _ = pred.predict_pose(timing.predicted_display_ns).unwrap();
    }
    let d_ns = t1.elapsed().as_nanos() as f64 / d_iters as f64;
    println!(
        "[bench] profile_c_bounce_64KiB ({c_iters} iters): {c_us:.1} us/op ({mb_s:.1} MiB/s) | profile_d_xr_pose={d_ns:.1} ns/op"
    );
}

fn bench_desktop_input_and_tiler() {
    let mut tr = EvdevTranslator::new(1920, 1080);
    let batch: Vec<u8> = [
        RawEvdevEvent {
            tv_sec: 1,
            tv_usec: 0,
            ev_type: EV_REL,
            code: REL_X,
            value: 3,
        },
        RawEvdevEvent {
            tv_sec: 1,
            tv_usec: 0,
            ev_type: EV_REL,
            code: REL_Y,
            value: -2,
        },
        RawEvdevEvent {
            tv_sec: 1,
            tv_usec: 0,
            ev_type: EV_SYN,
            code: 0,
            value: 0,
        },
    ]
    .iter()
    .flat_map(|e| e.to_bytes())
    .collect();

    let ev_iters = 50_000usize;
    let t0 = Instant::now();
    for _ in 0..ev_iters {
        let _ = tr.feed_bytes(&batch);
    }
    let ev_ns = t0.elapsed().as_nanos() as f64 / ev_iters as f64;

    let tiler = MasterStackTiler::new(1920, 1080);
    let surfaces: Vec<SurfaceInfo> = (1..=8u64)
        .map(|id| SurfaceInfo {
            surface_id: id,
            stratum: Stratum::Normal,
            parent_id: None,
            width: 640,
            height: 480,
            pos_x: 0,
            pos_y: 0,
            focused: id == 1,
            fullscreen_requested: false,
        })
        .collect();
    let tile_iters = 50_000usize;
    let t1 = Instant::now();
    for _ in 0..tile_iters {
        let _ = tiler.compute_layout(&surfaces);
    }
    let tile_ns = t1.elapsed().as_nanos() as f64 / tile_iters as f64;
    println!(
        "[bench] desktop_evdev_and_tiler (50000 iters): evdev_batch={ev_ns:.1} ns/op | tile_8_wins={tile_ns:.1} ns/layout"
    );
}

fn bench_gpu_and_damage_clipped_renderer() {
    let mut hybrid = HybridRenderer::auto();
    let caps = hybrid.capabilities();
    let mut sw = SoftwareRenderer;

    let (w, h) = (1280u32, 720u32);
    let win_pixels = vec![0xFF33_66AAu32; 640 * 360];
    let layers = [CompositeLayer {
        dst_x: 100,
        dst_y: 80,
        dst_w: 640,
        dst_h: 360,
        src_w: 640,
        src_h: 360,
        pixels: &win_pixels,
        color: ColorMeta::default(),
        redact: false,
    }];
    let mut fb = vec![0u32; (w * h) as usize];
    let full_iters = 200usize;
    let t0 = Instant::now();
    for _ in 0..full_iters {
        hybrid
            .render_frame(w, h, 0xFF10_1418, DisplayColorCaps::sdr_srgb(), &layers, None, &mut fb)
            .unwrap();
    }
    let full_us = t0.elapsed().as_micros() as f64 / full_iters as f64;

    let dmg = Some(Rect {
        x: 100,
        y: 80,
        width: 128,
        height: 64,
    });
    let dmg_iters = 2_000usize;
    let t1 = Instant::now();
    for _ in 0..dmg_iters {
        sw.render_frame(w, h, 0xFF10_1418, DisplayColorCaps::sdr_srgb(), &layers, dmg, &mut fb)
            .unwrap();
    }
    let dmg_us = t1.elapsed().as_micros() as f64 / dmg_iters as f64;
    println!(
        "[bench] renderer_1280x720 (backend={}): full_frame={full_us:.1} us ({:.0} fps) | damage_128x64={dmg_us:.1} us ({:.0} fps)",
        caps.backend_name,
        1e6 / full_us,
        1e6 / dmg_us
    );
}

fn main() {
    bench_shm_ring_vs_seqpacket(50_000);
    bench_compositor_frame_and_input(500);
    bench_kms_color_and_plane_promotion();
    bench_profile_a_delta_capture();
    bench_profile_b_boundary_broker();
    bench_profile_c_and_d();
    bench_desktop_input_and_tiler();
    bench_gpu_and_damage_clipped_renderer();
}
