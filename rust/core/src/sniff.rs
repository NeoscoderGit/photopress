//! Input format sniffer and decode dispatcher (add-native-image-input 2.2).
//! Magic bytes only; the decode port stays the only place that knows codec rules.
//! Unknown or too-short input is `UnsupportedFormat` (code 13), never `CorruptImage`.

use photopress_domain::{ImageFormat, Orientation, PixelBuf, PortError};

use crate::ports::Decoder;

/// Container formats recognised by signature. Most are not decodable yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    Jpeg,
    Png,
    WebP,
    Gif,
    Bmp,
    Tiff,
    Avif,
    Heic,
    Jxl,
}

impl InputFormat {
    /// The decode-port format for container types the Rust route can decode; `None` for
    /// platform-route (AVIF, HEIC) and deferred (JXL) formats. Whether the adapter has the
    /// codec compiled in (WebP) is the adapter's call (`UnsupportedFormat` when it has not).
    pub const fn decodable(self) -> Option<ImageFormat> {
        match self {
            InputFormat::Jpeg => Some(ImageFormat::Jpeg),
            InputFormat::Png => Some(ImageFormat::Png),
            InputFormat::WebP => Some(ImageFormat::Webp),
            InputFormat::Gif => Some(ImageFormat::Gif),
            InputFormat::Bmp => Some(ImageFormat::Bmp),
            InputFormat::Tiff => Some(ImageFormat::Tiff),
            InputFormat::Avif | InputFormat::Heic | InputFormat::Jxl => None,
        }
    }
}

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Identify the format from the first bytes of a file. Never panics on short input.
pub fn sniff(head: &[u8]) -> Result<InputFormat, PortError> {
    let starts = |sig: &[u8]| head.starts_with(sig);
    let at = |from: usize, to: usize| head.get(from..to);
    if starts(&[0xFF, 0xD8, 0xFF]) {
        return Ok(InputFormat::Jpeg);
    }
    if starts(&PNG_SIG) {
        return Ok(InputFormat::Png);
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return Ok(InputFormat::Gif);
    }
    if starts(b"BM") {
        return Ok(InputFormat::Bmp);
    }
    if starts(b"II*\0") || starts(b"MM\0*") {
        return Ok(InputFormat::Tiff);
    }
    if at(0, 4) == Some(b"RIFF") && at(8, 12) == Some(b"WEBP") {
        return Ok(InputFormat::WebP);
    }
    if starts(&[0xFF, 0x0A]) {
        return Ok(InputFormat::Jxl);
    }
    if at(4, 8) == Some(b"ftyp") {
        match at(8, 12) {
            Some(b"avif" | b"avis") => return Ok(InputFormat::Avif),
            Some(b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1") => {
                return Ok(InputFormat::Heic)
            }
            Some(b"jxl ") => return Ok(InputFormat::Jxl),
            _ => {}
        }
    }
    Err(PortError::UnsupportedFormat { step: "sniff" })
}

/// Sniff `bytes` and decode through the port at full size. The port route is chosen by
/// [`InputFormat::decodable`]; formats without one are `UnsupportedFormat`.
pub fn decode_dispatch<D: Decoder + ?Sized>(
    decoder: &D,
    bytes: &[u8],
) -> Result<(PixelBuf, Orientation), PortError> {
    match sniff(bytes)?.decodable() {
        Some(format) => decoder.decode(bytes, format),
        None => Err(PortError::UnsupportedFormat {
            step: "format_dispatch",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photopress_domain::ErrorCode;

    fn pad(mut v: Vec<u8>) -> Vec<u8> {
        v.resize(32, 0);
        v
    }

    fn ftyp(brand: &[u8; 4]) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 0x18];
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(brand);
        pad(v)
    }

    #[test]
    fn each_signature_is_recognised() {
        let mut riff = b"RIFF\x10\0\0\0WEBP".to_vec();
        riff.resize(32, 0);
        let cases: Vec<(Vec<u8>, InputFormat)> = vec![
            (pad(vec![0xFF, 0xD8, 0xFF, 0xE0]), InputFormat::Jpeg),
            (pad(PNG_SIG.to_vec()), InputFormat::Png),
            (riff, InputFormat::WebP),
            (pad(b"GIF87a".to_vec()), InputFormat::Gif),
            (pad(b"GIF89a".to_vec()), InputFormat::Gif),
            (pad(b"BM".to_vec()), InputFormat::Bmp),
            (pad(b"II*\0".to_vec()), InputFormat::Tiff),
            (pad(b"MM\0*".to_vec()), InputFormat::Tiff),
            (ftyp(b"avif"), InputFormat::Avif),
            (ftyp(b"avis"), InputFormat::Avif),
            (ftyp(b"heic"), InputFormat::Heic),
            (ftyp(b"mif1"), InputFormat::Heic),
            (pad(vec![0xFF, 0x0A]), InputFormat::Jxl),
            (ftyp(b"jxl "), InputFormat::Jxl),
        ];
        for (bytes, want) in cases {
            assert_eq!(sniff(&bytes).unwrap(), want);
        }
    }

    #[test]
    fn unknown_and_short_input_are_unsupported_not_panics() {
        let mut inputs: Vec<Vec<u8>> = vec![
            vec![],
            vec![0xFF],
            vec![0xFF, 0xD8],
            b"RIFF".to_vec(),
            b"RIFF\0\0\0\0WAV".to_vec(),
            b"\0\0\0\x18ftyp".to_vec(),
            ftyp(b"zzzz"),
            pad(b"hello world".to_vec()),
        ];
        inputs.push(vec![0; 64]);
        for bytes in inputs {
            let e = sniff(&bytes).unwrap_err();
            assert_eq!(e.code(), ErrorCode::UnsupportedFormat);
        }
    }

    struct JpegOnly;

    impl Decoder for JpegOnly {
        fn decode(
            &self,
            _: &[u8],
            format: ImageFormat,
        ) -> Result<(PixelBuf, Orientation), PortError> {
            assert_eq!(format, ImageFormat::Jpeg);
            Ok((PixelBuf::rgb8(1, 1, vec![0; 3]), Orientation::Up))
        }
        fn decode_reduced(
            &self,
            _: &mut dyn crate::ports::ReadSeek,
            _: ImageFormat,
            _: u32,
        ) -> Result<(PixelBuf, Orientation, photopress_domain::CaptureExif), PortError> {
            Err(PortError::DecodeFailed { step: "unused" })
        }
    }

    #[test]
    fn rust_route_formats_map_to_port_formats() {
        assert_eq!(InputFormat::Png.decodable(), Some(ImageFormat::Png));
        assert_eq!(InputFormat::WebP.decodable(), Some(ImageFormat::Webp));
        assert_eq!(InputFormat::Heic.decodable(), None);
        assert_eq!(InputFormat::Avif.decodable(), None);
        assert_eq!(InputFormat::Jxl.decodable(), None);
    }

    #[test]
    fn dispatch_keeps_jpeg_and_gives_13_for_platform_formats() {
        let jpeg = pad(vec![0xFF, 0xD8, 0xFF, 0xE0]);
        assert!(decode_dispatch(&JpegOnly, &jpeg).is_ok());
        for bytes in [
            ftyp(b"heic"),
            ftyp(b"avif"),
            pad(vec![0xFF, 0x0A]),
            vec![],
            vec![1, 2, 3],
        ] {
            let e = decode_dispatch(&JpegOnly, &bytes).unwrap_err();
            assert_eq!(e.code(), ErrorCode::UnsupportedFormat);
            assert_ne!(e.code(), ErrorCode::CorruptImage);
        }
    }
}
