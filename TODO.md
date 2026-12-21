# Aether TODO

## Core Protocol & Runtime
- [ ] Add bounded shared-memory ring buffer transport alongside `SOCK_SEQPACKET` control channel.
- [ ] Add subsurface hierarchy (`parent_surface`, relative z-order, synchronized child commits) and clip/transform composition.
- [ ] Add dedicated input routing, focus transitions, scoped hotkey leases, and `SecurePrompt` exclusive input grab invariants.
- [ ] Add `epoll`-driven daemon binaries (`aether-brokerd`, `aether-compositord`) with Unix socket path configuration and graceful shutdown.
- [ ] Enforce per-client broker request rate limiting and semantic-node quotas.

## Kernel & Graphics Backend (GBM-Free Core)
- [ ] Add `aether-kms` crate: `DRM_MODE_ATOMIC_TEST_ONLY` validation, direct-scanout plane promotion, and `drm-lease`.
- [ ] Replace `eventfd` fence abstraction with trait-backed `drm-syncobj` timeline semaphores for KMS/DMA-BUF paths.
- [ ] Add DMA-BUF import validation (format, DRM modifier, stride/plane bounds, heap provenance) and Vulkan/device constraint negotiation.
- [ ] Implement declarative hardware color pipeline / tone-mapping fallback for sRGB, BT.2020 PQ, and HLG.

## Profiles
- [ ] Profile A: Hardware-encoded low-latency capture stream and damage-rect delta encoding.
- [ ] Profile B: Boundary Broker prototype for `virtio-gpu` / `vhost-user` non-transitive capability translation and hop metadata.
- [ ] Profile C: Protected DMA-BUF heap routing and SEV/TDX attested bounce-buffer interface.
- [ ] Profile D: Spatial/XR `drm-lease` and reprojection timing hooks.
