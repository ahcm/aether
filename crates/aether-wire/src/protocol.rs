//! Wire protocol message definitions and deterministic encoders/decoders
//! for Control (Broker <-> Compositor), Broker (Client <-> Broker),
//! and Compositor (Client <-> Compositor) channels.

use crate::codec::{Decoder, Encoder, MAX_VEC_ITEMS, WireError, decode_frame, encode_frame};
use crate::ocap::{CapabilityGrant, CapabilityId, CapabilityScope, Handle, IdentityId, Token};

/// Compositor z-order strata. Higher variants strictly occlude lower variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Stratum {
    Background = 0,
    Normal = 1,
    Floating = 2,
    Overlay = 3,
    SecurePrompt = 4,
    Indicator = 5,
    SessionLock = 6,
}

impl Stratum {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(Self::Background),
            1 => Ok(Self::Normal),
            2 => Ok(Self::Floating),
            3 => Ok(Self::Overlay),
            4 => Ok(Self::SecurePrompt),
            5 => Ok(Self::Indicator),
            6 => Ok(Self::SessionLock),
            other => Err(WireError::InvalidDiscriminant("Stratum", u32::from(other))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ColorSpace {
    Srgb = 0,
    Bt2020Pq = 1,
    Bt2020Hlg = 2,
    /// Windows scRGB extended linear (BT.709 primaries, linear light, 1.0 == 80 nits).
    ScRgbLinear = 3,
}

impl ColorSpace {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(Self::Srgb),
            1 => Ok(Self::Bt2020Pq),
            2 => Ok(Self::Bt2020Hlg),
            3 => Ok(Self::ScRgbLinear),
            other => Err(WireError::InvalidDiscriminant("ColorSpace", u32::from(other))),
        }
    }

    pub fn is_hdr(self) -> bool {
        !matches!(self, Self::Srgb)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorMeta {
    pub color_space: ColorSpace,
    pub max_luminance_nits: u32,
    pub sdr_white_nits: u32,
}

impl Default for ColorMeta {
    fn default() -> Self {
        Self {
            color_space: ColorSpace::Srgb,
            max_luminance_nits: 250,
            sdr_white_nits: 203,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Deterministic surface transform: 16.16 fixed-point scale + orthogonal rotation (0/90/180/270 deg).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transform2D {
    pub scale_x_fp16: u32,
    pub scale_y_fp16: u32,
    pub rotation_deg: u16,
}

impl Default for Transform2D {
    fn default() -> Self {
        Self {
            scale_x_fp16: 65_536,
            scale_y_fp16: 65_536,
            rotation_deg: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    PointerMove { x: i32, y: i32 },
    PointerButton { button: u32, pressed: bool },
    Key { keycode: u32, modifiers: u16, pressed: bool },
    /// High-resolution pointer scroll in 1/120th-notch units (Wayland sign: +vertical = down, +horizontal = right).
    PointerAxis { vertical: i32, horizontal: i32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveredInput {
    pub target_surface_id: u64,
    pub event: InputEvent,
    pub hotkey_cap_handle: Option<Handle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceInfo {
    pub surface_id: u64,
    pub stratum: Stratum,
    pub parent_id: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub focused: bool,
    pub fullscreen_requested: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferFormatMeta {
    pub fourcc: u32,
    pub modifier: u64,
    pub offset: u32,
}

impl Default for BufferFormatMeta {
    fn default() -> Self {
        // DRM_FORMAT_ARGB8888 ('A','R','2','4'), DRM_FORMAT_MOD_LINEAR (0).
        Self {
            fourcc: 0x3432_5241,
            modifier: 0,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProtectionFlags {
    pub capture_excluded: bool,
    pub secure_heap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SemanticRole {
    Window = 0,
    Button = 1,
    TextField = 2,
    Region = 3,
    Alert = 4,
}

impl SemanticRole {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(Self::Window),
            1 => Ok(Self::Button),
            2 => Ok(Self::TextField),
            3 => Ok(Self::Region),
            4 => Ok(Self::Alert),
            other => Err(WireError::InvalidDiscriminant(
                "SemanticRole",
                u32::from(other),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticNode {
    pub id: u32,
    pub role: SemanticRole,
    pub bounds: Rect,
    pub focusable: bool,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum ErrorCode {
    Unauthorized = 1,
    Revoked = 2,
    Expired = 3,
    QuotaExceeded = 4,
    InvalidArgument = 5,
    NotFound = 6,
    ProtocolError = 7,
    RateLimited = 8,
}

impl ErrorCode {
    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Unauthorized),
            2 => Ok(Self::Revoked),
            3 => Ok(Self::Expired),
            4 => Ok(Self::QuotaExceeded),
            5 => Ok(Self::InvalidArgument),
            6 => Ok(Self::NotFound),
            7 => Ok(Self::ProtocolError),
            8 => Ok(Self::RateLimited),
            other => Err(WireError::InvalidDiscriminant("ErrorCode", u32::from(other))),
        }
    }
}

// --- Shared field codecs ---

fn encode_scope(enc: &mut Encoder, scope: &CapabilityScope) {
    match scope {
        CapabilityScope::CreateSurface { max_stratum } => {
            enc.put_u8(1);
            enc.put_u8(*max_stratum as u8);
        }
        CapabilityScope::CaptureSurface { target_surface_id } => {
            enc.put_u8(2);
            enc.put_u64(*target_surface_id);
        }
        CapabilityScope::CaptureOutput => enc.put_u8(3),
        CapabilityScope::LayoutControl => enc.put_u8(4),
        CapabilityScope::ReadSemantics => enc.put_u8(5),
        CapabilityScope::RegisterHotkey { keycode, modifiers } => {
            enc.put_u8(6);
            enc.put_u32(*keycode);
            enc.put_u16(*modifiers);
        }
        CapabilityScope::InjectInput { target_surface_id } => {
            enc.put_u8(7);
            enc.put_u64(*target_surface_id);
        }
        CapabilityScope::ClipboardRead => enc.put_u8(8),
        CapabilityScope::ClipboardWrite => enc.put_u8(9),
    }
}

fn decode_scope(dec: &mut Decoder<'_>) -> Result<CapabilityScope, WireError> {
    match dec.get_u8()? {
        1 => Ok(CapabilityScope::CreateSurface {
            max_stratum: Stratum::from_u8(dec.get_u8()?)?,
        }),
        2 => Ok(CapabilityScope::CaptureSurface {
            target_surface_id: dec.get_u64()?,
        }),
        3 => Ok(CapabilityScope::CaptureOutput),
        4 => Ok(CapabilityScope::LayoutControl),
        5 => Ok(CapabilityScope::ReadSemantics),
        6 => Ok(CapabilityScope::RegisterHotkey {
            keycode: dec.get_u32()?,
            modifiers: dec.get_u16()?,
        }),
        7 => Ok(CapabilityScope::InjectInput {
            target_surface_id: dec.get_u64()?,
        }),
        8 => Ok(CapabilityScope::ClipboardRead),
        9 => Ok(CapabilityScope::ClipboardWrite),
        other => Err(WireError::InvalidDiscriminant(
            "CapabilityScope",
            u32::from(other),
        )),
    }
}

fn encode_grant(enc: &mut Encoder, grant: &CapabilityGrant) {
    enc.put_u64(grant.cap_id.0);
    enc.put_u64(grant.identity.0);
    encode_scope(enc, &grant.scope);
    enc.put_u64(grant.expires_at_frame);
    enc.put_fixed(&grant.activation_token);
}

fn decode_grant(dec: &mut Decoder<'_>) -> Result<CapabilityGrant, WireError> {
    Ok(CapabilityGrant {
        cap_id: CapabilityId(dec.get_u64()?),
        identity: IdentityId(dec.get_u64()?),
        scope: decode_scope(dec)?,
        expires_at_frame: dec.get_u64()?,
        activation_token: dec.get_fixed::<16>()?,
    })
}

fn encode_rect(enc: &mut Encoder, r: &Rect) {
    enc.put_i32(r.x);
    enc.put_i32(r.y);
    enc.put_u32(r.width);
    enc.put_u32(r.height);
}

fn decode_rect(dec: &mut Decoder<'_>) -> Result<Rect, WireError> {
    Ok(Rect {
        x: dec.get_i32()?,
        y: dec.get_i32()?,
        width: dec.get_u32()?,
        height: dec.get_u32()?,
    })
}

fn encode_transform(enc: &mut Encoder, t: &Transform2D) {
    enc.put_u32(t.scale_x_fp16);
    enc.put_u32(t.scale_y_fp16);
    enc.put_u16(t.rotation_deg);
}

fn decode_transform(dec: &mut Decoder<'_>) -> Result<Transform2D, WireError> {
    let scale_x_fp16 = dec.get_u32()?;
    let scale_y_fp16 = dec.get_u32()?;
    let rotation_deg = dec.get_u16()?;
    if !matches!(rotation_deg, 0 | 90 | 180 | 270) || scale_x_fp16 == 0 || scale_y_fp16 == 0 {
        return Err(WireError::InvalidDiscriminant(
            "Transform2D",
            u32::from(rotation_deg),
        ));
    }
    Ok(Transform2D {
        scale_x_fp16,
        scale_y_fp16,
        rotation_deg,
    })
}

fn encode_input_event(enc: &mut Encoder, ev: &InputEvent) {
    match ev {
        InputEvent::PointerMove { x, y } => {
            enc.put_u8(1);
            enc.put_i32(*x);
            enc.put_i32(*y);
        }
        InputEvent::PointerButton { button, pressed } => {
            enc.put_u8(2);
            enc.put_u32(*button);
            enc.put_bool(*pressed);
        }
        InputEvent::Key {
            keycode,
            modifiers,
            pressed,
        } => {
            enc.put_u8(3);
            enc.put_u32(*keycode);
            enc.put_u16(*modifiers);
            enc.put_bool(*pressed);
        }
        InputEvent::PointerAxis {
            vertical,
            horizontal,
        } => {
            enc.put_u8(4);
            enc.put_i32(*vertical);
            enc.put_i32(*horizontal);
        }
    }
}

fn decode_input_event(dec: &mut Decoder<'_>) -> Result<InputEvent, WireError> {
    match dec.get_u8()? {
        1 => Ok(InputEvent::PointerMove {
            x: dec.get_i32()?,
            y: dec.get_i32()?,
        }),
        2 => Ok(InputEvent::PointerButton {
            button: dec.get_u32()?,
            pressed: dec.get_bool()?,
        }),
        3 => Ok(InputEvent::Key {
            keycode: dec.get_u32()?,
            modifiers: dec.get_u16()?,
            pressed: dec.get_bool()?,
        }),
        4 => Ok(InputEvent::PointerAxis {
            vertical: dec.get_i32()?,
            horizontal: dec.get_i32()?,
        }),
        other => Err(WireError::InvalidDiscriminant(
            "InputEvent",
            u32::from(other),
        )),
    }
}

fn encode_semantic(enc: &mut Encoder, node: &SemanticNode) -> Result<(), WireError> {
    enc.put_u32(node.id);
    enc.put_u8(node.role as u8);
    encode_rect(enc, &node.bounds);
    enc.put_bool(node.focusable);
    enc.put_str(&node.label)
}

fn decode_semantic(dec: &mut Decoder<'_>) -> Result<SemanticNode, WireError> {
    Ok(SemanticNode {
        id: dec.get_u32()?,
        role: SemanticRole::from_u8(dec.get_u8()?)?,
        bounds: decode_rect(dec)?,
        focusable: dec.get_bool()?,
        label: dec.get_str()?,
    })
}

// --- Broker <-> Compositor Control Plane ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMsg {
    RegisterIdentity {
        identity: IdentityId,
        pid: u32,
        uid: u32,
        parent: Option<IdentityId>,
        session_token: Token,
    },
    EpochGrant {
        epoch: u64,
        grant: CapabilityGrant,
    },
    EpochRevoke {
        epoch: u64,
        cap_id: CapabilityId,
    },
    EpochSync {
        epoch: u64,
        active_grants: Vec<CapabilityGrant>,
    },
    Ack {
        epoch: u64,
        frame_seq: u64,
    },
}

impl ControlMsg {
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let mut enc = Encoder::new();
        let ty = match self {
            Self::RegisterIdentity {
                identity,
                pid,
                uid,
                parent,
                session_token,
            } => {
                enc.put_u64(identity.0);
                enc.put_u32(*pid);
                enc.put_u32(*uid);
                enc.put_bool(parent.is_some());
                if let Some(p) = parent {
                    enc.put_u64(p.0);
                }
                enc.put_fixed(session_token);
                1u16
            }
            Self::EpochGrant { epoch, grant } => {
                enc.put_u64(*epoch);
                encode_grant(&mut enc, grant);
                2u16
            }
            Self::EpochRevoke { epoch, cap_id } => {
                enc.put_u64(*epoch);
                enc.put_u64(cap_id.0);
                3u16
            }
            Self::EpochSync {
                epoch,
                active_grants,
            } => {
                if active_grants.len() > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(active_grants.len()));
                }
                enc.put_u64(*epoch);
                enc.put_u32(active_grants.len() as u32);
                for g in active_grants {
                    encode_grant(&mut enc, g);
                }
                4u16
            }
            Self::Ack { epoch, frame_seq } => {
                enc.put_u64(*epoch);
                enc.put_u64(*frame_seq);
                5u16
            }
        };
        encode_frame(ty, &enc.into_bytes(), 0)
    }

    pub fn decode(bytes: &[u8], fds: usize) -> Result<Self, WireError> {
        let (ty, payload) = decode_frame(bytes, fds)?;
        let mut dec = Decoder::new(payload);
        let msg = match ty {
            1 => {
                let identity = IdentityId(dec.get_u64()?);
                let pid = dec.get_u32()?;
                let uid = dec.get_u32()?;
                let has_parent = dec.get_bool()?;
                let parent = if has_parent {
                    Some(IdentityId(dec.get_u64()?))
                } else {
                    None
                };
                let session_token = dec.get_fixed::<16>()?;
                Self::RegisterIdentity {
                    identity,
                    pid,
                    uid,
                    parent,
                    session_token,
                }
            }
            2 => Self::EpochGrant {
                epoch: dec.get_u64()?,
                grant: decode_grant(&mut dec)?,
            },
            3 => Self::EpochRevoke {
                epoch: dec.get_u64()?,
                cap_id: CapabilityId(dec.get_u64()?),
            },
            4 => {
                let epoch = dec.get_u64()?;
                let count = dec.get_u32()? as usize;
                if count > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(count));
                }
                let mut active_grants = Vec::with_capacity(count);
                for _ in 0..count {
                    active_grants.push(decode_grant(&mut dec)?);
                }
                Self::EpochSync {
                    epoch,
                    active_grants,
                }
            }
            5 => Self::Ack {
                epoch: dec.get_u64()?,
                frame_seq: dec.get_u64()?,
            },
            other => {
                return Err(WireError::InvalidDiscriminant(
                    "ControlMsg",
                    u32::from(other),
                ));
            }
        };
        dec.finish()?;
        Ok(msg)
    }
}

// --- Client <-> Policy Broker ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerMsg {
    Authenticate,
    AuthenticateSubIdentity {
        session_token: Token,
    },
    Authenticated {
        identity: IdentityId,
        session_token: Token,
    },
    DelegateSubIdentity {
        label: String,
        allowed_scopes: Vec<CapabilityScope>,
    },
    SubIdentityIssued {
        identity: IdentityId,
        session_token: Token,
    },
    RequestCapability {
        scope: CapabilityScope,
        ttl_frames: u64,
    },
    CapabilityGranted {
        cap_id: CapabilityId,
        epoch: u64,
        activation_token: Token,
    },
    RevokeCapability {
        cap_id: CapabilityId,
    },
    Revoked {
        cap_id: CapabilityId,
        epoch: u64,
    },
    Denied {
        code: ErrorCode,
        reason: String,
    },
}

impl BrokerMsg {
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let mut enc = Encoder::new();
        let ty = match self {
            Self::Authenticate => 10u16,
            Self::AuthenticateSubIdentity { session_token } => {
                enc.put_fixed(session_token);
                11u16
            }
            Self::Authenticated {
                identity,
                session_token,
            } => {
                enc.put_u64(identity.0);
                enc.put_fixed(session_token);
                12u16
            }
            Self::DelegateSubIdentity {
                label,
                allowed_scopes,
            } => {
                if allowed_scopes.len() > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(allowed_scopes.len()));
                }
                enc.put_str(label)?;
                enc.put_u32(allowed_scopes.len() as u32);
                for s in allowed_scopes {
                    encode_scope(&mut enc, s);
                }
                13u16
            }
            Self::SubIdentityIssued {
                identity,
                session_token,
            } => {
                enc.put_u64(identity.0);
                enc.put_fixed(session_token);
                14u16
            }
            Self::RequestCapability { scope, ttl_frames } => {
                encode_scope(&mut enc, scope);
                enc.put_u64(*ttl_frames);
                15u16
            }
            Self::CapabilityGranted {
                cap_id,
                epoch,
                activation_token,
            } => {
                enc.put_u64(cap_id.0);
                enc.put_u64(*epoch);
                enc.put_fixed(activation_token);
                16u16
            }
            Self::RevokeCapability { cap_id } => {
                enc.put_u64(cap_id.0);
                17u16
            }
            Self::Revoked { cap_id, epoch } => {
                enc.put_u64(cap_id.0);
                enc.put_u64(*epoch);
                18u16
            }
            Self::Denied { code, reason } => {
                enc.put_u16(*code as u16);
                enc.put_str(reason)?;
                19u16
            }
        };
        encode_frame(ty, &enc.into_bytes(), 0)
    }

    pub fn decode(bytes: &[u8], fds: usize) -> Result<Self, WireError> {
        let (ty, payload) = decode_frame(bytes, fds)?;
        let mut dec = Decoder::new(payload);
        let msg = match ty {
            10 => Self::Authenticate,
            11 => Self::AuthenticateSubIdentity {
                session_token: dec.get_fixed::<16>()?,
            },
            12 => Self::Authenticated {
                identity: IdentityId(dec.get_u64()?),
                session_token: dec.get_fixed::<16>()?,
            },
            13 => {
                let label = dec.get_str()?;
                let count = dec.get_u32()? as usize;
                if count > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(count));
                }
                let mut allowed_scopes = Vec::with_capacity(count);
                for _ in 0..count {
                    allowed_scopes.push(decode_scope(&mut dec)?);
                }
                Self::DelegateSubIdentity {
                    label,
                    allowed_scopes,
                }
            }
            14 => Self::SubIdentityIssued {
                identity: IdentityId(dec.get_u64()?),
                session_token: dec.get_fixed::<16>()?,
            },
            15 => Self::RequestCapability {
                scope: decode_scope(&mut dec)?,
                ttl_frames: dec.get_u64()?,
            },
            16 => Self::CapabilityGranted {
                cap_id: CapabilityId(dec.get_u64()?),
                epoch: dec.get_u64()?,
                activation_token: dec.get_fixed::<16>()?,
            },
            17 => Self::RevokeCapability {
                cap_id: CapabilityId(dec.get_u64()?),
            },
            18 => Self::Revoked {
                cap_id: CapabilityId(dec.get_u64()?),
                epoch: dec.get_u64()?,
            },
            19 => Self::Denied {
                code: ErrorCode::from_u16(dec.get_u16()?)?,
                reason: dec.get_str()?,
            },
            other => {
                return Err(WireError::InvalidDiscriminant(
                    "BrokerMsg",
                    u32::from(other),
                ));
            }
        };
        dec.finish()?;
        Ok(msg)
    }
}

// --- Client <-> Compositor Data Plane ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositorMsg {
    Hello {
        session_token: Token,
    },
    Welcome {
        identity: IdentityId,
        output_width: u32,
        output_height: u32,
        output_refresh_mhz: u32,
        output_mm_width: u32,
        output_mm_height: u32,
    },
    /// Registers client-to-compositor request ring and compositor-to-client reply ring (2 memfds).
    RegisterShmRings {
        req_capacity: u32,
        rep_capacity: u32,
    },
    ActivateCapability {
        activation_token: Token,
    },
    CapabilityActivated {
        handle: Handle,
    },
    CreateSurface {
        cap_handle: Handle,
        stratum: Stratum,
    },
    CreateSubsurface {
        cap_handle: Handle,
        parent_surface_handle: Handle,
        z_index: i32,
        sync_with_parent: bool,
    },
    SurfaceCreated {
        surface_handle: Handle,
        surface_id: u64,
    },
    DestroySurface {
        surface_handle: Handle,
    },
    Ok,
    CommitSurface {
        surface_handle: Handle,
        width: u32,
        height: u32,
        stride: u32,
        pos_x: i32,
        pos_y: i32,
        damage: Rect,
        clip: Option<Rect>,
        transform: Transform2D,
        buffer_format: BufferFormatMeta,
        color: ColorMeta,
        protection: ProtectionFlags,
        semantics: Vec<SemanticNode>,
        has_buffer: bool,
        has_acquire_fence: bool,
        has_release_fence: bool,
    },
    CommitAccepted {
        commit_seq: u64,
    },
    SetLayout {
        cap_handle: Handle,
        target_surface_id: u64,
        rect: Rect,
        dry_run: bool,
    },
    LayoutResult {
        applied: bool,
        valid: bool,
        reason: String,
    },
    PollCapture {
        cap_handle: Handle,
    },
    CaptureFrame {
        frame_seq: u64,
        width: u32,
        height: u32,
        stride: u32,
        redacted: bool,
    },
    NoFrame,
    QuerySemantics {
        cap_handle: Handle,
    },
    SemanticsSnapshot {
        nodes: Vec<(u64, SemanticNode)>,
    },
    PollFeedback {
        surface_handle: Handle,
    },
    PresentationFeedback {
        frame_seq: u64,
        timestamp_ns: u64,
        commit_seq: u64,
        dropped: bool,
    },
    NoFeedback,
    PollInput,
    InputEventMsg {
        delivered: DeliveredInput,
    },
    NoInput,
    InjectInput {
        cap_handle: Handle,
        event: InputEvent,
    },
    ListSurfaces {
        cap_handle: Handle,
    },
    SurfaceList {
        surfaces: Vec<SurfaceInfo>,
    },
    SetClipboard {
        cap_handle: Handle,
        mime: String,
        data: Vec<u8>,
    },
    GetClipboard {
        cap_handle: Handle,
    },
    ClipboardData {
        mime: String,
        data: Vec<u8>,
    },
    NoClipboard,
    FocusSurface {
        cap_handle: Handle,
        target_surface_id: u64,
    },
    CloseSurface {
        cap_handle: Handle,
        target_surface_id: u64,
    },
    GetSurfaceLayout {
        surface_handle: Handle,
    },
    SurfaceLayout {
        rect: Option<Rect>,
        focused: bool,
    },
    SetSurfaceFullscreen {
        surface_handle: Handle,
        fullscreen: bool,
    },
    SetHdrEnabled {
        cap_handle: Handle,
        enabled: bool,
    },
    GetHdrState,
    HdrState {
        enabled: bool,
        max_nits: u32,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

impl CompositorMsg {
    pub fn expected_fd_count(&self) -> usize {
        match self {
            Self::RegisterShmRings { .. } => 2,
            Self::CommitSurface {
                has_buffer,
                has_acquire_fence,
                has_release_fence,
                ..
            } => usize::from(*has_buffer)
                + usize::from(*has_acquire_fence)
                + usize::from(*has_release_fence),
            Self::CaptureFrame { .. } => 1,
            _ => 0,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let mut enc = Encoder::new();
        let fd_count = self.expected_fd_count();
        let ty = match self {
            Self::Hello { session_token } => {
                enc.put_fixed(session_token);
                100u16
            }
            Self::Welcome {
                identity,
                output_width,
                output_height,
                output_refresh_mhz,
                output_mm_width,
                output_mm_height,
            } => {
                enc.put_u64(identity.0);
                enc.put_u32(*output_width);
                enc.put_u32(*output_height);
                enc.put_u32(*output_refresh_mhz);
                enc.put_u32(*output_mm_width);
                enc.put_u32(*output_mm_height);
                101u16
            }
            Self::RegisterShmRings {
                req_capacity,
                rep_capacity,
            } => {
                enc.put_u32(*req_capacity);
                enc.put_u32(*rep_capacity);
                121u16
            }
            Self::ActivateCapability { activation_token } => {
                enc.put_fixed(activation_token);
                102u16
            }
            Self::CapabilityActivated { handle } => {
                enc.put_u32(handle.0);
                103u16
            }
            Self::CreateSurface {
                cap_handle,
                stratum,
            } => {
                enc.put_u32(cap_handle.0);
                enc.put_u8(*stratum as u8);
                104u16
            }
            Self::CreateSubsurface {
                cap_handle,
                parent_surface_handle,
                z_index,
                sync_with_parent,
            } => {
                enc.put_u32(cap_handle.0);
                enc.put_u32(parent_surface_handle.0);
                enc.put_i32(*z_index);
                enc.put_bool(*sync_with_parent);
                122u16
            }
            Self::SurfaceCreated {
                surface_handle,
                surface_id,
            } => {
                enc.put_u32(surface_handle.0);
                enc.put_u64(*surface_id);
                105u16
            }
            Self::DestroySurface { surface_handle } => {
                enc.put_u32(surface_handle.0);
                106u16
            }
            Self::Ok => 107u16,
            Self::CommitSurface {
                surface_handle,
                width,
                height,
                stride,
                pos_x,
                pos_y,
                damage,
                clip,
                transform,
                buffer_format,
                color,
                protection,
                semantics,
                has_buffer,
                has_acquire_fence,
                has_release_fence,
            } => {
                if semantics.len() > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(semantics.len()));
                }
                enc.put_u32(surface_handle.0);
                enc.put_u32(*width);
                enc.put_u32(*height);
                enc.put_u32(*stride);
                enc.put_i32(*pos_x);
                enc.put_i32(*pos_y);
                encode_rect(&mut enc, damage);
                enc.put_bool(clip.is_some());
                if let Some(c) = clip {
                    encode_rect(&mut enc, c);
                }
                encode_transform(&mut enc, transform);
                enc.put_u32(buffer_format.fourcc);
                enc.put_u64(buffer_format.modifier);
                enc.put_u32(buffer_format.offset);
                enc.put_u8(color.color_space as u8);
                enc.put_u32(color.max_luminance_nits);
                enc.put_u32(color.sdr_white_nits);
                enc.put_bool(protection.capture_excluded);
                enc.put_bool(protection.secure_heap);
                enc.put_u32(semantics.len() as u32);
                for node in semantics {
                    encode_semantic(&mut enc, node)?;
                }
                enc.put_bool(*has_buffer);
                enc.put_bool(*has_acquire_fence);
                enc.put_bool(*has_release_fence);
                108u16
            }
            Self::CommitAccepted { commit_seq } => {
                enc.put_u64(*commit_seq);
                109u16
            }
            Self::SetLayout {
                cap_handle,
                target_surface_id,
                rect,
                dry_run,
            } => {
                enc.put_u32(cap_handle.0);
                enc.put_u64(*target_surface_id);
                encode_rect(&mut enc, rect);
                enc.put_bool(*dry_run);
                110u16
            }
            Self::LayoutResult {
                applied,
                valid,
                reason,
            } => {
                enc.put_bool(*applied);
                enc.put_bool(*valid);
                enc.put_str(reason)?;
                111u16
            }
            Self::PollCapture { cap_handle } => {
                enc.put_u32(cap_handle.0);
                112u16
            }
            Self::CaptureFrame {
                frame_seq,
                width,
                height,
                stride,
                redacted,
            } => {
                enc.put_u64(*frame_seq);
                enc.put_u32(*width);
                enc.put_u32(*height);
                enc.put_u32(*stride);
                enc.put_bool(*redacted);
                113u16
            }
            Self::NoFrame => 114u16,
            Self::QuerySemantics { cap_handle } => {
                enc.put_u32(cap_handle.0);
                115u16
            }
            Self::SemanticsSnapshot { nodes } => {
                if nodes.len() > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(nodes.len()));
                }
                enc.put_u32(nodes.len() as u32);
                for (surface_id, node) in nodes {
                    enc.put_u64(*surface_id);
                    encode_semantic(&mut enc, node)?;
                }
                116u16
            }
            Self::PollFeedback { surface_handle } => {
                enc.put_u32(surface_handle.0);
                117u16
            }
            Self::PresentationFeedback {
                frame_seq,
                timestamp_ns,
                commit_seq,
                dropped,
            } => {
                enc.put_u64(*frame_seq);
                enc.put_u64(*timestamp_ns);
                enc.put_u64(*commit_seq);
                enc.put_bool(*dropped);
                118u16
            }
            Self::NoFeedback => 119u16,
            Self::PollInput => 123u16,
            Self::InputEventMsg { delivered } => {
                enc.put_u64(delivered.target_surface_id);
                encode_input_event(&mut enc, &delivered.event);
                enc.put_bool(delivered.hotkey_cap_handle.is_some());
                if let Some(h) = delivered.hotkey_cap_handle {
                    enc.put_u32(h.0);
                }
                124u16
            }
            Self::NoInput => 125u16,
            Self::InjectInput { cap_handle, event } => {
                enc.put_u32(cap_handle.0);
                encode_input_event(&mut enc, event);
                126u16
            }
            Self::ListSurfaces { cap_handle } => {
                enc.put_u32(cap_handle.0);
                127u16
            }
            Self::SurfaceList { surfaces } => {
                if surfaces.len() > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(surfaces.len()));
                }
                enc.put_u32(surfaces.len() as u32);
                for s in surfaces {
                    enc.put_u64(s.surface_id);
                    enc.put_u8(s.stratum as u8);
                    enc.put_bool(s.parent_id.is_some());
                    if let Some(p) = s.parent_id {
                        enc.put_u64(p);
                    }
                    enc.put_u32(s.width);
                    enc.put_u32(s.height);
                    enc.put_i32(s.pos_x);
                    enc.put_i32(s.pos_y);
                    enc.put_bool(s.focused);
                    enc.put_bool(s.fullscreen_requested);
                }
                128u16
            }
            Self::SetClipboard {
                cap_handle,
                mime,
                data,
            } => {
                if data.len() > 32 * 1024 {
                    return Err(WireError::PayloadTooLarge(data.len()));
                }
                enc.put_u32(cap_handle.0);
                enc.put_str(mime)?;
                enc.put_u32(data.len() as u32);
                for &b in data {
                    enc.put_u8(b);
                }
                129u16
            }
            Self::GetClipboard { cap_handle } => {
                enc.put_u32(cap_handle.0);
                130u16
            }
            Self::ClipboardData { mime, data } => {
                if data.len() > 32 * 1024 {
                    return Err(WireError::PayloadTooLarge(data.len()));
                }
                enc.put_str(mime)?;
                enc.put_u32(data.len() as u32);
                for &b in data {
                    enc.put_u8(b);
                }
                131u16
            }
            Self::NoClipboard => 132u16,
            Self::FocusSurface {
                cap_handle,
                target_surface_id,
            } => {
                enc.put_u32(cap_handle.0);
                enc.put_u64(*target_surface_id);
                133u16
            }
            Self::CloseSurface {
                cap_handle,
                target_surface_id,
            } => {
                enc.put_u32(cap_handle.0);
                enc.put_u64(*target_surface_id);
                134u16
            }
            Self::GetSurfaceLayout { surface_handle } => {
                enc.put_u32(surface_handle.0);
                135u16
            }
            Self::SurfaceLayout { rect, focused } => {
                enc.put_bool(rect.is_some());
                if let Some(r) = rect {
                    encode_rect(&mut enc, r);
                }
                enc.put_bool(*focused);
                136u16
            }
            Self::SetSurfaceFullscreen {
                surface_handle,
                fullscreen,
            } => {
                enc.put_u32(surface_handle.0);
                enc.put_bool(*fullscreen);
                137u16
            }
            Self::SetHdrEnabled {
                cap_handle,
                enabled,
            } => {
                enc.put_u32(cap_handle.0);
                enc.put_bool(*enabled);
                138u16
            }
            Self::GetHdrState => 139u16,
            Self::HdrState { enabled, max_nits } => {
                enc.put_bool(*enabled);
                enc.put_u32(*max_nits);
                140u16
            }
            Self::Error { code, message } => {
                enc.put_u16(*code as u16);
                enc.put_str(message)?;
                120u16
            }
        };
        encode_frame(ty, &enc.into_bytes(), fd_count)
    }

    pub fn decode(bytes: &[u8], fds: usize) -> Result<Self, WireError> {
        let (ty, payload) = decode_frame(bytes, fds)?;
        let mut dec = Decoder::new(payload);
        let msg = match ty {
            100 => Self::Hello {
                session_token: dec.get_fixed::<16>()?,
            },
            101 => Self::Welcome {
                identity: IdentityId(dec.get_u64()?),
                output_width: dec.get_u32()?,
                output_height: dec.get_u32()?,
                output_refresh_mhz: dec.get_u32()?,
                output_mm_width: dec.get_u32()?,
                output_mm_height: dec.get_u32()?,
            },
            102 => Self::ActivateCapability {
                activation_token: dec.get_fixed::<16>()?,
            },
            103 => Self::CapabilityActivated {
                handle: Handle(dec.get_u32()?),
            },
            104 => Self::CreateSurface {
                cap_handle: Handle(dec.get_u32()?),
                stratum: Stratum::from_u8(dec.get_u8()?)?,
            },
            105 => Self::SurfaceCreated {
                surface_handle: Handle(dec.get_u32()?),
                surface_id: dec.get_u64()?,
            },
            106 => Self::DestroySurface {
                surface_handle: Handle(dec.get_u32()?),
            },
            107 => Self::Ok,
            108 => {
                let surface_handle = Handle(dec.get_u32()?);
                let width = dec.get_u32()?;
                let height = dec.get_u32()?;
                let stride = dec.get_u32()?;
                let pos_x = dec.get_i32()?;
                let pos_y = dec.get_i32()?;
                let damage = decode_rect(&mut dec)?;
                let has_clip = dec.get_bool()?;
                let clip = if has_clip {
                    Some(decode_rect(&mut dec)?)
                } else {
                    None
                };
                let transform = decode_transform(&mut dec)?;
                let buffer_format = BufferFormatMeta {
                    fourcc: dec.get_u32()?,
                    modifier: dec.get_u64()?,
                    offset: dec.get_u32()?,
                };
                let color = ColorMeta {
                    color_space: ColorSpace::from_u8(dec.get_u8()?)?,
                    max_luminance_nits: dec.get_u32()?,
                    sdr_white_nits: dec.get_u32()?,
                };
                let protection = ProtectionFlags {
                    capture_excluded: dec.get_bool()?,
                    secure_heap: dec.get_bool()?,
                };
                let sem_count = dec.get_u32()? as usize;
                if sem_count > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(sem_count));
                }
                let mut semantics = Vec::with_capacity(sem_count);
                for _ in 0..sem_count {
                    semantics.push(decode_semantic(&mut dec)?);
                }
                let has_buffer = dec.get_bool()?;
                let has_acquire_fence = dec.get_bool()?;
                let has_release_fence = dec.get_bool()?;
                Self::CommitSurface {
                    surface_handle,
                    width,
                    height,
                    stride,
                    pos_x,
                    pos_y,
                    damage,
                    clip,
                    transform,
                    buffer_format,
                    color,
                    protection,
                    semantics,
                    has_buffer,
                    has_acquire_fence,
                    has_release_fence,
                }
            }
            109 => Self::CommitAccepted {
                commit_seq: dec.get_u64()?,
            },
            110 => Self::SetLayout {
                cap_handle: Handle(dec.get_u32()?),
                target_surface_id: dec.get_u64()?,
                rect: decode_rect(&mut dec)?,
                dry_run: dec.get_bool()?,
            },
            111 => Self::LayoutResult {
                applied: dec.get_bool()?,
                valid: dec.get_bool()?,
                reason: dec.get_str()?,
            },
            112 => Self::PollCapture {
                cap_handle: Handle(dec.get_u32()?),
            },
            113 => Self::CaptureFrame {
                frame_seq: dec.get_u64()?,
                width: dec.get_u32()?,
                height: dec.get_u32()?,
                stride: dec.get_u32()?,
                redacted: dec.get_bool()?,
            },
            114 => Self::NoFrame,
            115 => Self::QuerySemantics {
                cap_handle: Handle(dec.get_u32()?),
            },
            116 => {
                let count = dec.get_u32()? as usize;
                if count > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(count));
                }
                let mut nodes = Vec::with_capacity(count);
                for _ in 0..count {
                    let sid = dec.get_u64()?;
                    let node = decode_semantic(&mut dec)?;
                    nodes.push((sid, node));
                }
                Self::SemanticsSnapshot { nodes }
            }
            117 => Self::PollFeedback {
                surface_handle: Handle(dec.get_u32()?),
            },
            118 => Self::PresentationFeedback {
                frame_seq: dec.get_u64()?,
                timestamp_ns: dec.get_u64()?,
                commit_seq: dec.get_u64()?,
                dropped: dec.get_bool()?,
            },
            119 => Self::NoFeedback,
            120 => Self::Error {
                code: ErrorCode::from_u16(dec.get_u16()?)?,
                message: dec.get_str()?,
            },
            121 => Self::RegisterShmRings {
                req_capacity: dec.get_u32()?,
                rep_capacity: dec.get_u32()?,
            },
            122 => Self::CreateSubsurface {
                cap_handle: Handle(dec.get_u32()?),
                parent_surface_handle: Handle(dec.get_u32()?),
                z_index: dec.get_i32()?,
                sync_with_parent: dec.get_bool()?,
            },
            123 => Self::PollInput,
            124 => {
                let target_surface_id = dec.get_u64()?;
                let event = decode_input_event(&mut dec)?;
                let has_hk = dec.get_bool()?;
                let hotkey_cap_handle = if has_hk {
                    Some(Handle(dec.get_u32()?))
                } else {
                    None
                };
                Self::InputEventMsg {
                    delivered: DeliveredInput {
                        target_surface_id,
                        event,
                        hotkey_cap_handle,
                    },
                }
            }
            125 => Self::NoInput,
            126 => Self::InjectInput {
                cap_handle: Handle(dec.get_u32()?),
                event: decode_input_event(&mut dec)?,
            },
            127 => Self::ListSurfaces {
                cap_handle: Handle(dec.get_u32()?),
            },
            128 => {
                let count = dec.get_u32()? as usize;
                if count > MAX_VEC_ITEMS {
                    return Err(WireError::VecTooLong(count));
                }
                let mut surfaces = Vec::with_capacity(count);
                for _ in 0..count {
                    let surface_id = dec.get_u64()?;
                    let stratum = Stratum::from_u8(dec.get_u8()?)?;
                    let has_p = dec.get_bool()?;
                    let parent_id = if has_p { Some(dec.get_u64()?) } else { None };
                    let width = dec.get_u32()?;
                    let height = dec.get_u32()?;
                    let pos_x = dec.get_i32()?;
                    let pos_y = dec.get_i32()?;
                    let focused = dec.get_bool()?;
                    let fullscreen_requested = dec.get_bool()?;
                    surfaces.push(SurfaceInfo {
                        surface_id,
                        stratum,
                        parent_id,
                        width,
                        height,
                        pos_x,
                        pos_y,
                        focused,
                        fullscreen_requested,
                    });
                }
                Self::SurfaceList { surfaces }
            }
            129 => {
                let cap_handle = Handle(dec.get_u32()?);
                let mime = dec.get_str()?;
                let len = dec.get_u32()? as usize;
                if len > 32 * 1024 {
                    return Err(WireError::PayloadTooLarge(len));
                }
                let mut data = Vec::with_capacity(len);
                for _ in 0..len {
                    data.push(dec.get_u8()?);
                }
                Self::SetClipboard {
                    cap_handle,
                    mime,
                    data,
                }
            }
            130 => Self::GetClipboard {
                cap_handle: Handle(dec.get_u32()?),
            },
            131 => {
                let mime = dec.get_str()?;
                let len = dec.get_u32()? as usize;
                if len > 32 * 1024 {
                    return Err(WireError::PayloadTooLarge(len));
                }
                let mut data = Vec::with_capacity(len);
                for _ in 0..len {
                    data.push(dec.get_u8()?);
                }
                Self::ClipboardData { mime, data }
            }
            132 => Self::NoClipboard,
            133 => Self::FocusSurface {
                cap_handle: Handle(dec.get_u32()?),
                target_surface_id: dec.get_u64()?,
            },
            134 => Self::CloseSurface {
                cap_handle: Handle(dec.get_u32()?),
                target_surface_id: dec.get_u64()?,
            },
            135 => Self::GetSurfaceLayout {
                surface_handle: Handle(dec.get_u32()?),
            },
            136 => {
                let has_rect = dec.get_bool()?;
                let rect = if has_rect {
                    Some(decode_rect(&mut dec)?)
                } else {
                    None
                };
                let focused = dec.get_bool()?;
                Self::SurfaceLayout { rect, focused }
            }
            137 => Self::SetSurfaceFullscreen {
                surface_handle: Handle(dec.get_u32()?),
                fullscreen: dec.get_bool()?,
            },
            138 => Self::SetHdrEnabled {
                cap_handle: Handle(dec.get_u32()?),
                enabled: dec.get_bool()?,
            },
            139 => Self::GetHdrState,
            140 => Self::HdrState {
                enabled: dec.get_bool()?,
                max_nits: dec.get_u32()?,
            },
            other => {
                return Err(WireError::InvalidDiscriminant(
                    "CompositorMsg",
                    u32::from(other),
                ));
            }
        };
        dec.finish()?;
        if msg.expected_fd_count() != fds {
            return Err(WireError::FdCountMismatch {
                expected: msg.expected_fd_count(),
                actual: fds,
            });
        }
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_commit_and_control_msgs() {
        let commit = CompositorMsg::CommitSurface {
            surface_handle: Handle(7),
            width: 64,
            height: 64,
            stride: 256,
            pos_x: 10,
            pos_y: 20,
            damage: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            clip: None,
            transform: Transform2D::default(),
            buffer_format: BufferFormatMeta::default(),
            color: ColorMeta::default(),
            protection: ProtectionFlags {
                capture_excluded: true,
                secure_heap: false,
            },
            semantics: vec![SemanticNode {
                id: 1,
                role: SemanticRole::Button,
                bounds: Rect {
                    x: 10,
                    y: 20,
                    width: 64,
                    height: 64,
                },
                focusable: true,
                label: "Submit".to_owned(),
            }],
            has_buffer: true,
            has_acquire_fence: true,
            has_release_fence: true,
        };
        let bytes = commit.encode().unwrap();
        let decoded = CompositorMsg::decode(&bytes, 3).unwrap();
        assert_eq!(commit, decoded);

        let grant = ControlMsg::EpochGrant {
            epoch: 4,
            grant: CapabilityGrant {
                cap_id: CapabilityId(9),
                identity: IdentityId(2),
                scope: CapabilityScope::CaptureSurface {
                    target_surface_id: 42,
                },
                expires_at_frame: 100,
                activation_token: [0xAB; 16],
            },
        };
        let gbytes = grant.encode().unwrap();
        let gdec = ControlMsg::decode(&gbytes, 0).unwrap();
        assert_eq!(grant, gdec);
    }
}
