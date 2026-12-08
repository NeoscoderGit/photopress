//! `CompressSettings` / `PackSettings` shells with `Default` (D1, D8). Plain data, no env/globals.

use crate::error::DomainError;

/// Output codec selection (D1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputCodec {
    /// AVIF via libavif + libaom (default).
    Avif,
    /// WebP via libwebp (fallback, D6).
    Webp,
}

/// Output frame: the box a photo is fitted into (`raise-output-to-fhd` D1). The frame turns to
/// match the photo, so `long_px` bounds the photo's long side and `short_px` its short side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputFrame {
    /// Longest side of the frame in pixels.
    pub long_px: u32,
    /// Shortest side of the frame in pixels (at most `long_px`).
    pub short_px: u32,
}

impl OutputFrame {
    /// Smallest accepted `long_px`.
    pub const MIN_LONG_PX: u32 = 480;
    /// Largest accepted `long_px`.
    pub const MAX_LONG_PX: u32 = 2560;
    /// Smallest accepted `short_px`.
    pub const MIN_SHORT_PX: u32 = 360;

    /// Bounds check: `long_px` in `480..=2560`, `short_px` in `360..=long_px`.
    pub fn validate(&self) -> Result<(), DomainError> {
        if !(Self::MIN_LONG_PX..=Self::MAX_LONG_PX).contains(&self.long_px)
            || !(Self::MIN_SHORT_PX..=self.long_px).contains(&self.short_px)
        {
            return Err(DomainError::InvalidSettings { field: "frame" });
        }
        Ok(())
    }

    /// Fits a `width` x `height` photo into the frame: `scale = min(1, long/src_long,
    /// short/src_short)`, both sides scaled alike and rounded to the nearest pixel (at least 1).
    /// Never upscales; portrait and landscape give the same result turned. A zero side stays as is.
    pub fn fit(&self, width: u32, height: u32) -> (u32, u32) {
        if width == 0 || height == 0 {
            return (width, height);
        }
        let (src_long, src_short) = (width.max(height), width.min(height));
        let (long, short) = (u128::from(self.long_px), u128::from(self.short_px));
        let (sl, ss) = (u128::from(src_long), u128::from(src_short));
        if sl <= long && ss <= short {
            return (width, height);
        }
        // long/sl < short/ss  <=>  long*ss < short*sl : the binding side gives the scale.
        let (num, den) = if long * ss < short * sl {
            (long, sl)
        } else {
            (short, ss)
        };
        let scaled = |side: u128| -> u32 {
            let v = (2 * side * num + den) / (2 * den);
            u32::try_from(v.max(1)).unwrap_or(u32::MAX)
        };
        let (out_long, out_short) = (scaled(sl), scaled(ss));
        if width >= height {
            (out_long, out_short)
        } else {
            (out_short, out_long)
        }
    }
}

impl Default for OutputFrame {
    fn default() -> Self {
        Self {
            long_px: 1920,
            short_px: 1080,
        }
    }
}

/// Parameters of the byte-target policy (integer only; permille keeps results
/// device independent). Defaults pin design D1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetBytes {
    /// Byte budget of one photo.
    pub bytes: u32,
    /// Correction target as permille of `bytes` (970 = a corrective re-encode aims 3% under); the
    /// first full-size encode aims at the whole budget.
    pub safety_permille: u32,
    /// Prediction calibration as permille of the pixel-area ratio: predicted full-size bytes are
    /// `probe bytes * (full pixels / probe pixels) * calib_permille / 1000` (`fast-round-one` D3).
    pub calib_permille: u32,
    /// Low probe quality level.
    pub probe_lo: u8,
    /// High probe quality level (greater than `probe_lo`).
    pub probe_hi: u8,
    /// libaom speed of the discarded probe encodes.
    pub probe_speed: u8,
    /// The probes encode a `probe_grid` x `probe_grid` mosaic of full-resolution tiles cut from
    /// the fitted image (`fast-round-one` D3); the image itself when the mosaic would be more
    /// than half of it.
    pub probe_grid: u8,
    /// Width of one probe tile in pixels; its height is three quarters of it.
    pub probe_tile_px: u32,
    /// Highest quality level used: the budget is a ceiling, easy photos are not inflated.
    pub max_quality: u8,
    /// Lowest quality level before the resolution ladder is tried.
    pub min_quality: u8,
    /// Corrective re-encodes allowed after the first final encode.
    pub max_corrections: u8,
    /// Hard limit of encodes per photo, probes and ladder steps included.
    pub max_total_encodes: u8,
    /// Smaller long edges tried in order when the quality would fall below `min_quality`, as
    /// permille of the fitted long edge (900 = 90%). Strictly descending, each in `1..=999`.
    pub ladder_permille: Vec<u32>,
}

impl TargetBytes {
    /// Highest accepted quality level / probe level.
    pub const MAX_LEVEL: u8 = 100;
    /// Highest accepted `max_total_encodes`.
    pub const MAX_ENCODES: u8 = 10;
    /// Probes plus the final encode: the smallest usable `max_total_encodes`.
    pub const MIN_ENCODES: u8 = 3;
    /// Smallest accepted byte budget.
    pub const MIN_BYTES: u32 = 20_000;
    /// Largest accepted byte budget.
    pub const MAX_BYTES: u32 = 300_000;
    /// Largest accepted `probe_grid` (smallest is 1).
    pub const MAX_PROBE_GRID: u8 = 8;
    /// Smallest accepted `probe_tile_px`.
    pub const MIN_PROBE_TILE_PX: u32 = 32;
    /// Largest accepted `probe_tile_px`.
    pub const MAX_PROBE_TILE_PX: u32 = 256;

    /// `calib_permille` fitted on the 51 samples for a final and probe speed (laptop, 6x6 mosaic
    /// of 96x72 tiles, probes 40/48, median of full-size bytes over mosaic bytes times area ratio).
    pub const fn calib_for_speed(speed: u8) -> u32 {
        match speed {
            8 => 899,
            7 => 904,
            6 => 901,
            _ => 904,
        }
    }

    /// Height of one probe tile: three quarters of `probe_tile_px`, at least 1.
    pub fn probe_tile_h(&self) -> u32 {
        (self.probe_tile_px / 4 * 3).max(1)
    }

    fn validate(&self) -> Result<(), DomainError> {
        let bad = |field: &'static str| Err(DomainError::InvalidSettings { field });
        if !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&self.bytes) {
            return bad("rate_control.bytes");
        }
        if !(1..=1000).contains(&self.safety_permille) {
            return bad("rate_control.safety_permille");
        }
        if !(1..=4000).contains(&self.calib_permille) {
            return bad("rate_control.calib_permille");
        }
        if self.probe_lo >= self.probe_hi || self.probe_hi > Self::MAX_LEVEL {
            return bad("rate_control.probes");
        }
        if !(CompressSettings::MIN_SPEED..=CompressSettings::MAX_SPEED).contains(&self.probe_speed)
        {
            return bad("rate_control.probe_speed");
        }
        if !(1..=Self::MAX_PROBE_GRID).contains(&self.probe_grid) {
            return bad("rate_control.probe_grid");
        }
        if !(Self::MIN_PROBE_TILE_PX..=Self::MAX_PROBE_TILE_PX).contains(&self.probe_tile_px) {
            return bad("rate_control.probe_tile_px");
        }
        if self.min_quality > self.max_quality || self.max_quality > Self::MAX_LEVEL {
            return bad("rate_control.quality_range");
        }
        if !(Self::MIN_ENCODES..=Self::MAX_ENCODES).contains(&self.max_total_encodes) {
            return bad("rate_control.max_total_encodes");
        }
        let mut prev = 1000_u32;
        for &permille in &self.ladder_permille {
            if permille == 0 || permille >= prev {
                return bad("rate_control.ladder_permille");
            }
            prev = permille;
        }
        Ok(())
    }
}

impl Default for TargetBytes {
    fn default() -> Self {
        Self {
            bytes: 80_000,
            safety_permille: 970,
            calib_permille: Self::calib_for_speed(9),
            probe_lo: 40,
            probe_hi: 48,
            probe_speed: 9,
            probe_grid: 6,
            probe_tile_px: 96,
            max_quality: 60,
            min_quality: 8,
            max_corrections: 3,
            max_total_encodes: 6,
            ladder_permille: vec![900, 800, 750],
        }
    }
}

/// How the encoder level is chosen (design D1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateControl {
    /// Byte-target policy: two probes, one final encode, corrections only if over budget.
    TargetBytes(TargetBytes),
    /// Old behaviour for bench parity: encode at `CompressSettings::avif_level`, step down by
    /// `level_step` while over `size_cap_bytes`, never below `floor_level`.
    FixedLevel,
}

impl Default for RateControl {
    fn default() -> Self {
        Self::TargetBytes(TargetBytes::default())
    }
}

/// How a photo is split into layers (`add-layered-base-layers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerMode {
    /// One layer: the single-layer output of `photo-compression`.
    Off,
    /// One layered file split into a standalone base plus remainder (`Assembly::Split`).
    /// Measured +9.8% total and a ~9.7 KB base, so it is not the default (design D1, spike 1.5).
    Layered,
    /// Layer 0 is an independent thumbnail, layer 1 the complete file (`Assembly::Separate`).
    SeparateBase,
}

/// Compression knobs passed in by the caller; never read from env or globals (D1).
#[derive(Debug, Clone, PartialEq)]
pub struct CompressSettings {
    /// Frame the output is fitted into; never upscaled (`raise-output-to-fhd` D1).
    pub frame: OutputFrame,
    /// Codec to use for the main encode (D1).
    pub codec: OutputCodec,
    /// Rate control; `FixedLevel` uses `avif_level`, `size_cap_bytes`, `floor_level`, `level_step`.
    pub rate_control: RateControl,
    /// AVIF quality level (lower = higher quality, more bytes) passed to `level_to_quality` (D5).
    pub avif_level: u8,
    /// libaom speed preset 0-10; 9 meets the phone time budget (`fast-round-one` D2).
    pub avif_speed: u8,
    /// Encode thread count (D1).
    pub threads: u8,
    /// Maximum output bytes; re-encode loop steps down until this fits or floor is reached (D6).
    pub size_cap_bytes: u32,
    /// Minimum AVIF level; last encode at or above floor is kept even if over cap (D6).
    pub floor_level: u8,
    /// Level step for the size-cap retry loop (D6).
    pub level_step: u8,
    /// Encode chroma-less (4:0:0) for documents if the codec supports it (D3-footnote).
    pub document_grayscale: bool,
    /// Long edge of the JPEG preview in pixels (D7).
    pub preview_long_edge_px: u32,
    /// JPEG quality for the preview (D7).
    pub preview_quality: u8,
    /// Layer split; `SeparateBase` by default (spike 1.5).
    pub layering: LayerMode,
    /// AVIF quality of the base layer: the thumbnail under `SeparateBase` (38 keeps every
    /// sample under 4,000 B at 192 px), the base layer under `Layered`.
    pub base_level: u8,
    /// Long edge of the `SeparateBase` thumbnail in pixels; never upscaled.
    pub base_thumb_long_edge_px: u32,
}

impl CompressSettings {
    /// Settings for a device tier: the default frame, budget and RAM cap with the tier's encoder
    /// speed. Only quality (speed and its probe calibration) differs per tier.
    pub fn for_tier(tier: crate::governor::DeviceTier) -> Self {
        Self::default().with_speed(tier.start_speed())
    }

    /// The same settings at another encoder speed: the final encode, the probes and the
    /// thumbnail all use `speed`, and the probe calibration follows it.
    #[must_use]
    pub fn with_speed(mut self, speed: u8) -> Self {
        self.avif_speed = speed;
        if let RateControl::TargetBytes(t) = &mut self.rate_control {
            t.probe_speed = speed;
            t.calib_permille = TargetBytes::calib_for_speed(speed);
        }
        self
    }

    /// Highest accepted encode thread count (2 GB phones, one photo at a time; the phone time budget needs 4).
    pub const MAX_THREADS: u8 = 4;
    /// Slowest accepted `avif_speed` / `probe_speed`.
    pub const MIN_SPEED: u8 = 6;
    /// Fastest accepted `avif_speed` / `probe_speed` (libaom's all-intra clamp).
    pub const MAX_SPEED: u8 = 10;
    /// Highest accepted `base_level`.
    pub const MAX_BASE_LEVEL: u8 = 100;

    /// Range-checks the caller-supplied knobs: `threads` in `1..=MAX_THREADS` and the
    /// `frame` within its bounds (D4). Called at engine entry; the error blames the settings,
    /// never the photo. `threads` is the single source for the AVIF encoder's
    /// `maxThreads` (YUV conversion and encode), so it is enforced, not ignored.
    pub fn validate(&self) -> Result<(), DomainError> {
        if !(1..=Self::MAX_THREADS).contains(&self.threads) {
            return Err(DomainError::InvalidSettings { field: "threads" });
        }
        if !(Self::MIN_SPEED..=Self::MAX_SPEED).contains(&self.avif_speed) {
            return Err(DomainError::InvalidSettings {
                field: "avif_speed",
            });
        }
        self.frame.validate()?;
        if self.base_level > Self::MAX_BASE_LEVEL {
            return Err(DomainError::InvalidSettings {
                field: "base_level",
            });
        }
        if self.base_thumb_long_edge_px == 0 {
            return Err(DomainError::InvalidSettings {
                field: "base_thumb_long_edge_px",
            });
        }
        match &self.rate_control {
            RateControl::TargetBytes(t) => t.validate(),
            RateControl::FixedLevel => Ok(()),
        }
    }
}

impl Default for CompressSettings {
    fn default() -> Self {
        Self {
            frame: OutputFrame::default(),
            codec: OutputCodec::Avif,
            rate_control: RateControl::default(),
            avif_level: 35,
            avif_speed: 9,
            threads: 4,
            size_cap_bytes: 60_000,
            floor_level: 25,
            level_step: 5,
            document_grayscale: false,
            preview_long_edge_px: 320,
            preview_quality: 70,
            layering: LayerMode::SeparateBase,
            base_level: 38,
            base_thumb_long_edge_px: 192,
        }
    }
}

/// Pack-writing and reading knobs (PACK_FORMAT.md s7; every value is an assumption, not measured).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSettings {
    /// Chunk-index piece size in bytes (4096..=1_048_576).
    pub chunk_size: u32,
    /// Local offset from UTC in minutes, for the midnight `needs_seal` rule.
    pub utc_offset_minutes: i16,
    /// zstd level for the manifest.
    pub zstd_level: i32,
    /// Largest decompressed manifest.
    pub max_manifest_bytes: u32,
    /// Largest sealed pack or journal entry.
    pub max_pack_bytes: u64,
    /// Most records in one pack.
    pub max_records: u32,
    /// Most photos in one record.
    pub max_photos: u16,
    /// Most layers in one photo.
    pub max_layers: u8,
    /// Longest signed head.
    pub max_head_bytes: u32,
    /// Most head bytes a journal scan may keep in memory (bounds RAM on a hostile or huge journal).
    pub max_retained_head_bytes: u32,
    /// Most layer entries a pack reader keeps from verified heads while it waits for blobs.
    pub max_retained_layers: u32,
}

impl PackSettings {
    pub const MIN_CHUNK_SIZE: u32 = 4096;
    pub const MAX_CHUNK_SIZE: u32 = 1_048_576;
    /// Layers allowed per photo by the format (the head's `layers` array is 1..=8).
    pub const FORMAT_MAX_LAYERS: u8 = 8;

    /// Rejects out-of-range values (`InvalidSettings`); never reads the settings' values into errors.
    pub fn validate(&self) -> Result<(), DomainError> {
        let bad = |field: &'static str| Err(DomainError::InvalidSettings { field });
        if !(Self::MIN_CHUNK_SIZE..=Self::MAX_CHUNK_SIZE).contains(&self.chunk_size) {
            return bad("chunk_size");
        }
        if !(-1440..=1440).contains(&self.utc_offset_minutes) {
            return bad("utc_offset_minutes");
        }
        if !(1..=22).contains(&self.zstd_level) {
            return bad("zstd_level");
        }
        if self.max_manifest_bytes == 0 {
            return bad("max_manifest_bytes");
        }
        if self.max_pack_bytes == 0 {
            return bad("max_pack_bytes");
        }
        if self.max_records == 0 {
            return bad("max_records");
        }
        if self.max_photos == 0 || self.max_photos > 255 {
            return bad("max_photos");
        }
        if !(1..=Self::FORMAT_MAX_LAYERS).contains(&self.max_layers) {
            return bad("max_layers");
        }
        if self.max_head_bytes == 0 {
            return bad("max_head_bytes");
        }
        if self.max_retained_head_bytes == 0 {
            return bad("max_retained_head_bytes");
        }
        if self.max_retained_layers == 0 {
            return bad("max_retained_layers");
        }
        Ok(())
    }
}

impl Default for PackSettings {
    fn default() -> Self {
        Self {
            chunk_size: 32_768,
            utc_offset_minutes: 0,
            zstd_level: 3,
            max_manifest_bytes: 1_048_576,
            max_pack_bytes: 67_108_864,
            max_records: 4096,
            max_photos: 255,
            max_layers: 8,
            max_head_bytes: 16_384,
            max_retained_head_bytes: 4_194_304,
            max_retained_layers: 262_144,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    /// Pins the primary operating-point defaults from design D1 (1920x1080 frame/35/9/4/60000/25).
    #[test]
    fn compress_settings_default_pins_d1_primary() {
        let s = CompressSettings::default();
        assert_eq!(
            s.frame,
            OutputFrame {
                long_px: 1920,
                short_px: 1080
            }
        );
        assert_eq!(s.avif_level, 35);
        assert_eq!(s.avif_speed, 9);
        assert_eq!(s.threads, 4);
        assert_eq!(s.size_cap_bytes, 60_000);
        assert_eq!(s.floor_level, 25);
    }

    /// Pins the remaining defaults from design D1.
    #[test]
    fn compress_settings_default_pins_d1_remaining() {
        let s = CompressSettings::default();
        assert_eq!(s.codec, OutputCodec::Avif);
        assert_eq!(s.level_step, 5);
        assert!(!s.document_grayscale);
        assert_eq!(s.preview_long_edge_px, 320);
        assert_eq!(s.preview_quality, 70);
    }

    /// Pins the layering defaults (spike 1.5: separate 192 px thumbnail at level 38).
    #[test]
    fn compress_settings_default_pins_layering() {
        let s = CompressSettings::default();
        assert_eq!(s.layering, LayerMode::SeparateBase);
        assert_eq!(s.base_level, 38);
        assert_eq!(s.base_thumb_long_edge_px, 192);
    }

    #[test]
    fn validate_rejects_bad_layering_knobs() {
        assert!(with(|s| s.base_level = 100).is_ok());
        assert!(with(|s| s.layering = LayerMode::Off).is_ok());
        for (field, e) in [
            ("base_level", with(|s| s.base_level = 101)),
            (
                "base_thumb_long_edge_px",
                with(|s| s.base_thumb_long_edge_px = 0),
            ),
        ] {
            let err = e.unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidSettings);
            assert!(matches!(err, DomainError::InvalidSettings { field: f } if f == field));
        }
    }

    /// Verifies that `OutputCodec` variants are distinct and copy-able.
    #[test]
    fn output_codec_variants_are_distinct() {
        assert_ne!(OutputCodec::Avif, OutputCodec::Webp);
        let c = OutputCodec::Avif;
        let _d = c; // Copy
        assert_eq!(c, OutputCodec::Avif);
    }

    fn with(f: impl FnOnce(&mut CompressSettings)) -> Result<(), DomainError> {
        let mut s = CompressSettings::default();
        f(&mut s);
        s.validate()
    }

    #[test]
    fn validate_accepts_defaults_and_one_to_four_threads() {
        assert!(CompressSettings::default().validate().is_ok());
        for n in 1..=4 {
            assert!(with(|s| s.threads = n).is_ok(), "{n}");
        }
        assert_eq!(CompressSettings::MAX_THREADS, 4);
        let f = |long_px, short_px| {
            move |s: &mut CompressSettings| s.frame = OutputFrame { long_px, short_px }
        };
        assert!(with(f(480, 360)).is_ok());
        assert!(with(f(2560, 2560)).is_ok());
        assert!(with(f(1600, 1200)).is_ok());
    }

    #[test]
    fn validate_rejects_bad_threads_and_edge_as_settings_error() {
        for e in [
            with(|s| s.threads = 0),
            with(|s| s.threads = 5),
            with(|s| s.frame.long_px = 0),
            with(|s| s.frame.short_px = 0),
        ] {
            let err = e.unwrap_err();
            assert!(matches!(err, DomainError::InvalidSettings { .. }));
            assert_eq!(err.code(), ErrorCode::InvalidSettings);
            assert_ne!(err.code(), ErrorCode::CorruptImage);
        }
    }

    #[test]
    fn for_tier_changes_speed_and_calibration_only() {
        use crate::governor::DeviceTier;
        let d = CompressSettings::default();
        for tier in [DeviceTier::Low, DeviceTier::Mid, DeviceTier::High] {
            let s = CompressSettings::for_tier(tier);
            assert_eq!(s.avif_speed, tier.start_speed());
            let RateControl::TargetBytes(t) = &s.rate_control else {
                panic!("target bytes");
            };
            assert_eq!(t.probe_speed, s.avif_speed);
            assert_eq!(t.calib_permille, TargetBytes::calib_for_speed(s.avif_speed));
            assert!(s.validate().is_ok());
            let same = CompressSettings {
                avif_speed: d.avif_speed,
                rate_control: d.rate_control.clone(),
                ..s.clone()
            };
            assert_eq!(same, d, "frame, budget and the rest stay the default");
            assert_eq!(s.frame, d.frame);
        }
        assert_eq!(CompressSettings::for_tier(DeviceTier::Low), d);
    }

    #[test]
    fn rate_control_default_pins_target_bytes() {
        let s = CompressSettings::default();
        let t = TargetBytes::default();
        assert_eq!(s.rate_control, RateControl::TargetBytes(t.clone()));
        assert_eq!(
            (t.bytes, t.safety_permille, t.calib_permille),
            (80_000, 970, 904)
        );
        assert_eq!((t.probe_lo, t.probe_hi, t.probe_speed), (40, 48, 9));
        assert_eq!(
            (t.probe_grid, t.probe_tile_px, t.probe_tile_h()),
            (6, 96, 72)
        );
        assert_eq!((t.max_quality, t.min_quality), (60, 8));
        assert_eq!((t.max_corrections, t.max_total_encodes), (3, 6));
        assert_eq!(t.ladder_permille, vec![900, 800, 750]);
    }

    fn with_rc(f: impl FnOnce(&mut TargetBytes)) -> Result<(), DomainError> {
        with(|s| {
            let mut t = TargetBytes::default();
            f(&mut t);
            s.rate_control = RateControl::TargetBytes(t);
        })
    }

    #[test]
    fn validate_rate_control() {
        assert!(with(|s| s.rate_control = RateControl::FixedLevel).is_ok());
        assert!(with_rc(|_| {}).is_ok());
        assert!(with_rc(|t| t.ladder_permille.clear()).is_ok());
        assert!(with_rc(|t| t.bytes = 20_000).is_ok());
        assert!(with_rc(|t| t.bytes = 300_000).is_ok());
        assert!(with_rc(|t| t.max_quality = 100).is_ok());
        assert!(with_rc(|t| t.min_quality = 60).is_ok());
        for (grid, tile) in [(1, 32), (8, 256), (6, 96)] {
            assert!(with_rc(|t| (t.probe_grid, t.probe_tile_px) = (grid, tile)).is_ok());
        }
        let bad: [Result<(), DomainError>; 20] = [
            with_rc(|t| t.probe_grid = 0),
            with_rc(|t| t.probe_grid = 9),
            with_rc(|t| t.probe_tile_px = 31),
            with_rc(|t| t.probe_tile_px = 257),
            with_rc(|t| t.probe_speed = 11),
            with_rc(|t| t.probe_lo = 49),
            with_rc(|t| t.bytes = 19_999),
            with_rc(|t| t.bytes = 300_001),
            with_rc(|t| t.max_quality = 101),
            with_rc(|t| t.safety_permille = 0),
            with_rc(|t| t.calib_permille = 0),
            with_rc(|t| t.probe_hi = t.probe_lo),
            with_rc(|t| t.probe_hi = 101),
            with_rc(|t| t.min_quality = 61),
            with_rc(|t| t.max_total_encodes = 2),
            with_rc(|t| t.max_total_encodes = 11),
            with_rc(|t| t.ladder_permille = vec![800, 900]),
            with_rc(|t| t.ladder_permille = vec![900, 900]),
            with_rc(|t| t.ladder_permille = vec![0]),
            with_rc(|t| t.ladder_permille = vec![1000]),
        ];
        for e in bad {
            let err = e.unwrap_err();
            assert!(matches!(err, DomainError::InvalidSettings { .. }));
            assert_eq!(err.code(), ErrorCode::InvalidSettings);
        }
    }

    #[test]
    fn speed_bounds_are_six_to_ten() {
        for (speed, ok) in [(5, false), (6, true), (9, true), (10, true), (11, false)] {
            assert_eq!(with(|s| s.avif_speed = speed).is_ok(), ok, "avif {speed}");
            assert_eq!(
                with_rc(|t| t.probe_speed = speed).is_ok(),
                ok,
                "probe {speed}"
            );
        }
        assert!(matches!(
            with(|s| s.avif_speed = 5),
            Err(DomainError::InvalidSettings {
                field: "avif_speed"
            })
        ));
        assert!(matches!(
            with_rc(|t| t.probe_speed = 5),
            Err(DomainError::InvalidSettings {
                field: "rate_control.probe_speed"
            })
        ));
    }

    #[test]
    fn validate_frame_bounds() {
        let frame = |long_px, short_px| OutputFrame { long_px, short_px };
        for (f, ok) in [
            (frame(479, 360), false),
            (frame(480, 360), true),
            (frame(2560, 1440), true),
            (frame(2561, 1440), false),
            (frame(1920, 359), false),
            (frame(1920, 360), true),
            (frame(1920, 1920), true),
            (frame(1920, 1921), false),
            (frame(0, 0), false),
        ] {
            let r = with(|s| s.frame = f);
            assert_eq!(r.is_ok(), ok, "{f:?}");
            if let Err(e) = r {
                assert!(matches!(e, DomainError::InvalidSettings { field: "frame" }));
            }
        }
    }

    #[test]
    fn frame_default_is_fhd() {
        assert_eq!(
            OutputFrame::default(),
            OutputFrame {
                long_px: 1920,
                short_px: 1080
            }
        );
    }

    fn fit(w: u32, h: u32) -> (u32, u32) {
        OutputFrame::default().fit(w, h)
    }

    #[test]
    fn fit_spec_scenarios() {
        assert_eq!(fit(4000, 3000), (1440, 1080)); // 4:3
        assert_eq!(fit(3000, 4000), (1080, 1440)); // 3:4
        assert_eq!(fit(3840, 2160), (1920, 1080)); // 16:9
        assert_eq!(fit(2160, 3840), (1080, 1920));
        assert_eq!(fit(8000, 2000), (1920, 480)); // 4:1
        assert_eq!(fit(2000, 8000), (480, 1920));
    }

    #[test]
    fn fit_never_upscales() {
        assert_eq!(fit(800, 600), (800, 600));
        assert_eq!(fit(1920, 1080), (1920, 1080));
        assert_eq!(fit(1080, 1920), (1080, 1920));
        assert_eq!(fit(1, 1), (1, 1));
        assert_eq!(fit(1920, 1081), (1918, 1080));
        // fits the long side but not the short one
        assert_eq!(fit(1500, 1500), (1080, 1080));
    }

    #[test]
    fn fit_rounds_to_nearest_and_keeps_one_pixel() {
        // 4032x3024: short binds, 3024 -> 1080, long 4032*1080/3024 = 1440 exactly.
        assert_eq!(fit(4032, 3024), (1440, 1080));
        // 5000x3333: long = 5000*1080/3333 = 1620.16 -> 1620
        assert_eq!(fit(5000, 3333), (1620, 1080));
        // 3001x2000: long = 3001*1080/2000 = 1620.54 -> 1621
        assert_eq!(fit(3001, 2000), (1621, 1080));
        // very thin: short side rounds up to at least 1
        assert_eq!(fit(100_000, 1), (1920, 1));
        assert_eq!(fit(1, 100_000), (1, 1920));
        // huge sources do not overflow
        assert_eq!(fit(u32::MAX, u32::MAX), (1080, 1080));
        assert_eq!(fit(u32::MAX, 1), (1920, 1));
    }

    #[test]
    fn fit_custom_frame() {
        let f = OutputFrame {
            long_px: 1600,
            short_px: 1200,
        };
        assert_eq!(f.fit(4000, 3000), (1600, 1200));
        assert_eq!(f.fit(3000, 4000), (1200, 1600));
        assert_eq!(fit(0, 5), (0, 5));
    }

    #[test]
    fn pack_settings_default_pins_format_values() {
        let s = PackSettings::default();
        assert_eq!(s.chunk_size, 32_768);
        assert_eq!(s.utc_offset_minutes, 0);
        assert_eq!(s.zstd_level, 3);
        assert_eq!(s.max_manifest_bytes, 1_048_576);
        assert_eq!(s.max_pack_bytes, 67_108_864);
        assert_eq!(s.max_records, 4096);
        assert_eq!(s.max_photos, 255);
        assert_eq!(s.max_layers, 8);
        assert_eq!(s.max_head_bytes, 16_384);
        assert_eq!(s.max_retained_head_bytes, 4_194_304);
        assert_eq!(s.max_retained_layers, 262_144);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn pack_settings_validate_rejects_out_of_range() {
        let d = PackSettings::default;
        let cases: [(&str, PackSettings); 10] = [
            (
                "chunk_size",
                PackSettings {
                    chunk_size: 4095,
                    ..d()
                },
            ),
            (
                "chunk_size",
                PackSettings {
                    chunk_size: 1_048_577,
                    ..d()
                },
            ),
            (
                "utc_offset_minutes",
                PackSettings {
                    utc_offset_minutes: 1441,
                    ..d()
                },
            ),
            (
                "zstd_level",
                PackSettings {
                    zstd_level: 0,
                    ..d()
                },
            ),
            (
                "max_records",
                PackSettings {
                    max_records: 0,
                    ..d()
                },
            ),
            (
                "max_photos",
                PackSettings {
                    max_photos: 256,
                    ..d()
                },
            ),
            (
                "max_layers",
                PackSettings {
                    max_layers: 9,
                    ..d()
                },
            ),
            (
                "max_head_bytes",
                PackSettings {
                    max_head_bytes: 0,
                    ..d()
                },
            ),
            (
                "max_retained_head_bytes",
                PackSettings {
                    max_retained_head_bytes: 0,
                    ..d()
                },
            ),
            (
                "max_retained_layers",
                PackSettings {
                    max_retained_layers: 0,
                    ..d()
                },
            ),
        ];
        for (field, s) in cases {
            let e = s.validate().unwrap_err();
            assert_eq!(e.code(), ErrorCode::InvalidSettings);
            assert!(matches!(e, DomainError::InvalidSettings { field: f } if f == field));
        }
        let lo = PackSettings {
            chunk_size: 4096,
            ..d()
        };
        let hi = PackSettings {
            chunk_size: 1_048_576,
            ..d()
        };
        assert!(lo.validate().is_ok() && hi.validate().is_ok());
    }
}
