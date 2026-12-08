//! Ports: the synchronous, domain-only traits the core consumes.
//!
//! Signatures use `photopress-domain` types and `std` only; no foreign types
//! leak through. Later changes are additive only: new methods (with default
//! bodies where possible) or new traits. An existing signature is never
//! changed.

use std::io::{Read, Seek};

use photopress_domain::{
    CaptureExif, CompressSettings, ImageFormat, LayeredImage, Orientation, OutputFrame, PhotoId,
    PixelBuf, PortError, RecordId, StoreName,
};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

/// A seekable byte stream: what the decoder reads a source photo from, so a
/// large file is never held whole in memory (D6). Blanket-implemented for every
/// `Read + Seek` type (`File`, `Cursor<&[u8]>`).
pub trait ReadSeek: Read + Seek {}

impl<T: Read + Seek + ?Sized> ReadSeek for T {}

/// Result of [`Decoder::decode_for_frame`]: the (possibly reduced) pixels, the source
/// orientation, the capture metadata and, when the decoder knows it, the source size in
/// stored (pre-orientation) pixels, so the pipeline can fit the frame to the source and not
/// to the reduced decode.
#[derive(Debug)]
pub struct FramedDecode {
    pub pixels: PixelBuf,
    pub orientation: Orientation,
    pub exif: CaptureExif,
    pub source_size: Option<(u32, u32)>,
}

/// Decodes encoded image bytes into pixels plus the source orientation.
pub trait Decoder {
    fn decode(
        &self,
        bytes: &[u8],
        format: ImageFormat,
    ) -> Result<(PixelBuf, Orientation), PortError>;

    /// Scale-aware, streaming decode for D2-D4/D6: reads `source` from the start,
    /// decodes at a reduced scale whose long edge is `>= target_long_edge` when
    /// the source is that large, and returns the parsed `CaptureExif` (D8).
    /// A source is never rejected for its resolution or file size; memory is
    /// bounded independently of both, and data running out ends in
    /// `ErrorCode::CorruptImage`. Required (no default): a silent full decode
    /// with empty EXIF would hide the memory bound and drop the capture metadata.
    fn decode_reduced(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        target_long_edge: u32,
    ) -> Result<(PixelBuf, Orientation, CaptureExif), PortError>;

    /// Like `decode_reduced`, but the scale target is the long edge `frame.fit()` gives for
    /// the source size, so a bound short side never forces a larger decode than needed
    /// (`raise-output-to-fhd` D1). Additive; the default asks for `frame.long_px` and does
    /// not know the source size.
    fn decode_for_frame(
        &self,
        source: &mut dyn ReadSeek,
        format: ImageFormat,
        frame: &OutputFrame,
    ) -> Result<FramedDecode, PortError> {
        let (pixels, orientation, exif) = self.decode_reduced(source, format, frame.long_px)?;
        Ok(FramedDecode {
            pixels,
            orientation,
            exif,
            source_size: None,
        })
    }
}

/// Downscales so the longest edge is at most `max_edge` pixels.
pub trait Resizer {
    fn resize(&self, src: &PixelBuf, max_edge: u32) -> Result<PixelBuf, PortError>;

    /// Resizes to exactly `width` x `height` (never upscales: a source already within both
    /// is returned unchanged). Additive; the default keeps the aspect through `resize` with
    /// the larger side, so the short side may be one pixel off.
    fn resize_to(&self, src: &PixelBuf, width: u32, height: u32) -> Result<PixelBuf, PortError> {
        self.resize(src, width.max(height))
    }
}

/// Encodes pixels into the output format.
pub trait Encoder {
    fn encode(&self, src: &PixelBuf, settings: &CompressSettings) -> Result<Vec<u8>, PortError>;

    /// JPEG preview encode for the UI (D7). Additive; default reports failure so
    /// existing encoders keep compiling and real ones must override.
    fn encode_jpeg(&self, src: &PixelBuf, quality: u8) -> Result<Vec<u8>, PortError> {
        let _ = (src, quality);
        Err(PortError::EncodeFailed {
            step: "jpeg_unsupported",
        })
    }
}

/// Encodes a photo into layers (`add-layered-base-layers` D3). A separate trait next to
/// [`Encoder`]: existing `Encoder` signatures and fakes are untouched.
///
/// The settings carry everything: `layering`, the top layer's `avif_level` (fixed-level encode;
/// the rate-controlled path combines `encode_thumbnail` with the `Encoder` probes), `base_level`,
/// `base_thumb_long_edge_px`, speed and threads.
pub trait LayeredEncoder {
    /// All layers per `settings.layering`: `Off` gives one `Single` layer, `SeparateBase` the
    /// thumbnail plus the complete file (`Separate`), `Layered` a `Split` pair. A mode the encoder
    /// cannot produce is an `EncodeFailed` error, never a silent fallback.
    fn encode_layered(
        &self,
        src: &PixelBuf,
        settings: &CompressSettings,
    ) -> Result<LayeredImage, PortError>;

    /// The independent `SeparateBase` thumbnail only (layer 0): long edge at most
    /// `base_thumb_long_edge_px`, never upscaled, quality `base_level`.
    fn encode_thumbnail(
        &self,
        src: &PixelBuf,
        settings: &CompressSettings,
    ) -> Result<Vec<u8>, PortError>;
}

/// Applies an EXIF orientation so the pixels are upright (D8).
pub trait Orienter {
    fn orient(&self, src: &PixelBuf, orientation: Orientation) -> Result<PixelBuf, PortError>;
}

/// Signs a message; returns the signature bytes.
pub trait Signer {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, PortError>;
}

/// Facts about the device the engine runs on. Additive port: the default reports nothing, which
/// callers treat as the lowest tier.
pub trait DeviceInfo {
    /// Total RAM in bytes as the platform reports it, or `None` when unknown.
    fn total_ram_bytes(&self) -> Option<u64> {
        None
    }
}

/// Verifies a signature for a record.
pub trait SignatureVerifier {
    fn verify(&self, record_id: &RecordId, msg: &[u8], sig: &[u8]) -> Result<(), PortError>;
}

/// Verifies a head signature against the trusted key named by `key_id` and bound to `device_id`.
/// The key lookup comes FIRST: an unknown `key_id` or an unbound device is `BadSignature` (the record is not yielded). `sig` must be the
/// 64-byte `r||s` form. Additive port for the pack reader (PACK_FORMAT s5 step 4).
pub trait TrustedVerifier {
    /// `device_id` is the head's `device_id`: the key must be enrolled for that device, so a
    /// trusted device cannot sign records that claim another device (and its chain).
    fn verify_head(
        &self,
        key_id: &[u8; 8],
        device_id: &str,
        record_id: &RecordId,
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError>;
}

/// Verifies a server signature on a stored confirmation against the PINNED server keys (at most 2:
/// current and next). The key lookup by `key_id` comes first: an unpinned `key_id` is
/// `BadSignature`, as is any signature that is not exactly 64 bytes `r||s`. Additive port for
/// `confirm::verify_confirmation` (add-node-server D1, D2).
pub trait ConfirmVerifier {
    fn verify_confirmation(
        &self,
        key_id: &[u8; 8],
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), PortError>;
}

/// Source of 16 random bytes for `record_id` and `pack_id`. A record id is chosen once, persisted
/// by the host before round 2 and reused on every rebuild (idempotency). The real adapter
/// (OS randomness) lands with the host wiring.
pub trait RecordIdGen {
    fn next_id16(&self) -> Result<[u8; 16], PortError>;
}

/// Wall-clock source (unix milliseconds).
pub trait Clock {
    fn now_unix_ms(&self) -> Result<i64, PortError>;
}

/// Source of unique photo ids.
pub trait IdGen {
    fn next_photo_id(&self) -> Result<PhotoId, PortError>;
}

/// Byte compression for the manifest (zstd in the real adapter). Pure bytes in, bytes out.
pub trait Compressor {
    /// Compresses `bytes` at `level` into one self-describing frame that records its content size.
    fn compress(&self, bytes: &[u8], level: i32) -> Result<Vec<u8>, PortError>;

    /// Decompresses one frame. The declared content size is checked against `max_len` BEFORE any
    /// allocation, and output never exceeds `max_len` (decompression-bomb guard, SECURITY.md).
    /// A frame without a declared size, or over the limit, is an error (`OverSizeCap` or
    /// `CorruptImage` classification is the adapter's; the core maps it to `Malformed`).
    fn decompress(&self, bytes: &[u8], max_len: usize) -> Result<Vec<u8>, PortError>;
}

/// Durable store of packed records, keyed by record id (`put`/`get`), plus an append-only file
/// namespace for journals and sealed packs. The file methods are additive: defaults fail closed
/// (an error, never a silent success), so a store that does not override `sync` can never report
/// a record as durable.
pub trait PackStore {
    fn put(&self, id: &RecordId, bytes: &[u8]) -> Result<(), PortError>;
    fn get(&self, id: &RecordId) -> Result<Option<Vec<u8>>, PortError>;

    /// Creates an empty file; fails if it exists. Not durable until `sync_dir`.
    fn create_new(&self, name: &StoreName) -> Result<(), PortError> {
        let _ = name;
        Err(unsupported("create_new"))
    }

    /// Appends all of `bytes` at the end (a partial write is an error, never success).
    /// Out of space is `PortError::StorageFull`.
    fn append(&self, name: &StoreName, bytes: &[u8]) -> Result<(), PortError> {
        let _ = (name, bytes);
        Err(unsupported("append"))
    }

    /// Flushes the file's data durably (fsync). Its return is the only safe point.
    fn sync(&self, name: &StoreName) -> Result<(), PortError> {
        let _ = name;
        Err(unsupported("sync"))
    }

    /// Flushes the directory entries (create, rename, remove) durably.
    fn sync_dir(&self) -> Result<(), PortError> {
        Err(unsupported("sync_dir"))
    }

    /// Reads up to `len` bytes at `offset`; shorter (or empty) at end of file.
    fn read_at(&self, name: &StoreName, offset: u64, len: usize) -> Result<Vec<u8>, PortError> {
        let _ = (name, offset, len);
        Err(unsupported("read_at"))
    }

    /// File length in bytes.
    fn len(&self, name: &StoreName) -> Result<u64, PortError> {
        let _ = name;
        Err(unsupported("len"))
    }

    /// Renames `from` to `to`; fails if `to` exists. Not durable until `sync_dir`.
    fn rename(&self, from: &StoreName, to: &StoreName) -> Result<(), PortError> {
        let _ = (from, to);
        Err(unsupported("rename"))
    }

    /// Removes a file; removing a missing file succeeds. Not durable until `sync_dir`.
    fn remove(&self, name: &StoreName) -> Result<(), PortError> {
        let _ = name;
        Err(unsupported("remove"))
    }

    /// Names of all files, sorted.
    fn list(&self) -> Result<Vec<StoreName>, PortError> {
        Err(unsupported("list"))
    }
}

fn unsupported(step: &'static str) -> PortError {
    PortError::EncodeFailed { step }
}
