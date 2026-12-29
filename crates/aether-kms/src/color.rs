//! Declarative hardware color pipeline and deterministic software tone-mapping fallback
//! supporting sRGB, BT.2020 PQ (SMPTE ST 2084), and BT.2020 HLG (ITU-R BT.2100).

use aether_wire::{ColorMeta, ColorSpace};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RgbF32 {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayColorCaps {
    pub color_space: ColorSpace,
    pub max_luminance_nits: u32,
    pub sdr_white_nits: u32,
    pub supports_hw_colorop: bool,
}

impl DisplayColorCaps {
    pub fn sdr_srgb() -> Self {
        Self {
            color_space: ColorSpace::Srgb,
            max_luminance_nits: 250,
            sdr_white_nits: 203,
            supports_hw_colorop: false,
        }
    }

    pub fn hdr_pq_1000() -> Self {
        Self {
            color_space: ColorSpace::Bt2020Pq,
            max_luminance_nits: 1000,
            sdr_white_nits: 203,
            supports_hw_colorop: true,
        }
    }
}

/// Declarative color pipeline operations mappable to DRM colorop properties or software fallback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColorPipelineOp {
    Eotf(ColorSpace),
    /// 3x3 row-major linear gamut conversion matrix.
    Matrix3x3([f32; 9]),
    /// Linear luminance scale factor (e.g. SDR-in-HDR reference white).
    LuminanceScale(f32),
    /// Perceptual highlight roll-off from source peak nits into target display peak nits.
    ToneMap { src_peak_nits: f32, dst_peak_nits: f32 },
    Oetf(ColorSpace),
}

// ITU-R BT.2020 -> BT.709/sRGB linear gamut matrix (D65 white point).
const BT2020_TO_BT709: [f32; 9] = [
    1.660_491, -0.587_641, -0.072_850,
    -0.124_550, 1.132_900, -0.008_349,
    -0.018_151, -0.100_579, 1.118_730,
];

// ITU-R BT.709/sRGB -> BT.2020 linear gamut matrix (D65 white point).
const BT709_TO_BT2020: [f32; 9] = [
    0.627_404, 0.329_283, 0.043_313,
    0.069_097, 0.919_540, 0.011_362,
    0.016_391, 0.088_013, 0.895_595,
];

#[derive(Debug, Clone)]
pub struct ColorPipeline {
    pub ops: Vec<ColorPipelineOp>,
    pub hw_offload_eligible: bool,
}

impl ColorPipeline {
    /// Builds a declarative pipeline converting `src` surface color metadata to `dst` display caps.
    pub fn build(src: ColorMeta, dst: DisplayColorCaps) -> Self {
        if src.color_space == dst.color_space && src.max_luminance_nits <= dst.max_luminance_nits {
            return Self {
                ops: Vec::new(),
                hw_offload_eligible: dst.supports_hw_colorop,
            };
        }

        let mut ops = Vec::with_capacity(5);
        ops.push(ColorPipelineOp::Eotf(src.color_space));

        // Normalize into display-referred linear nits (1.0 == 10000 nits for PQ, 1.0 == sdr_white for sRGB).
        let src_peak = src.max_luminance_nits.max(80) as f32;
        let dst_peak = dst.max_luminance_nits.max(80) as f32;
        let sdr_white = dst.sdr_white_nits.max(80) as f32;

        // Convert linear signal to absolute nits.
        match src.color_space {
            ColorSpace::Srgb => ops.push(ColorPipelineOp::LuminanceScale(sdr_white)),
            ColorSpace::Bt2020Pq => ops.push(ColorPipelineOp::LuminanceScale(10_000.0)),
            ColorSpace::Bt2020Hlg => ops.push(ColorPipelineOp::LuminanceScale(1_000.0)),
            ColorSpace::ScRgbLinear => ops.push(ColorPipelineOp::LuminanceScale(80.0)),
        }

        // Gamut conversion if primaries differ.
        match (src.color_space, dst.color_space) {
            (ColorSpace::Bt2020Pq | ColorSpace::Bt2020Hlg, ColorSpace::Srgb | ColorSpace::ScRgbLinear) => {
                ops.push(ColorPipelineOp::Matrix3x3(BT2020_TO_BT709));
            }
            (ColorSpace::Srgb | ColorSpace::ScRgbLinear, ColorSpace::Bt2020Pq | ColorSpace::Bt2020Hlg) => {
                ops.push(ColorPipelineOp::Matrix3x3(BT709_TO_BT2020));
            }
            _ => {}
        }

        // Tone map if source peak luminance exceeds destination display peak.
        if src_peak > dst_peak {
            ops.push(ColorPipelineOp::ToneMap {
                src_peak_nits: src_peak,
                dst_peak_nits: dst_peak,
            });
        }

        // Scale from absolute nits into destination OETF normalized domain [0, 1].
        match dst.color_space {
            ColorSpace::Srgb => ops.push(ColorPipelineOp::LuminanceScale(1.0 / dst_peak)),
            ColorSpace::Bt2020Pq => ops.push(ColorPipelineOp::LuminanceScale(1.0 / 10_000.0)),
            ColorSpace::Bt2020Hlg => ops.push(ColorPipelineOp::LuminanceScale(1.0 / 1_000.0)),
            ColorSpace::ScRgbLinear => ops.push(ColorPipelineOp::LuminanceScale(1.0 / 80.0)),
        }

        ops.push(ColorPipelineOp::Oetf(dst.color_space));

        Self {
            ops,
            hw_offload_eligible: dst.supports_hw_colorop,
        }
    }

    #[inline]
    pub fn transform_rgb(&self, mut c: RgbF32) -> RgbF32 {
        for op in &self.ops {
            c = match *op {
                ColorPipelineOp::Eotf(cs) => RgbF32 {
                    r: eotf(cs, c.r),
                    g: eotf(cs, c.g),
                    b: eotf(cs, c.b),
                },
                ColorPipelineOp::Matrix3x3(m) => RgbF32 {
                    r: (m[0] * c.r + m[1] * c.g + m[2] * c.b).max(0.0),
                    g: (m[3] * c.r + m[4] * c.g + m[5] * c.b).max(0.0),
                    b: (m[6] * c.r + m[7] * c.g + m[8] * c.b).max(0.0),
                },
                ColorPipelineOp::LuminanceScale(s) => RgbF32 {
                    r: c.r * s,
                    g: c.g * s,
                    b: c.b * s,
                },
                ColorPipelineOp::ToneMap {
                    src_peak_nits,
                    dst_peak_nits,
                } => tone_map_nits(c, src_peak_nits, dst_peak_nits),
                ColorPipelineOp::Oetf(cs) => RgbF32 {
                    r: oetf(cs, c.r),
                    g: oetf(cs, c.g),
                    b: oetf(cs, c.b),
                },
            };
        }
        RgbF32 {
            r: c.r.clamp(0.0, 1.0),
            g: c.g.clamp(0.0, 1.0),
            b: c.b.clamp(0.0, 1.0),
        }
    }

    /// Executes deterministic software fallback over ARGB8888 pixels.
    pub fn apply_argb8888(&self, src: &[u32], dst: &mut [u32]) {
        assert_eq!(src.len(), dst.len());
        if self.ops.is_empty() {
            dst.copy_from_slice(src);
            return;
        }
        const INV255: f32 = 1.0 / 255.0;
        for (&px, out) in src.iter().zip(dst.iter_mut()) {
            let a = px & 0xFF00_0000;
            let rgb = RgbF32 {
                r: ((px >> 16) & 0xFF) as f32 * INV255,
                g: ((px >> 8) & 0xFF) as f32 * INV255,
                b: (px & 0xFF) as f32 * INV255,
            };
            let mapped = self.transform_rgb(rgb);
            let r = (mapped.r * 255.0 + 0.5) as u32;
            let g = (mapped.g * 255.0 + 0.5) as u32;
            let b = (mapped.b * 255.0 + 0.5) as u32;
            *out = a | (r << 16) | (g << 8) | b;
        }
    }
}

#[inline]
fn eotf(cs: ColorSpace, v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0);
    match cs {
        ColorSpace::Srgb => {
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        }
        ColorSpace::Bt2020Pq => {
            // SMPTE ST 2084 EOTF -> [0, 1] representing [0, 10000 nits].
            const M1: f32 = 0.159_301_76;
            const M2: f32 = 78.843_75;
            const C1: f32 = 0.835_937_5;
            const C2: f32 = 18.851_562_5;
            const C3: f32 = 18.687_5;
            let p = x.powf(1.0 / M2);
            let num = (p - C1).max(0.0);
            let den = (C2 - C3 * p).max(1e-7);
            (num / den).powf(1.0 / M1)
        }
        ColorSpace::Bt2020Hlg => {
            // ITU-R BT.2100 HLG inverse OETF -> [0, 1].
            const A: f32 = 0.178_832_77;
            const B: f32 = 0.284_668_92;
            const C: f32 = 0.559_910_73;
            if x <= 0.5 {
                (x * x) / 3.0
            } else {
                (((x - C) / A).exp() + B) / 12.0
            }
        }
        ColorSpace::ScRgbLinear => v.max(0.0),
    }
}

#[inline]
fn oetf(cs: ColorSpace, v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0);
    match cs {
        ColorSpace::Srgb => {
            if x <= 0.003_130_8 {
                x * 12.92
            } else {
                1.055 * x.powf(1.0 / 2.4) - 0.055
            }
        }
        ColorSpace::Bt2020Pq => {
            const M1: f32 = 0.159_301_76;
            const M2: f32 = 78.843_75;
            const C1: f32 = 0.835_937_5;
            const C2: f32 = 18.851_562_5;
            const C3: f32 = 18.687_5;
            let y = x.powf(M1);
            ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
        }
        ColorSpace::Bt2020Hlg => {
            const A: f32 = 0.178_832_77;
            const B: f32 = 0.284_668_92;
            const C: f32 = 0.559_910_73;
            if x <= 1.0 / 12.0 {
                (3.0 * x).sqrt()
            } else {
                A * (12.0 * x - B).ln() + C
            }
        }
        ColorSpace::ScRgbLinear => v.max(0.0),
    }
}

/// Luminance-preserving extended Reinhard tone mapper in absolute nits.
#[inline]
fn tone_map_nits(c: RgbF32, src_peak: f32, dst_peak: f32) -> RgbF32 {
    let lum = 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
    if lum <= 1e-6 {
        return RgbF32 {
            r: 0.0,
            g: 0.0,
            b: 0.0,
        };
    }
    let l_norm = lum / dst_peak;
    let w_norm = (src_peak / dst_peak).max(1.0);
    let mapped_norm = (l_norm * (1.0 + l_norm / (w_norm * w_norm))) / (1.0 + l_norm);
    let scale = (mapped_norm * dst_peak) / lum;
    RgbF32 {
        r: (c.r * scale).min(dst_peak),
        g: (c.g * scale).min(dst_peak),
        b: (c.b * scale).min(dst_peak),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_pq_to_sdr_tone_mapping_monotonic_and_bounded() {
        let src = ColorMeta {
            color_space: ColorSpace::Bt2020Pq,
            max_luminance_nits: 1000,
            sdr_white_nits: 203,
        };
        let pipe = ColorPipeline::build(src, DisplayColorCaps::sdr_srgb());
        assert!(!pipe.ops.is_empty());

        // Monotonic gray ramp from black to 1000 nits PQ (~0.75 PQ code value).
        let mut prev = -1.0f32;
        for step in 0..=10 {
            let v = step as f32 * 0.075;
            let out = pipe.transform_rgb(RgbF32 { r: v, g: v, b: v });
            assert!(out.r >= prev && out.r <= 1.0);
            assert!((out.r - out.g).abs() < 1e-4);
            prev = out.r;
        }
        assert!(prev > 0.85 && prev <= 1.0);
    }

    #[test]
    fn sdr_in_hdr_preserves_reference_white() {
        let src = ColorMeta::default(); // sRGB
        let dst = DisplayColorCaps::hdr_pq_1000(); // sdr_white = 203 nits
        let pipe = ColorPipeline::build(src, dst);
        let white = pipe.transform_rgb(RgbF32 {
            r: 1.0,
            g: 1.0,
            b: 1.0,
        });
        // 203 nits in ST.2084 PQ is ~0.5807.
        assert!((white.r - 0.5807).abs() < 0.02, "got {}", white.r);
    }

    #[test]
    fn hlg_to_srgb_argb8888_fallback() {
        let src = ColorMeta {
            color_space: ColorSpace::Bt2020Hlg,
            max_luminance_nits: 1000,
            sdr_white_nits: 203,
        };
        let pipe = ColorPipeline::build(src, DisplayColorCaps::sdr_srgb());
        let input = [0xFF00_0000u32, 0xFF80_8080, 0xFFFF_FFFF];
        let mut output = [0u32; 3];
        pipe.apply_argb8888(&input, &mut output);
        assert_eq!(output[0], 0xFF00_0000);
        assert!(output[1] > 0xFF00_0000 && output[1] < output[2]);
        assert_eq!(output[2] & 0xFF00_0000, 0xFF00_0000);
    }
}
