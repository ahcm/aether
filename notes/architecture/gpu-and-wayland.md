# GPU Compositor (`aether-gpu`) and Extended Wayland Protocols

## Vulkan 1.2+ Compositor & DMA-BUF Import (`crates/aether-gpu`)
- Loads `libvulkan.so.1` dynamically via `dlopen`/`dlsym` (`vkGetInstanceProcAddr`) with zero compile-time Vulkan library linkage or external crate dependencies.
- Probes physical device extensions: `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`, `VK_EXT_image_drm_format_modifier`, and `VK_KHR_timeline_semaphore`.
- `VulkanDevice::import_dmabuf_image()` chains `VkExternalMemoryImageCreateInfo(DMA_BUF_BIT_EXT)` + `VkImageDrmFormatModifierExplicitCreateInfoEXT` + `VkImportMemoryFdInfoKHR`.
- `VulkanDevice::composite_layers_gpu()` executes `vkCmdClearColorImage`, `vkCmdCopyBufferToImage`, `vkCmdBlitImage`, and `vkCmdCopyImageToBuffer` with explicit `vkCmdPipelineBarrier` transitions.
- `HybridRenderer::auto()` selects `VulkanRenderer` when a GPU ICD is accessible and falls back transparently to `SoftwareRenderer` (damage-clipped, `ColorPipeline`-aware). Enabled in `aether-compositord` and `aether-session` via `--gpu`.

## Core DMA-BUF Format Validation
- `CompositorMsg::CommitSurface` carries `BufferFormatMeta { fourcc, modifier, offset }`, validated via `aether_kms::validate_dmabuf_import()` before staging pending commits.

## Extended Wayland Bridge Protocols (`crates/aether-wayland-bridge`)
- Server-allocated object IDs (`zwp_linux_buffer_params_v1::created`, `wl_data_device::data_offer`, `zwp_primary_selection_device_v1::data_offer`): start at `WL_SERVER_ID_START = 0xFF00_0000`, never advance on failed creation, never emit `wl_display::delete_id` for IDs `>= 0xFF00_0000`, and recycle via FIFO queue after pruning `inflight_releases`/`pending_buffer`.
- `wl_output` (v4): Emits `geometry`, `mode` (live width, height, and refresh mHz from Aether `Welcome`), `scale`, `name`, `description`, `done`.
- `wl_keyboard::keymap`: Compiles configured XKB layout/variant via `xkbcli` (fallback US QWERTY) in a `ShmMemfd`, sends fd via `SCM_RIGHTS`, and emits `repeat_info(25, 400)`.
- `zxdg_decoration_manager_v1`: Negotiates `ZXDG_DECORATION_MODE_SERVER_SIDE (2)` for clean tiling WM framing.
- `zwp_linux_dmabuf_v1` (v4 feedback + v3 legacy): Advertises `ARGB8888`, `XRGB8888`, `ABGR8888`, and `XBGR8888` fourcc/modifier pairs, validates `zwp_linux_buffer_params_v1` imports via `aether-kms`, and forwards validated `BufferFormatMeta` into Aether `CommitSurface` (with R/B channel conversion for `ABGR8888`/`XBGR8888` in Vulkan and linear readback).
- `wl_data_device_manager` (v3) & `zwp_primary_selection_device_manager_v1` (v1): Forward selection `receive(mime, fd)` directly to the owning Wayland client's `send(mime, fd)` over `SCM_RIGHTS`, with Aether capability-gated clipboard fallback when no Wayland source owns the clipboard.
- `wp_fractional_scale_manager_v1` (v1), `wp_cursor_shape_manager_v1` (v1), `xdg_activation_v1` (v1), `xdg_toplevel_icon_manager_v1` (v1): Support HiDPI terminal scaling, server-side cursor shape negotiation, surface activation tokens, and toplevel icon registration.
