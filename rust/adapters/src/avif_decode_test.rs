//! Test-only AVIF decode helper (add-layered-base-layers 3.2): proves a layer-0 blob is a
//! viewable image by decoding it with libavif/libaom. Decodes only bytes our own encoder just
//! produced (never untrusted input); compiled in tests only, so no decoder ships in the library.
#![allow(unsafe_code)]

use std::os::raw::c_int;

use libavif_sys as ffi;

/// A decoded image: packed RGB8.
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

struct Dec(*mut ffi::avifDecoder);

impl Drop for Dec {
    fn drop(&mut self) {
        // SAFETY: non-null, from `avifDecoderCreate`, destroyed exactly once.
        unsafe { ffi::avifDecoderDestroy(self.0) }
    }
}

fn ok(r: ffi::avifResult, step: &'static str) -> Result<(), &'static str> {
    if r == ffi::AVIF_RESULT_OK {
        Ok(())
    } else {
        Err(step)
    }
}

/// Decodes the first frame of `bytes` to packed RGB8; the error names the failing step.
pub fn decode_rgb8(bytes: &[u8]) -> Result<Decoded, &'static str> {
    // SAFETY: plain constructor; null is checked.
    let dec = Dec(unsafe { ffi::avifDecoderCreate() });
    if dec.0.is_null() {
        return Err("decoder_create");
    }
    // SAFETY: `dec.0` is live; `bytes` outlives every use of the decoder (dropped before return).
    unsafe {
        (*dec.0).codecChoice = ffi::AVIF_CODEC_CHOICE_AOM;
        ok(
            ffi::avifDecoderSetIOMemory(dec.0, bytes.as_ptr(), bytes.len()),
            "set_io",
        )?;
        ok(ffi::avifDecoderParse(dec.0), "parse")?;
        ok(ffi::avifDecoderNextImage(dec.0), "next_image")?;
    }
    // SAFETY: after a successful `NextImage`, `image` is valid until the decoder is destroyed.
    let (img, width, height) = unsafe {
        (
            (*dec.0).image,
            (*(*dec.0).image).width,
            (*(*dec.0).image).height,
        )
    };
    let row_bytes = width.checked_mul(3).ok_or("dims")?;
    let len = usize::try_from(row_bytes)
        .ok()
        .and_then(|r| r.checked_mul(usize::try_from(height).ok()?))
        .ok_or("dims")?;
    let mut rgb = vec![0u8; len];
    let mut out = ffi::avifRGBImage::default();
    // SAFETY: `img` is valid (above) and `out` is a writable struct.
    unsafe { ffi::avifRGBImageSetDefaults(&mut out, img) };
    out.format = ffi::AVIF_RGB_FORMAT_RGB;
    out.depth = 8;
    out.rowBytes = row_bytes;
    out.pixels = rgb.as_mut_ptr();
    out.maxThreads = c_int::from(1u8);
    // SAFETY: `out.pixels` points at `row_bytes * height` writable bytes owned by `rgb`.
    let converted = unsafe { ffi::avifImageYUVToRGB(img, &mut out) };
    ok(converted, "yuv_to_rgb")?;
    Ok(Decoded { width, height, rgb })
}
