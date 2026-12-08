//! Peak-memory regression (D2): a rotated 4000x3000 source must not peak higher
//! than the same photo unrotated. Each run is a child process (VmHWM is per
//! process), re-invoking this test binary on `rss_child`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use photopress_core::pipeline::{round1, MetaHint, Round1Input, Round1Ports};
use photopress_core::ports::Encoder;
use photopress_domain::{CompressSettings, ImageFormat, PixelBuf, PortError};

use crate::testutil::{gradient_jpeg, with_app1};
use crate::{encode_jpeg_preview, FirResizer, JpegDecoder, RotateOrienter};

const ENV_FILE: &str = "IE_RSS_FILE";

/// Small fixed-size output; the encoder is irrelevant to the rotation peak.
struct TinyEncoder;

impl Encoder for TinyEncoder {
    fn encode(&self, src: &PixelBuf, _: &CompressSettings) -> Result<Vec<u8>, PortError> {
        Ok(src.data.iter().step_by(4096).copied().collect())
    }

    fn encode_jpeg(&self, src: &PixelBuf, quality: u8) -> Result<Vec<u8>, PortError> {
        encode_jpeg_preview(src, quality)
    }
}

fn orientation_6_exif() -> Vec<u8> {
    let mut payload = b"Exif\0\0II\x2a\0\x08\0\0\0".to_vec();
    payload.extend_from_slice(&[1, 0]);
    payload.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
    payload.extend_from_slice(&[0, 0, 0, 0]);
    payload
}

fn hwm_kb() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// Child entry: runs round 1 on the file named by `IE_RSS_FILE`, prints `HWM=<kB>`.
#[test]
fn rss_child() {
    let Ok(path) = std::env::var(ENV_FILE) else {
        return;
    };
    // Streamed from the file, as the CLI does: the source is never held whole.
    let mut file = fs::File::open(path).unwrap();
    let hint = MetaHint {
        user: "u".into(),
        device: "d".into(),
        outlet: "o".into(),
        gps_lat: None,
        gps_lon: None,
        gps_accuracy_m: None,
        phone_time_unix_ms: 0,
        gps_time_unix_ms: None,
        imported: false,
    };
    let out = round1(
        Round1Input::Stream {
            source: &mut file,
            format: ImageFormat::Jpeg,
        },
        &hint,
        &CompressSettings::default(),
        &Round1Ports {
            decoder: &JpegDecoder,
            orienter: &RotateOrienter,
            resizer: &FirResizer,
            encoder: &TinyEncoder,
            layered: None,
        },
    );
    // A fake or truncated file must end in `CorruptImage`, not in a crash.
    let ok = match out {
        Ok(o) => o.width > 0,
        Err(e) => e.code() == photopress_domain::ErrorCode::CorruptImage,
    };
    assert!(ok);
    println!("\nHWM={}", hwm_kb());
}

fn peak_kb(file: &PathBuf) -> u64 {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "rss_test::rss_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ENV_FILE, file)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    let (_, hwm) = text.split_once("HWM=").unwrap();
    hwm.split_whitespace().next().unwrap().parse().unwrap()
}

#[test]
fn rotated_source_peaks_no_higher_than_unrotated() {
    let plain = gradient_jpeg(4000, 3000);
    let rotated = with_app1(&plain, &orientation_6_exif());
    let dir = std::env::temp_dir().join(format!("ie_rss_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (fp, fr) = (dir.join("plain.jpg"), dir.join("rot.jpg"));
    fs::write(&fp, &plain).unwrap();
    fs::write(&fr, &rotated).unwrap();
    let (a, b) = (peak_kb(&fp), peak_kb(&fr));
    let _ = fs::remove_dir_all(&dir);
    println!("unrotated {a} kB, rotated {b} kB");
    assert!(a < 100_000 && b < 100_000, "unrotated {a} rotated {b}");
    assert!(b <= a + 2_048, "unrotated {a} kB, rotated {b} kB");
}

/// Procedural YCbCr image fed to the encoder one row at a time, so even a 200 MP
/// source is generated without ever existing in memory.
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

/// Directory for generated big sources (never committed); `IE_BIG_DIR` overrides.
fn big_dir() -> PathBuf {
    let dir = std::env::var_os("IE_BIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("ie_big"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Generates (once) a noisy JPEG of `w x h` pixels; returns its path.
fn ensure_big(name: &str, w: u16, h: u16, progressive: bool) -> PathBuf {
    let path = big_dir().join(name);
    if !path.exists() {
        let tmp = path.with_extension("part");
        let mut out = Vec::new();
        let mut enc = jpeg_encoder::Encoder::new(&mut out, 85);
        enc.set_progressive(progressive);
        enc.encode_image(Procedural { w, h }).unwrap();
        fs::write(&tmp, &out).unwrap();
        fs::rename(&tmp, &path).unwrap();
    }
    path
}

#[test]
fn fake_huge_header_peaks_low_and_ends_in_corrupt() {
    let mut jpg = gradient_jpeg(16, 16);
    let sof = jpg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    jpg[sof + 5..sof + 7].copy_from_slice(&60_000u16.to_be_bytes());
    jpg[sof + 7..sof + 9].copy_from_slice(&60_000u16.to_be_bytes());
    let dir = std::env::temp_dir().join(format!("ie_fake_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let f = dir.join("fake.jpg");
    fs::write(&f, &jpg).unwrap();
    let kb = peak_kb(&f);
    let _ = fs::remove_dir_all(&dir);
    assert!(kb < 100_000, "fake header peaked at {kb} kB");
}

#[test]
#[ignore = "heavy: generates a ~50 MB file; run with --release, one at a time"]
fn baseline_200mp_under_100mb() {
    let f = ensure_big("b200.jpg", 16_384, 12_288, false);
    let kb = peak_kb(&f);
    println!("200 MP baseline peak {kb} kB");
    assert!(kb < 100_000, "peak {kb} kB");
}

#[test]
#[ignore = "heavy: needs ~1 GB to generate; run with --release, one at a time"]
fn progressive_100mp_under_100mb() {
    let f = ensure_big("p100.jpg", 10_000, 10_000, true);
    let kb = peak_kb(&f);
    println!("100 MP progressive peak {kb} kB");
    assert!(kb < 100_000, "peak {kb} kB");
}
