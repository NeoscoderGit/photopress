//! WebP `Encoder` adapter over the `webp` crate (libwebp, lossy, fallback codec D6).

use photopress_core::ports::Encoder;
use photopress_domain::{CompressSettings, PixelBuf, PortError};

use crate::jpeg_preview::encode_jpeg_preview;

fn fail(step: &'static str) -> PortError {
    PortError::EncodeFailed { step }
}

/// Maps the engine level to libwebp's 0-100 quality (identity, clamped).
pub const fn level_to_webp_quality(level: u8) -> u8 {
    if level > 100 {
        100
    } else {
        level
    }
}

/// Lossy WebP encoder. Stateless.
#[derive(Debug, Default, Clone, Copy)]
pub struct WebpEncoder;

impl WebpEncoder {
    pub const fn new() -> Self {
        WebpEncoder
    }
}

impl Encoder for WebpEncoder {
    fn encode(&self, src: &PixelBuf, settings: &CompressSettings) -> Result<Vec<u8>, PortError> {
        let expected = u64::from(src.width) * u64::from(src.height) * 3;
        if !src.is_packed_rgb8()
            || src.width == 0
            || src.height == 0
            || u64::try_from(src.data.len()).ok() != Some(expected)
        {
            return Err(fail("webp_input"));
        }
        let quality = f32::from(level_to_webp_quality(settings.avif_level));
        let mem = webp::Encoder::from_rgb(&src.data, src.width, src.height)
            .encode_simple(false, quality)
            .map_err(|_| fail("webp_encode"))?;
        Ok(mem.to_vec())
    }

    fn encode_jpeg(&self, src: &PixelBuf, quality: u8) -> Result<Vec<u8>, PortError> {
        encode_jpeg_preview(src, quality)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: u32, h: u32) -> PixelBuf {
        let mut data = Vec::new();
        let mut seed: u32 = 7;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let n = u8::try_from((seed >> 24) % 30).unwrap_or(0);
                data.push(u8::try_from(x % 200).unwrap_or(0).saturating_add(n));
                data.push(u8::try_from(y % 200).unwrap_or(0).saturating_add(n));
                data.push(100);
            }
        }
        PixelBuf::rgb8(w, h, data)
    }

    fn at(level: u8) -> CompressSettings {
        CompressSettings {
            avif_level: level,
            ..CompressSettings::default()
        }
    }

    #[test]
    fn riff_webp_header() {
        let b = WebpEncoder::new().encode(&img(64, 48), &at(35)).unwrap();
        assert_eq!(b.get(..4), Some(&b"RIFF"[..]));
        assert_eq!(b.get(8..12), Some(&b"WEBP"[..]));
    }

    #[test]
    fn deterministic_and_monotone() {
        let i = img(96, 96);
        let e = WebpEncoder::new();
        assert_eq!(
            e.encode(&i, &at(35)).unwrap(),
            e.encode(&i, &at(35)).unwrap()
        );
        let sizes: Vec<usize> = [10u8, 40, 75, 95]
            .iter()
            .map(|l| e.encode(&i, &at(*l)).unwrap().len())
            .collect();
        assert!(sizes.windows(2).all(|w| w[0] <= w[1]), "{sizes:?}");
    }

    #[test]
    fn rejects_bad_buffers() {
        let mut bad = img(8, 8);
        bad.data.pop();
        assert!(WebpEncoder::new().encode(&bad, &at(35)).is_err());
    }

    #[test]
    fn level_mapping_clamps() {
        assert_eq!(level_to_webp_quality(250), 100);
        assert_eq!(level_to_webp_quality(35), 35);
    }
}
