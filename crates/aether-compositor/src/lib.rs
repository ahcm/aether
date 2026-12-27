#![forbid(unsafe_code)]

//! Aether Compositor (Data Plane) and Deterministic Headless Backend.
//!
//! Responsibilities:
//! - Ingest asynchronous capability epoch updates from the Policy Broker.
//! - Enforce active capabilities and resource quotas locally on the hot path.
//! - Maintain a thin retained scene graph with strict z-order strata.
//! - Latch explicit-sync surface commits without blocking unrelated clients.
//! - Render deterministically on explicit frame steps (`step_frame`), enforce
//!   capture redaction for protected surfaces, and draw tamper-evident capture indicators.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

use aether_wire::{
    CapabilityGrant, CapabilityId, CapabilityScope, ClientQuotas, ColorMeta, CompositorMsg,
    ControlMsg, ErrorCode, FRAME_HEADER_LEN, Handle, HandleTable, IdentityId, MAX_PAYLOAD_BYTES,
    ProtectionFlags, Rect, RingError, SemanticNode, SeqPacketListener, SeqPacketStream, ShmMemfd,
    ShmRingConsumer, ShmRingProducer, Stratum, SyncFence, Token,
};

pub const DEFAULT_CLEAR_COLOR: u32 = 0xFF10_1418;
pub const DEFAULT_INDICATOR_COLOR: u32 = 0xFFFF_3B30;
pub const REDACTED_PIXEL: u32 = 0xFF00_0000;

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    pub width: u32,
    pub height: u32,
    pub frame_interval_ns: u64,
    /// Unsignaled acquire fences older than this many frames are dropped for hang recovery.
    pub max_fence_wait_frames: u64,
    pub quotas: ClientQuotas,
    pub clear_color: u32,
    pub indicator_rect: Rect,
    pub indicator_color: u32,
}

impl CompositorConfig {
    pub fn headless(width: u32, height: u32) -> Self {
        let ind_w = 8.min(width);
        let ind_h = 8.min(height);
        Self {
            width,
            height,
            frame_interval_ns: 16_666_666,
            max_fence_wait_frames: 4,
            quotas: ClientQuotas::default(),
            clear_color: DEFAULT_CLEAR_COLOR,
            indicator_rect: Rect {
                x: (width - ind_w) as i32,
                y: 0,
                width: ind_w,
                height: ind_h,
            },
            indicator_color: DEFAULT_INDICATOR_COLOR,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ClientObject {
    Capability {
        cap_id: CapabilityId,
        scope: CapabilityScope,
    },
    Surface {
        surface_id: u64,
    },
}

struct ClientConn {
    stream: SeqPacketStream,
    identity: Option<IdentityId>,
    handles: HandleTable<ClientObject>,
    surface_count: u32,
    req_ring: Option<ShmRingConsumer>,
    rep_ring: Option<ShmRingProducer>,
}

struct PendingCommit {
    commit_seq: u64,
    submitted_at_frame: u64,
    width: u32,
    height: u32,
    stride: u32,
    pos_x: i32,
    pos_y: i32,
    color: ColorMeta,
    protection: ProtectionFlags,
    semantics: Vec<SemanticNode>,
    buffer: Option<ShmMemfd>,
    acquire_fence: Option<SyncFence>,
    release_fence: Option<SyncFence>,
}

struct LatchedSurface {
    commit_seq: u64,
    width: u32,
    height: u32,
    pos_x: i32,
    pos_y: i32,
    color: ColorMeta,
    protection: ProtectionFlags,
    semantics: Vec<SemanticNode>,
    /// ARGB8888 pixels copied from client ShmMemfd upon latch before signaling release_fence.
    pixels: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FeedbackEntry {
    frame_seq: u64,
    timestamp_ns: u64,
    commit_seq: u64,
    dropped: bool,
}

struct SurfaceState {
    id: u64,
    owner: IdentityId,
    stratum: Stratum,
    layout_override: Option<Rect>,
    pending: VecDeque<PendingCommit>,
    committed: Option<LatchedSurface>,
    feedback: VecDeque<FeedbackEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    pub frame_seq: u64,
    pub timestamp_ns: u64,
    pub latched_commits: usize,
    pub dropped_hung_commits: usize,
    pub capture_indicator_active: bool,
}

pub struct HeadlessCompositor {
    config: CompositorConfig,
    listener: Option<SeqPacketListener>,
    control_link: Option<SeqPacketStream>,
    conns: Vec<ClientConn>,
    epoch: u64,
    frame_seq: u64,
    next_surface_id: u64,
    next_commit_seq: u64,
    session_tokens: HashMap<Token, IdentityId>,
    grants: HashMap<CapabilityId, CapabilityGrant>,
    activation_tokens: HashMap<Token, CapabilityId>,
    revoked_caps: HashSet<CapabilityId>,
    expired_caps: HashSet<CapabilityId>,
    surfaces: HashMap<u64, SurfaceState>,
    /// Display output framebuffer (ARGB8888, row-major).
    framebuffer: Vec<u32>,
    /// Capture output framebuffer with `capture_excluded` surfaces blacked out.
    capture_framebuffer: Vec<u32>,
    capture_output_redacted: bool,
    capture_indicator_active: bool,
}

impl HeadlessCompositor {
    pub fn new(
        config: CompositorConfig,
        listener: Option<SeqPacketListener>,
        control_link: Option<SeqPacketStream>,
    ) -> io::Result<Self> {
        if let Some(ref l) = listener {
            l.set_nonblocking(true)?;
        }
        if let Some(ref c) = control_link {
            c.set_nonblocking(true)?;
        }
        let pixel_count = (config.width as usize) * (config.height as usize);
        let clear = config.clear_color;
        Ok(Self {
            config,
            listener,
            control_link,
            conns: Vec::new(),
            epoch: 0,
            frame_seq: 0,
            next_surface_id: 1,
            next_commit_seq: 1,
            session_tokens: HashMap::new(),
            grants: HashMap::new(),
            activation_tokens: HashMap::new(),
            revoked_caps: HashSet::new(),
            expired_caps: HashSet::new(),
            surfaces: HashMap::new(),
            framebuffer: vec![clear; pixel_count],
            capture_framebuffer: vec![clear; pixel_count],
            capture_output_redacted: false,
            capture_indicator_active: false,
        })
    }

    pub fn bind(
        config: CompositorConfig,
        socket_path: &Path,
        control_link: SeqPacketStream,
    ) -> io::Result<Self> {
        let listener = SeqPacketListener::bind(socket_path)?;
        Self::new(config, Some(listener), Some(control_link))
    }

    pub fn attach_control_link(&mut self, link: SeqPacketStream) -> io::Result<()> {
        link.set_nonblocking(true)?;
        self.control_link = Some(link);
        Ok(())
    }

    pub fn add_client_stream(&mut self, stream: SeqPacketStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        self.conns.push(ClientConn {
            stream,
            identity: None,
            handles: HandleTable::new(self.config.quotas.max_handles),
            surface_count: 0,
            req_ring: None,
            rep_ring: None,
        });
        Ok(())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    pub fn framebuffer(&self) -> &[u32] {
        &self.framebuffer
    }

    pub fn pixel(&self, x: u32, y: u32) -> u32 {
        self.framebuffer[(y as usize) * (self.config.width as usize) + (x as usize)]
    }

    pub fn capture_indicator_active(&self) -> bool {
        self.capture_indicator_active
    }

    pub fn surface_color_meta(&self, surface_id: u64) -> Option<ColorMeta> {
        self.surfaces
            .get(&surface_id)
            .and_then(|s| s.committed.as_ref().map(|c| c.color))
    }

    pub fn surface_commit_seq(&self, surface_id: u64) -> Option<u64> {
        self.surfaces
            .get(&surface_id)
            .and_then(|s| s.committed.as_ref().map(|c| c.commit_seq))
    }

    /// Drains Broker control-plane updates first (preserving causal order before
    /// client activations), then accepts and processes non-blocking client messages.
    pub fn poll_once(&mut self) -> io::Result<usize> {
        self.poll_control()?;

        if let Some(ref listener) = self.listener {
            loop {
                match listener.accept() {
                    Ok(stream) => {
                        stream.set_nonblocking(true)?;
                        self.conns.push(ClientConn {
                            stream,
                            identity: None,
                            handles: HandleTable::new(self.config.quotas.max_handles),
                            surface_count: 0,
                            req_ring: None,
                            rep_ring: None,
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }

        let mut processed = 0usize;
        let mut buf = vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN];
        let mut ring_buf = Vec::new();
        let mut fds = Vec::new();
        let mut disconnected = Vec::new();

        for idx in 0..self.conns.len() {
            // Drain bounded batch from registered shared-memory request ring (zero syscalls).
            for _ in 0..64 {
                let pop_res = match self.conns[idx].req_ring.as_mut() {
                    Some(ring) => ring.try_pop(&mut ring_buf),
                    None => break,
                };
                match pop_res {
                    Ok(()) => {
                        processed += 1;
                        let (reply, reply_fds) = match CompositorMsg::decode(&ring_buf, 0) {
                            Ok(msg) => self.handle_client_msg(idx, msg, Vec::new()),
                            Err(e) => (
                                CompositorMsg::Error {
                                    code: ErrorCode::ProtocolError,
                                    message: format!("ring decode error: {e}"),
                                },
                                Vec::new(),
                            ),
                        };
                        if let Ok(encoded) = reply.encode() {
                            if reply_fds.is_empty() {
                                if let Some(ref mut rep) = self.conns[idx].rep_ring {
                                    if rep.try_push(&encoded).is_ok() {
                                        continue;
                                    }
                                }
                            }
                            let borrowed: Vec<_> = reply_fds.iter().map(|f| f.as_fd()).collect();
                            let _ = self.conns[idx].stream.send_packet(&encoded, &borrowed);
                        }
                    }
                    Err(RingError::Empty) => break,
                    Err(_) => {
                        disconnected.push(idx);
                        break;
                    }
                }
            }
            if disconnected.last() == Some(&idx) {
                continue;
            }

            loop {
                match self.conns[idx].stream.recv_packet(&mut buf, &mut fds) {
                    Ok(0) => {
                        disconnected.push(idx);
                        break;
                    }
                    Ok(n) => {
                        processed += 1;
                        let incoming_fds = std::mem::take(&mut fds);
                        let (reply, reply_fds) =
                            match CompositorMsg::decode(&buf[..n], incoming_fds.len()) {
                                Ok(msg) => self.handle_client_msg(idx, msg, incoming_fds),
                                Err(e) => (
                                    CompositorMsg::Error {
                                        code: ErrorCode::ProtocolError,
                                        message: format!("decode error: {e}"),
                                    },
                                    Vec::new(),
                                ),
                            };
                        if let Ok(encoded) = reply.encode() {
                            let borrowed: Vec<_> = reply_fds.iter().map(|f| f.as_fd()).collect();
                            let _ = self.conns[idx].stream.send_packet(&encoded, &borrowed);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        disconnected.push(idx);
                        break;
                    }
                }
            }
        }

        for idx in disconnected.into_iter().rev() {
            let conn = self.conns.swap_remove(idx);
            if let Some(id) = conn.identity {
                self.surfaces.retain(|_, s| s.owner != id);
            }
        }

        Ok(processed)
    }

    fn poll_control(&mut self) -> io::Result<()> {
        let mut buf = vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN];
        let mut fds = Vec::new();
        let mut disconnected = false;
        let mut pending_msgs = Vec::new();

        if let Some(ref link) = self.control_link {
            loop {
                match link.recv_packet(&mut buf, &mut fds) {
                    Ok(0) => {
                        disconnected = true;
                        break;
                    }
                    Ok(n) => {
                        if let Ok(msg) = ControlMsg::decode(&buf[..n], fds.len()) {
                            pending_msgs.push(msg);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        for msg in pending_msgs {
            self.apply_control_msg(msg);
            if let Some(ref link) = self.control_link {
                let ack = ControlMsg::Ack {
                    epoch: self.epoch,
                    frame_seq: self.frame_seq,
                };
                if let Ok(bytes) = ack.encode() {
                    let _ = link.send_packet(&bytes, &[]);
                }
            }
        }

        if disconnected {
            // Preserve last committed capability epoch; never disrupt running clients.
            self.control_link = None;
        }
        Ok(())
    }

    fn apply_control_msg(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::RegisterIdentity {
                identity,
                session_token,
                ..
            } => {
                self.session_tokens.insert(session_token, identity);
            }
            ControlMsg::EpochGrant { epoch, grant } => {
                if epoch >= self.epoch {
                    self.epoch = epoch;
                }
                self.activation_tokens
                    .insert(grant.activation_token, grant.cap_id);
                self.grants.insert(grant.cap_id, grant);
            }
            ControlMsg::EpochRevoke { epoch, cap_id } => {
                if epoch >= self.epoch {
                    self.epoch = epoch;
                }
                if let Some(old) = self.grants.remove(&cap_id) {
                    self.activation_tokens.remove(&old.activation_token);
                }
                self.revoked_caps.insert(cap_id);
            }
            ControlMsg::EpochSync {
                epoch,
                active_grants,
            } => {
                self.epoch = epoch;
                let incoming_ids: HashSet<CapabilityId> =
                    active_grants.iter().map(|g| g.cap_id).collect();
                for existing in self.grants.keys().copied().collect::<Vec<_>>() {
                    if !incoming_ids.contains(&existing) {
                        self.revoked_caps.insert(existing);
                    }
                }
                self.grants.clear();
                self.activation_tokens.clear();
                for grant in active_grants {
                    self.activation_tokens
                        .insert(grant.activation_token, grant.cap_id);
                    self.grants.insert(grant.cap_id, grant);
                }
            }
            ControlMsg::Ack { .. } => {}
        }
    }

    /// Deterministic virtual-clock frame step:
    /// 1. Advance `frame_seq` and expire TTL capabilities.
    /// 2. Latch ready explicit-sync commits and drop hung fences past deadline.
    /// 3. Composite display and redacted-capture framebuffers in strict Stratum order.
    /// 4. Draw forced tamper-evident capture indicator on `Indicator` stratum when active.
    pub fn step_frame(&mut self) -> FrameStats {
        self.frame_seq += 1;
        let frame_seq = self.frame_seq;
        let timestamp_ns = frame_seq * self.config.frame_interval_ns;

        // 1. Expire ephemeral capability grants deterministically at virtual frame boundary.
        let expired_ids: Vec<CapabilityId> = self
            .grants
            .iter()
            .filter_map(|(&id, g)| {
                if g.expires_at_frame != 0 && frame_seq >= g.expires_at_frame {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        for id in expired_ids {
            if let Some(g) = self.grants.remove(&id) {
                self.activation_tokens.remove(&g.activation_token);
            }
            self.expired_caps.insert(id);
        }

        // 2. Latch ready commits and enforce hung-fence deadline recovery.
        let mut latched_commits = 0usize;
        let mut dropped_hung_commits = 0usize;
        let max_wait = self.config.max_fence_wait_frames;

        for surface in self.surfaces.values_mut() {
            while let Some(front) = surface.pending.front() {
                let ready = match &front.acquire_fence {
                    None => true,
                    Some(f) => f.is_signaled().unwrap_or(false),
                };
                if ready {
                    let commit = surface.pending.pop_front().unwrap();
                    let pixels = if let Some(ref shm) = commit.buffer {
                        read_argb_pixels(shm, commit.width, commit.height, commit.stride)
                    } else if let Some(ref prev) = surface.committed {
                        prev.pixels.clone()
                    } else {
                        vec![0u32; (commit.width as usize) * (commit.height as usize)]
                    };
                    surface.committed = Some(LatchedSurface {
                        commit_seq: commit.commit_seq,
                        width: commit.width,
                        height: commit.height,
                        pos_x: commit.pos_x,
                        pos_y: commit.pos_y,
                        color: commit.color,
                        protection: commit.protection,
                        semantics: commit.semantics,
                        pixels,
                    });
                    if let Some(ref rel) = commit.release_fence {
                        let _ = rel.signal();
                    }
                    surface.feedback.push_back(FeedbackEntry {
                        frame_seq,
                        timestamp_ns,
                        commit_seq: commit.commit_seq,
                        dropped: false,
                    });
                    latched_commits += 1;
                } else if frame_seq.saturating_sub(front.submitted_at_frame) >= max_wait {
                    let hung = surface.pending.pop_front().unwrap();
                    if let Some(ref rel) = hung.release_fence {
                        let _ = rel.signal();
                    }
                    surface.feedback.push_back(FeedbackEntry {
                        frame_seq,
                        timestamp_ns,
                        commit_seq: hung.commit_seq,
                        dropped: true,
                    });
                    dropped_hung_commits += 1;
                } else {
                    break;
                }
            }
        }

        // 3. Composite output and capture framebuffers in strict Stratum order.
        self.framebuffer.fill(self.config.clear_color);
        self.capture_framebuffer.fill(self.config.clear_color);
        self.capture_output_redacted = false;

        let capture_active = self
            .grants
            .values()
            .any(|g| g.scope.requires_capture_indicator());
        self.capture_indicator_active = capture_active;

        let mut order: Vec<(Stratum, u64)> = self
            .surfaces
            .values()
            .filter(|s| s.committed.is_some())
            .map(|s| (s.stratum, s.id))
            .collect();
        order.sort_unstable();

        let out_w = self.config.width;
        let out_h = self.config.height;
        let mut indicator_drawn = false;

        for (stratum, sid) in order {
            // Forced indicator sits on Stratum::Indicator above Overlay/SecurePrompt and below SessionLock.
            if capture_active && !indicator_drawn && stratum > Stratum::Indicator {
                fill_rect(
                    &mut self.framebuffer,
                    out_w,
                    out_h,
                    self.config.indicator_rect,
                    self.config.indicator_color,
                );
                fill_rect(
                    &mut self.capture_framebuffer,
                    out_w,
                    out_h,
                    self.config.indicator_rect,
                    self.config.indicator_color,
                );
                indicator_drawn = true;
            }

            let surface = &self.surfaces[&sid];
            let latched = surface.committed.as_ref().unwrap();
            let (dst_x, dst_y) = match surface.layout_override {
                Some(r) => (r.x, r.y),
                None => (latched.pos_x, latched.pos_y),
            };

            blit_surface(
                &mut self.framebuffer,
                out_w,
                out_h,
                dst_x,
                dst_y,
                latched.width,
                latched.height,
                &latched.pixels,
                false,
            );

            let redact = latched.protection.capture_excluded || latched.protection.secure_heap;
            if redact {
                self.capture_output_redacted = true;
            }
            blit_surface(
                &mut self.capture_framebuffer,
                out_w,
                out_h,
                dst_x,
                dst_y,
                latched.width,
                latched.height,
                &latched.pixels,
                redact,
            );
        }

        if capture_active && !indicator_drawn {
            fill_rect(
                &mut self.framebuffer,
                out_w,
                out_h,
                self.config.indicator_rect,
                self.config.indicator_color,
            );
            fill_rect(
                &mut self.capture_framebuffer,
                out_w,
                out_h,
                self.config.indicator_rect,
                self.config.indicator_color,
            );
        }

        FrameStats {
            frame_seq,
            timestamp_ns,
            latched_commits,
            dropped_hung_commits,
            capture_indicator_active: capture_active,
        }
    }

    fn validate_capability(
        &mut self,
        conn_idx: usize,
        cap_handle: Handle,
    ) -> Result<CapabilityScope, (ErrorCode, String)> {
        let Some(&ClientObject::Capability { cap_id, scope }) =
            self.conns[conn_idx].handles.get(cap_handle)
        else {
            return Err((
                ErrorCode::Unauthorized,
                "invalid or non-capability handle".to_owned(),
            ));
        };
        if self.revoked_caps.contains(&cap_id) {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Revoked, "capability revoked".to_owned()));
        }
        if self.expired_caps.contains(&cap_id) {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Expired, "capability expired".to_owned()));
        }
        let Some(grant) = self.grants.get(&cap_id) else {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Unauthorized, "capability no longer active".to_owned()));
        };
        if grant.expires_at_frame != 0 && self.frame_seq >= grant.expires_at_frame {
            self.conns[conn_idx].handles.remove(cap_handle);
            return Err((ErrorCode::Expired, "capability expired".to_owned()));
        }
        Ok(scope)
    }

    fn handle_client_msg(
        &mut self,
        conn_idx: usize,
        msg: CompositorMsg,
        mut fds: Vec<OwnedFd>,
    ) -> (CompositorMsg, Vec<OwnedFd>) {
        match msg {
            CompositorMsg::Hello { session_token } => {
                let Some(&identity) = self.session_tokens.get(&session_token) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "unknown session token".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                self.conns[conn_idx].identity = Some(identity);
                (
                    CompositorMsg::Welcome {
                        identity,
                        output_width: self.config.width,
                        output_height: self.config.height,
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::RegisterShmRings {
                req_capacity,
                rep_capacity,
            } => {
                if self.conns[conn_idx].identity.is_none() {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "must complete Hello first".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if fds.len() != 2 {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::ProtocolError,
                            message: "RegisterShmRings requires 2 memfd fds".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let mut iter = fds.drain(..);
                let req_fd = iter.next().unwrap();
                let rep_fd = iter.next().unwrap();
                let req = match ShmRingConsumer::attach(req_fd, req_capacity as usize) {
                    Ok(r) => r,
                    Err(e) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::InvalidArgument,
                                message: format!("invalid req ring: {e}"),
                            },
                            Vec::new(),
                        );
                    }
                };
                let rep = match ShmRingProducer::attach(rep_fd, rep_capacity as usize) {
                    Ok(r) => r,
                    Err(e) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::InvalidArgument,
                                message: format!("invalid rep ring: {e}"),
                            },
                            Vec::new(),
                        );
                    }
                };
                self.conns[conn_idx].req_ring = Some(req);
                self.conns[conn_idx].rep_ring = Some(rep);
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::ActivateCapability { activation_token } => {
                let Some(identity) = self.conns[conn_idx].identity else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "must complete Hello first".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(cap_id) = self.activation_tokens.remove(&activation_token) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid or already-consumed activation token".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(grant) = self.grants.get(&cap_id) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Revoked,
                            message: "capability already revoked or expired".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if grant.identity != identity {
                    // Do not leak grant to wrong identity; restore token? Better: fail closed.
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not belong to caller identity".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let scope = grant.scope;
                match self.conns[conn_idx]
                    .handles
                    .insert(ClientObject::Capability { cap_id, scope })
                {
                    Ok(handle) => (CompositorMsg::CapabilityActivated { handle }, Vec::new()),
                    Err(()) => (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "client handle quota exceeded".to_owned(),
                        },
                        Vec::new(),
                    ),
                }
            }

            CompositorMsg::CreateSurface {
                cap_handle,
                stratum,
            } => {
                let Some(identity) = self.conns[conn_idx].identity else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "unauthenticated connection".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                let CapabilityScope::CreateSurface { max_stratum } = scope else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit surface creation".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if stratum > max_stratum {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: format!(
                                "stratum {stratum:?} exceeds granted max_stratum {max_stratum:?}"
                            ),
                        },
                        Vec::new(),
                    );
                }
                if self.conns[conn_idx].surface_count >= self.config.quotas.max_surfaces {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "surface quota exceeded".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let surface_id = self.next_surface_id;
                self.next_surface_id += 1;
                let surface_handle = match self.conns[conn_idx]
                    .handles
                    .insert(ClientObject::Surface { surface_id })
                {
                    Ok(h) => h,
                    Err(()) => {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::QuotaExceeded,
                                message: "handle quota exceeded".to_owned(),
                            },
                            Vec::new(),
                        );
                    }
                };
                self.conns[conn_idx].surface_count += 1;
                self.surfaces.insert(
                    surface_id,
                    SurfaceState {
                        id: surface_id,
                        owner: identity,
                        stratum,
                        layout_override: None,
                        pending: VecDeque::new(),
                        committed: None,
                        feedback: VecDeque::new(),
                    },
                );
                (
                    CompositorMsg::SurfaceCreated {
                        surface_handle,
                        surface_id,
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::DestroySurface { surface_handle } => {
                let Some(ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.remove(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "unknown surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                self.surfaces.remove(&surface_id);
                self.conns[conn_idx].surface_count =
                    self.conns[conn_idx].surface_count.saturating_sub(1);
                (CompositorMsg::Ok, Vec::new())
            }

            CompositorMsg::CommitSurface {
                surface_handle,
                width,
                height,
                stride,
                pos_x,
                pos_y,
                damage: _,
                color,
                protection,
                semantics,
                has_buffer,
                has_acquire_fence,
                has_release_fence,
            } => {
                let Some(&ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.get(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let owner_id = self.conns[conn_idx].identity;
                if let Some(owner) = owner_id {
                    let other_nodes: usize = self
                        .surfaces
                        .values()
                        .filter(|s| s.owner == owner && s.id != surface_id)
                        .map(|s| {
                            let committed = s.committed.as_ref().map_or(0, |c| c.semantics.len());
                            let pending = s.pending.back().map_or(0, |p| p.semantics.len());
                            committed.max(pending)
                        })
                        .sum();
                    if other_nodes + semantics.len() > self.config.quotas.max_semantic_nodes as usize
                    {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::QuotaExceeded,
                                message: "semantic node quota exceeded".to_owned(),
                            },
                            Vec::new(),
                        );
                    }
                }
                if width == 0
                    || height == 0
                    || stride < width.saturating_mul(4)
                    || width > 4096
                    || height > 4096
                {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::InvalidArgument,
                            message: "invalid buffer dimensions or stride".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let expected_bytes = (stride as usize).saturating_mul(height as usize);
                let mut fd_iter = fds.drain(..);
                let buffer = if has_buffer {
                    let Some(fd) = fd_iter.next() else {
                        return (
                            CompositorMsg::Error {
                                code: ErrorCode::ProtocolError,
                                message: "missing buffer fd".to_owned(),
                            },
                            Vec::new(),
                        );
                    };
                    match ShmMemfd::from_owned_fd(fd, expected_bytes) {
                        Ok(shm) => Some(shm),
                        Err(e) => {
                            return (
                                CompositorMsg::Error {
                                    code: ErrorCode::InvalidArgument,
                                    message: format!("invalid buffer fd: {e}"),
                                },
                                Vec::new(),
                            );
                        }
                    }
                } else {
                    None
                };
                let acquire_fence = if has_acquire_fence {
                    fd_iter.next().map(SyncFence::from_owned_fd)
                } else {
                    None
                };
                let release_fence = if has_release_fence {
                    fd_iter.next().map(SyncFence::from_owned_fd)
                } else {
                    None
                };

                let Some(surface) = self.surfaces.get_mut(&surface_id) else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::NotFound,
                            message: "surface destroyed".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                if surface.pending.len() >= self.config.quotas.max_pending_commits as usize {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::QuotaExceeded,
                            message: "pending commit queue full".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let commit_seq = self.next_commit_seq;
                self.next_commit_seq += 1;
                surface.pending.push_back(PendingCommit {
                    commit_seq,
                    submitted_at_frame: self.frame_seq,
                    width,
                    height,
                    stride,
                    pos_x,
                    pos_y,
                    color,
                    protection,
                    semantics,
                    buffer,
                    acquire_fence,
                    release_fence,
                });
                (CompositorMsg::CommitAccepted { commit_seq }, Vec::new())
            }

            CompositorMsg::SetLayout {
                cap_handle,
                target_surface_id,
                rect,
                dry_run,
            } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::LayoutControl {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit layout control".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let Some(surface) = self.surfaces.get_mut(&target_surface_id) else {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: false,
                            reason: "target surface not found".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                // Layout control cannot move TrustedShell security strata.
                if surface.stratum >= Stratum::SecurePrompt {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: false,
                            reason: "cannot reposition protected security stratum".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if rect.width == 0 || rect.height == 0 {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: false,
                            reason: "layout rect must have non-zero area".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                if dry_run {
                    return (
                        CompositorMsg::LayoutResult {
                            applied: false,
                            valid: true,
                            reason: "dry-run valid".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                surface.layout_override = Some(rect);
                (
                    CompositorMsg::LayoutResult {
                        applied: true,
                        valid: true,
                        reason: "applied".to_owned(),
                    },
                    Vec::new(),
                )
            }

            CompositorMsg::PollCapture { cap_handle } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if self.frame_seq == 0 {
                    return (CompositorMsg::NoFrame, Vec::new());
                }
                match scope {
                    CapabilityScope::CaptureOutput => {
                        let w = self.config.width;
                        let h = self.config.height;
                        let stride = w * 4;
                        match export_pixels_memfd(&self.capture_framebuffer) {
                            Ok(fd) => (
                                CompositorMsg::CaptureFrame {
                                    frame_seq: self.frame_seq,
                                    width: w,
                                    height: h,
                                    stride,
                                    redacted: self.capture_output_redacted,
                                },
                                vec![fd],
                            ),
                            Err(e) => (
                                CompositorMsg::Error {
                                    code: ErrorCode::ProtocolError,
                                    message: format!("capture export failed: {e}"),
                                },
                                Vec::new(),
                            ),
                        }
                    }
                    CapabilityScope::CaptureSurface { target_surface_id } => {
                        let Some(surface) = self.surfaces.get(&target_surface_id) else {
                            return (CompositorMsg::NoFrame, Vec::new());
                        };
                        let Some(ref latched) = surface.committed else {
                            return (CompositorMsg::NoFrame, Vec::new());
                        };
                        let redact =
                            latched.protection.capture_excluded || latched.protection.secure_heap;
                        let pixels = if redact {
                            vec![REDACTED_PIXEL; latched.pixels.len()]
                        } else {
                            latched.pixels.clone()
                        };
                        let stride = latched.width * 4;
                        match export_pixels_memfd(&pixels) {
                            Ok(fd) => (
                                CompositorMsg::CaptureFrame {
                                    frame_seq: self.frame_seq,
                                    width: latched.width,
                                    height: latched.height,
                                    stride,
                                    redacted: redact,
                                },
                                vec![fd],
                            ),
                            Err(e) => (
                                CompositorMsg::Error {
                                    code: ErrorCode::ProtocolError,
                                    message: format!("capture export failed: {e}"),
                                },
                                Vec::new(),
                            ),
                        }
                    }
                    _ => (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit capture".to_owned(),
                        },
                        Vec::new(),
                    ),
                }
            }

            CompositorMsg::QuerySemantics { cap_handle } => {
                let scope = match self.validate_capability(conn_idx, cap_handle) {
                    Ok(s) => s,
                    Err((code, message)) => {
                        return (CompositorMsg::Error { code, message }, Vec::new());
                    }
                };
                if scope != CapabilityScope::ReadSemantics {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "capability does not permit semantics read".to_owned(),
                        },
                        Vec::new(),
                    );
                }
                let mut nodes = Vec::new();
                for s in self.surfaces.values() {
                    if let Some(ref latched) = s.committed {
                        for sem in &latched.semantics {
                            nodes.push((s.id, sem.clone()));
                        }
                    }
                }
                nodes.sort_by_key(|(sid, node)| (*sid, node.id));
                (CompositorMsg::SemanticsSnapshot { nodes }, Vec::new())
            }

            CompositorMsg::PollFeedback { surface_handle } => {
                let Some(&ClientObject::Surface { surface_id }) =
                    self.conns[conn_idx].handles.get(surface_handle)
                else {
                    return (
                        CompositorMsg::Error {
                            code: ErrorCode::Unauthorized,
                            message: "invalid surface handle".to_owned(),
                        },
                        Vec::new(),
                    );
                };
                let Some(surface) = self.surfaces.get_mut(&surface_id) else {
                    return (CompositorMsg::NoFeedback, Vec::new());
                };
                match surface.feedback.pop_front() {
                    Some(fb) => (
                        CompositorMsg::PresentationFeedback {
                            frame_seq: fb.frame_seq,
                            timestamp_ns: fb.timestamp_ns,
                            commit_seq: fb.commit_seq,
                            dropped: fb.dropped,
                        },
                        Vec::new(),
                    ),
                    None => (CompositorMsg::NoFeedback, Vec::new()),
                }
            }

            _ => (
                CompositorMsg::Error {
                    code: ErrorCode::ProtocolError,
                    message: "unexpected compositor request".to_owned(),
                },
                Vec::new(),
            ),
        }
    }
}

fn read_argb_pixels(shm: &ShmMemfd, width: u32, height: u32, stride: u32) -> Vec<u32> {
    let mut out = vec![0u32; (width as usize) * (height as usize)];
    if let Ok(map) = shm.map_read_only() {
        let src = map.as_slice();
        for y in 0..height as usize {
            let row_off = y * (stride as usize);
            for x in 0..width as usize {
                let off = row_off + x * 4;
                if off + 4 <= src.len() {
                    out[y * (width as usize) + x] =
                        u32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]]);
                }
            }
        }
    }
    out
}

fn export_pixels_memfd(pixels: &[u32]) -> io::Result<OwnedFd> {
    let byte_len = pixels.len() * 4;
    let shm = ShmMemfd::create(byte_len)?;
    {
        let mut map = shm.map_mut()?;
        let dst = map.as_mut_slice();
        for (i, px) in pixels.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&px.to_le_bytes());
        }
    }
    // Duplicate fd as owned via try_clone_to_owned on BorrowedFd (safe, zero unsafe).
    shm.as_fd().try_clone_to_owned()
}

fn fill_rect(fb: &mut [u32], fb_w: u32, fb_h: u32, rect: Rect, color: u32) {
    let x0 = rect.x.max(0) as u32;
    let y0 = rect.y.max(0) as u32;
    let x1 = (rect.x.saturating_add(rect.width as i32)).clamp(0, fb_w as i32) as u32;
    let y1 = (rect.y.saturating_add(rect.height as i32)).clamp(0, fb_h as i32) as u32;
    for y in y0..y1 {
        let row = (y as usize) * (fb_w as usize);
        for x in x0..x1 {
            fb[row + x as usize] = color;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_surface(
    fb: &mut [u32],
    fb_w: u32,
    fb_h: u32,
    dst_x: i32,
    dst_y: i32,
    src_w: u32,
    src_h: u32,
    src: &[u32],
    redact: bool,
) {
    for sy in 0..src_h as i32 {
        let dy = dst_y + sy;
        if dy < 0 || dy >= fb_h as i32 {
            continue;
        }
        let d_row = (dy as usize) * (fb_w as usize);
        let s_row = (sy as usize) * (src_w as usize);
        for sx in 0..src_w as i32 {
            let dx = dst_x + sx;
            if dx < 0 || dx >= fb_w as i32 {
                continue;
            }
            if redact {
                fb[d_row + dx as usize] = REDACTED_PIXEL;
                continue;
            }
            let px = src[s_row + sx as usize];
            let alpha = (px >> 24) & 0xFF;
            if alpha == 0xFF {
                fb[d_row + dx as usize] = px;
            } else if alpha > 0 {
                fb[d_row + dx as usize] = blend_src_over(px, fb[d_row + dx as usize]);
            }
        }
    }
}

fn blend_src_over(src: u32, dst: u32) -> u32 {
    let sa = (src >> 24) & 0xFF;
    let inv = 255 - sa;
    let r = (((src >> 16) & 0xFF) * sa + ((dst >> 16) & 0xFF) * inv) / 255;
    let g = (((src >> 8) & 0xFF) * sa + ((dst >> 8) & 0xFF) * inv) / 255;
    let b = ((src & 0xFF) * sa + (dst & 0xFF) * inv) / 255;
    (0xFF << 24) | (r << 16) | (g << 8) | b
}
