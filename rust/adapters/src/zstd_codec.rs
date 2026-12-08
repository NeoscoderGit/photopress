//! zstd `Compressor` adapter (feature `zstd`, C code via `zstd-sys`; adapter only).
//!
//! Frames carry their content size (one-shot compress). Decompress reads the declared size from the
//! frame header and checks it against `max_len` BEFORE allocating, then decodes into a buffer of
//! exactly that capacity, so output can never exceed `max_len` even when the header lies.
//! Malformed input is an error value, never a panic.

use photopress_core::ports::Compressor;
use photopress_domain::{ErrorCode, PortError};
use zstd::zstd_safe;

/// Level for manifests (task 1.3 spike).
pub const MANIFEST_LEVEL: i32 = 3;

/// The zstd compressor.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZstdCompressor;

fn decode_err(step: &'static str) -> PortError {
    PortError::DecodeFailed { step }
}

impl Compressor for ZstdCompressor {
    fn compress(&self, bytes: &[u8], level: i32) -> Result<Vec<u8>, PortError> {
        zstd::bulk::compress(bytes, level).map_err(|_| PortError::EncodeFailed {
            step: "zstd_compress",
        })
    }

    fn decompress(&self, bytes: &[u8], max_len: usize) -> Result<Vec<u8>, PortError> {
        let declared = match zstd_safe::get_frame_content_size(bytes) {
            Ok(Some(n)) => n,
            Ok(None) => return Err(decode_err("zstd_no_size")),
            Err(_) => return Err(decode_err("zstd_header")),
        };
        let declared = usize::try_from(declared).map_err(|_| PortError::Domain {
            code: ErrorCode::OverSizeCap,
            step: "zstd_declared_size",
        })?;
        if declared > max_len {
            return Err(PortError::Domain {
                code: ErrorCode::OverSizeCap,
                step: "zstd_declared_size",
            });
        }
        // Capacity is the declared size: a frame that really holds more fails inside zstd.
        let out = zstd::bulk::decompress(bytes, declared).map_err(|_| decode_err("zstd_frame"))?;
        if out.len() != declared {
            return Err(decode_err("zstd_size_mismatch"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        (0..4000u32)
            .flat_map(|i| u8::try_from(i % 7).map(|b| [b, b'x']).unwrap_or([0, 0]))
            .collect()
    }

    #[test]
    fn round_trip_and_size_declared() {
        let data = sample();
        let z = ZstdCompressor.compress(&data, MANIFEST_LEVEL).unwrap();
        assert!(z.len() < data.len() / 2);
        assert_eq!(
            zstd_safe::get_frame_content_size(&z).unwrap(),
            Some(u64::try_from(data.len()).unwrap())
        );
        assert_eq!(ZstdCompressor.decompress(&z, data.len()).unwrap(), data);
        assert_eq!(ZstdCompressor.decompress(&z, 1 << 20).unwrap(), data);
    }

    #[test]
    fn empty_round_trip() {
        let z = ZstdCompressor.compress(&[], MANIFEST_LEVEL).unwrap();
        assert_eq!(ZstdCompressor.decompress(&z, 0).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn over_limit_rejected_before_allocating() {
        let data = sample();
        let z = ZstdCompressor.compress(&data, MANIFEST_LEVEL).unwrap();
        let e = ZstdCompressor.decompress(&z, data.len() - 1).unwrap_err();
        assert_eq!(e.code(), ErrorCode::OverSizeCap);
    }

    /// Bomb: 1 GiB of zeros compresses to a tiny frame whose header declares 1 GiB.
    /// The limit check must fire on the header, before any allocation.
    #[test]
    fn bomb_rejected_by_header() {
        let zeros = vec![0u8; 1 << 20];
        let mut z = Vec::new();
        {
            let mut w = zstd::stream::write::Encoder::new(&mut z, MANIFEST_LEVEL).unwrap();
            w.set_pledged_src_size(Some(1 << 30)).unwrap();
            use std::io::Write;
            for _ in 0..1024 {
                w.write_all(&zeros).unwrap();
            }
            w.finish().unwrap();
        }
        assert!(z.len() < 200_000, "bomb frame is small: {}", z.len());
        let e = ZstdCompressor.decompress(&z, 1_048_576).unwrap_err();
        assert_eq!(e.code(), ErrorCode::OverSizeCap);
    }

    /// Lying header: declares 16 bytes but the stream decodes to more (patched header).
    #[test]
    fn lying_small_header_cannot_exceed_declared() {
        let data = vec![7u8; 4096];
        let z = ZstdCompressor.compress(&data, MANIFEST_LEVEL).unwrap();
        // Frame header: magic(4) FHD(1) then content size. For 4096 B the field is 2 bytes
        // (FCS flag 1, single-segment) holding size-256 LE; patch to claim 16 bytes.
        let mut lie = z.clone();
        assert_eq!(lie.get(4).copied().map(|b| b >> 6), Some(1));
        if let Some(b) = lie.get_mut(5..7) {
            b.copy_from_slice(&0u16.to_le_bytes()); // 0 + 256 = 256 bytes claimed
        }
        let r = ZstdCompressor.decompress(&lie, 1 << 20);
        assert!(r.is_err(), "lying header must not yield a long output");
    }

    #[test]
    fn missing_size_rejected() {
        let mut z = Vec::new();
        {
            use std::io::Write;
            let mut w = zstd::stream::write::Encoder::new(&mut z, MANIFEST_LEVEL).unwrap();
            w.write_all(b"streamed without a pledged size").unwrap();
            w.finish().unwrap();
        }
        let e = ZstdCompressor.decompress(&z, 1 << 20).unwrap_err();
        assert_eq!(e.code(), ErrorCode::CorruptImage);
    }

    #[test]
    fn malformed_never_panics() {
        let data = sample();
        let z = ZstdCompressor.compress(&data, MANIFEST_LEVEL).unwrap();
        assert!(ZstdCompressor.decompress(&[], 100).is_err());
        assert!(ZstdCompressor.decompress(b"not zstd at all", 100).is_err());
        // Every truncation fails cleanly.
        for cut in 0..z.len() {
            let r = ZstdCompressor.decompress(z.get(..cut).unwrap_or(&[]), 1 << 20);
            assert!(r.is_err(), "cut {cut}");
        }
        // Every single-byte corruption returns Ok(different/equal) or Err, never panics.
        for i in 0..z.len() {
            let mut bad = z.clone();
            if let Some(b) = bad.get_mut(i) {
                *b ^= 0xFF;
            }
            let _ = ZstdCompressor.decompress(&bad, 1 << 20);
        }
        // Trailing garbage after a valid frame is rejected.
        let mut tail = z.clone();
        tail.extend_from_slice(b"garbage");
        assert!(ZstdCompressor.decompress(&tail, 1 << 20).is_err());
    }
}
