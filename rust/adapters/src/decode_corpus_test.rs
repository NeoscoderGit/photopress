//! Per-format decoder corpus and corrupt-input tests (add-native-image-input 6.1, 6.3).
//! Every file is generated in-test (no real photos, no binaries committed) and goes through
//! the real `FormatDecoder` route. Corpus: small, rotated, alpha, CMYK, 16-bit, truncated.
//! Corrupt set: truncation at many offsets, seeded bit-flips, fake huge headers. A hostile
//! file may only end in `CorruptImage` or `UnsupportedFormat`, never a panic (a panic caught
//! inside a codec would surface as step `decode_panic` and fails here).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::io::Cursor;
use std::panic::{catch_unwind, AssertUnwindSafe};

use photopress_core::ports::{Decoder, FramedDecode};
use photopress_core::sniff::sniff;
use photopress_domain::{ErrorCode, ImageFormat, Orientation, OutputFrame, PixelFormat, PortError};
use tiff::encoder::colortype::{Gray16, Gray8, CMYK16, CMYK8, RGB16, RGB8, RGBA8};
use tiff::encoder::{Compression, DeflateLevel, TiffEncoder};
use tiff::tags::Tag;

use crate::FormatDecoder;

pub(crate) const RED: [u8; 3] = [200, 30, 30];
pub(crate) const BLUE: [u8; 3] = [30, 30, 200];

/// Decodes `bytes` as `format` into the default 1920x1080 frame. A panic that escapes a codec
/// is reported as a failing step (`decode_panic`). Defence in depth: JPEG contains its own
/// panics (`jpeg.rs` `contain_panic`, `jpeg_turbo.rs` `catch_unwind`) and the rest sit in
/// `format_decoder.rs`, so this should never fire.
pub(crate) fn decode(bytes: &[u8], format: ImageFormat) -> Result<FramedDecode, PortError> {
    catch_unwind(AssertUnwindSafe(|| {
        FormatDecoder::new().decode_for_frame(
            &mut Cursor::new(bytes.to_vec()),
            format,
            &OutputFrame::default(),
        )
    }))
    .unwrap_or(Err(PortError::DecodeFailed {
        step: "decode_panic",
    }))
}

/// Ok, or an error that is only corrupt/unsupported and not a swallowed panic.
fn assert_clean(r: &Result<FramedDecode, PortError>, what: &str) {
    if let Err(e) = r {
        assert!(
            matches!(
                e.code(),
                ErrorCode::CorruptImage | ErrorCode::UnsupportedFormat
            ),
            "{what}: {e:?}"
        );
        assert!(
            !matches!(e, PortError::DecodeFailed { step } if *step == "decode_panic"),
            "{what}: codec panicked"
        );
    }
}

fn code_of(r: Result<FramedDecode, PortError>) -> ErrorCode {
    match r {
        Err(e) => e.code(),
        Ok(_) => panic!("expected an error"),
    }
}

// ---- generators ---------------------------------------------------------------------------

/// `w x h` image of `N` bytes per pixel: `left` for the left half, `right` for the right half.
fn halves<T: Copy, const N: usize>(w: u32, h: u32, left: [T; N], right: [T; N]) -> Vec<T> {
    let mut v = Vec::new();
    for _ in 0..h {
        for x in 0..w {
            v.extend_from_slice(if x < w / 2 { &left } else { &right });
        }
    }
    v
}

fn be16(c: [u16; 3]) -> [u8; 6] {
    let mut o = [0u8; 6];
    for (d, s) in o.chunks_mut(2).zip(c) {
        d.copy_from_slice(&s.to_be_bytes());
    }
    o
}

/// Bare little-endian TIFF block carrying only Orientation (PNG `eXIf` payload).
fn exif_tiff_block(o: u16) -> Vec<u8> {
    let mut t = vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0];
    t.extend_from_slice(&0x0112u16.to_le_bytes());
    t.extend_from_slice(&3u16.to_le_bytes());
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&o.to_le_bytes());
    t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    t
}

pub(crate) fn jpeg(w: u16, h: u16, orientation: Option<u16>) -> Vec<u8> {
    let plain = crate::testutil::gradient_jpeg(w, h);
    match orientation {
        None => plain,
        Some(o) => {
            let mut payload = b"Exif\0\0".to_vec();
            payload.extend_from_slice(&exif_tiff_block(o));
            crate::testutil::with_app1(&plain, &payload)
        }
    }
}

fn png_with(
    (w, h): (u32, u32),
    color: png::ColorType,
    depth: png::BitDepth,
    data: &[u8],
    exif: Option<Vec<u8>>,
    palette: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut info = png::Info::with_size(w, h);
    info.color_type = color;
    info.bit_depth = depth;
    info.exif_metadata = exif.map(Into::into);
    info.palette = palette.map(Into::into);
    let mut out = Vec::new();
    let mut enc = png::Encoder::with_info(&mut out, info).unwrap();
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().unwrap();
    wr.write_image_data(data).unwrap();
    wr.finish().unwrap();
    out
}

pub(crate) fn png_rgb(w: u32, h: u32) -> Vec<u8> {
    png_with(
        (w, h),
        png::ColorType::Rgb,
        png::BitDepth::Eight,
        &halves(w, h, RED, BLUE),
        None,
        None,
    )
}

fn gif_with(w: u16, h: u16, transparent: Option<u8>, interlaced: bool, frames: u8) -> Vec<u8> {
    let palette = [200, 30, 30, 30, 30, 200];
    let idx = halves(u32::from(w), u32::from(h), [0u8], [1u8]);
    let mut out = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
        for _ in 0..frames {
            let mut f = gif::Frame::from_indexed_pixels(w, h, idx.clone(), transparent);
            f.interlaced = interlaced;
            enc.write_frame(&f).unwrap();
            // Second frame, if any, is all blue: the decoder must keep to the first.
            if frames > 1 {
                break;
            }
        }
        if frames > 1 {
            let f = gif::Frame::from_indexed_pixels(w, h, vec![1u8; idx.len()], None);
            enc.write_frame(&f).unwrap();
        }
    }
    out
}

/// BMP with `bpp` 24, 32 or 8 (grey-ramp palette is not used: palette 0 = red, 1 = blue).
pub(crate) fn bmp_with(w: u32, h: u32, bpp: u16, top_down: bool) -> Vec<u8> {
    let palette: Vec<u8> = if bpp == 8 {
        vec![30, 30, 200, 0, 200, 30, 30, 0] // BGRA entries: red, blue
    } else {
        Vec::new()
    };
    let row = usize::try_from(w * u32::from(bpp)).unwrap().div_ceil(32) * 4;
    let offset = 54 + u32::try_from(palette.len()).unwrap();
    let mut out = b"BM".to_vec();
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&i32::try_from(w).unwrap().to_le_bytes());
    let hh = i32::try_from(h).unwrap();
    out.extend_from_slice(&(if top_down { -hh } else { hh }).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&bpp.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&[0; 12]);
    out.extend_from_slice(&u32::try_from(palette.len() / 4).unwrap().to_le_bytes()); // colours used
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&palette);
    for _ in 0..h {
        let mut line = Vec::new();
        for x in 0..w {
            let left = x < w / 2;
            match bpp {
                24 => line.extend_from_slice(if left { &[30, 30, 200] } else { &[200, 30, 30] }),
                32 => line.extend_from_slice(if left {
                    &[30, 30, 200, 255]
                } else {
                    &[200, 30, 30, 255]
                }),
                _ => line.push(u8::from(!left)),
            }
        }
        line.resize(row, 0);
        out.extend_from_slice(&line);
    }
    out
}

macro_rules! tiff_of {
    ($ty:ty, $w:expr, $h:expr, $data:expr, $orient:expr, $comp:expr, $rps:expr) => {{
        let mut buf = Vec::new();
        {
            let mut enc = TiffEncoder::new(Cursor::new(&mut buf))
                .unwrap()
                .with_compression($comp);
            let mut image = enc.new_image::<$ty>($w, $h).unwrap();
            if let Some(o) = $orient {
                image.encoder().write_tag(Tag::Orientation, o).unwrap();
            }
            if let Some(r) = $rps {
                image.rows_per_strip(r).unwrap();
            }
            image.write_data($data).unwrap();
        }
        buf
    }};
}

pub(crate) fn tiff_rgb(w: u32, h: u32) -> Vec<u8> {
    tiff_of!(
        RGB8,
        w,
        h,
        &halves(w, h, RED, BLUE),
        None::<u16>,
        Compression::Uncompressed,
        None::<u32>
    )
}

#[cfg(feature = "webp")]
pub(crate) fn webp_lossy(w: u32, h: u32) -> Vec<u8> {
    let data = halves(w, h, RED, BLUE);
    webp::Encoder::new(&data, webp::PixelLayout::Rgb, w, h)
        .encode(90.0)
        .to_vec()
}

/// One small valid file per Rust-decodable format, for the corrupt-input tests.
pub(crate) fn base_files() -> Vec<(&'static str, ImageFormat, Vec<u8>)> {
    let mut v = vec![
        ("jpeg", ImageFormat::Jpeg, jpeg(48, 32, Some(6))),
        ("png", ImageFormat::Png, png_rgb(48, 32)),
        ("gif", ImageFormat::Gif, gif_with(48, 32, None, true, 1)),
        ("bmp", ImageFormat::Bmp, bmp_with(48, 32, 24, false)),
        ("tiff", ImageFormat::Tiff, tiff_rgb(48, 32)),
        (
            "tiff_lzw",
            ImageFormat::Tiff,
            tiff_of!(
                RGB8,
                48,
                32,
                &halves(48, 32, RED, BLUE),
                Some(6u16),
                Compression::Lzw,
                Some(5u32)
            ),
        ),
    ];
    #[cfg(feature = "webp")]
    v.push(("webp", ImageFormat::Webp, webp_lossy(48, 32)));
    v
}

// ---- 6.1 corpus ---------------------------------------------------------------------------

/// Decodes and checks size, pixel format, orientation and the colour at the left and right
/// quarter points (alpha composites over white, so expectations are plain RGB).
fn check(
    name: &str,
    format: ImageFormat,
    bytes: &[u8],
    dims: (u32, u32),
    orientation: Orientation,
    colors: ([u8; 3], [u8; 3]),
    tol: u8,
) {
    let d = decode(bytes, format).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    let p = &d.pixels;
    assert_eq!((p.width, p.height), dims, "{name} dims");
    assert_eq!(p.format, PixelFormat::Rgb8, "{name} format");
    assert_eq!(d.orientation, orientation, "{name} orientation");
    let at = |x: u32, y: u32| -> [u8; 3] {
        let o = usize::try_from(y).unwrap() * p.stride + usize::try_from(x).unwrap() * 3;
        [p.data[o], p.data[o + 1], p.data[o + 2]]
    };
    for (got, want, side) in [
        (at(p.width / 4, p.height / 2), colors.0, "left"),
        (at(3 * p.width / 4, p.height / 2), colors.1, "right"),
    ] {
        for c in 0..3 {
            assert!(
                got[c].abs_diff(want[c]) <= tol,
                "{name} {side}: got {got:?} want {want:?}"
            );
        }
    }
}

const W: u32 = 96;
const H: u32 = 64;
const WHITE: [u8; 3] = [255, 255, 255];

#[test]
fn jpeg_corpus() {
    let up = Orientation::Up;
    let jpg = jpeg(96, 64, None);
    // Gradient (R = x, G = y): only size and orientation are meaningful here.
    let d = decode(&jpg, ImageFormat::Jpeg).unwrap();
    assert_eq!((d.pixels.width, d.pixels.height, d.orientation), (W, H, up));
    let d = decode(&jpeg(96, 64, Some(6)), ImageFormat::Jpeg).unwrap();
    assert_eq!(d.orientation, Orientation::Right);
    let d = decode(&jpeg(1, 1, None), ImageFormat::Jpeg).unwrap();
    assert_eq!((d.pixels.width, d.pixels.height), (1, 1));
    // CMYK JPEG: converted or routed, never a crash.
    let mut cmyk = Vec::new();
    jpeg_encoder::Encoder::new(&mut cmyk, 85)
        .encode(&[0u8; 96 * 64 * 4], 96, 64, jpeg_encoder::ColorType::Cmyk)
        .unwrap();
    assert_clean(&decode(&cmyk, ImageFormat::Jpeg), "cmyk jpeg");
    // Truncated: libjpeg may pad, so only "clean outcome" is required.
    assert_clean(&decode(&jpg[..jpg.len() / 2], ImageFormat::Jpeg), "trunc");
}

#[test]
fn png_corpus() {
    use png::{BitDepth::Eight, BitDepth::Sixteen, ColorType as C};
    let f = ImageFormat::Png;
    let up = Orientation::Up;
    let dims = (W, H);
    let rgb = png_rgb(W, H);
    check("png rgb", f, &rgb, dims, up, (RED, BLUE), 0);
    check("png 1x1", f, &png_rgb(1, 1), (1, 1), up, (BLUE, BLUE), 0);
    let rgba = halves(W, H, [200, 30, 30, 255], [30, 30, 200, 0]);
    let b = png_with(dims, C::Rgba, Eight, &rgba, None, None);
    check("png alpha", f, &b, dims, up, (RED, WHITE), 1);
    let gray = halves(W, H, [100u8], [200u8]);
    let b = png_with(dims, C::Grayscale, Eight, &gray, None, None);
    check("png gray", f, &b, dims, up, ([100; 3], [200; 3]), 0);
    let wide = halves(
        W,
        H,
        be16([200 * 257, 30 * 257, 30 * 257]),
        be16([0, 0, 65535]),
    );
    let b = png_with(dims, C::Rgb, Sixteen, &wide, None, None);
    check("png 16-bit", f, &b, dims, up, (RED, [0, 0, 255]), 1);
    let idx = halves(W, H, [0u8], [1u8]);
    let pal = vec![200, 30, 30, 30, 30, 200];
    let b = png_with(dims, C::Indexed, Eight, &idx, None, Some(pal));
    check("png palette", f, &b, dims, up, (RED, BLUE), 0);
    let exif = Some(exif_tiff_block(6));
    let b = png_with(dims, C::Rgb, Eight, &halves(W, H, RED, BLUE), exif, None);
    check(
        "png rotated",
        f,
        &b,
        dims,
        Orientation::Right,
        (RED, BLUE),
        0,
    );
    assert_eq!(
        code_of(decode(&rgb[..rgb.len() / 2], f)),
        ErrorCode::CorruptImage
    );
}

#[test]
fn gif_corpus() {
    let f = ImageFormat::Gif;
    let up = Orientation::Up;
    let (w, h) = (u16::try_from(W).unwrap(), u16::try_from(H).unwrap());
    let dims = (W, H);
    check(
        "gif",
        f,
        &gif_with(w, h, None, false, 1),
        dims,
        up,
        (RED, BLUE),
        0,
    );
    check(
        "gif interlaced",
        f,
        &gif_with(w, h, None, true, 1),
        dims,
        up,
        (RED, BLUE),
        0,
    );
    check(
        "gif alpha",
        f,
        &gif_with(w, h, Some(1), false, 1),
        dims,
        up,
        (RED, WHITE),
        0,
    );
    check(
        "gif 2 frames",
        f,
        &gif_with(w, h, None, false, 2),
        dims,
        up,
        (RED, BLUE),
        0,
    );
    check(
        "gif 1x1",
        f,
        &gif_with(1, 1, None, false, 1),
        (1, 1),
        up,
        (BLUE, BLUE),
        0,
    );
    let g = gif_with(w, h, None, false, 1);
    assert_eq!(
        code_of(decode(&g[..g.len() / 2], f)),
        ErrorCode::CorruptImage
    );
}

#[test]
fn bmp_corpus() {
    let f = ImageFormat::Bmp;
    let up = Orientation::Up;
    let dims = (W, H);
    for (name, bpp, top_down) in [
        ("bmp 24 bottom-up", 24, false),
        ("bmp 24 top-down", 24, true),
        ("bmp 32", 32, false),
        ("bmp 8 palette", 8, false),
    ] {
        let b = bmp_with(W, H, bpp, top_down);
        check(name, f, &b, dims, up, (RED, BLUE), 0);
    }
    // Odd width exercises row padding.
    check(
        "bmp 1x1",
        f,
        &bmp_with(1, 1, 24, false),
        (1, 1),
        up,
        (BLUE, BLUE),
        0,
    );
    let b = bmp_with(W, H, 24, false);
    assert_eq!(
        code_of(decode(&b[..b.len() / 2], f)),
        ErrorCode::CorruptImage
    );
}

#[test]
fn tiff_corpus() {
    let f = ImageFormat::Tiff;
    let (up, dims) = (Orientation::Up, (W, H));
    let none = Compression::Uncompressed;
    let rgb = halves(W, H, RED, BLUE);
    let plain = tiff_rgb(W, H);
    check("tiff rgb", f, &plain, dims, up, (RED, BLUE), 0);
    check("tiff 1x1", f, &tiff_rgb(1, 1), (1, 1), up, (BLUE, BLUE), 0);
    let b = tiff_of!(RGB8, W, H, &rgb, None::<u16>, Compression::Lzw, None::<u32>);
    check("tiff lzw", f, &b, dims, up, (RED, BLUE), 0);
    let c = Compression::Deflate(DeflateLevel::Fast);
    let b = tiff_of!(RGB8, W, H, &rgb, None::<u16>, c, Some(7u32));
    check("tiff deflate strips", f, &b, dims, up, (RED, BLUE), 0);
    let b = tiff_of!(RGB8, W, H, &rgb, Some(6u16), none, None::<u32>);
    check(
        "tiff rotated",
        f,
        &b,
        dims,
        Orientation::Right,
        (RED, BLUE),
        0,
    );
    let rgba = halves(W, H, [200, 30, 30, 255], [30, 30, 200, 0]);
    let b = tiff_of!(RGBA8, W, H, &rgba, None::<u16>, none, None::<u32>);
    check("tiff alpha", f, &b, dims, up, (RED, WHITE), 1);
    let gray = halves(W, H, [100u8], [200u8]);
    let b = tiff_of!(Gray8, W, H, &gray, None::<u16>, none, None::<u32>);
    check("tiff gray", f, &b, dims, up, ([100; 3], [200; 3]), 0);
    let g16: Vec<u16> = halves(W, H, [100u16 * 257], [200u16 * 257]);
    let b = tiff_of!(Gray16, W, H, &g16, None::<u16>, none, None::<u32>);
    check("tiff gray 16-bit", f, &b, dims, up, ([100; 3], [200; 3]), 1);
    let c16: Vec<u16> = halves(W, H, [200 * 257, 30 * 257, 30 * 257], [0, 0, 65535]);
    let b = tiff_of!(RGB16, W, H, &c16, None::<u16>, none, None::<u32>);
    check("tiff rgb 16-bit", f, &b, dims, up, (RED, [0, 0, 255]), 1);
    // CMYK 8-bit: red = M+Y, blue = C+M, converted naively to RGB.
    let cmyk = halves(W, H, [0, 255, 255, 0], [255, 255, 0, 0]);
    let b = tiff_of!(CMYK8, W, H, &cmyk, None::<u16>, none, None::<u32>);
    check("tiff cmyk", f, &b, dims, up, ([255, 0, 0], [0, 0, 255]), 0);
    // CMYK 16-bit is not converted here: platform route.
    let c16k: Vec<u16> = vec![0; 8 * 8 * 4];
    let b = tiff_of!(CMYK16, 8, 8, &c16k, None::<u16>, none, None::<u32>);
    assert_eq!(code_of(decode(&b, f)), ErrorCode::UnsupportedFormat);
    assert_eq!(
        code_of(decode(&plain[..plain.len() - 20], f)),
        ErrorCode::CorruptImage
    );
}

#[cfg(feature = "webp")]
#[test]
fn webp_corpus() {
    let f = ImageFormat::Webp;
    let (up, dims) = (Orientation::Up, (W, H));
    let lossy = webp_lossy(W, H);
    check("webp lossy", f, &lossy, dims, up, (RED, BLUE), 14);
    check(
        "webp 1x1",
        f,
        &webp_lossy(1, 1),
        (1, 1),
        up,
        (BLUE, BLUE),
        14,
    );
    let rgba = halves(W, H, [200, 30, 30, 255], [30, 30, 200, 0]);
    let b = webp::Encoder::new(&rgba, webp::PixelLayout::Rgba, W, H).encode(90.0);
    check("webp alpha", f, &b, dims, up, (RED, WHITE), 14);
    let rgb = halves(W, H, RED, BLUE);
    let b = webp::Encoder::new(&rgb, webp::PixelLayout::Rgb, W, H).encode_lossless();
    check("webp lossless", f, &b, dims, up, (RED, BLUE), 1);
    assert_eq!(
        code_of(decode(&lossy[..lossy.len() / 2], f)),
        ErrorCode::CorruptImage
    );
}

#[test]
fn platform_formats_route_away_from_rust() {
    let mut avif = vec![0, 0, 0, 0x18];
    avif.extend_from_slice(b"ftypavif");
    let mut heic = vec![0, 0, 0, 0x18];
    heic.extend_from_slice(b"ftypheic");
    for mut bytes in [avif, heic] {
        bytes.resize(64, 0);
        let fmt = sniff(&bytes).unwrap().decodable();
        assert_eq!(fmt, None);
    }
    for f in [ImageFormat::Avif, ImageFormat::Heic] {
        assert_eq!(code_of(decode(&[0u8; 64], f)), ErrorCode::UnsupportedFormat);
    }
    // DNG: a TIFF container carrying DNGVersion is not decoded as its preview IFD.
    let mut buf = Vec::new();
    {
        let mut enc = TiffEncoder::new(Cursor::new(&mut buf)).unwrap();
        let mut image = enc.new_image::<RGB8>(2, 2).unwrap();
        image
            .encoder()
            .write_tag(Tag::Unknown(50706), &[1u8, 4, 0, 0][..])
            .unwrap();
        image.write_data(&[0u8; 12]).unwrap();
    }
    assert_eq!(sniff(&buf).unwrap().decodable(), Some(ImageFormat::Tiff));
    assert_eq!(
        code_of(decode(&buf, ImageFormat::Tiff)),
        ErrorCode::UnsupportedFormat
    );
}

// ---- 6.3 corrupt and fuzz -----------------------------------------------------------------

/// Deterministic xorshift64* (no dependency, same sequence every run).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n.max(1)).unwrap()).unwrap()
    }
}

#[test]
fn truncation_at_many_offsets_is_clean() {
    for (name, format, bytes) in base_files() {
        let n = bytes.len();
        let step = (n / 400).max(1);
        // Every offset in the head (headers), then a stride across the body, then the tail.
        let mut offsets: Vec<usize> = (0..n.min(96)).collect();
        offsets.extend((96..n).step_by(step));
        offsets.extend(n.saturating_sub(16)..n);
        for cut in offsets {
            let r = decode(&bytes[..cut], format);
            assert_clean(&r, &format!("{name} cut at {cut}/{n}"));
            // A cut inside the header or pixel data is never a successful decode,
            // except JPEG (libjpeg pads) and a missing trailer (GIF `;`, PNG IEND).
            let slack = match format {
                ImageFormat::Jpeg => n,
                // IEND chunk (12) plus the last IDAT CRC and zlib Adler-32 (8): rows are all in.
                ImageFormat::Png => 21,
                ImageFormat::Gif => 1,
                // The VP8 bit reader tolerates a few missing final bytes.
                ImageFormat::Webp => 8,
                _ => 0,
            };
            if cut + slack < n {
                assert!(r.is_err(), "{name} decoded a file cut at {cut}/{n}");
            }
        }
    }
}

#[test]
fn seeded_bit_flips_are_clean() {
    for (name, format, bytes) in base_files() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ u64::try_from(bytes.len()).unwrap());
        for round in 0..250 {
            let mut b = bytes.clone();
            // Early rounds hit the header region where sizes and tags live.
            let flips = 1 + rng.below(3);
            for _ in 0..flips {
                let pos = if round % 2 == 0 {
                    rng.below(b.len().min(160))
                } else {
                    rng.below(b.len())
                };
                b[pos] ^= 1 << rng.below(8);
            }
            assert_clean(&decode(&b, format), &format!("{name} flip round {round}"));
        }
    }
}

/// Little-endian CRC-32 for patching PNG chunk checksums.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A small valid file whose header claims a huge image (`side` x `side`); data stays tiny.
pub(crate) fn bomb(name: &str, side: u32) -> (ImageFormat, Vec<u8>) {
    match name {
        "jpeg" => {
            let mut b = jpeg(16, 16, None);
            let sof = b.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
            let s = u16::try_from(side.min(65_535)).unwrap().to_be_bytes();
            b[sof + 5..sof + 7].copy_from_slice(&s);
            b[sof + 7..sof + 9].copy_from_slice(&s);
            (ImageFormat::Jpeg, b)
        }
        "png" => {
            let mut b = png_rgb(16, 16);
            b[16..20].copy_from_slice(&side.to_be_bytes());
            b[20..24].copy_from_slice(&side.to_be_bytes());
            let crc = crc32(&b[12..29]);
            b[29..33].copy_from_slice(&crc.to_be_bytes());
            (ImageFormat::Png, b)
        }
        "gif" => {
            let mut b = gif_with(16, 16, None, false, 1);
            let s = u16::try_from(side.min(65_535)).unwrap().to_le_bytes();
            for at in [6, 8] {
                b[at..at + 2].copy_from_slice(&s);
            }
            let desc = b.iter().skip(13).position(|&x| x == 0x2C).unwrap() + 13;
            for at in [desc + 5, desc + 7] {
                b[at..at + 2].copy_from_slice(&s);
            }
            (ImageFormat::Gif, b)
        }
        "bmp" => {
            let mut b = bmp_with(16, 16, 24, false);
            b[18..22].copy_from_slice(&side.to_le_bytes());
            b[22..26].copy_from_slice(&side.to_le_bytes());
            (ImageFormat::Bmp, b)
        }
        "tiff" => {
            let mut b = tiff_rgb(16, 16);
            let ifd = usize::try_from(u32::from_le_bytes(b[4..8].try_into().unwrap())).unwrap();
            let n = usize::from(u16::from_le_bytes(b[ifd..ifd + 2].try_into().unwrap()));
            for i in 0..n {
                let e = ifd + 2 + i * 12;
                let tag = u16::from_le_bytes(b[e..e + 2].try_into().unwrap());
                if tag == 256 || tag == 257 {
                    // LONG, count 1, value in place.
                    b[e + 2..e + 4].copy_from_slice(&4u16.to_le_bytes());
                    b[e + 8..e + 12].copy_from_slice(&side.to_le_bytes());
                }
            }
            (ImageFormat::Tiff, b)
        }
        #[cfg(feature = "webp")]
        "webp" => {
            let mut b = webp_lossy(16, 16);
            let at = b.windows(3).position(|w| w == [0x9D, 0x01, 0x2A]).unwrap() + 3;
            let s = u16::try_from(side.min(16_383)).unwrap().to_le_bytes();
            b[at..at + 2].copy_from_slice(&s);
            b[at + 2..at + 4].copy_from_slice(&s);
            (ImageFormat::Webp, b)
        }
        other => panic!("no bomb for {other}"),
    }
}

pub(crate) fn bomb_names() -> Vec<&'static str> {
    let mut v = vec!["jpeg", "png", "gif", "bmp", "tiff"];
    if cfg!(feature = "webp") {
        v.push("webp");
    }
    v
}

#[test]
fn fake_huge_headers_are_corrupt() {
    for name in bomb_names() {
        for side in [20_000, 60_000] {
            let (f, b) = bomb(name, side);
            let r = decode(&b, f);
            assert!(r.is_err(), "{name} {side}: decoded a bomb");
            assert_clean(&r, &format!("{name} bomb {side}"));
            assert_eq!(code_of(r), ErrorCode::CorruptImage, "{name} bomb {side}");
        }
    }
}

#[test]
fn zero_and_tiny_inputs_are_clean() {
    for f in [
        ImageFormat::Jpeg,
        ImageFormat::Png,
        ImageFormat::Gif,
        ImageFormat::Bmp,
        ImageFormat::Tiff,
        ImageFormat::Webp,
    ] {
        for n in [0usize, 1, 2, 7, 12] {
            assert_clean(&decode(&vec![0xFFu8; n], f), &format!("{f:?} {n} bytes"));
        }
    }
}
