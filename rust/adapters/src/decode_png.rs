//! PNG decode: row streaming over the `png` crate, box
//! downscale into the target-size buffer, Adam7 interlace, alpha-over-white.
//!
//! Memory is independent of the declared size: the `png` decoder gets a small
//! allocation limit (it holds one row, a few bytes per pixel of width), rows are
//! folded into the fitted target as they arrive, and data running out is
//! `CorruptImage`, so a fake header costs only the bytes that exist. Peak is the
//! accumulator (`dst_w * dst_h * 16` B, about 33 MiB at 1920x1080) plus one row.
//!
//! Non-interlaced files feed `RowScaler::push_row`. Adam7 passes deliver sparse pixels (a
//! pass row covers every 2nd..8th column of one source row) and feed
//! `RowScaler::push_pixels`; each pixel is folded exactly once, so the result equals the
//! non-interlaced decode of the same image.
//!
//! Orientation and EXIF come from an `eXIf` chunk before the image data (wrapped
//! as a minimal JPEG APP1 for the shared parser); absent means `Up`.

use std::io::BufReader;

use photopress_core::ports::{FramedDecode, ReadSeek};
use photopress_domain::{CaptureExif, ErrorCode, OutputFrame, PixelBuf, PortError};
use png::{BitDepth, ColorType, DecodingError, Limits, Transformations};

use crate::exif::parse_jpeg_exif;
use crate::row_scaler::{RowFormat, RowScaler};

/// Decoder allocation cap: a row at the widest sane width, never a frame.
const LIMIT_BYTES: usize = 16 * 1024 * 1024;
const IO_BUFFER: usize = 64 * 1024;

fn bad(step: &'static str) -> PortError {
    PortError::Domain {
        code: ErrorCode::CorruptImage,
        step,
    }
}

fn map_png(_e: DecodingError) -> PortError {
    bad("png_decode")
}

/// Adam7 passes as `(x0, y0, dx, dy)`.
const ADAM7: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

/// Number of positions `start, start+step, ...` below `n`.
fn count(n: u32, start: u32, step: u32) -> u32 {
    if n <= start {
        0
    } else {
        (n - start).div_ceil(step)
    }
}

fn format_of(color: ColorType, depth: BitDepth) -> Result<RowFormat, PortError> {
    Ok(match (color, depth) {
        (ColorType::Grayscale, BitDepth::Eight) => RowFormat::Gray8,
        (ColorType::GrayscaleAlpha, BitDepth::Eight) => RowFormat::GrayA8,
        (ColorType::Rgb, BitDepth::Eight) => RowFormat::Rgb8,
        (ColorType::Rgba, BitDepth::Eight) => RowFormat::Rgba8,
        (ColorType::Grayscale, BitDepth::Sixteen) => RowFormat::Gray16Be,
        (ColorType::GrayscaleAlpha, BitDepth::Sixteen) => RowFormat::GrayA16Be,
        (ColorType::Rgb, BitDepth::Sixteen) => RowFormat::Rgb16Be,
        (ColorType::Rgba, BitDepth::Sixteen) => RowFormat::Rgba16Be,
        _ => return Err(bad("png_color_type")),
    })
}

/// EXIF from the PNG `eXIf` chunk (a bare TIFF block), via the JPEG APP1 parser.
fn exif_of(tiff: Option<&[u8]>) -> CaptureExif {
    let Some(tiff) = tiff else {
        return CaptureExif::empty();
    };
    let Ok(len) = u16::try_from(tiff.len() + 8) else {
        return CaptureExif::empty();
    };
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
    jpeg.extend_from_slice(&len.to_be_bytes());
    jpeg.extend_from_slice(b"Exif\0\0");
    jpeg.extend_from_slice(tiff);
    jpeg.extend_from_slice(&[0xFF, 0xD9]);
    parse_jpeg_exif(&jpeg)
}

pub(crate) fn decode_png(
    source: &mut dyn ReadSeek,
    frame: &OutputFrame,
) -> Result<FramedDecode, PortError> {
    let mut dec = png::Decoder::new_with_limits(
        BufReader::with_capacity(IO_BUFFER, source),
        Limits { bytes: LIMIT_BYTES },
    );
    dec.set_transformations(Transformations::EXPAND);
    dec.set_ignore_text_chunk(true);
    dec.set_ignore_iccp_chunk(true);
    let mut reader = dec.read_info().map_err(map_png)?;
    let (w, h, interlaced) = {
        let i = reader.info();
        (i.width, i.height, i.interlaced)
    };
    let exif = exif_of(reader.info().exif_metadata.as_deref());
    let (color, depth) = reader.output_color_type();
    let fmt = format_of(color, depth)?;
    let (dw, dh) = frame.fit(w, h);

    let pixels = if interlaced {
        decode_adam7(&mut reader, (w, h), (dw, dh), fmt)?
    } else {
        let mut scaler = RowScaler::new(w, h, dw, dh)?;
        for y in 0..h {
            let row = reader
                .next_row()
                .map_err(map_png)?
                .ok_or(bad("png_truncated"))?;
            scaler.push_row(y, row.data(), fmt)?;
        }
        scaler.finish()?
    };
    Ok(FramedDecode {
        pixels,
        orientation: exif.orientation,
        exif,
        source_size: Some((w, h)),
    })
}

fn decode_adam7<R: std::io::BufRead + std::io::Seek>(
    reader: &mut png::Reader<R>,
    (w, h): (u32, u32),
    (dw, dh): (u32, u32),
    fmt: RowFormat,
) -> Result<PixelBuf, PortError> {
    let mut acc = RowScaler::new(w, h, dw, dh)?;
    let mut pass = 0usize;
    let mut line = 0u32;
    let skip_empty = |mut p: usize| {
        while let Some(&(x0, y0, dx, dy)) = ADAM7.get(p) {
            if count(w, x0, dx) > 0 && count(h, y0, dy) > 0 {
                break;
            }
            p += 1;
        }
        p
    };
    pass = skip_empty(pass);
    while let Some(row) = reader.next_interlaced_row().map_err(map_png)? {
        let &(x0, y0, dx, dy) = ADAM7.get(pass).ok_or(bad("png_adam7"))?;
        let data = row.data();
        acc.push_pixels(y0 + line * dy, x0, dx, data, fmt)?;
        line += 1;
        if line >= count(h, y0, dy) {
            pass = skip_empty(pass + 1);
            line = 0;
        }
    }
    if pass < ADAM7.len() {
        return Err(bad("png_truncated"));
    }
    acc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn frame() -> OutputFrame {
        OutputFrame {
            long_px: 1920,
            short_px: 1080,
        }
    }

    fn dec(bytes: &[u8]) -> Result<FramedDecode, PortError> {
        decode_png(&mut Cursor::new(bytes.to_vec()), &frame())
    }

    fn code(e: PortError) -> ErrorCode {
        e.code()
    }

    struct Spec<'a> {
        w: u32,
        h: u32,
        color: png::ColorType,
        depth: png::BitDepth,
        palette: Option<&'a [u8]>,
        trns: Option<&'a [u8]>,
    }

    fn encode(s: &Spec, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, s.w, s.h);
        enc.set_color(s.color);
        enc.set_depth(s.depth);
        enc.set_compression(png::Compression::Fast);
        if let Some(p) = s.palette {
            enc.set_palette(p.to_vec());
        }
        if let Some(t) = s.trns {
            enc.set_trns(t.to_vec());
        }
        let mut w = enc.write_header().unwrap();
        w.write_image_data(data).unwrap();
        w.finish().unwrap();
        out
    }

    fn rgb_img(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                v.push(u8::try_from((x * 5 + y) % 256).unwrap());
                v.push(u8::try_from((x + y * 3) % 256).unwrap());
                v.push(u8::try_from((x * 2 + y * 2) % 256).unwrap());
            }
        }
        v
    }

    fn rgb_spec(w: u32, h: u32) -> Spec<'static> {
        Spec {
            w,
            h,
            color: png::ColorType::Rgb,
            depth: png::BitDepth::Eight,
            palette: None,
            trns: None,
        }
    }

    #[test]
    fn rgb_identity() {
        let img = rgb_img(13, 9);
        let out = dec(&encode(&rgb_spec(13, 9), &img)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (13, 9));
        assert_eq!(out.pixels.data, img);
        assert_eq!(out.source_size, Some((13, 9)));
        assert_eq!(out.orientation, photopress_domain::Orientation::Up);
    }

    #[test]
    fn rgba_over_white() {
        let s = Spec {
            color: png::ColorType::Rgba,
            ..rgb_spec(3, 1)
        };
        let img = [0, 0, 0, 0, 10, 20, 30, 255, 0, 0, 0, 128];
        let out = dec(&encode(&s, &img)).unwrap();
        assert_eq!(out.pixels.data[..6], [255, 255, 255, 10, 20, 30]);
        assert_eq!(out.pixels.data[6..], [127, 127, 127]);
    }

    #[test]
    fn gray_and_gray_alpha() {
        let s = Spec {
            color: png::ColorType::Grayscale,
            ..rgb_spec(2, 1)
        };
        let out = dec(&encode(&s, &[0, 200])).unwrap();
        assert_eq!(out.pixels.data, [0, 0, 0, 200, 200, 200]);
        let s = Spec {
            color: png::ColorType::GrayscaleAlpha,
            ..rgb_spec(2, 1)
        };
        let out = dec(&encode(&s, &[50, 255, 50, 0])).unwrap();
        assert_eq!(out.pixels.data, [50, 50, 50, 255, 255, 255]);
    }

    #[test]
    fn palette_with_trns() {
        let pal = [255, 0, 0, 0, 0, 255];
        let s = Spec {
            color: png::ColorType::Indexed,
            palette: Some(&pal),
            trns: Some(&[0]),
            ..rgb_spec(2, 1)
        };
        let out = dec(&encode(&s, &[0, 1])).unwrap();
        // index 0 is red but fully transparent -> white; index 1 blue opaque.
        assert_eq!(out.pixels.data, [255, 255, 255, 0, 0, 255]);
    }

    #[test]
    fn sixteen_bit_keeps_high_byte() {
        let s = Spec {
            depth: png::BitDepth::Sixteen,
            ..rgb_spec(1, 1)
        };
        let out = dec(&encode(&s, &[0x80, 0xFF, 0x12, 0x00, 0xFF, 0x01])).unwrap();
        assert_eq!(out.pixels.data, [0x80, 0x12, 0xFF]);
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 == 1 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
        let mut td = kind.to_vec();
        td.extend_from_slice(body);
        out.extend_from_slice(&td);
        out.extend_from_slice(&crc32(&td).to_be_bytes());
    }

    /// zlib stream of stored (uncompressed) deflate blocks.
    fn zlib_stored(raw: &[u8]) -> Vec<u8> {
        let mut z = vec![0x78, 0x01];
        let mut blocks = raw.chunks(65_535).peekable();
        if blocks.peek().is_none() {
            z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
        }
        while let Some(b) = blocks.next() {
            let len = u16::try_from(b.len()).unwrap();
            z.push(u8::from(blocks.peek().is_none()));
            z.extend_from_slice(&len.to_le_bytes());
            z.extend_from_slice(&(!len).to_le_bytes());
            z.extend_from_slice(b);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in raw {
            a = (a + u32::from(x)) % 65_521;
            b = (b + a) % 65_521;
        }
        z.extend_from_slice(&((b << 16) | a).to_be_bytes());
        z
    }

    fn header(w: u32, h: u32, interlace: u8) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, interlace]);
        chunk(&mut out, b"IHDR", &ihdr);
        out
    }

    /// Adam7 RGB8 PNG of `img` (filter 0 everywhere).
    fn adam7_png(w: u32, h: u32, img: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        for (x0, y0, dx, dy) in ADAM7 {
            if count(w, x0, dx) == 0 {
                continue;
            }
            for l in 0..count(h, y0, dy) {
                raw.push(0);
                for k in 0..count(w, x0, dx) {
                    let o = usize::try_from(((y0 + l * dy) * w + x0 + k * dx) * 3).unwrap();
                    raw.extend_from_slice(&img[o..o + 3]);
                }
            }
        }
        let mut out = header(w, h, 1);
        chunk(&mut out, b"IDAT", &zlib_stored(&raw));
        chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn adam7_matches_non_interlaced() {
        for (w, h) in [(37, 29), (3, 2), (1, 1), (700, 500)] {
            let img = rgb_img(w, h);
            let plain = dec(&encode(&rgb_spec(w, h), &img)).unwrap();
            let adam = dec(&adam7_png(w, h, &img)).unwrap();
            assert_eq!(
                (plain.pixels.width, plain.pixels.height),
                (adam.pixels.width, adam.pixels.height)
            );
            assert_eq!(plain.pixels.data, adam.pixels.data, "{w}x{h}");
        }
        // Downscale path (small frame) matches too.
        let img = rgb_img(900, 700);
        let small = OutputFrame {
            long_px: 480,
            short_px: 360,
        };
        let a = decode_png(&mut Cursor::new(encode(&rgb_spec(900, 700), &img)), &small).unwrap();
        let b = decode_png(&mut Cursor::new(adam7_png(900, 700, &img)), &small).unwrap();
        assert!(a.pixels.width <= 480 && a.pixels.height <= 360);
        assert_eq!(a.pixels.data, b.pixels.data);
    }

    #[test]
    fn large_source_downscales_to_fit() {
        let s = Spec {
            color: png::ColorType::Grayscale,
            ..rgb_spec(4000, 3000)
        };
        let img = vec![90u8; 4000 * 3000];
        let out = dec(&encode(&s, &img)).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (1440, 1080));
        assert_eq!(out.source_size, Some((4000, 3000)));
        assert!(out.pixels.data.iter().all(|&v| v == 90));
    }

    #[test]
    fn small_source_is_not_upscaled() {
        let out = dec(&encode(&rgb_spec(100, 50), &rgb_img(100, 50))).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (100, 50));
    }

    #[test]
    fn truncated_is_corrupt() {
        let bytes = encode(&rgb_spec(200, 200), &rgb_img(200, 200));
        let cut = &bytes[..bytes.len() / 2];
        assert_eq!(code(dec(cut).err().unwrap()), ErrorCode::CorruptImage);
        let adam = adam7_png(50, 50, &rgb_img(50, 50));
        let cut = &adam[..adam.len() - 40];
        assert_eq!(code(dec(cut).err().unwrap()), ErrorCode::CorruptImage);
        assert_eq!(
            code(dec(b"\x89PNG\r\n\x1a\nxxxx").err().unwrap()),
            ErrorCode::CorruptImage
        );
    }

    #[test]
    fn fake_huge_header_is_corrupt_and_cheap() {
        let mut out = header(60_000, 60_000, 0);
        chunk(&mut out, b"IDAT", &zlib_stored(&[0u8; 32])[..20]);
        let err = dec(&out).err().unwrap();
        assert_eq!(code(err), ErrorCode::CorruptImage);
        let mut out = header(60_000, 60_000, 1);
        chunk(&mut out, b"IDAT", &zlib_stored(&[0u8; 32])[..20]);
        assert_eq!(code(dec(&out).err().unwrap()), ErrorCode::CorruptImage);
    }

    #[test]
    fn exif_orientation_is_read() {
        // Minimal little-endian TIFF with one tag: orientation = 6.
        let mut tiff = b"II\x2a\0\x08\0\0\0".to_vec();
        tiff.extend_from_slice(&[1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let mut out = header(2, 2, 0);
        chunk(&mut out, b"eXIf", &tiff);
        let raw = [0u8; 2 * (1 + 6)];
        chunk(&mut out, b"IDAT", &zlib_stored(&raw));
        chunk(&mut out, b"IEND", &[]);
        let d = dec(&out).unwrap();
        assert_eq!(d.orientation, photopress_domain::Orientation::Right);
    }

    const ENV_FILE: &str = "PP_PNG_PEAK_FILE";

    fn hwm_kb() -> u64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        let l = s.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
        l.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Child entry: streams the PNG named by the env var, prints `HWM=<kB>`.
    #[test]
    fn peak_child() {
        let Ok(path) = std::env::var(ENV_FILE) else {
            return;
        };
        let mut f = std::fs::File::open(path).unwrap();
        let out = decode_png(&mut f, &frame()).unwrap();
        assert_eq!((out.pixels.width, out.pixels.height), (1440, 1080));
        println!("\nHWM={}", hwm_kb());
    }

    /// 8000x6000 RGB (144 MB raw) streamed from a temp file: peak stays far under the frame.
    #[test]
    #[ignore = "large; run with --ignored"]
    fn peak_large_png_streams() {
        let dir = std::env::temp_dir().join(format!("pp_png_peak_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.png");
        let (w, h) = (8000u32, 6000u32);
        {
            let file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            let mut enc = png::Encoder::new(file, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut wr = enc.write_header().unwrap();
            let mut sw = wr.stream_writer().unwrap();
            let mut row = vec![0u8; 8000 * 3];
            for y in 0..h {
                for (x, px) in (0u32..).zip(row.chunks_mut(3)) {
                    let v = [(x / 31 + y / 17) % 256, (x / 13) % 256, y / 23 % 256];
                    for (d, s) in px.iter_mut().zip(v) {
                        *d = u8::try_from(s).unwrap();
                    }
                }
                sw.write_all(&row).unwrap();
            }
            sw.finish().unwrap();
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "decode_png::tests::peak_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ENV_FILE, &path)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}");
        let (_, hwm) = text.split_once("HWM=").unwrap();
        let kb: u64 = hwm.split_whitespace().next().unwrap().parse().unwrap();
        println!("png 8000x6000 peak {kb} kB");
        // Full RGB frame would be 144 MB; accumulator is ~25 MB.
        assert!(kb < 70_000, "peak {kb} kB");
    }
}
