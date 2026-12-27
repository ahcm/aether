#![forbid(unsafe_code)]

//! Isolated Wayland-to-Aether Rootless Compatibility Bridge.
//!
//! Speaks the native Wayland binary wire protocol (`AF_UNIX` `SOCK_STREAM` + `SCM_RIGHTS`)
//! for `wl_display`, `wl_registry`, `wl_compositor`, `wl_shm`/`wl_shm_pool`/`wl_buffer`,
//! `wl_surface`, `xdg_wm_base`/`xdg_surface`/`xdg_toplevel`, and `wl_seat` (`wl_pointer`,
//! `wl_keyboard`).
//!
//! Security isolation: each Wayland client runs under an attenuated Aether sub-identity
//! restricted solely to `CreateSurface { max_stratum: Stratum::Normal }`.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use aether_client::{BrokerClient, CommitParams, CompositorClient};
use aether_wire::{
    CapabilityScope, ColorMeta, Handle, InputEvent, ProtectionFlags, Rect, ShmMemfd, Stratum,
    SyncFence, Transform2D, UnixStreamFd, UnixStreamListener,
};

pub const WL_DISPLAY_ID: u32 = 1;
pub const WL_SHM_FORMAT_ARGB8888: u32 = 0;
pub const WL_SHM_FORMAT_XRGB8888: u32 = 1;

const GLOBAL_WL_COMPOSITOR: u32 = 1;
const GLOBAL_WL_SHM: u32 = 2;
const GLOBAL_XDG_WM_BASE: u32 = 3;
const GLOBAL_WL_SEAT: u32 = 4;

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
}

struct ShmPoolState {
    shm: ShmMemfd,
}

struct ShmBufferState {
    pool_id: u32,
    offset: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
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
    buffers: HashMap<u32, ShmBufferState>,
    surfaces: HashMap<u32, WlSurfaceState>,
    aether_to_wl_surface: HashMap<u64, u32>,
    pointer_id: Option<u32>,
    keyboard_id: Option<u32>,
    serial: u32,
    aether_cc: CompositorClient,
    aether_surf_cap: Handle,
}

impl WaylandClientSession {
    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    fn send_event(&self, obj_id: u32, opcode: u16, args: &[u8]) {
        let msg = wl_encode_msg(obj_id, opcode, args);
        let _ = self.stream.send_bytes(&msg, &[]);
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
                        wl_put_u32(&mut args, 0); // time
                        wl_put_i32(&mut args, x << 8); // wl_fixed_t 24.8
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
                        self.send_event(pid, 3, &args); // wl_pointer::button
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
                        self.send_event(kid, 3, &args); // wl_keyboard::key
                    }
                }
            }
        }
    }

    /// Reads ready Wayland wire messages; returns `false` on disconnect.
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
                    self.send_event(cb_id, 0, &args); // wl_callback::done
                    let mut del = Vec::new();
                    wl_put_u32(&mut del, cb_id);
                    self.send_event(WL_DISPLAY_ID, 1, &del); // wl_display::delete_id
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
                    ] {
                        let mut args = Vec::new();
                        wl_put_u32(&mut args, name);
                        wl_put_str(&mut args, iface);
                        wl_put_u32(&mut args, ver);
                        self.send_event(reg_id, 0, &args); // wl_registry::global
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
                            self.send_event(new_id, 0, &args); // wl_shm::format
                        }
                    }
                    GLOBAL_XDG_WM_BASE => {
                        self.objects.insert(new_id, WlObject::XdgWmBase);
                    }
                    GLOBAL_WL_SEAT => {
                        self.objects.insert(new_id, WlObject::Seat);
                        let mut caps = Vec::new();
                        wl_put_u32(&mut caps, 1 | 2); // POINTER | KEYBOARD
                        self.send_event(new_id, 0, &caps);
                        let mut sname = Vec::new();
                        wl_put_str(&mut sname, "aether-seat0");
                        self.send_event(new_id, 1, &sname);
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
                    ShmBufferState {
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
            // wl_surface::damage(x, y, w, h) | damage_buffer(x, y, w, h)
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
                    // Send initial xdg_toplevel::configure + xdg_surface::configure.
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
            // wl_seat::get_pointer / get_keyboard
            (WlObject::Seat, 0) => {
                if let Some(pid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(pid, WlObject::Pointer);
                    self.pointer_id = Some(pid);
                }
            }
            (WlObject::Seat, 1) => {
                if let Some(kid) = wl_get_u32(payload, &mut off) {
                    self.objects.insert(kid, WlObject::Keyboard);
                    self.keyboard_id = Some(kid);
                }
            }
            _ => {}
        }
    }

    fn commit_wl_surface(&mut self, wl_sid: u32) {
        let Some(buf_id) = self.surfaces.get(&wl_sid).and_then(|s| s.pending_buffer) else {
            return;
        };
        let Some(buf) = self.buffers.get(&buf_id) else {
            return;
        };
        let Some(pool) = self.pools.get(&buf.pool_id) else {
            return;
        };
        let total_bytes = (buf.stride as usize).saturating_mul(buf.height as usize);
        if buf.offset.saturating_add(total_bytes) > pool.shm.len() {
            return;
        }

        // Copy wl_shm buffer into an isolated Aether ShmMemfd (normalizing XRGB8888 alpha to 0xFF).
        let Ok(aether_shm) = ShmMemfd::create(total_bytes) else {
            return;
        };
        {
            let Ok(src_map) = pool.shm.map_read_only() else {
                return;
            };
            let Ok(mut dst_map) = aether_shm.map_mut() else {
                return;
            };
            let src = &src_map.as_slice()[buf.offset..buf.offset + total_bytes];
            let dst = dst_map.as_mut_slice();
            if buf.format == WL_SHM_FORMAT_XRGB8888 {
                for (sc, dc) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                    dc[0] = sc[0];
                    dc[1] = sc[1];
                    dc[2] = sc[2];
                    dc[3] = 0xFF;
                }
            } else {
                dst.copy_from_slice(src);
            }
        }

        let Ok(acq) = SyncFence::create() else { return };
        let Ok(rel) = SyncFence::create() else { return };
        let _ = acq.signal();

        let (aether_handle, damage, frame_cb) = {
            let s = self.surfaces.get_mut(&wl_sid).unwrap();
            let dmg = s.pending_damage.take().unwrap_or(Rect {
                x: 0,
                y: 0,
                width: buf.width,
                height: buf.height,
            });
            (s.aether_handle, dmg, s.pending_frame_cb.take())
        };

        let _ = self.aether_cc.commit_surface(CommitParams {
            surface_handle: aether_handle,
            width: buf.width,
            height: buf.height,
            stride: buf.stride,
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
        });

        if let Some(s) = self.surfaces.get_mut(&wl_sid) {
            s.inflight_releases.push((buf_id, rel));
            let _ = s.aether_surface_id;
        }

        if let Some(cb_id) = frame_cb {
            let mut args = Vec::new();
            wl_put_u32(&mut args, 0);
            self.send_event(cb_id, 0, &args); // wl_callback::done
            let mut del = Vec::new();
            wl_put_u32(&mut del, cb_id);
            self.send_event(WL_DISPLAY_ID, 1, &del);
        }
    }
}

/// Rootless Wayland-to-Aether bridge server.
///
/// Authenticates once as a bridge parent with `aether-brokerd` and delegates an attenuated
/// `Normal`-only Aether sub-identity for every incoming Wayland client.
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
        // Delegate an attenuated Normal-only sub-identity so legacy Wayland clients
        // cannot capture host output, claim SecurePrompt, or mutate WM layout.
        let (_, sub_token) = self
            .parent_broker
            .delegate_sub_identity(
                "legacy-wayland-client",
                vec![CapabilityScope::CreateSurface {
                    max_stratum: Stratum::Normal,
                }],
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

        // Give compositord a brief moment if needed, retrying Hello/Activate cleanly.
        let mut cc = CompositorClient::connect(&self.compositor_path)?;
        let mut hello_ok = false;
        for _ in 0..20 {
            if cc.hello(sub_token).is_ok() {
                hello_ok = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if !hello_ok {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "compositor did not ingest delegated Wayland sub-identity",
            ));
        }
        let mut cap_h = None;
        for _ in 0..20 {
            if let Ok(h) = cc.activate_capability(cap_token) {
                cap_h = Some(h);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let aether_surf_cap = cap_h.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "compositor did not ingest delegated Wayland capability",
            )
        })?;

        let mut objects = HashMap::new();
        objects.insert(WL_DISPLAY_ID, WlObject::Display);
        Ok(WaylandClientSession {
            stream,
            rx_buf: Vec::new(),
            rx_fds: VecDeque::new(),
            objects,
            pools: HashMap::new(),
            buffers: HashMap::new(),
            surfaces: HashMap::new(),
            aether_to_wl_surface: HashMap::new(),
            pointer_id: None,
            keyboard_id: None,
            serial: 1,
            aether_cc: cc,
            aether_surf_cap,
        })
    }
}
