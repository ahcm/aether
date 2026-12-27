# Architecture Notes Index

- [wire-and-ocap.md](architecture/wire-and-ocap.md): Binary framing, SOCK_SEQPACKET/SCM_RIGHTS transport, HandleTable invariants, and capability revocation semantics.
- [control-data-plane.md](architecture/control-data-plane.md): Broker-Compositor epoch push causality, disconnect resilience, explicit-sync commit lifecycle, and headless strata enforcement.
- [kms-and-color.md](architecture/kms-and-color.md): GBM-free DRM/KMS atomic test-only plane promotion, drm-syncobj timeline ioctls, DMA-BUF validation, and color pipeline fallback.
- [profiles.md](architecture/profiles.md): Standardized Profiles A (delta capture), B (virtio BoundaryBroker), C (confidential SEV/TDX bounce), and D (XR leases & pose prediction).
- [desktop-stack.md](architecture/desktop-stack.md): Live KMS scanout, evdev input, Trusted Shell & master-stack tiling WM, isolated Wayland bridge, and aether-session launcher.
- [gpu-and-wayland.md](architecture/gpu-and-wayland.md): Dynamic Vulkan 1.2+ DMA-BUF compositor, damage-clipped fallback, and extended Wayland protocols (dmabuf, XKB keymap, output, decorations, clipboard).
