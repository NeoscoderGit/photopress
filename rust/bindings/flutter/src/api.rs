//! The surface flutter_rust_bridge exposes to Dart: types and thin calls only.

use crate::engine::Engine;
use flutter_rust_bridge::frb;

/// RAM-based device class the engine picked once at `create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTierDto {
    Low,
    Mid,
    High,
}

/// Stable error code: the 13 engine codes (numbers 1..=13) plus two binding-level codes (number 0).
/// Names match `crate/bindings/napi/index.d.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCodeDto {
    CorruptImage,
    TooLarge,
    EncodeFailed,
    OverSizeCap,
    BadSignature,
    ChainBroken,
    ChunkChecksum,
    TornRecord,
    StorageFull,
    InvalidSettings,
    UnsupportedVersion,
    Malformed,
    IoError,
    InvalidArgument,
    /// Engine code 13: the file is not a format this device can read.
    UnsupportedFormat,
}

/// A failed call. `step` and `message` carry step names and error kinds only, never photo bytes,
/// keys, GPS or the full file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineFailure {
    pub code: ErrorCodeDto,
    pub number: u16,
    pub step: String,
    pub message: String,
}

/// Output codec of `compress_photo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhotoFormatDto {
    Avif,
    Webp,
}

/// Still-image input formats. `Heic`, `Avif` and `Raw` are never decoded by Rust (platform route).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormatDto {
    Jpeg,
    Png,
    Webp,
    Gif,
    Bmp,
    Tiff,
    Heic,
    Avif,
    Raw,
}

/// Input formats this Rust build decodes (follows the compiled features: WebP needs `webp`).
pub fn supported_formats() -> Vec<InputFormatDto> {
    crate::engine::rust_formats()
}

/// One compressed photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedPhotoDto {
    /// The main image, encoded as `format`.
    pub image: Vec<u8>,
    pub format: PhotoFormatDto,
    /// The separate base-layer thumbnail (same codec as `image`; WebP builds it through the
    /// resizer fallback), when the settings produce one.
    pub thumbnail: Option<Vec<u8>>,
    /// JPEG preview.
    pub preview: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub speed_used: u8,
    /// Engine time for the photo (open + round 1), the figure the governor learns from.
    pub elapsed_ms: u64,
    pub over_size_cap: bool,
}

/// One engine per app run: tier detected once, speed governor kept, one photo at a time.
#[frb(opaque)]
pub struct PhotoPressEngine {
    pub(crate) inner: Engine,
}

impl PhotoPressEngine {
    /// Detects the device tier (unknown RAM is `Low`) and starts the governor at the tier speed.
    pub fn create() -> Result<PhotoPressEngine, EngineFailure> {
        Engine::new().map(|inner| PhotoPressEngine { inner })
    }

    /// Testing only, mirrors the CLI's hidden --tier flag: forces the tier, governor still on; apps use create().
    pub fn create_for_tier(tier: DeviceTierDto) -> Result<PhotoPressEngine, EngineFailure> {
        Engine::with_tier_dto(tier).map(|inner| PhotoPressEngine { inner })
    }

    pub fn tier(&self) -> DeviceTierDto {
        self.inner.tier()
    }

    /// Compresses the JPEG at `path` (streamed) to `format`. A second concurrent call waits for the
    /// first, also across engines in the same process.
    pub fn compress_photo(
        &self,
        path: String,
        format: PhotoFormatDto,
    ) -> Result<CompressedPhotoDto, EngineFailure> {
        self.inner.compress(&path, format)
    }

    /// Same pipeline and output contract as `compress_photo`, for pixels a platform decoder
    /// produced: `rgba` is 8-bit R,G,B,A rows `stride` bytes apart, already upright and fitted
    /// inside the frame (no upscale). Metadata is never carried. Shares the process-wide lock.
    pub fn compress_pixels(
        &self,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        stride: u32,
        format: PhotoFormatDto,
    ) -> Result<CompressedPhotoDto, EngineFailure> {
        self.inner
            .compress_pixels(rgba, width, height, stride, format)
    }
}
