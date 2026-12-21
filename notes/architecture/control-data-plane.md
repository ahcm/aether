# Control Plane, Data Plane, and Commit Lifecycle

## Control/Data Plane Split
- **Policy Broker (`crates/aether-broker`)** owns authentication, sub-identity attenuation, policy evaluation, audit logging, and monotonic epoch numbering.
- **Compositor (`crates/aether-compositor`)** caches active identities and capability grants locally and evaluates them in-process on every client request and frame step.
- **Causality invariant:** Broker writes `ControlMsg` (`RegisterIdentity`, `EpochGrant`, `EpochRevoke`) to the non-blocking `SOCK_SEQPACKET` control link before replying to clients. Compositor drains `poll_control()` before reading client sockets in `poll_once()`.
- **Disconnect resilience:** If the Broker control link closes, Compositor preserves its last committed epoch and continues presenting frames and expiring TTL leases deterministically. Broker fails closed on new grants while disconnected and reconciles state via `EpochSync` on reconnect.

## Explicit-Sync Commit and Hang Recovery
- Client commits carry optional `ShmMemfd`, `acquire_fence`, and `release_fence` fds.
- `step_frame()` latches a pending commit only when its `acquire_fence` is signaled, copies pixels into compositor storage, and signals `release_fence` immediately so buffer reuse is race-free.
- Unsignaled commits do not block sibling surfaces.
- Commits remaining unsignaled for `>= max_fence_wait_frames` are dropped (`PresentationFeedback::dropped = true`), their `release_fence` is signaled to prevent client deadlock, and the prior valid frame remains displayed.

## Strata and Redressing Invariants
- Strict z-order: `Background < Normal < Floating < Overlay < SecurePrompt < Indicator < SessionLock`.
- Ordinary identities cannot obtain `CreateSurface` grants above `PolicyConfig::default_max_stratum` (`Floating`); only Broker-elevated `TrustedShell` identities may allocate `SecurePrompt`..`SessionLock`.
- `LayoutControl` rejects repositioning surfaces at `Stratum >= SecurePrompt`.
- Any active `CaptureSurface` or `CaptureOutput` grant forces a compositor-drawn badge onto `Stratum::Indicator` above `SecurePrompt` and below `SessionLock`.
- Surfaces marked `capture_excluded` or `secure_heap` render normally to the display framebuffer and black out (`0xFF000000`, `redacted = true`) in capture exports.
