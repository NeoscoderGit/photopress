//! Engine tests: no network, no sleeps, fixtures generated here, temp dirs removed on drop.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use crate::api::{
    supported_formats, DeviceTierDto, ErrorCodeDto, InputFormatDto, PhotoFormatDto,
    PhotoPressEngine,
};
use crate::engine::{
    code_dto, code_name, failure_from_core, Engine, ALL_CODES, GLOBAL_FLIGHT, PROCESS_LOCK,
};
use photopress_adapters::{
    encode_jpeg_preview, AvifEncoder, FirResizer, JpegDecoder, RotateOrienter, WebpEncoder,
};
use photopress_core::pipeline::{round1, MetaHint, Round1Input, Round1Ports};
use photopress_core::ports::DeviceInfo;
use photopress_core::ports::{Encoder, LayeredEncoder};
use photopress_core::CoreError;
use photopress_domain::{
    CompressSettings, DeviceTier, DomainError, ErrorCode, GovernorConfig, ImageFormat, OutputCodec,
    PixelBuf, PortError,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const GIB: u64 = 1024 * 1024 * 1024;
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Ram(Option<u64>);
impl DeviceInfo for Ram {
    fn total_ram_bytes(&self) -> Option<u64> {
        self.0
    }
}

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("pp-flutter-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app1(payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len() + 2).unwrap();
    let mut s = vec![0xFF, 0xE1];
    s.extend_from_slice(&len.to_be_bytes());
    s.extend_from_slice(payload);
    s
}

/// Synthetic 1600x1200 gradient JPEG with an EXIF (make + GPS tag text) and an XMP segment.
fn source_jpeg() -> Vec<u8> {
    source_jpeg_sized(1600, 1200)
}

fn source_jpeg_sized(w: u32, h: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for y in 0..h {
        for x in 0..w {
            data.push(u8::try_from(x % 256).unwrap());
            data.push(u8::try_from(y % 256).unwrap());
            data.push(128);
        }
    }
    let plain = encode_jpeg_preview(&PixelBuf::rgb8(w, h, data), 85).unwrap();
    let mut exif = b"Exif\0\0II*\0PrivacyMake GPSLatitude".to_vec();
    exif.extend_from_slice(&51.5123f64.to_le_bytes());
    let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    xmp.extend_from_slice(b"<x:xmpmeta exif:GPSLatitude=\"51,30.0N\"/>");
    let mut out = vec![0xFF, 0xD8];
    out.extend(app1(&exif));
    out.extend(app1(&xmp));
    out.extend_from_slice(&plain[2..]);
    out
}

fn write_photo(dir: &TempDir) -> String {
    write_jpeg(dir, "photo.jpg", &source_jpeg())
}

fn write_jpeg(dir: &TempDir, name: &str, bytes: &[u8]) -> String {
    let p = dir.path().join(name);
    std::fs::write(&p, bytes).unwrap();
    p.to_string_lossy().into_owned()
}

/// AVIF files start with an ISO-BMFF `ftyp` box whose brand is `avif` or `avis`.
fn assert_avif_ftyp(bytes: &[u8]) {
    let head = &bytes[4..12];
    assert!(
        head == b"ftypavif" || head == b"ftypavis",
        "not an AVIF ftyp: {head:?}"
    );
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn engine() -> PhotoPressEngine {
    PhotoPressEngine {
        inner: Engine::with_device_info(&Ram(Some(4 * GIB))).unwrap(),
    }
}

#[test]
fn tier_from_ram() {
    for (ram, want) in [
        (Some(GIB), DeviceTierDto::Low),
        (Some(2 * GIB), DeviceTierDto::Low),
        (Some(4 * GIB), DeviceTierDto::Mid),
        (Some(8 * GIB), DeviceTierDto::High),
        (None, DeviceTierDto::Low),
    ] {
        let e = Engine::with_device_info(&Ram(ram)).unwrap();
        assert_eq!(e.tier(), want, "ram {ram:?}");
    }
}

#[test]
fn create_for_tier_forces_tier_and_start_speed() {
    for (dto, speed) in [
        (DeviceTierDto::Low, 9u8),
        (DeviceTierDto::Mid, 8),
        (DeviceTierDto::High, 7),
    ] {
        let e = PhotoPressEngine::create_for_tier(dto).unwrap();
        assert_eq!(e.tier(), dto);
        assert_eq!(e.inner.lock().governor.speed(), speed);
    }
}

#[test]
fn create_succeeds() {
    PhotoPressEngine::create().unwrap();
}

#[test]
fn normal_photo_fits_budget_and_is_clean() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    let r = engine().compress_photo(path, PhotoFormatDto::Avif).unwrap();
    let thumb = r.thumbnail.clone().unwrap();
    assert!(
        r.image.len() + thumb.len() <= 80_000,
        "{}",
        r.image.len() + thumb.len()
    );
    assert!(r.width <= 1920 && r.height <= 1080 && r.width > 0 && r.height > 0);
    assert_eq!(&r.preview[..2], &[0xFF, 0xD8]);
    assert!(!r.over_size_cap);
    assert_avif_ftyp(&r.image);
    for (label, bytes) in [
        ("avif", &r.image),
        ("thumb", &thumb),
        ("preview", &r.preview),
    ] {
        for n in [
            &b"Exif"[..],
            b"http://ns.adobe.com",
            b"xmpmeta",
            b"GPSLatitude",
            b"PrivacyMake",
            b"II*\0",
            b"MM\0*",
        ] {
            assert!(!contains(bytes, n), "{label} contains {n:?}");
        }
        assert!(!contains(bytes, &51.5123f64.to_le_bytes()), "{label} gps");
    }
}

#[test]
fn slow_photo_lowers_next_speed() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    let e = PhotoPressEngine::create_for_tier(DeviceTierDto::High).unwrap();
    assert_eq!(e.inner.lock().governor.speed(), 7);
    e.inner.record_ms(u64::MAX);
    let r = e.compress_photo(path, PhotoFormatDto::Avif).unwrap();
    assert_eq!(r.speed_used, 8);
}

#[test]
fn second_call_waits() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    let e = Arc::new(engine());
    let guard = e.inner.lock();
    let (tx, rx) = mpsc::channel();
    let e2 = Arc::clone(&e);
    let h = std::thread::spawn(move || {
        let _ = tx.send(e2.compress_photo(path, PhotoFormatDto::Avif).is_ok());
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "did not wait"
    );
    drop(guard);
    assert_eq!(rx.recv_timeout(Duration::from_secs(120)), Ok(true));
    h.join().unwrap();
}

#[test]
fn two_calls_never_run_at_once() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    let e = Arc::new(engine());
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (e, p) = (Arc::clone(&e), path.clone());
            std::thread::spawn(move || e.compress_photo(p, PhotoFormatDto::Avif).is_ok())
        })
        .collect();
    for h in handles {
        assert!(h.join().unwrap());
    }
    let state = e.inner.lock();
    assert_eq!(state.flight.max.load(Ordering::SeqCst), 1);
    assert_eq!(state.flight.now.load(Ordering::SeqCst), 0);
}

#[test]
fn compress_feeds_the_governor() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    // Any real photo is slower than 2 ms, so each one asks for a faster next speed.
    let cfg = GovernorConfig {
        slow_ms: 2,
        fast_ms: 1,
        recover_after: 3,
    };
    let e = PhotoPressEngine {
        inner: Engine::with_tier_config(DeviceTier::Mid, cfg).unwrap(),
    };
    let first = e
        .compress_photo(path.clone(), PhotoFormatDto::Avif)
        .unwrap();
    let second = e.compress_photo(path, PhotoFormatDto::Avif).unwrap();
    assert_eq!(first.speed_used, 8);
    assert!(
        second.speed_used > first.speed_used,
        "{}",
        second.speed_used
    );
}

#[test]
fn same_output_frame_and_format_on_every_tier() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    for dto in [DeviceTierDto::Low, DeviceTierDto::Mid, DeviceTierDto::High] {
        let r = PhotoPressEngine::create_for_tier(dto)
            .unwrap()
            .compress_photo(path.clone(), PhotoFormatDto::Avif)
            .unwrap();
        assert_eq!((r.width, r.height), (1440, 1080), "{dto:?}");
        assert_avif_ftyp(&r.image);
    }
}

#[test]
fn frame_fits_without_upscaling() {
    let dir = TempDir::new();
    for (w, h, want) in [(1600, 1200, (1440, 1080)), (800, 600, (800, 600))] {
        let path = write_jpeg(&dir, "f.jpg", &source_jpeg_sized(w, h));
        let r = engine().compress_photo(path, PhotoFormatDto::Avif).unwrap();
        assert_eq!((r.width, r.height), want, "source {w}x{h}");
        assert_avif_ftyp(&r.image);
    }
}

#[test]
fn poisoned_lock_is_recovered() {
    let e = Arc::new(engine());
    let e2 = Arc::clone(&e);
    let _ = std::thread::spawn(move || {
        let _g = e2.inner.lock();
        std::panic::resume_unwind(Box::new("poison"));
    })
    .join();
    assert_eq!(e.tier(), DeviceTierDto::Mid);
}

#[test]
fn poisoned_process_lock_is_recovered() {
    // A thread dies holding the process-wide lock; later photos must still run.
    let _ = std::thread::spawn(|| {
        let _g = PROCESS_LOCK.lock();
        std::panic::resume_unwind(Box::new("poison"));
    })
    .join();
    assert!(PROCESS_LOCK.is_poisoned());
    let dir = TempDir::new();
    let r = engine().compress_photo(write_photo(&dir), PhotoFormatDto::Avif);
    assert!(r.is_ok(), "{:?}", r.err());
}

#[test]
fn corrupt_image() {
    let dir = TempDir::new();
    let p = dir.path().join("bad.jpg");
    // A JPEG signature followed by junk: recognised as JPEG, so the decoder reports corruption.
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.extend_from_slice(b"definitely not a jpeg, just garbage bytes");
    std::fs::write(&p, bytes).unwrap();
    let f = engine()
        .compress_photo(p.to_string_lossy().into_owned(), PhotoFormatDto::Avif)
        .unwrap_err();
    assert_eq!(f.code, ErrorCodeDto::CorruptImage);
    assert_eq!(f.number, 1);
}

#[test]
fn unrecognised_and_platform_input_is_unsupported_format_13() {
    let dir = TempDir::new();
    let mut heic = vec![0, 0, 0, 0x18];
    heic.extend_from_slice(b"ftypheic");
    heic.resize(40, 0);
    for (name, bytes) in [("a.heic", heic), ("b.bin", vec![0xAB; 64])] {
        let p = write_jpeg(&dir, name, &bytes);
        let f = engine()
            .compress_photo(p, PhotoFormatDto::Avif)
            .unwrap_err();
        assert_eq!(f.number, 13, "{name}");
        assert_eq!(f.code, ErrorCodeDto::UnsupportedFormat, "{name}");
    }
}

#[test]
fn corrupt_png_is_corrupt_image_not_unsupported() {
    let dir = TempDir::new();
    let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    png.resize(40, 0);
    let p = write_jpeg(&dir, "a.png", &png);
    let f = engine()
        .compress_photo(p, PhotoFormatDto::Avif)
        .unwrap_err();
    assert_eq!(f.code, ErrorCodeDto::CorruptImage);
    assert_eq!(f.number, 1);
}

#[test]
fn missing_file_is_io_error_without_path() {
    let dir = TempDir::new();
    let p = dir.path().join("secret-name.jpg");
    let f = engine()
        .compress_photo(p.to_string_lossy().into_owned(), PhotoFormatDto::Avif)
        .unwrap_err();
    assert_eq!(f.code, ErrorCodeDto::IoError);
    assert_eq!(f.number, 0);
    assert!(!f.message.contains("secret-name") && !f.step.contains("secret-name"));
}

#[test]
fn empty_path_and_directory_are_invalid_argument() {
    let dir = TempDir::new();
    let e = engine();
    for p in [String::new(), dir.path().to_string_lossy().into_owned()] {
        let f = e.compress_photo(p, PhotoFormatDto::Avif).unwrap_err();
        assert_eq!(f.code, ErrorCodeDto::InvalidArgument);
        assert_eq!(f.number, 0);
    }
}

#[test]
fn core_error_mapping_table() {
    let cases: Vec<(CoreError, ErrorCodeDto, u16, &str)> = vec![
        (
            CoreError::Domain {
                source: DomainError::InvalidSettings { field: "x" },
                step: "validate",
            },
            ErrorCodeDto::InvalidSettings,
            10,
            "validate",
        ),
        (
            CoreError::Domain {
                source: DomainError::TooLarge { field: "x" },
                step: "size",
            },
            ErrorCodeDto::TooLarge,
            2,
            "size",
        ),
        (
            CoreError::Domain {
                source: DomainError::OverSizeCap { field: "x" },
                step: "cap",
            },
            ErrorCodeDto::OverSizeCap,
            4,
            "cap",
        ),
        (
            CoreError::Port {
                source: PortError::EncodeFailed { step: "enc" },
                step: "encode",
            },
            ErrorCodeDto::EncodeFailed,
            3,
            "encode",
        ),
    ];
    for (err, code, number, step) in cases {
        let f = failure_from_core(&err);
        assert_eq!((f.code, f.number, f.step.as_str()), (code, number, step));
    }
}

#[test]
fn every_engine_code_maps_with_its_number() {
    let all = [
        ErrorCode::CorruptImage,
        ErrorCode::TooLarge,
        ErrorCode::EncodeFailed,
        ErrorCode::OverSizeCap,
        ErrorCode::BadSignature,
        ErrorCode::ChainBroken,
        ErrorCode::ChunkChecksum,
        ErrorCode::TornRecord,
        ErrorCode::StorageFull,
        ErrorCode::InvalidSettings,
        ErrorCode::UnsupportedVersion,
        ErrorCode::Malformed,
        ErrorCode::UnsupportedFormat,
    ];
    for (i, c) in all.into_iter().enumerate() {
        assert_eq!(usize::from(c.as_u16()), i + 1);
        assert_eq!(code_name(code_dto(c)), c.as_str());
    }
}

/// Names between `export type <name> =` and the next `;`.
fn union_names(dts: &str, name: &str) -> Vec<String> {
    let start = dts.find(&format!("export type {name} =")).unwrap();
    let body = &dts[start..];
    let body = &body[..body.find(';').unwrap()];
    body.split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

#[test]
fn error_codes_match_napi_index_dts() {
    let dts = include_str!("../../napi/index.d.ts");
    let mut theirs = union_names(dts, "EngineErrorCode");
    theirs.extend(union_names(dts, "AddonErrorCode"));
    let mut ours: Vec<String> = ALL_CODES.iter().map(|c| code_name(*c).to_owned()).collect();
    theirs.sort();
    ours.sort();
    assert_eq!(ours, theirs);
}

/// `RIFF....WEBP`.
fn assert_webp_riff(bytes: &[u8]) {
    assert!(bytes.len() > 12, "too short");
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WEBP");
}

const METADATA_NEEDLES: [&[u8]; 9] = [
    b"Exif",
    b"EXIF",
    b"XMP ",
    b"http://ns.adobe.com",
    b"xmpmeta",
    b"GPSLatitude",
    b"PrivacyMake",
    b"II*\0",
    b"MM\0*",
];

fn assert_no_metadata(label: &str, bytes: &[u8]) {
    for n in METADATA_NEEDLES {
        assert!(!contains(bytes, n), "{label} contains {n:?}");
    }
    assert!(!contains(bytes, &51.5123f64.to_le_bytes()), "{label} gps");
}

#[test]
fn webp_4000x3000_fits_frame_budget_and_is_clean() {
    let dir = TempDir::new();
    let path = write_jpeg(&dir, "big.jpg", &source_jpeg_sized(4000, 3000));
    let r = engine().compress_photo(path, PhotoFormatDto::Webp).unwrap();
    assert_eq!(r.format, PhotoFormatDto::Webp);
    assert_webp_riff(&r.image);
    assert_eq!((r.width, r.height), (1440, 1080));
    // WebP takes the round-1 thumbnail fallback (resizer + WebP encoder): a WebP thumbnail.
    let thumb = r.thumbnail.clone().unwrap();
    assert_webp_riff(&thumb);
    assert!(
        r.image.len() + thumb.len() <= 80_000,
        "{}",
        r.image.len() + thumb.len()
    );
    assert!(!r.over_size_cap);
    assert_eq!(&r.preview[..2], &[0xFF, 0xD8]);
    for (label, bytes) in [
        ("image", &r.image),
        ("thumb", &thumb),
        ("preview", &r.preview),
    ] {
        assert_no_metadata(label, bytes);
    }
}

#[test]
fn avif_result_reports_its_format() {
    let dir = TempDir::new();
    let r = engine()
        .compress_photo(write_photo(&dir), PhotoFormatDto::Avif)
        .unwrap();
    assert_eq!(r.format, PhotoFormatDto::Avif);
    assert_avif_ftyp(&r.image);
    assert_avif_ftyp(&r.thumbnail.unwrap());
}

#[test]
fn webp_does_not_feed_the_governor() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    // Any real photo is slower than 2 ms: an AVIF photo would lower the next speed.
    let cfg = GovernorConfig {
        slow_ms: 2,
        fast_ms: 1,
        recover_after: 3,
    };
    let e = PhotoPressEngine {
        inner: Engine::with_tier_config(DeviceTier::Mid, cfg).unwrap(),
    };
    let first = e
        .compress_photo(path.clone(), PhotoFormatDto::Webp)
        .unwrap();
    let second = e.compress_photo(path, PhotoFormatDto::Webp).unwrap();
    assert_eq!((first.speed_used, second.speed_used), (8, 8));
    assert_eq!(e.inner.lock().governor.speed(), 8);
}

/// The CLI recipe for `compress --codec webp --tier low --speed 9` (`encoder_for`/`layered_for`).
fn cli_recipe(path: &str, codec: OutputCodec) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut settings = CompressSettings::for_tier(DeviceTier::Low).with_speed(9);
    settings.codec = codec;
    let (avif, webp) = (AvifEncoder::new(), WebpEncoder::new());
    let (encoder, layered): (&dyn Encoder, Option<&dyn LayeredEncoder>) = match codec {
        OutputCodec::Avif => (&avif, Some(&avif)),
        OutputCodec::Webp => (&webp, None),
    };
    let (decoder, orienter, resizer) =
        (JpegDecoder::new(), RotateOrienter::new(), FirResizer::new());
    let ports = Round1Ports {
        decoder: &decoder,
        orienter: &orienter,
        resizer: &resizer,
        encoder,
        layered,
    };
    let hint = MetaHint {
        user: "app".to_owned(),
        device: "app".to_owned(),
        outlet: "app".to_owned(),
        gps_lat: None,
        gps_lon: None,
        gps_accuracy_m: None,
        phone_time_unix_ms: 0,
        gps_time_unix_ms: None,
        imported: true,
    };
    let mut file = std::fs::File::open(path).unwrap();
    let out = round1(
        Round1Input::Stream {
            source: &mut file,
            format: ImageFormat::Jpeg,
        },
        &hint,
        &settings,
        &ports,
    )
    .unwrap();
    (out.encoded, out.base)
}

#[test]
fn engine_bytes_equal_the_cli_recipe_for_both_codecs() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    for (fmt, codec) in [
        (PhotoFormatDto::Webp, OutputCodec::Webp),
        (PhotoFormatDto::Avif, OutputCodec::Avif),
    ] {
        let e = PhotoPressEngine::create_for_tier(DeviceTierDto::Low).unwrap();
        let r = e.compress_photo(path.clone(), fmt).unwrap();
        assert_eq!(r.speed_used, 9);
        let (image, thumb) = cli_recipe(&path, codec);
        assert_eq!(r.image, image, "{fmt:?} image");
        assert_eq!(r.thumbnail, thumb, "{fmt:?} thumbnail");
    }
}

/// Manual cross-binary check (needs the CLI binary's output): set `PP_CLI_SRC` to the source JPEG
/// and `PP_CLI_WEBP` to the file `photopress-cli compress --codec webp --tier low --speed 9` wrote.
#[test]
#[ignore = "needs PP_CLI_SRC and PP_CLI_WEBP from a real CLI run"]
fn engine_bytes_equal_real_cli_output() {
    let (Ok(src), Ok(cli)) = (std::env::var("PP_CLI_SRC"), std::env::var("PP_CLI_WEBP")) else {
        panic!("PP_CLI_SRC / PP_CLI_WEBP not set");
    };
    let e = PhotoPressEngine::create_for_tier(DeviceTierDto::Low).unwrap();
    let r = e.compress_photo(src, PhotoFormatDto::Webp).unwrap();
    assert_eq!(r.image, std::fs::read(cli).unwrap());
}

#[test]
fn two_engines_never_run_at_once_process_wide() {
    let dir = TempDir::new();
    let path = write_photo(&dir);
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let p = path.clone();
            std::thread::spawn(move || {
                // Its own engine: the per-engine lock alone would let both run.
                engine().compress_photo(p, PhotoFormatDto::Avif).is_ok()
            })
        })
        .collect();
    for h in handles {
        assert!(h.join().unwrap());
    }
    // The probe is process-wide, so tests running in parallel count too: all of them go through
    // `compress`, so the maximum over the whole run is 1 only if the process lock holds.
    assert_eq!(GLOBAL_FLIGHT.max.load(Ordering::SeqCst), 1);
}

#[test]
fn unsupported_format_maps_to_its_own_dto() {
    assert_eq!(
        code_dto(ErrorCode::UnsupportedFormat),
        ErrorCodeDto::UnsupportedFormat
    );
    let f = failure_from_core(&CoreError::Port {
        source: PortError::UnsupportedFormat { step: "sniff" },
        step: "decode",
    });
    assert_eq!((f.code, f.number), (ErrorCodeDto::UnsupportedFormat, 13));
}

#[test]
fn supported_formats_lists_rust_formats_only() {
    let f = supported_formats();
    for want in [
        InputFormatDto::Jpeg,
        InputFormatDto::Png,
        InputFormatDto::Gif,
        InputFormatDto::Bmp,
        InputFormatDto::Tiff,
    ] {
        assert!(f.contains(&want), "{want:?}");
    }
    assert_eq!(f.contains(&InputFormatDto::Webp), cfg!(feature = "webp"));
    for never in [
        InputFormatDto::Heic,
        InputFormatDto::Avif,
        InputFormatDto::Raw,
    ] {
        assert!(!f.contains(&never), "{never:?} is platform-only");
    }
}

/// Opaque RGBA gradient with `pad` extra bytes per row.
fn rgba(w: u32, h: u32, pad: u32) -> (Vec<u8>, u32) {
    let stride = w * 4 + pad;
    let mut v = Vec::new();
    for y in 0..h {
        for x in 0..stride {
            v.push(u8::try_from((x + y * 3) % 251).unwrap());
        }
    }
    (v, stride)
}

#[test]
fn compress_pixels_meets_the_output_contract() {
    for (fmt, pad) in [(PhotoFormatDto::Avif, 0), (PhotoFormatDto::Webp, 16)] {
        let (px, stride) = rgba(640, 360, pad);
        let r = engine().compress_pixels(px, 640, 360, stride, fmt).unwrap();
        assert_eq!(r.format, fmt);
        assert_eq!((r.width, r.height), (640, 360), "no upscale");
        let total = r.image.len() + r.thumbnail.as_ref().map_or(0, Vec::len);
        assert!(total <= 80_000, "{total}");
        assert_eq!(&r.preview[..2], &[0xFF, 0xD8]);
        match fmt {
            PhotoFormatDto::Avif => assert_avif_ftyp(&r.image),
            PhotoFormatDto::Webp => assert_webp_riff(&r.image),
        }
        assert_no_metadata("pixels", &r.image);
    }
}

#[test]
fn compress_pixels_bad_layout_is_invalid_argument() {
    let (px, stride) = rgba(64, 64, 0);
    let cases = [
        (px.clone(), 64, 64, stride - 1),
        (px[..px.len() - 1].to_vec(), 64, 64, stride),
        (px.clone(), 0, 64, stride),
        (px.clone(), 64, 0, stride),
        (Vec::new(), 64, 64, stride),
        (px, u32::MAX, u32::MAX, u32::MAX),
    ];
    for (i, (data, w, h, st)) in cases.into_iter().enumerate() {
        let f = engine()
            .compress_pixels(data, w, h, st, PhotoFormatDto::Avif)
            .unwrap_err();
        assert_eq!(f.code, ErrorCodeDto::InvalidArgument, "case {i}");
    }
}
