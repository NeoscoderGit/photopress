//! `photopress-domain`: pure domain types and invariants shared by phone and server.
//! No IO, no clock, no C dependencies.

pub mod confirmation;
pub mod error;
pub mod governor;
pub mod ids;
pub mod layers;
pub mod pack;
pub mod records;
pub mod settings;
pub mod types;

pub use confirmation::StoredConfirmation;
pub use error::{DomainError, ErrorCode, PortError};
pub use governor::{DeviceTier, GovernorConfig, SpeedGovernor};
pub use ids::{DeviceId, OutletId, PhotoId, RecordId, Sha256Digest, UserId};
pub use layers::{Layer, LayeredImage};
pub use pack::{
    Assembly, LayerRef, PackPreamble, PhotoEntry, RecordHead, StoreName, FORMAT_VERSION,
    PREAMBLE_LEN, PREAMBLE_MAGIC,
};
pub use records::{Manifest, OutletRecord};
pub use settings::{
    CompressSettings, LayerMode, OutputCodec, OutputFrame, PackSettings, RateControl, TargetBytes,
};
pub use types::{
    CaptureExif, CaptureMeta, CaptureTime, GpsFix, GpsSource, ImageFormat, Orientation,
    PhotoSource, PixelBuf, PixelFormat,
};
