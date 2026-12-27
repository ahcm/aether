#![forbid(unsafe_code)]

//! Standardized optional Aether Profiles (A: Capture/Remote, B: Virtualization,
//! C: Confidential Compute/DRM, D: Spatial/XR) built on top of Aether Core.

pub mod profile_a;
pub mod profile_b;
pub mod profile_c;
pub mod profile_d;

pub use profile_a::{
    CaptureInput, CodecId, DeltaStreamDecoder, DeltaStreamEncoder, EncodedPacket, HwEncoderStub,
    ProfileAError, VideoEncoder, coalesce_damage_rects,
};
pub use profile_b::{
    BoundaryBroker, BoundaryError, DriftEvent, HopMetadata, HostDisplayProfile, SideChannel,
    TranslatedGrant, VirtioSceneFragment, VmBoundaryPolicy, VmId, VmMigrationSnapshot,
};
pub use profile_c::{
    AttestationQuote, AttestationVerifier, BounceEnvelope, CapturePolicyDecision,
    ConfidentialBounceChannel, KeyedQuoteVerifier, ProfileCError, ProtectedPlaneRouter,
    ProtectedRoute, TeeKind,
};
pub use profile_d::{
    PosePredictor, PoseSample, ReprojectionAction, ReprojectionScheduler, ReprojectionTiming,
    XrLeaseManager,
};
