#![forbid(unsafe_code)]

//! Isolated Wayland-to-Aether Rootless Compatibility Bridge.
//!
//! Speaks the native Wayland binary wire protocol (`AF_UNIX` `SOCK_STREAM` + `SCM_RIGHTS`) for:
//! - Core: `wl_display`, `wl_registry`, `wl_compositor`, `wl_shm`/`wl_shm_pool`/`wl_buffer`,
//!   `wl_surface`, `wl_output` (v4), `wl_seat` (v5, `wl_pointer`, `wl_keyboard` + XKB v1 memfd).
//! - Shell & Decorations: `xdg_wm_base`/`xdg_surface`/`xdg_toplevel`, `zxdg_decoration_manager_v1`.
//! - Zero-Copy Buffers: `zwp_linux_dmabuf_v1` (v3) validated via `aether-kms`.
//! - Clipboard: `wl_data_device_manager` (v3) bridged to Aether capability-gated clipboard.
//!
//! Security isolation: each Wayland client runs under an attenuated Aether sub-identity
//! restricted to `CreateSurface { max_stratum: Normal }` plus optional brokered clipboard
//! capabilities (blocked automatically while `SecurePrompt` or `SessionLock` is active).

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_kms::{
    DmaBufDesc, DmaBufHeap, DmaBufPlane, FormatCaps, FormatModifierPair, fourcc, modifier,
    validate_dmabuf_import,
};
use aether_wire::{
    BufferFormatMeta, CapabilityScope, ColorMeta, Handle, IdentityId, InputEvent, ProtectionFlags,
    Rect, ShmMemfd, Stratum, SyncFence, Transform2D, UnixStreamFd, UnixStreamListener,
};

pub const WL_DISPLAY_ID: u32 = 1;
pub const WL_SHM_FORMAT_ARGB8888: u32 = 0;
pub const WL_SHM_FORMAT_XRGB8888: u32 = 1;
pub const ZXDG_DECORATION_MODE_SERVER_SIDE: u32 = 2;

pub const GLOBAL_WL_COMPOSITOR: u32 = 1;
pub const GLOBAL_WL_SHM: u32 = 2;
pub const GLOBAL_XDG_WM_BASE: u32 = 3;
pub const GLOBAL_WL_SEAT: u32 = 4;
pub const GLOBAL_WL_OUTPUT: u32 = 5;
pub const GLOBAL_ZXDG_DECORATION_MANAGER: u32 = 6;
pub const GLOBAL_ZWP_LINUX_DMABUF: u32 = 7;
pub const GLOBAL_WL_DATA_DEVICE_MANAGER: u32 = 8;

/// Minimal valid XKB v1 US QWERTY keymap delivered over `wl_keyboard::keymap`.
const MINIMAL_XKB_KEYMAP: &str = concat!(
    "xkb_keymap {\n",
    "xkb_keycodes \"evdev\" { minimum = 8; maximum = 255; <ESC> = 9; <AD01> = 24; <AC01> = 38; <RTRN> = 36; <SPCE> = 65; <LFSH> = 50; <LCTL> = 37; <LALT> = 64; };\n",
    "xkb_types \"basic\" { virtual_modifiers NumLock; type \"ONE_LEVEL\" { modifiers = none; }; type \"ALPHABETIC\" { modifiers = Shift; map[Shift] = Level2; }; };\n",
    "xkb_compatibility \"basic\" { interpret Any+AnyOf(all) { action= SetMods(modifiers=modMapMods,clearLocks); }; };\n",
    "xkb_symbols \"us\" { key <ESC> { [ Escape ] }; key <AD01> { [ q, Q ] }; key <AC01> { [ a, A ] }; key <RTRN> { [ Return ] }; key <SPCE> { [ space ] }; key <LFSH> { [ Shift_L ] }; key <LCTL> { [ Control_L ] }; key <LALT> { [ Alt_L ] }; modifier_map Shift { <LFSH> }; modifier_map Control { <LCTL> }; modifier_map Mod1 { <LALT> }; };\n",
    "};\n\0"
);

/// Encodes one Wayland wire message: `[obj_id: u32][size: u16 << 16 | opcode: u16][args...]`.
pub fn wl_encode_msg(obj_id: u32, opcode: u16, args: &[u8]) -> Vec<u8> {
    let size = (8 + args.len()) as u16;
    let word1 = ((size as u32) << 16) | u32::from(opcode);
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&obj_id.to_le_bytes());
    out.extend_from_slice(&word1.to_le_bytes());
    out.extend_from_slice(args);
    out
}

pub fn wl_put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn wl_put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub fn wl_put_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len_nul = (bytes.len() + 1) as u32;
    wl_put_u32(out, len_nul);
    out.extend_from_slice(bytes);
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

pub fn wl_put_array(out: &mut Vec<u8>, data: &[u8]) {
    wl_put_u32(out, data.len() as u32);
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn wl_get_u32(buf: &[u8], off: &mut usize) -> Option<u32> {
    if *off + 4 > buf.len() {
        return None;
    }
    let v = u32::from_le_bytes(buf[*off..*off + 4].try_into().ok()?);
    *off += 4;
    Some(v)
}

fn wl_get_i32(buf: &[u8], off: &mut usize) -> Option<i32> {
    wl_get_u32(buf, off).map(|u| u as i32)
}

fn wl_get_str(buf: &[u8], off: &mut usize) -> Option<String> {
    let len = wl_get_u32(buf, off)? as usize;
    if len == 0 || *off + len > buf.len() {
        return None;
    }
    let raw = &buf[*off..*off + len - 1];
    let padded = (len + 3) & !3;
    if *off + padded > buf.len() {
        return None;
    }
    *off += padded;
    std::str::from_utf8(raw).ok().map(str::to_owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WlObject {
    Display,
    Registry,
    Compositor,
    Shm,
    ShmPool,
    Buffer,
    Surface,
    Region,
    XdgWmBase,
    XdgSurface { wl_surface_id: u32 },
    XdgToplevel { xdg_surface_id: u32 },
    Seat,
    Pointer,
    Keyboard,
    Output,
    DecorationManager,
    ToplevelDecoration,
    LinuxDmabuf,
    LinuxBufferParams,
    DataDeviceManager,
    DataSource,
    DataDevice,
    DataOffer,
}

struct ShmPoolState {
    shm: ShmMemfd,
}

enum BufferBacking {
    Shm {
        pool_id: u32,
        offset: usize,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    },
    DmaBuf {
        shm: ShmMemfd,
        desc: DmaBufDesc,
    },
}

struct DmaBufParamsState {
    plane0_fd: Option<OwnedFd>,
    plane0_offset: u32,
    plane0_stride: u32,
    modifier: u64,
}

struct DataSourceState {
    mimes: Vec<String>,
}

struct DataOfferState {
    mime: String,
    data: Vec<u8>,
}

struct WlSurfaceState {
    aether_handle: Handle,
    aether_surface_id: u64,
    pending_buffer: Option<u32>,
    pending_damage: Option<Rect>,
    pending_frame_cb: Option<u32>,
    inflight_releases: Vec<(u32, SyncFence)>,
}

struct WaylandClientSession {
    stream: UnixStreamFd,
    rx_buf: Vec<u8>,
    rx_fds: VecDeque<OwnedFd>,
    objects: HashMap<u32, WlObject>,
    pools: HashMap<u32, ShmPoolState>,
    buffers: HashMap<u32, BufferBacking>,
    dmabuf_params: HashMap<u32, DmaBufParamsState>,
    data_sources: HashMap<u32, DataSourceState>,
    data_offers: HashMap<u32, DataOfferState>,
    surfaces: HashMap<u32, WlSurfaceState>,
    aether_to_wl_surface: HashMap<u64, u32>,
    pointer_id: Option<u32>,
    keyboard_id: Option<u32>,
    data_device_id: Option<u32>,
    serial: u32,
    next_server_id: u32,
    output_width: u32,
    output_height: u32,
    aether_cc: CompositorClient,
    aether_identity: IdentityId,
    aether_surf_cap: Handle,
    aether_clip_read: Option<Handle>,
    aether_clip_write: Option<Handle>,
}

impl WaylandClientSession {
    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    fn alloc_server_id(&mut self) -> u32 {
        let id = self.next_server_id;
        self.next_server_id = self.next_server_id.wrapping_add(1);
        id
    }

    fn send_event(&self, obj_id: u32, opcode: u16, args: &[u8]) {
        let msg = wl_encode_msg(obj_id, opcode, args);
        let _ = self.stream.send_bytes(&msg, &[]);
    }

    fn send_event_with_fd(&self, obj_id: u32, opcode: u16, args: &[u8], fd: BorrowedFd<'_>) {
        let msg = wl_encode_msg(obj_id, opcode, args);
        let _ = self.stream.send_bytes(&msg, &[fd]);
    }

    fn supported_dmabuf_caps() -> FormatCaps {
        FormatCaps {
            supported: vec![
                FormatModifierPair {
                    fourcc: fourcc::ARGB8888,
                    modifier: modifier::LINEAR,
                },
                FormatModifierPair {
                    fourcc: fourcc::XRGB8888,
                    modifier: modifier::LINEAR,
                },
                FormatModifierPair {
                    fourcc: fourcc::ARGB8888,
                    modifier: modifier::AMD_GFX11_DCC,
                },
                FormatModifierPair {
                    fourcc: fourcc::XRGB8888,
                    modifier: modifier::I915_Y_TILED,
                },
            ],
            allow_protected_heap: false,
            max_width: 4096,
            max_height: 4096,
        }
    }

    fn push_clipboard_selection_offer(&mut self) {
        let (Some(dd_id), Some(cr_h)) = (self.data_device_id, self.aether_clip_read) else {
            return;
        };
        if let Ok(Some((mime, data))) = self.aether_cc.get_clipboard(cr_h) {
            let offer_id = self.alloc_server_id();
            self.objects.insert(offer_id, WlObject::DataOffer);
            self.data_offers.insert(
                offer_id,
                DataOfferState {
                    mime: mime.clone(),
                    data,
                },
            );
            let mut a1 = Vec::new();
            wl_put_u32(&mut a1, offer_id);
            self.send_event(dd_id, 0, &a1); // wl_data_device::data_offer

            let mut a2 = Vec::new();
            wl_put_str(&mut a2, &mime);
            self.send_event(offer_id, 0, &a2); // wl_data_offer::offer

            let mut a3 = Vec::new();
            wl_put_u32(&mut a3, offer_id);
            self.send_event(dd_id, 5, &a3); // wl_data_device::selection
        }
    }

    fn poll_aether_feedback_and_input(&mut self) {
        // Release Wayland buffers whose Aether explicit release_fence has signaled.
        let mut to_release = Vec::new();
        for surf in self.surfaces.values_mut() {
            surf.inflight_releases.retain(|(buf_id, fence)| {
                if fence.is_signaled().unwrap_or(false) {
                    to_release.push(*buf_id);
                    false
                } else {
                    true
                }
            });
        }
        for buf_id in to_release {
            self.send_event(buf_id, 0, &[]); // wl_buffer::release
        }

        // Forward Aether input events to wl_pointer / wl_keyboard.
        for _ in 0..16 {
            let Ok(Some(deliv)) = self.aether_cc.poll_input() else {
                break;
            };
            match deliv.event {
                InputEvent::PointerMove { x, y } => {
                    if let Some(pid) = self.pointer_id {
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, 0);
                        wl_put_i32(&mut args, x << 8);
                        wl_put_i32(&mut args, y << 8);
                        self.send_event(pid, 2, &args); // wl_pointer::motion
                        self.send_event(pid, 5, &[]); // wl_pointer::frame
                    }
                }
                InputEvent::PointerButton { button, pressed } => {
                    if let Some(pid) = self.pointer_id {
                        let serial = self.next_serial();
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, serial);
                        wl_put_u32(&mut args, 0);
                        wl_put_u32(&mut args, button);
                        wl_put_u32(&mut args, u32::from(pressed));
                        self.send_event(pid, 3, &args);
                        self.send_event(pid, 5, &[]);
                    }
                }
                InputEvent::Key {
                    keycode, pressed, ..
                } => {
                    if let Some(kid) = self.keyboard_id {
                        let serial = self.next_serial();
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, serial);
                        wl_put_u32(&mut args, 0);
                        wl_put_u32(&mut args, keycode);
                        wl_put_u32(&mut args, u32::from(pressed));
                        self.send_event(kid, 3, &args);
                    }
                }
            }
        }
    }

    fn poll_wayland(&mut self) -> bool {
        let mut tmp = [0u8; 4096];
        let mut fds = Vec::new();
        loop {
            match self.stream.recv_bytes(&mut tmp, &mut fds) {
                Ok(0) => return false,
                Ok(n) => {
                    self.rx_buf.extend_from_slice(&tmp[..n]);
                    self.rx_fds.extend(fds.drain(..));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            }
        }

        while self.rx_buf.len() >= 8 {
            let obj_id = u32::from_le_bytes(self.rx_buf[0..4].try_into().unwrap());
            let word1 = u32::from_le_bytes(self.rx_buf[4..8].try_into().unwrap());
            let opcode = (word1 & 0xFFFF) as u16;
            let size = (word1 >> 16) as usize;
            if size < 8 || size > 65536 {
                return false;
            }
            if self.rx_buf.len() < size {
                break;
            }
            let payload: Vec<u8> = self.rx_buf[8..size].to_vec();
            self.rx_buf.drain(..size);
            self.dispatch_request(obj_id, opcode, &payload);
        }
        true
    }

    fn dispatch_request(&mut self, obj_id: u32, opcode: u16, payload: &[u8]) {
        let Some(&obj) = self.objects.get(&obj_id) else {
            return;
        };
        let mut off = 0usize;
        match (obj, opcode) {
            // wl_display::sync(callback: new_id)
            (WlObject::Display, 0) => {
                if let Some(cb_id) = wl_get_u32(payload, &mut off) {
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, self.next_serial());
                    self.send_event(cb_id, 0, &args);
                    let mut del = Vec::new();
                    wl_put_u32(&mut del, cb_id);
                    self.send_event(WL_DISPLAY_ID, 1, &del);
                }
            }
            // wl_display::get_registry(registry: new_id)
            (WlObject::Display, 1) => {
                if let Some(reg_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(reg_id, WlObject::Registry);
                    for (name, iface, ver) in [
                        (GLOBAL_WL_COMPOSITOR, "wl_compositor", 4u32),
                        (GLOBAL_WL_SHM, "wl_shm", 1u32),
                        (GLOBAL_XDG_WM_BASE, "xdg_wm_base", 2u32),
                        (GLOBAL_WL_SEAT, "wl_seat", 5u32),
                        (GLOBAL_WL_OUTPUT, "wl_output", 4u32),
                        (
                            GLOBAL_ZXDG_DECORATION_MANAGER,
                            "zxdg_decoration_manager_v1",
                            1u32,
                        ),
                        (GLOBAL_ZWP_LINUX_DMABUF, "zwp_linux_dmabuf_v1", 3u32),
                        (GLOBAL_WL_DATA_DEVICE_MANAGER, "wl_data_device_manager", 3u32),
                    ] {
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, name);
                        wl_put_str(&mut args, iface);
                        wl_put_u32(&mut args, ver);
                        self.send_event(reg_id, 0, &args);
                    }
                }
            }
            // wl_registry::bind(name, interface, version, new_id)
            (WlObject::Registry, 0) => {
                let Some(name) = wl_get_u32(payload, &mut off) else { return };
                let Some(_iface) = wl_get_str(payload, &mut off) else { return };
                let Some(_ver) = wl_get_u32(payload, &mut off) else { return };
                let Some(new_id) = wl_get_u32(payload, &mut off) else { return };
                match name {
                    GLOBAL_WL_COMPOSITOR => {
                        self.objects.insert(new_id, WlObject::Compositor);
                    }
                    GLOBAL_WL_SHM => {
                        self.objects.insert(new_id, WlObject::Shm);
                        for fmt in [WL_SHM_FORMAT_ARGB8888, WL_SHM_FORMAT_XRGB8888] {
                            let mut args = Vec::new();
                            wl_put_u32(&mut args, fmt);
                            self.send_event(new_id, 0, &args);
                        }
                    }
                    GLOBAL_XDG_WM_BASE => {
                        self.objects.insert(new_id, WlObject::XdgWmBase);
                    }
                    GLOBAL_WL_SEAT => {
                        self.objects.insert(new_id, WlObject::Seat);
                        let mut caps = Vec::new();
                        wl_put_u32(&mut caps, 1 | 2);
                        self.send_event(new_id, 0, &caps);
                        let mut sname = Vec::new();
                        wl_put_str(&mut sname, "aether-seat0");
                        self.send_event(new_id, 1, &sname);
                    }
                    GLOBAL_WL_OUTPUT => {
                        self.objects.insert(new_id, WlObject::Output);
                        // wl_output::geometry (opcode 0)
                        let mut g = Vec::new();
                        wl_put_i32(&mut g, 0);
                        wl_put_i32(&mut g, 0);
                        wl_put_i32(&mut g, 340);
                        wl_put_i32(&mut g, 190);
                        wl_put_i32(&mut g, 0);
                        wl_put_str(&mut g, "Aether");
                        wl_put_str(&mut g, "Aether-Display");
                        wl_put_i32(&mut g, 0);
                        self.send_event(new_id, 0, &g);
                        // wl_output::mode (opcode 1)
                        let mut m = Vec::new();
                        wl_put_u32(&mut m, 3); // CURRENT | PREFERRED
                        wl_put_i32(&mut m, self.output_width as i32);
                        wl_put_i32(&mut m, self.output_height as i32);
                        wl_put_i32(&mut m, 60_000);
                        self.send_event(new_id, 1, &m);
                        // wl_output::scale (opcode 3), name (opcode 4), description (opcode 5), done (opcode 2)
                        let mut sc = Vec::new();
                        wl_put_i32(&mut sc, 1);
                        self.send_event(new_id, 3, &sc);
                        let mut nm = Vec::new();
                        wl_put_str(&mut nm, "AETHER-1");
                        self.send_event(new_id, 4, &nm);
                        let mut desc = Vec::new();
                        wl_put_str(&mut desc, "Aether Display Output");
                        self.send_event(new_id, 5, &desc);
                        self.send_event(new_id, 2, &[]);
                    }
                    GLOBAL_ZXDG_DECORATION_MANAGER => {
                        self.objects.insert(new_id, WlObject::DecorationManager);
                    }
                    GLOBAL_ZWP_LINUX_DMABUF => {
                        self.objects.insert(new_id, WlObject::LinuxDmabuf);
                        let caps = Self::supported_dmabuf_caps();
                        for pair in caps.supported {
                            let mut f = Vec::new();
                            wl_put_u32(&mut f, pair.fourcc);
                            self.send_event(new_id, 0, &f); // format
                            let mut m = Vec::new();
                            wl_put_u32(&mut m, pair.fourcc);
                            wl_put_u32(&mut m, (pair.modifier >> 32) as u32);
                            wl_put_u32(&mut m, pair.modifier as u32);
                            self.send_event(new_id, 1, &m); // modifier
                        }
                    }
                    GLOBAL_WL_DATA_DEVICE_MANAGER => {
                        self.objects.insert(new_id, WlObject::DataDeviceManager);
                    }
                    _ => {}
                }
            }
            // wl_compositor::create_surface(id)
            (WlObject::Compositor, 0) => {
                if let Some(wl_sid) = wl_get_u32(payload, &mut off) {
                    if let Ok((aether_handle, aether_surface_id)) = self
                        .aether_cc
                        .create_surface(self.aether_surf_cap, Stratum::Normal)
                    {
                        self.objects.insert(wl_sid, WlObject::Surface);
                        self.aether_to_wl_surface.insert(aether_surface_id, wl_sid);
                        self.surfaces.insert(
                            wl_sid,
                            WlSurfaceState {
                                aether_handle,
                                aether_surface_id,
                                pending_buffer: None,
                                pending_damage: None,
                                pending_frame_cb: None,
                                inflight_releases: Vec::new(),
                            },
                        );
                    }
                }
            }
            // wl_compositor::create_region(id)
            (WlObject::Compositor, 1) => {
                if let Some(rid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(rid, WlObject::Region);
                }
            }
            // wl_shm::create_pool(id, size) + 1 fd
            (WlObject::Shm, 0) => {
                let Some(pool_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(size) = wl_get_i32(payload, &mut off) else { return };
                if size <= 0 {
                    return;
                }
                if let Some(fd) = self.rx_fds.pop_front() {
                    if let Ok(shm) = ShmMemfd::from_owned_fd(fd, size as usize) {
                        self.objects.insert(pool_id, WlObject::ShmPool);
                        self.pools.insert(pool_id, ShmPoolState { shm });
                    }
                }
            }
            // wl_shm_pool::create_buffer(id, offset, width, height, stride, format)
            (WlObject::ShmPool, 0) => {
                let Some(buf_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(offset) = wl_get_i32(payload, &mut off) else { return };
                let Some(width) = wl_get_i32(payload, &mut off) else { return };
                let Some(height) = wl_get_i32(payload, &mut off) else { return };
                let Some(stride) = wl_get_i32(payload, &mut off) else { return };
                let Some(format) = wl_get_u32(payload, &mut off) else { return };
                if offset < 0 || width <= 0 || height <= 0 || stride < width * 4 {
                    return;
                }
                self.objects.insert(buf_id, WlObject::Buffer);
                self.buffers.insert(
                    buf_id,
                    BufferBacking::Shm {
                        pool_id: obj_id,
                        offset: offset as usize,
                        width: width as u32,
                        height: height as u32,
                        stride: stride as u32,
                        format,
                    },
                );
            }
            (WlObject::ShmPool, 1) => {
                self.pools.remove(&obj_id);
                self.objects.remove(&obj_id);
            }
            (WlObject::Buffer, 0) => {
                self.buffers.remove(&obj_id);
                self.objects.remove(&obj_id);
            }
            // wl_surface::attach(buffer, x, y)
            (WlObject::Surface, 1) => {
                if let Some(buf_id) = wl_get_u32(payload, &mut off) {
                    if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                        surf.pending_buffer = if buf_id == 0 { None } else { Some(buf_id) };
                    }
                }
            }
            // wl_surface::damage / damage_buffer
            (WlObject::Surface, 2 | 9) => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                    wl_get_i32(payload, &mut off),
                ) {
                    if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                        surf.pending_damage = Some(Rect {
                            x,
                            y,
                            width: w.max(0) as u32,
                            height: h.max(0) as u32,
                        });
                    }
                }
            }
            // wl_surface::frame(callback)
            (WlObject::Surface, 3) => {
                if let Some(cb_id) = wl_get_u32(payload, &mut off) {
                    if let Some(surf) = self.surfaces.get_mut(&obj_id) {
                        surf.pending_frame_cb = Some(cb_id);
                    }
                }
            }
            // wl_surface::commit()
            (WlObject::Surface, 6) => {
                self.commit_wl_surface(obj_id);
            }
            // xdg_wm_base::get_xdg_surface(id, surface)
            (WlObject::XdgWmBase, 2) => {
                if let (Some(xdg_id), Some(wl_sid)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects
                        .insert(xdg_id, WlObject::XdgSurface { wl_surface_id: wl_sid });
                }
            }
            // xdg_surface::get_toplevel(id)
            (WlObject::XdgSurface { .. }, 1) => {
                if let Some(top_id) = wl_get_u32(payload, &mut off) {
                    self.objects
                        .insert(top_id, WlObject::XdgToplevel { xdg_surface_id: obj_id });
                    let mut top_args = Vec::new();
                    wl_put_i32(&mut top_args, 0);
                    wl_put_i32(&mut top_args, 0);
                    wl_put_array(&mut top_args, &[]);
                    self.send_event(top_id, 0, &top_args);

                    let serial = self.next_serial();
                    let mut cfg = Vec::new();
                    wl_put_u32(&mut cfg, serial);
                    self.send_event(obj_id, 0, &cfg);
                }
            }
            // zxdg_decoration_manager_v1::get_toplevel_decoration(id, toplevel)
            (WlObject::DecorationManager, 1) => {
                if let (Some(dec_id), Some(_top_id)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(dec_id, WlObject::ToplevelDecoration);
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, ZXDG_DECORATION_MODE_SERVER_SIDE);
                    self.send_event(dec_id, 0, &args); // configure(SERVER_SIDE)
                }
            }
            // zxdg_toplevel_decoration_v1::set_mode / unset_mode -> confirm SERVER_SIDE
            (WlObject::ToplevelDecoration, 1 | 2) => {
                let mut args = Vec::new();
                wl_put_u32(&mut args, ZXDG_DECORATION_MODE_SERVER_SIDE);
                self.send_event(obj_id, 0, &args);
            }
            // zwp_linux_dmabuf_v1::create_params(params_id)
            (WlObject::LinuxDmabuf, 1) => {
                if let Some(params_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(params_id, WlObject::LinuxBufferParams);
                    self.dmabuf_params.insert(
                        params_id,
                        DmaBufParamsState {
                            plane0_fd: None,
                            plane0_offset: 0,
                            plane0_stride: 0,
                            modifier: modifier::LINEAR,
                        },
                    );
                }
            }
            // zwp_linux_buffer_params_v1::add(plane_idx, offset, stride, mod_hi, mod_lo) + 1 fd
            (WlObject::LinuxBufferParams, 1) => {
                let Some(plane_idx) = wl_get_u32(payload, &mut off) else { return };
                let Some(offset) = wl_get_u32(payload, &mut off) else { return };
                let Some(stride) = wl_get_u32(payload, &mut off) else { return };
                let Some(mod_hi) = wl_get_u32(payload, &mut off) else { return };
                let Some(mod_lo) = wl_get_u32(payload, &mut off) else { return };
                if let Some(fd) = self.rx_fds.pop_front() {
                    if plane_idx == 0 {
                        if let Some(p) = self.dmabuf_params.get_mut(&obj_id) {
                            p.plane0_fd = Some(fd);
                            p.plane0_offset = offset;
                            p.plane0_stride = stride;
                            p.modifier = (u64::from(mod_hi) << 32) | u64::from(mod_lo);
                        }
                    }
                }
            }
            // zwp_linux_buffer_params_v1::create(width, height, format, flags)
            (WlObject::LinuxBufferParams, 2) => {
                let Some(width) = wl_get_i32(payload, &mut off) else { return };
                let Some(height) = wl_get_i32(payload, &mut off) else { return };
                let Some(fmt) = wl_get_u32(payload, &mut off) else { return };
                let _flags = wl_get_u32(payload, &mut off);
                let new_buf_id = self.alloc_server_id();
                if self.finalize_dmabuf_params(obj_id, new_buf_id, width, height, fmt) {
                    let mut args = Vec::new();
                    wl_put_u32(&mut args, new_buf_id);
                    self.send_event(obj_id, 0, &args); // created(buffer_id)
                } else {
                    self.send_event(obj_id, 1, &[]); // failed()
                }
            }
            // zwp_linux_buffer_params_v1::create_immed(buffer_id, width, height, format, flags)
            (WlObject::LinuxBufferParams, 3) => {
                let Some(buf_id) = wl_get_u32(payload, &mut off) else { return };
                let Some(width) = wl_get_i32(payload, &mut off) else { return };
                let Some(height) = wl_get_i32(payload, &mut off) else { return };
                let Some(fmt) = wl_get_u32(payload, &mut off) else { return };
                let _flags = wl_get_u32(payload, &mut off);
                let _ = self.finalize_dmabuf_params(obj_id, buf_id, width, height, fmt);
            }
            // wl_seat::get_pointer(id)
            (WlObject::Seat, 0) => {
                if let Some(pid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(pid, WlObject::Pointer);
                    self.pointer_id = Some(pid);
                }
            }
            // wl_seat::get_keyboard(id) -> send XKB v1 keymap memfd + repeat_info
            (WlObject::Seat, 1) => {
                if let Some(kid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(kid, WlObject::Keyboard);
                    self.keyboard_id = Some(kid);
                    let km_bytes = MINIMAL_XKB_KEYMAP.as_bytes();
                    if let Ok(shm) = ShmMemfd::create(km_bytes.len()) {
                        if let Ok(mut map) = shm.map_mut() {
                            map.as_mut_slice().copy_from_slice(km_bytes);
                        }
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, 1); // WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1
                        wl_put_u32(&mut args, km_bytes.len() as u32);
                        self.send_event_with_fd(kid, 0, &args, shm.as_fd());
                    }
                    let mut rep = Vec::new();
                    wl_put_i32(&mut rep, 25); // rate (keys/sec)
                    wl_put_i32(&mut rep, 400); // delay (ms)
                    self.send_event(kid, 5, &rep); // wl_keyboard::repeat_info
                }
            }
            // wl_data_device_manager::create_data_source(id)
            (WlObject::DataDeviceManager, 0) => {
                if let Some(ds_id) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(ds_id, WlObject::DataSource);
                    self.data_sources
                        .insert(ds_id, DataSourceState { mimes: Vec::new() });
                }
            }
            // wl_data_device_manager::get_data_device(id, seat)
            (WlObject::DataDeviceManager, 1) => {
                if let (Some(dd_id), Some(_seat)) =
                    (wl_get_u32(payload, &mut off), wl_get_u32(payload, &mut off))
                {
                    self.objects.insert(dd_id, WlObject::DataDevice);
                    self.data_device_id = Some(dd_id);
                    self.push_clipboard_selection_offer();
                }
            }
            // wl_data_source::offer(mime_type)
            (WlObject::DataSource, 0) => {
                if let Some(mime) = wl_get_str(payload, &mut off) {
                    if let Some(ds) = self.data_sources.get_mut(&obj_id) {
                        ds.mimes.push(mime);
                    }
                }
            }
            // wl_data_device::set_selection(source, serial)
            (WlObject::DataDevice, 1) => {
                if let Some(src_id) = wl_get_u32(payload, &mut off) {
                    if let (Some(cw_h), Some(ds)) =
                        (self.aether_clip_write, self.data_sources.get(&src_id))
                    {
                        if let Some(mime) = ds.mimes.first() {
                            let _ = self.aether_cc.set_clipboard(
                                cw_h,
                                mime.clone(),
                                format!("wl-selection:{mime}").into_bytes(),
                            );
                        }
                    }
                }
            }
            // wl_data_offer::receive(mime_type) + 1 pipe fd -> write Aether clipboard bytes!
            (WlObject::DataOffer, 1) => {
                let _mime = wl_get_str(payload, &mut off);
                if let Some(fd) = self.rx_fds.pop_front() {
                    if let Some(offer) = self.data_offers.get(&obj_id) {
                        let _ = offer.mime.len();
                        let mut file = File::from(fd);
                        let _ = file.write_all(&offer.data);
                    }
                }
            }
            _ => {}
        }
    }

    fn finalize_dmabuf_params(
        &mut self,
        params_id: u32,
        buf_id: u32,
        width: i32,
        height: i32,
        fourcc_code: u32,
    ) -> bool {
        let Some(params) = self.dmabuf_params.remove(&params_id) else {
            return false;
        };
        if width <= 0 || height <= 0 {
            return false;
        }
        let Some(fd) = params.plane0_fd else {
            return false;
        };
        let w = width as u32;
        let h = height as u32;
        let needed = (params.plane0_offset as usize)
            .saturating_add((params.plane0_stride as usize).saturating_mul(h as usize));
        let Ok(shm) = ShmMemfd::from_owned_fd(fd, needed) else {
            return false;
        };
        let desc = DmaBufDesc {
            fourcc: fourcc_code,
            modifier: params.modifier,
            width: w,
            height: h,
            planes: vec![DmaBufPlane {
                offset: u64::from(params.plane0_offset),
                stride: params.plane0_stride,
                size_bytes: (params.plane0_stride as u64).saturating_mul(h as u64),
            }],
            heap: DmaBufHeap::System,
            provenance_identity: self.aether_identity,
        };
        if validate_dmabuf_import(&desc, &Self::supported_dmabuf_caps()).is_err() {
            return false;
        }
        self.objects.insert(buf_id, WlObject::Buffer);
        self.buffers
            .insert(buf_id, BufferBacking::DmaBuf { shm, desc });
        true
    }

    fn commit_wl_surface(&mut self, wl_sid: u32) {
        let Some(buf_id) = self.surfaces.get(&wl_sid).and_then(|s| s.pending_buffer) else {
            return;
        };
        let (aether_shm, width, height, stride, fmt_meta) = match self.buffers.get(&buf_id) {
            Some(BufferBacking::Shm {
                pool_id,
                offset,
                width,
                height,
                stride,
                format,
            }) => {
                let Some(pool) = self.pools.get(pool_id) else {
                    return;
                };
                let total_bytes = (*stride as usize).saturating_mul(*height as usize);
                if offset.saturating_add(total_bytes) > pool.shm.len() {
                    return;
                }
                let Ok(copy_shm) = ShmMemfd::create(total_bytes) else {
                    return;
                };
                {
                    let Ok(src_map) = pool.shm.map_read_only() else {
                        return;
                    };
                    let Ok(mut dst_map) = copy_shm.map_mut() else {
                        return;
                    };
                    dst_map
                        .as_mut_slice()
                        .copy_from_slice(&src_map.as_slice()[*offset..*offset + total_bytes]);
                }
                let fourcc_code = if *format == WL_SHM_FORMAT_XRGB8888 {
                    fourcc::XRGB8888
                } else {
                    fourcc::ARGB8888
                };
                (
                    copy_shm,
                    *width,
                    *height,
                    *stride,
                    BufferFormatMeta {
                        fourcc: fourcc_code,
                        modifier: modifier::LINEAR,
                        offset: 0,
                    },
                )
            }
            Some(BufferBacking::DmaBuf { shm, desc }) => {
                let Ok(dup_fd) = shm.as_fd().try_clone_to_owned() else {
                    return;
                };
                let Ok(dup_shm) = ShmMemfd::from_owned_fd(dup_fd, shm.len()) else {
                    return;
                };
                let plane0 = desc.planes[0];
                (
                    dup_shm,
                    desc.width,
                    desc.height,
                    plane0.stride,
                    BufferFormatMeta {
                        fourcc: desc.fourcc,
                        modifier: desc.modifier,
                        offset: plane0.offset as u32,
                    },
                )
            }
            None => return,
        };

        let Ok(acq) = SyncFence::create() else { return };
        let Ok(rel) = SyncFence::create() else { return };
        let _ = acq.signal();

        let (aether_handle, damage, frame_cb) = {
            let s = self.surfaces.get_mut(&wl_sid).unwrap();
            let dmg = s.pending_damage.take().unwrap_or(Rect {
                x: 0,
                y: 0,
                width,
                height,
            });
            (s.aether_handle, dmg, s.pending_frame_cb.take())
        };

        let _ = self.aether_cc.commit_surface_with_format(
            CommitParams {
                surface_handle: aether_handle,
                width,
                height,
                stride,
                pos_x: 0,
                pos_y: 0,
                damage,
                clip: None,
                transform: Transform2D::default(),
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                buffer: Some(&aether_shm),
                acquire_fence: Some(&acq),
                release_fence: Some(&rel),
            },
            fmt_meta,
        );

        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            s.inflight_releases.push((buf_id, rel));
            let _ = s.aether_surface_id;
        }

        if let Some(cb_id) = frame_cb {
            let mut args = Vec::new();
            wl_put_u32(&mut args, 0);
            self.send_event(cb_id, 0, &args);
            let mut del = Vec::new();
            wl_put_u32(&mut del, cb_id);
            self.send_event(WL_DISPLAY_ID, 1, &del);
        }
    }
}

/// Rootless Wayland-to-Aether bridge server.
pub struct WaylandBridgeServer {
    listener: UnixStreamListener,
    broker_path: PathBuf,
    compositor_path: PathBuf,
    parent_broker: BrokerClient,
    sessions: Vec<WaylandClientSession>,
}

impl WaylandBridgeServer {
    pub fn bind(
        wayland_socket_path: &Path,
        broker_socket_path: &Path,
        compositor_socket_path: &Path,
    ) -> io::Result<Self> {
        let mut parent_broker = BrokerClient::connect(broker_socket_path)?;
        parent_broker
            .authenticate()
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;

        let listener = UnixStreamListener::bind(wayland_socket_path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            broker_path: broker_socket_path.to_path_buf(),
            compositor_path: compositor_socket_path.to_path_buf(),
            parent_broker,
            sessions: Vec::new(),
        })
    }

    pub fn watched_fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::with_capacity(self.sessions.len() + 1);
        fds.push(self.listener.as_fd());
        for s in &self.sessions {
            fds.push(s.stream.as_fd());
        }
        fds
    }

    pub fn poll_once(&mut self) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok(stream) => {
                    stream.set_nonblocking(true)?;
                    if let Ok(sess) = self.create_isolated_session(stream) {
                        self.sessions.push(sess);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }

        self.sessions.retain_mut(|s| {
            let alive = s.poll_wayland();
            if alive {
                s.poll_aether_feedback_and_input();
            }
            alive
        });
        Ok(())
    }

    fn create_isolated_session(&mut self, stream: UnixStreamFd) -> io::Result<WaylandClientSession> {
        let (sub_id, sub_token) = self
            .parent_broker
            .delegate_sub_identity(
                "legacy-wayland-client",
                vec![
                    CapabilityScope::CreateSurface {
                        max_stratum: Stratum::Normal,
                    },
                    CapabilityScope::ClipboardRead,
                    CapabilityScope::ClipboardWrite,
                ],
            )
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;

        let mut sub_broker = BrokerClient::connect(&self.broker_path)?;
        sub_broker
            .authenticate_sub_identity(sub_token)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;
        let (_, _, cap_token) = sub_broker
            .request_capability(
                CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                },
                0,
            )
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, format!("{e:?}")))?;
        let cr_tok = sub_broker
            .request_capability(CapabilityScope::ClipboardRead, 0)
            .ok()
            .map(|(_, _, t)| t);
        let cw_tok = sub_broker
            .request_capability(CapabilityScope::ClipboardWrite, 0)
            .ok()
            .map(|(_, _, t)| t);

        let mut cc = CompositorClient::connect(&self.compositor_path)?;
        let mut welcome = None;
        for _ in 0..20 {
            if let Ok(w) = cc.hello(sub_token) {
                welcome = Some(w);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (_, output_width, output_height) = welcome.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "compositor did not ingest delegated Wayland sub-identity",
            )
        })?;

        let mut activate_retry = |tok| -> Option<Handle> {
            for _ in 0..20 {
                if let Ok(h) = cc.activate_capability(tok) {
                    return Some(h);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            None
        };
        let aether_surf_cap = activate_retry(cap_token).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "compositor did not ingest delegated Wayland capability",
            )
        })?;
        let aether_clip_read = cr_tok.and_then(&mut activate_retry);
        let aether_clip_write = cw_tok.and_then(&mut activate_retry);

        let mut objects = HashMap::new();
        objects.insert(WL_DISPLAY_ID, WlObject::Display);
        Ok(WaylandClientSession {
            stream,
            rx_buf: Vec::new(),
            rx_fds: VecDeque::new(),
            objects,
            pools: HashMap::new(),
            buffers: HashMap::new(),
            dmabuf_params: HashMap::new(),
            data_sources: HashMap::new(),
            data_offers: HashMap::new(),
            surfaces: HashMap::new(),
            aether_to_wl_surface: HashMap::new(),
            pointer_id: None,
            keyboard_id: None,
            data_device_id: None,
            serial: 1,
            next_server_id: 0xFF00_0001,
            output_width,
            output_height,
            aether_cc: cc,
            aether_identity: sub_id,
            aether_surf_cap,
            aether_clip_read,
            aether_clip_write,
        })
    }
}
