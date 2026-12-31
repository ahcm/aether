//! Hardware GPU compositor (`VulkanRenderer`) and damage-clipped HDR-aware
//! software fallback (`SoftwareRenderer`) unified behind `HybridRenderer`.

pub mod hdr_shader;
pub mod vk_sys;

use std::io;

use aether_kms::{ColorPipeline, DisplayColorCaps};
use aether_wire::{ColorMeta, Rect};

pub use vk_sys::{
    ExportedGpuTarget, GpuBorderRect, GpuKmsCompositor, GpuLayerSource, GpuSceneLayer,
    VulkanDevice, VulkanDeviceInfo, VulkanLayer, dmabuf_is_ready, is_dmabuf_fd,
};

#[derive(Debug, Clone)]
pub struct RendererCaps {
    pub backend_name: &'static str,
    pub device_name: String,
    pub supports_dmabuf_import: bool,
    pub supports_drm_modifiers: bool,
    pub supports_timeline_semaphores: bool,
}

pub struct CompositeLayer<'a> {
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_w: u32,
    pub dst_h: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub pixels: &'a [u32],
    pub color: ColorMeta,
    pub redact: bool,
}

pub trait FrameRenderer {
    fn capabilities(&self) -> RendererCaps;
    fn render_frame(
        &mut self,
        width: u32,
        height: u32,
        clear_color: u32,
        display_caps: DisplayColorCaps,
        layers: &[CompositeLayer<'_>],
        damage_clip: Option<Rect>,
        dst: &mut [u32],
    ) -> io::Result<()>;
}

/// Hardware Vulkan 1.2+ compositor using dynamic `libvulkan.so.1` loading.
pub struct VulkanRenderer {
    device: VulkanDevice,
}

impl VulkanRenderer {
    pub fn try_new() -> io::Result<Self> {
        Ok(Self {
            device: VulkanDevice::try_create()?,
        })
    }

    pub fn device(&self) -> &VulkanDevice {
        &self.device
    }
}

impl FrameRenderer for VulkanRenderer {
    fn capabilities(&self) -> RendererCaps {
        RendererCaps {
            backend_name: "vulkan",
            device_name: self.device.info.device_name.clone(),
            supports_dmabuf_import: self.device.info.supports_dmabuf_import,
            supports_drm_modifiers: self.device.info.supports_drm_modifiers,
            supports_timeline_semaphores: self.device.info.supports_timeline_semaphores,
        }
    }

    fn render_frame(
        &mut self,
        width: u32,
        height: u32,
        clear_color: u32,
        display_caps: DisplayColorCaps,
        layers: &[CompositeLayer<'_>],
        _damage_clip: Option<Rect>,
        dst: &mut [u32],
    ) -> io::Result<()> {
        // Pre-apply redaction or HDR color-pipeline fallback when needed before GPU upload.
        let mut scratch: Vec<Option<Vec<u32>>> = Vec::with_capacity(layers.len());
        for l in layers {
            if l.redact {
                scratch.push(Some(vec![0xFF00_0000u32; l.pixels.len()]));
            } else {
                let pipe = ColorPipeline::build(l.color, display_caps);
                if pipe.ops.is_empty() {
                    scratch.push(None);
                } else {
                    let mut mapped = vec![0u32; l.pixels.len()];
                    pipe.apply_argb8888(l.pixels, &mut mapped);
                    scratch.push(Some(mapped));
                }
            }
        }
        let vk_layers: Vec<VulkanLayer<'_>> = layers
            .iter()
            .zip(scratch.iter())
            .map(|(l, mapped)| VulkanLayer {
                dst_x: l.dst_x,
                dst_y: l.dst_y,
                dst_w: l.dst_w,
                dst_h: l.dst_h,
                src_w: l.src_w,
                src_h: l.src_h,
                pixels: mapped.as_deref().unwrap_or(l.pixels),
            })
            .collect();
        self.device
            .composite_layers_gpu(width, height, clear_color, &vk_layers, dst)
    }
}

/// Damage-clipped, color-pipeline-aware software fallback renderer.
pub struct SoftwareRenderer;

impl FrameRenderer for SoftwareRenderer {
    fn capabilities(&self) -> RendererCaps {
        RendererCaps {
            backend_name: "software-fallback",
            device_name: "cpu-argb8888".to_owned(),
            supports_dmabuf_import: false,
            supports_drm_modifiers: false,
            supports_timeline_semaphores: false,
        }
    }

    fn render_frame(
        &mut self,
        width: u32,
        height: u32,
        clear_color: u32,
        display_caps: DisplayColorCaps,
        layers: &[CompositeLayer<'_>],
        damage_clip: Option<Rect>,
        dst: &mut [u32],
    ) -> io::Result<()> {
        if dst.len() != (width as usize) * (height as usize) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "output framebuffer size mismatch",
            ));
        }
        let clip = damage_clip.unwrap_or(Rect {
            x: 0,
            y: 0,
            width,
            height,
        });
        let cx0 = clip.x.clamp(0, width as i32);
        let cy0 = clip.y.clamp(0, height as i32);
        let cx1 = clip.x.saturating_add(clip.width as i32).clamp(0, width as i32);
        let cy1 = clip.y.saturating_add(clip.height as i32).clamp(0, height as i32);

        // Clear only the damaged clip region.
        for y in cy0..cy1 {
            let row = (y as usize) * (width as usize);
            dst[row + cx0 as usize..row + cx1 as usize].fill(clear_color);
        }

        let mut mapped_buf = Vec::new();
        for l in layers {
            if l.src_w == 0 || l.src_h == 0 || l.dst_w == 0 || l.dst_h == 0 {
                continue;
            }
            let x0 = l.dst_x.max(cx0);
            let y0 = l.dst_y.max(cy0);
            let x1 = l.dst_x.saturating_add(l.dst_w as i32).min(cx1);
            let y1 = l.dst_y.saturating_add(l.dst_h as i32).min(cy1);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }

            let src_pixels: &[u32] = if l.redact {
                &[]
            } else {
                let pipe = ColorPipeline::build(l.color, display_caps);
                if pipe.ops.is_empty() {
                    l.pixels
                } else {
                    mapped_buf.resize(l.pixels.len(), 0);
                    pipe.apply_argb8888(l.pixels, &mut mapped_buf);
                    &mapped_buf
                }
            };

            let scale_1_to_1 = l.src_w == l.dst_w && l.src_h == l.dst_h;
            for dy in y0..y1 {
                let d_row = (dy as usize) * (width as usize);
                if l.redact {
                    dst[d_row + x0 as usize..d_row + x1 as usize].fill(0xFF00_0000);
                    continue;
                }
                let sy = if scale_1_to_1 {
                    (dy - l.dst_y) as usize
                } else {
                    (((dy - l.dst_y) as u64 * l.src_h as u64) / l.dst_h as u64) as usize
                };
                let s_row = sy * (l.src_w as usize);
                for dx in x0..x1 {
                    let sx = if scale_1_to_1 {
                        (dx - l.dst_x) as usize
                    } else {
                        (((dx - l.dst_x) as u64 * l.src_w as u64) / l.dst_w as u64) as usize
                    };
                    let px = src_pixels[s_row + sx];
                    let a = (px >> 24) & 0xFF;
                    if a == 0xFF {
                        dst[d_row + dx as usize] = px;
                    } else if a > 0 {
                        let bg = dst[d_row + dx as usize];
                        let inv = 255 - a;
                        let r = (((px >> 16) & 0xFF) * a + ((bg >> 16) & 0xFF) * inv) / 255;
                        let g = (((px >> 8) & 0xFF) * a + ((bg >> 8) & 0xFF) * inv) / 255;
                        let b = ((px & 0xFF) * a + (bg & 0xFF) * inv) / 255;
                        dst[d_row + dx as usize] = (0xFF << 24) | (r << 16) | (g << 8) | b;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Automatically selects `VulkanRenderer` when a Vulkan ICD is usable, falling back to `SoftwareRenderer`.
pub enum HybridRenderer {
    Vulkan(VulkanRenderer),
    Software(SoftwareRenderer),
}

impl HybridRenderer {
    pub fn auto() -> Self {
        match VulkanRenderer::try_new() {
            Ok(vk) => Self::Vulkan(vk),
            Err(_) => Self::Software(SoftwareRenderer),
        }
    }

    pub fn software() -> Self {
        Self::Software(SoftwareRenderer)
    }
}

impl FrameRenderer for HybridRenderer {
    fn capabilities(&self) -> RendererCaps {
        match self {
            Self::Vulkan(v) => v.capabilities(),
            Self::Software(s) => s.capabilities(),
        }
    }

    fn render_frame(
        &mut self,
        width: u32,
        height: u32,
        clear_color: u32,
        display_caps: DisplayColorCaps,
        layers: &[CompositeLayer<'_>],
        damage_clip: Option<Rect>,
        dst: &mut [u32],
    ) -> io::Result<()> {
        match self {
            Self::Vulkan(v) => {
                v.render_frame(width, height, clear_color, display_caps, layers, damage_clip, dst)
            }
            Self::Software(s) => {
                s.render_frame(width, height, clear_color, display_caps, layers, damage_clip, dst)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_renderer_composites_and_probes_vulkan() {
        let mut renderer = HybridRenderer::auto();
        let caps = renderer.capabilities();
        assert!(!caps.device_name.is_empty());

        let layer_pixels = vec![0xFF22_AA44u32; 16 * 16];
        let layers = [CompositeLayer {
            dst_x: 8,
            dst_y: 8,
            dst_w: 32,
            dst_h: 32,
            src_w: 16,
            src_h: 16,
            pixels: &layer_pixels,
            color: ColorMeta::default(),
            redact: false,
        }];
        let mut out = vec![0u32; 64 * 64];
        renderer
            .render_frame(
                64,
                64,
                0xFF10_1418,
                DisplayColorCaps::sdr_srgb(),
                &layers,
                None,
                &mut out,
            )
            .unwrap();
        assert_eq!(out[0], 0xFF10_1418);
        assert_eq!(out[16 * 64 + 16], 0xFF22_AA44);
    }

    #[test]
    fn software_renderer_damage_clip_preserves_undamaged_pixels() {
        let mut sw = SoftwareRenderer;
        let mut out = vec![0xFF55_5555u32; 32 * 32];
        let patch = vec![0xFFFF_0000u32; 8 * 8];
        let layers = [CompositeLayer {
            dst_x: 0,
            dst_y: 0,
            dst_w: 16,
            dst_h: 16,
            src_w: 8,
            src_h: 8,
            pixels: &patch,
            color: ColorMeta::default(),
            redact: false,
        }];
        sw.render_frame(
            32,
            32,
            0xFF00_0000,
            DisplayColorCaps::sdr_srgb(),
            &layers,
            Some(Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            }),
            &mut out,
        )
        .unwrap();
        // Inside damage clip: red. Outside damage clip: untouched 0xFF55_5555.
        assert_eq!(out[2 * 32 + 2], 0xFFFF_0000);
        assert_eq!(out[12 * 32 + 12], 0xFF55_5555);
    }

    #[test]
    fn gpu_kms_hdr_compute_composites_pq_and_alpha_when_vulkan_available() {
        let Ok(mut gpu) = GpuKmsCompositor::try_new_with_format(64, 64, true, false) else {
            return;
        };
        assert!(gpu.has_hdr_compute(), "HDR compute pipeline must compile cleanly");
        let shm_hdr = vec![0xFF80_8080u32; 32 * 32];
        let shm_alpha = vec![0x8020_40C0u32; 32 * 32];
        let layers = [
            GpuSceneLayer {
                src_w: 32,
                src_h: 32,
                dst_x: 0,
                dst_y: 0,
                dst_w: 64,
                dst_h: 64,
                source: GpuLayerSource::CpuPixels {
                    surface_id: 1,
                    commit_seq: 1,
                    buf_w: 32,
                    buf_h: 32,
                    pixels: &shm_hdr,
                    damage: None,
                },
                color: ColorMeta {
                    color_space: aether_wire::ColorSpace::Bt2020Pq,
                    max_luminance_nits: 1000,
                    sdr_white_nits: 203,
                },
                opaque: true,
            },
            GpuSceneLayer {
                src_w: 16,
                src_h: 32,
                dst_x: 16,
                dst_y: 16,
                dst_w: 16,
                dst_h: 32,
                source: GpuLayerSource::CpuPixels {
                    surface_id: 2,
                    commit_seq: 1,
                    buf_w: 32,
                    buf_h: 32,
                    pixels: &shm_alpha,
                    damage: None,
                },
                color: ColorMeta::default(),
                opaque: false,
            },
        ];
        gpu.composite_frame_hdr(
            0,
            0xFF10_1418,
            DisplayColorCaps::hdr_pq_1000(),
            &layers,
            &[],
        )
        .expect("HDR compute composite must succeed");
    }
}
