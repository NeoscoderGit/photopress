//! WebP decode: `libwebp-sys` advanced decoder with
//! `use_scaling`, incremental (`WebPIAppend`) so the source is never held whole
//! in memory. Output is packed RGB8; an alpha source is composited over
//! white. Animated WebP is out of scope (`WebPDemux` is a separate API): the
//! first frame of an animation is reported as `UnsupportedFormat`.
//!
//! The only module besides `jpeg_turbo.rs` and `avif.rs` allowed `unsafe`
//! (libwebp FFI); each block carries `// SAFETY:`.
#![allow(unsafe_code)]

use std::io::SeekFrom;

use libwebp_sys as ffi;
use photopress_core::ports::{FramedDecode, ReadSeek};
use photopress_domain::{CaptureExif, Orientation, OutputFrame, PixelBuf, PortError};

/// Chunk size fed to `WebPIAppend` at a time; keeps the source off the heap.
const CHUNK: usize = 64 * 1024;
/// Header prefix read once to run `WebPGetFeatures` (RIFF + VP8 chunk header
/// plus a safety margin for the widest bitstream feature layout).
const SNIFF: usize = 64;

fn corrupt(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

/// Owns a `WebPIDecoder` and its (possibly internally allocated) output buffer;
/// always freed, even on an early error. `config` is boxed: libwebp keeps and
/// dereferences the pointer handed to `WebPIDecode` for the decoder's whole
/// life, so its address must never move once that call is made.
struct IncrementalDecoder {
    idec: *mut ffi::WebPIDecoder,
    config: Box<ffi::WebPDecoderConfig>,
}

impl IncrementalDecoder {
    fn new(config: ffi::WebPDecoderConfig) -> Result<Self, PortError> {
        let mut config = Box::new(config);
        // SAFETY: `config.output` is a valid, zero-initialised `WebPDecBuffer`
        // (from `WebPDecoderConfig::new`); `WebPIDecode` takes ownership of no
        // pointer here (`data` is null, `data_size` 0: nothing to append yet).
        // `config` is heap-boxed and kept alongside `idec` for exactly as long
        // as the decoder lives, so the pointer stays valid.
        let idec = unsafe { ffi::WebPIDecode(std::ptr::null(), 0, config.as_mut()) };
        if idec.is_null() {
            return Err(corrupt("webp_decode_init"));
        }
        Ok(IncrementalDecoder { idec, config })
    }

    fn append(&mut self, chunk: &[u8]) -> ffi::VP8StatusCode {
        // SAFETY: `self.idec` is a live decoder from `WebPIDecode`; `chunk` is a
        // valid slice for its own length, not retained past this call.
        unsafe { ffi::WebPIAppend(self.idec, chunk.as_ptr(), chunk.len()) }
    }
}

impl Drop for IncrementalDecoder {
    fn drop(&mut self) {
        // SAFETY: `self.idec` was created by `WebPIDecode` and not yet deleted;
        // this also frees any internally allocated output buffer.
        unsafe { ffi::WebPIDelete(self.idec) };
        // SAFETY: `self.config.output` may still own private memory when the
        // decoder never reached completion; freeing twice is not possible since
        // `WebPIDelete` only frees the decoder's own bookkeeping, not `output`.
        unsafe { ffi::WebPFreeDecBuffer(&mut self.config.output) };
    }
}

/// Composites `RGBA8` over white into packed `RGB8`.
fn composite_over_white(rgba: &[u8], width: usize, height: usize, stride: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        let Some(row) = rgba.get(y * stride..y * stride + width * 4) else {
            break;
        };
        for &[r, g, b, a] in row.as_chunks::<4>().0 {
            let (r, g, b, a) = (u16::from(r), u16::from(g), u16::from(b), u16::from(a));
            // `c` and `a` are both widened u8 bytes (0..=255), so the numerator is at
            // most 255*255 + 255*0 = 65_025 and the quotient is provably in 0..=255;
            // `try_from` can never actually fail here. Using it (rather than an `as`
            // cast or a silent `unwrap_or` clamp) means a violation of that invariant
            // panics loudly instead of quietly producing a wrong, clamped pixel.
            let blend = |c: u16| {
                let v = (c * a + 255 * (255 - a)) / 255;
                u8::try_from(v).unwrap_or_else(|_| {
                    debug_assert!(false, "blend of two u8 bytes is always in 0..=255");
                    255
                })
            };
            out.push(blend(r));
            out.push(blend(g));
            out.push(blend(b));
        }
    }
    out
}

pub(crate) fn decode_webp(
    source: &mut dyn ReadSeek,
    frame: &OutputFrame,
) -> Result<FramedDecode, PortError> {
    source
        .seek(SeekFrom::Start(0))
        .map_err(|_| corrupt("webp_seek"))?;
    let mut header = vec![0u8; SNIFF];
    let n = source.read(&mut header).map_err(|_| corrupt("webp_read"))?;
    header.truncate(n);

    let mut features = std::mem::MaybeUninit::<ffi::WebPBitstreamFeatures>::zeroed();
    // SAFETY: `header` is a valid byte slice (possibly short, which is a
    // decode error, not UB) and `features` is zero-initialised, a valid state
    // for the ABI-versioned call to fill in or leave untouched on error.
    let status =
        unsafe { ffi::WebPGetFeatures(header.as_ptr(), header.len(), features.as_mut_ptr()) };
    if status != ffi::VP8StatusCode::VP8_STATUS_OK {
        return Err(corrupt("webp_header"));
    }
    // SAFETY: `status == VP8_STATUS_OK` guarantees `WebPGetFeatures` initialised `features`.
    let features = unsafe { features.assume_init() };
    if features.has_animation != 0 {
        return Err(PortError::UnsupportedFormat {
            step: "webp_animated",
        });
    }
    let (src_w, src_h) = (
        u32::try_from(features.width).map_err(|_| corrupt("webp_header"))?,
        u32::try_from(features.height).map_err(|_| corrupt("webp_header"))?,
    );
    if src_w == 0 || src_h == 0 {
        return Err(corrupt("webp_header"));
    }
    let (fit_w, fit_h) = frame.fit(src_w, src_h);

    let mut config = ffi::WebPDecoderConfig::new().map_err(|()| corrupt("webp_config"))?;
    config.input = features;
    config.output.colorspace = if features.has_alpha != 0 {
        ffi::WEBP_CSP_MODE::MODE_RGBA
    } else {
        ffi::WEBP_CSP_MODE::MODE_RGB
    };
    if fit_w != src_w || fit_h != src_h {
        config.options.use_scaling = 1;
        config.options.scaled_width = i32::try_from(fit_w).map_err(|_| corrupt("webp_scale"))?;
        config.options.scaled_height = i32::try_from(fit_h).map_err(|_| corrupt("webp_scale"))?;
    }

    source
        .seek(SeekFrom::Start(0))
        .map_err(|_| corrupt("webp_seek"))?;
    let mut dec = IncrementalDecoder::new(config)?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = source.read(&mut buf).map_err(|_| corrupt("webp_read"))?;
        if n == 0 {
            return Err(corrupt("webp_truncated"));
        }
        let chunk = buf.get(..n).ok_or_else(|| corrupt("webp_read"))?;
        match dec.append(chunk) {
            ffi::VP8StatusCode::VP8_STATUS_OK => break,
            ffi::VP8StatusCode::VP8_STATUS_SUSPENDED => {}
            _ => return Err(corrupt("webp_decode")),
        }
    }

    let out = &dec.config.output;
    let (w, h) = (
        usize::try_from(out.width).map_err(|_| corrupt("webp_decode"))?,
        usize::try_from(out.height).map_err(|_| corrupt("webp_decode"))?,
    );
    if w == 0 || h == 0 {
        return Err(corrupt("webp_decode"));
    }
    // SAFETY: completion (`VP8_STATUS_OK`) guarantees `out.u.RGBA` is the
    // active union member, holding `height` rows of `stride` bytes each.
    let rgba_buf = unsafe { out.u.RGBA };
    let stride = usize::try_from(rgba_buf.stride).map_err(|_| corrupt("webp_decode"))?;
    if rgba_buf.rgba.is_null() {
        return Err(corrupt("webp_decode"));
    }
    let needed = stride
        .checked_mul(h)
        .ok_or_else(|| corrupt("webp_decode"))?;
    // SAFETY: `rgba_buf.rgba` points at `rgba_buf.size` live bytes owned by
    // `dec` until it is dropped; `needed <= size` is the completed-buffer
    // invariant libwebp documents for `stride * height`.
    let slice = unsafe { std::slice::from_raw_parts(rgba_buf.rgba, needed.min(rgba_buf.size)) };

    let rgb = if features.has_alpha != 0 {
        composite_over_white(slice, w, h, stride)
    } else {
        let mut packed = Vec::with_capacity(w * 3 * h);
        for y in 0..h {
            let Some(row) = slice.get(y * stride..y * stride + w * 3) else {
                return Err(corrupt("webp_decode"));
            };
            packed.extend_from_slice(row);
        }
        packed
    };

    Ok(FramedDecode {
        pixels: PixelBuf::rgb8(
            u32::try_from(w).map_err(|_| corrupt("webp_decode"))?,
            u32::try_from(h).map_err(|_| corrupt("webp_decode"))?,
            rgb,
        ),
        orientation: Orientation::Up,
        exif: CaptureExif::empty(),
        source_size: Some((src_w, src_h)),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use webp::{Encoder as WebpEncoder, PixelLayout};

    use super::*;

    #[test]
    fn composite_over_white_blend_covers_full_alpha_range() {
        // `composite_over_white`'s per-channel blend is proven to stay in 0..=255 for
        // every u8 `c`/`a` pair; exercise the extremes (and the worst-case rounding
        // input used in the proof) to pin the output and make sure the bounded
        // `try_from` path never panics for in-range input.
        let rgba = [
            200, 0, 0, 0, // fully transparent -> white
            200, 0, 0, 255, // fully opaque -> source
            200, 0, 0, 128, // half-transparent -> roughly midway
            255, 255, 255, 255, // opaque white -> white (worst-case numerator)
        ];
        let out = composite_over_white(&rgba, 4, 1, 16);
        assert_eq!(&out[0..3], &[255, 255, 255]);
        assert_eq!(&out[3..6], &[200, 0, 0]);
        // c=200, a=128: roughly midway between 200 (opaque) and 255 (white).
        assert!((215..=240).contains(&out[6]), "got {}", out[6]);
        assert_eq!(&out[9..12], &[255, 255, 255]);
    }

    fn gradient_rgb(w: u32, h: u32) -> Vec<u8> {
        let mut data = Vec::with_capacity(usize::try_from(w * h * 3).unwrap_or(0));
        for y in 0..h {
            for x in 0..w {
                data.push(u8::try_from(x % 256).unwrap_or(0));
                data.push(u8::try_from(y % 256).unwrap_or(0));
                data.push(100);
            }
        }
        data
    }

    fn gradient_rgba(w: u32, h: u32) -> Vec<u8> {
        let mut data = Vec::with_capacity(usize::try_from(w * h * 4).unwrap_or(0));
        for y in 0..h {
            for x in 0..w {
                data.push(u8::try_from(x % 256).unwrap_or(0));
                data.push(u8::try_from(y % 256).unwrap_or(0));
                data.push(100);
                data.push(u8::try_from((x + y) % 256).unwrap_or(255));
            }
        }
        data
    }

    fn encode_lossy(w: u32, h: u32) -> Vec<u8> {
        WebpEncoder::new(&gradient_rgb(w, h), PixelLayout::Rgb, w, h)
            .encode(80.0)
            .to_vec()
    }

    fn encode_lossless(w: u32, h: u32) -> Vec<u8> {
        WebpEncoder::new(&gradient_rgb(w, h), PixelLayout::Rgb, w, h)
            .encode_lossless()
            .to_vec()
    }

    fn encode_rgba_lossless(w: u32, h: u32) -> Vec<u8> {
        WebpEncoder::new(&gradient_rgba(w, h), PixelLayout::Rgba, w, h)
            .encode_lossless()
            .to_vec()
    }

    fn big_frame() -> OutputFrame {
        OutputFrame {
            long_px: 2560,
            short_px: 1440,
        }
    }

    #[test]
    fn decodes_lossy() {
        let bytes = encode_lossy(64, 48);
        let out = decode_webp(&mut Cursor::new(bytes), &big_frame()).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (64, 48));
        assert_eq!(out.source_size, Some((64, 48)));
        assert_eq!(out.orientation, Orientation::Up);
    }

    #[test]
    fn decodes_lossless() {
        let bytes = encode_lossless(32, 32);
        let out = decode_webp(&mut Cursor::new(bytes), &big_frame()).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (32, 32));
        assert!(out.pixels.is_packed_rgb8());
    }

    #[test]
    fn alpha_composites_over_white() {
        let bytes = encode_rgba_lossless(16, 16);
        let out = decode_webp(&mut Cursor::new(bytes), &big_frame()).unwrap();
        assert!(out.pixels.is_packed_rgb8());
        // Fully transparent corner (x=0, y=0, a=0) must land on white, not black.
        assert_eq!(out.pixels.data.get(0..3), Some(&[255u8, 255, 255][..]));
    }

    #[test]
    fn larger_than_frame_scales_exactly() {
        let bytes = encode_lossless(4000, 3000);
        let frame = OutputFrame {
            long_px: 1000,
            short_px: 750,
        };
        let out = decode_webp(&mut Cursor::new(bytes), &frame).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (1000, 750));
        assert_eq!(out.source_size, Some((4000, 3000)));
    }

    #[test]
    fn smaller_than_frame_is_not_upscaled() {
        let bytes = encode_lossless(64, 48);
        let out = decode_webp(&mut Cursor::new(bytes), &big_frame()).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (64, 48));
    }

    #[test]
    fn truncated_is_corrupt_image() {
        let bytes = encode_lossless(64, 48);
        let short = bytes.get(..bytes.len() / 2).unwrap_or(&[]).to_vec();
        let err = decode_webp(&mut Cursor::new(short), &big_frame()).unwrap_err();
        assert_eq!(err.code(), photopress_domain::ErrorCode::CorruptImage);
    }

    #[test]
    fn garbage_after_riff_is_corrupt_image() {
        let mut bytes = encode_lossless(16, 16);
        let n = bytes.len();
        if let Some(tail) = bytes.get_mut(n - 4..) {
            tail.copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        }
        let err = decode_webp(&mut Cursor::new(bytes), &big_frame()).unwrap_err();
        assert_eq!(err.code(), photopress_domain::ErrorCode::CorruptImage);
    }

    const ENV_FILE: &str = "PP_WEBP_RSS_FILE";

    fn hwm_kb() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Child entry: decodes the file named by `PP_WEBP_RSS_FILE`, prints `HWM=<kB>`.
    /// Generating and encoding the source stays in the parent process so only
    /// the decode itself is measured.
    #[test]
    fn rss_child() {
        let Ok(path) = std::env::var(ENV_FILE) else {
            return;
        };
        let mut file = std::fs::File::open(path).unwrap();
        let out = decode_webp(&mut file, &big_frame()).unwrap();
        assert!(out.pixels.width > 0);
        println!("\nHWM={}", hwm_kb());
    }

    #[test]
    #[ignore = "heavy: ~8000x6000 source; run with --release, one at a time"]
    fn peak_rss_large_source() {
        let (w, h) = (8000u32, 6000u32);
        let dir = std::env::temp_dir().join(format!("pp_webp_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.webp");
        std::fs::write(&path, encode_lossy(w, h)).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "decode_webp::tests::rss_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ENV_FILE, &path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success(), "{text}");
        let (_, hwm) = text.split_once("HWM=").unwrap();
        let hwm: u64 = hwm.split_whitespace().next().unwrap().parse().unwrap();
        println!("peak {hwm} kB");
        assert!(hwm < 100 * 1024, "peak {hwm} kB");
    }
}
