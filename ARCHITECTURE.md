# Aether Display Architecture

Aether is a capability-based display system separating policy control, scene composition, and kernel presentation.

## 1. Design Invariants

1. **No ambient authority:** Every privileged operation requires an explicit, scoped, revocable object capability.
2. **Control-plane / data-plane split:** Policy evaluation and consent occur out-of-band in the Policy Broker; the Compositor enforces pushed capability state in-process with zero synchronous broker IPC on frame or input paths.
3. **Thin retained scene graph:** The Compositor composes buffers, transforms, color metadata, and semantic trees. Clients own rasterization, font shaping, and layout.
4. **Explicit synchronization end-to-end:** All buffer handoffs use explicit `drm-syncobj` timeline fences. Implicit kernel fencing is disallowed in core paths.
5. **Non-transitive trust boundaries:** Capabilities never propagate across sandbox, container, or VM boundaries without explicit boundary translation.
6. **Allocator-agnostic kernel contract:** DMA-BUF with explicit format/modifier negotiation and atomic KMS form the substrate; GBM is an optional legacy shim.

---

## 2. System Planes and Trust Boundaries

```text
+-------------------------------------------------------------------+
| Clients & Sandboxes     | Multi-Tenant Clients | Legacy Bridges   |
| (App, Toolkit, Agent)   | (Browser: Chrome/Tab)| (X11 / Wayland)  |
+------------+------------+----------+-----------+--------+---------+
             | ocap IPC + shm rings  |                    |
             v                       v                    v
+-------------------------------------------------------------------+
| Control Plane: Policy Broker     | Trusted Shell (System UI)      |
| - Identity & sub-identity auth   | - Consent & credential prompts |
| - Consent & policy mediation     | - Tamper-evident indicators    |
| - Capability mint/revoke/audit   | - Session lock (exclusive z)   |
+----------------+-----------------+----------------+---------------+
                 | async capability epoch updates   | exclusive layer
                 v                                  v
+-------------------------------------------------------------------+
| Data Plane: Compositor (Scene & Presentation Engine)              |
| - Local capability enforcement   - Atomic scene commit & latch    |
| - Input routing & focus          - Color/HDR pipeline & scanout   |
| - Occlusion & layer invariants   - Resource quotas & hang recovery|
+----------------------------------+--------------------------------+
                                   | Atomic KMS, DMA-BUF, syncobj,
                                   | evdev/HID, drm-lease, virtio
                                   v
+-------------------------------------------------------------------+
| Kernel / Hardware / Hypervisor Plane                              |
+-------------------------------------------------------------------+
```

### Plane Responsibilities
- **Policy Broker (Control Plane):** Authenticates peers (`pidfd`/LSM/cgroup/VM attestation), delegates attenuated sub-identities, triggers Trusted Shell consent, logs audit records, and publishes versioned capability table deltas to the Compositor.
- **Compositor (Data Plane):** Owns outputs, input devices, and the scene graph. Enforces active capability epochs locally during input dispatch, focus transitions, capture export, and layout mutations.
- **Trusted Shell:** Privileged UI process rendering security-critical chrome on compositor-enforced exclusive layers.

### Broker–Compositor Consistency Contract
- The Compositor caches the latest committed capability epoch; broker restarts or crashes never stall frame scanout or active sessions.
- Requests requiring fresh consent or new grants fail closed while the Broker is unreachable.
- Upon reconnect, the Broker reconciles epoch state and revokes expired leases deterministically.

---

## 3. Object-Capability IPC and Identity Model

- **Transport:** Framed `AF_UNIX` (`SOCK_SEQPACKET`) with `SCM_RIGHTS` fd passing for control and handles, paired with bounded shared-memory ring buffers for high-frequency commits and input events.
- **Handle Model:** Per-connection unforgeable capability tables. No global object namespace or guessable numeric IDs.
- **Sub-Identity Delegation:** Multi-tenant clients request attenuated child connections from the Broker (e.g., distinct identities for browser chrome, GPU process, and individual tab sandboxes). Compromise of a child context yields no authority over parent or sibling handles.
- **Revocation Semantics:**
  - Revoking a capability immediately invalidates the Compositor handle-table entry and halts further frame forwarding, input delivery, or mutation acceptance.
  - Revocation does not depend on kernel `dma_buf` fd revocation; capture consumers receive compositor-exported buffers only while the lease is active and stop receiving subsequent frames upon revocation.
- **Resource & DoS Bounds:** Per-identity hard quotas on live handles, scene-node count, pending commits, ring occupancy, and broker request rate. Exceeding limits terminates the offending connection without affecting sibling sessions.

---

## 4. Thin Retained Scene Graph and Commit Lifecycle

### Permitted Scene Primitives
- **Surface node:** DMA-BUF handle, format/modifier descriptor, acquire/release timeline sync points, damage rectangles, affine/projective transform, clip region, and opacity.
- **Subsurface hierarchy:** Explicit parent-relative z-order and synchronized commit coupling.
- **Color & HDR node:** Color primaries, transfer function (sRGB, PQ, HLG), mastering luminance, content light levels, SDR-in-HDR reference white, and rendering intent.
- **Semantic / Accessibility node:** Role, bounding box, focusability, state flags, and text/action interface handle, decoupled from pixel buffers.
- **Privacy / Protection flags:** Capture-excluded flag and secure-heap provenance marker.

### Explicitly Excluded from Compositor
Font rasterization, vector path rendering, widget/CSS layout engines, and arbitrary client-supplied shaders are forbidden inside the Compositor to bound TCB complexity and parser attack surface.

### Atomic Commit and Presentation Contract
1. Clients stage mutations into pending surface state and submit an atomic commit carrying an explicit acquire `drm-syncobj` timeline point.
2. The Compositor latches a commit only when its acquire fence is signaled (or schedules a non-blocking GPU wait); stalled clients never block unrelated surfaces or scanout.
3. The Compositor signals each buffer's release `drm-syncobj` timeline point once scanout and GPU reads complete.
4. Presentation feedback reports actual flip timestamp, refresh interval, VRR/tearing mode, and dropped-frame counters.
5. **Hang & GPU Reset Recovery:** Unsignaled acquire fences past a bounded deadline are skipped; GPU context loss triggers deterministic per-client reset events while preserving compositor and session liveness.

---

## 5. Security, Capabilities, and Redressing Protection

- **Scoped Ephemeral Leases:** Capture, synthetic input, global hotkeys, and layout control bind to explicit targets (surface, subtree, output, or session), expiration TTLs, and optional one-shot semantics.
- **Layer-Enforced Redressing Protection:**
  - The Compositor maintains strict z-order strata: `Background < Normal < Floating < Overlay < SecurePrompt < Indicator < SessionLock`.
  - Higher strata cannot be occluded, tinted, clipped, or input-intercepted by lower strata.
  - Security-critical prompts (permissions, credentials, payments) render via the Trusted Shell on `SecurePrompt` with compositor-enforced unobstructed visibility and exclusive input routing.
  - Active capture, remote control, or synthetic-input leases force tamper-evident visual badges directly onto the `Indicator` stratum.
- **Brokered Input & Hotkeys:** Global shortcuts, push-to-talk, and accessibility actions are registered via scoped capabilities; raw session-wide key sniffing is unrepresentable in the protocol.
- **Legacy Compatibility Isolation:** X11 and Wayland rootless bridges run as sandboxed, low-privilege clients under a dedicated policy identity, visually badged by policy, with zero cross-client inspection or injection rights.

---

## 6. Kernel and Buffer Contract

**GBM is relegated to an optional compatibility shim for legacy EGL clients, not a core dependency.**

- **Atomic DRM/KMS:** Mandatory `DRM_MODE_ATOMIC_TEST_ONLY` validation, direct-scanout hardware plane promotion, declarative hardware color pipelines, VRR/tearing negotiation, and `drm-lease` for exclusive display handoff (XR HMDs, kiosks, VFIO displays).
- **Allocator-Agnostic DMA-BUF:** Buffers cross boundaries as DMA-BUF fds paired with explicit format, DRM modifier, and plane layout descriptors derived from Vulkan/device allocation constraints. The Broker and Compositor validate metadata, bounds, and heap provenance before import.
- **Explicit Synchronization:** Mandatory `drm-syncobj` timeline semaphores across producer → compositor → KMS scanout.
- **Isolated Input & Telemetry:** `evdev`/HID ingestion runs decoupled from GPU submission; monotonic vblank/flip timestamps drive pacing.
- **Protected Memory Heaps:** DRM media and confidential VM surfaces backed by protected/non-CPU-readable heaps route directly to hardware scanout planes or protected GPU contexts; unauthorized capture paths enforce blackout without CPU readback.

---

## 7. Core Specification vs. Versioned Profiles

To avoid both Wayland's privileged-protocol fragmentation and monolithic specification bloat, Aether separates a mandatory **Core** from optional, standardized **Profiles**.

### Aether Core (Mandatory)
- Object-capability IPC, handle lifecycle, and resource quotas.
- Broker control-plane sync protocol and capability epoch model.
- Thin retained scene graph, explicit-sync commit/present contract, and color/HDR metadata.
- Exclusive layer invariants and Trusted Shell interface.
- Native accessibility tree and versioned declarative window/layout API (with dry-run validation).
- Scoped hotkey and input-routing primitives.
- Two reference backends: **Atomic KMS** (hardware) and **Deterministic Headless** (virtual clock, explicit frame stepping for CI, UI tests, and agents).

### Profile A: Capture and Remote Transport
- Scoped surface/output capture leases yielding DMA-BUF frames or hardware-encoded streams.
- Low-latency frame/input/audio/clipboard/pen transport (QUIC/WebRTC-compatible framing) with compositor-supplied damage regions for bandwidth reduction.
- Optional client-side remote UI delegation (toolkits opt in out-of-band; the Compositor remains free of drawing/font command streams).

### Profile B: Virtualization and Multi-Hop
- **Virtio-Native Transport:** `virtio-gpu`, `virtio-input`, and `vhost-user` channels carry thin scene fragments, explicit sync fences, and bounded buffer handles instead of framebuffer polling.
- **Boundary Broker:** A VMM-level broker translates guest capability requests into host policy checks; guest tokens never grant implicit host authority, and host/guest capture indicators render independently.
- **GPU Modes:** First-class paths for paravirtualized Vulkan/command forwarding, SR-IOV/vGPU, and VFIO passthrough (with explicit hotplug/reset/display handoff).
- **Rate-Limited Side Channels:** Audio, clipboard, and input run on independent, bounded channels isolated from rendering.
- **Live Migration & Drift:** Scene-graph state supports handle rebinding after snapshot/resume; host hardware changes (HDR→SDR, DPI, VRR loss) trigger explicit renegotiation events.
- **Hop Metadata:** Nested sessions expose hop depth and pacing budgets to eliminate double-compositing latency inflation and focus desynchronization.

### Profile C: Confidential Compute and Hardware DRM
- Attested bounce buffers and encrypted display paths for SEV/TDX-class VMs.
- Policy-enforced secure-plane presentation and capture blackout without CPU readbacks.

### Profile D: Spatial and XR
- `drm-lease` direct HMD scanout, low-latency pose/controller streams, and compositor-coordinated frame pacing/reprojection hooks.

---

## 8. Stress-Test Mapping: Multi-Tenant Web Browser

| Browser Component | Aether Mapping |
| :--- | :--- |
| Browser Chrome | Dedicated Broker identity; manages top-level window and subsurfaces; zero direct access to tab private handles. |
| GPU / Compositor Process | Attenuated render identity; attaches video planes and WebGL/WebGPU swapchains via zero-copy DMA-BUF + explicit sync + per-surface color tags. |
| Tab / Extension Sandboxes | Isolated child identities; capture leases scoped to individual tab subsurfaces; cannot forge chrome input or hotkeys. |
| Password / Permission UI | Delegated to Trusted Shell on `SecurePrompt` stratum or bound to Browser Chrome with compositor-enforced occlusion invariants. |
| Protected Media (DRM) | Secure-heap DMA-BUF promoted to hardware plane; capture blackout enforced by Compositor policy without CPU readback. |
| Push-to-Talk / DevTools | Scoped hotkey lease with indicator; headless DevTools/CI runs on Deterministic Headless backend with auditable session token. |

---

## 9. Architectural Comparison

| Dimension | X11 | Wayland | Aether |
| :--- | :--- | :--- | :--- |
| Authority Model | Ambient global trust | Compositor-enforced isolation | Object-capability handles + Broker control plane |
| Policy / Compositor Split | Monolithic server | Monolithic compositor + external portals | Decoupled Broker (control) + local Compositor enforcement (data) |
| Scene Model | Immediate drawing + pixmaps | Raw buffer stacks + extensions | Thin retained scene graph (buffers, color, semantics; no drawing) |
| Synchronization | Implicit / XSync | Implicit transitioning to explicit | Mandatory end-to-end `drm-syncobj` timelines |
| Buffer / Kernel Contract | X/DRI | DRM/KMS + GBM/DMA-BUF | Atomic KMS + allocator-agnostic DMA-BUF (GBM as shim) |
| Privileged Protocols | Uncoordinated, unsafe | Fragmented (`wlr-*`, `ext-*`, portals) | Standardized Core + versioned Profiles |
| Virtualization / Multi-Hop | Ad-hoc forwarding | Bridged / limited | Boundary Broker, non-transitive tokens, virtio scene/fences |
| Redressing Protection | None | Compositor-specific | Exclusive z-order strata + Trusted Shell + forced indicators |
| Testing / Automation | Fragile global injection | Fragmented / timing-dependent | Core Deterministic Headless backend + scoped automation leases |
