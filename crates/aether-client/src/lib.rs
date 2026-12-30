#![forbid(unsafe_code)]

//! Aether Client SDK for Policy Broker (control plane) and Compositor (data plane).

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use aether_wire::{
    BrokerMsg, BufferFormatMeta, CapabilityId, CapabilityScope, ColorMeta, CompositorMsg,
    DeliveredInput, ErrorCode, FRAME_HEADER_LEN, Handle, IdentityId, InputEvent, MAX_PAYLOAD_BYTES,
    ProtectionFlags, Rect, RingError, SemanticNode, SeqPacketStream, ShmMemfd, ShmRingConsumer,
    ShmRingProducer, Stratum, SurfaceInfo, SyncFence, Token, Transform2D,
};

#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    Wire(aether_wire::WireError),
    Denied { code: ErrorCode, reason: String },
    UnexpectedReply(&'static str),
}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<aether_wire::WireError> for ClientError {
    fn from(e: aether_wire::WireError) -> Self {
        Self::Wire(e)
    }
}

pub struct BrokerClient {
    stream: SeqPacketStream,
    rx_buf: Vec<u8>,
}

impl BrokerClient {
    pub fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self::from_stream(SeqPacketStream::connect(path)?))
    }

    pub fn from_stream(stream: SeqPacketStream) -> Self {
        Self {
            stream,
            rx_buf: vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN],
        }
    }

    pub fn send_request(&mut self, msg: &BrokerMsg) -> Result<(), ClientError> {
        let bytes = msg.encode()?;
        self.stream.send_packet(&bytes, &[])?;
        Ok(())
    }

    pub fn recv_reply(&mut self) -> Result<BrokerMsg, ClientError> {
        let mut fds = Vec::new();
        let n = self.stream.recv_packet(&mut self.rx_buf, &mut fds)?;
        if n == 0 {
            return Err(ClientError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "broker closed connection",
            )));
        }
        Ok(BrokerMsg::decode(&self.rx_buf[..n], fds.len())?)
    }

    pub fn roundtrip(&mut self, msg: &BrokerMsg) -> Result<BrokerMsg, ClientError> {
        self.send_request(msg)?;
        self.recv_reply()
    }

    pub fn authenticate(&mut self) -> Result<(IdentityId, Token), ClientError> {
        match self.roundtrip(&BrokerMsg::Authenticate)? {
            BrokerMsg::Authenticated {
                identity,
                session_token,
            } => Ok((identity, session_token)),
            BrokerMsg::Denied { code, reason } => Err(ClientError::Denied { code, reason }),
            _ => Err(ClientError::UnexpectedReply("Authenticate")),
        }
    }

    pub fn authenticate_sub_identity(
        &mut self,
        session_token: Token,
    ) -> Result<(IdentityId, Token), ClientError> {
        match self.roundtrip(&BrokerMsg::AuthenticateSubIdentity { session_token })? {
            BrokerMsg::Authenticated {
                identity,
                session_token,
            } => Ok((identity, session_token)),
            BrokerMsg::Denied { code, reason } => Err(ClientError::Denied { code, reason }),
            _ => Err(ClientError::UnexpectedReply("AuthenticateSubIdentity")),
        }
    }

    pub fn delegate_sub_identity(
        &mut self,
        label: impl Into<String>,
        allowed_scopes: Vec<CapabilityScope>,
    ) -> Result<(IdentityId, Token), ClientError> {
        match self.roundtrip(&BrokerMsg::DelegateSubIdentity {
            label: label.into(),
            allowed_scopes,
        })? {
            BrokerMsg::SubIdentityIssued {
                identity,
                session_token,
            } => Ok((identity, session_token)),
            BrokerMsg::Denied { code, reason } => Err(ClientError::Denied { code, reason }),
            _ => Err(ClientError::UnexpectedReply("DelegateSubIdentity")),
        }
    }

    pub fn request_capability(
        &mut self,
        scope: CapabilityScope,
        ttl_frames: u64,
    ) -> Result<(CapabilityId, u64, Token), ClientError> {
        match self.roundtrip(&BrokerMsg::RequestCapability { scope, ttl_frames })? {
            BrokerMsg::CapabilityGranted {
                cap_id,
                epoch,
                activation_token,
            } => Ok((cap_id, epoch, activation_token)),
            BrokerMsg::Denied { code, reason } => Err(ClientError::Denied { code, reason }),
            _ => Err(ClientError::UnexpectedReply("RequestCapability")),
        }
    }

    pub fn revoke_capability(&mut self, cap_id: CapabilityId) -> Result<u64, ClientError> {
        match self.roundtrip(&BrokerMsg::RevokeCapability { cap_id })? {
            BrokerMsg::Revoked { epoch, .. } => Ok(epoch),
            BrokerMsg::Denied { code, reason } => Err(ClientError::Denied { code, reason }),
            _ => Err(ClientError::UnexpectedReply("RevokeCapability")),
        }
    }
}

impl AsFd for BrokerClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

#[derive(Debug)]
pub struct CapturedFrame {
    pub frame_seq: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub redacted: bool,
    pub shm: ShmMemfd,
}

impl CapturedFrame {
    pub fn pixel(&self, x: u32, y: u32) -> io::Result<u32> {
        let map = self.shm.map_read_only()?;
        let off = (y as usize) * (self.stride as usize) + (x as usize) * 4;
        let s = map.as_slice();
        Ok(u32::from_le_bytes([
            s[off],
            s[off + 1],
            s[off + 2],
            s[off + 3],
        ]))
    }
}

pub struct CommitParams<'a> {
    pub surface_handle: Handle,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub damage: Rect,
    pub clip: Option<Rect>,
    pub transform: Transform2D,
    pub color: ColorMeta,
    pub protection: ProtectionFlags,
    pub semantics: Vec<SemanticNode>,
    pub buffer: Option<&'a ShmMemfd>,
    pub acquire_fence: Option<&'a SyncFence>,
    pub release_fence: Option<&'a SyncFence>,
}

/// Parameters for committing a raw buffer fd (such as a Vulkan-exported DMA-BUF) with explicit
/// DRM fourcc/modifier/offset metadata.
pub struct DmabufCommitParams<'a> {
    pub surface_handle: Handle,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub damage: Rect,
    pub clip: Option<Rect>,
    pub transform: Transform2D,
    pub buffer_format: BufferFormatMeta,
    pub color: ColorMeta,
    pub protection: ProtectionFlags,
    pub semantics: Vec<SemanticNode>,
    pub dmabuf_fd: Option<BorrowedFd<'a>>,
    pub acquire_fence: Option<&'a SyncFence>,
    pub release_fence: Option<&'a SyncFence>,
}

pub struct CompositorClient {
    stream: SeqPacketStream,
    rx_buf: Vec<u8>,
    req_ring: Option<ShmRingProducer>,
    rep_ring: Option<ShmRingConsumer>,
    output_refresh_mhz: u32,
    output_mm_width: u32,
    output_mm_height: u32,
}

impl CompositorClient {
    pub fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self::from_stream(SeqPacketStream::connect(path)?))
    }

    pub fn from_stream(stream: SeqPacketStream) -> Self {
        Self {
            stream,
            rx_buf: vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN],
            req_ring: None,
            rep_ring: None,
            output_refresh_mhz: 60_000,
            output_mm_width: 600,
            output_mm_height: 340,
        }
    }

    pub fn output_refresh_mhz(&self) -> u32 {
        self.output_refresh_mhz
    }

    pub fn output_physical_mm(&self) -> (u32, u32) {
        (self.output_mm_width, self.output_mm_height)
    }

    /// Allocates and registers paired SPSC shared-memory rings with the Compositor
    /// for zero-syscall fd-less control/layout/feedback roundtrips.
    pub fn enable_shm_rings(&mut self, capacity: usize) -> Result<(), ClientError> {
        let req = ShmRingProducer::create(capacity)?;
        let rep = ShmRingConsumer::create(capacity)?;
        let msg = CompositorMsg::RegisterShmRings {
            req_capacity: capacity as u32,
            rep_capacity: capacity as u32,
        };
        let fds = [req.as_fd(), rep.as_fd()];
        match self.roundtrip_seqpacket(&msg, &fds)?.0 {
            CompositorMsg::Ok => {
                self.req_ring = Some(req);
                self.rep_ring = Some(rep);
                Ok(())
            }
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("RegisterShmRings")),
        }
    }

    pub fn send_request(
        &mut self,
        msg: &CompositorMsg,
        fds: &[BorrowedFd<'_>],
    ) -> Result<(), ClientError> {
        let bytes = msg.encode()?;
        self.stream.send_packet(&bytes, fds)?;
        Ok(())
    }

    pub fn recv_reply(&mut self) -> Result<(CompositorMsg, Vec<OwnedFd>), ClientError> {
        let mut fds = Vec::new();
        let n = self.stream.recv_packet(&mut self.rx_buf, &mut fds)?;
        if n == 0 {
            return Err(ClientError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "compositor closed connection",
            )));
        }
        let msg = CompositorMsg::decode(&self.rx_buf[..n], fds.len())?;
        Ok((msg, fds))
    }

    pub fn roundtrip_seqpacket(
        &mut self,
        msg: &CompositorMsg,
        fds: &[BorrowedFd<'_>],
    ) -> Result<(CompositorMsg, Vec<OwnedFd>), ClientError> {
        self.send_request(msg, fds)?;
        self.recv_reply()
    }

    pub fn roundtrip(
        &mut self,
        msg: &CompositorMsg,
        fds: &[BorrowedFd<'_>],
    ) -> Result<(CompositorMsg, Vec<OwnedFd>), ClientError> {
        let can_use_ring = fds.is_empty()
            && !matches!(msg, CompositorMsg::PollCapture { .. })
            && self.req_ring.is_some()
            && self.rep_ring.is_some();
        if can_use_ring {
            let bytes = msg.encode()?;
            let req = self.req_ring.as_mut().unwrap();
            loop {
                match req.try_push(&bytes) {
                    Ok(()) => break,
                    Err(RingError::Full) => std::thread::yield_now(),
                    Err(e) => {
                        return Err(ClientError::Io(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            format!("shm req ring error: {e:?}"),
                        )));
                    }
                }
            }
            let rep = self.rep_ring.as_mut().unwrap();
            let mut out = Vec::new();
            loop {
                match rep.try_pop(&mut out) {
                    Ok(()) => {
                        let decoded = CompositorMsg::decode(&out, 0)?;
                        return Ok((decoded, Vec::new()));
                    }
                    Err(RingError::Empty) => std::thread::yield_now(),
                    Err(e) => {
                        return Err(ClientError::Io(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            format!("shm rep ring error: {e:?}"),
                        )));
                    }
                }
            }
        }
        self.roundtrip_seqpacket(msg, fds)
    }

    pub fn hello(&mut self, session_token: Token) -> Result<(IdentityId, u32, u32), ClientError> {
        match self.roundtrip(&CompositorMsg::Hello { session_token }, &[])?.0 {
            CompositorMsg::Welcome {
                identity,
                output_width,
                output_height,
                output_refresh_mhz,
                output_mm_width,
                output_mm_height,
            } => {
                self.output_refresh_mhz = output_refresh_mhz.max(1_000);
                self.output_mm_width = output_mm_width.max(1);
                self.output_mm_height = output_mm_height.max(1);
                Ok((identity, output_width, output_height))
            }
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("Hello")),
        }
    }

    pub fn activate_capability(&mut self, activation_token: Token) -> Result<Handle, ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::ActivateCapability { activation_token },
                &[],
            )?
            .0
        {
            CompositorMsg::CapabilityActivated { handle } => Ok(handle),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("ActivateCapability")),
        }
    }

    pub fn create_surface(
        &mut self,
        cap_handle: Handle,
        stratum: Stratum,
    ) -> Result<(Handle, u64), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::CreateSurface {
                    cap_handle,
                    stratum,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::SurfaceCreated {
                surface_handle,
                surface_id,
            } => Ok((surface_handle, surface_id)),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("CreateSurface")),
        }
    }

    pub fn create_subsurface(
        &mut self,
        cap_handle: Handle,
        parent_surface_handle: Handle,
        z_index: i32,
        sync_with_parent: bool,
    ) -> Result<(Handle, u64), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::CreateSubsurface {
                    cap_handle,
                    parent_surface_handle,
                    z_index,
                    sync_with_parent,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::SurfaceCreated {
                surface_handle,
                surface_id,
            } => Ok((surface_handle, surface_id)),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("CreateSubsurface")),
        }
    }

    pub fn destroy_surface(&mut self, surface_handle: Handle) -> Result<(), ClientError> {
        match self
            .roundtrip(&CompositorMsg::DestroySurface { surface_handle }, &[])?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("DestroySurface")),
        }
    }

    pub fn commit_surface(&mut self, params: CommitParams<'_>) -> Result<u64, ClientError> {
        self.commit_surface_with_format(params, BufferFormatMeta::default())
    }

    pub fn commit_surface_with_format(
        &mut self,
        params: CommitParams<'_>,
        buffer_format: BufferFormatMeta,
    ) -> Result<u64, ClientError> {
        self.commit_surface_dmabuf(DmabufCommitParams {
            surface_handle: params.surface_handle,
            width: params.width,
            height: params.height,
            stride: params.stride,
            pos_x: params.pos_x,
            pos_y: params.pos_y,
            damage: params.damage,
            clip: params.clip,
            transform: params.transform,
            buffer_format,
            color: params.color,
            protection: params.protection,
            semantics: params.semantics,
            dmabuf_fd: params.buffer.map(AsFd::as_fd),
            acquire_fence: params.acquire_fence,
            release_fence: params.release_fence,
        })
    }

    /// Commits a surface with a raw `BorrowedFd` (e.g. Vulkan-exported DMA-BUF or `ShmMemfd`)
    /// and explicit `BufferFormatMeta` (fourcc, DRM modifier, byte offset).
    pub fn commit_surface_dmabuf(
        &mut self,
        params: DmabufCommitParams<'_>,
    ) -> Result<u64, ClientError> {
        let mut fds = Vec::new();
        if let Some(b) = params.dmabuf_fd {
            fds.push(b);
        }
        if let Some(a) = params.acquire_fence {
            fds.push(a.as_fd());
        }
        if let Some(r) = params.release_fence {
            fds.push(r.as_fd());
        }
        let msg = CompositorMsg::CommitSurface {
            surface_handle: params.surface_handle,
            width: params.width,
            height: params.height,
            stride: params.stride,
            pos_x: params.pos_x,
            pos_y: params.pos_y,
            damage: params.damage,
            clip: params.clip,
            transform: params.transform,
            buffer_format: params.buffer_format,
            color: params.color,
            protection: params.protection,
            semantics: params.semantics,
            has_buffer: params.dmabuf_fd.is_some(),
            has_acquire_fence: params.acquire_fence.is_some(),
            has_release_fence: params.release_fence.is_some(),
        };
        match self.roundtrip(&msg, &fds)?.0 {
            CompositorMsg::CommitAccepted { commit_seq } => Ok(commit_seq),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("CommitSurface")),
        }
    }

    pub fn set_layout(
        &mut self,
        cap_handle: Handle,
        target_surface_id: u64,
        rect: Rect,
        dry_run: bool,
    ) -> Result<(bool, bool, String), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::SetLayout {
                    cap_handle,
                    target_surface_id,
                    rect,
                    dry_run,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::LayoutResult {
                applied,
                valid,
                reason,
            } => Ok((applied, valid, reason)),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("SetLayout")),
        }
    }

    pub fn poll_capture(&mut self, cap_handle: Handle) -> Result<Option<CapturedFrame>, ClientError> {
        let (msg, mut fds) = self.roundtrip(&CompositorMsg::PollCapture { cap_handle }, &[])?;
        match msg {
            CompositorMsg::CaptureFrame {
                frame_seq,
                width,
                height,
                stride,
                redacted,
            } => {
                let fd = fds
                    .pop()
                    .ok_or(ClientError::UnexpectedReply("missing capture fd"))?;
                let shm = ShmMemfd::from_owned_fd(fd, (stride as usize) * (height as usize))?;
                Ok(Some(CapturedFrame {
                    frame_seq,
                    width,
                    height,
                    stride,
                    redacted,
                    shm,
                }))
            }
            CompositorMsg::NoFrame => Ok(None),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("PollCapture")),
        }
    }

    pub fn query_semantics(
        &mut self,
        cap_handle: Handle,
    ) -> Result<Vec<(u64, SemanticNode)>, ClientError> {
        match self
            .roundtrip(&CompositorMsg::QuerySemantics { cap_handle }, &[])?
            .0
        {
            CompositorMsg::SemanticsSnapshot { nodes } => Ok(nodes),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("QuerySemantics")),
        }
    }

    pub fn poll_feedback(
        &mut self,
        surface_handle: Handle,
    ) -> Result<Option<(u64, u64, u64, bool)>, ClientError> {
        match self
            .roundtrip(&CompositorMsg::PollFeedback { surface_handle }, &[])?
            .0
        {
            CompositorMsg::PresentationFeedback {
                frame_seq,
                timestamp_ns,
                commit_seq,
                dropped,
            } => Ok(Some((frame_seq, timestamp_ns, commit_seq, dropped))),
            CompositorMsg::NoFeedback => Ok(None),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("PollFeedback")),
        }
    }

    pub fn poll_input(&mut self) -> Result<Option<DeliveredInput>, ClientError> {
        match self.roundtrip(&CompositorMsg::PollInput, &[])?.0 {
            CompositorMsg::InputEventMsg { delivered } => Ok(Some(delivered)),
            CompositorMsg::NoInput => Ok(None),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("PollInput")),
        }
    }

    pub fn inject_input(
        &mut self,
        cap_handle: Handle,
        event: InputEvent,
    ) -> Result<(), ClientError> {
        match self
            .roundtrip(&CompositorMsg::InjectInput { cap_handle, event }, &[])?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("InjectInput")),
        }
    }

    pub fn list_surfaces(&mut self, cap_handle: Handle) -> Result<Vec<SurfaceInfo>, ClientError> {
        match self
            .roundtrip(&CompositorMsg::ListSurfaces { cap_handle }, &[])?
            .0
        {
            CompositorMsg::SurfaceList { surfaces } => Ok(surfaces),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("ListSurfaces")),
        }
    }

    pub fn set_clipboard(
        &mut self,
        cap_handle: Handle,
        mime: impl Into<String>,
        data: Vec<u8>,
    ) -> Result<(), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::SetClipboard {
                    cap_handle,
                    mime: mime.into(),
                    data,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("SetClipboard")),
        }
    }

    pub fn get_clipboard(
        &mut self,
        cap_handle: Handle,
    ) -> Result<Option<(String, Vec<u8>)>, ClientError> {
        match self
            .roundtrip(&CompositorMsg::GetClipboard { cap_handle }, &[])?
            .0
        {
            CompositorMsg::ClipboardData { mime, data } => Ok(Some((mime, data))),
            CompositorMsg::NoClipboard => Ok(None),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("GetClipboard")),
        }
    }

    pub fn focus_surface(
        &mut self,
        cap_handle: Handle,
        target_surface_id: u64,
    ) -> Result<(), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::FocusSurface {
                    cap_handle,
                    target_surface_id,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("FocusSurface")),
        }
    }

    pub fn close_surface(
        &mut self,
        cap_handle: Handle,
        target_surface_id: u64,
    ) -> Result<(), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::CloseSurface {
                    cap_handle,
                    target_surface_id,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("CloseSurface")),
        }
    }

    pub fn get_surface_layout(
        &mut self,
        surface_handle: Handle,
    ) -> Result<(Option<Rect>, bool), ClientError> {
        match self
            .roundtrip(&CompositorMsg::GetSurfaceLayout { surface_handle }, &[])?
            .0
        {
            CompositorMsg::SurfaceLayout { rect, focused } => Ok((rect, focused)),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("GetSurfaceLayout")),
        }
    }

    pub fn set_surface_fullscreen(
        &mut self,
        surface_handle: Handle,
        fullscreen: bool,
    ) -> Result<(), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::SetSurfaceFullscreen {
                    surface_handle,
                    fullscreen,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("SetSurfaceFullscreen")),
        }
    }

    pub fn set_hdr_enabled(
        &mut self,
        cap_handle: Handle,
        enabled: bool,
    ) -> Result<(), ClientError> {
        match self
            .roundtrip(
                &CompositorMsg::SetHdrEnabled {
                    cap_handle,
                    enabled,
                },
                &[],
            )?
            .0
        {
            CompositorMsg::Ok => Ok(()),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("SetHdrEnabled")),
        }
    }

    pub fn get_hdr_state(&mut self) -> Result<(bool, u32), ClientError> {
        match self.roundtrip(&CompositorMsg::GetHdrState, &[])?.0 {
            CompositorMsg::HdrState { enabled, max_nits } => Ok((enabled, max_nits)),
            CompositorMsg::Error { code, message } => Err(ClientError::Denied {
                code,
                reason: message,
            }),
            _ => Err(ClientError::UnexpectedReply("GetHdrState")),
        }
    }
}

impl AsFd for CompositorClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// Allocates a `ShmMemfd` filled with a solid ARGB8888 color.
pub fn solid_shm_buffer(width: u32, height: u32, argb: u32) -> io::Result<ShmMemfd> {
    let bytes = (width as usize) * (height as usize) * 4;
    let shm = ShmMemfd::create(bytes)?;
    {
        let mut map = shm.map_mut()?;
        let dst = map.as_mut_slice();
        let px = argb.to_le_bytes();
        for chunk in dst.chunks_exact_mut(4) {
            chunk.copy_from_slice(&px);
        }
    }
    Ok(shm)
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;

    #[test]
    fn clients_expose_as_fd_and_commit_surface_dmabuf_sends_fd_and_format() {
        let (b_cli_s, _b_srv_s) = SeqPacketStream::pair().unwrap();
        let broker = BrokerClient::from_stream(b_cli_s);
        assert!(broker.as_fd().as_raw_fd() >= 0);

        let (c_cli_s, c_srv_s) = SeqPacketStream::pair().unwrap();
        let mut comp = CompositorClient::from_stream(c_cli_s);
        assert!(comp.as_fd().as_raw_fd() >= 0);

        let shm = solid_shm_buffer(4, 4, 0xFF11_2233).unwrap();
        let fmt = BufferFormatMeta {
            fourcc: 0x3432_5258,
            modifier: 0x0300_0000_0060_6014,
            offset: 64,
        };
        let srv = std::thread::spawn(move || {
            let mut buf = vec![0u8; MAX_PAYLOAD_BYTES + FRAME_HEADER_LEN];
            let mut fds = Vec::new();
            let n = c_srv_s.recv_packet(&mut buf, &mut fds).unwrap();
            let msg = CompositorMsg::decode(&buf[..n], fds.len()).unwrap();
            match msg {
                CompositorMsg::CommitSurface {
                    buffer_format,
                    has_buffer,
                    ..
                } => {
                    assert!(has_buffer);
                    assert_eq!(fds.len(), 1);
                    assert_eq!(buffer_format, fmt);
                }
                other => panic!("unexpected msg: {other:?}"),
            }
            let reply = CompositorMsg::CommitAccepted { commit_seq: 42 }
                .encode()
                .unwrap();
            c_srv_s.send_packet(&reply, &[]).unwrap();
        });

        let seq = comp
            .commit_surface_dmabuf(DmabufCommitParams {
                surface_handle: Handle(1),
                width: 4,
                height: 4,
                stride: 16,
                pos_x: 0,
                pos_y: 0,
                damage: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                },
                clip: None,
                transform: Transform2D::default(),
                buffer_format: fmt,
                color: ColorMeta::default(),
                protection: ProtectionFlags::default(),
                semantics: Vec::new(),
                dmabuf_fd: Some(shm.as_fd()),
                acquire_fence: None,
                release_fence: None,
            })
            .unwrap();
        assert_eq!(seq, 42);
        srv.join().unwrap();
    }
}
