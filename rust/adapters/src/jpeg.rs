//! `Decoder` adapter (D2, D3, D6, D8): streaming input, smallest DCT scale whose
//! long edge >= target, EXIF parse. A source is never rejected for resolution or
//! file size; memory is bounded by the decode path:
//!
//! 1. `jpeg_turbo` (libjpeg scanline decode, scale up to 1/8, strip reduction);
//! 2. a progressive file whose coefficient memory would exceed the budget goes to
//!    `jpeg_dc` (DC scans only, 1/8 scale, pure Rust).
//!
//! Output pixels are always tightly packed RGB8 (3 bytes per pixel).

use std::io::{Cursor, Read, SeekFrom};
use std::panic::{catch_unwind, UnwindSafe};

use photopress_core::ports::{Decoder, FramedDecode, ReadSeek};
use photopress_domain::{CaptureExif, ImageFormat, Orientation, OutputFrame, PixelBuf, PortError};

use crate::exif::parse_jpeg_exif;
use crate::jpeg_dc::decode_dc;
use crate::jpeg_strip::ScaleTarget;
use crate::jpeg_turbo::{self, Outcome};

/// Coefficient memory (bytes) a multi-scan JPEG may use before the DC-only
/// fallback takes over: keeps the decode peak well under the 100 MB budget
/// (about an 18 MP progressive 4:2:0 photo).
const COEFFICIENT_BUDGET: u64 = 56 * 1024 * 1024;

/// Bytes read up front to find the EXIF APP1 segment (the spec caps a segment at 64 KiB).
const EXIF_PREFIX: u64 = 256 * 1024;

fn corrupt(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

/// Runs `f`, mapping a panic inside the decoder to `CorruptImage` so one hostile
/// photo can never abort a batch (defence in depth next to the explicit checks).
fn contain_panic<T>(f: impl FnOnce() -> Result<T, PortError> + UnwindSafe) -> Result<T, PortError> {
    catch_unwind(f).unwrap_or_else(|_| Err(corrupt("jpeg_panic")))
}

/// Streaming baseline/progressive JPEG decoder with DCT scaling.
#[derive(Debug, Default, Clone, Copy)]
pub struct JpegDecoder;

impl JpegDecoder {
    pub const fn new() -> Self {
        JpegDecoder
    }
}

impl Decoder for JpegDecoder {
    fn decode(
        &self,
        bytes: &[u8],
        format: ImageFormat,
    ) -> Result<(PixelBuf, Orientation), PortError> {
        if format != ImageFormat::Jpeg {
            return Err(corrupt("unsupported_format"));
        }
        // Full resolution requested: no coefficient budget (callers opt in to the memory).
        let d = contain_panic(|| {
            decode_stream(
                &mut Cursor::new(bytes),
                ScaleTarget::Long(u32::MAX),
                u64::MAX,
            )
        })?;
        Ok((d.pixels, d.orientation))
    }

    fn decode_reduced(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        target_long_edge: u32,
    ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError> {
        if format != ImageFormat::Jpeg {
            return Err(corrupt("unsupported_format"));
        }
        let d = contain_panic(std::panic::AssertUnwindSafe(|| {
            decode_stream(
                source,
                ScaleTarget::Long(target_long_edge),
                COEFFICIENT_BUDGET,
            )
        }))?;
        Ok((d.pixels, d.orientation, d.exif))
    }

    fn decode_for_frame(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        frame: &OutputFrame,
    ) -> Result<FramedDecode, PortError> {
        if format != ImageFormat::Jpeg {
            return Err(corrupt("unsupported_format"));
        }
        contain_panic(std::panic::AssertUnwindSafe(|| {
            decode_stream(source, ScaleTarget::Frame(*frame), COEFFICIENT_BUDGET)
        }))
    }
}

fn rewind(source: &mut dyn ReadSeek) -> Result<(), PortError> {
    source
        .seek(SeekFrom::Start(0))
        .map(|_| ())
        .map_err(|_| corrupt("jpeg_seek"))
}

fn decode_stream(
    source: &mut dyn ReadSeek,
    target: impl Into<ScaleTarget>,
    coef_budget: u64,
) -> Result<FramedDecode, PortError> {
    let target = target.into();
    rewind(source)?;
    let mut prefix = Vec::new();
    source
        .take(EXIF_PREFIX)
        .read_to_end(&mut prefix)
        .map_err(|_| corrupt("jpeg_read"))?;
    let exif = parse_jpeg_exif(&prefix);
    drop(prefix);
    rewind(source)?;
    let (pixels, source_size) = match jpeg_turbo::decode(source, target, coef_budget)? {
        Outcome::Pixels(px, size) => (px, size),
        Outcome::OverBudget => {
            rewind(source)?;
            match decode_dc(source, target)? {
                Some(decoded) => decoded,
                None => {
                    // Multi-scan but not progressive (rare): no cheaper path exists.
                    rewind(source)?;
                    match jpeg_turbo::decode(source, target, u64::MAX)? {
                        Outcome::Pixels(px, size) => (px, size),
                        Outcome::OverBudget => return Err(corrupt("jpeg_decode")),
                    }
                }
            }
        }
    };
    Ok(FramedDecode {
        pixels,
        orientation: exif.orientation,
        exif,
        source_size: Some(source_size),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{gradient_jpeg, with_app1};
    use jpeg_encoder::{ColorType, Encoder};
    use photopress_core::ports::FramedDecode;
    use photopress_domain::ErrorCode;
    use std::io::Read;
    use std::time::{Duration, Instant};

    fn reduced(
        bytes: &[u8],
        target: u32,
    ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError> {
        JpegDecoder.decode_reduced(&mut Cursor::new(bytes), ImageFormat::Jpeg, target)
    }

    /// Smooth image with some texture, encoded progressive (multi-scan).
    fn progressive_jpeg(w: u16, h: u16) -> Vec<u8> {
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let t = u8::try_from((u32::from(x) * 7 + u32::from(y) * 3) % 251).unwrap_or(0);
                rgb.push(t);
                rgb.push(u8::try_from(u32::from(y) % 256).unwrap_or(0));
                rgb.push(u8::try_from((u32::from(x) / 2) % 256).unwrap_or(0));
            }
        }
        let mut out = Vec::new();
        let mut enc = Encoder::new(&mut out, 90);
        enc.set_progressive(true);
        enc.encode(&rgb, w, h, ColorType::Rgb).unwrap();
        out
    }

    #[test]
    fn full_decode_dimensions_and_len() {
        let (px, o) = JpegDecoder
            .decode(&gradient_jpeg(64, 48), ImageFormat::Jpeg)
            .unwrap();
        assert_eq!((px.width, px.height), (64, 48));
        assert_eq!(px.data.len(), 64 * 48 * 3);
        assert_eq!(o, Orientation::Up);
    }

    #[test]
    fn scale_picks_smallest_with_long_edge_at_least_target() {
        let jpg = gradient_jpeg(2560, 1920);
        let cases = [
            (640, 640),  // 1/4
            (641, 1280), // 1/2
            (321, 640),  // 1/4 (>= 321)
            (320, 320),  // 1/8
            (1, 320),    // smallest scale available
            (1280, 1280),
            (1281, 2560),
            (9999, 2560),
        ];
        for (target, long) in cases {
            let (px, ..) = reduced(&jpg, target).unwrap();
            assert_eq!(px.width, long, "target {target}");
            assert!(px.width >= target.min(2560));
            assert_eq!(
                px.data.len(),
                usize::try_from(px.width * px.height * 3).unwrap()
            );
        }
    }

    fn for_frame(bytes: &[u8]) -> FramedDecode {
        JpegDecoder
            .decode_for_frame(
                &mut Cursor::new(bytes),
                ImageFormat::Jpeg,
                &OutputFrame::default(),
            )
            .unwrap()
    }

    #[test]
    fn frame_decode_targets_the_fitted_long_edge_not_the_frame_long_edge() {
        // Spec "Reduced-size decode": 4000x3000 fits 1440x1080; decode >= 1440 and <= 2880.
        let d = for_frame(&gradient_jpeg(4000, 3000));
        assert_eq!(d.source_size, Some((4000, 3000)));
        assert_eq!((d.pixels.width, d.pixels.height), (2000, 1500));
        assert!((1440..=2880).contains(&d.pixels.width));
        // 3264x2448 fits 1440x1080: half scale (1632) is enough, full size is not needed.
        let d = for_frame(&gradient_jpeg(3264, 2448));
        assert_eq!(d.source_size, Some((3264, 2448)));
        assert_eq!((d.pixels.width, d.pixels.height), (1632, 1224));
    }

    #[test]
    fn frame_decode_of_a_progressive_and_a_portrait_source() {
        let d = for_frame(&progressive_jpeg(3264, 2448));
        assert_eq!((d.pixels.width, d.pixels.height), (1632, 1224));
        // stored 2448x3264 (portrait): the same fit, long edge 1440
        let d = for_frame(&gradient_jpeg(2448, 3264));
        assert_eq!(d.source_size, Some((2448, 3264)));
        assert_eq!((d.pixels.width, d.pixels.height), (1224, 1632));
    }

    #[test]
    fn frame_decode_of_a_panorama_scales_by_the_long_side() {
        // 8000x2000 fits 1920x480: 1/4 gives 2000 (>= 1920).
        let d = for_frame(&gradient_jpeg(8000, 2000));
        assert_eq!((d.pixels.width, d.pixels.height), (2000, 500));
    }

    #[test]
    fn portrait_uses_long_edge() {
        let jpg = gradient_jpeg(480, 640);
        let (px, ..) = reduced(&jpg, 320).unwrap();
        assert_eq!((px.width, px.height), (240, 320));
    }

    #[test]
    fn huge_declared_dimensions_end_in_corrupt_fast_not_too_large() {
        let mut jpg = gradient_jpeg(16, 16);
        let sof = jpg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        // SOF0: marker(2) len(2) precision(1) height(2) width(2)
        jpg[sof + 5..sof + 7].copy_from_slice(&60_000u16.to_be_bytes());
        jpg[sof + 7..sof + 9].copy_from_slice(&60_000u16.to_be_bytes());
        let start = Instant::now();
        let err = reduced(&jpg, 1280).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn huge_declared_progressive_dimensions_end_in_corrupt_fast() {
        let mut jpg = progressive_jpeg(64, 64);
        let sof = jpg.windows(2).position(|w| w == [0xFF, 0xC2]).unwrap();
        jpg[sof + 5..sof + 7].copy_from_slice(&60_000u16.to_be_bytes());
        jpg[sof + 7..sof + 9].copy_from_slice(&60_000u16.to_be_bytes());
        let start = Instant::now();
        let err = reduced(&jpg, 1280).unwrap_err();
        assert_eq!(err.code(), ErrorCode::CorruptImage);
        assert!(start.elapsed() < Duration::from_secs(2));
        // The DC-only path alone (forced) ends the same way, with tiny memory.
        let e = decode_stream(&mut Cursor::new(jpg.as_slice()), 1280, 0).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn truncated_files_error_not_panic() {
        let jpg = gradient_jpeg(128, 128);
        for cut in [0, 1, 2, 10, 100, jpg.len() / 2] {
            let e = reduced(jpg.get(..cut).unwrap(), 64).unwrap_err();
            assert_eq!(e.code(), ErrorCode::CorruptImage, "cut {cut}");
        }
        // Only the trailing EOI missing: all image data is present.
        assert!(reduced(jpg.get(..jpg.len() - 2).unwrap(), 64).is_ok());
    }

    #[test]
    fn garbage_and_empty_are_corrupt() {
        for bytes in [
            vec![],
            vec![0u8; 512],
            vec![0xFF; 512],
            b"not a jpeg".to_vec(),
        ] {
            let e = reduced(&bytes, 64).unwrap_err();
            assert_eq!(e.code(), ErrorCode::CorruptImage);
        }
    }

    #[test]
    fn corrupted_body_never_panics() {
        let jpg = gradient_jpeg(64, 64);
        for i in (0..jpg.len()).step_by(7) {
            let mut m = jpg.clone();
            m[i] ^= 0xA5;
            let _ = reduced(&m, 32);
        }
        let prog = progressive_jpeg(64, 64);
        for i in (0..prog.len()).step_by(11) {
            let mut m = prog.clone();
            m[i] ^= 0xA5;
            let _ = reduced(&m, 32);
            let _ = decode_stream(&mut Cursor::new(m.as_slice()), 32, 0);
        }
    }

    /// Minimal valid lossless JPEG (SOF3, 8x8, one component, all diffs zero).
    fn lossless_jpeg() -> Vec<u8> {
        let mut jpg = vec![0xFF, 0xD8];
        // DHT: class 0 id 0, one 1-bit code for symbol 0.
        jpg.extend_from_slice(&[0xFF, 0xC4, 0, 20, 0x00, 1]);
        jpg.extend_from_slice(&[0; 15]);
        jpg.push(0);
        // SOF3: precision 8, 8x8, one component 1x1.
        jpg.extend_from_slice(&[0xFF, 0xC3, 0, 11, 8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
        // SOS: predictor 1.
        jpg.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0x00, 1, 0, 0]);
        jpg.extend_from_slice(&[0; 8]);
        jpg.extend_from_slice(&[0xFF, 0xD9]);
        jpg
    }

    #[test]
    fn lossless_jpeg_is_corrupt_not_panic_or_garbage() {
        let e = reduced(&lossless_jpeg(), 32).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn decoder_panic_maps_to_corrupt_and_next_call_works() {
        let e = contain_panic::<()>(|| panic!("boom")).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CorruptImage);
        assert!(contain_panic(|| Ok(7)).is_ok());
        assert!(reduced(&gradient_jpeg(16, 16), 16).is_ok());
    }

    #[test]
    fn non_jpeg_format_rejected() {
        let jpg = gradient_jpeg(16, 16);
        for f in [ImageFormat::Heic, ImageFormat::Avif] {
            let e = JpegDecoder.decode(&jpg, f).unwrap_err();
            assert_eq!(e.code(), ErrorCode::CorruptImage);
        }
    }

    #[test]
    fn grayscale_expands_to_rgb() {
        let luma = vec![77u8; 32 * 32];
        let mut out = Vec::new();
        Encoder::new(&mut out, 90)
            .encode(&luma, 32, 32, ColorType::Luma)
            .unwrap();
        let (px, ..) = reduced(&out, 32).unwrap();
        assert_eq!(px.data.len(), 32 * 32 * 3);
        let first = px.data.chunks(3).next().unwrap();
        assert_eq!(first[0], first[1]);
        assert_eq!(first[1], first[2]);
    }

    #[test]
    fn exif_orientation_and_make_returned() {
        let mut tiff = b"II\x2a\0\x08\0\0\0".to_vec();
        // two entries: Make (inline "A\0\0\0"), Orientation = 6
        tiff.extend_from_slice(&[2, 0]);
        tiff.extend_from_slice(&[0x0F, 0x01, 2, 0, 2, 0, 0, 0, b'A', 0, 0, 0]);
        tiff.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        tiff.extend_from_slice(&[0, 0, 0, 0]);
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let jpg = with_app1(&gradient_jpeg(32, 32), &payload);
        let (_, o, exif) = reduced(&jpg, 32).unwrap();
        assert_eq!(o, Orientation::Right);
        assert_eq!(exif.orientation, Orientation::Right);
        assert_eq!(exif.make.as_deref(), Some("A"));
    }

    fn mean_abs_diff(a: &PixelBuf, b: &PixelBuf) -> f64 {
        assert_eq!((a.width, a.height), (b.width, b.height));
        let total: u64 = a
            .data
            .iter()
            .zip(&b.data)
            .map(|(x, y)| u64::from(x.abs_diff(*y)))
            .sum();
        f64::from(u32::try_from(total).unwrap()) / f64::from(u32::try_from(a.data.len()).unwrap())
    }

    #[test]
    fn progressive_decodes_within_budget_like_baseline() {
        let (w, h) = (200u16, 120u16);
        let prog = progressive_jpeg(w, h);
        let (px, ..) = reduced(&prog, 1280).unwrap();
        assert_eq!((px.width, px.height), (200, 120));
        assert_eq!(px.data.len(), 200 * 120 * 3);
    }

    #[test]
    fn dc_fallback_is_one_eighth_scale_and_close_to_dct_scaled_decode() {
        let prog = progressive_jpeg(256, 192);
        // Zero coefficient budget forces the DC-only path.
        let dc = decode_stream(&mut Cursor::new(prog.as_slice()), 1, 0)
            .unwrap()
            .pixels;
        assert_eq!((dc.width, dc.height), (32, 24));
        // libjpeg's own 1/8 DCT-scaled decode of the same file (budget unlimited).
        let reference = decode_stream(&mut Cursor::new(prog.as_slice()), 1, u64::MAX)
            .unwrap()
            .pixels;
        assert_eq!((reference.width, reference.height), (32, 24));
        assert!(mean_abs_diff(&dc, &reference) < 6.0);
    }

    #[test]
    fn dc_fallback_reads_only_the_leading_scans() {
        struct Counting<'a> {
            inner: Cursor<&'a [u8]>,
            read: usize,
        }
        impl Read for Counting<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.read += n;
                Ok(n)
            }
        }
        // Large enough that the AC scans dominate the file.
        let prog = progressive_jpeg(1024, 768);
        let mut c = Counting {
            inner: Cursor::new(prog.as_slice()),
            read: 0,
        };
        let px = decode_dc(&mut c, 1).unwrap().unwrap().0;
        assert_eq!((px.width, px.height), (128, 96));
        // BufReader reads in 64 KiB blocks; the DC scans are a small part of the file.
        assert!(c.read < prog.len(), "read {} of {}", c.read, prog.len());
    }

    #[test]
    fn dc_decoder_declines_baseline() {
        let jpg = gradient_jpeg(64, 64);
        assert!(decode_dc(&mut Cursor::new(jpg.as_slice()), 1)
            .unwrap()
            .is_none());
    }

    #[test]
    fn dc_fallback_truncated_is_corrupt() {
        let prog = progressive_jpeg(256, 192);
        for cut in [0, 5, 50, 300] {
            let e = decode_stream(&mut Cursor::new(prog.get(..cut).unwrap()), 1, 0).unwrap_err();
            assert_eq!(e.code(), ErrorCode::CorruptImage, "cut {cut}");
        }
    }
}
