//! Per-format decode routing (add-native-image-input 3.7). Core holds only the `Decoder` port
//! and the sniffer; this adapter maps the sniffed `ImageFormat` to the right codec module.
//! JPEG goes to `JpegDecoder` untouched; PNG, WebP (feature `webp`), GIF, BMP and TIFF stream
//! into the fitted frame. AVIF and HEIC are platform-route formats: `UnsupportedFormat` here.

use std::panic::{catch_unwind, AssertUnwindSafe};

use photopress_core::ports::{Decoder, FramedDecode, ReadSeek};
use photopress_domain::{CaptureExif, ImageFormat, Orientation, OutputFrame, PixelBuf, PortError};

use crate::decode_gif_bmp::{decode_bmp, decode_gif};
use crate::decode_png::decode_png;
use crate::decode_tiff::decode_tiff;
#[cfg(feature = "webp")]
use crate::decode_webp::decode_webp;
use crate::JpegDecoder;

fn unsupported(step: &'static str) -> PortError {
    PortError::UnsupportedFormat { step }
}

/// Runs a codec, mapping a panic inside it to `CorruptImage` (hostile input never aborts).
fn contained(
    f: impl FnOnce() -> Result<FramedDecode, PortError>,
) -> Result<FramedDecode, PortError> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(Err(PortError::DecodeFailed {
        step: "decode_panic",
    }))
}

/// The decoder the bindings use: JPEG plus every Rust-decodable still format.
#[derive(Debug, Default, Clone, Copy)]
pub struct FormatDecoder {
    jpeg: JpegDecoder,
}

impl FormatDecoder {
    pub const fn new() -> Self {
        FormatDecoder {
            jpeg: JpegDecoder::new(),
        }
    }
}

impl Decoder for FormatDecoder {
    fn decode(
        &self,
        bytes: &[u8],
        format: ImageFormat,
    ) -> Result<(PixelBuf, Orientation), PortError> {
        match format {
            ImageFormat::Jpeg => self.jpeg.decode(bytes, format),
            // Full-size decode of the streamed formats would break the memory bound.
            _ => Err(unsupported("decode_full")),
        }
    }

    fn decode_reduced(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        target_long_edge: u32,
    ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError> {
        if format == ImageFormat::Jpeg {
            return self.jpeg.decode_reduced(source, format, target_long_edge);
        }
        let square = OutputFrame {
            long_px: target_long_edge,
            short_px: target_long_edge,
        };
        let d = self.decode_for_frame(source, format, &square)?;
        Ok((d.pixels, d.orientation, d.exif))
    }

    fn decode_for_frame(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        frame: &OutputFrame,
    ) -> Result<FramedDecode, PortError> {
        match format {
            ImageFormat::Jpeg => self.jpeg.decode_for_frame(source, format, frame),
            ImageFormat::Png => contained(|| decode_png(source, frame)),
            ImageFormat::Gif => contained(|| decode_gif(source, frame)),
            ImageFormat::Bmp => contained(|| decode_bmp(source, frame)),
            ImageFormat::Tiff => contained(|| decode_tiff(source, frame)),
            #[cfg(feature = "webp")]
            ImageFormat::Webp => contained(|| decode_webp(source, frame)),
            #[cfg(not(feature = "webp"))]
            ImageFormat::Webp => Err(unsupported("webp_feature_off")),
            ImageFormat::Heic | ImageFormat::Avif => Err(unsupported("platform_format")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use photopress_domain::ErrorCode;

    use super::*;

    #[test]
    fn platform_formats_and_full_size_decode_are_unsupported() {
        let d = FormatDecoder::new();
        let frame = OutputFrame::default();
        for f in [ImageFormat::Heic, ImageFormat::Avif] {
            let e = d
                .decode_for_frame(&mut Cursor::new(vec![0u8; 16]), f, &frame)
                .unwrap_err();
            assert_eq!(e.code(), ErrorCode::UnsupportedFormat);
        }
        let e = d.decode(&[0u8; 16], ImageFormat::Png).unwrap_err();
        assert_eq!(e.code(), ErrorCode::UnsupportedFormat);
    }

    #[test]
    fn garbage_in_a_known_format_is_corrupt() {
        let d = FormatDecoder::new();
        let frame = OutputFrame::default();
        for f in [
            ImageFormat::Png,
            ImageFormat::Gif,
            ImageFormat::Bmp,
            ImageFormat::Tiff,
        ] {
            let e = d
                .decode_for_frame(&mut Cursor::new(vec![0x5Au8; 64]), f, &frame)
                .unwrap_err();
            assert_eq!(e.code(), ErrorCode::CorruptImage, "{f:?}");
        }
    }
}
