//! `photopress-adapters`: concrete port implementations, one Cargo feature per
//! C/OS dependency (`avif`, `webp`, `zstd`, `p256`, `fs`). `unsafe` is
//! confined to `avif.rs`, `jpeg_turbo.rs` and the test-only `avif_decode_test.rs` (module-level allow) with a `// SAFETY:` comment per block
//! (`clippy::undocumented_unsafe_blocks`); the crate lint is `deny`.

#[cfg(feature = "avif")]
mod avif;
#[cfg(all(test, feature = "avif"))]
mod avif_decode_test;
#[cfg(feature = "avif")]
mod avif_layered;
#[cfg(test)]
mod decode_corpus_test;
mod decode_gif_bmp;
#[cfg(test)]
mod decode_mem_test;
mod decode_png;
mod decode_tiff;
#[cfg(feature = "webp")]
mod decode_webp;
mod device;
mod exif;
mod format_decoder;
#[cfg(all(test, feature = "avif"))]
mod format_e2e_test;
#[cfg(feature = "fs")]
mod fs_store;
mod jpeg;
mod jpeg_dc;
mod jpeg_preview;
mod jpeg_strip;
mod jpeg_turbo;
mod orient;
#[cfg(feature = "p256")]
mod p256_sign;
#[cfg(all(test, feature = "avif"))]
mod pixel_test;
mod resize;
mod row_scaler;
#[cfg(test)]
mod rss_test;
#[cfg(feature = "webp")]
mod webp;
#[cfg(feature = "zstd")]
mod zstd_codec;

#[cfg(feature = "avif")]
pub use avif::{level_to_quality, AvifEncoder, AvifTuning};
pub use device::{parse_meminfo, ProcMeminfo, SysctlMemsize};
pub use format_decoder::FormatDecoder;
#[cfg(feature = "fs")]
pub use fs_store::FsPackStore;
pub use jpeg::JpegDecoder;
pub use jpeg_preview::encode_jpeg_preview;
pub use orient::RotateOrienter;
#[cfg(feature = "p256")]
pub use p256_sign::{
    der_to_raw, is_bad_signature, KeyId, P256Signer, P256Verifier, PinnedServerKeys, TrustedKeys,
    SIGNATURE_LEN,
};
pub use resize::FirResizer;
#[cfg(feature = "webp")]
pub use webp::{level_to_webp_quality, WebpEncoder};
#[cfg(feature = "zstd")]
pub use zstd_codec::{ZstdCompressor, MANIFEST_LEVEL};

/// Test-only helpers: tiny generated JPEGs (no real photos are committed).
#[cfg(test)]
pub(crate) mod testutil {
    use jpeg_encoder::{ColorType, Encoder};

    /// Encodes a deterministic RGB gradient of `w` x `h` as a baseline JPEG.
    pub fn gradient_jpeg(w: u16, h: u16) -> Vec<u8> {
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgb.push(u8::try_from(x % 256).unwrap_or(0));
                rgb.push(u8::try_from(y % 256).unwrap_or(0));
                rgb.push(128);
            }
        }
        let mut out = Vec::new();
        Encoder::new(&mut out, 85)
            .encode(&rgb, w, h, ColorType::Rgb)
            .unwrap();
        out
    }

    /// Inserts an APP1 segment (right after SOI) carrying `payload`.
    pub fn with_app1(jpeg: &[u8], payload: &[u8]) -> Vec<u8> {
        let len = u16::try_from(payload.len() + 2).unwrap();
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        out.extend_from_slice(&jpeg[2..]);
        out
    }
}
