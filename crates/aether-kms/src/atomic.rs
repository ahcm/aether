//! Atomic DRM/KMS state machine, `DRM_MODE_ATOMIC_TEST_ONLY` direct-scanout plane promotion,
//! and `drm-lease` exclusive display delegation.

use std::collections::HashSet;
use std::io;
use std::os::fd::OwnedFd;

use aether_wire::{Rect, Stratum};

use crate::dmabuf::{DmaBufDesc, DmaBufHeap, FormatModifierPair};
use crate::drm_sys::{
    DRM_MODE_ATOMIC_ALLOW_MODESET, DRM_MODE_ATOMIC_NONBLOCK, DRM_MODE_ATOMIC_TEST_ONLY, DrmNode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneType {
    Primary,
    Overlay,
    Cursor,
}

#[derive(Debug, Clone)]
pub struct KmsPlane {
    pub plane_id: u32,
    pub kind: PlaneType,
    pub supported_formats: Vec<FormatModifierPair>,
    pub supports_protected: bool,
    pub supports_scaling: bool,
}

#[derive(Debug, Clone)]
pub struct KmsOutput {
    pub crtc_id: u32,
    pub connector_id: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub vrr_capable: bool,
    pub planes: Vec<KmsPlane>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicProp {
    pub object_id: u32,
    pub prop_id: u32,
    pub value: u64,
}

#[derive(Debug, Clone)]
pub struct AtomicCommitRequest {
    pub flags: u32,
    pub props: Vec<AtomicProp>,
}

impl AtomicCommitRequest {
    pub fn test_only(props: Vec<AtomicProp>) -> Self {
        Self {
            flags: DRM_MODE_ATOMIC_TEST_ONLY,
            props,
        }
    }

    pub fn nonblock(props: Vec<AtomicProp>) -> Self {
        Self {
            flags: DRM_MODE_ATOMIC_NONBLOCK,
            props,
        }
    }

    pub fn modeset(props: Vec<AtomicProp>) -> Self {
        Self {
            flags: DRM_MODE_ATOMIC_ALLOW_MODESET,
            props,
        }
    }
}

pub struct DrmLease {
    pub lessee_id: u32,
    pub leased_objects: Vec<u32>,
    pub fd: Option<OwnedFd>,
}

pub trait KmsBackend {
    fn atomic_commit(&mut self, req: &AtomicCommitRequest) -> io::Result<()>;
    fn create_lease(&mut self, object_ids: &[u32]) -> io::Result<DrmLease>;
    fn revoke_lease(&mut self, lessee_id: u32) -> io::Result<()>;
}

/// Real Linux DRM/KMS backend executing `DRM_IOCTL_MODE_ATOMIC` and `DRM_IOCTL_MODE_*_LEASE`.
pub struct LinuxKmsBackend {
    node: DrmNode,
}

impl LinuxKmsBackend {
    pub fn new(node: DrmNode) -> Self {
        Self { node }
    }
}

impl KmsBackend for LinuxKmsBackend {
    fn atomic_commit(&mut self, req: &AtomicCommitRequest) -> io::Result<()> {
        let mut sorted = req.props.clone();
        sorted.sort_by_key(|p| (p.object_id, p.prop_id));

        let mut objs = Vec::new();
        let mut count_props = Vec::new();
        let mut props = Vec::new();
        let mut values = Vec::new();

        for p in sorted {
            if objs.last() != Some(&p.object_id) {
                objs.push(p.object_id);
                count_props.push(0u32);
            }
            *count_props.last_mut().unwrap() += 1;
            props.push(p.prop_id);
            values.push(p.value);
        }
        self.node
            .mode_atomic(req.flags, &objs, &count_props, &props, &values)
    }

    fn create_lease(&mut self, object_ids: &[u32]) -> io::Result<DrmLease> {
        let (lessee_id, fd) = self.node.mode_create_lease(object_ids)?;
        Ok(DrmLease {
            lessee_id,
            leased_objects: object_ids.to_vec(),
            fd: Some(fd),
        })
    }

    fn revoke_lease(&mut self, lessee_id: u32) -> io::Result<()> {
        self.node.mode_revoke_lease(lessee_id)
    }
}

/// Deterministic KMS backend for testing atomic test-only validation, plane limits, and leases.
pub struct MockKmsBackend {
    pub max_active_planes: usize,
    pub test_only_calls: usize,
    pub committed_calls: usize,
    next_lessee_id: u32,
    leased_objects: HashSet<u32>,
    leases: Vec<(u32, Vec<u32>)>,
}

impl MockKmsBackend {
    pub fn new(max_active_planes: usize) -> Self {
        Self {
            max_active_planes,
            test_only_calls: 0,
            committed_calls: 0,
            next_lessee_id: 1,
            leased_objects: HashSet::new(),
            leases: Vec::new(),
        }
    }

    pub fn is_object_leased(&self, obj_id: u32) -> bool {
        self.leased_objects.contains(&obj_id)
    }
}

impl KmsBackend for MockKmsBackend {
    fn atomic_commit(&mut self, req: &AtomicCommitRequest) -> io::Result<()> {
        let unique_objs: HashSet<u32> = req.props.iter().map(|p| p.object_id).collect();
        for obj in &unique_objs {
            if self.leased_objects.contains(obj) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot commit to leased KMS object",
                ));
            }
        }
        if (req.flags & DRM_MODE_ATOMIC_TEST_ONLY) != 0 {
            self.test_only_calls += 1;
        } else {
            self.committed_calls += 1;
        }
        if unique_objs.len() > self.max_active_planes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "exceeds hardware plane bandwidth/count",
            ));
        }
        Ok(())
    }

    fn create_lease(&mut self, object_ids: &[u32]) -> io::Result<DrmLease> {
        if object_ids.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty lease object list",
            ));
        }
        for &id in object_ids {
            if self.leased_objects.contains(&id) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "KMS object already leased",
                ));
            }
        }
        let lessee_id = self.next_lessee_id;
        self.next_lessee_id += 1;
        for &id in object_ids {
            self.leased_objects.insert(id);
        }
        self.leases.push((lessee_id, object_ids.to_vec()));
        Ok(DrmLease {
            lessee_id,
            leased_objects: object_ids.to_vec(),
            fd: None,
        })
    }

    fn revoke_lease(&mut self, lessee_id: u32) -> io::Result<()> {
        let Some(pos) = self.leases.iter().position(|(id, _)| *id == lessee_id) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "unknown lessee_id"));
        };
        let (_, objs) = self.leases.swap_remove(pos);
        for id in objs {
            self.leased_objects.remove(&id);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ScanoutCandidate {
    pub surface_id: u64,
    pub stratum: Stratum,
    pub dst_rect: Rect,
    pub buffer: DmaBufDesc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaneAssignment {
    pub plane_id: u32,
    pub surface_id: u64,
    pub fb_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanePlan {
    pub direct_scanout: Vec<PlaneAssignment>,
    pub gpu_composited: Vec<u64>,
    /// Protected surfaces that could not be promoted to a protected plane (must be blacked out, never CPU-read).
    pub protected_blackout: Vec<u64>,
}

/// Validates and plans hardware direct-scanout plane promotion using `DRM_MODE_ATOMIC_TEST_ONLY`.
pub struct PlanePromoter;

impl PlanePromoter {
    pub fn plan_frame<B: KmsBackend>(
        output: &KmsOutput,
        candidates: &[ScanoutCandidate],
        backend: &mut B,
    ) -> PlanePlan {
        let mut used_planes = HashSet::new();
        let mut accepted_props: Vec<AtomicProp> = Vec::new();
        let mut direct_scanout = Vec::new();
        let mut gpu_composited = Vec::new();
        let mut protected_blackout = Vec::new();

        // Prioritize protected surfaces first (security invariant), then highest stratum/topmost.
        let mut ordered: Vec<&ScanoutCandidate> = candidates.iter().collect();
        ordered.sort_by(|a, b| {
            let pa = a.buffer.heap == DmaBufHeap::ProtectedSecure;
            let pb = b.buffer.heap == DmaBufHeap::ProtectedSecure;
            pb.cmp(&pa)
                .then_with(|| b.stratum.cmp(&a.stratum))
                .then_with(|| b.surface_id.cmp(&a.surface_id))
        });

        for cand in ordered {
            let needs_scaling =
                cand.dst_rect.width != cand.buffer.width || cand.dst_rect.height != cand.buffer.height;
            let is_protected = cand.buffer.heap == DmaBufHeap::ProtectedSecure;
            let pair = FormatModifierPair {
                fourcc: cand.buffer.fourcc,
                modifier: cand.buffer.modifier,
            };

            let mut promoted = false;
            for plane in &output.planes {
                if used_planes.contains(&plane.plane_id) {
                    continue;
                }
                if !plane.supported_formats.contains(&pair) {
                    continue;
                }
                if is_protected && !plane.supports_protected {
                    continue;
                }
                if needs_scaling && !plane.supports_scaling {
                    continue;
                }

                // Synthesize atomic properties for TEST_ONLY validation (FB_ID=1, CRTC_ID=2, CRTC_W=3, CRTC_H=4).
                let fb_id = (cand.surface_id as u32).saturating_add(100);
                let mut trial_props = accepted_props.clone();
                trial_props.push(AtomicProp {
                    object_id: plane.plane_id,
                    prop_id: 1,
                    value: u64::from(fb_id),
                });
                trial_props.push(AtomicProp {
                    object_id: plane.plane_id,
                    prop_id: 2,
                    value: u64::from(output.crtc_id),
                });
                let test_req = AtomicCommitRequest::test_only(trial_props.clone());
                if backend.atomic_commit(&test_req).is_ok() {
                    accepted_props = trial_props;
                    used_planes.insert(plane.plane_id);
                    direct_scanout.push(PlaneAssignment {
                        plane_id: plane.plane_id,
                        surface_id: cand.surface_id,
                        fb_id,
                    });
                    promoted = true;
                    break;
                }
            }

            if !promoted {
                if is_protected {
                    protected_blackout.push(cand.surface_id);
                } else {
                    gpu_composited.push(cand.surface_id);
                }
            }
        }

        PlanePlan {
            direct_scanout,
            gpu_composited,
            protected_blackout,
        }
    }
}

#[cfg(test)]
mod tests {
    use aether_wire::IdentityId;

    use super::*;
    use crate::dmabuf::{DmaBufPlane, fourcc, modifier};

    fn make_candidate(sid: u64, heap: DmaBufHeap, fourcc_code: u32) -> ScanoutCandidate {
        ScanoutCandidate {
            surface_id: sid,
            stratum: Stratum::Normal,
            dst_rect: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            buffer: DmaBufDesc {
                fourcc: fourcc_code,
                modifier: modifier::LINEAR,
                width: 1920,
                height: 1080,
                planes: vec![DmaBufPlane {
                    offset: 0,
                    stride: 1920 * 4,
                    size_bytes: 1920 * 1080 * 4,
                }],
                heap,
                provenance_identity: IdentityId(1),
            },
        }
    }

    #[test]
    fn atomic_test_only_promotion_protected_priority_and_lease() {
        let fmt = FormatModifierPair {
            fourcc: fourcc::XRGB8888,
            modifier: modifier::LINEAR,
        };
        let output = KmsOutput {
            crtc_id: 30,
            connector_id: 40,
            width: 1920,
            height: 1080,
            refresh_mhz: 120_000,
            vrr_capable: true,
            planes: vec![
                KmsPlane {
                    plane_id: 10,
                    kind: PlaneType::Primary,
                    supported_formats: vec![fmt],
                    supports_protected: false,
                    supports_scaling: false,
                },
                KmsPlane {
                    plane_id: 11,
                    kind: PlaneType::Overlay,
                    supported_formats: vec![fmt],
                    supports_protected: true,
                    supports_scaling: true,
                },
                KmsPlane {
                    plane_id: 12,
                    kind: PlaneType::Overlay,
                    supported_formats: vec![fmt],
                    supports_protected: false,
                    supports_scaling: true,
                },
            ],
        };

        // Hardware allows at most 2 active planes in atomic TEST_ONLY.
        let mut backend = MockKmsBackend::new(2);
        let cands = vec![
            make_candidate(1, DmaBufHeap::DeviceLocal, fourcc::XRGB8888),
            make_candidate(2, DmaBufHeap::ProtectedSecure, fourcc::XRGB8888),
            make_candidate(3, DmaBufHeap::DeviceLocal, fourcc::XRGB8888),
        ];

        let plan = PlanePromoter::plan_frame(&output, &cands, &mut backend);
        assert!(backend.test_only_calls >= 3);
        // Protected surface 2 MUST win protected overlay plane 11; surface 3 gets primary plane 10; surface 1 falls back to GPU.
        assert_eq!(plan.direct_scanout.len(), 2);
        assert!(
            plan.direct_scanout
                .iter()
                .any(|a| a.surface_id == 2 && a.plane_id == 11)
        );
        assert_eq!(plan.gpu_composited, vec![1]);
        assert!(plan.protected_blackout.is_empty());

        // Test drm-lease exclusivity and revocation.
        let lease = backend.create_lease(&[30, 40, 10]).unwrap();
        assert!(backend.is_object_leased(10));
        assert!(backend.create_lease(&[10]).is_err());
        assert!(
            backend
                .atomic_commit(&AtomicCommitRequest::test_only(vec![AtomicProp {
                    object_id: 10,
                    prop_id: 1,
                    value: 99,
                }]))
                .is_err()
        );
        backend.revoke_lease(lease.lessee_id).unwrap();
        assert!(!backend.is_object_leased(10));
    }
}
