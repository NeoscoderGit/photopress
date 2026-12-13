//! Engine state and logic behind the frb surface; plain Rust so it tests without the bridge.

use crate::api::{
    CompressedPhotoDto, DeviceTierDto, EngineFailure, ErrorCodeDto, InputFormatDto, PhotoFormatDto,
};
#[cfg(not(target_vendor = "apple"))]
use photopress_adapters::ProcMeminfo;
#[cfg(target_vendor = "apple")]
use photopress_adapters::SysctlMemsize;
use photopress_adapters::{AvifEncoder, FirResizer, FormatDecoder, RotateOrienter, WebpEncoder};
use photopress_core::codec::SizeFlag;
use photopress_core::pipeline::{round1, MetaHint, Round1Input, Round1Ports};
use photopress_core::ports::{DeviceInfo, Encoder, LayeredEncoder};
use photopress_core::CoreError;
use photopress_domain::{
    CaptureExif, CompressSettings, DeviceTier, ErrorCode, GovernorConfig, ImageFormat, Orientation,
    OutputCodec, PixelBuf, PixelFormat, SpeedGovernor,
};
use std::fs::File;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Everything kept between photos (plain data, so a poisoned lock is safe to reuse).
pub(crate) struct EngineState {
    pub(crate) tier: DeviceTier,
    pub(crate) governor: SpeedGovernor,
    #[cfg(test)]
    pub(crate) flight: Flight,
}

/// One photo at a time in the whole process: engines in other isolates share this library, so they
/// share this lock. Lock order is always this one first, then the engine's state lock. It guards
/// no data, so a poisoned lock is recovered.
pub(crate) static PROCESS_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct Engine {
    state: Mutex<EngineState>,
}

#[cfg(test)]
pub(crate) const ALL_CODES: [ErrorCodeDto; 15] = [
    ErrorCodeDto::CorruptImage,
    ErrorCodeDto::TooLarge,
    ErrorCodeDto::EncodeFailed,
    ErrorCodeDto::OverSizeCap,
    ErrorCodeDto::BadSignature,
    ErrorCodeDto::ChainBroken,
    ErrorCodeDto::ChunkChecksum,
    ErrorCodeDto::TornRecord,
    ErrorCodeDto::StorageFull,
    ErrorCodeDto::InvalidSettings,
    ErrorCodeDto::UnsupportedVersion,
    ErrorCodeDto::Malformed,
    ErrorCodeDto::IoError,
    ErrorCodeDto::InvalidArgument,
    ErrorCodeDto::UnsupportedFormat,
];

#[cfg(test)]
pub(crate) fn code_name(code: ErrorCodeDto) -> &'static str {
    match code {
        ErrorCodeDto::CorruptImage => "CorruptImage",
        ErrorCodeDto::TooLarge => "TooLarge",
        ErrorCodeDto::EncodeFailed => "EncodeFailed",
        ErrorCodeDto::OverSizeCap => "OverSizeCap",
        ErrorCodeDto::BadSignature => "BadSignature",
        ErrorCodeDto::ChainBroken => "ChainBroken",
        ErrorCodeDto::ChunkChecksum => "ChunkChecksum",
        ErrorCodeDto::TornRecord => "TornRecord",
        ErrorCodeDto::StorageFull => "StorageFull",
        ErrorCodeDto::InvalidSettings => "InvalidSettings",
        ErrorCodeDto::UnsupportedVersion => "UnsupportedVersion",
        ErrorCodeDto::Malformed => "Malformed",
        ErrorCodeDto::IoError => "IoError",
        ErrorCodeDto::InvalidArgument => "InvalidArgument",
        ErrorCodeDto::UnsupportedFormat => "UnsupportedFormat",
    }
}

pub(crate) fn code_dto(code: ErrorCode) -> ErrorCodeDto {
    match code {
        ErrorCode::CorruptImage => ErrorCodeDto::CorruptImage,
        ErrorCode::TooLarge => ErrorCodeDto::TooLarge,
        ErrorCode::EncodeFailed => ErrorCodeDto::EncodeFailed,
        ErrorCode::OverSizeCap => ErrorCodeDto::OverSizeCap,
        ErrorCode::BadSignature => ErrorCodeDto::BadSignature,
        ErrorCode::ChainBroken => ErrorCodeDto::ChainBroken,
        ErrorCode::ChunkChecksum => ErrorCodeDto::ChunkChecksum,
        ErrorCode::TornRecord => ErrorCodeDto::TornRecord,
        ErrorCode::StorageFull => ErrorCodeDto::StorageFull,
        ErrorCode::InvalidSettings => ErrorCodeDto::InvalidSettings,
        ErrorCode::UnsupportedVersion => ErrorCodeDto::UnsupportedVersion,
        ErrorCode::Malformed => ErrorCodeDto::Malformed,
        ErrorCode::UnsupportedFormat => ErrorCodeDto::UnsupportedFormat,
    }
}

fn failure(code: ErrorCodeDto, number: u16, step: &str, message: String) -> EngineFailure {
    EngineFailure {
        code,
        number,
        step: step.to_owned(),
        message,
    }
}

/// Engine code, its stable number, the step and a message free of photo data.
pub(crate) fn failure_from_core(e: &CoreError) -> EngineFailure {
    let step = match e {
        CoreError::Domain { step, .. } | CoreError::Port { step, .. } => *step,
    };
    let code = e.code();
    failure(code_dto(code), code.as_u16(), step, e.to_string())
}

fn invalid_argument(message: &str) -> EngineFailure {
    failure(
        ErrorCodeDto::InvalidArgument,
        0,
        "input",
        message.to_owned(),
    )
}

/// Only the io error kind, never the path.
fn io_failure(step: &str, e: &std::io::Error) -> EngineFailure {
    failure(
        ErrorCodeDto::IoError,
        0,
        step,
        format!("io error: {:?}", e.kind()),
    )
}

fn tier_from_dto(tier: DeviceTierDto) -> DeviceTier {
    match tier {
        DeviceTierDto::Low => DeviceTier::Low,
        DeviceTierDto::Mid => DeviceTier::Mid,
        DeviceTierDto::High => DeviceTier::High,
    }
}

fn tier_dto(tier: DeviceTier) -> DeviceTierDto {
    match tier {
        DeviceTier::Low => DeviceTierDto::Low,
        DeviceTier::Mid => DeviceTierDto::Mid,
        DeviceTier::High => DeviceTierDto::High,
    }
}

/// Neutral hint: no GPS, no real ids.
fn hint() -> MetaHint {
    MetaHint {
        user: "app".to_owned(),
        device: "app".to_owned(),
        outlet: "app".to_owned(),
        gps_lat: None,
        gps_lon: None,
        gps_accuracy_m: None,
        phone_time_unix_ms: 0,
        gps_time_unix_ms: None,
        imported: true,
    }
}

impl Engine {
    pub(crate) fn new() -> Result<Self, EngineFailure> {
        #[cfg(target_vendor = "apple")]
        {
            Self::with_device_info(&SysctlMemsize::new())
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            Self::with_device_info(&ProcMeminfo::new())
        }
    }

    pub(crate) fn with_device_info(info: &dyn DeviceInfo) -> Result<Self, EngineFailure> {
        Self::with_tier(DeviceTier::detect(info.total_ram_bytes()))
    }

    pub(crate) fn with_tier(tier: DeviceTier) -> Result<Self, EngineFailure> {
        Self::with_tier_config(tier, GovernorConfig::default())
    }

    /// Tier plus governor thresholds (tests drive the governor with tiny thresholds).
    pub(crate) fn with_tier_config(
        tier: DeviceTier,
        config: GovernorConfig,
    ) -> Result<Self, EngineFailure> {
        let governor = SpeedGovernor::new(tier.start_speed(), config).map_err(|e| {
            failure(
                code_dto(e.code()),
                e.code().as_u16(),
                "governor",
                e.to_string(),
            )
        })?;
        Ok(Self {
            state: Mutex::new(EngineState {
                tier,
                governor,
                #[cfg(test)]
                flight: Flight::default(),
            }),
        })
    }

    pub(crate) fn with_tier_dto(tier: DeviceTierDto) -> Result<Self, EngineFailure> {
        Self::with_tier(tier_from_dto(tier))
    }

    /// The state lock; a poisoned lock is recovered (the state is plain data).
    pub(crate) fn lock(&self) -> MutexGuard<'_, EngineState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn tier(&self) -> DeviceTierDto {
        tier_dto(self.lock().tier)
    }

    /// Feeds the governor as if a photo took `ms` (same path a real photo takes).
    #[cfg(test)]
    pub(crate) fn record_ms(&self, ms: u64) {
        self.lock().governor.record(ms);
    }

    pub(crate) fn compress(
        &self,
        path: &str,
        format: PhotoFormatDto,
    ) -> Result<CompressedPhotoDto, EngineFailure> {
        self.locked(|state| run_one(state, path, format))
    }

    /// Platform-decoded RGBA pixels through the same pipeline and lock as `compress`.
    pub(crate) fn compress_pixels(
        &self,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        stride: u32,
        format: PhotoFormatDto,
    ) -> Result<CompressedPhotoDto, EngineFailure> {
        self.locked(|state| run_pixels(state, rgba, width, height, stride, format))
    }

    fn locked(
        &self,
        run: impl FnOnce(&EngineState) -> Result<CompressedPhotoDto, EngineFailure>,
    ) -> Result<CompressedPhotoDto, EngineFailure> {
        // Both locks are held for the whole photo: one at a time per process, then per engine.
        let _process = PROCESS_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = self.lock();
        let result = catch_unwind(AssertUnwindSafe(|| run(&state))).unwrap_or_else(|_| {
            Err(failure(
                ErrorCodeDto::EncodeFailed,
                ErrorCode::EncodeFailed.as_u16(),
                "panic",
                "internal error".to_owned(),
            ))
        });
        // The governor learns only from encoders that use the speed setting. libaom does; the WebP
        // encoder ignores it, so WebP times are not recorded (they would lower the AVIF speed for
        // nothing).
        if let Ok(photo) = &result {
            if photo.format == PhotoFormatDto::Avif {
                state.governor.record(photo.elapsed_ms);
            }
        }
        result
    }
}

/// Formats the Rust decoders read in this build (the platform route adds HEIC, AVIF, RAW).
pub(crate) fn rust_formats() -> Vec<InputFormatDto> {
    let mut v = vec![InputFormatDto::Jpeg, InputFormatDto::Png];
    if cfg!(feature = "webp") {
        v.push(InputFormatDto::Webp);
    }
    v.extend([
        InputFormatDto::Gif,
        InputFormatDto::Bmp,
        InputFormatDto::Tiff,
    ]);
    v
}

/// Test probe, process-wide: `run_one` bodies active now and the most seen at once, over all engines.
#[cfg(test)]
pub(crate) static GLOBAL_FLIGHT: Flight = Flight {
    now: std::sync::atomic::AtomicUsize::new(0),
    max: std::sync::atomic::AtomicUsize::new(0),
};

/// Test probe, per engine: `run_one` bodies active now and the most seen at once.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Flight {
    pub(crate) now: std::sync::atomic::AtomicUsize,
    pub(crate) max: std::sync::atomic::AtomicUsize,
}

/// Counts a `run_one` in flight for the tests; a no-op outside them.
struct FlightGuard<'a> {
    #[cfg(test)]
    flight: &'a Flight,
    #[cfg(not(test))]
    _p: std::marker::PhantomData<&'a ()>,
}
impl<'a> FlightGuard<'a> {
    fn enter(state: &'a EngineState) -> Self {
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            let now = state.flight.now.fetch_add(1, Ordering::SeqCst) + 1;
            state.flight.max.fetch_max(now, Ordering::SeqCst);
            let all = GLOBAL_FLIGHT.now.fetch_add(1, Ordering::SeqCst) + 1;
            GLOBAL_FLIGHT.max.fetch_max(all, Ordering::SeqCst);
            Self {
                flight: &state.flight,
            }
        }
        #[cfg(not(test))]
        {
            let _ = state;
            Self {
                _p: std::marker::PhantomData,
            }
        }
    }
}
#[cfg(test)]
impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        self.flight
            .now
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        GLOBAL_FLIGHT
            .now
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn run_one(
    state: &EngineState,
    path: &str,
    format: PhotoFormatDto,
) -> Result<CompressedPhotoDto, EngineFailure> {
    let _flight = FlightGuard::enter(state);
    if path.is_empty() {
        return Err(invalid_argument("empty path"));
    }
    let start = Instant::now();
    let mut file = File::open(Path::new(path)).map_err(|e| io_failure("open", &e))?;
    let meta = file.metadata().map_err(|e| io_failure("open", &e))?;
    if meta.is_dir() {
        return Err(invalid_argument("path is a directory"));
    }
    // Streamed, never read whole (a large source must not cost its size in RAM).
    encode(
        state,
        Round1Input::Stream {
            source: &mut file,
            format: ImageFormat::Jpeg,
        },
        format,
        start,
    )
}

fn run_pixels(
    state: &EngineState,
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
    format: PhotoFormatDto,
) -> Result<CompressedPhotoDto, EngineFailure> {
    let _flight = FlightGuard::enter(state);
    let start = Instant::now();
    let pixels = checked_rgba(rgba, width, height, stride)?;
    encode(
        state,
        Round1Input::Reduced {
            pixels,
            orientation: Orientation::Up,
            exif: CaptureExif::empty(),
        },
        format,
        start,
    )
}

/// Validates the layout before the pipeline sees it: non-empty, stride covers a row, buffer
/// covers the last row.
fn checked_rgba(
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    stride: u32,
) -> Result<PixelBuf, EngineFailure> {
    let bad = |m: &str| invalid_argument(m);
    let w = usize::try_from(width).map_err(|_| bad("width"))?;
    let h = usize::try_from(height).map_err(|_| bad("height"))?;
    let stride = usize::try_from(stride).map_err(|_| bad("stride"))?;
    if w == 0 || h == 0 {
        return Err(bad("empty image"));
    }
    let row = w
        .checked_mul(PixelFormat::Rgba8.bytes_per_pixel())
        .ok_or_else(|| bad("width"))?;
    if stride < row {
        return Err(bad("stride smaller than a row"));
    }
    let need = (h - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(row))
        .ok_or_else(|| bad("size"))?;
    if rgba.len() < need {
        return Err(bad("buffer shorter than height x stride"));
    }
    Ok(PixelBuf {
        width,
        height,
        format: PixelFormat::Rgba8,
        stride,
        data: rgba,
    })
}

fn encode(
    state: &EngineState,
    input: Round1Input<'_>,
    format: PhotoFormatDto,
    start: Instant,
) -> Result<CompressedPhotoDto, EngineFailure> {
    let speed = state.governor.speed();
    // Same settings path as the CLI (`compress --codec webp`): WebP only swaps the codec, the
    // thumbnail then comes from the round-1 fallback (no layered encoder), like `layered_for`.
    let mut settings = CompressSettings::for_tier(state.tier).with_speed(speed);
    if format == PhotoFormatDto::Webp {
        settings.codec = OutputCodec::Webp;
    }
    let avif = AvifEncoder::new();
    let webp = WebpEncoder::new();
    let (encoder, layered): (&dyn Encoder, Option<&dyn LayeredEncoder>) = match format {
        PhotoFormatDto::Avif => (&avif, Some(&avif)),
        PhotoFormatDto::Webp => (&webp, None),
    };
    let (decoder, orienter, resizer) = (
        FormatDecoder::new(),
        RotateOrienter::new(),
        FirResizer::new(),
    );
    let ports = Round1Ports {
        decoder: &decoder,
        orienter: &orienter,
        resizer: &resizer,
        encoder,
        layered,
    };
    let out = round1(input, &hint(), &settings, &ports).map_err(|e| failure_from_core(&e))?;
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(CompressedPhotoDto {
        image: out.encoded,
        format,
        thumbnail: out.base,
        preview: out.preview,
        width: out.width,
        height: out.height,
        speed_used: speed,
        elapsed_ms,
        over_size_cap: out.flags.contains(&SizeFlag::OverSizeCap),
    })
}
