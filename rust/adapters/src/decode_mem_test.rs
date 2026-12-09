//! Peak-RAM tests per input format (add-native-image-input 6.2). Each decode runs in a child
//! process (VmHWM is per process) that re-invokes this test binary on `decode_mem_child`; the
//! parent generates the source (50 MP, streamed to disk where the encoder allows) and checks
//! the child's high-water mark against the 100 MB engine bound. Big files go under
//! `$IE_BIG_DIR` or `$HOME/.cache/pp-tmp`, never `/tmp`, and are removed after each test.
//! Heavy tests are `#[ignore]` and named `decode_*`: run them one at a time with
//! `cargo test --release -p photopress-adapters --all-features -- --ignored decode_`.

#![cfg(target_os = "linux")] // /proc/self/status (VmHWM) and re-exec of the test binary
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};

use photopress_core::ports::Decoder;
use photopress_domain::{ImageFormat, OutputFrame};
use tiff::encoder::colortype::RGB8;
use tiff::encoder::{Compression, TiffEncoder};

use crate::decode_corpus_test::{bomb, bomb_names};
use crate::FormatDecoder;

const ENV_FILE: &str = "IE_DECODE_FILE";
const ENV_FMT: &str = "IE_DECODE_FMT";
const ENV_BASELINE: &str = "IE_DECODE_BASELINE";
/// The engine bound (spec "Bounded-memory input for any source").
pub(crate) const BOUND_KB: u64 = 100 * 1024;
/// 50 MP benchmark size.
const W50: u32 = 8660;
const H50: u32 = 5774;

/// One heavy test at a time (generation buffers are large and RAM is shared).
pub(crate) static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn hwm_kb() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn format_of(name: &str) -> ImageFormat {
    match name {
        "jpeg" => ImageFormat::Jpeg,
        "png" => ImageFormat::Png,
        "gif" => ImageFormat::Gif,
        "bmp" => ImageFormat::Bmp,
        "tiff" => ImageFormat::Tiff,
        "webp" => ImageFormat::Webp,
        other => panic!("format {other}"),
    }
}

/// Child entry: decodes the file named by `IE_DECODE_FILE` as `IE_DECODE_FMT` into the default
/// frame, prints `RES=<outcome>` and `HWM=<kB>`. No-op in a normal test run.
#[test]
fn decode_mem_child() {
    let (Ok(path), Ok(fmt)) = (std::env::var(ENV_FILE), std::env::var(ENV_FMT)) else {
        if std::env::var_os(ENV_BASELINE).is_some() {
            println!("\nRES=baseline\nHWM={}", hwm_kb());
        }
        return;
    };
    let mut file = File::open(path).unwrap();
    let r =
        FormatDecoder::new().decode_for_frame(&mut file, format_of(&fmt), &OutputFrame::default());
    let res = match r {
        Ok(d) => format!("ok {}x{}", d.pixels.width, d.pixels.height),
        Err(e) => format!("err {:?}", e.code()),
    };
    println!("\nRES={res}\nHWM={}", hwm_kb());
}

/// Peak RSS (kB) of a child that decodes nothing: the test binary's own floor, logged next
/// to each peak so the margin above baseline is visible. Measured once.
pub(crate) fn baseline_kb() -> u64 {
    static BASE: OnceLock<u64> = OnceLock::new();
    *BASE.get_or_init(|| {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "decode_mem_test::decode_mem_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ENV_BASELINE, "1")
            .env_remove(ENV_FILE)
            .env_remove(ENV_FMT)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let (_, rest) = text.split_once("HWM=").unwrap();
        rest.lines().next().unwrap().trim().parse().unwrap()
    })
}

/// Peak RSS (kB) and outcome of decoding `path` as `fmt` in a fresh child process.
pub(crate) fn child_peak(path: &Path, fmt: &str) -> (u64, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "decode_mem_test::decode_mem_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ENV_FILE, path)
        .env(ENV_FMT, fmt)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{fmt} child failed: {text}");
    let field = |key: &str| -> String {
        let (_, rest) = text.split_once(key).unwrap();
        rest.lines().next().unwrap().to_string()
    };
    (field("HWM=").trim().parse().unwrap(), field("RES="))
}

fn big_dir() -> PathBuf {
    let dir = std::env::var_os("IE_BIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| std::env::temp_dir().into()))
                .join(".cache/pp-tmp")
        });
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `make` (writes the source), measures the decode, removes the file.
fn measure(name: &str, fmt: &str, expect_ok: bool, make: impl FnOnce(&Path)) -> u64 {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let path = big_dir().join(format!("pp_decode_{name}_{}.bin", std::process::id()));
    make(&path);
    let size = fs::metadata(&path).map_or(0, |m| m.len());
    let (kb, res) = child_peak(&path, fmt);
    let _ = fs::remove_file(&path);
    let base = baseline_kb();
    println!(
        "PEAK {name}: {kb} kB ({} MB), baseline {base} kB, over baseline {} kB, source {size} B, {res}",
        kb / 1024,
        kb.saturating_sub(base)
    );
    if expect_ok {
        assert!(res.starts_with("ok "), "{name}: {res}");
    } else {
        assert!(res.contains("CorruptImage"), "{name}: {res}");
    }
    assert!(kb < BOUND_KB, "{name}: peak {kb} kB over the 100 MB bound");
    kb
}

/// Row `y` of a mildly noisy RGB gradient, `w` pixels.
fn fill_row(y: u32, w: u32, row: &mut Vec<u8>) {
    row.clear();
    let mut seed = y.wrapping_mul(2_654_435_761) | 1;
    for x in 0..w {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let n = (seed >> 24) % 24;
        for v in [x / 37 + n, y / 29 + n, (x + y) / 53 + n] {
            row.push(u8::try_from(v % 256).unwrap_or(0));
        }
    }
}

pub(crate) fn write_png(path: &Path, w: u32, h: u32, sixteen: bool) {
    let file = BufWriter::new(File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(if sixteen {
        png::BitDepth::Sixteen
    } else {
        png::BitDepth::Eight
    });
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().unwrap();
    let mut sw = wr.stream_writer().unwrap();
    let mut row = Vec::new();
    for y in 0..h {
        fill_row(y, w, &mut row);
        if sixteen {
            let wide: Vec<u8> = row.iter().flat_map(|&b| [b, b ^ 0x5A]).collect();
            sw.write_all(&wide).unwrap();
        } else {
            sw.write_all(&row).unwrap();
        }
    }
    sw.finish().unwrap();
}

fn write_bmp(path: &Path, w: u32, h: u32) {
    let mut out = BufWriter::new(File::create(path).unwrap());
    let stride = usize::try_from(w * 3).unwrap().div_ceil(4) * 4;
    let image = u32::try_from(stride).unwrap().saturating_mul(h);
    let mut head = b"BM".to_vec();
    head.extend_from_slice(&(54 + image).to_le_bytes());
    head.extend_from_slice(&[0; 4]);
    head.extend_from_slice(&54u32.to_le_bytes());
    head.extend_from_slice(&40u32.to_le_bytes());
    head.extend_from_slice(&i32::try_from(w).unwrap().to_le_bytes());
    head.extend_from_slice(&(-i32::try_from(h).unwrap()).to_le_bytes()); // top-down
    head.extend_from_slice(&1u16.to_le_bytes());
    head.extend_from_slice(&24u16.to_le_bytes());
    head.extend_from_slice(&[0; 24]);
    out.write_all(&head).unwrap();
    let mut row = Vec::new();
    for y in 0..h {
        fill_row(y, w, &mut row);
        row.resize(stride, 0);
        out.write_all(&row).unwrap();
    }
    out.flush().unwrap();
}

/// TIFF: uncompressed is strip-streamed (16 rows per strip); LZW is written whole.
pub(crate) fn write_tiff(path: &Path, w: u32, h: u32, lzw: bool) {
    let out = BufWriter::new(File::create(path).unwrap());
    let comp = if lzw {
        Compression::Lzw
    } else {
        Compression::Uncompressed
    };
    let mut enc = TiffEncoder::new(out).unwrap().with_compression(comp);
    let mut image = enc.new_image::<RGB8>(w, h).unwrap();
    if lzw {
        // `write_strip` of the tiff encoder does not compress (a strip of raw bytes would be
        // tagged LZW), so the compressed variant is written whole; the parent holds it, not the child.
        let mut data = Vec::new();
        let mut row = Vec::new();
        for y in 0..h {
            fill_row(y, w, &mut row);
            data.extend_from_slice(&row);
        }
        image.write_data(&data).unwrap();
        return;
    }
    image.rows_per_strip(16).unwrap();
    let mut y = 0u32;
    let mut row = Vec::new();
    while y < h {
        let take = (h - y).min(16);
        let mut strip = Vec::new();
        for r in 0..take {
            fill_row(y + r, w, &mut row);
            strip.extend_from_slice(&row);
        }
        image.write_strip(&strip).unwrap();
        y += take;
    }
    image.finish().unwrap();
}

fn write_gif(path: &Path, w: u32, h: u32) {
    let palette: Vec<u8> = (0..=255u8).flat_map(|i| [i, 255 - i, i / 2]).collect();
    let (w16, h16) = (u16::try_from(w).unwrap(), u16::try_from(h).unwrap());
    let mut idx = Vec::with_capacity(usize::try_from(w).unwrap() * usize::try_from(h).unwrap());
    let mut seed = 7u32;
    for y in 0..h {
        for x in 0..w {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            idx.push(u8::try_from((x / 31 + y / 17 + (seed >> 29)) % 256).unwrap_or(0));
        }
    }
    let mut enc = gif::Encoder::new(
        BufWriter::new(File::create(path).unwrap()),
        w16,
        h16,
        &palette,
    )
    .unwrap();
    enc.write_frame(&gif::Frame::from_indexed_pixels(w16, h16, idx, None))
        .unwrap();
}

/// Row-at-a-time JPEG source, so the 50 MP image never exists in memory.
struct Procedural {
    w: u16,
    h: u16,
}

impl jpeg_encoder::ImageBuffer for Procedural {
    fn get_jpeg_color_type(&self) -> jpeg_encoder::JpegColorType {
        jpeg_encoder::JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        self.w
    }

    fn height(&self) -> u16 {
        self.h
    }

    fn fill_buffers(&self, y: u16, buffers: &mut [Vec<u8>; 4]) {
        let mut seed = u32::from(y).wrapping_mul(2_654_435_761) | 1;
        for x in 0..self.w {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = u8::try_from((seed >> 24) % 40).unwrap_or(0);
            let ramp = u8::try_from((u32::from(x) / 64) % 200).unwrap_or(0);
            buffers[0].push(ramp.saturating_add(noise));
            buffers[1].push(u8::try_from(100 + (u32::from(y) / 128) % 50).unwrap_or(128));
            buffers[2].push(u8::try_from(100 + (u32::from(x) / 128) % 50).unwrap_or(128));
        }
    }
}

fn write_jpeg(path: &Path, w: u16, h: u16) {
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85)
        .encode_image(Procedural { w, h })
        .unwrap();
    fs::write(path, out).unwrap();
}

#[cfg(feature = "webp")]
fn write_webp(path: &Path, w: u32, h: u32) {
    let mut data = Vec::with_capacity(usize::try_from(w * h).unwrap() * 3);
    let mut row = Vec::new();
    for y in 0..h {
        fill_row(y, w, &mut row);
        data.extend_from_slice(&row);
    }
    let enc = webp::Encoder::new(&data, webp::PixelLayout::Rgb, w, h).encode(60.0);
    fs::write(path, &*enc).unwrap();
}

// ---- 50 MP ---------------------------------------------------------------------------------

#[test]
#[ignore = "heavy: 50 MP source; run with --release, one at a time"]
fn decode_peak_jpeg_50mp() {
    measure("jpeg", "jpeg", true, |p| {
        write_jpeg(p, u16::try_from(W50).unwrap(), u16::try_from(H50).unwrap());
    });
}

#[test]
#[ignore = "heavy: 50 MP source; run with --release, one at a time"]
fn decode_peak_png_50mp() {
    measure("png8", "png", true, |p| write_png(p, W50, H50, false));
}

#[test]
#[ignore = "heavy: 50 MP 16-bit source; run with --release, one at a time"]
fn decode_peak_png16_50mp() {
    measure("png16", "png", true, |p| write_png(p, W50, H50, true));
}

#[test]
#[ignore = "heavy: 50 MP source; run with --release, one at a time"]
fn decode_peak_gif_50mp() {
    measure("gif", "gif", true, |p| write_gif(p, W50, H50));
}

#[test]
#[ignore = "heavy: 50 MP source (150 MB file); run with --release, one at a time"]
fn decode_peak_bmp_50mp() {
    measure("bmp", "bmp", true, |p| write_bmp(p, W50, H50));
}

#[test]
#[ignore = "heavy: 50 MP source (150 MB file); run with --release, one at a time"]
fn decode_peak_tiff_50mp() {
    measure("tiff", "tiff", true, |p| write_tiff(p, W50, H50, false));
}

#[test]
#[ignore = "heavy: 50 MP LZW source; run with --release, one at a time"]
fn decode_peak_tiff_lzw_50mp() {
    measure("tiff_lzw", "tiff", true, |p| write_tiff(p, W50, H50, true));
}

#[cfg(feature = "webp")]
#[test]
#[ignore = "heavy: 50 MP source, ~150 MB to encode; run with --release, one at a time"]
fn decode_peak_webp_50mp() {
    measure("webp", "webp", true, |p| write_webp(p, W50, H50));
}

// ---- bomb-style fake huge headers ----------------------------------------------------------

fn bomb_peaks() -> Vec<(&'static str, u64)> {
    bomb_names()
        .into_iter()
        .map(|name| {
            let (_, bytes) = bomb(name, 60_000);
            let kb = measure(&format!("bomb_{name}"), name, false, |p| {
                fs::write(p, &bytes).unwrap();
            });
            (name, kb)
        })
        .collect()
}

/// Cheap enough for CI: a 60000 x 60000 header over a few hundred bytes of data per format.
#[test]
fn bomb_headers_stay_under_the_bound() {
    bomb_peaks();
}

#[test]
#[ignore = "bomb-style headers, all formats; run with --release for the numbers"]
fn decode_peak_bombs() {
    bomb_peaks();
}
