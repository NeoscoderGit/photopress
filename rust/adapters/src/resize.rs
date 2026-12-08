//! `Resizer` adapter over `fast_image_resize` (D4): Lanczos3, RGB8, never upscales.

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer as FirEngine};
use photopress_core::ports::Resizer;
use photopress_domain::{ErrorCode, PixelBuf, PortError};

const BYTES_PER_PIXEL: u64 = 3;

fn bad(step: &'static str) -> PortError {
    PortError::Domain {
        code: ErrorCode::CorruptImage,
        step,
    }
}

/// Lanczos3 downscaler for RGB8 `PixelBuf`s.
#[derive(Debug, Default, Clone, Copy)]
pub struct FirResizer;

impl FirResizer {
    pub const fn new() -> Self {
        FirResizer
    }
}

/// Target size: long edge `max_edge`, short edge rounded, at least 1.
fn target_size(w: u32, h: u32, max_edge: u32) -> Option<(u32, u32)> {
    let long = w.max(h);
    if long <= max_edge {
        return Some((w, h));
    }
    let scale = |side: u32| -> Option<u32> {
        let num = u64::from(side) * u64::from(max_edge) + u64::from(long) / 2;
        u32::try_from(num / u64::from(long)).ok().map(|v| v.max(1))
    };
    if w >= h {
        Some((max_edge, scale(h)?))
    } else {
        Some((scale(w)?, max_edge))
    }
}

impl FirResizer {
    fn resize_exact(&self, src: &PixelBuf, dw: u32, dh: u32) -> Result<PixelBuf, PortError> {
        let expected = u64::from(src.width) * u64::from(src.height) * BYTES_PER_PIXEL;
        if !src.is_packed_rgb8() || u64::try_from(src.data.len()).ok() != Some(expected) {
            return Err(bad("resize_len"));
        }
        if (dw, dh) == (src.width, src.height) {
            return Ok(src.clone());
        }
        let view = ImageRef::new(src.width, src.height, &src.data, PixelType::U8x3)
            .map_err(|_| bad("resize_src"))?;
        let mut dst = Image::new(dw, dh, PixelType::U8x3);
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
        FirEngine::new()
            .resize(&view, &mut dst, &opts)
            .map_err(|_| bad("resize"))?;
        Ok(PixelBuf::rgb8(dw, dh, dst.into_vec()))
    }
}

impl Resizer for FirResizer {
    fn resize(&self, src: &PixelBuf, max_edge: u32) -> Result<PixelBuf, PortError> {
        if max_edge == 0 || src.width == 0 || src.height == 0 {
            return Err(bad("resize_dims"));
        }
        let (dw, dh) = target_size(src.width, src.height, max_edge).ok_or(bad("resize_dims"))?;
        self.resize_exact(src, dw, dh)
    }

    fn resize_to(&self, src: &PixelBuf, width: u32, height: u32) -> Result<PixelBuf, PortError> {
        if width == 0 || height == 0 || src.width == 0 || src.height == 0 {
            return Err(bad("resize_dims"));
        }
        if src.width <= width && src.height <= height {
            return self.resize_exact(src, src.width, src.height);
        }
        self.resize_exact(src, width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, v: u8) -> PixelBuf {
        let n = usize::try_from(w * h * 3).unwrap();
        PixelBuf::rgb8(w, h, vec![v; n])
    }

    #[test]
    fn landscape_long_edge_capped_aspect_kept() {
        let out = FirResizer.resize(&flat(400, 300, 90), 100).unwrap();
        assert_eq!((out.width, out.height), (100, 75));
        assert_eq!(out.data.len(), 100 * 75 * 3);
    }

    #[test]
    fn resize_to_lands_on_the_exact_size() {
        let out = FirResizer
            .resize_to(&flat(1941, 508, 90), 1920, 502)
            .unwrap();
        assert_eq!((out.width, out.height), (1920, 502));
        // already within both sides: unchanged
        let src = flat(64, 48, 7);
        assert_eq!(FirResizer.resize_to(&src, 100, 100).unwrap(), src);
        assert!(FirResizer.resize_to(&src, 0, 10).is_err());
    }

    #[test]
    fn portrait_long_edge_capped() {
        let out = FirResizer.resize(&flat(300, 400, 90), 200).unwrap();
        assert_eq!((out.width, out.height), (150, 200));
    }

    #[test]
    fn never_upscales() {
        let src = flat(64, 48, 7);
        let out = FirResizer.resize(&src, 1280).unwrap();
        assert_eq!(out, src);
        let exact = FirResizer.resize(&src, 64).unwrap();
        assert_eq!(exact, src);
    }

    #[test]
    fn extreme_aspect_keeps_one_pixel() {
        let out = FirResizer.resize(&flat(1000, 2, 5), 10).unwrap();
        assert_eq!((out.width, out.height), (10, 1));
    }

    #[test]
    fn flat_colour_preserved() {
        let out = FirResizer.resize(&flat(200, 200, 123), 50).unwrap();
        assert!(out.data.iter().all(|&b| (122..=124).contains(&b)));
    }

    #[test]
    fn deterministic() {
        let a = FirResizer.resize(&flat(120, 80, 33), 40).unwrap();
        let b = FirResizer.resize(&flat(120, 80, 33), 40).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn bad_inputs_rejected() {
        assert!(FirResizer.resize(&flat(10, 10, 1), 0).is_err());
        let short = PixelBuf::rgb8(10, 10, vec![0; 5]);
        assert!(FirResizer.resize(&short, 5).is_err());
        let empty = PixelBuf::rgb8(0, 0, vec![]);
        assert!(FirResizer.resize(&empty, 5).is_err());
    }
}
