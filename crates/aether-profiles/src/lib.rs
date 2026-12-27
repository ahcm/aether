#![forbid(unsafe_code)]

//! Standardized optional Aether Profiles (A: Capture/Remote, B: Virtualization,
//! C: Confidential Compute/DRM, D: Spatial/XR) built on top of Aether Core.

pub mod profile_a;

pub use profile_a::{
    CaptureInput, CodecId, DeltaStreamDecoder, DeltaStreamEncoder, EncodedPacket, HwEncoderStub,
    ProfileAError, VideoEncoder, coalesce_damage_rects,
};
