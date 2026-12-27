# Aether TODO

## Core Protocol & Runtime
- [x] Add bounded shared-memory ring buffer transport alongside `SOCK_SEQPACKET` control channel.
- [x] Add subsurface hierarchy (`parent_surface`, relative z-order, synchronized child commits) and clip/transform composition.
- [x] Add dedicated input routing, focus transitions, scoped hotkey leases, and `SecurePrompt` exclusive input grab invariants.
- [x] Add `epoll`-driven daemon binaries (`aether-brokerd`, `aether-compositord`) with Unix socket path configuration and graceful shutdown.
- [x] Enforce per-client broker request rate limiting and semantic-node quotas.

## Kernel & Graphics Backend (GBM-Free Core)
- [x] Add `aether-kms` crate: `DRM_MODE_ATOMIC_TEST_ONLY` validation, direct-scanout plane promotion, and `drm-lease`.
- [x] Replace `eventfd` fence abstraction with trait-backed `drm-syncobj` timeline semaphores for KMS/DMA-BUF paths.
- [x] Add DMA-BUF import validation (format, DRM modifier, stride/plane bounds, heap provenance) and Vulkan/device constraint negotiation.
- [x] Implement declarative hardware color pipeline / tone-mapping fallback for sRGB, BT.2020 PQ, and HLG.

## Profiles
- [ ] Profile A: Hardware-encoded low-latency capture stream and damage-rect delta encoding.
- [ ] Profile B: Boundary Broker prototype for `virtio-gpu` / `vhost-user` non-transitive capability translation and hop metadata.
- [ ] Profile C: Protected DMA-BUF heap routing and SEV/TDX attested bounce-buffer interface.
- [ ] Profile D: Spatial/XR `drm-lease` and reprojection timing hooks.
