//! Dynamic Vulkan 1.2+ loader (`dlopen("libvulkan.so.1")`) and hardware GPU
//! composition + DMA-BUF external-memory import bindings.
//!
//! Verified against `/usr/include/vulkan/vulkan_core.h` (Vulkan 1.4 x86_64 ABI).

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::io;
use std::mem::{transmute, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr;

use aether_kms::{ColorPipeline, DisplayColorCaps, DmaBufDesc, RgbF32, fourcc, modifier};
use aether_wire::{ColorMeta, ColorSpace, Rect};

const RTLD_NOW: i32 = 2;
const RTLD_LOCAL: i32 = 0;

type VkResult = i32;
type VkFlags = u32;
type VkDeviceSize = u64;
type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
type VkDevice = *mut c_void;
type VkQueue = *mut c_void;
type VkCommandBuffer = *mut c_void;
type VkCommandPool = u64;
type VkBuffer = u64;
type VkImage = u64;
type VkDeviceMemory = u64;
type VkFence = u64;
type VkImageView = u64;
type VkSampler = u64;
type VkShaderModule = u64;
type VkDescriptorSetLayout = u64;
type VkPipelineLayout = u64;
type VkPipeline = u64;
type VkDescriptorPool = u64;
type VkDescriptorSet = u64;

const VK_SUCCESS: VkResult = 0;
const VK_API_VERSION_1_2: u32 = (1 << 22) | (2 << 12);

const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO: u32 = 3;
const VK_STRUCTURE_TYPE_SUBMIT_INFO: u32 = 4;
const VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO: u32 = 5;
const VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO: u32 = 12;
const VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO: u32 = 14;
const VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO: u32 = 15;
const VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO: u32 = 16;
const VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO: u32 = 18;
const VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO: u32 = 29;
const VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO: u32 = 30;
const VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO: u32 = 31;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: u32 = 32;
const VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO: u32 = 33;
const VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO: u32 = 34;
const VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET: u32 = 35;
const VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO: u32 = 39;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO: u32 = 40;
const VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO: u32 = 42;
const VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER: u32 = 45;
const VK_STRUCTURE_TYPE_MEMORY_BARRIER: u32 = 46;
const VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2: u32 = 1_000_059_002;
const VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO: u32 = 1_000_072_001;
const VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO: u32 = 1_000_072_002;
const VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR: u32 = 1_000_074_000;
const VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR: u32 = 1_000_074_002;
const VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO: u32 = 1_000_127_001;
const VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT: u32 = 1_000_158_000;
const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT: u32 = 1_000_158_003;
const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT: u32 = 1_000_158_004;
const VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT: u32 = 1_000_158_005;

const VK_FORMAT_FEATURE_BLIT_SRC_BIT: u32 = 0x0000_0400;
const VK_FORMAT_FEATURE_BLIT_DST_BIT: u32 = 0x0000_0800;
const VK_FORMAT_FEATURE_TRANSFER_SRC_BIT: u32 = 0x0000_4000;
const VK_FORMAT_FEATURE_TRANSFER_DST_BIT: u32 = 0x0000_8000;

const VK_QUEUE_GRAPHICS_BIT: u32 = 0x1;
const VK_QUEUE_TRANSFER_BIT: u32 = 0x4;
const VK_FORMAT_R8G8B8A8_UNORM: i32 = 37;
const VK_FORMAT_B8G8R8A8_UNORM: i32 = 44;
const VK_FORMAT_A2R10G10B10_UNORM_PACK32: i32 = 58;
const VK_FORMAT_A2B10G10R10_UNORM_PACK32: i32 = 64;
const VK_FORMAT_R16G16B16A16_SFLOAT: i32 = 97;
const VK_IMAGE_TYPE_2D: i32 = 1;
const VK_IMAGE_VIEW_TYPE_2D: i32 = 1;
const VK_IMAGE_TILING_OPTIMAL: i32 = 0;
const VK_IMAGE_TILING_LINEAR: i32 = 1;
const VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT: i32 = 1_000_158_000;
const VK_IMAGE_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_IMAGE_USAGE_SAMPLED_BIT: u32 = 0x4;
const VK_IMAGE_USAGE_STORAGE_BIT: u32 = 0x8;
const VK_BUFFER_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_BUFFER_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_SHARING_MODE_EXCLUSIVE: i32 = 0;
const VK_SAMPLE_COUNT_1_BIT: u32 = 1;
const VK_IMAGE_LAYOUT_UNDEFINED: i32 = 0;
const VK_IMAGE_LAYOUT_GENERAL: i32 = 1;
const VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: i32 = 6;
const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: i32 = 7;
const VK_IMAGE_ASPECT_COLOR_BIT: u32 = 1;
const VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT: u32 = 0x80;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x1;
const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 0x2;
const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 0x4;
const VK_MEMORY_PROPERTY_HOST_CACHED_BIT: u32 = 0x8;
const VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT: u32 = 0x2;
const VK_COMMAND_BUFFER_LEVEL_PRIMARY: i32 = 0;
const VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT: u32 = 0x1;
const VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT: u32 = 0x1;
const VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT: u32 = 0x0800;
const VK_PIPELINE_STAGE_TRANSFER_BIT: u32 = 0x1000;
const VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT: u32 = 0x2000;
const VK_PIPELINE_STAGE_HOST_BIT: u32 = 0x4000;
const VK_ACCESS_SHADER_READ_BIT: u32 = 0x0020;
const VK_ACCESS_SHADER_WRITE_BIT: u32 = 0x0040;
const VK_ACCESS_TRANSFER_READ_BIT: u32 = 0x0800;
const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 0x1000;
const VK_ACCESS_HOST_READ_BIT: u32 = 0x2000;
const VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: i32 = 1;
const VK_DESCRIPTOR_TYPE_STORAGE_IMAGE: i32 = 3;
const VK_SHADER_STAGE_COMPUTE_BIT: u32 = 0x20;
const VK_PIPELINE_BIND_POINT_COMPUTE: i32 = 1;
const VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE: i32 = 2;
const POLLIN: i16 = 0x0001;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct VkMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
}

const DMA_BUF_IOCTL_SYNC: c_ulong = (1u64 << 30) | (8u64 << 16) | ((b'b' as u64) << 8);

/// Non-blocking check whether all kernel `dma_resv` exclusive write fences on a DMA-BUF
/// have signaled (`poll(fd, POLLIN, 0) != 0`).
pub fn dmabuf_is_ready(fd: BorrowedFd<'_>) -> bool {
    let mut pfd = PollFd {
        fd: fd.as_raw_fd(),
        events: POLLIN,
        revents: 0,
    };
    let rc = unsafe { poll(&mut pfd, 1, 0) };
    rc != 0
}

/// Returns true iff `fd` is a Linux kernel DMA-BUF (distinguishing linear DMA-BUFs from `memfd`).
/// Uses a zero-flag `DMA_BUF_IOCTL_SYNC` probe: DMA-BUFs reject invalid flags with `EINVAL`
/// without side effects, while `memfd`/tmpfs/regular fds return `ENOTTY`.
pub fn is_dmabuf_fd(fd: BorrowedFd<'_>) -> bool {
    let mut flags: u64 = 0;
    let rc = unsafe { ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &mut flags as *mut u64) };
    rc < 0 && io::Error::last_os_error().raw_os_error() == Some(22)
}
const VK_FILTER_NEAREST: i32 = 0;
const VK_FILTER_LINEAR: i32 = 1;
const VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT: u32 = 0x0000_0200;
const VK_QUEUE_FAMILY_IGNORED: u32 = !0u32;

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
struct VkExtensionProperties {
    extension_name: [c_char; 256],
    spec_version: u32,
}

#[repr(C)]
struct VkPhysicalDeviceProperties {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [c_char; 256],
    pipeline_cache_uuid: [u8; 16],
    // Padding for VkPhysicalDeviceLimits + VkPhysicalDeviceSparseProperties (~1024 bytes total).
    _rest: [u8; 1024],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkQueueFamilyProperties {
    queue_flags: u32,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryType {
    property_flags: u32,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryHeap {
    size: VkDeviceSize,
    flags: u32,
}

#[repr(C)]
struct VkPhysicalDeviceMemoryProperties {
    memory_type_count: u32,
    memory_types: [VkMemoryType; 32],
    memory_heap_count: u32,
    memory_heaps: [VkMemoryHeap; 16],
}

#[repr(C)]
struct VkDeviceQueueCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    queue_family_index: u32,
    queue_count: u32,
    p_queue_priorities: *const f32,
}

#[repr(C)]
struct VkDeviceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    queue_create_info_count: u32,
    p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

#[repr(C)]
struct VkCommandPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    queue_family_index: u32,
}

#[repr(C)]
struct VkCommandBufferAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    command_pool: VkCommandPool,
    level: i32,
    command_buffer_count: u32,
}

#[repr(C)]
struct VkCommandBufferBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    p_inheritance_info: *const c_void,
}

#[repr(C)]
struct VkSubmitInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const u64,
    p_wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    p_command_buffers: *const VkCommandBuffer,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const u64,
}

#[repr(C)]
struct VkBufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    size: VkDeviceSize,
    usage: u32,
    sharing_mode: i32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkOffset3D {
    x: i32,
    y: i32,
    z: i32,
}

#[repr(C)]
struct VkImageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    image_type: i32,
    format: i32,
    extent: VkExtent3D,
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: i32,
    usage: u32,
    sharing_mode: i32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    initial_layout: i32,
}

#[repr(C)]
struct VkExternalMemoryImageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
struct VkImageSubresource {
    aspect_mask: u32,
    mip_level: u32,
    array_layer: u32,
}

#[repr(C)]
struct VkSubresourceLayout {
    offset: VkDeviceSize,
    size: VkDeviceSize,
    row_pitch: VkDeviceSize,
    array_pitch: VkDeviceSize,
    depth_pitch: VkDeviceSize,
}

#[repr(C)]
struct VkImageDrmFormatModifierListCreateInfoEXT {
    s_type: u32,
    p_next: *const c_void,
    drm_format_modifier_count: u32,
    p_drm_format_modifiers: *const u64,
}

#[repr(C)]
struct VkImageDrmFormatModifierExplicitCreateInfoEXT {
    s_type: u32,
    p_next: *const c_void,
    drm_format_modifier: u64,
    drm_format_modifier_plane_count: u32,
    p_plane_layouts: *const VkSubresourceLayout,
}

#[repr(C)]
struct VkImageDrmFormatModifierPropertiesEXT {
    s_type: u32,
    p_next: *mut c_void,
    drm_format_modifier: u64,
}

#[repr(C)]
struct VkExportMemoryAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    handle_types: u32,
}

#[repr(C)]
struct VkMemoryGetFdInfoKHR {
    s_type: u32,
    p_next: *const c_void,
    memory: VkDeviceMemory,
    handle_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkComponentMapping {
    r: i32,
    g: i32,
    b: i32,
    a: i32,
}

#[repr(C)]
struct VkImageViewCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image: VkImage,
    view_type: i32,
    format: i32,
    components: VkComponentMapping,
    subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
struct VkSamplerCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    mag_filter: i32,
    min_filter: i32,
    mipmap_mode: i32,
    address_mode_u: i32,
    address_mode_v: i32,
    address_mode_w: i32,
    mip_lod_bias: f32,
    anisotropy_enable: u32,
    max_anisotropy: f32,
    compare_enable: u32,
    compare_op: i32,
    min_lod: f32,
    max_lod: f32,
    border_color: i32,
    unnormalized_coordinates: u32,
}

#[repr(C)]
struct VkShaderModuleCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    code_size: usize,
    p_code: *const u32,
}

#[repr(C)]
struct VkPipelineShaderStageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: u32,
    module: VkShaderModule,
    p_name: *const c_char,
    p_specialization_info: *const c_void,
}

#[repr(C)]
struct VkComputePipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: VkPipelineShaderStageCreateInfo,
    layout: VkPipelineLayout,
    base_pipeline_handle: VkPipeline,
    base_pipeline_index: i32,
}

#[repr(C)]
struct VkDescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: i32,
    descriptor_count: u32,
    stage_flags: u32,
    p_immutable_samplers: *const VkSampler,
}

#[repr(C)]
struct VkDescriptorSetLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    binding_count: u32,
    p_bindings: *const VkDescriptorSetLayoutBinding,
}

#[repr(C)]
struct VkPushConstantRange {
    stage_flags: u32,
    offset: u32,
    size: u32,
}

#[repr(C)]
struct VkPipelineLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    set_layout_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
    push_constant_range_count: u32,
    p_push_constant_ranges: *const VkPushConstantRange,
}

#[repr(C)]
struct VkDescriptorPoolSize {
    ty: i32,
    descriptor_count: u32,
}

#[repr(C)]
struct VkDescriptorPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    max_sets: u32,
    pool_size_count: u32,
    p_pool_sizes: *const VkDescriptorPoolSize,
}

#[repr(C)]
struct VkDescriptorSetAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    descriptor_pool: VkDescriptorPool,
    descriptor_set_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
}

#[repr(C)]
struct VkDescriptorImageInfo {
    sampler: VkSampler,
    image_view: VkImageView,
    image_layout: i32,
}

#[repr(C)]
struct VkWriteDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    dst_set: VkDescriptorSet,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: i32,
    p_image_info: *const VkDescriptorImageInfo,
    p_buffer_info: *const c_void,
    p_texel_buffer_view: *const u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HdrComputePushConstants {
    dst_origin: [i32; 2],
    dst_size: [i32; 2],
    uv_origin: [f32; 2],
    uv_step: [f32; 2],
    src_cs: u32,
    dst_cs: u32,
    opaque: u32,
    _pad: u32,
    src_peak_nits: f32,
    dst_peak_nits: f32,
    sdr_white_nits: f32,
    _pad2: f32,
}

#[repr(C)]
struct VkImportMemoryFdInfoKHR {
    s_type: u32,
    p_next: *const c_void,
    handle_type: u32,
    fd: i32,
}

#[repr(C)]
struct VkMemoryDedicatedAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    image: VkImage,
    buffer: VkBuffer,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkFormatProperties {
    linear_tiling_features: u32,
    optimal_tiling_features: u32,
    buffer_features: u32,
}

#[repr(C)]
struct VkFormatProperties2 {
    s_type: u32,
    p_next: *mut c_void,
    format_properties: VkFormatProperties,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkDrmFormatModifierPropertiesEXT {
    drm_format_modifier: u64,
    drm_format_modifier_plane_count: u32,
    drm_format_modifier_tiling_features: u32,
}

#[repr(C)]
struct VkDrmFormatModifierPropertiesListEXT {
    s_type: u32,
    p_next: *mut c_void,
    drm_format_modifier_count: u32,
    p_drm_format_modifier_properties: *mut VkDrmFormatModifierPropertiesEXT,
}

#[repr(C)]
struct VkMemoryRequirements {
    size: VkDeviceSize,
    alignment: VkDeviceSize,
    memory_type_bits: u32,
}

#[repr(C)]
struct VkMemoryAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    allocation_size: VkDeviceSize,
    memory_type_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImageSubresourceRange {
    aspect_mask: u32,
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkImageSubresourceLayers {
    aspect_mask: u32,
    mip_level: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
struct VkImageMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
    old_layout: i32,
    new_layout: i32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: VkImage,
    subresource_range: VkImageSubresourceRange,
}

#[repr(C)]
struct VkBufferImageCopy {
    buffer_offset: VkDeviceSize,
    buffer_row_length: u32,
    buffer_image_height: u32,
    image_subresource: VkImageSubresourceLayers,
    image_offset: VkOffset3D,
    image_extent: VkExtent3D,
}

#[repr(C)]
struct VkImageBlit {
    src_subresource: VkImageSubresourceLayers,
    src_offsets: [VkOffset3D; 2],
    dst_subresource: VkImageSubresourceLayers,
    dst_offsets: [VkOffset3D; 2],
}

#[repr(C)]
union VkClearColorValue {
    float32: [f32; 4],
    uint32: [u32; 4],
}

type PfnVoid = unsafe extern "C" fn();
type PfnGetInstanceProcAddr =
    unsafe extern "C" fn(VkInstance, *const c_char) -> Option<PfnVoid>;
type PfnCreateInstance =
    unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut VkInstance) -> VkResult;
type PfnDestroyInstance = unsafe extern "C" fn(VkInstance, *const c_void);
type PfnEnumeratePhysicalDevices =
    unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult;
type PfnGetPhysicalDeviceProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceProperties);
type PfnGetPhysicalDeviceFormatProperties2 =
    unsafe extern "C" fn(VkPhysicalDevice, i32, *mut VkFormatProperties2);
type PfnGetPhysicalDeviceMemoryProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceMemoryProperties);
type PfnGetPhysicalDeviceQueueFamilyProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut VkQueueFamilyProperties);
type PfnEnumerateDeviceExtensionProperties = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const c_char,
    *mut u32,
    *mut VkExtensionProperties,
) -> VkResult;
type PfnCreateDevice = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const VkDeviceCreateInfo,
    *const c_void,
    *mut VkDevice,
) -> VkResult;
type PfnDestroyDevice = unsafe extern "C" fn(VkDevice, *const c_void);
type PfnGetDeviceQueue = unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue);
type PfnCreateCommandPool = unsafe extern "C" fn(
    VkDevice,
    *const VkCommandPoolCreateInfo,
    *const c_void,
    *mut VkCommandPool,
) -> VkResult;
type PfnDestroyCommandPool = unsafe extern "C" fn(VkDevice, VkCommandPool, *const c_void);
type PfnAllocateCommandBuffers = unsafe extern "C" fn(
    VkDevice,
    *const VkCommandBufferAllocateInfo,
    *mut VkCommandBuffer,
) -> VkResult;
type PfnFreeCommandBuffers =
    unsafe extern "C" fn(VkDevice, VkCommandPool, u32, *const VkCommandBuffer);
type PfnBeginCommandBuffer =
    unsafe extern "C" fn(VkCommandBuffer, *const VkCommandBufferBeginInfo) -> VkResult;
type PfnEndCommandBuffer = unsafe extern "C" fn(VkCommandBuffer) -> VkResult;
type PfnQueueSubmit =
    unsafe extern "C" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> VkResult;
type PfnQueueWaitIdle = unsafe extern "C" fn(VkQueue) -> VkResult;
type PfnCreateBuffer = unsafe extern "C" fn(
    VkDevice,
    *const VkBufferCreateInfo,
    *const c_void,
    *mut VkBuffer,
) -> VkResult;
type PfnDestroyBuffer = unsafe extern "C" fn(VkDevice, VkBuffer, *const c_void);
type PfnGetBufferMemoryRequirements =
    unsafe extern "C" fn(VkDevice, VkBuffer, *mut VkMemoryRequirements);
type PfnBindBufferMemory =
    unsafe extern "C" fn(VkDevice, VkBuffer, VkDeviceMemory, VkDeviceSize) -> VkResult;
type PfnCreateImage = unsafe extern "C" fn(
    VkDevice,
    *const VkImageCreateInfo,
    *const c_void,
    *mut VkImage,
) -> VkResult;
type PfnDestroyImage = unsafe extern "C" fn(VkDevice, VkImage, *const c_void);
type PfnGetImageMemoryRequirements =
    unsafe extern "C" fn(VkDevice, VkImage, *mut VkMemoryRequirements);
type PfnBindImageMemory =
    unsafe extern "C" fn(VkDevice, VkImage, VkDeviceMemory, VkDeviceSize) -> VkResult;
type PfnAllocateMemory = unsafe extern "C" fn(
    VkDevice,
    *const VkMemoryAllocateInfo,
    *const c_void,
    *mut VkDeviceMemory,
) -> VkResult;
type PfnFreeMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory, *const c_void);
type PfnMapMemory = unsafe extern "C" fn(
    VkDevice,
    VkDeviceMemory,
    VkDeviceSize,
    VkDeviceSize,
    VkFlags,
    *mut *mut c_void,
) -> VkResult;
type PfnUnmapMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory);
type PfnCmdPipelineBarrier = unsafe extern "C" fn(
    VkCommandBuffer,
    u32,
    u32,
    u32,
    u32,
    *const c_void,
    u32,
    *const c_void,
    u32,
    *const VkImageMemoryBarrier,
);
type PfnCmdClearColorImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    i32,
    *const VkClearColorValue,
    u32,
    *const VkImageSubresourceRange,
);
type PfnCmdCopyBufferToImage =
    unsafe extern "C" fn(VkCommandBuffer, VkBuffer, VkImage, i32, u32, *const VkBufferImageCopy);
type PfnCmdCopyImageToBuffer =
    unsafe extern "C" fn(VkCommandBuffer, VkImage, i32, VkBuffer, u32, *const VkBufferImageCopy);
type PfnGetImageSubresourceLayout = unsafe extern "C" fn(
    VkDevice,
    VkImage,
    *const VkImageSubresource,
    *mut VkSubresourceLayout,
);
type PfnGetMemoryFdKHR =
    unsafe extern "C" fn(VkDevice, *const VkMemoryGetFdInfoKHR, *mut i32) -> VkResult;
type PfnGetImageDrmFormatModifierPropertiesEXT = unsafe extern "C" fn(
    VkDevice,
    VkImage,
    *mut VkImageDrmFormatModifierPropertiesEXT,
) -> VkResult;
type PfnGetDeviceProcAddr =
    unsafe extern "C" fn(VkDevice, *const c_char) -> Option<unsafe extern "C" fn()>;
type PfnCreateImageView = unsafe extern "C" fn(
    VkDevice,
    *const VkImageViewCreateInfo,
    *const c_void,
    *mut VkImageView,
) -> VkResult;
type PfnDestroyImageView = unsafe extern "C" fn(VkDevice, VkImageView, *const c_void);
type PfnCreateSampler = unsafe extern "C" fn(
    VkDevice,
    *const VkSamplerCreateInfo,
    *const c_void,
    *mut VkSampler,
) -> VkResult;
type PfnDestroySampler = unsafe extern "C" fn(VkDevice, VkSampler, *const c_void);
type PfnCreateShaderModule = unsafe extern "C" fn(
    VkDevice,
    *const VkShaderModuleCreateInfo,
    *const c_void,
    *mut VkShaderModule,
) -> VkResult;
type PfnDestroyShaderModule = unsafe extern "C" fn(VkDevice, VkShaderModule, *const c_void);
type PfnCreateDescriptorSetLayout = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorSetLayoutCreateInfo,
    *const c_void,
    *mut VkDescriptorSetLayout,
) -> VkResult;
type PfnDestroyDescriptorSetLayout =
    unsafe extern "C" fn(VkDevice, VkDescriptorSetLayout, *const c_void);
type PfnCreatePipelineLayout = unsafe extern "C" fn(
    VkDevice,
    *const VkPipelineLayoutCreateInfo,
    *const c_void,
    *mut VkPipelineLayout,
) -> VkResult;
type PfnDestroyPipelineLayout = unsafe extern "C" fn(VkDevice, VkPipelineLayout, *const c_void);
type PfnCreateComputePipelines = unsafe extern "C" fn(
    VkDevice,
    u64,
    u32,
    *const VkComputePipelineCreateInfo,
    *const c_void,
    *mut VkPipeline,
) -> VkResult;
type PfnDestroyPipeline = unsafe extern "C" fn(VkDevice, VkPipeline, *const c_void);
type PfnCreateDescriptorPool = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorPoolCreateInfo,
    *const c_void,
    *mut VkDescriptorPool,
) -> VkResult;
type PfnDestroyDescriptorPool = unsafe extern "C" fn(VkDevice, VkDescriptorPool, *const c_void);
type PfnAllocateDescriptorSets = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorSetAllocateInfo,
    *mut VkDescriptorSet,
) -> VkResult;
type PfnUpdateDescriptorSets =
    unsafe extern "C" fn(VkDevice, u32, *const VkWriteDescriptorSet, u32, *const c_void);
type PfnCmdBindPipeline = unsafe extern "C" fn(VkCommandBuffer, i32, VkPipeline);
type PfnCmdBindDescriptorSets = unsafe extern "C" fn(
    VkCommandBuffer,
    i32,
    VkPipelineLayout,
    u32,
    u32,
    *const VkDescriptorSet,
    u32,
    *const u32,
);
type PfnCmdPushConstants =
    unsafe extern "C" fn(VkCommandBuffer, VkPipelineLayout, u32, u32, u32, *const c_void);
type PfnCmdDispatch = unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32);

type PfnCmdBlitImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    i32,
    VkImage,
    i32,
    u32,
    *const VkImageBlit,
    i32,
);

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
}

struct VkFns {
    destroy_instance: PfnDestroyInstance,
    destroy_device: PfnDestroyDevice,
    create_cmd_pool: PfnCreateCommandPool,
    destroy_cmd_pool: PfnDestroyCommandPool,
    alloc_cmd_bufs: PfnAllocateCommandBuffers,
    free_cmd_bufs: PfnFreeCommandBuffers,
    begin_cmd: PfnBeginCommandBuffer,
    end_cmd: PfnEndCommandBuffer,
    queue_submit: PfnQueueSubmit,
    queue_wait_idle: PfnQueueWaitIdle,
    create_buffer: PfnCreateBuffer,
    destroy_buffer: PfnDestroyBuffer,
    get_buf_mem_req: PfnGetBufferMemoryRequirements,
    bind_buf_mem: PfnBindBufferMemory,
    create_image: PfnCreateImage,
    destroy_image: PfnDestroyImage,
    get_img_mem_req: PfnGetImageMemoryRequirements,
    bind_img_mem: PfnBindImageMemory,
    alloc_mem: PfnAllocateMemory,
    free_mem: PfnFreeMemory,
    map_mem: PfnMapMemory,
    unmap_mem: PfnUnmapMemory,
    cmd_barrier: PfnCmdPipelineBarrier,
    cmd_clear_color: PfnCmdClearColorImage,
    cmd_copy_buf_to_img: PfnCmdCopyBufferToImage,
    cmd_copy_img_to_buf: PfnCmdCopyImageToBuffer,
    cmd_blit_img: PfnCmdBlitImage,
    get_img_subresource_layout: PfnGetImageSubresourceLayout,
    get_memory_fd: Option<PfnGetMemoryFdKHR>,
    get_img_drm_modifier: Option<PfnGetImageDrmFormatModifierPropertiesEXT>,
    create_img_view: PfnCreateImageView,
    destroy_img_view: PfnDestroyImageView,
    create_sampler: PfnCreateSampler,
    destroy_sampler: PfnDestroySampler,
    create_shader_mod: PfnCreateShaderModule,
    destroy_shader_mod: PfnDestroyShaderModule,
    create_dsl: PfnCreateDescriptorSetLayout,
    destroy_dsl: PfnDestroyDescriptorSetLayout,
    create_pipe_layout: PfnCreatePipelineLayout,
    destroy_pipe_layout: PfnDestroyPipelineLayout,
    create_compute_pipes: PfnCreateComputePipelines,
    destroy_pipe: PfnDestroyPipeline,
    create_desc_pool: PfnCreateDescriptorPool,
    destroy_desc_pool: PfnDestroyDescriptorPool,
    alloc_desc_sets: PfnAllocateDescriptorSets,
    update_desc_sets: PfnUpdateDescriptorSets,
    cmd_bind_pipe: PfnCmdBindPipeline,
    cmd_bind_desc_sets: PfnCmdBindDescriptorSets,
    cmd_push_consts: PfnCmdPushConstants,
    cmd_dispatch: PfnCmdDispatch,
}

#[derive(Debug, Clone)]
pub struct VulkanDeviceInfo {
    pub device_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub supports_dmabuf_import: bool,
    pub supports_drm_modifiers: bool,
    pub supports_timeline_semaphores: bool,
    pub supported_bgra8_modifiers: Vec<u64>,
    pub supported_bgra8_dst_modifiers: Vec<u64>,
    pub supported_xrgb2101010_dst_modifiers: Vec<u64>,
}

pub struct VulkanLayer<'a> {
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_w: u32,
    pub dst_h: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub pixels: &'a [u32],
}

/// Live Vulkan 1.2+ hardware device supporting GPU blit composition and DMA-BUF image import.
pub struct VulkanDevice {
    lib_handle: *mut c_void,
    instance: VkInstance,
    device: VkDevice,
    queue: VkQueue,
    cmd_pool: VkCommandPool,
    mem_props: VkPhysicalDeviceMemoryProperties,
    fns: VkFns,
    readback_buf: VkBuffer,
    readback_mem: VkDeviceMemory,
    readback_cap: usize,
    readback_ptr: *mut u8,
    readback_cmd: VkCommandBuffer,
    pub info: VulkanDeviceInfo,
}

// Safety: VulkanDevice owns its instance, device, queue, and command pool uniquely and
// synchronizes submissions with vkQueueWaitIdle before returning.
unsafe impl Send for VulkanDevice {}

impl VulkanDevice {
    pub fn try_create() -> io::Result<Self> {
        let lib_name = CString::new("libvulkan.so.1").unwrap();
        let lib_handle = unsafe { dlopen(lib_name.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if lib_handle.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "libvulkan.so.1 not available",
            ));
        }

        let gipa_sym = CString::new("vkGetInstanceProcAddr").unwrap();
        let raw_gipa = unsafe { dlsym(lib_handle, gipa_sym.as_ptr()) };
        if raw_gipa.is_null() {
            unsafe { dlclose(lib_handle) };
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "vkGetInstanceProcAddr missing",
            ));
        }
        let get_proc: PfnGetInstanceProcAddr = unsafe { transmute(raw_gipa) };

        let load_global = |name: &str| -> io::Result<PfnVoid> {
            let cs = CString::new(name).unwrap();
            unsafe { get_proc(ptr::null_mut(), cs.as_ptr()) }.ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, format!("missing {name}"))
            })
        };

        let create_instance: PfnCreateInstance =
            unsafe { transmute(load_global("vkCreateInstance")?) };

        let app_name = CString::new("aether-compositor").unwrap();
        let app_info = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: ptr::null(),
            p_application_name: app_name.as_ptr(),
            application_version: 1,
            p_engine_name: app_name.as_ptr(),
            engine_version: 1,
            api_version: VK_API_VERSION_1_2,
        };
        let inst_ci = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            p_application_info: &app_info,
            enabled_layer_count: 0,
            pp_enabled_layer_names: ptr::null(),
            enabled_extension_count: 0,
            pp_enabled_extension_names: ptr::null(),
        };

        let mut instance: VkInstance = ptr::null_mut();
        let rc = unsafe { create_instance(&inst_ci, ptr::null(), &mut instance) };
        if rc != VK_SUCCESS || instance.is_null() {
            unsafe { dlclose(lib_handle) };
            return Err(io::Error::other(format!("vkCreateInstance failed ({rc})")));
        }

        let load_inst = |name: &str| -> io::Result<PfnVoid> {
            let cs = CString::new(name).unwrap();
            unsafe { get_proc(instance, cs.as_ptr()) }.ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, format!("missing {name}"))
            })
        };

        let destroy_instance: PfnDestroyInstance =
            unsafe { transmute(load_inst("vkDestroyInstance")?) };
        let enum_phys: PfnEnumeratePhysicalDevices =
            unsafe { transmute(load_inst("vkEnumeratePhysicalDevices")?) };
        let get_phys_props: PfnGetPhysicalDeviceProperties =
            unsafe { transmute(load_inst("vkGetPhysicalDeviceProperties")?) };
        let get_mem_props: PfnGetPhysicalDeviceMemoryProperties =
            unsafe { transmute(load_inst("vkGetPhysicalDeviceMemoryProperties")?) };
        let get_qf_props: PfnGetPhysicalDeviceQueueFamilyProperties =
            unsafe { transmute(load_inst("vkGetPhysicalDeviceQueueFamilyProperties")?) };
        let enum_dev_ext: PfnEnumerateDeviceExtensionProperties =
            unsafe { transmute(load_inst("vkEnumerateDeviceExtensionProperties")?) };
        let create_device: PfnCreateDevice = unsafe { transmute(load_inst("vkCreateDevice")?) };
        let get_queue: PfnGetDeviceQueue = unsafe { transmute(load_inst("vkGetDeviceQueue")?) };

        let mut phys_count = 0u32;
        let rc = unsafe { enum_phys(instance, &mut phys_count, ptr::null_mut()) };
        if rc != VK_SUCCESS || phys_count == 0 {
            unsafe {
                destroy_instance(instance, ptr::null());
                dlclose(lib_handle);
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no Vulkan physical devices available",
            ));
        }
        let mut phys_devs = vec![ptr::null_mut(); phys_count as usize];
        let rc = unsafe { enum_phys(instance, &mut phys_count, phys_devs.as_mut_ptr()) };
        if rc != VK_SUCCESS {
            unsafe {
                destroy_instance(instance, ptr::null());
                dlclose(lib_handle);
            }
            return Err(io::Error::other(format!(
                "vkEnumeratePhysicalDevices failed ({rc})"
            )));
        }
        // Prefer hardware discrete/integrated GPUs over CPU software devices (llvmpipe).
        let mut best_phys = phys_devs[0];
        let mut best_props: VkPhysicalDeviceProperties = unsafe { zeroed() };
        let mut best_rank = u8::MAX;
        for &cand in &phys_devs {
            let mut p: VkPhysicalDeviceProperties = unsafe { zeroed() };
            unsafe { get_phys_props(cand, &mut p) };
            let rank = match p.device_type {
                2 => 0, // VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU
                1 => 1, // VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU
                3 => 2, // VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU
                0 => 3, // VK_PHYSICAL_DEVICE_TYPE_OTHER
                _ => 4, // VK_PHYSICAL_DEVICE_TYPE_CPU
            };
            if rank < best_rank {
                best_rank = rank;
                best_phys = cand;
                best_props = p;
            }
        }
        let phys = best_phys;
        let props = best_props;
        let device_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        let mut mem_props: VkPhysicalDeviceMemoryProperties = unsafe { zeroed() };
        unsafe { get_mem_props(phys, &mut mem_props) };

        let mut qf_count = 0u32;
        unsafe { get_qf_props(phys, &mut qf_count, ptr::null_mut()) };
        let mut qfs = vec![
            VkQueueFamilyProperties {
                queue_flags: 0,
                queue_count: 0,
                timestamp_valid_bits: 0,
                min_image_transfer_granularity: [0; 3],
            };
            qf_count as usize
        ];
        unsafe { get_qf_props(phys, &mut qf_count, qfs.as_mut_ptr()) };
        let queue_family_index = qfs
            .iter()
            .position(|q| (q.queue_flags & (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_TRANSFER_BIT)) != 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no graphics/transfer queue"))?
            as u32;

        // Probe available device extensions for DMA-BUF import, modifiers, and timeline semaphores.
        let mut ext_count = 0u32;
        let _ = unsafe { enum_dev_ext(phys, ptr::null(), &mut ext_count, ptr::null_mut()) };
        let mut exts: Vec<VkExtensionProperties> = (0..ext_count)
            .map(|_| unsafe { zeroed() })
            .collect();
        if ext_count > 0 {
            let _ = unsafe { enum_dev_ext(phys, ptr::null(), &mut ext_count, exts.as_mut_ptr()) };
        }
        let has_ext = |target: &str| -> bool {
            exts.iter().any(|e| {
                let s = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                s.to_str().is_ok_and(|n| n == target)
            })
        };

        let supports_dmabuf_import =
            has_ext("VK_KHR_external_memory_fd") && has_ext("VK_EXT_external_memory_dma_buf");
        let supports_drm_modifiers =
            supports_dmabuf_import && has_ext("VK_EXT_image_drm_format_modifier");
        let supports_timeline_semaphores =
            props.api_version >= VK_API_VERSION_1_2 || has_ext("VK_KHR_timeline_semaphore");

        let mut supported_bgra8_modifiers = Vec::new();
        let mut supported_bgra8_dst_modifiers = Vec::new();
        let mut supported_xrgb2101010_dst_modifiers = Vec::new();
        if supports_drm_modifiers {
            if let Ok(raw_fp2) = load_inst("vkGetPhysicalDeviceFormatProperties2") {
                let get_fmt_props2: PfnGetPhysicalDeviceFormatProperties2 =
                    unsafe { transmute(raw_fp2) };
                let query_mods = |vk_fmt: i32| -> Vec<VkDrmFormatModifierPropertiesEXT> {
                    let mut list = VkDrmFormatModifierPropertiesListEXT {
                        s_type: VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
                        p_next: ptr::null_mut(),
                        drm_format_modifier_count: 0,
                        p_drm_format_modifier_properties: ptr::null_mut(),
                    };
                    let mut fp2 = VkFormatProperties2 {
                        s_type: VK_STRUCTURE_TYPE_FORMAT_PROPERTIES_2,
                        p_next: (&mut list as *mut VkDrmFormatModifierPropertiesListEXT)
                            .cast::<c_void>(),
                        format_properties: VkFormatProperties::default(),
                    };
                    unsafe { get_fmt_props2(phys, vk_fmt, &mut fp2) };
                    if list.drm_format_modifier_count == 0 {
                        return Vec::new();
                    }
                    let mut mods = vec![
                        VkDrmFormatModifierPropertiesEXT::default();
                        list.drm_format_modifier_count as usize
                    ];
                    list.p_drm_format_modifier_properties = mods.as_mut_ptr();
                    fp2.p_next = (&mut list as *mut VkDrmFormatModifierPropertiesListEXT)
                        .cast::<c_void>();
                    unsafe { get_fmt_props2(phys, vk_fmt, &mut fp2) };
                    mods
                };
                for m in query_mods(VK_FORMAT_B8G8R8A8_UNORM) {
                    if m.drm_format_modifier_plane_count == 1
                        && m.drm_format_modifier != modifier::INVALID
                    {
                        let f = m.drm_format_modifier_tiling_features;
                        if (f
                            & (VK_FORMAT_FEATURE_TRANSFER_SRC_BIT
                                | VK_FORMAT_FEATURE_BLIT_SRC_BIT))
                            == (VK_FORMAT_FEATURE_TRANSFER_SRC_BIT
                                | VK_FORMAT_FEATURE_BLIT_SRC_BIT)
                        {
                            supported_bgra8_modifiers.push(m.drm_format_modifier);
                        }
                        if (f
                            & (VK_FORMAT_FEATURE_TRANSFER_DST_BIT
                                | VK_FORMAT_FEATURE_BLIT_DST_BIT))
                            == (VK_FORMAT_FEATURE_TRANSFER_DST_BIT
                                | VK_FORMAT_FEATURE_BLIT_DST_BIT)
                        {
                            supported_bgra8_dst_modifiers.push(m.drm_format_modifier);
                        }
                    }
                }
                for m in query_mods(VK_FORMAT_A2R10G10B10_UNORM_PACK32) {
                    if m.drm_format_modifier_plane_count == 1
                        && m.drm_format_modifier != modifier::INVALID
                    {
                        let f = m.drm_format_modifier_tiling_features;
                        if (f
                            & (VK_FORMAT_FEATURE_TRANSFER_DST_BIT
                                | VK_FORMAT_FEATURE_BLIT_DST_BIT))
                            == (VK_FORMAT_FEATURE_TRANSFER_DST_BIT
                                | VK_FORMAT_FEATURE_BLIT_DST_BIT)
                        {
                            supported_xrgb2101010_dst_modifiers.push(m.drm_format_modifier);
                        }
                    }
                }
                supported_bgra8_modifiers.sort_by_key(|&m| (u8::from(m == modifier::LINEAR), m));
                supported_bgra8_modifiers.dedup();
                supported_bgra8_dst_modifiers
                    .sort_by_key(|&m| (u8::from(m == modifier::LINEAR), m));
                supported_bgra8_dst_modifiers.dedup();
                supported_xrgb2101010_dst_modifiers
                    .sort_by_key(|&m| (u8::from(m == modifier::LINEAR), m));
                supported_xrgb2101010_dst_modifiers.dedup();
            }
        }
        if !supported_bgra8_modifiers.contains(&modifier::LINEAR) {
            supported_bgra8_modifiers.push(modifier::LINEAR);
        }
        if !supported_bgra8_dst_modifiers.contains(&modifier::LINEAR) {
            supported_bgra8_dst_modifiers.push(modifier::LINEAR);
        }

        let mut enabled_ext_cstrs: Vec<CString> = Vec::new();
        if supports_dmabuf_import {
            enabled_ext_cstrs.push(CString::new("VK_KHR_external_memory_fd").unwrap());
            enabled_ext_cstrs.push(CString::new("VK_EXT_external_memory_dma_buf").unwrap());
        }
        if supports_drm_modifiers {
            enabled_ext_cstrs.push(CString::new("VK_EXT_image_drm_format_modifier").unwrap());
        }
        let enabled_ext_ptrs: Vec<*const c_char> =
            enabled_ext_cstrs.iter().map(|c| c.as_ptr()).collect();

        let prio = 1.0f32;
        let q_ci = VkDeviceQueueCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            queue_family_index,
            queue_count: 1,
            p_queue_priorities: &prio,
        };
        let dev_ci = VkDeviceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            queue_create_info_count: 1,
            p_queue_create_infos: &q_ci,
            enabled_layer_count: 0,
            pp_enabled_layer_names: ptr::null(),
            enabled_extension_count: enabled_ext_ptrs.len() as u32,
            pp_enabled_extension_names: enabled_ext_ptrs.as_ptr(),
            p_enabled_features: ptr::null(),
        };

        let mut device: VkDevice = ptr::null_mut();
        let rc = unsafe { create_device(phys, &dev_ci, ptr::null(), &mut device) };
        if rc != VK_SUCCESS || device.is_null() {
            unsafe {
                destroy_instance(instance, ptr::null());
                dlclose(lib_handle);
            }
            return Err(io::Error::other(format!("vkCreateDevice failed ({rc})")));
        }

        let mut queue: VkQueue = ptr::null_mut();
        unsafe { get_queue(device, queue_family_index, 0, &mut queue) };

        let get_dev_proc: Option<PfnGetDeviceProcAddr> = load_inst("vkGetDeviceProcAddr")
            .ok()
            .map(|p| unsafe { transmute(p) });
        let load_dev = |name: &str| -> Option<unsafe extern "C" fn()> {
            let cname = CString::new(name).ok()?;
            if let Some(gdpa) = get_dev_proc {
                if let Some(f) = unsafe { gdpa(device, cname.as_ptr()) } {
                    return Some(f);
                }
            }
            load_inst(name).ok()
        };

        let fns = VkFns {
            destroy_instance,
            destroy_device: unsafe { transmute(load_inst("vkDestroyDevice")?) },
            create_cmd_pool: unsafe { transmute(load_inst("vkCreateCommandPool")?) },
            destroy_cmd_pool: unsafe { transmute(load_inst("vkDestroyCommandPool")?) },
            alloc_cmd_bufs: unsafe { transmute(load_inst("vkAllocateCommandBuffers")?) },
            free_cmd_bufs: unsafe { transmute(load_inst("vkFreeCommandBuffers")?) },
            begin_cmd: unsafe { transmute(load_inst("vkBeginCommandBuffer")?) },
            end_cmd: unsafe { transmute(load_inst("vkEndCommandBuffer")?) },
            queue_submit: unsafe { transmute(load_inst("vkQueueSubmit")?) },
            queue_wait_idle: unsafe { transmute(load_inst("vkQueueWaitIdle")?) },
            create_buffer: unsafe { transmute(load_inst("vkCreateBuffer")?) },
            destroy_buffer: unsafe { transmute(load_inst("vkDestroyBuffer")?) },
            get_buf_mem_req: unsafe { transmute(load_inst("vkGetBufferMemoryRequirements")?) },
            bind_buf_mem: unsafe { transmute(load_inst("vkBindBufferMemory")?) },
            create_image: unsafe { transmute(load_inst("vkCreateImage")?) },
            destroy_image: unsafe { transmute(load_inst("vkDestroyImage")?) },
            get_img_mem_req: unsafe { transmute(load_inst("vkGetImageMemoryRequirements")?) },
            bind_img_mem: unsafe { transmute(load_inst("vkBindImageMemory")?) },
            alloc_mem: unsafe { transmute(load_inst("vkAllocateMemory")?) },
            free_mem: unsafe { transmute(load_inst("vkFreeMemory")?) },
            map_mem: unsafe { transmute(load_inst("vkMapMemory")?) },
            unmap_mem: unsafe { transmute(load_inst("vkUnmapMemory")?) },
            cmd_barrier: unsafe { transmute(load_inst("vkCmdPipelineBarrier")?) },
            cmd_clear_color: unsafe { transmute(load_inst("vkCmdClearColorImage")?) },
            cmd_copy_buf_to_img: unsafe { transmute(load_inst("vkCmdCopyBufferToImage")?) },
            cmd_copy_img_to_buf: unsafe { transmute(load_inst("vkCmdCopyImageToBuffer")?) },
            cmd_blit_img: unsafe { transmute(load_inst("vkCmdBlitImage")?) },
            get_img_subresource_layout: unsafe {
                transmute(load_inst("vkGetImageSubresourceLayout")?)
            },
            get_memory_fd: load_dev("vkGetMemoryFdKHR").map(|f| unsafe { transmute(f) }),
            get_img_drm_modifier: load_dev("vkGetImageDrmFormatModifierPropertiesEXT")
                .map(|f| unsafe { transmute(f) }),
            create_img_view: unsafe { transmute(load_inst("vkCreateImageView")?) },
            destroy_img_view: unsafe { transmute(load_inst("vkDestroyImageView")?) },
            create_sampler: unsafe { transmute(load_inst("vkCreateSampler")?) },
            destroy_sampler: unsafe { transmute(load_inst("vkDestroySampler")?) },
            create_shader_mod: unsafe { transmute(load_inst("vkCreateShaderModule")?) },
            destroy_shader_mod: unsafe { transmute(load_inst("vkDestroyShaderModule")?) },
            create_dsl: unsafe { transmute(load_inst("vkCreateDescriptorSetLayout")?) },
            destroy_dsl: unsafe { transmute(load_inst("vkDestroyDescriptorSetLayout")?) },
            create_pipe_layout: unsafe { transmute(load_inst("vkCreatePipelineLayout")?) },
            destroy_pipe_layout: unsafe { transmute(load_inst("vkDestroyPipelineLayout")?) },
            create_compute_pipes: unsafe { transmute(load_inst("vkCreateComputePipelines")?) },
            destroy_pipe: unsafe { transmute(load_inst("vkDestroyPipeline")?) },
            create_desc_pool: unsafe { transmute(load_inst("vkCreateDescriptorPool")?) },
            destroy_desc_pool: unsafe { transmute(load_inst("vkDestroyDescriptorPool")?) },
            alloc_desc_sets: unsafe { transmute(load_inst("vkAllocateDescriptorSets")?) },
            update_desc_sets: unsafe { transmute(load_inst("vkUpdateDescriptorSets")?) },
            cmd_bind_pipe: unsafe { transmute(load_inst("vkCmdBindPipeline")?) },
            cmd_bind_desc_sets: unsafe { transmute(load_inst("vkCmdBindDescriptorSets")?) },
            cmd_push_consts: unsafe { transmute(load_inst("vkCmdPushConstants")?) },
            cmd_dispatch: unsafe { transmute(load_inst("vkCmdDispatch")?) },
        };

        let pool_ci = VkCommandPoolCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
            p_next: ptr::null(),
            flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
            queue_family_index,
        };
        let mut cmd_pool: VkCommandPool = 0;
        let rc = unsafe { (fns.create_cmd_pool)(device, &pool_ci, ptr::null(), &mut cmd_pool) };
        if rc != VK_SUCCESS {
            unsafe {
                (fns.destroy_device)(device, ptr::null());
                (fns.destroy_instance)(instance, ptr::null());
                dlclose(lib_handle);
            }
            return Err(io::Error::other(format!(
                "vkCreateCommandPool failed ({rc})"
            )));
        }

        Ok(Self {
            lib_handle,
            instance,
            device,
            queue,
            cmd_pool,
            mem_props,
            fns,
            readback_buf: 0,
            readback_mem: 0,
            readback_cap: 0,
            readback_ptr: ptr::null_mut(),
            readback_cmd: ptr::null_mut(),
            info: VulkanDeviceInfo {
                device_name,
                vendor_id: props.vendor_id,
                device_id: props.device_id,
                supports_dmabuf_import,
                supports_drm_modifiers,
                supports_timeline_semaphores,
                supported_bgra8_modifiers,
                supported_bgra8_dst_modifiers,
                supported_xrgb2101010_dst_modifiers,
            },
        })
    }

    fn find_memory_type(&self, type_bits: u32, req_flags: u32) -> io::Result<u32> {
        for i in 0..self.mem_props.memory_type_count {
            if (type_bits & (1u32 << i)) != 0
                && (self.mem_props.memory_types[i as usize].property_flags & req_flags)
                    == req_flags
            {
                return Ok(i);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no matching Vulkan memory type",
        ))
    }

    /// Imports an external DMA-BUF fd into a Vulkan `VkImage` using explicit or implicit DRM format modifiers.
    pub fn import_dmabuf_image(
        &self,
        desc: &DmaBufDesc,
        dmabuf_fd: OwnedFd,
    ) -> io::Result<(VkImage, VkDeviceMemory)> {
        if !self.info.supports_dmabuf_import {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "device lacks VK_EXT_external_memory_dma_buf",
            ));
        }
        let use_explicit_mod = desc.modifier != modifier::INVALID && self.info.supports_drm_modifiers;
        if desc.modifier != modifier::INVALID && !self.info.supports_drm_modifiers {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "device lacks VK_EXT_image_drm_format_modifier",
            ));
        }
        let vk_fmt = fourcc_to_vk_format(desc.fourcc).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported DMA-BUF fourcc for Vulkan import",
            )
        })?;
        // Vulkan spec VUID-VkImageDrmFormatModifierExplicitCreateInfoEXT-size-02267:
        // pPlaneLayouts[i].size must be 0.
        let layouts: Vec<VkSubresourceLayout> = desc
            .planes
            .iter()
            .map(|p| VkSubresourceLayout {
                offset: p.offset,
                size: 0,
                row_pitch: u64::from(p.stride),
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();
        let mod_info = VkImageDrmFormatModifierExplicitCreateInfoEXT {
            s_type: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            p_next: ptr::null(),
            drm_format_modifier: desc.modifier,
            drm_format_modifier_plane_count: layouts.len() as u32,
            p_plane_layouts: layouts.as_ptr(),
        };
        let ext_info = VkExternalMemoryImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
            p_next: if use_explicit_mod {
                (&mod_info as *const VkImageDrmFormatModifierExplicitCreateInfoEXT).cast::<c_void>()
            } else {
                ptr::null()
            },
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let img_ci = VkImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            p_next: (&ext_info as *const VkExternalMemoryImageCreateInfo).cast::<c_void>(),
            flags: 0,
            image_type: VK_IMAGE_TYPE_2D,
            format: vk_fmt,
            extent: VkExtent3D {
                width: desc.width,
                height: desc.height,
                depth: 1,
            },
            mip_levels: 1,
            array_layers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: if use_explicit_mod {
                VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT
            } else {
                VK_IMAGE_TILING_OPTIMAL
            },
            usage: VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
            initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
        };
        let mut image: VkImage = 0;
        let mut rc = unsafe { (self.fns.create_image)(self.device, &img_ci, ptr::null(), &mut image) };
        if rc != VK_SUCCESS {
            let mut fallback_ci = img_ci;
            fallback_ci.usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
            rc = unsafe { (self.fns.create_image)(self.device, &fallback_ci, ptr::null(), &mut image) };
        }
        if rc != VK_SUCCESS {
            return Err(io::Error::other(format!("vkCreateImage(dmabuf) failed ({rc})")));
        }

        let mut req: VkMemoryRequirements = unsafe { zeroed() };
        unsafe { (self.fns.get_img_mem_req)(self.device, image, &mut req) };
        let mem_idx = match self.find_memory_type(req.memory_type_bits, 0) {
            Ok(i) => i,
            Err(e) => {
                unsafe { (self.fns.destroy_image)(self.device, image, ptr::null()) };
                return Err(e);
            }
        };

        // Vulkan takes ownership of the fd only if vkAllocateMemory returns VK_SUCCESS.
        let raw_fd = dmabuf_fd.into_raw_fd();
        let import_info = VkImportMemoryFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
            p_next: ptr::null(),
            handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
            fd: raw_fd,
        };
        let dedicated_info = VkMemoryDedicatedAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            p_next: (&import_info as *const VkImportMemoryFdInfoKHR).cast::<c_void>(),
            image,
            buffer: 0,
        };
        let alloc_info = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&dedicated_info as *const VkMemoryDedicatedAllocateInfo).cast::<c_void>(),
            allocation_size: req.size,
            memory_type_index: mem_idx,
        };
        let mut mem: VkDeviceMemory = 0;
        let rc = unsafe { (self.fns.alloc_mem)(self.device, &alloc_info, ptr::null(), &mut mem) };
        if rc != VK_SUCCESS {
            unsafe {
                let _ = OwnedFd::from_raw_fd(raw_fd);
                (self.fns.destroy_image)(self.device, image, ptr::null());
            }
            return Err(io::Error::other(format!(
                "vkAllocateMemory(dmabuf) failed ({rc})"
            )));
        }
        let rc = unsafe { (self.fns.bind_img_mem)(self.device, image, mem, 0) };
        if rc != VK_SUCCESS {
            unsafe {
                (self.fns.free_mem)(self.device, mem, ptr::null());
                (self.fns.destroy_image)(self.device, image, ptr::null());
            }
            return Err(io::Error::other(format!("vkBindImageMemory failed ({rc})")));
        }
        Ok((image, mem))
    }

    pub fn destroy_imported_image(&self, image: VkImage, mem: VkDeviceMemory) {
        unsafe {
            (self.fns.destroy_image)(self.device, image, ptr::null());
            (self.fns.free_mem)(self.device, mem, ptr::null());
        }
    }

    fn ensure_readback_resources(&mut self, needed_bytes: usize) -> io::Result<()> {
        if self.readback_cmd.is_null() {
            let alloc_ci = VkCommandBufferAllocateInfo {
                s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
                p_next: ptr::null(),
                command_pool: self.cmd_pool,
                level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
                command_buffer_count: 1,
            };
            let mut cmd: VkCommandBuffer = ptr::null_mut();
            let rc = unsafe { (self.fns.alloc_cmd_bufs)(self.device, &alloc_ci, &mut cmd) };
            if rc != VK_SUCCESS {
                return Err(io::Error::other(format!(
                    "vkAllocateCommandBuffers failed ({rc})"
                )));
            }
            self.readback_cmd = cmd;
        }
        if needed_bytes <= self.readback_cap && !self.readback_ptr.is_null() {
            return Ok(());
        }
        if self.readback_mem != 0 {
            unsafe {
                if !self.readback_ptr.is_null() {
                    (self.fns.unmap_mem)(self.device, self.readback_mem);
                }
                (self.fns.destroy_buffer)(self.device, self.readback_buf, ptr::null());
                (self.fns.free_mem)(self.device, self.readback_mem, ptr::null());
            }
            self.readback_buf = 0;
            self.readback_mem = 0;
            self.readback_cap = 0;
            self.readback_ptr = ptr::null_mut();
        }
        let alloc_bytes = needed_bytes.next_power_of_two().max(4 * 1024 * 1024);
        // Prefer HOST_CACHED system RAM for GPU->CPU DMA-BUF readback; uncached WC memory on
        // NVIDIA/AMD is 10x-30x slower for CPU reads.
        let (buf, mem) =
            self.create_host_readback_buffer(alloc_bytes as u64, VK_BUFFER_USAGE_TRANSFER_DST_BIT)?;
        let mut mapped: *mut c_void = ptr::null_mut();
        let rc = unsafe { (self.fns.map_mem)(self.device, mem, 0, alloc_bytes as u64, 0, &mut mapped) };
        if rc != VK_SUCCESS || mapped.is_null() {
            unsafe {
                (self.fns.destroy_buffer)(self.device, buf, ptr::null());
                (self.fns.free_mem)(self.device, mem, ptr::null());
            }
            return Err(io::Error::other(format!("vkMapMemory(readback) failed ({rc})")));
        }
        self.readback_buf = buf;
        self.readback_mem = mem;
        self.readback_cap = alloc_bytes;
        self.readback_ptr = mapped.cast::<u8>();
        Ok(())
    }

    /// Imports a GPU DMA-BUF (linear, tiled, or DCC compressed), detiles via GPU copy into a
    /// persistent host-visible staging buffer, and copies ARGB8888 pixels into `dst`.
    /// When `damage` (`(x, y, width, height)`) is provided and `dst` already holds the previous
    /// frame of matching dimensions, only that damaged sub-rectangle is copied over PCIe.
    /// Returns whether all copied pixels are opaque.
    pub fn readback_dmabuf_to_argb8888(
        &mut self,
        desc: &DmaBufDesc,
        dmabuf_fd: OwnedFd,
        force_opaque: bool,
        damage: Option<(u32, u32, u32, u32)>,
        dst: &mut Vec<u32>,
    ) -> io::Result<bool> {
        let full_w = desc.width as usize;
        let full_h = desc.height as usize;
        let pixel_count = full_w.saturating_mul(full_h);
        if pixel_count == 0 {
            return Ok(true);
        }
        let (rx, ry, rw, rh, partial) = match damage {
            Some((x, y, w, h)) if dst.len() == pixel_count => {
                let x0 = x.min(desc.width);
                let y0 = y.min(desc.height);
                let x1 = x.saturating_add(w).min(desc.width);
                let y1 = y.saturating_add(h).min(desc.height);
                if x1 <= x0 || y1 <= y0 {
                    return Ok(true);
                }
                let rw = x1 - x0;
                let rh = y1 - y0;
                let is_partial = x0 != 0 || y0 != 0 || rw != desc.width || rh != desc.height;
                (x0, y0, rw, rh, is_partial)
            }
            _ => (0, 0, desc.width, desc.height, false),
        };
        let copy_pixels = (rw as usize).saturating_mul(rh as usize);
        let byte_len = copy_pixels.saturating_mul(4);
        if byte_len == 0 {
            return Ok(true);
        }
        self.ensure_readback_resources(byte_len)?;
        // Short safety wait for kernel dma_resv implicit write fences (normal path already defers
        // unready DMA-BUFs non-blockingly via `dmabuf_is_ready` before reaching readback).
        let mut pfd = PollFd {
            fd: dmabuf_fd.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        unsafe {
            let _ = poll(&mut pfd, 1, 4);
        }
        let (img, img_mem) = self.import_dmabuf_image(desc, dmabuf_fd)?;

        let begin_ci = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            p_inheritance_info: ptr::null(),
        };
        let range = VkImageSubresourceRange {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let copy = VkBufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: VkImageSubresourceLayers {
                aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            image_offset: VkOffset3D {
                x: rx as i32,
                y: ry as i32,
                z: 0,
            },
            image_extent: VkExtent3D {
                width: rw,
                height: rh,
                depth: 1,
            },
        };

        let submit_res = unsafe {
            let cmd = self.readback_cmd;
            (self.fns.begin_cmd)(cmd, &begin_ci);
            self.transition_image(
                cmd,
                img,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                0,
                VK_ACCESS_TRANSFER_READ_BIT,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                range,
            );
            (self.fns.cmd_copy_img_to_buf)(
                cmd,
                img,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                self.readback_buf,
                1,
                &copy,
            );
            let mem_barrier = VkMemoryBarrier {
                s_type: VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                p_next: ptr::null(),
                src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                dst_access_mask: VK_ACCESS_HOST_READ_BIT,
            };
            (self.fns.cmd_barrier)(
                cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_HOST_BIT,
                0,
                1,
                (&mem_barrier as *const VkMemoryBarrier).cast::<c_void>(),
                0,
                ptr::null(),
                0,
                ptr::null(),
            );
            (self.fns.end_cmd)(cmd);

            let submit = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: ptr::null(),
                p_wait_dst_stage_mask: ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &cmd,
                signal_semaphore_count: 0,
                p_signal_semaphores: ptr::null(),
            };
            let rc = (self.fns.queue_submit)(self.queue, 1, &submit, 0);
            if rc != VK_SUCCESS {
                Err(io::Error::other(format!("vkQueueSubmit(dmabuf) failed ({rc})")))
            } else {
                let _ = (self.fns.queue_wait_idle)(self.queue);
                Ok(())
            }
        };

        self.destroy_imported_image(img, img_mem);
        submit_res?;

        if dst.len() != pixel_count {
            dst.resize(pixel_count, 0);
        }
        let swap_rb = matches!(desc.fourcc, fourcc::ABGR8888 | fourcc::XBGR8888);
        let mut all_opaque = true;

        if !partial {
            if force_opaque && !swap_rb {
                unsafe {
                    ptr::copy_nonoverlapping(
                        self.readback_ptr,
                        dst.as_mut_ptr().cast::<u8>(),
                        byte_len,
                    );
                }
            } else if swap_rb {
                let src = unsafe { std::slice::from_raw_parts(self.readback_ptr, byte_len) };
                if force_opaque {
                    for (d, ch) in dst.iter_mut().zip(src.chunks_exact(4)) {
                        *d = u32::from_le_bytes([ch[2], ch[1], ch[0], 0xFF]);
                    }
                } else {
                    let mut alpha_and = 0xFF00_0000u32;
                    for (d, ch) in dst.iter_mut().zip(src.chunks_exact(4)) {
                        let px = u32::from_le_bytes([ch[2], ch[1], ch[0], ch[3]]);
                        alpha_and &= px;
                        *d = px;
                    }
                    if (alpha_and & 0xFF00_0000) != 0xFF00_0000 {
                        all_opaque = false;
                    }
                }
            } else {
                unsafe {
                    ptr::copy_nonoverlapping(
                        self.readback_ptr,
                        dst.as_mut_ptr().cast::<u8>(),
                        byte_len,
                    );
                }
                let chunks = dst.chunks_exact(8);
                let rem = chunks.remainder();
                for c in chunks {
                    let a = c[0] & c[1] & c[2] & c[3] & c[4] & c[5] & c[6] & c[7];
                    if (a & 0xFF00_0000) != 0xFF00_0000 {
                        all_opaque = false;
                        break;
                    }
                }
                if all_opaque {
                    for &px in rem {
                        if (px & 0xFF00_0000) != 0xFF00_0000 {
                            all_opaque = false;
                            break;
                        }
                    }
                }
            }
        } else {
            let rw_us = rw as usize;
            let rh_us = rh as usize;
            let rx_us = rx as usize;
            let ry_us = ry as usize;
            let row_bytes = rw_us * 4;
            let src = unsafe { std::slice::from_raw_parts(self.readback_ptr, byte_len) };
            for y in 0..rh_us {
                let s_off = y * row_bytes;
                let d_off = (ry_us + y) * full_w + rx_us;
                let d_row = &mut dst[d_off..d_off + rw_us];
                if !swap_rb {
                    unsafe {
                        ptr::copy_nonoverlapping(
                            self.readback_ptr.add(s_off),
                            d_row.as_mut_ptr().cast::<u8>(),
                            row_bytes,
                        );
                    }
                    if !force_opaque && all_opaque {
                        for &px in d_row.iter() {
                            if (px & 0xFF00_0000) != 0xFF00_0000 {
                                all_opaque = false;
                                break;
                            }
                        }
                    }
                } else {
                    let s_row = &src[s_off..s_off + row_bytes];
                    if force_opaque {
                        for (d, ch) in d_row.iter_mut().zip(s_row.chunks_exact(4)) {
                            *d = u32::from_le_bytes([ch[2], ch[1], ch[0], 0xFF]);
                        }
                    } else {
                        let mut alpha_and = 0xFF00_0000u32;
                        for (d, ch) in d_row.iter_mut().zip(s_row.chunks_exact(4)) {
                            let px = u32::from_le_bytes([ch[2], ch[1], ch[0], ch[3]]);
                            alpha_and &= px;
                            *d = px;
                        }
                        if (alpha_and & 0xFF00_0000) != 0xFF00_0000 {
                            all_opaque = false;
                        }
                    }
                }
            }
        }
        Ok(force_opaque || all_opaque)
    }

    /// Executes real GPU clear + hardware `vkCmdBlitImage` composition across layers on Vulkan.
    pub fn composite_layers_gpu(
        &self,
        width: u32,
        height: u32,
        clear_argb: u32,
        layers: &[VulkanLayer<'_>],
        dst_argb: &mut [u32],
    ) -> io::Result<()> {
        let out_bytes = (width as usize) * (height as usize) * 4;
        if dst_argb.len() != (width as usize) * (height as usize) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "output buffer length mismatch",
            ));
        }

        let (dst_img, dst_mem) = self.create_2d_image(
            width,
            height,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        )?;
        let (readback_buf, readback_mem) =
            self.create_host_buffer(out_bytes as u64, VK_BUFFER_USAGE_TRANSFER_DST_BIT)?;

        let mut layer_resources: Vec<(VkBuffer, VkDeviceMemory, VkImage, VkDeviceMemory)> =
            Vec::with_capacity(layers.len());
        for l in layers {
            let lbytes = (l.src_w as usize) * (l.src_h as usize) * 4;
            let (sbuf, smem) =
                self.create_host_buffer(lbytes as u64, VK_BUFFER_USAGE_TRANSFER_SRC_BIT)?;
            self.upload_u32(smem, l.pixels)?;
            let (simg, simg_mem) = self.create_2d_image(
                l.src_w,
                l.src_h,
                VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
            )?;
            layer_resources.push((sbuf, smem, simg, simg_mem));
        }

        let alloc_ci = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: ptr::null(),
            command_pool: self.cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let mut cmd: VkCommandBuffer = ptr::null_mut();
        let rc = unsafe { (self.fns.alloc_cmd_bufs)(self.device, &alloc_ci, &mut cmd) };
        if rc != VK_SUCCESS {
            self.cleanup_composite(dst_img, dst_mem, readback_buf, readback_mem, &layer_resources);
            return Err(io::Error::other(format!(
                "vkAllocateCommandBuffers failed ({rc})"
            )));
        }

        let begin_ci = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            p_inheritance_info: ptr::null(),
        };
        let range = VkImageSubresourceRange {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let sub_layers = VkImageSubresourceLayers {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };

        unsafe {
            (self.fns.begin_cmd)(cmd, &begin_ci);
            // Transition target image -> TRANSFER_DST and clear.
            self.transition_image(
                cmd,
                dst_img,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                0,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                range,
            );
            let clear = VkClearColorValue {
                float32: [
                    ((clear_argb >> 16) & 0xFF) as f32 / 255.0,
                    ((clear_argb >> 8) & 0xFF) as f32 / 255.0,
                    (clear_argb & 0xFF) as f32 / 255.0,
                    ((clear_argb >> 24) & 0xFF) as f32 / 255.0,
                ],
            };
            (self.fns.cmd_clear_color)(
                cmd,
                dst_img,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                &clear,
                1,
                &range,
            );

            // Upload & hardware-blit each layer into dst_img.
            for (l, &(sbuf, _, simg, _)) in layers.iter().zip(layer_resources.iter()) {
                self.transition_image(
                    cmd,
                    simg,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    0,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                let copy = VkBufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: sub_layers,
                    image_offset: VkOffset3D { x: 0, y: 0, z: 0 },
                    image_extent: VkExtent3D {
                        width: l.src_w,
                        height: l.src_h,
                        depth: 1,
                    },
                };
                (self.fns.cmd_copy_buf_to_img)(
                    cmd,
                    sbuf,
                    simg,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &copy,
                );
                self.transition_image(
                    cmd,
                    simg,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_ACCESS_TRANSFER_READ_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                let x0 = l.dst_x.clamp(0, width as i32);
                let y0 = l.dst_y.clamp(0, height as i32);
                let x1 = l.dst_x.saturating_add(l.dst_w as i32).clamp(0, width as i32);
                let y1 = l.dst_y.saturating_add(l.dst_h as i32).clamp(0, height as i32);
                if x1 > x0 && y1 > y0 {
                    let blit = VkImageBlit {
                        src_subresource: sub_layers,
                        src_offsets: [
                            VkOffset3D { x: 0, y: 0, z: 0 },
                            VkOffset3D {
                                x: l.src_w as i32,
                                y: l.src_h as i32,
                                z: 1,
                            },
                        ],
                        dst_subresource: sub_layers,
                        dst_offsets: [
                            VkOffset3D { x: x0, y: y0, z: 0 },
                            VkOffset3D { x: x1, y: y1, z: 1 },
                        ],
                    };
                    (self.fns.cmd_blit_img)(
                        cmd,
                        simg,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        dst_img,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        1,
                        &blit,
                        VK_FILTER_NEAREST,
                    );
                }
            }

            // Readback composited target image into host-visible staging buffer.
            self.transition_image(
                cmd,
                dst_img,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_ACCESS_TRANSFER_READ_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                range,
            );
            let rb_copy = VkBufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: sub_layers,
                image_offset: VkOffset3D { x: 0, y: 0, z: 0 },
                image_extent: VkExtent3D {
                    width,
                    height,
                    depth: 1,
                },
            };
            (self.fns.cmd_copy_img_to_buf)(
                cmd,
                dst_img,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                readback_buf,
                1,
                &rb_copy,
            );
            (self.fns.end_cmd)(cmd);

            let submit = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: ptr::null(),
                p_wait_dst_stage_mask: ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &cmd,
                signal_semaphore_count: 0,
                p_signal_semaphores: ptr::null(),
            };
            let rc = (self.fns.queue_submit)(self.queue, 1, &submit, 0);
            if rc != VK_SUCCESS {
                (self.fns.free_cmd_bufs)(self.device, self.cmd_pool, 1, &cmd);
                self.cleanup_composite(
                    dst_img,
                    dst_mem,
                    readback_buf,
                    readback_mem,
                    &layer_resources,
                );
                return Err(io::Error::other(format!("vkQueueSubmit failed ({rc})")));
            }
            let _ = (self.fns.queue_wait_idle)(self.queue);
            (self.fns.free_cmd_bufs)(self.device, self.cmd_pool, 1, &cmd);
        }

        let res = self.download_u32(readback_mem, dst_argb);
        self.cleanup_composite(dst_img, dst_mem, readback_buf, readback_mem, &layer_resources);
        res
    }

    fn cleanup_composite(
        &self,
        dst_img: VkImage,
        dst_mem: VkDeviceMemory,
        rb_buf: VkBuffer,
        rb_mem: VkDeviceMemory,
        layers: &[(VkBuffer, VkDeviceMemory, VkImage, VkDeviceMemory)],
    ) {
        unsafe {
            for &(b, bm, i, im) in layers {
                (self.fns.destroy_image)(self.device, i, ptr::null());
                (self.fns.free_mem)(self.device, im, ptr::null());
                (self.fns.destroy_buffer)(self.device, b, ptr::null());
                (self.fns.free_mem)(self.device, bm, ptr::null());
            }
            (self.fns.destroy_buffer)(self.device, rb_buf, ptr::null());
            (self.fns.free_mem)(self.device, rb_mem, ptr::null());
            (self.fns.destroy_image)(self.device, dst_img, ptr::null());
            (self.fns.free_mem)(self.device, dst_mem, ptr::null());
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn transition_image(
        &self,
        cmd: VkCommandBuffer,
        image: VkImage,
        old_layout: i32,
        new_layout: i32,
        src_access: u32,
        dst_access: u32,
        src_stage: u32,
        dst_stage: u32,
        range: VkImageSubresourceRange,
    ) {
        let barrier = VkImageMemoryBarrier {
            s_type: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            p_next: ptr::null(),
            src_access_mask: src_access,
            dst_access_mask: dst_access,
            old_layout,
            new_layout,
            src_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
            dst_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
            image,
            subresource_range: range,
        };
        unsafe {
            (self.fns.cmd_barrier)(
                cmd,
                src_stage,
                dst_stage,
                0,
                0,
                ptr::null(),
                0,
                ptr::null(),
                1,
                &barrier,
            );
        }
    }

    fn create_host_readback_buffer(
        &self,
        size: u64,
        usage: u32,
    ) -> io::Result<(VkBuffer, VkDeviceMemory)> {
        self.create_host_buffer_with_flags(size, usage, true)
    }

    fn create_host_buffer(&self, size: u64, usage: u32) -> io::Result<(VkBuffer, VkDeviceMemory)> {
        self.create_host_buffer_with_flags(size, usage, false)
    }

    fn create_host_buffer_with_flags(
        &self,
        size: u64,
        usage: u32,
        prefer_cached: bool,
    ) -> io::Result<(VkBuffer, VkDeviceMemory)> {
        let ci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            size,
            usage,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
        };
        let mut buf: VkBuffer = 0;
        let rc = unsafe { (self.fns.create_buffer)(self.device, &ci, ptr::null(), &mut buf) };
        if rc != VK_SUCCESS {
            return Err(io::Error::other(format!("vkCreateBuffer failed ({rc})")));
        }
        let mut req: VkMemoryRequirements = unsafe { zeroed() };
        unsafe { (self.fns.get_buf_mem_req)(self.device, buf, &mut req) };
        let base_flags =
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
        let mem_idx = if prefer_cached {
            self.find_memory_type(
                req.memory_type_bits,
                base_flags | VK_MEMORY_PROPERTY_HOST_CACHED_BIT,
            )
            .or_else(|_| self.find_memory_type(req.memory_type_bits, base_flags))?
        } else {
            self.find_memory_type(req.memory_type_bits, base_flags)?
        };
        let alloc = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: ptr::null(),
            allocation_size: req.size,
            memory_type_index: mem_idx,
        };
        let mut mem: VkDeviceMemory = 0;
        let rc = unsafe { (self.fns.alloc_mem)(self.device, &alloc, ptr::null(), &mut mem) };
        if rc != VK_SUCCESS {
            unsafe { (self.fns.destroy_buffer)(self.device, buf, ptr::null()) };
            return Err(io::Error::other(format!("vkAllocateMemory failed ({rc})")));
        }
        let rc = unsafe { (self.fns.bind_buf_mem)(self.device, buf, mem, 0) };
        if rc != VK_SUCCESS {
            unsafe {
                (self.fns.free_mem)(self.device, mem, ptr::null());
                (self.fns.destroy_buffer)(self.device, buf, ptr::null());
            }
            return Err(io::Error::other(format!("vkBindBufferMemory failed ({rc})")));
        }
        Ok((buf, mem))
    }

    fn create_2d_image(&self, width: u32, height: u32, usage: u32) -> io::Result<(VkImage, VkDeviceMemory)> {
        self.create_2d_image_fmt(width, height, VK_FORMAT_B8G8R8A8_UNORM, usage)
    }

    fn create_2d_image_fmt(
        &self,
        width: u32,
        height: u32,
        format: i32,
        usage: u32,
    ) -> io::Result<(VkImage, VkDeviceMemory)> {
        let ci = VkImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            image_type: VK_IMAGE_TYPE_2D,
            format,
            extent: VkExtent3D {
                width,
                height,
                depth: 1,
            },
            mip_levels: 1,
            array_layers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: VK_IMAGE_TILING_OPTIMAL,
            usage,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
            initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
        };
        let mut img: VkImage = 0;
        let rc = unsafe { (self.fns.create_image)(self.device, &ci, ptr::null(), &mut img) };
        if rc != VK_SUCCESS {
            return Err(io::Error::other(format!("vkCreateImage failed ({rc})")));
        }
        let mut req: VkMemoryRequirements = unsafe { zeroed() };
        unsafe { (self.fns.get_img_mem_req)(self.device, img, &mut req) };
        let mem_idx = self
            .find_memory_type(req.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
            .or_else(|_| self.find_memory_type(req.memory_type_bits, 0))?;
        let alloc = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: ptr::null(),
            allocation_size: req.size,
            memory_type_index: mem_idx,
        };
        let mut mem: VkDeviceMemory = 0;
        let rc = unsafe { (self.fns.alloc_mem)(self.device, &alloc, ptr::null(), &mut mem) };
        if rc != VK_SUCCESS {
            unsafe { (self.fns.destroy_image)(self.device, img, ptr::null()) };
            return Err(io::Error::other(format!("vkAllocateMemory failed ({rc})")));
        }
        let rc = unsafe { (self.fns.bind_img_mem)(self.device, img, mem, 0) };
        if rc != VK_SUCCESS {
            unsafe {
                (self.fns.free_mem)(self.device, mem, ptr::null());
                (self.fns.destroy_image)(self.device, img, ptr::null());
            }
            return Err(io::Error::other(format!("vkBindImageMemory failed ({rc})")));
        }
        Ok((img, mem))
    }

    fn create_image_view(&self, image: VkImage, format: i32) -> io::Result<VkImageView> {
        let ci = VkImageViewCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            image,
            view_type: VK_IMAGE_VIEW_TYPE_2D,
            format,
            components: VkComponentMapping::default(),
            subresource_range: VkImageSubresourceRange {
                aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
        };
        let mut view: VkImageView = 0;
        let rc = unsafe { (self.fns.create_img_view)(self.device, &ci, ptr::null(), &mut view) };
        if rc != VK_SUCCESS || view == 0 {
            return Err(io::Error::other(format!("vkCreateImageView failed ({rc})")));
        }
        Ok(view)
    }

    fn create_sampler(&self, filter: i32) -> io::Result<VkSampler> {
        let ci = VkSamplerCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            mag_filter: filter,
            min_filter: filter,
            mipmap_mode: 0,
            address_mode_u: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            address_mode_v: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            address_mode_w: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            mip_lod_bias: 0.0,
            anisotropy_enable: 0,
            max_anisotropy: 1.0,
            compare_enable: 0,
            compare_op: 0,
            min_lod: 0.0,
            max_lod: 0.0,
            border_color: 0,
            unnormalized_coordinates: 0,
        };
        let mut sampler: VkSampler = 0;
        let rc = unsafe { (self.fns.create_sampler)(self.device, &ci, ptr::null(), &mut sampler) };
        if rc != VK_SUCCESS || sampler == 0 {
            return Err(io::Error::other(format!("vkCreateSampler failed ({rc})")));
        }
        Ok(sampler)
    }

    fn upload_u32(&self, mem: VkDeviceMemory, src: &[u32]) -> io::Result<()> {
        let byte_len = src.len() * 4;
        let mut mapped: *mut c_void = ptr::null_mut();
        let rc = unsafe { (self.fns.map_mem)(self.device, mem, 0, byte_len as u64, 0, &mut mapped) };
        if rc != VK_SUCCESS {
            return Err(io::Error::other(format!("vkMapMemory failed ({rc})")));
        }
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr().cast::<u8>(), mapped.cast::<u8>(), byte_len);
            (self.fns.unmap_mem)(self.device, mem);
        }
        Ok(())
    }

    fn download_u32(&self, mem: VkDeviceMemory, dst: &mut [u32]) -> io::Result<()> {
        let byte_len = dst.len() * 4;
        let mut mapped: *mut c_void = ptr::null_mut();
        let rc = unsafe { (self.fns.map_mem)(self.device, mem, 0, byte_len as u64, 0, &mut mapped) };
        if rc != VK_SUCCESS {
            return Err(io::Error::other(format!("vkMapMemory failed ({rc})")));
        }
        unsafe {
            ptr::copy_nonoverlapping(mapped.cast::<u8>(), dst.as_mut_ptr().cast::<u8>(), byte_len);
            (self.fns.unmap_mem)(self.device, mem);
        }
        Ok(())
    }

    /// Allocates a VRAM `VkImage` exportable as a Linux DMA-BUF fd for direct KMS scanout.
    pub fn create_exportable_dmabuf_image(
        &self,
        width: u32,
        height: u32,
        modifiers: &[u64],
    ) -> io::Result<ExportedGpuTarget> {
        self.create_exportable_dmabuf_image_fmt(
            width,
            height,
            VK_FORMAT_B8G8R8A8_UNORM,
            fourcc::XRGB8888,
            modifiers,
        )
    }

    /// Allocates a VRAM `VkImage` of explicit Vulkan format / DRM fourcc exportable as a DMA-BUF fd.
    pub fn create_exportable_dmabuf_image_fmt(
        &self,
        width: u32,
        height: u32,
        vk_fmt: i32,
        fourcc_code: u32,
        modifiers: &[u64],
    ) -> io::Result<ExportedGpuTarget> {
        let get_memory_fd = self.fns.get_memory_fd.ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "device lacks vkGetMemoryFdKHR")
        })?;
        let use_mod_list = self.info.supports_drm_modifiers
            && self.fns.get_img_drm_modifier.is_some()
            && !modifiers.is_empty();

        let ext_info = VkExternalMemoryImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
            p_next: ptr::null(),
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let mod_list = VkImageDrmFormatModifierListCreateInfoEXT {
            s_type: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
            p_next: (&ext_info as *const VkExternalMemoryImageCreateInfo).cast::<c_void>(),
            drm_format_modifier_count: modifiers.len() as u32,
            p_drm_format_modifiers: modifiers.as_ptr(),
        };
        let ci = VkImageCreateInfo {
            s_type: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            p_next: if use_mod_list {
                (&mod_list as *const VkImageDrmFormatModifierListCreateInfoEXT).cast::<c_void>()
            } else {
                (&ext_info as *const VkExternalMemoryImageCreateInfo).cast::<c_void>()
            },
            flags: 0,
            image_type: VK_IMAGE_TYPE_2D,
            format: vk_fmt,
            extent: VkExtent3D {
                width,
                height,
                depth: 1,
            },
            mip_levels: 1,
            array_layers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: if use_mod_list {
                VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT
            } else {
                VK_IMAGE_TILING_LINEAR
            },
            usage: VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
            initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
        };

        let mut img: VkImage = 0;
        let rc = unsafe { (self.fns.create_image)(self.device, &ci, ptr::null(), &mut img) };
        if rc != VK_SUCCESS || img == 0 {
            return Err(io::Error::other(format!(
                "vkCreateImage(exportable) failed ({rc})"
            )));
        }

        let mut req: VkMemoryRequirements = unsafe { zeroed() };
        unsafe { (self.fns.get_img_mem_req)(self.device, img, &mut req) };
        let mem_idx = self
            .find_memory_type(req.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
            .or_else(|_| self.find_memory_type(req.memory_type_bits, 0))?;

        let export_info = VkExportMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
            p_next: ptr::null(),
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let ded_info = VkMemoryDedicatedAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            p_next: (&export_info as *const VkExportMemoryAllocateInfo).cast::<c_void>(),
            image: img,
            buffer: 0,
        };
        let alloc = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&ded_info as *const VkMemoryDedicatedAllocateInfo).cast::<c_void>(),
            allocation_size: req.size,
            memory_type_index: mem_idx,
        };
        let mut mem: VkDeviceMemory = 0;
        let rc = unsafe { (self.fns.alloc_mem)(self.device, &alloc, ptr::null(), &mut mem) };
        if rc != VK_SUCCESS || mem == 0 {
            unsafe { (self.fns.destroy_image)(self.device, img, ptr::null()) };
            return Err(io::Error::other(format!(
                "vkAllocateMemory(exportable) failed ({rc})"
            )));
        }
        let rc = unsafe { (self.fns.bind_img_mem)(self.device, img, mem, 0) };
        if rc != VK_SUCCESS {
            unsafe {
                (self.fns.free_mem)(self.device, mem, ptr::null());
                (self.fns.destroy_image)(self.device, img, ptr::null());
            }
            return Err(io::Error::other(format!(
                "vkBindImageMemory(exportable) failed ({rc})"
            )));
        }

        let chosen_modifier = if use_mod_list {
            let get_mod = self.fns.get_img_drm_modifier.unwrap();
            let mut mp = VkImageDrmFormatModifierPropertiesEXT {
                s_type: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT,
                p_next: ptr::null_mut(),
                drm_format_modifier: modifier::INVALID,
            };
            let rc = unsafe { get_mod(self.device, img, &mut mp) };
            if rc != VK_SUCCESS {
                unsafe {
                    (self.fns.free_mem)(self.device, mem, ptr::null());
                    (self.fns.destroy_image)(self.device, img, ptr::null());
                }
                return Err(io::Error::other(format!(
                    "vkGetImageDrmFormatModifierPropertiesEXT failed ({rc})"
                )));
            }
            mp.drm_format_modifier
        } else {
            modifier::LINEAR
        };

        let sub = VkImageSubresource {
            aspect_mask: if use_mod_list {
                VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT
            } else {
                VK_IMAGE_ASPECT_COLOR_BIT
            },
            mip_level: 0,
            array_layer: 0,
        };
        let mut layout: VkSubresourceLayout = unsafe { zeroed() };
        unsafe { (self.fns.get_img_subresource_layout)(self.device, img, &sub, &mut layout) };
        let stride = (layout.row_pitch as u32).max(width * 4);
        let offset = layout.offset as u32;

        let fd_info = VkMemoryGetFdInfoKHR {
            s_type: VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
            p_next: ptr::null(),
            memory: mem,
            handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let mut raw_fd: i32 = -1;
        let rc = unsafe { get_memory_fd(self.device, &fd_info, &mut raw_fd) };
        if rc != VK_SUCCESS || raw_fd < 0 {
            unsafe {
                (self.fns.free_mem)(self.device, mem, ptr::null());
                (self.fns.destroy_image)(self.device, img, ptr::null());
            }
            return Err(io::Error::other(format!(
                "vkGetMemoryFdKHR failed ({rc})"
            )));
        }
        let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        Ok(ExportedGpuTarget {
            image: img,
            mem,
            dmabuf_fd,
            width,
            height,
            fourcc: fourcc_code,
            stride,
            offset,
            modifier: chosen_modifier,
        })
    }
}

/// Exported VRAM `VkImage` backed by a Linux DMA-BUF fd suitable for `DRM_IOCTL_MODE_ADDFB2`.
pub struct ExportedGpuTarget {
    image: VkImage,
    mem: VkDeviceMemory,
    pub dmabuf_fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}

pub enum GpuLayerSource<'a> {
    DmaBuf {
        fd: BorrowedFd<'a>,
        desc: DmaBufDesc,
    },
    CpuPixels {
        surface_id: u64,
        commit_seq: u64,
        /// Full backing pixel buffer dimensions (row stride in pixels is `buf_w`).
        /// May exceed `GpuSceneLayer::src_w`/`src_h` while a window is clipped during resize.
        buf_w: u32,
        buf_h: u32,
        pixels: &'a [u32],
        damage: Option<Rect>,
    },
}

pub struct GpuSceneLayer<'a> {
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_w: u32,
    pub dst_h: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub color: ColorMeta,
    pub opaque: bool,
    pub source: GpuLayerSource<'a>,
}

#[derive(Debug, Clone, Copy)]
pub struct GpuBorderRect {
    pub rect: Rect,
    pub thickness: u32,
    pub focused: bool,
    /// Layer index after which this border is drawn so higher strata (e.g. Overlay runner/bar)
    /// always composite on top of tile borders.
    pub after_layer_idx: usize,
}

struct CachedShmTexture {
    width: u32,
    height: u32,
    commit_seq: u64,
    image: VkImage,
    mem: VkDeviceMemory,
    view: VkImageView,
}

struct ComputeColorPipeline {
    canvas_img: VkImage,
    canvas_mem: VkDeviceMemory,
    canvas_view: VkImageView,
    shader: VkShaderModule,
    dsl: VkDescriptorSetLayout,
    pipe_layout: VkPipelineLayout,
    pipeline: VkPipeline,
    desc_pool: VkDescriptorPool,
    desc_sets: Vec<VkDescriptorSet>,
    sampler_nearest: VkSampler,
    sampler_linear: VkSampler,
}

/// Zero-readback GPU-direct Vulkan compositor targeting double-buffered exported DMA-BUF
/// KMS framebuffers. Supports both 10-bit (`XRGB2101010`) and 8-bit (`XRGB8888`) scanout
/// targets, zero-shader VRAM `vkCmdBlitImage` for opaque SDR frames, and a verified SPIR-V
/// compute shader (`rgba16f` canvas) for HDR10/HLG/scRGB color management, SDR-in-HDR
/// reference-white scaling, Reinhard tone mapping, and `SRC_OVER` alpha blending.
pub struct GpuKmsCompositor {
    vk: VulkanDevice,
    width: u32,
    height: u32,
    targets: [ExportedGpuTarget; 2],
    cmd: VkCommandBuffer,
    upload_buf: VkBuffer,
    upload_mem: VkDeviceMemory,
    upload_cap: usize,
    upload_ptr: *mut u8,
    shm_cache: HashMap<u64, CachedShmTexture>,
    border_focused: (VkImage, VkDeviceMemory, VkImageView),
    border_unfocused: (VkImage, VkDeviceMemory, VkImageView),
    compute: Option<ComputeColorPipeline>,
}

impl GpuKmsCompositor {
    pub fn try_new(width: u32, height: u32, force_linear: bool) -> io::Result<Self> {
        Self::try_new_with_format(width, height, false, force_linear)
    }

    pub fn try_new_with_format(
        width: u32,
        height: u32,
        prefer_10bit: bool,
        force_linear: bool,
    ) -> io::Result<Self> {
        let vk = VulkanDevice::try_create()?;
        let (vk_fmt, fourcc_code, mods) = if prefer_10bit
            && !vk.info.supported_xrgb2101010_dst_modifiers.is_empty()
        {
            let m = if force_linear {
                vec![modifier::LINEAR]
            } else {
                vk.info.supported_xrgb2101010_dst_modifiers.clone()
            };
            (VK_FORMAT_A2R10G10B10_UNORM_PACK32, fourcc::XRGB2101010, m)
        } else {
            let m = if force_linear {
                vec![modifier::LINEAR]
            } else {
                vk.info.supported_bgra8_dst_modifiers.clone()
            };
            (VK_FORMAT_B8G8R8A8_UNORM, fourcc::XRGB8888, m)
        };
        let t0 = vk.create_exportable_dmabuf_image_fmt(width, height, vk_fmt, fourcc_code, &mods)?;
        let t1 = match vk.create_exportable_dmabuf_image_fmt(
            width,
            height,
            vk_fmt,
            fourcc_code,
            &[t0.modifier],
        ) {
            Ok(t) => t,
            Err(e) => {
                vk.destroy_imported_image(t0.image, t0.mem);
                return Err(e);
            }
        };

        let mut cmd: VkCommandBuffer = ptr::null_mut();
        let alloc_ci = VkCommandBufferAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: ptr::null(),
            command_pool: vk.cmd_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            command_buffer_count: 1,
        };
        let rc = unsafe { (vk.fns.alloc_cmd_bufs)(vk.device, &alloc_ci, &mut cmd) };
        if rc != VK_SUCCESS || cmd.is_null() {
            vk.destroy_imported_image(t0.image, t0.mem);
            vk.destroy_imported_image(t1.image, t1.mem);
            return Err(io::Error::other(format!(
                "vkAllocateCommandBuffers(gpu_kms) failed ({rc})"
            )));
        }

        let (bf_img, bf_mem) = vk.create_2d_image(
            1,
            1,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT
                | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                | VK_IMAGE_USAGE_SAMPLED_BIT,
        )?;
        let bf_view = vk.create_image_view(bf_img, VK_FORMAT_B8G8R8A8_UNORM)?;
        let (bu_img, bu_mem) = vk.create_2d_image(
            1,
            1,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT
                | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                | VK_IMAGE_USAGE_SAMPLED_BIT,
        )?;
        let bu_view = vk.create_image_view(bu_img, VK_FORMAT_B8G8R8A8_UNORM)?;

        let compute = Self::init_compute_pipeline(&vk, width, height).ok();

        let mut comp = Self {
            vk,
            width,
            height,
            targets: [t0, t1],
            cmd,
            upload_buf: 0,
            upload_mem: 0,
            upload_cap: 0,
            upload_ptr: ptr::null_mut(),
            shm_cache: HashMap::new(),
            border_focused: (bf_img, bf_mem, bf_view),
            border_unfocused: (bu_img, bu_mem, bu_view),
            compute,
        };
        comp.init_solid_color_image(comp.border_focused.0, 0xFF47_6A8A)?;
        comp.init_solid_color_image(comp.border_unfocused.0, 0xFF2A_3444)?;
        Ok(comp)
    }

    pub fn has_hdr_compute(&self) -> bool {
        self.compute.is_some()
    }

    fn init_compute_pipeline(
        vk: &VulkanDevice,
        width: u32,
        height: u32,
    ) -> io::Result<ComputeColorPipeline> {
        let (canvas_img, canvas_mem) = vk.create_2d_image_fmt(
            width,
            height,
            VK_FORMAT_R16G16B16A16_SFLOAT,
            VK_IMAGE_USAGE_STORAGE_BIT
                | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
        )?;
        let canvas_view = match vk.create_image_view(canvas_img, VK_FORMAT_R16G16B16A16_SFLOAT) {
            Ok(v) => v,
            Err(e) => {
                vk.destroy_imported_image(canvas_img, canvas_mem);
                return Err(e);
            }
        };
        let sampler_nearest = vk.create_sampler(VK_FILTER_NEAREST)?;
        let sampler_linear = vk.create_sampler(VK_FILTER_LINEAR)?;

        let spirv = crate::hdr_shader::HDR_COMPOSITE_SPIRV;
        let sm_ci = VkShaderModuleCreateInfo {
            s_type: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            code_size: spirv.len() * 4,
            p_code: spirv.as_ptr(),
        };
        let mut shader: VkShaderModule = 0;
        let rc = unsafe { (vk.fns.create_shader_mod)(vk.device, &sm_ci, ptr::null(), &mut shader) };
        if rc != VK_SUCCESS || shader == 0 {
            return Err(io::Error::other(format!("vkCreateShaderModule failed ({rc})")));
        }

        let bindings = [
            VkDescriptorSetLayoutBinding {
                binding: 0,
                descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
                stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
                p_immutable_samplers: ptr::null(),
            },
            VkDescriptorSetLayoutBinding {
                binding: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                descriptor_count: 1,
                stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
                p_immutable_samplers: ptr::null(),
            },
        ];
        let dsl_ci = VkDescriptorSetLayoutCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            binding_count: bindings.len() as u32,
            p_bindings: bindings.as_ptr(),
        };
        let mut dsl: VkDescriptorSetLayout = 0;
        let rc = unsafe { (vk.fns.create_dsl)(vk.device, &dsl_ci, ptr::null(), &mut dsl) };
        if rc != VK_SUCCESS || dsl == 0 {
            return Err(io::Error::other(format!(
                "vkCreateDescriptorSetLayout failed ({rc})"
            )));
        }

        let pc_range = VkPushConstantRange {
            stage_flags: VK_SHADER_STAGE_COMPUTE_BIT,
            offset: 0,
            size: std::mem::size_of::<HdrComputePushConstants>() as u32,
        };
        let pl_ci = VkPipelineLayoutCreateInfo {
            s_type: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            set_layout_count: 1,
            p_set_layouts: &dsl,
            push_constant_range_count: 1,
            p_push_constant_ranges: &pc_range,
        };
        let mut pipe_layout: VkPipelineLayout = 0;
        let rc = unsafe { (vk.fns.create_pipe_layout)(vk.device, &pl_ci, ptr::null(), &mut pipe_layout) };
        if rc != VK_SUCCESS || pipe_layout == 0 {
            return Err(io::Error::other(format!(
                "vkCreatePipelineLayout failed ({rc})"
            )));
        }

        let entry = CString::new("main").unwrap();
        let cp_ci = VkComputePipelineCreateInfo {
            s_type: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            stage: VkPipelineShaderStageCreateInfo {
                s_type: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module: shader,
                p_name: entry.as_ptr(),
                p_specialization_info: ptr::null(),
            },
            layout: pipe_layout,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline: VkPipeline = 0;
        let rc = unsafe {
            (vk.fns.create_compute_pipes)(vk.device, 0, 1, &cp_ci, ptr::null(), &mut pipeline)
        };
        if rc != VK_SUCCESS || pipeline == 0 {
            return Err(io::Error::other(format!(
                "vkCreateComputePipelines failed ({rc})"
            )));
        }

        const MAX_SETS: u32 = 64;
        let pool_sizes = [
            VkDescriptorPoolSize {
                ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptor_count: MAX_SETS,
            },
            VkDescriptorPoolSize {
                ty: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                descriptor_count: MAX_SETS,
            },
        ];
        let dp_ci = VkDescriptorPoolCreateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            max_sets: MAX_SETS,
            pool_size_count: pool_sizes.len() as u32,
            p_pool_sizes: pool_sizes.as_ptr(),
        };
        let mut desc_pool: VkDescriptorPool = 0;
        let rc = unsafe { (vk.fns.create_desc_pool)(vk.device, &dp_ci, ptr::null(), &mut desc_pool) };
        if rc != VK_SUCCESS || desc_pool == 0 {
            return Err(io::Error::other(format!(
                "vkCreateDescriptorPool failed ({rc})"
            )));
        }

        let layouts = vec![dsl; MAX_SETS as usize];
        let alloc_ds = VkDescriptorSetAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            p_next: ptr::null(),
            descriptor_pool: desc_pool,
            descriptor_set_count: MAX_SETS,
            p_set_layouts: layouts.as_ptr(),
        };
        let mut desc_sets = vec![0u64; MAX_SETS as usize];
        let rc = unsafe { (vk.fns.alloc_desc_sets)(vk.device, &alloc_ds, desc_sets.as_mut_ptr()) };
        if rc != VK_SUCCESS {
            return Err(io::Error::other(format!(
                "vkAllocateDescriptorSets failed ({rc})"
            )));
        }

        Ok(ComputeColorPipeline {
            canvas_img,
            canvas_mem,
            canvas_view,
            shader,
            dsl,
            pipe_layout,
            pipeline,
            desc_pool,
            desc_sets,
            sampler_nearest,
            sampler_linear,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.vk.info.device_name
    }

    pub fn targets(&self) -> &[ExportedGpuTarget; 2] {
        &self.targets
    }

    fn init_solid_color_image(&mut self, img: VkImage, argb: u32) -> io::Result<()> {
        let range = VkImageSubresourceRange {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let begin_ci = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            p_inheritance_info: ptr::null(),
        };
        let clear = argb_to_clear_color(argb);
        unsafe {
            (self.vk.fns.begin_cmd)(self.cmd, &begin_ci);
            self.vk.transition_image(
                self.cmd,
                img,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                0,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                range,
            );
            (self.vk.fns.cmd_clear_color)(
                self.cmd,
                img,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                &clear,
                1,
                &range,
            );
            self.vk.transition_image(
                self.cmd,
                img,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_SHADER_READ_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                range,
            );
            (self.vk.fns.end_cmd)(self.cmd);
            let submit = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: ptr::null(),
                p_wait_dst_stage_mask: ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &self.cmd,
                signal_semaphore_count: 0,
                p_signal_semaphores: ptr::null(),
            };
            let rc = (self.vk.fns.queue_submit)(self.vk.queue, 1, &submit, 0);
            if rc != VK_SUCCESS {
                return Err(io::Error::other(format!("vkQueueSubmit(init_color) failed ({rc})")));
            }
            let _ = (self.vk.fns.queue_wait_idle)(self.vk.queue);
        }
        Ok(())
    }

    fn ensure_upload_staging(&mut self, needed: usize) -> io::Result<()> {
        if needed <= self.upload_cap && self.upload_buf != 0 {
            return Ok(());
        }
        let alloc_size = needed.max(1024 * 1024).next_power_of_two();
        if self.upload_mem != 0 {
            unsafe {
                if !self.upload_ptr.is_null() {
                    (self.vk.fns.unmap_mem)(self.vk.device, self.upload_mem);
                }
                (self.vk.fns.destroy_buffer)(self.vk.device, self.upload_buf, ptr::null());
                (self.vk.fns.free_mem)(self.vk.device, self.upload_mem, ptr::null());
            }
            self.upload_buf = 0;
            self.upload_mem = 0;
            self.upload_cap = 0;
            self.upload_ptr = ptr::null_mut();
        }
        let (buf, mem) = self
            .vk
            .create_host_buffer(alloc_size as u64, VK_BUFFER_USAGE_TRANSFER_SRC_BIT)?;
        let mut mapped: *mut c_void = ptr::null_mut();
        let rc = unsafe {
            (self.vk.fns.map_mem)(self.vk.device, mem, 0, alloc_size as u64, 0, &mut mapped)
        };
        if rc != VK_SUCCESS || mapped.is_null() {
            unsafe {
                (self.vk.fns.destroy_buffer)(self.vk.device, buf, ptr::null());
                (self.vk.fns.free_mem)(self.vk.device, mem, ptr::null());
            }
            return Err(io::Error::other(format!(
                "vkMapMemory(upload staging) failed ({rc})"
            )));
        }
        self.upload_buf = buf;
        self.upload_mem = mem;
        self.upload_cap = alloc_size;
        self.upload_ptr = mapped.cast::<u8>();
        Ok(())
    }

    /// Composites `layers` and `borders` directly in VRAM into `targets[slot]` (SDR sRGB output).
    pub fn composite_frame(
        &mut self,
        slot: usize,
        clear_argb: u32,
        layers: &[GpuSceneLayer<'_>],
        borders: &[GpuBorderRect],
    ) -> io::Result<()> {
        self.composite_frame_hdr(slot, clear_argb, DisplayColorCaps::sdr_srgb(), layers, borders)
    }

    /// Color-managed GPU composition into `targets[slot]`. Uses zero-shader `vkCmdBlitImage` for
    /// opaque SDR scenes and the verified SPIR-V compute pipeline (`rgba16f` canvas) whenever HDR
    /// output, HDR tone mapping, SDR-in-HDR scaling, or `SRC_OVER` alpha blending is needed.
    pub fn composite_frame_hdr(
        &mut self,
        slot: usize,
        clear_argb: u32,
        dst_caps: DisplayColorCaps,
        layers: &[GpuSceneLayer<'_>],
        borders: &[GpuBorderRect],
    ) -> io::Result<()> {
        let target_img = self.targets[slot & 1].image;
        let out_w = self.width as i32;
        let out_h = self.height as i32;

        // 1. Prune stale SHM textures no longer in the scene.
        let mut live_shm_ids = Vec::new();
        for l in layers {
            if let GpuLayerSource::CpuPixels { surface_id, .. } = l.source {
                live_shm_ids.push(surface_id);
            }
        }
        let stale: Vec<u64> = self
            .shm_cache
            .keys()
            .copied()
            .filter(|id| !live_shm_ids.contains(id))
            .collect();
        for id in stale {
            if let Some(old) = self.shm_cache.remove(&id) {
                unsafe {
                    (self.vk.fns.destroy_img_view)(self.vk.device, old.view, ptr::null());
                }
                self.vk.destroy_imported_image(old.image, old.mem);
            }
        }

        // 2. Plan SHM dirty uploads and calculate total upload staging bytes.
        struct ShmUploadOp {
            img: VkImage,
            first_init: bool,
            buf_offset: u64,
            rx: u32,
            ry: u32,
            rw: u32,
            rh: u32,
        }
        let mut uploads: Vec<ShmUploadOp> = Vec::new();
        let mut total_upload_bytes = 0usize;
        struct PendingUploadMeta<'a> {
            surface_id: u64,
            buf_w: u32,
            pixels: &'a [u32],
            first_init: bool,
            rx: u32,
            ry: u32,
            rw: u32,
            rh: u32,
            buf_offset: usize,
        }
        let mut pending_meta: Vec<PendingUploadMeta<'_>> = Vec::new();

        for l in layers {
            if let GpuLayerSource::CpuPixels {
                surface_id,
                commit_seq,
                buf_w,
                buf_h,
                pixels,
                damage,
            } = l.source
            {
                if buf_w == 0
                    || buf_h == 0
                    || l.src_w == 0
                    || l.src_h == 0
                    || pixels.len() < (buf_w as usize).saturating_mul(buf_h as usize)
                {
                    continue;
                }
                let mut first_init = false;
                let needs_upload = match self.shm_cache.get(&surface_id) {
                    Some(c) if c.width == buf_w && c.height == buf_h => {
                        c.commit_seq != commit_seq
                    }
                    _ => {
                        if let Some(old) = self.shm_cache.remove(&surface_id) {
                            unsafe {
                                (self.vk.fns.destroy_img_view)(self.vk.device, old.view, ptr::null());
                            }
                            self.vk.destroy_imported_image(old.image, old.mem);
                        }
                        let (img, mem) = self.vk.create_2d_image(
                            buf_w,
                            buf_h,
                            VK_IMAGE_USAGE_TRANSFER_DST_BIT
                                | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                                | VK_IMAGE_USAGE_SAMPLED_BIT,
                        )?;
                        let view = match self.vk.create_image_view(img, VK_FORMAT_B8G8R8A8_UNORM) {
                            Ok(v) => v,
                            Err(e) => {
                                self.vk.destroy_imported_image(img, mem);
                                return Err(e);
                            }
                        };
                        self.shm_cache.insert(
                            surface_id,
                            CachedShmTexture {
                                width: buf_w,
                                height: buf_h,
                                commit_seq: 0,
                                image: img,
                                mem,
                                view,
                            },
                        );
                        first_init = true;
                        true
                    }
                };
                if needs_upload {
                    let (rx, ry, rw, rh) = if !first_init {
                        if let Some(d) = damage {
                            let x0 = d.x.clamp(0, buf_w as i32) as u32;
                            let y0 = d.y.clamp(0, buf_h as i32) as u32;
                            let x1 = d
                                .x
                                .saturating_add(d.width as i32)
                                .clamp(0, buf_w as i32) as u32;
                            let y1 = d
                                .y
                                .saturating_add(d.height as i32)
                                .clamp(0, buf_h as i32) as u32;
                            if x1 > x0 && y1 > y0 {
                                (x0, y0, x1 - x0, y1 - y0)
                            } else {
                                (0, 0, buf_w, buf_h)
                            }
                        } else {
                            (0, 0, buf_w, buf_h)
                        }
                    } else {
                        (0, 0, buf_w, buf_h)
                    };
                    let bytes = (rw as usize) * (rh as usize) * 4;
                    let aligned_off = (total_upload_bytes + 15) & !15;
                    total_upload_bytes = aligned_off + bytes;
                    pending_meta.push(PendingUploadMeta {
                        surface_id,
                        buf_w,
                        pixels,
                        first_init,
                        rx,
                        ry,
                        rw,
                        rh,
                        buf_offset: aligned_off,
                    });
                    if let Some(entry) = self.shm_cache.get_mut(&surface_id) {
                        entry.commit_seq = commit_seq;
                    }
                }
            }
        }

        if total_upload_bytes > 0 {
            self.ensure_upload_staging(total_upload_bytes)?;
            for m in pending_meta {
                let row_bytes = (m.rw as usize) * 4;
                let full_w = m.buf_w as usize;
                let rx_us = m.rx as usize;
                let ry_us = m.ry as usize;
                let rh_us = m.rh as usize;
                unsafe {
                    if rx_us == 0 && m.rw == m.buf_w {
                        ptr::copy_nonoverlapping(
                            m.pixels[ry_us * full_w..].as_ptr().cast::<u8>(),
                            self.upload_ptr.add(m.buf_offset),
                            row_bytes * rh_us,
                        );
                    } else {
                        for y in 0..rh_us {
                            let s_off = (ry_us + y) * full_w + rx_us;
                            let d_off = m.buf_offset + y * row_bytes;
                            ptr::copy_nonoverlapping(
                                m.pixels[s_off..].as_ptr().cast::<u8>(),
                                self.upload_ptr.add(d_off),
                                row_bytes,
                            );
                        }
                    }
                }
                let img = self.shm_cache[&m.surface_id].image;
                uploads.push(ShmUploadOp {
                    img,
                    first_init: m.first_init,
                    buf_offset: m.buf_offset as u64,
                    rx: m.rx,
                    ry: m.ry,
                    rw: m.rw,
                    rh: m.rh,
                });
            }
        }

        let total_dispatches = layers.len() + borders.len() * 4;
        let needs_color_or_alpha = dst_caps.color_space != ColorSpace::Srgb
            || layers.iter().any(|l| {
                !l.opaque
                    || l.color.color_space != ColorSpace::Srgb
                    || l.color.max_luminance_nits > dst_caps.max_luminance_nits
            });
        let use_compute = self
            .compute
            .as_ref()
            .is_some_and(|c| needs_color_or_alpha && total_dispatches <= c.desc_sets.len());

        // 3. Import GPU DMA-BUF layers directly in VRAM (zero CPU readback).
        let mut imported_dmabufs: Vec<(VkImage, VkDeviceMemory, VkImageView)> = Vec::new();
        let mut resolved_imgs: Vec<Option<(VkImage, VkImageView, bool, u32, u32)>> =
            Vec::with_capacity(layers.len());
        let cleanup_imported = |vk: &VulkanDevice, list: Vec<(VkImage, VkDeviceMemory, VkImageView)>| {
            for (img, mem, view) in list {
                if view != 0 {
                    unsafe {
                        (vk.fns.destroy_img_view)(vk.device, view, ptr::null());
                    }
                }
                vk.destroy_imported_image(img, mem);
            }
        };
        for l in layers {
            match &l.source {
                GpuLayerSource::DmaBuf { fd, desc } => {
                    // Short safety poll on kernel dma_resv implicit write fence.
                    let mut pfd = PollFd {
                        fd: fd.as_raw_fd(),
                        events: POLLIN,
                        revents: 0,
                    };
                    unsafe {
                        let _ = poll(&mut pfd, 1, 2);
                    }
                    let dup_fd = match fd.try_clone_to_owned() {
                        Ok(f) => f,
                        Err(e) => {
                            cleanup_imported(&self.vk, imported_dmabufs);
                            return Err(e);
                        }
                    };
                    match self.vk.import_dmabuf_image(desc, dup_fd) {
                        Ok((img, mem)) => {
                            let view = if use_compute {
                                let vk_fmt = fourcc_to_vk_format(desc.fourcc)
                                    .unwrap_or(VK_FORMAT_B8G8R8A8_UNORM);
                                match self.vk.create_image_view(img, vk_fmt) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        self.vk.destroy_imported_image(img, mem);
                                        cleanup_imported(&self.vk, imported_dmabufs);
                                        return Err(e);
                                    }
                                }
                            } else {
                                0
                            };
                            imported_dmabufs.push((img, mem, view));
                            resolved_imgs.push(Some((img, view, true, desc.width, desc.height)));
                        }
                        Err(e) => {
                            cleanup_imported(&self.vk, imported_dmabufs);
                            return Err(e);
                        }
                    }
                }
                GpuLayerSource::CpuPixels { surface_id, .. } => {
                    let img = self
                        .shm_cache
                        .get(surface_id)
                        .map(|c| (c.image, c.view, false, c.width, c.height));
                    resolved_imgs.push(img);
                }
            }
        }

        let full_cover = layers.iter().any(|l| {
            l.opaque
                && l.dst_x <= 0
                && l.dst_y <= 0
                && l.dst_x.saturating_add(l.dst_w as i32) >= out_w
                && l.dst_y.saturating_add(l.dst_h as i32) >= out_h
        });

        // 4. Record and submit single GPU command buffer.
        let range = VkImageSubresourceRange {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let sub_layers = VkImageSubresourceLayers {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        let begin_ci = VkCommandBufferBeginInfo {
            s_type: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            p_next: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            p_inheritance_info: ptr::null(),
        };

        let submit_res = unsafe {
            let cmd = self.cmd;
            (self.vk.fns.begin_cmd)(cmd, &begin_ci);

            for up in &uploads {
                let old_layout = if up.first_init {
                    VK_IMAGE_LAYOUT_UNDEFINED
                } else {
                    VK_IMAGE_LAYOUT_GENERAL
                };
                self.vk.transition_image(
                    cmd,
                    up.img,
                    old_layout,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    if up.first_init {
                        0
                    } else {
                        VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_SHADER_READ_BIT
                    },
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                let copy = VkBufferImageCopy {
                    buffer_offset: up.buf_offset,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: sub_layers,
                    image_offset: VkOffset3D {
                        x: up.rx as i32,
                        y: up.ry as i32,
                        z: 0,
                    },
                    image_extent: VkExtent3D {
                        width: up.rw,
                        height: up.rh,
                        depth: 1,
                    },
                };
                (self.vk.fns.cmd_copy_buf_to_img)(
                    cmd,
                    self.upload_buf,
                    up.img,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &copy,
                );
                self.vk.transition_image(
                    cmd,
                    up.img,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_ACCESS_TRANSFER_READ_BIT | VK_ACCESS_SHADER_READ_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    range,
                );
            }

            if use_compute {
                let comp = self.compute.as_ref().unwrap();
                let dst_cs_u32 = match dst_caps.color_space {
                    ColorSpace::Srgb => 0u32,
                    _ => 1u32,
                };
                let dst_peak = dst_caps.max_luminance_nits.max(80) as f32;
                let sdr_white = dst_caps.sdr_white_nits.max(80) as f32;

                self.vk.transition_image(
                    cmd,
                    comp.canvas_img,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    0,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                if !full_cover {
                    let clear = argb_to_clear_color_managed(clear_argb, dst_caps);
                    (self.vk.fns.cmd_clear_color)(
                        cmd,
                        comp.canvas_img,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        &clear,
                        1,
                        &range,
                    );
                }
                self.vk.transition_image(
                    cmd,
                    comp.canvas_img,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    range,
                );

                (self.vk.fns.cmd_bind_pipe)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, comp.pipeline);
                let mut set_idx = 0usize;

                let mut dispatch_layer = |src_view: VkImageView,
                                          sampler: VkSampler,
                                          pc: HdrComputePushConstants| {
                    if set_idx >= comp.desc_sets.len() {
                        return;
                    }
                    let ds = comp.desc_sets[set_idx];
                    set_idx += 1;
                    let src_info = VkDescriptorImageInfo {
                        sampler,
                        image_view: src_view,
                        image_layout: VK_IMAGE_LAYOUT_GENERAL,
                    };
                    let dst_info = VkDescriptorImageInfo {
                        sampler: 0,
                        image_view: comp.canvas_view,
                        image_layout: VK_IMAGE_LAYOUT_GENERAL,
                    };
                    let writes = [
                        VkWriteDescriptorSet {
                            s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                            p_next: ptr::null(),
                            dst_set: ds,
                            dst_binding: 0,
                            dst_array_element: 0,
                            descriptor_count: 1,
                            descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                            p_image_info: &src_info,
                            p_buffer_info: ptr::null(),
                            p_texel_buffer_view: ptr::null(),
                        },
                        VkWriteDescriptorSet {
                            s_type: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                            p_next: ptr::null(),
                            dst_set: ds,
                            dst_binding: 1,
                            dst_array_element: 0,
                            descriptor_count: 1,
                            descriptor_type: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                            p_image_info: &dst_info,
                            p_buffer_info: ptr::null(),
                            p_texel_buffer_view: ptr::null(),
                        },
                    ];
                    (self.vk.fns.update_desc_sets)(
                        self.vk.device,
                        writes.len() as u32,
                        writes.as_ptr(),
                        0,
                        ptr::null(),
                    );
                    (self.vk.fns.cmd_bind_desc_sets)(
                        cmd,
                        VK_PIPELINE_BIND_POINT_COMPUTE,
                        comp.pipe_layout,
                        0,
                        1,
                        &ds,
                        0,
                        ptr::null(),
                    );
                    (self.vk.fns.cmd_push_consts)(
                        cmd,
                        comp.pipe_layout,
                        VK_SHADER_STAGE_COMPUTE_BIT,
                        0,
                        std::mem::size_of::<HdrComputePushConstants>() as u32,
                        (&pc as *const HdrComputePushConstants).cast::<c_void>(),
                    );
                    let gx = ((pc.dst_size[0] as u32) + 15) / 16;
                    let gy = ((pc.dst_size[1] as u32) + 15) / 16;
                    (self.vk.fns.cmd_dispatch)(cmd, gx, gy, 1);

                    let mem_barrier = VkMemoryBarrier {
                        s_type: VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                        p_next: ptr::null(),
                        src_access_mask: VK_ACCESS_SHADER_WRITE_BIT,
                        dst_access_mask: VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT,
                    };
                    (self.vk.fns.cmd_barrier)(
                        cmd,
                        VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                        VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                        0,
                        1,
                        (&mem_barrier as *const VkMemoryBarrier).cast::<c_void>(),
                        0,
                        ptr::null(),
                        0,
                        ptr::null(),
                    );
                };

                let border_focused_view = self.border_focused.2;
                let border_unfocused_view = self.border_unfocused.2;
                let draw_border_hdr =
                    |b: &GpuBorderRect,
                     dispatch_layer: &mut dyn FnMut(VkImageView, VkSampler, HdrComputePushConstants)| {
                        let bview = if b.focused {
                            border_focused_view
                        } else {
                            border_unfocused_view
                        };
                        let t = b.thickness as i32;
                        let fx0 = b.rect.x;
                        let fy0 = b.rect.y;
                        let fx1 = fx0.saturating_add(b.rect.width as i32);
                        let fy1 = fy0.saturating_add(b.rect.height as i32);
                        let strips = [
                            (fx0 - t, fy0 - t, fx1 + t, fy0),
                            (fx0 - t, fy1, fx1 + t, fy1 + t),
                            (fx0 - t, fy0, fx0, fy1),
                            (fx1, fy0, fx1 + t, fy1),
                        ];
                        for (rx0, ry0, rx1, ry1) in strips {
                            let dx0 = rx0.clamp(0, out_w);
                            let dy0 = ry0.clamp(0, out_h);
                            let dx1 = rx1.clamp(0, out_w);
                            let dy1 = ry1.clamp(0, out_h);
                            if dx1 > dx0 && dy1 > dy0 {
                                let pc = HdrComputePushConstants {
                                    dst_origin: [dx0, dy0],
                                    dst_size: [dx1 - dx0, dy1 - dy0],
                                    uv_origin: [0.5, 0.5],
                                    uv_step: [0.0, 0.0],
                                    src_cs: 0,
                                    dst_cs: dst_cs_u32,
                                    opaque: 1,
                                    _pad: 0,
                                    src_peak_nits: sdr_white,
                                    dst_peak_nits: dst_peak,
                                    sdr_white_nits: sdr_white,
                                    _pad2: 0.0,
                                };
                                dispatch_layer(bview, comp.sampler_nearest, pc);
                            }
                        }
                    };

                for (layer_idx, (l, img_opt)) in layers.iter().zip(resolved_imgs.iter()).enumerate()
                {
                    if let Some((src_img, src_view, is_dmabuf, tex_w, tex_h)) = *img_opt {
                        if src_view != 0 {
                            if is_dmabuf {
                                self.vk.transition_image(
                                    cmd,
                                    src_img,
                                    VK_IMAGE_LAYOUT_UNDEFINED,
                                    VK_IMAGE_LAYOUT_GENERAL,
                                    0,
                                    VK_ACCESS_SHADER_READ_BIT,
                                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                                    range,
                                );
                            }
                            let crop_w = l.src_w.min(tex_w);
                            let crop_h = l.src_h.min(tex_h);
                            if let Some((sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1)) = clip_blit_rect(
                                crop_w, crop_h, l.dst_x, l.dst_y, l.dst_w, l.dst_h, out_w, out_h,
                            ) {
                                let dw = dx1 - dx0;
                                let dh = dy1 - dy0;
                                // Normalize UVs by the full backing VkImage extent (`tex_w`/`tex_h`),
                                // not the cropped `src_w`/`src_h`, so tile-clipped buffers crop cleanly
                                // instead of squishing horizontally/vertically.
                                let tw_f = tex_w.max(1) as f32;
                                let th_f = tex_h.max(1) as f32;
                                let sampler = if (sx1 - sx0) == dw && (sy1 - sy0) == dh {
                                    comp.sampler_nearest
                                } else {
                                    comp.sampler_linear
                                };
                                let pc = HdrComputePushConstants {
                                    dst_origin: [dx0, dy0],
                                    dst_size: [dw, dh],
                                    uv_origin: [sx0 as f32 / tw_f, sy0 as f32 / th_f],
                                    uv_step: [
                                        (sx1 - sx0) as f32 / (tw_f * dw as f32),
                                        (sy1 - sy0) as f32 / (th_f * dh as f32),
                                    ],
                                    src_cs: l.color.color_space as u32,
                                    dst_cs: dst_cs_u32,
                                    opaque: u32::from(l.opaque),
                                    _pad: 0,
                                    src_peak_nits: l.color.max_luminance_nits.max(80) as f32,
                                    dst_peak_nits: dst_peak,
                                    sdr_white_nits: sdr_white,
                                    _pad2: 0.0,
                                };
                                dispatch_layer(src_view, sampler, pc);
                            }
                        }
                    }
                    for b in borders.iter().filter(|b| b.after_layer_idx == layer_idx) {
                        draw_border_hdr(b, &mut dispatch_layer);
                    }
                }
                for b in borders.iter().filter(|b| b.after_layer_idx >= layers.len()) {
                    draw_border_hdr(b, &mut dispatch_layer);
                }

                // Copy composited rgba16f canvas into 10-bit/8-bit exportable KMS target.
                self.vk.transition_image(
                    cmd,
                    comp.canvas_img,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_ACCESS_SHADER_WRITE_BIT,
                    VK_ACCESS_TRANSFER_READ_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                self.vk.transition_image(
                    cmd,
                    target_img,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    0,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                let blit = VkImageBlit {
                    src_subresource: sub_layers,
                    src_offsets: [
                        VkOffset3D { x: 0, y: 0, z: 0 },
                        VkOffset3D {
                            x: out_w,
                            y: out_h,
                            z: 1,
                        },
                    ],
                    dst_subresource: sub_layers,
                    dst_offsets: [
                        VkOffset3D { x: 0, y: 0, z: 0 },
                        VkOffset3D {
                            x: out_w,
                            y: out_h,
                            z: 1,
                        },
                    ],
                };
                (self.vk.fns.cmd_blit_img)(
                    cmd,
                    comp.canvas_img,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    target_img,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &blit,
                    VK_FILTER_NEAREST,
                );
            } else {
                self.vk.transition_image(
                    cmd,
                    target_img,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    0,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    range,
                );
                if !full_cover {
                    let clear = argb_to_clear_color(clear_argb);
                    (self.vk.fns.cmd_clear_color)(
                        cmd,
                        target_img,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        &clear,
                        1,
                        &range,
                    );
                }

                let draw_border_blit = |b: &GpuBorderRect| {
                    let bimg = if b.focused {
                        self.border_focused.0
                    } else {
                        self.border_unfocused.0
                    };
                    let t = b.thickness as i32;
                    let fx0 = b.rect.x;
                    let fy0 = b.rect.y;
                    let fx1 = fx0.saturating_add(b.rect.width as i32);
                    let fy1 = fy0.saturating_add(b.rect.height as i32);
                    let strips = [
                        (fx0 - t, fy0 - t, fx1 + t, fy0),
                        (fx0 - t, fy1, fx1 + t, fy1 + t),
                        (fx0 - t, fy0, fx0, fy1),
                        (fx1, fy0, fx1 + t, fy1),
                    ];
                    for (rx0, ry0, rx1, ry1) in strips {
                        let dx0 = rx0.clamp(0, out_w);
                        let dy0 = ry0.clamp(0, out_h);
                        let dx1 = rx1.clamp(0, out_w);
                        let dy1 = ry1.clamp(0, out_h);
                        if dx1 > dx0 && dy1 > dy0 {
                            let blit = VkImageBlit {
                                src_subresource: sub_layers,
                                src_offsets: [
                                    VkOffset3D { x: 0, y: 0, z: 0 },
                                    VkOffset3D { x: 1, y: 1, z: 1 },
                                ],
                                dst_subresource: sub_layers,
                                dst_offsets: [
                                    VkOffset3D { x: dx0, y: dy0, z: 0 },
                                    VkOffset3D { x: dx1, y: dy1, z: 1 },
                                ],
                            };
                            (self.vk.fns.cmd_blit_img)(
                                cmd,
                                bimg,
                                VK_IMAGE_LAYOUT_GENERAL,
                                target_img,
                                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                                1,
                                &blit,
                                VK_FILTER_NEAREST,
                            );
                        }
                    }
                };

                for (layer_idx, (l, img_opt)) in layers.iter().zip(resolved_imgs.iter()).enumerate()
                {
                    if let Some((src_img, _, is_dmabuf, tex_w, tex_h)) = *img_opt {
                        if is_dmabuf {
                            self.vk.transition_image(
                                cmd,
                                src_img,
                                VK_IMAGE_LAYOUT_UNDEFINED,
                                VK_IMAGE_LAYOUT_GENERAL,
                                0,
                                VK_ACCESS_TRANSFER_READ_BIT,
                                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                                VK_PIPELINE_STAGE_TRANSFER_BIT,
                                range,
                            );
                        }
                        let crop_w = l.src_w.min(tex_w);
                        let crop_h = l.src_h.min(tex_h);
                        if let Some((sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1)) = clip_blit_rect(
                            crop_w, crop_h, l.dst_x, l.dst_y, l.dst_w, l.dst_h, out_w, out_h,
                        ) {
                            let blit = VkImageBlit {
                                src_subresource: sub_layers,
                                src_offsets: [
                                    VkOffset3D { x: sx0, y: sy0, z: 0 },
                                    VkOffset3D { x: sx1, y: sy1, z: 1 },
                                ],
                                dst_subresource: sub_layers,
                                dst_offsets: [
                                    VkOffset3D { x: dx0, y: dy0, z: 0 },
                                    VkOffset3D { x: dx1, y: dy1, z: 1 },
                                ],
                            };
                            let filter =
                                if (sx1 - sx0) == (dx1 - dx0) && (sy1 - sy0) == (dy1 - dy0) {
                                    VK_FILTER_NEAREST
                                } else {
                                    VK_FILTER_LINEAR
                                };
                            (self.vk.fns.cmd_blit_img)(
                                cmd,
                                src_img,
                                VK_IMAGE_LAYOUT_GENERAL,
                                target_img,
                                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                                1,
                                &blit,
                                filter,
                            );
                        }
                    }
                    for b in borders.iter().filter(|b| b.after_layer_idx == layer_idx) {
                        draw_border_blit(b);
                    }
                }
                for b in borders.iter().filter(|b| b.after_layer_idx >= layers.len()) {
                    draw_border_blit(b);
                }
            }

            self.vk.transition_image(
                cmd,
                target_img,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                0,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                range,
            );
            (self.vk.fns.end_cmd)(cmd);

            let submit = VkSubmitInfo {
                s_type: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: ptr::null(),
                p_wait_dst_stage_mask: ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &cmd,
                signal_semaphore_count: 0,
                p_signal_semaphores: ptr::null(),
            };
            let rc = (self.vk.fns.queue_submit)(self.vk.queue, 1, &submit, 0);
            if rc != VK_SUCCESS {
                Err(io::Error::other(format!("vkQueueSubmit(gpu_kms) failed ({rc})")))
            } else {
                let _ = (self.vk.fns.queue_wait_idle)(self.vk.queue);
                Ok(())
            }
        };

        cleanup_imported(&self.vk, imported_dmabufs);
        submit_res
    }
}

impl Drop for GpuKmsCompositor {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.vk.fns.queue_wait_idle)(self.vk.queue);
            if let Some(c) = self.compute.take() {
                (self.vk.fns.destroy_desc_pool)(self.vk.device, c.desc_pool, ptr::null());
                (self.vk.fns.destroy_pipe)(self.vk.device, c.pipeline, ptr::null());
                (self.vk.fns.destroy_pipe_layout)(self.vk.device, c.pipe_layout, ptr::null());
                (self.vk.fns.destroy_dsl)(self.vk.device, c.dsl, ptr::null());
                (self.vk.fns.destroy_shader_mod)(self.vk.device, c.shader, ptr::null());
                (self.vk.fns.destroy_sampler)(self.vk.device, c.sampler_nearest, ptr::null());
                (self.vk.fns.destroy_sampler)(self.vk.device, c.sampler_linear, ptr::null());
                (self.vk.fns.destroy_img_view)(self.vk.device, c.canvas_view, ptr::null());
                self.vk.destroy_imported_image(c.canvas_img, c.canvas_mem);
            }
            if !self.cmd.is_null() {
                (self.vk.fns.free_cmd_bufs)(self.vk.device, self.vk.cmd_pool, 1, &self.cmd);
            }
            if self.upload_mem != 0 {
                if !self.upload_ptr.is_null() {
                    (self.vk.fns.unmap_mem)(self.vk.device, self.upload_mem);
                }
                (self.vk.fns.destroy_buffer)(self.vk.device, self.upload_buf, ptr::null());
                (self.vk.fns.free_mem)(self.vk.device, self.upload_mem, ptr::null());
            }
            for (_, tex) in self.shm_cache.drain() {
                (self.vk.fns.destroy_img_view)(self.vk.device, tex.view, ptr::null());
                self.vk.destroy_imported_image(tex.image, tex.mem);
            }
            (self.vk.fns.destroy_img_view)(self.vk.device, self.border_focused.2, ptr::null());
            (self.vk.fns.destroy_img_view)(self.vk.device, self.border_unfocused.2, ptr::null());
        }
        self.vk
            .destroy_imported_image(self.border_focused.0, self.border_focused.1);
        self.vk
            .destroy_imported_image(self.border_unfocused.0, self.border_unfocused.1);
        for t in &self.targets {
            self.vk.destroy_imported_image(t.image, t.mem);
        }
    }
}

fn fourcc_to_vk_format(code: u32) -> Option<i32> {
    match code {
        fourcc::ARGB8888 | fourcc::XRGB8888 => Some(VK_FORMAT_B8G8R8A8_UNORM),
        fourcc::ABGR8888 | fourcc::XBGR8888 => Some(VK_FORMAT_R8G8B8A8_UNORM),
        fourcc::ARGB2101010 | fourcc::XRGB2101010 => Some(VK_FORMAT_A2R10G10B10_UNORM_PACK32),
        fourcc::ABGR2101010 | fourcc::XBGR2101010 => Some(VK_FORMAT_A2B10G10R10_UNORM_PACK32),
        fourcc::ABGR16161616F | fourcc::XBGR16161616F => Some(VK_FORMAT_R16G16B16A16_SFLOAT),
        _ => None,
    }
}

fn argb_to_clear_color_managed(argb: u32, dst_caps: DisplayColorCaps) -> VkClearColorValue {
    let pipe = ColorPipeline::build(ColorMeta::default(), dst_caps);
    let mapped = pipe.transform_rgb(RgbF32 {
        r: ((argb >> 16) & 0xFF) as f32 / 255.0,
        g: ((argb >> 8) & 0xFF) as f32 / 255.0,
        b: (argb & 0xFF) as f32 / 255.0,
    });
    VkClearColorValue {
        float32: [mapped.r, mapped.g, mapped.b, 1.0],
    }
}

#[allow(clippy::too_many_arguments)]
fn clip_blit_rect(
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
    out_w: i32,
    out_h: i32,
) -> Option<(i32, i32, i32, i32, i32, i32, i32, i32)> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || out_w <= 0 || out_h <= 0 {
        return None;
    }
    let dx0 = dst_x.clamp(0, out_w);
    let dy0 = dst_y.clamp(0, out_h);
    let dx1 = dst_x.saturating_add(dst_w as i32).clamp(0, out_w);
    let dy1 = dst_y.saturating_add(dst_h as i32).clamp(0, out_h);
    if dx1 <= dx0 || dy1 <= dy0 {
        return None;
    }
    let sx0 = (((dx0 - dst_x) as i64 * src_w as i64) / dst_w as i64).clamp(0, src_w as i64) as i32;
    let sy0 = (((dy0 - dst_y) as i64 * src_h as i64) / dst_h as i64).clamp(0, src_h as i64) as i32;
    let sx1 = (((dx1 - dst_x) as i64 * src_w as i64 + (dst_w as i64 - 1)) / dst_w as i64)
        .clamp((sx0 + 1) as i64, src_w as i64) as i32;
    let sy1 = (((dy1 - dst_y) as i64 * src_h as i64 + (dst_h as i64 - 1)) / dst_h as i64)
        .clamp((sy0 + 1) as i64, src_h as i64) as i32;
    if sx1 <= sx0 || sy1 <= sy0 {
        return None;
    }
    Some((sx0, sy0, sx1, sy1, dx0, dy0, dx1, dy1))
}

fn argb_to_clear_color(argb: u32) -> VkClearColorValue {
    VkClearColorValue {
        float32: [
            ((argb >> 16) & 0xFF) as f32 / 255.0,
            ((argb >> 8) & 0xFF) as f32 / 255.0,
            (argb & 0xFF) as f32 / 255.0,
            ((argb >> 24) & 0xFF) as f32 / 255.0,
        ],
    }
}

impl Drop for VulkanDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.fns.queue_wait_idle)(self.queue);
            if !self.readback_cmd.is_null() {
                (self.fns.free_cmd_bufs)(self.device, self.cmd_pool, 1, &self.readback_cmd);
            }
            if self.readback_mem != 0 {
                if !self.readback_ptr.is_null() {
                    (self.fns.unmap_mem)(self.device, self.readback_mem);
                }
                (self.fns.destroy_buffer)(self.device, self.readback_buf, ptr::null());
                (self.fns.free_mem)(self.device, self.readback_mem, ptr::null());
            }
            (self.fns.destroy_cmd_pool)(self.device, self.cmd_pool, ptr::null());
            (self.fns.destroy_device)(self.device, ptr::null());
            (self.fns.destroy_instance)(self.instance, ptr::null());
            let _ = dlclose(self.lib_handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn vulkan_compute_abi_sizes_and_spirv_header() {
        assert_eq!(size_of::<VkImageViewCreateInfo>(), 80);
        assert_eq!(size_of::<VkSamplerCreateInfo>(), 80);
        assert_eq!(size_of::<VkShaderModuleCreateInfo>(), 40);
        assert_eq!(size_of::<VkPipelineShaderStageCreateInfo>(), 48);
        assert_eq!(size_of::<VkComputePipelineCreateInfo>(), 96);
        assert_eq!(size_of::<VkDescriptorSetLayoutBinding>(), 24);
        assert_eq!(size_of::<VkDescriptorSetLayoutCreateInfo>(), 32);
        assert_eq!(size_of::<VkPushConstantRange>(), 12);
        assert_eq!(size_of::<VkPipelineLayoutCreateInfo>(), 48);
        assert_eq!(size_of::<VkDescriptorPoolSize>(), 8);
        assert_eq!(size_of::<VkDescriptorPoolCreateInfo>(), 40);
        assert_eq!(size_of::<VkDescriptorSetAllocateInfo>(), 40);
        assert_eq!(size_of::<VkDescriptorImageInfo>(), 24);
        assert_eq!(size_of::<VkWriteDescriptorSet>(), 64);
        assert_eq!(size_of::<HdrComputePushConstants>(), 64);
        assert!(!crate::hdr_shader::HDR_COMPOSITE_SPIRV.is_empty());
        assert_eq!(crate::hdr_shader::HDR_COMPOSITE_SPIRV[0], 0x0723_0203);
    }
}
