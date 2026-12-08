//! `LayeredEncoder` for `AvifEncoder` (add-layered-base-layers 3.1): the chosen path is
//! `SeparateBase` (spike 1.5): layer 0 is an independent downscaled AVIF thumbnail, layer 1 the
//! complete single-layer file, byte-identical to what `Encoder::encode` returns, so the signed
//! evidence file and `photo_sha256` are unchanged. Safe code only: it composes the existing
//! resizer and encoder, no new FFI.
//!
//! `LayerMode::Layered` (`Assembly::Split`) is feasible (spike 1.2) but not shipped: it costs
//! about +10% total and a ~9.7 KB base against +7% and ~2 KB, and needs extra FFI plus header
//! patching. It is reported as an encode failure, never silently replaced by another mode.

use photopress_core::ports::{Encoder, LayeredEncoder, Resizer};
use photopress_domain::{
    Assembly, CompressSettings, Layer, LayerMode, LayeredImage, PixelBuf, PortError,
};

use crate::avif::AvifEncoder;
use crate::resize::FirResizer;

impl LayeredEncoder for AvifEncoder {
    fn encode_layered(
        &self,
        src: &PixelBuf,
        settings: &CompressSettings,
    ) -> Result<LayeredImage, PortError> {
        match settings.layering {
            LayerMode::Off => Ok(LayeredImage {
                layers: vec![Layer {
                    bytes: self.encode(src, settings)?,
                }],
                assembly: Assembly::Single,
            }),
            LayerMode::SeparateBase => {
                let thumb = self.encode_thumbnail(src, settings)?;
                let full = self.encode(src, settings)?;
                Ok(LayeredImage {
                    layers: vec![Layer { bytes: thumb }, Layer { bytes: full }],
                    assembly: Assembly::Separate,
                })
            }
            LayerMode::Layered => Err(PortError::EncodeFailed {
                step: "layered_unsupported",
            }),
        }
    }

    fn encode_thumbnail(
        &self,
        src: &PixelBuf,
        settings: &CompressSettings,
    ) -> Result<Vec<u8>, PortError> {
        let thumb = FirResizer::new().resize(src, settings.base_thumb_long_edge_px)?;
        let at_base = CompressSettings {
            avif_level: settings.base_level,
            ..settings.clone()
        };
        self.encode(&thumb, &at_base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avif_decode_test::decode_rgb8;
    use photopress_core::codec::{size_cap_layered, SizeFlag};
    use photopress_core::hash::sha256;
    use photopress_core::pipeline::rebuild::rebuild_full;

    /// Smooth shapes plus mild texture: photo-like enough for size and fidelity checks.
    fn scene(w: u32, h: u32) -> PixelBuf {
        let mut data = Vec::new();
        let mut seed: u32 = 0x9E37_79B9;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = u8::try_from((seed >> 28) % 4).unwrap_or(0);
                let block = u8::try_from(((x / 40) + (y / 40)) % 2 * 60).unwrap_or(0);
                data.push(
                    u8::try_from((x * 255) / w.max(1))
                        .unwrap_or(0)
                        .saturating_add(noise),
                );
                data.push(
                    u8::try_from((y * 255) / h.max(1))
                        .unwrap_or(0)
                        .saturating_add(block),
                );
                data.push(block.saturating_add(100).saturating_add(noise));
            }
        }
        PixelBuf::rgb8(w, h, data)
    }

    fn settings() -> CompressSettings {
        CompressSettings {
            avif_level: 30,
            avif_speed: 10,
            layering: LayerMode::SeparateBase,
            ..CompressSettings::default()
        }
    }

    fn mean_abs_diff(a: &[u8], b: &[u8]) -> u64 {
        let total: u64 = a
            .iter()
            .zip(b)
            .map(|(x, y)| u64::from(x.abs_diff(*y)))
            .sum();
        total / u64::try_from(a.len().max(1)).unwrap_or(1)
    }

    #[test]
    fn separate_layers_are_thumbnail_then_the_unchanged_full_file() {
        let src = scene(640, 480);
        let enc = AvifEncoder::new();
        let img = enc.encode_layered(&src, &settings()).unwrap();
        assert_eq!(img.assembly, Assembly::Separate);
        assert_eq!(img.layers.len(), 2);
        // Layer 1 is exactly the single-layer evidence file.
        let single = enc.encode(&src, &settings()).unwrap();
        assert_eq!(img.layers[1].bytes, single);
        assert!(img.layers[0].bytes.len() < img.layers[1].bytes.len());
        assert_eq!(img.layers[0].bytes.get(4..12), Some(&b"ftypavif"[..]));
        // The same layers rebuild the evidence file exactly (Separate path).
        let slices: Vec<&[u8]> = img.layers.iter().map(|l| l.bytes.as_slice()).collect();
        let rebuilt = rebuild_full(&slices, img.assembly, &sha256(&single)).unwrap();
        assert_eq!(rebuilt, single);
    }

    #[test]
    fn thumbnail_is_viewable_small_and_at_most_the_configured_long_edge() {
        let src = scene(640, 480);
        let enc = AvifEncoder::new();
        let thumb = enc.encode_thumbnail(&src, &settings()).unwrap();
        assert!(
            thumb.len() <= 4_000,
            "thumbnail {} B over 4,000",
            thumb.len()
        );
        let d = decode_rgb8(&thumb).unwrap();
        assert_eq!((d.width, d.height), (192, 144));
        assert_eq!(d.rgb.len(), 192 * 144 * 3);
        // Recognisably the source: close to the Lanczos-resized original (coarse, not SSIM).
        let reference = FirResizer::new().resize(&src, 192).unwrap();
        assert!(mean_abs_diff(&d.rgb, &reference.data) < 12);
    }

    #[test]
    fn full_layer_decodes_at_full_size() {
        let src = scene(320, 240);
        let img = AvifEncoder::new()
            .encode_layered(&src, &settings())
            .unwrap();
        let d = decode_rgb8(&img.layers[1].bytes).unwrap();
        assert_eq!((d.width, d.height), (320, 240));
    }

    #[test]
    fn thumbnail_honours_the_edge_setting_and_never_upscales() {
        let enc = AvifEncoder::new();
        let mut s = settings();
        s.base_thumb_long_edge_px = 64;
        let small = decode_rgb8(&enc.encode_thumbnail(&scene(320, 240), &s).unwrap()).unwrap();
        assert_eq!((small.width, small.height), (64, 48));
        // Portrait: the long edge is the height.
        let tall = decode_rgb8(&enc.encode_thumbnail(&scene(240, 320), &s).unwrap()).unwrap();
        assert_eq!((tall.width, tall.height), (48, 64));
        // A source already smaller than the edge is kept as is.
        let kept = decode_rgb8(&enc.encode_thumbnail(&scene(50, 30), &s).unwrap()).unwrap();
        assert_eq!((kept.width, kept.height), (50, 30));
    }

    #[test]
    fn base_level_controls_the_thumbnail_quality() {
        let src = scene(320, 240);
        let enc = AvifEncoder::new();
        let at = |level: u8| {
            let s = CompressSettings {
                base_level: level,
                ..settings()
            };
            enc.encode_thumbnail(&src, &s).unwrap().len()
        };
        assert!(at(10) < at(60));
    }

    #[test]
    fn off_gives_one_single_layer_equal_to_the_plain_encode() {
        let src = scene(160, 120);
        let enc = AvifEncoder::new();
        let s = CompressSettings {
            layering: LayerMode::Off,
            ..settings()
        };
        let img = enc.encode_layered(&src, &s).unwrap();
        assert_eq!(img.assembly, Assembly::Single);
        assert_eq!(img.layers.len(), 1);
        assert_eq!(img.layers[0].bytes, enc.encode(&src, &s).unwrap());
    }

    #[test]
    fn layered_mode_is_an_explicit_encode_failure_not_a_fallback() {
        let s = CompressSettings {
            layering: LayerMode::Layered,
            ..settings()
        };
        let e = AvifEncoder::new()
            .encode_layered(&scene(64, 48), &s)
            .unwrap_err();
        assert!(matches!(
            e,
            PortError::EncodeFailed {
                step: "layered_unsupported"
            }
        ));
    }

    #[test]
    fn bad_buffers_are_errors() {
        let mut bad = scene(16, 16);
        bad.data.pop();
        assert!(AvifEncoder::new()
            .encode_thumbnail(&bad, &settings())
            .is_err());
        assert!(AvifEncoder::new()
            .encode_layered(&bad, &settings())
            .is_err());
    }

    #[test]
    fn total_size_cap_applies_to_thumbnail_plus_full_with_the_real_encoder() {
        let src = scene(640, 480);
        let enc = AvifEncoder::new();
        let uncapped = enc.encode_layered(&src, &settings()).unwrap();
        // A cap just under the unconstrained total forces at least one step down.
        let cap = u32::try_from(uncapped.total_len() - 1).unwrap();
        let s = CompressSettings {
            size_cap_bytes: cap,
            level_step: 5,
            floor_level: 5,
            ..settings()
        };
        let out = size_cap_layered(&enc, &src, &s).unwrap();
        assert!(out.level < 30);
        assert_eq!(
            out.image.layers[0].bytes, uncapped.layers[0].bytes,
            "base unchanged"
        );
        assert!(out.flags.is_empty());
        assert!(u32::try_from(out.image.total_len()).unwrap() <= cap);
        // An impossible cap keeps the photo and flags it.
        let tiny = CompressSettings {
            size_cap_bytes: 10,
            ..s
        };
        let out = size_cap_layered(&enc, &src, &tiny).unwrap();
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(out.image.layers.len(), 2);
    }
}
