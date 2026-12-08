//! JPEG preview encoder (D7): pure Rust `jpeg-encoder`, RGB8 in, baseline JPEG out.

use jpeg_encoder::{ColorType, Encoder as JpegInner};
use photopress_domain::{PixelBuf, PortError};

fn fail(step: &'static str) -> PortError {
    PortError::EncodeFailed { step }
}

/// Encodes tightly packed RGB8 `src` as a JPEG at `quality` (clamped to 1..=100).
pub fn encode_jpeg_preview(src: &PixelBuf, quality: u8) -> Result<Vec<u8>, PortError> {
    let w = u16::try_from(src.width).map_err(|_| fail("jpeg_dims"))?;
    let h = u16::try_from(src.height).map_err(|_| fail("jpeg_dims"))?;
    let expected = u64::from(src.width) * u64::from(src.height) * 3;
    if !src.is_packed_rgb8()
        || w == 0
        || h == 0
        || u64::try_from(src.data.len()).ok() != Some(expected)
    {
        return Err(fail("jpeg_input"));
    }
    let mut out = Vec::new();
    JpegInner::new(&mut out, quality.clamp(1, 100))
        .encode(&src.data, w, h, ColorType::Rgb)
        .map_err(|_| fail("jpeg_encode"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JpegDecoder;
    use photopress_core::ports::Decoder;
    use photopress_domain::ImageFormat;

    fn gradient(w: u32, h: u32) -> PixelBuf {
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                data.push(u8::try_from(x % 256).unwrap_or(0));
                data.push(u8::try_from(y % 256).unwrap_or(0));
                data.push(90);
            }
        }
        PixelBuf::rgb8(w, h, data)
    }

    #[test]
    fn roundtrips_through_decoder() {
        let bytes = encode_jpeg_preview(&gradient(40, 24), 70).unwrap();
        assert_eq!(bytes.get(..2), Some(&[0xFF, 0xD8][..]));
        let (back, _) = JpegDecoder::new()
            .decode(&bytes, ImageFormat::Jpeg)
            .unwrap();
        assert_eq!((back.width, back.height), (40, 24));
    }

    #[test]
    fn deterministic_and_quality_monotone() {
        let img = gradient(64, 64);
        let a = encode_jpeg_preview(&img, 70).unwrap();
        assert_eq!(a, encode_jpeg_preview(&img, 70).unwrap());
        let lo = encode_jpeg_preview(&img, 20).unwrap().len();
        let hi = encode_jpeg_preview(&img, 95).unwrap().len();
        assert!(lo < hi);
    }

    #[test]
    fn rejects_bad_input() {
        let mut bad = gradient(4, 4);
        bad.data.pop();
        assert!(encode_jpeg_preview(&bad, 70).is_err());
        let empty = PixelBuf::rgb8(0, 0, Vec::new());
        assert!(encode_jpeg_preview(&empty, 70).is_err());
        let wide = PixelBuf::rgb8(70_000, 1, Vec::new());
        assert!(encode_jpeg_preview(&wide, 70).is_err());
    }
}
