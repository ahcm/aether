#![forbid(unsafe_code)]

//! Aether Policy Broker (Control Plane).
//!
//! Responsibilities:
//! - Authenticate connecting peers via `SO_PEERCRED` or delegated sub-identity tokens.
//! - Enforce policy and attenuation bounds for capability requests.
//! - Mint and revoke capability grants with monotonic epochs.
//! - Push identity registrations and epoch deltas to the Compositor out-of-band.
//! - Record an append-only audit log of identity and capability lifecycle events.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::time::Instant;

use aether_wire::{
    BrokerMsg, CapabilityGrant, CapabilityId, CapabilityScope, ControlMsg, ErrorCode, IdentityId,
    MAX_PAYLOAD_BYTES, PeerCred, SeqPacketListener, SeqPacketStream, Stratum, Token, random_token,
};

#[derive(Debug, Clone)]
pub struct PolicyConfig {
    /// Maximum surface stratum granted to ordinary (non-TrustedShell) identities.
    pub default_max_stratum: Stratum,
    /// Policy toggle simulating user consent for capture leases.
    pub allow_capture: bool,
    /// Policy toggle for declarative layout control grants.
    pub allow_layout_control: bool,
    /// Policy toggle for native accessibility semantic queries.
    pub allow_read_semantics: bool,
    /// Policy toggle for scoped global hotkey leases.
    pub allow_hotkeys: bool,
    /// Policy toggle for scoped synthetic input injection leases.
    pub allow_input_injection: bool,
    /// Policy toggle for brokered clipboard capabilities.
    pub allow_clipboard: bool,
    /// Upper bound for capture/input-injection lease TTL (frames). Non-ephemeral (0) is denied.
    pub max_capture_ttl_frames: u64,
    /// Per-identity broker request limit within `rate_limit_window_ms` (0 disables limiting).
    pub max_requests_per_window: u32,
    /// Sliding rate-limit window duration in milliseconds.
    pub rate_limit_window_ms: u64,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            default_max_stratum: Stratum::Floating,
            allow_capture: true,
            allow_layout_control: true,
            allow_read_semantics: true,
            allow_hotkeys: true,
            allow_input_injection: true,
            allow_clipboard: true,
            max_capture_ttl_frames: 600,
            max_requests_per_window: 128,
            rate_limit_window_ms: 1_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IdentityRecord {
    pub id: IdentityId,
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub parent: Option<IdentityId>,
    pub label: String,
    pub session_token: Token,
    /// `Some(scopes)` constrains an attenuated sub-identity to the listed scopes or narrower.
    pub allowed_scopes: Option<Vec<CapabilityScope>>,
    pub trusted_shell: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditEvent {
    IdentityAuthenticated {
        identity: IdentityId,
        pid: u32,
        uid: u32,
    },
    SubIdentityDelegated {
        parent: IdentityId,
        child: IdentityId,
        label: String,
    },
    CapabilityGranted {
        cap_id: CapabilityId,
        identity: IdentityId,
        scope: CapabilityScope,
        expires_at_frame: u64,
        epoch: u64,
    },
    CapabilityDenied {
        identity: IdentityId,
        scope: CapabilityScope,
        reason: String,
    },
    CapabilityRevoked {
        cap_id: CapabilityId,
        by_identity: IdentityId,
        epoch: u64,
    },
    EpochSynced {
        epoch: u64,
        active_count: usize,
    },
    RateLimitExceeded {
        identity: Option<IdentityId>,
        pid: u32,
    },
}

struct BrokerConn {
    stream: SeqPacketStream,
    peer_cred: PeerCred,
    identity: Option<IdentityId>,
    unauth_timestamps_ms: VecDeque<u64>,
    is_trusted_socket: bool,
}

pub struct PolicyBroker {
    listener: Option<SeqPacketListener>,
    trusted_listener: Option<SeqPacketListener>,
    control_link: Option<SeqPacketStream>,
    conns: Vec<BrokerConn>,
    policy: PolicyConfig,
    epoch: u64,
    compositor_frame_seq: u64,
    next_identity_id: u64,
    next_cap_id: u64,
    identities: HashMap<IdentityId, IdentityRecord>,
    token_to_identity: HashMap<Token, IdentityId>,
    trusted_shell_identities: HashSet<IdentityId>,
    active_grants: HashMap<CapabilityId, CapabilityGrant>,
    rate_windows: HashMap<IdentityId, VecDeque<u64>>,
    started_at: Instant,
    clock_offset_ms: u64,
    audit_log: Vec<AuditEvent>,
    rx_buf: Vec<u8>,
}

impl PolicyBroker {
    pub fn new(
        listener: Option<SeqPacketListener>,
        control_link: Option<SeqPacketStream>,
        policy: PolicyConfig,
    ) -> io::Result<Self> {
        if let Some(ref l) = listener {
            l.set_nonblocking(true)?;
        }
        if let Some(ref link) = control_link {
            link.set_nonblocking(true)?;
        }
        Ok(Self {
            listener,
            trusted_listener: None,
            control_link,
            conns: Vec::new(),
            policy,
            epoch: 0,
            compositor_frame_seq: 0,
            next_identity_id: 1,
            next_cap_id: 1,
            identities: HashMap::new(),
            token_to_identity: HashMap::new(),
            trusted_shell_identities: HashSet::new(),
            active_grants: HashMap::new(),
            rate_windows: HashMap::new(),
            started_at: Instant::now(),
            clock_offset_ms: 0,
            audit_log: Vec::new(),
            rx_buf: vec![0u8; MAX_PAYLOAD_BYTES + aether_wire::FRAME_HEADER_LEN],
        })
    }

    /// Advances the broker's monotonic clock for deterministic rate-limit tests.
    pub fn advance_clock_ms(&mut self, delta_ms: u64) {
        self.clock_offset_ms = self.clock_offset_ms.saturating_add(delta_ms);
    }

    fn now_ms(&self) -> u64 {
        (self.started_at.elapsed().as_millis() as u64).saturating_add(self.clock_offset_ms)
    }

    fn check_rate_limit(&mut self, conn_idx: usize) -> bool {
        let limit = self.policy.max_requests_per_window as usize;
        if limit == 0 {
            return true;
        }
        let now = self.now_ms();
        let window = self.policy.rate_limit_window_ms.max(1);
        let identity = self.conns[conn_idx].identity;
        let pid = self.conns[conn_idx].peer_cred.pid.max(0) as u32;

        let queue = match identity {
            Some(id) => self.rate_windows.entry(id).or_default(),
            None => &mut self.conns[conn_idx].unauth_timestamps_ms,
        };
        while let Some(&ts) = queue.front() {
            if now.saturating_sub(ts) >= window {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= limit {
            self.audit_log
                .push(AuditEvent::RateLimitExceeded { identity, pid });
            return false;
        }
        queue.push_back(now);
        true
    }

    pub fn bind(
        socket_path: &Path,
        control_link: SeqPacketStream,
        policy: PolicyConfig,
    ) -> io::Result<Self> {
        let listener = SeqPacketListener::bind(socket_path)?;
        Self::new(Some(listener), Some(control_link), policy)
    }

    /// Binds both the standard client socket and an optional restricted TrustedShell socket.
    pub fn bind_with_trusted_socket(
        socket_path: &Path,
        trusted_socket_path: Option<&Path>,
        control_link: SeqPacketStream,
        policy: PolicyConfig,
    ) -> io::Result<Self> {
        let mut broker = Self::bind(socket_path, control_link, policy)?;
        if let Some(tpath) = trusted_socket_path {
            let tl = SeqPacketListener::bind(tpath)?;
            tl.set_nonblocking(true)?;
            broker.trusted_listener = Some(tl);
        }
        Ok(broker)
    }

    pub fn policy_mut(&mut self) -> &mut PolicyConfig {
        &mut self.policy
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn audit_log(&self) -> &[AuditEvent] {
        &self.audit_log
    }

    /// Returns all active socket descriptors for `Epoll::sync_fds`.
    pub fn watched_fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::with_capacity(self.conns.len() + 2);
        if let Some(ref l) = self.listener {
            fds.push(l.as_fd());
        }
        if let Some(ref tl) = self.trusted_listener {
            fds.push(tl.as_fd());
        }
        if let Some(ref c) = self.control_link {
            fds.push(c.as_fd());
        }
        for conn in &self.conns {
            fds.push(conn.stream.as_fd());
        }
        fds
    }

    /// Marks an authenticated identity as TrustedShell (permits SecurePrompt/Indicator/SessionLock).
    pub fn elevate_trusted_shell(&mut self, identity: IdentityId) -> bool {
        if let Some(rec) = self.identities.get_mut(&identity) {
            rec.trusted_shell = true;
            self.trusted_shell_identities.insert(identity);
            true
        } else {
            false
        }
    }

    /// Simulates or handles a Broker control-plane disconnect.
    pub fn disconnect_compositor(&mut self) {
        self.control_link = None;
    }

    /// Re-attaches the control channel and deterministically reconciles all active grants.
    pub fn reconnect_compositor(&mut self, link: SeqPacketStream) -> io::Result<()> {
        link.set_nonblocking(true)?;
        self.control_link = Some(link);
        // Re-register identities first so Compositor recognizes existing session tokens.
        let ids: Vec<IdentityRecord> = self.identities.values().cloned().collect();
        for rec in ids {
            self.send_control(&ControlMsg::RegisterIdentity {
                identity: rec.id,
                pid: rec.pid,
                uid: rec.uid,
                parent: rec.parent,
                session_token: rec.session_token,
            })?;
        }
        self.epoch += 1;
        let active_grants: Vec<CapabilityGrant> = self.active_grants.values().cloned().collect();
        let active_count = active_grants.len();
        self.send_control(&ControlMsg::EpochSync {
            epoch: self.epoch,
            active_grants,
        })?;
        self.audit_log.push(AuditEvent::EpochSynced {
            epoch: self.epoch,
            active_count,
        });
        Ok(())
    }

    /// Revokes a capability directly from policy/admin control.
    pub fn revoke_capability_admin(&mut self, cap_id: CapabilityId) -> io::Result<bool> {
        if self.active_grants.remove(&cap_id).is_none() {
            return Ok(false);
        }
        self.epoch += 1;
        self.send_control(&ControlMsg::EpochRevoke {
            epoch: self.epoch,
            cap_id,
        })?;
        self.audit_log.push(AuditEvent::CapabilityRevoked {
            cap_id,
            by_identity: IdentityId(0),
            epoch: self.epoch,
        });
        Ok(true)
    }

    /// Attaches a pre-connected client stream (used by in-process tests via `socketpair`).
    pub fn add_client_stream(&mut self, stream: SeqPacketStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        let peer_cred = stream.peer_cred()?;
        self.conns.push(BrokerConn {
            stream,
            peer_cred,
            identity: None,
            unauth_timestamps_ms: VecDeque::new(),
            is_trusted_socket: false,
        });
        Ok(())
    }

    /// Non-blocking service tick: drains compositor acks, accepts new connections,
    /// and processes ready client requests. Returns the number of client messages processed.
    pub fn poll_once(&mut self) -> io::Result<usize> {
        self.drain_control_acks();
        if let Some(ref listener) = self.listener {
            loop {
                match listener.accept() {
                    Ok(stream) => {
                        stream.set_nonblocking(true)?;
                        let peer_cred = stream.peer_cred()?;
                        self.conns.push(BrokerConn {
                            stream,
                            peer_cred,
                            identity: None,
                            unauth_timestamps_ms: VecDeque::new(),
                            is_trusted_socket: false,
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }
        if let Some(ref tl) = self.trusted_listener {
            loop {
                match tl.accept() {
                    Ok(stream) => {
                        stream.set_nonblocking(true)?;
                        let peer_cred = stream.peer_cred()?;
                        self.conns.push(BrokerConn {
                            stream,
                            peer_cred,
                            identity: None,
                            unauth_timestamps_ms: VecDeque::new(),
                            is_trusted_socket: true,
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }

        let mut processed = 0usize;
        let mut rx_buf = std::mem::take(&mut self.rx_buf);
        let mut fds = Vec::new();
        let mut disconnected = Vec::new();

        for idx in 0..self.conns.len() {
            loop {
                match self.conns[idx].stream.recv_packet(&mut rx_buf, &mut fds) {
                    Ok(0) => {
                        disconnected.push(idx);
                        break;
                    }
                    Ok(n) => {
                        processed += 1;
                        let reply = if !self.check_rate_limit(idx) {
                            BrokerMsg::Denied {
                                code: ErrorCode::RateLimited,
                                reason: "broker request rate limit exceeded".to_owned(),
                            }
                        } else {
                            match BrokerMsg::decode(&rx_buf[..n], fds.len()) {
                                Ok(msg) => self.handle_client_msg(idx, msg),
                                Err(e) => BrokerMsg::Denied {
                                    code: ErrorCode::ProtocolError,
                                    reason: format!("decode error: {e}"),
                                },
                            }
                        };
                        if let Ok(encoded) = reply.encode() {
                            let _ = self.conns[idx].stream.send_packet(&encoded, &[]);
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
        self.rx_buf = rx_buf;

        for idx in disconnected.into_iter().rev() {
            self.conns.swap_remove(idx);
        }

        Ok(processed)
    }

    fn handle_client_msg(&mut self, conn_idx: usize, msg: BrokerMsg) -> BrokerMsg {
        match msg {
            BrokerMsg::Authenticate => {
                let cred = self.conns[conn_idx].peer_cred;
                let id = IdentityId(self.next_identity_id);
                self.next_identity_id += 1;
                let token = match random_token() {
                    Ok(t) => t,
                    Err(e) => {
                        return BrokerMsg::Denied {
                            code: ErrorCode::ProtocolError,
                            reason: format!("rng failure: {e}"),
                        };
                    }
                };
                let trusted_shell = self.conns[conn_idx].is_trusted_socket;
                let rec = IdentityRecord {
                    id,
                    pid: cred.pid.max(0) as u32,
                    uid: cred.uid,
                    gid: cred.gid,
                    parent: None,
                    label: format!("pid:{}", cred.pid),
                    session_token: token,
                    allowed_scopes: None,
                    trusted_shell,
                };
                if let Err(e) = self.send_control(&ControlMsg::RegisterIdentity {
                    identity: rec.id,
                    pid: rec.pid,
                    uid: rec.uid,
                    parent: None,
                    session_token: rec.session_token,
                }) {
                    return BrokerMsg::Denied {
                        code: ErrorCode::ProtocolError,
                        reason: format!("compositor control channel unavailable: {e}"),
                    };
                }
                self.identities.insert(id, rec);
                if trusted_shell {
                    self.trusted_shell_identities.insert(id);
                }
                self.token_to_identity.insert(token, id);
                self.conns[conn_idx].identity = Some(id);
                self.audit_log.push(AuditEvent::IdentityAuthenticated {
                    identity: id,
                    pid: cred.pid.max(0) as u32,
                    uid: cred.uid,
                });
                BrokerMsg::Authenticated {
                    identity: id,
                    session_token: token,
                }
            }

            BrokerMsg::AuthenticateSubIdentity { session_token } => {
                let Some(&id) = self.token_to_identity.get(&session_token) else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "unknown sub-identity token".to_owned(),
                    };
                };
                self.conns[conn_idx].identity = Some(id);
                BrokerMsg::Authenticated {
                    identity: id,
                    session_token,
                }
            }

            BrokerMsg::DelegateSubIdentity {
                label,
                allowed_scopes,
            } => {
                let Some(parent_id) = self.conns[conn_idx].identity else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "unauthenticated peer".to_owned(),
                    };
                };
                let Some(parent) = self.identities.get(&parent_id).cloned() else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "unknown parent identity".to_owned(),
                    };
                };
                // Enforce monotonic attenuation: a sub-identity can only delegate scopes
                // within its own permitted bounds.
                if let Some(ref parent_bounds) = parent.allowed_scopes {
                    for req in &allowed_scopes {
                        if !parent_bounds.iter().any(|b| b.permits(req)) {
                            return BrokerMsg::Denied {
                                code: ErrorCode::Unauthorized,
                                reason: "cannot widen delegated sub-identity scopes".to_owned(),
                            };
                        }
                    }
                }
                let child_id = IdentityId(self.next_identity_id);
                self.next_identity_id += 1;
                let token = match random_token() {
                    Ok(t) => t,
                    Err(e) => {
                        return BrokerMsg::Denied {
                            code: ErrorCode::ProtocolError,
                            reason: format!("rng failure: {e}"),
                        };
                    }
                };
                let child = IdentityRecord {
                    id: child_id,
                    pid: parent.pid,
                    uid: parent.uid,
                    gid: parent.gid,
                    parent: Some(parent_id),
                    label: label.clone(),
                    session_token: token,
                    allowed_scopes: Some(allowed_scopes),
                    trusted_shell: false,
                };
                if let Err(e) = self.send_control(&ControlMsg::RegisterIdentity {
                    identity: child.id,
                    pid: child.pid,
                    uid: child.uid,
                    parent: child.parent,
                    session_token: child.session_token,
                }) {
                    return BrokerMsg::Denied {
                        code: ErrorCode::ProtocolError,
                        reason: format!("compositor control channel unavailable: {e}"),
                    };
                }
                self.identities.insert(child_id, child);
                self.token_to_identity.insert(token, child_id);
                self.audit_log.push(AuditEvent::SubIdentityDelegated {
                    parent: parent_id,
                    child: child_id,
                    label,
                });
                BrokerMsg::SubIdentityIssued {
                    identity: child_id,
                    session_token: token,
                }
            }

            BrokerMsg::RequestCapability { scope, ttl_frames } => {
                let Some(identity_id) = self.conns[conn_idx].identity else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "unauthenticated peer".to_owned(),
                    };
                };
                let Some(rec) = self.identities.get(&identity_id).cloned() else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "unknown identity".to_owned(),
                    };
                };
                if let Err(reason) = self.evaluate_policy(&rec, scope, ttl_frames) {
                    self.audit_log.push(AuditEvent::CapabilityDenied {
                        identity: identity_id,
                        scope,
                        reason: reason.clone(),
                    });
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason,
                    };
                }
                let activation_token = match random_token() {
                    Ok(t) => t,
                    Err(e) => {
                        return BrokerMsg::Denied {
                            code: ErrorCode::ProtocolError,
                            reason: format!("rng failure: {e}"),
                        };
                    }
                };
                self.drain_control_acks();
                let cap_id = CapabilityId(self.next_cap_id);
                self.next_cap_id += 1;
                let expires_at_frame = if ttl_frames == 0 {
                    0
                } else {
                    self.compositor_frame_seq.saturating_add(ttl_frames)
                };
                let grant = CapabilityGrant {
                    cap_id,
                    identity: identity_id,
                    scope,
                    expires_at_frame,
                    activation_token,
                };
                self.epoch += 1;
                if let Err(e) = self.send_control(&ControlMsg::EpochGrant {
                    epoch: self.epoch,
                    grant: grant.clone(),
                }) {
                    // Fail closed if control plane cannot commit grant to compositor.
                    self.epoch -= 1;
                    return BrokerMsg::Denied {
                        code: ErrorCode::ProtocolError,
                        reason: format!("compositor control channel unavailable: {e}"),
                    };
                }
                self.active_grants.insert(cap_id, grant);
                self.audit_log.push(AuditEvent::CapabilityGranted {
                    cap_id,
                    identity: identity_id,
                    scope,
                    expires_at_frame,
                    epoch: self.epoch,
                });
                BrokerMsg::CapabilityGranted {
                    cap_id,
                    epoch: self.epoch,
                    activation_token,
                }
            }

            BrokerMsg::RevokeCapability { cap_id } => {
                let Some(caller_id) = self.conns[conn_idx].identity else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "unauthenticated peer".to_owned(),
                    };
                };
                let Some(grant) = self.active_grants.get(&cap_id) else {
                    return BrokerMsg::Denied {
                        code: ErrorCode::NotFound,
                        reason: "capability not active".to_owned(),
                    };
                };
                // Owner or parent identity may revoke a capability.
                let is_owner = grant.identity == caller_id;
                let is_parent = self
                    .identities
                    .get(&grant.identity)
                    .and_then(|r| r.parent)
                    == Some(caller_id);
                if !is_owner && !is_parent {
                    return BrokerMsg::Denied {
                        code: ErrorCode::Unauthorized,
                        reason: "caller does not own capability".to_owned(),
                    };
                }
                self.active_grants.remove(&cap_id);
                self.epoch += 1;
                if let Err(e) = self.send_control(&ControlMsg::EpochRevoke {
                    epoch: self.epoch,
                    cap_id,
                }) {
                    return BrokerMsg::Denied {
                        code: ErrorCode::ProtocolError,
                        reason: format!("compositor control channel unavailable: {e}"),
                    };
                }
                self.audit_log.push(AuditEvent::CapabilityRevoked {
                    cap_id,
                    by_identity: caller_id,
                    epoch: self.epoch,
                });
                BrokerMsg::Revoked {
                    cap_id,
                    epoch: self.epoch,
                }
            }

            _ => BrokerMsg::Denied {
                code: ErrorCode::ProtocolError,
                reason: "unexpected broker message".to_owned(),
            },
        }
    }

    fn evaluate_policy(
        &self,
        rec: &IdentityRecord,
        scope: CapabilityScope,
        ttl_frames: u64,
    ) -> Result<(), String> {
        if let Some(ref bounds) = rec.allowed_scopes {
            if !bounds.iter().any(|allowed| allowed.permits(&scope)) {
                return Err("requested scope exceeds sub-identity attenuation bounds".to_owned());
            }
        }
        match scope {
            CapabilityScope::CreateSurface { max_stratum } => {
                let limit = if rec.trusted_shell {
                    Stratum::SessionLock
                } else {
                    self.policy.default_max_stratum
                };
                if max_stratum > limit {
                    return Err(format!(
                        "stratum {max_stratum:?} exceeds policy limit {limit:?}"
                    ));
                }
                Ok(())
            }
            CapabilityScope::CaptureSurface { .. } | CapabilityScope::CaptureOutput => {
                if !self.policy.allow_capture {
                    return Err("capture denied by policy".to_owned());
                }
                if ttl_frames == 0 || ttl_frames > self.policy.max_capture_ttl_frames {
                    return Err(format!(
                        "capture lease must be ephemeral (1..={} frames)",
                        self.policy.max_capture_ttl_frames
                    ));
                }
                Ok(())
            }
            CapabilityScope::LayoutControl => {
                if !self.policy.allow_layout_control {
                    return Err("layout control denied by policy".to_owned());
                }
                Ok(())
            }
            CapabilityScope::ReadSemantics => {
                if !self.policy.allow_read_semantics {
                    return Err("semantics read denied by policy".to_owned());
                }
                Ok(())
            }
            CapabilityScope::RegisterHotkey { .. } => {
                if !self.policy.allow_hotkeys {
                    return Err("hotkey registration denied by policy".to_owned());
                }
                Ok(())
            }
            CapabilityScope::InjectInput { .. } => {
                if !self.policy.allow_input_injection {
                    return Err("input injection denied by policy".to_owned());
                }
                if ttl_frames == 0 || ttl_frames > self.policy.max_capture_ttl_frames {
                    return Err(format!(
                        "input injection lease must be ephemeral (1..={} frames)",
                        self.policy.max_capture_ttl_frames
                    ));
                }
                Ok(())
            }
            CapabilityScope::ClipboardRead | CapabilityScope::ClipboardWrite => {
                if !self.policy.allow_clipboard {
                    return Err("clipboard access denied by policy".to_owned());
                }
                Ok(())
            }
        }
    }

    fn drain_control_acks(&mut self) {
        let mut disconnected = false;
        if let Some(ref link) = self.control_link {
            let mut buf = [0u8; 256];
            let mut fds = Vec::new();
            loop {
                match link.recv_packet(&mut buf, &mut fds) {
                    Ok(0) => {
                        disconnected = true;
                        break;
                    }
                    Ok(n) => {
                        if let Ok(ControlMsg::Ack { frame_seq, .. }) =
                            ControlMsg::decode(&buf[..n], fds.len())
                        {
                            self.compositor_frame_seq = frame_seq;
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
        if disconnected {
            self.control_link = None;
        }
    }

    fn send_control(&mut self, msg: &ControlMsg) -> io::Result<()> {
        self.drain_control_acks();
        let bytes = msg
            .encode()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        // Linux net.unix.max_dgram_qlen defaults to 10; retry briefly on WouldBlock while
        // the compositor drains burst control-plane updates (e.g. shell hotkey registration).
        for attempt in 0..80u32 {
            let Some(ref link) = self.control_link else {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "broker control link disconnected",
                ));
            };
            match link.send_packet(&bytes, &[]) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && attempt + 1 < 80 => {
                    if attempt < 16 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    self.drain_control_acks();
                }
                Err(e) => {
                    if e.kind() != io::ErrorKind::WouldBlock {
                        self.control_link = None;
                    }
                    return Err(e);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "compositor control channel queue full",
        ))
    }
}
