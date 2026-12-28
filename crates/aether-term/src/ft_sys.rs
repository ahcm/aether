//! Dynamic FreeType2 loader (`dlopen("libfreetype.so.6")`) for anti-aliased
//! TrueType/OpenType glyph rasterization in `aether-term` with zero external crates.
//!
//! Field offsets verified against `/usr/include/freetype2/freetype/freetype.h` (64-bit LP64 ABI).

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::mem::transmute;
use std::path::Path;

const RTLD_NOW: c_int = 2;
const RTLD_LOCAL: c_int = 0;

const FT_LOAD_RENDER: i32 = 4;
const FT_PIXEL_MODE_MONO: u8 = 1;
const FT_PIXEL_MODE_GRAY: u8 = 2;

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

type FnInitFreeType = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnDoneFreeType = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnNewFace = unsafe extern "C" fn(*mut c_void, *const c_char, c_long, *mut *mut c_void) -> c_int;
type FnDoneFace = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnSetPixelSizes = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type FnGetCharIndex = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_uint;
type FnLoadGlyph = unsafe extern "C" fn(*mut c_void, c_uint, i32) -> c_int;

#[derive(Clone, Debug)]
pub struct RasterGlyph {
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub alpha: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
pub struct CellMetrics {
    pub cell_w: u32,
    pub cell_h: u32,
    pub baseline: i32,
}

struct FtFns {
    dl: *mut c_void,
    init: FnInitFreeType,
    done: FnDoneFreeType,
    new_face: FnNewFace,
    done_face: FnDoneFace,
    set_pixel_sizes: FnSetPixelSizes,
    get_char_index: FnGetCharIndex,
    load_glyph: FnLoadGlyph,
}

impl FtFns {
    fn load() -> Option<Self> {
        let lib_name = CStr::from_bytes_with_nul(b"libfreetype.so.6\0").ok()?;
        // SAFETY: `lib_name` is NUL-terminated; `dlopen` returns NULL on absence.
        let dl = unsafe { dlopen(lib_name.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if dl.is_null() {
            return None;
        }
        unsafe fn sym(dl: *mut c_void, name: &[u8]) -> Option<*mut c_void> {
            let p = unsafe { dlsym(dl, name.as_ptr().cast::<c_char>()) };
            if p.is_null() { None } else { Some(p) }
        }
        // SAFETY: All symbols match FreeType 2 C API signatures verified against `freetype.h`.
        let loaded = unsafe {
            (|| -> Option<Self> {
                Some(Self {
                    dl,
                    init: transmute::<*mut c_void, FnInitFreeType>(sym(dl, b"FT_Init_FreeType\0")?),
                    done: transmute::<*mut c_void, FnDoneFreeType>(sym(dl, b"FT_Done_FreeType\0")?),
                    new_face: transmute::<*mut c_void, FnNewFace>(sym(dl, b"FT_New_Face\0")?),
                    done_face: transmute::<*mut c_void, FnDoneFace>(sym(dl, b"FT_Done_Face\0")?),
                    set_pixel_sizes: transmute::<*mut c_void, FnSetPixelSizes>(sym(
                        dl,
                        b"FT_Set_Pixel_Sizes\0",
                    )?),
                    get_char_index: transmute::<*mut c_void, FnGetCharIndex>(sym(
                        dl,
                        b"FT_Get_Char_Index\0",
                    )?),
                    load_glyph: transmute::<*mut c_void, FnLoadGlyph>(sym(dl, b"FT_Load_Glyph\0")?),
                })
            })()
        };
        if loaded.is_none() {
            // SAFETY: `dl` is non-null from `dlopen`.
            unsafe {
                dlclose(dl);
            }
        }
        loaded
    }
}

/// Owned FreeType library + regular face (+ optional bold face).
pub struct FreeTypeFace {
    fns: FtFns,
    lib: *mut c_void,
    regular: *mut c_void,
    bold: Option<*mut c_void>,
    pixel_size: u32,
    metrics: CellMetrics,
}

impl FreeTypeFace {
    pub fn open(regular_path: &Path, bold_path: Option<&Path>, pixel_size: u32) -> Option<Self> {
        #[cfg(not(target_pointer_width = "64"))]
        {
            let _ = (regular_path, bold_path, pixel_size);
            return None;
        }
        #[cfg(target_pointer_width = "64")]
        {
            let fns = FtFns::load()?;
            let mut lib: *mut c_void = std::ptr::null_mut();
            // SAFETY: `lib` is a valid out-pointer for `FT_Init_FreeType`.
            if unsafe { (fns.init)(&mut lib) } != 0 || lib.is_null() {
                unsafe {
                    dlclose(fns.dl);
                }
                return None;
            }
            let reg_c = CString::new(regular_path.to_str()?).ok()?;
            let mut regular: *mut c_void = std::ptr::null_mut();
            // SAFETY: `lib` and `reg_c` are valid; `regular` receives the new face handle.
            if unsafe { (fns.new_face)(lib, reg_c.as_ptr(), 0, &mut regular) } != 0
                || regular.is_null()
            {
                unsafe {
                    (fns.done)(lib);
                    dlclose(fns.dl);
                }
                return None;
            }
            let bold = bold_path.and_then(|bp| {
                let c = CString::new(bp.to_str()?).ok()?;
                let mut bf: *mut c_void = std::ptr::null_mut();
                // SAFETY: `lib` and `c` are valid.
                if unsafe { (fns.new_face)(lib, c.as_ptr(), 0, &mut bf) } == 0 && !bf.is_null() {
                    Some(bf)
                } else {
                    None
                }
            });
            let mut face = Self {
                fns,
                lib,
                regular,
                bold,
                pixel_size: pixel_size.clamp(8, 96),
                metrics: CellMetrics {
                    cell_w: 8,
                    cell_h: 16,
                    baseline: 12,
                },
            };
            if !face.set_pixel_size(pixel_size) {
                return None;
            }
            Some(face)
        }
    }

    pub fn pixel_size(&self) -> u32 {
        self.pixel_size
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    pub fn has_bold_face(&self) -> bool {
        self.bold.is_some()
    }

    pub fn set_pixel_size(&mut self, pixel_size: u32) -> bool {
        let px = pixel_size.clamp(8, 96);
        // SAFETY: `self.regular` is a valid `FT_Face`.
        if unsafe { (self.fns.set_pixel_sizes)(self.regular, 0, px) } != 0 {
            return false;
        }
        if let Some(bf) = self.bold {
            // SAFETY: `bf` is a valid `FT_Face`.
            let _ = unsafe { (self.fns.set_pixel_sizes)(bf, 0, px) };
        }
        self.pixel_size = px;
        self.metrics = self.compute_metrics();
        true
    }

    fn compute_metrics(&self) -> CellMetrics {
        // SAFETY: Offsets verified against FreeType2 64-bit LP64 headers:
        // FT_FaceRec.size=160, FT_SizeRec.metrics=24,
        // FT_Size_Metrics.{ascender=24, descender=32, height=40, max_advance=48}.
        let (asc_26_6, desc_26_6, height_26_6, max_adv_26_6) = unsafe {
            let face_bytes = self.regular.cast::<u8>();
            let size_ptr = *(face_bytes.byte_add(160).cast::<*const u8>());
            if size_ptr.is_null() {
                return CellMetrics {
                    cell_w: (self.pixel_size * 3 / 5).max(4),
                    cell_h: (self.pixel_size + self.pixel_size / 5).max(8),
                    baseline: self.pixel_size as i32,
                };
            }
            let metrics = size_ptr.byte_add(24);
            let asc = *(metrics.byte_add(24).cast::<isize>());
            let desc = *(metrics.byte_add(32).cast::<isize>());
            let height = *(metrics.byte_add(40).cast::<isize>());
            let max_adv = *(metrics.byte_add(48).cast::<isize>());
            (asc, desc, height, max_adv)
        };

        // Measure advance of 'M' or '0' to get exact monospace cell width.
        let mut cell_w = 0u32;
        for probe in ['M', '0', 'W', 'a'] {
            // SAFETY: `self.regular` is valid.
            let gid = unsafe { (self.fns.get_char_index)(self.regular, probe as c_ulong) };
            if gid != 0 && unsafe { (self.fns.load_glyph)(self.regular, gid, 0) } == 0 {
                let adv = unsafe {
                    let glyph = *(self.regular.cast::<u8>().byte_add(152).cast::<*const u8>());
                    if glyph.is_null() {
                        0
                    } else {
                        *(glyph.byte_add(128).cast::<isize>())
                    }
                };
                if adv > 0 {
                    cell_w = ((adv + 32) >> 6).max(4) as u32;
                    break;
                }
            }
        }
        if cell_w == 0 {
            cell_w = (((max_adv_26_6 + 32) >> 6).max(4) as u32)
                .min(self.pixel_size.max(8));
        }

        let asc_px = ((asc_26_6 + 63) >> 6).max(1) as i32;
        let desc_px = ((-desc_26_6 + 63) >> 6).max(0) as i32;
        let h_from_metric = ((height_26_6 + 32) >> 6).max(1) as i32;
        let cell_h = h_from_metric.max(asc_px + desc_px).max(8) as u32;
        let extra = (cell_h as i32 - (asc_px + desc_px)).max(0);
        let baseline = asc_px + extra / 2;

        CellMetrics {
            cell_w,
            cell_h,
            baseline,
        }
    }

    /// Rasterizes `ch` from the regular or bold face. Returns `None` if the face lacks `ch`.
    pub fn rasterize(&self, ch: char, want_bold: bool) -> Option<RasterGlyph> {
        let face = if want_bold {
            self.bold.unwrap_or(self.regular)
        } else {
            self.regular
        };
        // SAFETY: `face` is a valid `FT_Face`.
        let gid = unsafe { (self.fns.get_char_index)(face, ch as c_ulong) };
        if gid == 0 {
            return None;
        }
        // SAFETY: `face` is valid; `FT_LOAD_RENDER` renders directly into `face->glyph->bitmap`.
        if unsafe { (self.fns.load_glyph)(face, gid, FT_LOAD_RENDER) } != 0 {
            return None;
        }
        // SAFETY: Offsets verified against FreeType2 64-bit LP64 headers:
        // FT_FaceRec.glyph=152, FT_GlyphSlotRec.{bitmap=152, bitmap_left=192, bitmap_top=196},
        // FT_Bitmap.{rows=0, width=4, pitch=8, buffer=16, pixel_mode=26}.
        unsafe {
            let glyph = *(face.cast::<u8>().byte_add(152).cast::<*const u8>());
            if glyph.is_null() {
                return None;
            }
            let bm = glyph.byte_add(152);
            let rows = *(bm.byte_add(0).cast::<u32>());
            let width = *(bm.byte_add(4).cast::<u32>());
            let pitch = *(bm.byte_add(8).cast::<i32>());
            let buffer = *(bm.byte_add(16).cast::<*const u8>());
            let pixel_mode = *bm.byte_add(26);
            let left = *(glyph.byte_add(192).cast::<i32>());
            let top = *(glyph.byte_add(196).cast::<i32>());

            let w = width as usize;
            let h = rows as usize;
            if w == 0 || h == 0 || buffer.is_null() {
                return Some(RasterGlyph {
                    width: 0,
                    height: 0,
                    left,
                    top,
                    alpha: Vec::new(),
                });
            }

            let abs_pitch = pitch.unsigned_abs() as usize;
            let mut alpha = vec![0u8; w * h];
            for y in 0..h {
                let src_row = if pitch >= 0 { y } else { h - 1 - y };
                let row_ptr = buffer.add(src_row * abs_pitch);
                match pixel_mode {
                    FT_PIXEL_MODE_GRAY => {
                        std::ptr::copy_nonoverlapping(row_ptr, alpha.as_mut_ptr().add(y * w), w);
                    }
                    FT_PIXEL_MODE_MONO => {
                        for x in 0..w {
                            let byte = *row_ptr.add(x / 8);
                            let bit = (byte >> (7 - (x & 7))) & 1;
                            alpha[y * w + x] = if bit != 0 { 255 } else { 0 };
                        }
                    }
                    _ => {}
                }
            }
            Some(RasterGlyph {
                width,
                height: rows,
                left,
                top,
                alpha,
            })
        }
    }
}

impl Drop for FreeTypeFace {
    fn drop(&mut self) {
        // SAFETY: Faces must be released before `FT_Done_FreeType` and `dlclose`.
        unsafe {
            if let Some(bf) = self.bold {
                (self.fns.done_face)(bf);
            }
            (self.fns.done_face)(self.regular);
            (self.fns.done)(self.lib);
            dlclose(self.fns.dl);
        }
    }
}
