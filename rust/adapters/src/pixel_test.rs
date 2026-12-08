//! Pixel formats through the real adapters (D6): `Rgba8` / `Bgra8` buffers with
//! row padding must give the same round-1 output as the equivalent packed `Rgb8`.

use photopress_core::pipeline::{round1, MetaHint, Round1Input, Round1Output, Round1Ports};
use photopress_core::CoreError;
use photopress_domain::{CaptureExif, CompressSettings, Orientation, PixelBuf, PixelFormat};

use crate::{AvifEncoder, FirResizer, JpegDecoder, RotateOrienter};

const W: u32 = 1500;
const H: u32 = 1000;
const PAD: usize = 8;

fn rgb_at(x: u32, y: u32) -> [u8; 3] {
    [
        u8::try_from((x / 6) % 256).unwrap_or(0),
        u8::try_from((y / 4) % 256).unwrap_or(0),
        u8::try_from((x + y) % 251).unwrap_or(0),
    ]
}

/// Builds the test image in `format` with `PAD` extra bytes per row.
fn buf(format: PixelFormat, pad: usize) -> PixelBuf {
    let bpp = format.bytes_per_pixel();
    let stride = usize::try_from(W).unwrap_or(0) * bpp + pad;
    let mut data = Vec::new();
    for y in 0..H {
        for x in 0..W {
            let [r, g, b] = rgb_at(x, y);
            match format {
                PixelFormat::Rgb8 => data.extend_from_slice(&[r, g, b]),
                PixelFormat::Rgba8 => data.extend_from_slice(&[r, g, b, 255]),
                PixelFormat::Bgra8 => data.extend_from_slice(&[b, g, r, 255]),
            }
        }
        data.extend(std::iter::repeat_n(0xEEu8, pad));
    }
    PixelBuf {
        width: W,
        height: H,
        format,
        stride,
        data,
    }
}

fn hint() -> MetaHint {
    MetaHint {
        user: "u".into(),
        device: "d".into(),
        outlet: "o".into(),
        gps_lat: None,
        gps_lon: None,
        gps_accuracy_m: None,
        phone_time_unix_ms: 0,
        gps_time_unix_ms: None,
        imported: false,
    }
}

fn run(pixels: PixelBuf, orientation: Orientation) -> Result<Round1Output, CoreError> {
    round1(
        Round1Input::Reduced {
            pixels,
            orientation,
            exif: CaptureExif::empty(),
        },
        &hint(),
        &CompressSettings::default(),
        &Round1Ports {
            decoder: &JpegDecoder,
            orienter: &RotateOrienter,
            resizer: &FirResizer,
            encoder: &AvifEncoder::new(),
            layered: None,
        },
    )
}

#[test]
fn rgba_and_bgra_with_padding_equal_rgb8() -> Result<(), CoreError> {
    for orientation in [Orientation::Right] {
        let want = run(buf(PixelFormat::Rgb8, 0), orientation)?;
        for (format, pad) in [
            (PixelFormat::Rgb8, PAD),
            (PixelFormat::Rgba8, 0),
            (PixelFormat::Rgba8, PAD),
            (PixelFormat::Bgra8, 0),
            (PixelFormat::Bgra8, PAD),
        ] {
            let got = run(buf(format, pad), orientation)?;
            assert_eq!(
                got.digest, want.digest,
                "{format:?} pad {pad} {orientation:?}"
            );
            assert_eq!(got.encoded, want.encoded, "{format:?} pad {pad}");
            assert_eq!(got.preview, want.preview, "{format:?} pad {pad}");
            assert_eq!((got.width, got.height), (want.width, want.height));
        }
    }
    Ok(())
}

#[test]
fn bad_stride_or_short_buffer_is_an_error_not_a_panic() {
    let ports = Round1Ports {
        decoder: &JpegDecoder,
        orienter: &RotateOrienter,
        resizer: &FirResizer,
        encoder: &AvifEncoder::new(),
        layered: None,
    };
    let mut bad = buf(PixelFormat::Rgba8, 0);
    bad.stride = 10; // smaller than one row
    let mut short = buf(PixelFormat::Bgra8, 0);
    short.data.truncate(100);
    for pixels in [bad, short] {
        let r = round1(
            Round1Input::Reduced {
                pixels,
                orientation: Orientation::Up,
                exif: CaptureExif::empty(),
            },
            &hint(),
            &CompressSettings::default(),
            &ports,
        );
        assert!(r.is_err());
    }
}
