# Wire Framing and Object-Capability Model

## Transport (`crates/aether-wire/src/sys.rs`)
- Transport: `AF_UNIX` `SOCK_SEQPACKET | SOCK_CLOEXEC`.
- File descriptors travel via `SCM_RIGHTS` with `MSG_CMSG_CLOEXEC`.
- Truncated payloads or control messages (`MSG_TRUNC | MSG_CTRUNC`) are rejected after closing any partially received fds.
- Peer authentication uses `getsockopt(SOL_SOCKET, SO_PEERCRED)` (`pid`, `uid`, `gid`).
- Shared pixel buffers use `memfd_create("aether-shm", MFD_CLOEXEC | MFD_ALLOW_SEALING)`; receiver validates size via `lseek(SEEK_END)`.
- Headless explicit sync fences use `eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK)`. Counter `> 0` denotes signaled; readiness uses non-draining `poll(POLLIN)` so repeated observations are idempotent.

## Binary Frame Header (`crates/aether-wire/src/codec.rs`)
- Fixed 16-byte little-endian header:
  - `[0..4]` `magic = b"AETH"`
  - `[4..6]` `version = 1` (`u16`)
  - `[6..8]` `msg_type` (`u16`)
  - `[8..12]` `payload_len` (`u32`, `<= 65536`)
  - `[12..14]` `fd_count` (`u16`, `<= 8`)
  - `[14..16]` `reserved = 0` (`u16`)
- Exact payload length, fd count, and zero trailing bytes are enforced on decode.

## Object Capabilities (`crates/aether-wire/src/ocap.rs`)
- No ambient global object namespace is exposed to clients.
- Each Compositor connection owns a private `HandleTable<T>` bounded by `ClientQuotas::max_handles`.
- Handle IDs are strictly monotonic non-zero `u32` values and are never reused within a connection, preventing stale-handle aliasing after revocation.
- Broker mints single-use 128-bit `getrandom` activation tokens; `ActivateCapability` consumes the token once and binds the grant to the verified caller `IdentityId`.
- Revocation invalidates the grant in the Compositor table immediately; capture consumers stop receiving newly exported `memfd` buffers without relying on kernel `dma_buf` fd revocation.

## Shared-Memory SPSC Ring (`crates/aether-wire/src/ring.rs`)
- Layout: 64-byte header (`magic="RING"`, power-of-two `capacity`, `AtomicU32` `write_pos`/`read_pos`) + data ring of 4-byte-aligned `[len: u32 LE][payload]` records.
- Single-fetch TOCTOU defense: consumer snapshots `write_pos` (Acquire), reads `len` once into a local register, validates `4 + align4(len) <= avail`, copies into private buffer, then updates `read_pos` (Release).
- Benchmark (50k iters, release): `shm_ring = 31.4 ns/op` (31.85 Mops/s) vs `SOCK_SEQPACKET = 1510.8 ns/op` (0.66 Mops/s), 48.1x speedup.

## Rate Limiting & Semantic Quotas
- `PolicyBroker` enforces per-identity (and per-unauthenticated-connection) sliding-window request limits returning `ErrorCode::RateLimited` and appending `AuditEvent::RateLimitExceeded`.
- `HeadlessCompositor` enforces `ClientQuotas::max_semantic_nodes` across all surfaces owned by an identity.
