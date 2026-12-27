# Aether Standardized Profiles (`crates/aether-profiles`)

All four optional profiles compile with `#![forbid(unsafe_code)]` on top of Aether Core and `aether-kms`.

## Profile A: Capture & Delta Transport (`profile_a.rs`)
- `coalesce_damage_rects()` clamps to display bounds, merges touching/overlapping regions, and caps rect fragmentation.
- `DeltaStreamEncoder` / `DeltaStreamDecoder` compute lossless XOR+RLE deltas inside QUIC/WebRTC-compatible 32-byte framed packets (`magic="AECA"`).
- `VideoEncoder` trait supports hardware encoder offload (`HwEncoderStub`).
- Benchmark (release, 640x480 128x64 UI damage): `15.7 us/frame` encode+decode.

## Profile B: Virtualization & Multi-Hop (`profile_b.rs`)
- `VirtioSceneFragment` (`magic="AEVG"`, 74 bytes) carries bounded surface metadata, timeline points, color/protection flags, and `HopMetadata` (depth limit + latency budget).
- `BoundaryBroker` enforces non-transitive guest-to-host capability translation: blocks host output capture, clamps guest strata below `SecurePrompt`, restricts surface capture to VM-owned surfaces, separates host/guest capture indicators, and isolates per-channel (`Audio`, `Clipboard`, `Input`) rate budgets.
- `snapshot_vm()` / `resume_and_renegotiate()` rebind guest handles after live migration and emit explicit `DriftEvent`s (`HdrToSdrFallback`, `DpiScaleChanged`, `VrrUnavailable`, `RefreshChanged`).
- Benchmark (release): `73.9 ns/op` for fragment codec + hop advance + capability translate/revoke.

## Profile C: Confidential Compute & Hardware DRM (`profile_c.rs`)
- `ProtectedPlaneRouter` routes `DmaBufHeap::ProtectedSecure` strictly to `supports_protected` KMS planes or `BlackoutRequired` (zero CPU readback).
- `ConfidentialBounceChannel` requires quote verification (`AttestationVerifier` with fresh nonce) before `seal()`/`open()`, enforcing monotonic replay protection and constant-time MAC verification.
- Benchmark (release, 64 KiB bounce frame seal+open): `162.2 us/op` (`385.4 MiB/s`).

## Profile D: Spatial / XR (`profile_d.rs`)
- `XrLeaseManager` delegates exclusive HMD `(crtc, connector, plane)` sets via `KmsBackend::create_lease` / `revoke_lease`.
- `PosePredictor` extrapolates 6DoF pose via linear velocity and quaternion exponential integration clamped to `max_extrapolation_ns`.
- `ReprojectionScheduler` computes VSYNC, app submit deadline, late-latch reprojection time, and `DirectPresent` vs `AsyncTimewarp` decisions.
- Benchmark (release): `20.2 ns/op` per frame schedule + 6DoF pose prediction.
