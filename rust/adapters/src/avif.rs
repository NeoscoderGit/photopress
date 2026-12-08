//! AVIF `Encoder` adapter over `libavif-sys` (libavif + libaom, encode only).
//! RGB8 -> YUV 4:2:0, 8-bit. All libavif objects are owned by RAII guards, so
//! every error path frees them. Only our own pixel buffer is ever encoded; no
//! untrusted AVIF is decoded here (SECURITY.md).
//!
//! The only module allowed `unsafe` (libavif FFI); each block carries `// SAFETY:`.
#![allow(unsafe_code)]

use std::ffi::CStr;
use std::os::raw::c_int;

use libavif_sys as ffi;
use photopress_core::ports::Encoder;
use photopress_domain::{CompressSettings, PixelBuf, PortError};

use crate::jpeg_preview::encode_jpeg_preview;

fn fail(step: &'static str) -> PortError {
    PortError::EncodeFailed { step }
}

/// Maps the engine level to libavif's 0-100 `quality` (100 = lossless).
/// Identity clamped to 0..=100: imagecodecs passes `level` straight through
/// (design.md, "Level mapping notes"); the D5 parity remap may adjust it later.
pub const fn level_to_quality(level: u8) -> u8 {
    if level > 100 {
        100
    } else {
        level
    }
}

/// RAII owner of an `avifImage`.
struct Image(*mut ffi::avifImage);

impl Image {
    fn new(width: u32, height: u32) -> Result<Self, PortError> {
        // SAFETY: plain constructor call; a null return is checked below.
        let p = unsafe { ffi::avifImageCreate(width, height, 8, ffi::AVIF_PIXEL_FORMAT_YUV420) };
        if p.is_null() {
            Err(fail("avif_image_create"))
        } else {
            Ok(Self(p))
        }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: `self.0` is non-null, came from `avifImageCreate` and is destroyed exactly once.
        unsafe { ffi::avifImageDestroy(self.0) }
    }
}

/// RAII owner of an `avifEncoder`.
struct Enc(*mut ffi::avifEncoder);

impl Enc {
    fn new() -> Result<Self, PortError> {
        // SAFETY: plain constructor call; a null return is checked below.
        let p = unsafe { ffi::avifEncoderCreate() };
        if p.is_null() {
            Err(fail("avif_encoder_create"))
        } else {
            Ok(Self(p))
        }
    }
}

impl Drop for Enc {
    fn drop(&mut self) {
        // SAFETY: `self.0` is non-null, came from `avifEncoderCreate` and is destroyed exactly once.
        unsafe { ffi::avifEncoderDestroy(self.0) }
    }
}

/// RAII owner of libavif-allocated output bytes (`avifRWData`).
struct Output(ffi::avifRWData);

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: the struct is zero-initialised or filled by libavif; `avifRWDataFree`
        // accepts both (frees `data` if non-null) and leaves it empty.
        unsafe { ffi::avifRWDataFree(&mut self.0) }
    }
}

fn check(result: ffi::avifResult, step: &'static str) -> Result<(), PortError> {
    if result == ffi::AVIF_RESULT_OK {
        Ok(())
    } else {
        Err(fail(step))
    }
}

/// libaom `sharpness` codec option (design D4: +1.7 to +2.5 SSIM2 at equal bytes,
/// estimate); applied to every encode, probes and finals alike, so the probe
/// size curve matches the final.
const SHARPNESS: &CStr = c"2";

/// Encoder tuning that is not part of `CompressSettings` (A/B runs in `fast-round-one`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvifTuning {
    /// libaom `sharpness` (`None`: the libaom/libavif default).
    pub sharpness: Option<&'static CStr>,
    /// Extra libaom codec options (key, value), applied before `sharpness`.
    pub options: &'static [(&'static CStr, &'static CStr)],
    /// libavif tiling: `None` leaves libavif's default (one tile); `Some(None)` is
    /// `autoTiling`; `Some(Some((cols_log2, rows_log2)))` is explicit.
    pub tiling: Option<Option<(u8, u8)>>,
}

impl AvifTuning {
    /// The shipped tuning: `sharpness=2`, no other option, libavif's default tiling.
    pub const DEFAULT: AvifTuning = AvifTuning {
        sharpness: Some(SHARPNESS),
        options: &[],
        tiling: None,
    };
}

/// AVIF encoder (libaom, 4:2:0, 8-bit). Stateless; the libaom speed is read from
/// the settings on every call (see `rate.rs`).
#[derive(Debug, Clone, Copy)]
pub struct AvifEncoder {
    tuning: AvifTuning,
}

impl Default for AvifEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AvifEncoder {
    pub const fn new() -> Self {
        AvifEncoder {
            tuning: AvifTuning::DEFAULT,
        }
    }

    /// An encoder with explicit tuning (measurement runs).
    pub const fn with_tuning(tuning: AvifTuning) -> Self {
        AvifEncoder { tuning }
    }
}

impl Encoder for AvifEncoder {
    fn encode(&self, src: &PixelBuf, settings: &CompressSettings) -> Result<Vec<u8>, PortError> {
        encode_avif(src, settings, &self.tuning)
    }

    fn encode_jpeg(&self, src: &PixelBuf, quality: u8) -> Result<Vec<u8>, PortError> {
        encode_jpeg_preview(src, quality)
    }
}

/// One AVIF encode with the given tuning.
fn encode_avif(
    src: &PixelBuf,
    settings: &CompressSettings,
    tuning: &AvifTuning,
) -> Result<Vec<u8>, PortError> {
    let expected = u64::from(src.width) * u64::from(src.height) * 3;
    if !src.is_packed_rgb8()
        || src.width == 0
        || src.height == 0
        || u64::try_from(src.data.len()).ok() != Some(expected)
    {
        return Err(fail("avif_input"));
    }
    let row_bytes = src.width.checked_mul(3).ok_or(fail("avif_input"))?;
    let image = Image::new(src.width, src.height)?;

    let mut rgb = ffi::avifRGBImage::default();
    // SAFETY: `image.0` is a live image; `rgb` is a valid, writable struct.
    unsafe { ffi::avifRGBImageSetDefaults(&mut rgb, image.0) };
    rgb.format = ffi::AVIF_RGB_FORMAT_RGB;
    rgb.depth = 8;
    rgb.rowBytes = row_bytes;
    rgb.pixels = src.data.as_ptr().cast_mut();
    rgb.maxThreads = c_int::from(settings.threads.max(1));
    // SAFETY: `rgb.pixels` points to `src.data` (len == rowBytes * height, checked above),
    // which outlives this call; libavif only reads RGB input and writes into `image`.
    let r = unsafe { ffi::avifImageRGBToYUV(image.0, &rgb) };
    check(r, "avif_rgb_to_yuv")?;

    let enc = Enc::new()?;
    // SAFETY: `enc.0` is a live, exclusively owned encoder; plain field writes.
    unsafe {
        (*enc.0).codecChoice = ffi::AVIF_CODEC_CHOICE_AOM;
        (*enc.0).quality = c_int::from(level_to_quality(settings.avif_level));
        (*enc.0).qualityAlpha = c_int::from(level_to_quality(settings.avif_level));
        (*enc.0).speed = c_int::from(settings.avif_speed.min(10));
        (*enc.0).maxThreads = c_int::from(settings.threads.max(1));
    }
    if let Some(tiling) = tuning.tiling {
        // SAFETY: `enc.0` is a live, exclusively owned encoder; plain field writes.
        unsafe {
            match tiling {
                None => (*enc.0).autoTiling = 1,
                Some((cols, rows)) => {
                    (*enc.0).tileColsLog2 = c_int::from(cols);
                    (*enc.0).tileRowsLog2 = c_int::from(rows);
                }
            }
        }
    }
    let sharp = tuning.sharpness.map(|v| (c"sharpness", v));
    for (key, value) in tuning.options.iter().chain(sharp.iter()) {
        // SAFETY: `enc.0` is live; key and value are NUL-terminated C strings
        // that libavif copies before returning.
        let r =
            unsafe { ffi::avifEncoderSetCodecSpecificOption(enc.0, key.as_ptr(), value.as_ptr()) };
        check(r, "avif_option")?;
    }
    // SAFETY: `enc.0` and `image.0` are live; SINGLE flag finalises the one-frame stream.
    let r = unsafe { ffi::avifEncoderAddImage(enc.0, image.0, 1, ffi::AVIF_ADD_IMAGE_FLAG_SINGLE) };
    check(r, "avif_add_image")?;
    let mut out = Output(ffi::avifRWData::default());
    // SAFETY: `enc.0` is live; `out.0` is a valid zeroed `avifRWData` that libavif fills.
    let r = unsafe { ffi::avifEncoderFinish(enc.0, &mut out.0) };
    check(r, "avif_finish")?;
    if out.0.data.is_null() || out.0.size == 0 {
        return Err(fail("avif_empty"));
    }
    // SAFETY: libavif guarantees `data` points to `size` initialised bytes until freed in `Drop`.
    let bytes = unsafe { std::slice::from_raw_parts(out.0.data, out.0.size) };
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo_like(w: u32, h: u32) -> PixelBuf {
        let mut data = Vec::new();
        let mut seed: u32 = 0x1234_5678;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = u8::try_from((seed >> 24) % 24).unwrap_or(0);
                data.push(
                    u8::try_from((x * 3) % 200)
                        .unwrap_or(0)
                        .saturating_add(noise),
                );
                data.push(
                    u8::try_from((y * 2) % 200)
                        .unwrap_or(0)
                        .saturating_add(noise),
                );
                data.push(u8::try_from((x + y) % 220).unwrap_or(0));
            }
        }
        PixelBuf::rgb8(w, h, data)
    }

    fn at(level: u8) -> CompressSettings {
        CompressSettings {
            avif_level: level,
            avif_speed: 10,
            ..CompressSettings::default()
        }
    }

    fn at_speed(level: u8, speed: u8) -> CompressSettings {
        CompressSettings {
            avif_level: level,
            avif_speed: speed,
            ..CompressSettings::default()
        }
    }

    #[test]
    fn speed_is_honoured_per_call() {
        let img = photo_like(160, 120);
        let enc = AvifEncoder::new();
        let fast = enc.encode(&img, &at_speed(30, 10)).unwrap();
        let slow = enc.encode(&img, &at_speed(30, 4)).unwrap();
        let fast_again = enc.encode(&img, &at_speed(30, 10)).unwrap();
        assert_ne!(fast, slow, "speed 10 and 4 must produce different streams");
        assert_eq!(fast, fast_again, "no state leaks between calls");
    }

    #[test]
    fn sharpness_option_changes_the_stream() {
        let img = photo_like(160, 120);
        let s = at_speed(30, 8);
        let plain_tuning = AvifTuning {
            sharpness: None,
            ..AvifTuning::DEFAULT
        };
        let plain = encode_avif(&img, &s, &plain_tuning).unwrap();
        let sharp = encode_avif(&img, &s, &AvifTuning::DEFAULT).unwrap();
        assert_ne!(plain, sharp, "sharpness=2 must reach libaom");
        assert_eq!(sharp, AvifEncoder::new().encode(&img, &s).unwrap());
    }

    #[test]
    fn level_mapping_is_identity_clamped() {
        assert_eq!(level_to_quality(0), 0);
        assert_eq!(level_to_quality(35), 35);
        assert_eq!(level_to_quality(100), 100);
        assert_eq!(level_to_quality(200), 100);
    }

    #[test]
    fn produces_avif_header() {
        let bytes = AvifEncoder::new()
            .encode(&photo_like(64, 48), &at(35))
            .unwrap();
        assert_eq!(bytes.get(4..12), Some(&b"ftypavif"[..]));
    }

    #[test]
    fn deterministic() {
        let img = photo_like(64, 48);
        let a = AvifEncoder::new().encode(&img, &at(35)).unwrap();
        let b = AvifEncoder::new().encode(&img, &at(35)).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn higher_level_is_not_smaller() {
        let img = photo_like(96, 96);
        let sizes: Vec<usize> = [15u8, 35, 60, 85]
            .iter()
            .map(|l| AvifEncoder::new().encode(&img, &at(*l)).unwrap().len())
            .collect();
        assert!(sizes.windows(2).all(|w| w[0] <= w[1]), "{sizes:?}");
        assert!(sizes.first() < sizes.last());
    }

    #[test]
    fn rejects_bad_buffers() {
        let mut bad = photo_like(8, 8);
        bad.data.pop();
        assert!(AvifEncoder::new().encode(&bad, &at(35)).is_err());
        let empty = PixelBuf::rgb8(0, 0, Vec::new());
        assert!(AvifEncoder::new().encode(&empty, &at(35)).is_err());
    }

    #[test]
    fn jpeg_preview_works() {
        let bytes = AvifEncoder::new()
            .encode_jpeg(&photo_like(16, 16), 70)
            .unwrap();
        assert_eq!(bytes.get(..2), Some(&[0xFF, 0xD8][..]));
    }
}
