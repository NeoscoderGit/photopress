//! End-to-end `round1` per input format through the real adapters (add-native-image-input 3.7):
//! small synthetic files made in-test; output decodes, fits the frame, stays under the size
//! cap, is upright for rotated inputs and carries no source metadata.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::io::Cursor;

use photopress_core::hash::sha256;
use photopress_core::pipeline::{round1, MetaHint, Round1Input, Round1Output, Round1Ports};
use photopress_core::CoreError;
use photopress_domain::{CompressSettings, ErrorCode, ImageFormat};

use crate::avif_decode_test::decode_rgb8;
use crate::{AvifEncoder, FirResizer, FormatDecoder, RotateOrienter};

const W: u32 = 320;
const H: u32 = 200;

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

/// Left half red, right half blue, with a light gradient so the encoder has texture.
fn px(x: u32, y: u32, w: u32) -> [u8; 3] {
    let t = u8::try_from((x + y) % 16).unwrap_or(0);
    if x < w / 2 {
        [200 + t, 30, 30]
    } else {
        [30, 30, 200 + t]
    }
}

fn rgb(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::new();
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&px(x, y, w));
        }
    }
    v
}

fn run(bytes: &[u8]) -> Result<Round1Output, CoreError> {
    round1(
        Round1Input::Encoded {
            bytes,
            format: ImageFormat::Jpeg,
        },
        &hint(),
        &CompressSettings::default(),
        &Round1Ports {
            decoder: &FormatDecoder::new(),
            orienter: &RotateOrienter,
            resizer: &FirResizer,
            encoder: &AvifEncoder::new(),
            layered: None,
        },
    )
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Shared checks; returns the decoded output size and pixels.
fn check(out: &Round1Output) -> (u32, u32, Vec<u8>) {
    let frame = CompressSettings::default().frame;
    let d = decode_rgb8(&out.encoded).expect("output decodes");
    assert_eq!((d.width, d.height), (out.width, out.height));
    let (long, short) = (d.width.max(d.height), d.width.min(d.height));
    assert!(long <= frame.long_px && short <= frame.short_px);
    assert!(out.encoded.len() <= 80_000, "{} bytes", out.encoded.len());
    for marker in [&b"Exif"[..], b"XMP", b"xmpmeta", b"II*\0", b"MM\0*"] {
        assert!(!has(&out.encoded, marker), "metadata {marker:?}");
        assert!(!has(&out.preview, marker), "preview metadata {marker:?}");
    }
    assert_eq!(out.digest, sha256(&out.encoded));
    (d.width, d.height, d.rgb)
}

fn at(rgb: &[u8], w: u32, x: u32, y: u32) -> [u8; 3] {
    let o = usize::try_from((y * w + x) * 3).unwrap_or(0);
    [rgb[o], rgb[o + 1], rgb[o + 2]]
}

fn is_red(p: [u8; 3]) -> bool {
    p[0] > 140 && p[2] < 100
}

fn is_blue(p: [u8; 3]) -> bool {
    p[2] > 140 && p[0] < 100
}

/// Upright: stored left-red/right-blue rotated 90 degrees clockwise is top-red/bottom-blue.
fn assert_rotated_upright(out: &Round1Output) {
    let (w, h, rgb) = check(out);
    assert_eq!((w, h), (H, W));
    assert!(is_red(at(&rgb, w, w / 2, h / 4)));
    assert!(is_blue(at(&rgb, w, w / 2, 3 * h / 4)));
}

fn assert_plain(out: &Round1Output) {
    let (w, h, rgb) = check(out);
    assert_eq!((w, h), (W, H));
    assert!(is_red(at(&rgb, w, w / 4, h / 2)));
    assert!(is_blue(at(&rgb, w, 3 * w / 4, h / 2)));
}

fn png_bytes(w: u32, h: u32, exif: Option<Vec<u8>>) -> Vec<u8> {
    let mut info = png::Info::with_size(w, h);
    info.color_type = png::ColorType::Rgb;
    info.bit_depth = png::BitDepth::Eight;
    info.exif_metadata = exif.map(Into::into);
    let mut out = Vec::new();
    let mut enc = png::Encoder::with_info(&mut out, info).unwrap();
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().unwrap();
    wr.write_image_data(&rgb(w, h)).unwrap();
    wr.finish().unwrap();
    out
}

/// Bare little-endian TIFF block carrying only Orientation (the PNG `eXIf` payload).
fn exif_orientation(o: u16) -> Vec<u8> {
    let mut t = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0];
    t.extend_from_slice(&0x0112u16.to_le_bytes());
    t.extend_from_slice(&3u16.to_le_bytes());
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&o.to_le_bytes());
    t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    t
}

fn tiff_bytes(w: u32, h: u32, orientation: Option<u16>) -> Vec<u8> {
    use tiff::encoder::colortype::RGB8;
    use tiff::encoder::TiffEncoder;
    use tiff::tags::Tag;
    let mut buf = Vec::new();
    {
        let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
        let mut image = enc.new_image::<RGB8>(w, h).unwrap();
        if let Some(o) = orientation {
            image.encoder().write_tag(Tag::Orientation, o).unwrap();
        }
        image.write_data(&rgb(w, h)).unwrap();
    }
    buf
}

fn bmp_bytes(w: u32, h: u32) -> Vec<u8> {
    let row = usize::try_from(w * 3).unwrap().div_ceil(4) * 4;
    let mut out = b"BM".to_vec();
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&i32::try_from(w).unwrap().to_le_bytes());
    out.extend_from_slice(&i32::try_from(h).unwrap().to_le_bytes()); // bottom-up
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        let mut line = Vec::new();
        for x in 0..w {
            let [r, g, b] = px(x, y, w);
            line.extend_from_slice(&[b, g, r]);
        }
        line.resize(row, 0);
        out.extend_from_slice(&line);
    }
    out
}

fn gif_bytes(w: u16, h: u16) -> Vec<u8> {
    let palette = [200, 30, 30, 30, 30, 200];
    let mut idx = Vec::new();
    for _ in 0..h {
        for x in 0..w {
            idx.push(u8::from(x >= w / 2));
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
        enc.write_frame(&gif::Frame::from_indexed_pixels(w, h, idx, None))
            .unwrap();
    }
    out
}

#[test]
fn png_compresses_and_fits() {
    assert_plain(&run(&png_bytes(W, H, None)).unwrap());
}

#[test]
fn large_png_is_fitted_to_the_frame() {
    let out = run(&png_bytes(2400, 1200, None)).unwrap();
    let (w, h, _) = check(&out);
    assert_eq!((w, h), (1920, 960));
}

#[test]
fn png_exif_orientation_6_comes_out_upright() {
    let out = run(&png_bytes(W, H, Some(exif_orientation(6)))).unwrap();
    assert_rotated_upright(&out);
}

#[test]
fn tiff_compresses_and_orientation_6_comes_out_upright() {
    assert_plain(&run(&tiff_bytes(W, H, None)).unwrap());
    assert_rotated_upright(&run(&tiff_bytes(W, H, Some(6))).unwrap());
}

#[test]
fn bmp_compresses() {
    assert_plain(&run(&bmp_bytes(W, H)).unwrap());
}

#[test]
fn gif_compresses() {
    assert_plain(
        &run(&gif_bytes(
            u16::try_from(W).unwrap(),
            u16::try_from(H).unwrap(),
        ))
        .unwrap(),
    );
}

#[cfg(feature = "webp")]
#[test]
fn webp_compresses() {
    let data = rgb(W, H);
    let webp = webp::Encoder::new(&data, webp::PixelLayout::Rgb, W, H)
        .encode(85.0)
        .to_vec();
    assert_plain(&run(&webp).unwrap());
}

#[cfg(feature = "webp")]
#[test]
fn webp_corrupt_is_corrupt_not_unsupported() {
    let data = rgb(W, H);
    let webp = webp::Encoder::new(&data, webp::PixelLayout::Rgb, W, H)
        .encode(85.0)
        .to_vec();
    let e = run(&webp[..webp.len() / 2]).unwrap_err();
    assert_eq!(e.code(), ErrorCode::CorruptImage);
}

#[test]
fn corrupt_known_signature_is_corrupt_image_not_unsupported() {
    let mut bad_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bad_png.extend_from_slice(&[0x5A; 64]);
    let whole = png_bytes(W, H, None);
    let mut bad_gif = b"GIF89a".to_vec();
    bad_gif.extend_from_slice(&[0x5A; 64]);
    let mut bad_bmp = b"BM".to_vec();
    bad_bmp.extend_from_slice(&[0x5A; 64]);
    let mut bad_tiff = b"II*\0".to_vec();
    bad_tiff.extend_from_slice(&[0x5A; 64]);
    for bytes in [
        bad_png,
        whole[..whole.len() / 2].to_vec(),
        bad_gif,
        bad_bmp,
        bad_tiff,
    ] {
        let e = run(&bytes).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CorruptImage, "{e:?}");
    }
}

#[test]
fn platform_and_unknown_formats_stay_unsupported() {
    let mut heic = vec![0, 0, 0, 0x18];
    heic.extend_from_slice(b"ftypheic");
    let mut avif = vec![0, 0, 0, 0x18];
    avif.extend_from_slice(b"ftypavif");
    for mut bytes in [heic, avif, vec![0xFF, 0x0A], b"%PDF-1.7 hello".to_vec()] {
        bytes.resize(64, 0);
        let e = run(&bytes).unwrap_err();
        assert_eq!(e.code(), ErrorCode::UnsupportedFormat, "{e:?}");
    }
}
