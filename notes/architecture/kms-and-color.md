# GBM-Free Kernel Interface, Explicit Timeline Sync, and Color Pipeline

## DRM/KMS Ioctl ABI (`crates/aether-kms/src/drm_sys.rs`)
- Direct ioctl bindings verified against Linux `<drm/drm.h>` and `<drm/drm_mode.h>`: `DRM_IOCTL_MODE_ATOMIC`, `DRM_IOCTL_MODE_CREATE_LEASE`, `DRM_IOCTL_MODE_REVOKE_LEASE`, `DRM_IOCTL_SYNCOBJ_{CREATE,DESTROY,HANDLE_TO_FD,FD_TO_HANDLE,TIMELINE_WAIT,QUERY,TIMELINE_SIGNAL}`.
- `DrmSyncobjTimeline::is_signaled()` sets `DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT` with `timeout_nsec = 0`; kernel returns `-ETIME` (62) instead of `-EINVAL` when a timeline point has no submitted fence yet. Verified live against `/dev/dri/renderD128`.

## Atomic Plane Promotion & Leases (`crates/aether-kms/src/atomic.rs`)
- `PlanePromoter::plan_frame()` prioritizes `DmaBufHeap::ProtectedSecure` candidates first, validates every assignment via `DRM_MODE_ATOMIC_TEST_ONLY`, and falls back to GPU composition on rejection.
- Unpromotable `ProtectedSecure` surfaces enter `protected_blackout` instead of CPU-readable software composition.
- `drm-lease` enforces object exclusivity against subsequent atomic commits and duplicate leases until `revoke_lease`.

## DMA-BUF Validation & Negotiation (`crates/aether-kms/src/dmabuf.rs`)
- Validates fourcc geometry (`XRGB8888`, `ARGB8888`, `ABGR2101010`, `ABGR16161616F`, `NV12`, `P010`), plane count, minimum row stride, offset/size overflow, illegal `DRM_FORMAT_MOD_INVALID`, and protected-heap policy.
- `ConstraintNegotiator::intersect()` ranks tiled/compressed modifiers ahead of `DRM_FORMAT_MOD_LINEAR`.

## Declarative Color Pipeline (`crates/aether-kms/src/color.rs`)
- Generates hardware-offloadable `ColorPipelineOp` chains (`Eotf`, `Matrix3x3`, `LuminanceScale`, `ToneMap`, `Oetf`) covering sRGB, ST.2084 PQ, and BT.2100 HLG with exact D65 BT.2020 <-> BT.709 matrices and luminance-preserving extended Reinhard highlight roll-off.
- Benchmark (release): `plane_promote = 439.0 ns/frame`, software `kms_color_pq_to_sdr (640x480) = 22.47 ms/frame` (13.7 Mpix/s).
