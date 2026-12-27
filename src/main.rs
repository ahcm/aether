#![forbid(unsafe_code)]

use std::thread;
use std::time::Duration;

use aether_broker::{PolicyBroker, PolicyConfig};
use aether_client::{BrokerClient, CommitParams, CompositorClient, solid_shm_buffer};
use aether_compositor::{CompositorConfig, HeadlessCompositor};
use aether_wire::{
    CapabilityScope, ColorMeta, ProtectionFlags, Rect, SeqPacketStream, Stratum, SyncFence,
    Transform2D,
};

fn main() -> std::io::Result<()> {
    let (broker_ctl, comp_ctl) = SeqPacketStream::pair()?;
    let mut broker = PolicyBroker::new(None, Some(broker_ctl), PolicyConfig::default())?;
    let mut compositor =
        HeadlessCompositor::new(CompositorConfig::headless(128, 128), None, Some(comp_ctl))?;

    let (b_client_fd, b_server_fd) = SeqPacketStream::pair()?;
    let (c_client_fd, c_server_fd) = SeqPacketStream::pair()?;
    broker.add_client_stream(b_server_fd)?;
    compositor.add_client_stream(c_server_fd)?;

    let client_thread = thread::spawn(move || {
        let mut bc = BrokerClient::from_stream(b_client_fd);
        let mut cc = CompositorClient::from_stream(c_client_fd);

        let (identity, session_token) = bc.authenticate().expect("authenticate");
        let (_, _, cap_token) = bc
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .expect("grant surface cap");

        cc.hello(session_token).expect("hello");
        let cap_handle = cc.activate_capability(cap_token).expect("activate cap");
        let (surface_handle, surface_id) = cc
            .create_surface(cap_handle, Stratum::Normal)
            .expect("create surface");

        let buf = solid_shm_buffer(32, 32, 0xFF22_88EE).expect("shm");
        let acq = SyncFence::create().expect("acq fence");
        let rel = SyncFence::create().expect("rel fence");
        acq.signal().expect("signal acq");

        cc.commit_surface(CommitParams {
            surface_handle,
            width: 32,
            height: 32,
            stride: 128,
            pos_x: 16,
            pos_y: 16,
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
            buffer: Some(&buf),
            acquire_fence: Some(&acq),
            release_fence: Some(&rel),
        })
        .expect("commit");

        (identity, surface_id, rel, cc)
    });

    while !client_thread.is_finished() {
        let b = broker.poll_once()?;
        let c = compositor.poll_once()?;
        if b == 0 && c == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }
    let _ = broker.poll_once()?;
    let _ = compositor.poll_once()?;

    let (identity, surface_id, rel_fence, _cc) = client_thread.join().expect("client thread");
    let stats = compositor.step_frame();
    println!(
        "aether headless ok: identity={} surface_id={} frame={} ts_ns={} pixel(20,20)=0x{:08X} release_signaled={}",
        identity.0,
        surface_id,
        stats.frame_seq,
        stats.timestamp_ns,
        compositor.pixel(20, 20),
        rel_fence.is_signaled()?
    );
    Ok(())
}
