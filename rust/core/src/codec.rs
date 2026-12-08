//! Pure-function encode/size-cap policy (D6).

use crate::ports::{Encoder, LayeredEncoder};
use photopress_domain::{CompressSettings, LayeredImage, PixelBuf, PortError};
use std::fmt;

/// Non-fatal outcome flag attached to an encode result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeFlag {
    /// The floor level was reached and the bytes still exceed the cap (D6).
    OverSizeCap,
}

/// Result of the size-cap policy: the kept encode, its level and any flags.
#[derive(Clone, PartialEq, Eq)]
pub struct SizeCapped {
    pub bytes: Vec<u8>,
    pub level: u8,
    pub flags: Vec<SizeFlag>,
}

// Manual Debug (privacy): byte length only, never the encoded bytes.
impl fmt::Debug for SizeCapped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SizeCapped")
            .field("len", &self.bytes.len())
            .field("level", &self.level)
            .field("flags", &self.flags)
            .finish()
    }
}

/// Encodes at `avif_level`; while over `size_cap_bytes`, steps the level down by
/// `level_step` until it fits or the next level would fall below `floor_level`.
/// The last encode at or above the floor is kept and flagged `OverSizeCap`.
/// Only encoder failures are returned as errors, never size (D6).
pub fn size_cap<E: Encoder>(
    encoder: &E,
    src: &PixelBuf,
    settings: &CompressSettings,
) -> Result<SizeCapped, PortError> {
    let cap = usize::try_from(settings.size_cap_bytes).unwrap_or(usize::MAX);
    let mut level = settings.avif_level;
    loop {
        let attempt = CompressSettings {
            avif_level: level,
            ..settings.clone()
        };
        let bytes = encoder.encode(src, &attempt)?;
        if bytes.len() <= cap {
            return Ok(SizeCapped {
                bytes,
                level,
                flags: Vec::new(),
            });
        }
        let next = match level.checked_sub(settings.level_step) {
            Some(n) if settings.level_step > 0 && n >= settings.floor_level => n,
            _ => {
                return Ok(SizeCapped {
                    bytes,
                    level,
                    flags: vec![SizeFlag::OverSizeCap],
                })
            }
        };
        level = next;
    }
}

/// Result of the layered size-cap policy: the kept layers, the top level used and any flags.
#[derive(Clone, PartialEq, Eq)]
pub struct LayeredCapped {
    pub image: LayeredImage,
    /// Level of the top (last) layer of the kept encode.
    pub level: u8,
    pub flags: Vec<SizeFlag>,
}

// Manual Debug (privacy): layer lengths only, never the encoded bytes.
impl fmt::Debug for LayeredCapped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayeredCapped")
            .field("layers", &self.image.layers)
            .field("assembly", &self.image.assembly)
            .field("level", &self.level)
            .field("flags", &self.flags)
            .finish()
    }
}

/// Fixed-level size cap over the TOTAL of all layers (spec "Size cap on the total"): same
/// stepping as [`size_cap`] (`avif_level` down by `level_step`, never below `floor_level`), but
/// the cap `size_cap_bytes` is compared with the sum of every layer. Only the top level moves;
/// `base_level` is passed through unchanged on every attempt. The last encode at or above the
/// floor is kept and flagged `OverSizeCap`; a photo is never dropped for size.
///
/// The `TargetBytes` path (probe, predict, correct) is wired in round 1 with the thumbnail's
/// length subtracted from the budget; this function is the `FixedLevel` policy.
pub fn size_cap_layered<L: LayeredEncoder>(
    encoder: &L,
    src: &PixelBuf,
    settings: &CompressSettings,
) -> Result<LayeredCapped, PortError> {
    let cap = usize::try_from(settings.size_cap_bytes).unwrap_or(usize::MAX);
    let mut level = settings.avif_level;
    loop {
        let attempt = CompressSettings {
            avif_level: level,
            ..settings.clone()
        };
        let image = encoder.encode_layered(src, &attempt)?;
        if image.total_len() <= cap {
            return Ok(LayeredCapped {
                image,
                level,
                flags: Vec::new(),
            });
        }
        let next = match level.checked_sub(settings.level_step) {
            Some(n) if settings.level_step > 0 && n >= settings.floor_level => n,
            _ => {
                return Ok(LayeredCapped {
                    image,
                    level,
                    flags: vec![SizeFlag::OverSizeCap],
                })
            }
        };
        level = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::testing::FakeLayeredEncoder;
    use photopress_domain::{Assembly, LayerMode};
    use std::cell::RefCell;

    fn layered_settings() -> CompressSettings {
        CompressSettings {
            size_cap_bytes: 1000,
            avif_level: 35,
            base_level: 38,
            floor_level: 25,
            level_step: 5,
            layering: LayerMode::SeparateBase,
            ..CompressSettings::default()
        }
    }

    #[test]
    fn layered_total_under_cap_is_kept_at_the_start_level() {
        let enc = FakeLayeredEncoder::new(100, |_| 800);
        let out = size_cap_layered(&enc, &px(), &layered_settings()).unwrap();
        assert_eq!(out.image.total_len(), 900);
        assert_eq!((out.level, out.image.assembly), (35, Assembly::Separate));
        assert!(out.flags.is_empty());
        assert_eq!(enc.calls(), vec![(35, 38)]);
    }

    #[test]
    fn layered_cap_counts_the_base_so_the_top_alone_fitting_is_not_enough() {
        // Top alone is 800 <= 1000 but base 300 pushes the total over: must step down.
        let enc = FakeLayeredEncoder::new(300, |l| if l >= 35 { 800 } else { 600 });
        let out = size_cap_layered(&enc, &px(), &layered_settings()).unwrap();
        assert_eq!((out.level, out.image.total_len()), (30, 900));
        assert!(out.flags.is_empty());
    }

    #[test]
    fn layered_step_down_keeps_the_base_level() {
        let enc = FakeLayeredEncoder::new(100, |l| if l >= 35 { 1500 } else { 700 });
        let out = size_cap_layered(&enc, &px(), &layered_settings()).unwrap();
        assert_eq!((out.level, out.image.total_len()), (30, 800));
        assert!(out.flags.is_empty());
        assert_eq!(enc.calls(), vec![(35, 38), (30, 38)]);
    }

    #[test]
    fn layered_floor_reached_keeps_last_and_flags_over_size_cap() {
        let enc = FakeLayeredEncoder::new(100, |_| 5000);
        let out = size_cap_layered(&enc, &px(), &layered_settings()).unwrap();
        assert_eq!((out.level, out.image.total_len()), (25, 5100));
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(enc.calls(), vec![(35, 38), (30, 38), (25, 38)]);
        assert_eq!(out.image.layers.len(), 2, "never dropped, both layers kept");
    }

    #[test]
    fn layered_fits_exactly_at_floor_and_zero_step_terminates() {
        let enc = FakeLayeredEncoder::new(100, |l| if l > 25 { 1500 } else { 900 });
        let out = size_cap_layered(&enc, &px(), &layered_settings()).unwrap();
        assert_eq!((out.level, out.image.total_len()), (25, 1000));
        assert!(out.flags.is_empty());

        let mut s = layered_settings();
        s.level_step = 0;
        let enc = FakeLayeredEncoder::new(100, |_| 5000);
        let out = size_cap_layered(&enc, &px(), &s).unwrap();
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(enc.calls().len(), 1);
    }

    #[test]
    fn layered_off_is_a_single_layer_total() {
        let mut s = layered_settings();
        s.layering = LayerMode::Off;
        let enc = FakeLayeredEncoder::new(100, |_| 800);
        let out = size_cap_layered(&enc, &px(), &s).unwrap();
        assert_eq!(
            (out.image.layers.len(), out.image.assembly),
            (1, Assembly::Single)
        );
        assert_eq!(out.image.total_len(), 800);
    }

    #[test]
    fn layered_debug_never_prints_bytes() {
        let enc = FakeLayeredEncoder::new(4, |_| 4);
        let out = size_cap_layered(&enc, &px(), &layered_settings()).unwrap();
        let text = format!("{out:?}");
        assert!(text.contains("len: 4"));
        assert!(!text.contains("186"), "0xBA must not be printed: {text}");
    }

    /// Fake encoder: output length is `len_for(level)`; records levels used.
    struct LevelEncoder {
        len_for: fn(u8) -> usize,
        seen: RefCell<Vec<u8>>,
        fail_at: Option<u8>,
    }

    impl LevelEncoder {
        fn new(len_for: fn(u8) -> usize) -> Self {
            Self {
                len_for,
                seen: RefCell::new(Vec::new()),
                fail_at: None,
            }
        }
    }

    impl Encoder for LevelEncoder {
        fn encode(&self, _: &PixelBuf, s: &CompressSettings) -> Result<Vec<u8>, PortError> {
            self.seen.borrow_mut().push(s.avif_level);
            if self.fail_at == Some(s.avif_level) {
                return Err(PortError::EncodeFailed { step: "fake" });
            }
            Ok(vec![0u8; (self.len_for)(s.avif_level)])
        }
    }

    fn px() -> PixelBuf {
        PixelBuf::rgb8(1, 1, vec![0])
    }

    fn settings() -> CompressSettings {
        CompressSettings {
            size_cap_bytes: 1000,
            avif_level: 35,
            floor_level: 25,
            level_step: 5,
            ..CompressSettings::default()
        }
    }

    #[test]
    fn under_cap_done_at_avif_level() {
        let enc = LevelEncoder::new(|_| 900);
        let out = size_cap(&enc, &px(), &settings()).unwrap();
        assert_eq!((out.bytes.len(), out.level), (900, 35));
        assert!(out.flags.is_empty());
        assert_eq!(*enc.seen.borrow(), vec![35]);
    }

    #[test]
    fn exactly_at_cap_is_ok() {
        let enc = LevelEncoder::new(|_| 1000);
        let out = size_cap(&enc, &px(), &settings()).unwrap();
        assert!(out.flags.is_empty());
        assert_eq!(out.level, 35);
    }

    #[test]
    fn steps_down_until_it_fits() {
        let enc = LevelEncoder::new(|l| if l >= 35 { 1500 } else { 800 });
        let out = size_cap(&enc, &px(), &settings()).unwrap();
        assert_eq!((out.bytes.len(), out.level), (800, 30));
        assert!(out.flags.is_empty());
        assert_eq!(*enc.seen.borrow(), vec![35, 30]);
    }

    #[test]
    fn fits_exactly_at_floor() {
        let enc = LevelEncoder::new(|l| if l > 25 { 1500 } else { 700 });
        let out = size_cap(&enc, &px(), &settings()).unwrap();
        assert_eq!(out.level, 25);
        assert!(out.flags.is_empty());
    }

    #[test]
    fn floor_reached_keeps_last_and_flags() {
        let enc = LevelEncoder::new(|_| 5000);
        let out = size_cap(&enc, &px(), &settings()).unwrap();
        assert_eq!((out.bytes.len(), out.level), (5000, 25));
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(*enc.seen.borrow(), vec![35, 30, 25]);
    }

    #[test]
    fn never_goes_below_floor_when_step_overshoots() {
        let mut s = settings();
        s.level_step = 7; // 35 -> 28 -> 21 (< 25, not attempted)
        let enc = LevelEncoder::new(|_| 5000);
        let out = size_cap(&enc, &px(), &s).unwrap();
        assert_eq!(out.level, 28);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(*enc.seen.borrow(), vec![35, 28]);
    }

    #[test]
    fn start_at_or_below_floor_encodes_once() {
        let mut s = settings();
        s.avif_level = 25;
        let enc = LevelEncoder::new(|_| 5000);
        let out = size_cap(&enc, &px(), &s).unwrap();
        assert_eq!(out.level, 25);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(*enc.seen.borrow(), vec![25]);
    }

    #[test]
    fn zero_step_and_underflow_terminate() {
        let mut s = settings();
        s.level_step = 0;
        let enc = LevelEncoder::new(|_| 5000);
        let out = size_cap(&enc, &px(), &s).unwrap();
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(enc.seen.borrow().len(), 1);

        let mut s = settings();
        s.avif_level = 3;
        s.floor_level = 0;
        s.level_step = 5;
        let out = size_cap(&enc, &px(), &s).unwrap();
        assert_eq!(out.level, 3);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
    }

    #[test]
    fn encoder_failure_propagates() {
        let mut enc = LevelEncoder::new(|_| 5000);
        enc.fail_at = Some(30);
        let err = size_cap(&enc, &px(), &settings()).unwrap_err();
        assert!(matches!(err, PortError::EncodeFailed { step: "fake" }));
    }
}
