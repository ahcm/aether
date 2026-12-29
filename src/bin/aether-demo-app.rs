#![forbid(unsafe_code)]

//! `aether-demo-app`: Native interactive Aether client window.
//! Responds to pointer motion (live crosshair) and clicks (cycles window accent color).

use std::env;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_wire::{
    CapabilityScope, ColorMeta, InputEvent, ProtectionFlags, Rect, ShmMemfd, Stratum, SyncFence,
    Transform2D, install_termination_handler,
};

const PALETTE: [u32; 4] = [0xFF1E_3A5F, 0xFF1F_4E3D, 0xFF4A_2545, 0xFF5C_3A21];

fn render_window(buf: &mut [u8], w: u32, h: u32, bg: u32, px: i32, py: i32) {
    let border = 0xFF38_BDF8u32.to_le_bytes();
    let bg_b = bg.to_le_bytes();
    let dot = 0xFFFF_D166u32.to_le_bytes();
    for y in 0..h {
        for x in 0..w {
            let off = ((y * w + x) * 4) as usize;
            if x < 2 || y < 2 || x + 2 >= w || y + 2 >= h {
                buf[off..off + 4].copy_from_slice(&border);
            } else if (x as i32 - px).abs() <= 4 && (y as i32 - py).abs() <= 4 {
                buf[off..off + 4].copy_from_slice(&dot);
            } else {
                buf[off..off + 4].copy_from_slice(&bg_b);
            }
        }
    }
}

fn main() -> std::io::Result<()> {
    for arg in env::args().skip(1) {
        if matches!(arg.as_str(), "-h" | "--help") {
            println!("aether-demo-app - Native interactive Aether client demo (Esc to quit)");
            println!("Uses AETHER_BROKER_SOCKET and AETHER_COMPOSITOR_SOCKET.");
            return Ok(());
        }
    }
    let broker_sock = PathBuf::from(
        env::var("AETHER_BROKER_SOCKET").unwrap_or_else(|_| "/tmp/aether-session/broker.sock".to_owned()),
    );
    let comp_sock = PathBuf::from(
        env::var("AETHER_COMPOSITOR_SOCKET")
            .unwrap_or_else(|_| "/tmp/aether-session/compositor.sock".to_owned()),
    );
    let terminate = install_termination_handler();

    let mut bc = BrokerClient::connect(&broker_sock)?;
    let mut cc = CompositorClient::connect(&comp_sock)?;
    let (_, tok) = bc.authenticate().expect("demo auth");
    let (_, _, cap_tok) = bc
        .request_capability(
            CapabilityScope::CreateSurface {
                max_stratum: Stratum::Normal,
            },
            0,
        )
        .expect("demo surface cap");
    thread::sleep(Duration::from_millis(15));
    cc.hello(tok).expect("demo hello");
    let cap_h = cc.activate_capability(cap_tok).expect("activate cap");
    let (surf_h, _) = cc.create_surface(cap_h, Stratum::Normal).expect("surface");

    let (w, h) = (480u32, 320u32);
    let mut color_idx = 0usize;
    let mut cursor = (w as i32 / 2, h as i32 / 2);
    let mut dirty = true;

    while !terminate.load(Ordering::Acquire) {
        while let Ok(Some(deliv)) = cc.poll_input() {
            match deliv.event {
                InputEvent::PointerMove { x, y } => {
                    cursor = (x, y);
                    dirty = true;
                }
                InputEvent::PointerButton { pressed: true, .. } => {
                    color_idx = (color_idx + 1) % PALETTE.len();
                    dirty = true;
                }
                InputEvent::Key {
                    keycode: 1, // ESC
                    pressed: true,
                    ..
                } => return Ok(()),
                _ => {}
            }
        }

        if dirty {
            let shm = ShmMemfd::create((w * h * 4) as usize)?;
            {
                let mut map = shm.map_mut()?;
                render_window(
                    map.as_mut_slice(),
                    w,
                    h,
                    PALETTE[color_idx],
                    cursor.0,
                    cursor.1,
                );
            }
            let acq = SyncFence::create()?;
            acq.signal()?;
            let _ = cc.commit_surface(CommitParams {
                surface_handle: surf_h,
                width: w,
                height: h,
                stride: w * 4,
                pos_x: 20,
                pos_y: 40,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
                clip: None,
                transform: Transform2D::default(),
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&shm),
                acquire_fence: Some(&acq),
                release_fence: None,
            });
            dirty = false;
        }
        thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}
