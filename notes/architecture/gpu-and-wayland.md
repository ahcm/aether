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
- `wl_output` (v4): Emits `geometry`, `mode` (queried from Aether `Welcome` dimensions), `scale`, `name`, `description`, `done`.
- `wl_keyboard::keymap`: Allocates a minimal XKB v1 US QWERTY keymap in a `ShmMemfd`, sends fd via `SCM_RIGHTS`, and emits `repeat_info(25, 400)`.
- `zxdg_decoration_manager_v1`: Negotiates `ZXDG_DECORATION_MODE_SERVER_SIDE (2)` for clean tiling WM framing.
- `zwp_linux_dmabuf_v1` (v3): Advertises fourcc/modifier pairs, validates `zwp_linux_buffer_params_v1` imports via `aether-kms`, and forwards validated `BufferFormatMeta` into Aether `CommitSurface`.
- `wl_data_device_manager` (v3): Bridges Wayland selections and `wl_data_offer::receive` directly to Aether capability-gated clipboard (`ClipboardRead`/`ClipboardWrite`), preserving `SecurePrompt`/`SessionLock` clipboard blocking.
