//! Allocator-agnostic DMA-BUF import validation and Vulkan/display constraint negotiation.

use aether_wire::IdentityId;

pub mod fourcc {
    pub const fn make_fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
        (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
    }

    pub const XRGB8888: u32 = make_fourcc(b'X', b'R', b'2', b'4');
    pub const ARGB8888: u32 = make_fourcc(b'A', b'R', b'2', b'4');
    pub const XBGR8888: u32 = make_fourcc(b'X', b'B', b'2', b'4');
    pub const ABGR8888: u32 = make_fourcc(b'A', b'B', b'2', b'4');
    pub const XRGB2101010: u32 = make_fourcc(b'X', b'R', b'3', b'0');
    pub const ARGB2101010: u32 = make_fourcc(b'A', b'R', b'3', b'0');
    pub const XBGR2101010: u32 = make_fourcc(b'X', b'B', b'3', b'0');
    pub const ABGR2101010: u32 = make_fourcc(b'A', b'B', b'3', b'0');
    pub const XBGR16161616F: u32 = make_fourcc(b'X', b'B', b'4', b'H');
    pub const ABGR16161616F: u32 = make_fourcc(b'A', b'B', b'4', b'H');
    pub const NV12: u32 = make_fourcc(b'N', b'V', b'1', b'2');
    pub const P010: u32 = make_fourcc(b'P', b'0', b'1', b'0');
}

pub mod modifier {
    pub const LINEAR: u64 = 0;
    pub const INVALID: u64 = 0x00FF_FFFF_FFFF_FFFF;
    pub const I915_Y_TILED: u64 = (0x01u64 << 56) | 2;
    pub const AMD_GFX11_DCC: u64 = (0x02u64 << 56) | 0x0100;
    pub const NVIDIA_BLOCK_LINEAR: u64 = (0x03u64 << 56) | 0x10;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmaBufHeap {
    System,
    DeviceLocal,
    /// Protected/non-CPU-readable heap (DRM media, confidential VM display buffers).
    ProtectedSecure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaBufPlane {
    pub offset: u64,
    pub stride: u32,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaBufDesc {
    pub fourcc: u32,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    pub planes: Vec<DmaBufPlane>,
    pub heap: DmaBufHeap,
    pub provenance_identity: IdentityId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FormatModifierPair {
    pub fourcc: u32,
    pub modifier: u64,
}

#[derive(Debug, Clone)]
pub struct FormatCaps {
    pub supported: Vec<FormatModifierPair>,
    pub allow_protected_heap: bool,
    pub max_width: u32,
    pub max_height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmaBufError {
    InvalidDimensions,
    UnsupportedFormatModifier,
    InvalidModifier,
    WrongPlaneCount { expected: usize, actual: usize },
    StrideTooSmall { plane: usize, min_stride: u32, actual: u32 },
    PlaneBoundsOverflow { plane: usize },
    ProtectedHeapNotPermitted,
    UnknownFourcc(u32),
}

struct FormatGeometry {
    planes: usize,
    plane0_bpp: u32,
    plane1_bpp: u32,
    plane1_height_div: u32,
    plane1_width_div: u32,
}

fn format_geometry(code: u32) -> Option<FormatGeometry> {
    match code {
        fourcc::XRGB8888
        | fourcc::ARGB8888
        | fourcc::XBGR8888
        | fourcc::ABGR8888
        | fourcc::XRGB2101010
        | fourcc::ARGB2101010
        | fourcc::XBGR2101010
        | fourcc::ABGR2101010 => Some(FormatGeometry {
            planes: 1,
            plane0_bpp: 4,
            plane1_bpp: 0,
            plane1_height_div: 1,
            plane1_width_div: 1,
        }),
        fourcc::XBGR16161616F | fourcc::ABGR16161616F => Some(FormatGeometry {
            planes: 1,
            plane0_bpp: 8,
            plane1_bpp: 0,
            plane1_height_div: 1,
            plane1_width_div: 1,
        }),
        fourcc::NV12 => Some(FormatGeometry {
            planes: 2,
            plane0_bpp: 1,
            plane1_bpp: 2,
            plane1_height_div: 2,
            plane1_width_div: 2,
        }),
        fourcc::P010 => Some(FormatGeometry {
            planes: 2,
            plane0_bpp: 2,
            plane1_bpp: 4,
            plane1_height_div: 2,
            plane1_width_div: 2,
        }),
        _ => None,
    }
}

/// Validates DMA-BUF import metadata, plane strides/sizes, modifier legality, and heap provenance.
pub fn validate_dmabuf_import(desc: &DmaBufDesc, caps: &FormatCaps) -> Result<(), DmaBufError> {
    if desc.width == 0
        || desc.height == 0
        || desc.width > caps.max_width
        || desc.height > caps.max_height
    {
        return Err(DmaBufError::InvalidDimensions);
    }
    if desc.modifier == modifier::INVALID {
        return Err(DmaBufError::InvalidModifier);
    }
    if desc.heap == DmaBufHeap::ProtectedSecure && !caps.allow_protected_heap {
        return Err(DmaBufError::ProtectedHeapNotPermitted);
    }
    let geom = format_geometry(desc.fourcc).ok_or(DmaBufError::UnknownFourcc(desc.fourcc))?;
    if desc.planes.len() != geom.planes {
        return Err(DmaBufError::WrongPlaneCount {
            expected: geom.planes,
            actual: desc.planes.len(),
        });
    }
    let pair = FormatModifierPair {
        fourcc: desc.fourcc,
        modifier: desc.modifier,
    };
    if !caps.supported.contains(&pair) {
        return Err(DmaBufError::UnsupportedFormatModifier);
    }

    for (idx, plane) in desc.planes.iter().enumerate() {
        let (min_stride, rows) = if idx == 0 {
            (desc.width.saturating_mul(geom.plane0_bpp), desc.height)
        } else {
            let cw = desc.width.div_ceil(geom.plane1_width_div);
            let ch = desc.height.div_ceil(geom.plane1_height_div);
            (cw.saturating_mul(geom.plane1_bpp), ch)
        };
        if plane.stride < min_stride {
            return Err(DmaBufError::StrideTooSmall {
                plane: idx,
                min_stride,
                actual: plane.stride,
            });
        }
        let needed = (plane.stride as u64).checked_mul(rows as u64);
        let Some(needed_bytes) = needed else {
            return Err(DmaBufError::PlaneBoundsOverflow { plane: idx });
        };
        if plane.offset.checked_add(needed_bytes).is_none() || plane.size_bytes < needed_bytes {
            return Err(DmaBufError::PlaneBoundsOverflow { plane: idx });
        }
    }
    Ok(())
}

/// Negotiates optimal format/modifier pairs across Vulkan/render producer and KMS display consumer.
pub struct ConstraintNegotiator;

impl ConstraintNegotiator {
    /// Returns the intersected list ranked by hardware optimality (compressed/tiled over linear).
    pub fn intersect(producer: &FormatCaps, consumer: &FormatCaps) -> Vec<FormatModifierPair> {
        let mut out: Vec<FormatModifierPair> = producer
            .supported
            .iter()
            .copied()
            .filter(|p| p.modifier != modifier::INVALID && consumer.supported.contains(p))
            .collect();
        // Prefer non-linear tiled/compressed modifiers first for scanout bandwidth efficiency.
        out.sort_by_key(|p| {
            let linear_penalty = if p.modifier == modifier::LINEAR { 1u8 } else { 0u8 };
            (linear_penalty, p.fourcc, p.modifier)
        });
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_validation_and_constraint_negotiation() {
        let caps = FormatCaps {
            supported: vec![
                FormatModifierPair {
                    fourcc: fourcc::ARGB8888,
                    modifier: modifier::LINEAR,
                },
                FormatModifierPair {
                    fourcc: fourcc::NV12,
                    modifier: modifier::AMD_GFX11_DCC,
                },
            ],
            allow_protected_heap: false,
            max_width: 8192,
            max_height: 8192,
        };

        let valid_nv12 = DmaBufDesc {
            fourcc: fourcc::NV12,
            modifier: modifier::AMD_GFX11_DCC,
            width: 1920,
            height: 1080,
            planes: vec![
                DmaBufPlane {
                    offset: 0,
                    stride: 1920,
                    size_bytes: 1920 * 1080,
                },
                DmaBufPlane {
                    offset: 1920 * 1080,
                    stride: 1920,
                    size_bytes: 1920 * 540,
                },
            ],
            heap: DmaBufHeap::DeviceLocal,
            provenance_identity: IdentityId(1),
        };
        assert!(validate_dmabuf_import(&valid_nv12, &caps).is_ok());

        let mut bad_stride = valid_nv12.clone();
        bad_stride.planes[0].stride = 1000;
        assert!(matches!(
            validate_dmabuf_import(&bad_stride, &caps),
            Err(DmaBufError::StrideTooSmall { plane: 0, .. })
        ));

        let mut protected = valid_nv12.clone();
        protected.heap = DmaBufHeap::ProtectedSecure;
        assert_eq!(
            validate_dmabuf_import(&protected, &caps),
            Err(DmaBufError::ProtectedHeapNotPermitted)
        );

        let vulkan_caps = FormatCaps {
            supported: vec![
                FormatModifierPair {
                    fourcc: fourcc::ARGB8888,
                    modifier: modifier::LINEAR,
                },
                FormatModifierPair {
                    fourcc: fourcc::NV12,
                    modifier: modifier::AMD_GFX11_DCC,
                },
            ],
            allow_protected_heap: true,
            max_width: 8192,
            max_height: 8192,
        };
        let negotiated = ConstraintNegotiator::intersect(&vulkan_caps, &caps);
        assert_eq!(negotiated[0].modifier, modifier::AMD_GFX11_DCC);
        assert_eq!(negotiated[1].modifier, modifier::LINEAR);
    }
}
