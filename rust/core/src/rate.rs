//! Rate control over a fake-able `Encoder`: the byte-target policy (design D2) and the
//! `FixedLevel` ladder behind one entry point. Never fails a photo for its size.

use std::borrow::Cow;
use std::fmt;

use crate::codec::{size_cap, SizeFlag};
use crate::ports::Encoder;
use crate::probe::mosaic;
use crate::ratemath::{ceil_i64, floor_i64, ln, u64_to_f64};
use photopress_domain::{CompressSettings, PixelBuf, PortError, RateControl, TargetBytes};

/// Lowest accepted probe slope (ln bytes per quality level), so a flat or inverted
/// probe pair cannot blow the prediction up.
const SLOPE_FLOOR: f64 = 0.02;
/// A correction that ends this close to `min_quality` is not worth the encodes the ladder needs.
const LADDER_MARGIN: i64 = 3;

/// What the policy kept. `pixels` is `Some` only when a smaller ladder edge was used
/// (the caller then replaces its buffer); `None` means the input buffer was encoded.
#[derive(Clone, PartialEq, Eq)]
pub struct RateOutcome {
    pub bytes: Vec<u8>,
    /// Quality level of the kept encode.
    pub level: u8,
    pub flags: Vec<SizeFlag>,
    /// Encodes run, discarded probes included.
    pub encodes: u8,
    pub pixels: Option<PixelBuf>,
}

// Manual Debug (privacy): byte length only.
impl fmt::Debug for RateOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateOutcome")
            .field("len", &self.bytes.len())
            .field("level", &self.level)
            .field("flags", &self.flags)
            .field("encodes", &self.encodes)
            .field("resized", &self.pixels.is_some())
            .finish()
    }
}

/// Borrowing adapter so the generic `size_cap` accepts `&E` for unsized `E`.
struct ByRef<'a, E: Encoder + ?Sized>(&'a E);

impl<E: Encoder + ?Sized> Encoder for ByRef<'_, E> {
    fn encode(&self, src: &PixelBuf, s: &CompressSettings) -> Result<Vec<u8>, PortError> {
        self.0.encode(src, s)
    }
}

/// Entry point: dispatches on `settings.rate_control`. `resize(src, edge)` produces a
/// smaller copy for the resolution ladder (only called by `TargetBytes`).
pub fn rate_control<E, R>(
    encoder: &E,
    src: &PixelBuf,
    settings: &CompressSettings,
    resize: R,
) -> Result<RateOutcome, PortError>
where
    E: Encoder + ?Sized,
    R: FnMut(&PixelBuf, u32) -> Result<PixelBuf, PortError>,
{
    match &settings.rate_control {
        RateControl::TargetBytes(t) => target_bytes(encoder, src, settings, t, resize),
        RateControl::FixedLevel => {
            let capped = size_cap(&ByRef(encoder), src, settings)?;
            Ok(RateOutcome {
                encodes: fixed_encodes(settings, capped.level),
                bytes: capped.bytes,
                level: capped.level,
                flags: capped.flags,
                pixels: None,
            })
        }
    }
}

/// Encodes the ladder ran: `(start - kept) / step + 1`.
fn fixed_encodes(s: &CompressSettings, kept: u8) -> u8 {
    let down = s.avif_level.saturating_sub(kept);
    down.checked_div(s.level_step)
        .unwrap_or(0)
        .saturating_add(1)
}

/// Quality predicted from two probe sizes: `lo + floor((ln(target) - ln b_lo_full) / slope)` with
/// `slope = max((ln b_hi - ln b_lo) / (hi - lo), SLOPE_FLOOR)`. `scale` turns probe bytes into
/// full-size bytes (pixel-area ratio times the calibration, or 1 when the probes encode the
/// image itself); the target is the whole budget, the safety margin applies to corrections.
/// Returns the prediction (unclamped, saturated to i64) and the slope.
fn predict(t: &TargetBytes, b_lo: usize, b_hi: usize, scale: f64) -> (i64, f64) {
    let size_ln = |b: usize| ln(u64_to_f64(u64::try_from(b.max(1)).unwrap_or(u64::MAX)));
    let (Some(l_lo), Some(l_hi), Some(l_scale)) = (size_ln(b_lo), size_ln(b_hi), ln(scale)) else {
        return (i64::from(t.max_quality), SLOPE_FLOOR);
    };
    let span = f64::from(t.probe_hi.saturating_sub(t.probe_lo).max(1));
    let slope = ((l_hi - l_lo) / span).max(SLOPE_FLOOR);
    let l_target = ln(u64_to_f64(u64::from(t.bytes).max(1))).unwrap_or(l_lo);
    let rise = floor_i64((l_target - l_lo - l_scale) / slope);
    (i64::from(t.probe_lo).saturating_add(rise), slope)
}

/// Bytes of a full-size encode per byte of probe encode: the pixel-area ratio times
/// `calib_permille / 1000`; exactly 1 when the probe is the image itself.
fn probe_scale(t: &TargetBytes, full: &PixelBuf, probe: &PixelBuf, own: bool) -> f64 {
    if own {
        return 1.0;
    }
    let px = |p: &PixelBuf| {
        u64_to_f64(
            u64::from(p.width)
                .saturating_mul(u64::from(p.height))
                .max(1),
        )
    };
    px(full) / px(probe) * u64_to_f64(u64::from(t.calib_permille)) / 1000.0
}

/// Quality drop for a final encode of `bytes` against the safety aim, at least 1.
fn correction_step(t: &TargetBytes, bytes: usize, slope: f64) -> i64 {
    let aim = u64::from(t.bytes).saturating_mul(u64::from(t.safety_permille)) / 1000;
    let ratio = u64_to_f64(u64::try_from(bytes).unwrap_or(u64::MAX)) / u64_to_f64(aim.max(1));
    ceil_i64(ln(ratio).unwrap_or(0.0) / slope).max(1)
}

/// True when `img` has over twice the pixels of the full mosaic: then a downscaled copy is a
/// cheaper probe than the image itself (a tiny or sliver image is cheap to probe as it is).
fn more_than_twice_the_mosaic(t: &TargetBytes, img: &PixelBuf) -> bool {
    let n = u64::from(t.probe_grid);
    let mosaic_px = n * n * u64::from(t.probe_tile_px) * u64::from(t.probe_tile_h());
    u64::from(img.width).saturating_mul(u64::from(img.height)) > mosaic_px.saturating_mul(2)
}

/// True when a correction at this edge is hopeless or would starve the ladder, so the next
/// smaller edge is tried at once (only when it exists and `MIN_ENCODES` encodes remain):
/// the corrected level would fall below `min_quality`, the bytes predicted at `min_quality`
/// still exceed the budget, or a correction that ends within `LADDER_MARGIN` levels of
/// `min_quality` would leave fewer than `MIN_ENCODES` for the ladder.
fn go_to_ladder(
    t: &TargetBytes,
    len: usize,
    q: u8,
    step: i64,
    slope: f64,
    remaining: u8,
    last_edge: bool,
) -> bool {
    if last_edge || remaining < TargetBytes::MIN_ENCODES {
        return false;
    }
    let min = i64::from(t.min_quality);
    let next = i64::from(q).saturating_sub(step);
    let size = |b: usize| u64_to_f64(u64::try_from(b.max(1)).unwrap_or(u64::MAX));
    // ln(len / budget) > slope * (q - min): even at min_quality the output stays over budget.
    let over_at_min = ln(size(len) / size(usize::try_from(t.bytes).unwrap_or(usize::MAX)))
        .is_some_and(|l| l > slope * f64::from(q.saturating_sub(t.min_quality)));
    next < min
        || over_at_min
        || (remaining.saturating_sub(1) < TargetBytes::MIN_ENCODES
            && next < min.saturating_add(LADDER_MARGIN))
}

/// Ladder edge: `permille` of the fitted long edge `top`, rounded to the nearest pixel, at least 1.
fn ladder_edge(top: u32, permille: u32) -> u32 {
    // On overflow fall back to `top`, which the caller drops (an edge must be below it).
    let v = u64::from(top)
        .checked_mul(u64::from(permille))
        .and_then(|n| n.checked_mul(2))
        .and_then(|n| n.checked_add(1000))
        .map_or(u64::from(top), |n| n / 2000);
    u32::try_from(v.max(1)).unwrap_or(u32::MAX)
}

fn clamp_level(q: i64, lo: u8, hi: u8) -> u8 {
    u8::try_from(q.clamp(i64::from(lo), i64::from(hi))).unwrap_or(hi)
}

/// Byte-target policy (design D2, `fast-round-one` D3-D4). Per resolution edge (the input first,
/// then the smaller ladder edges, only while the quality would fall below `min_quality`):
/// two discarded probe encodes of a small mosaic of the image predict the full-size bytes and
/// so the quality, one final encode at the prediction
/// clamped to `min_quality..=max_quality`, then up to `max_corrections` corrective
/// re-encodes while over `bytes`. At most `max_total_encodes` encodes in all (probes and
/// ladder steps included; a ladder step needs room for 2 probes + 1 final). Never fails
/// for size: when nothing fits, the smallest output kept is returned with `OverSizeCap`.
pub fn target_bytes<E, R>(
    encoder: &E,
    src: &PixelBuf,
    settings: &CompressSettings,
    t: &TargetBytes,
    mut resize: R,
) -> Result<RateOutcome, PortError>
where
    E: Encoder + ?Sized,
    R: FnMut(&PixelBuf, u32) -> Result<PixelBuf, PortError>,
{
    let budget = usize::try_from(t.bytes).unwrap_or(usize::MAX);
    let total = t.max_total_encodes.max(TargetBytes::MIN_ENCODES);
    let mut remaining = total;
    // `src` is already fitted to the frame, so its long edge is the fitted long edge.
    let top = src.width.max(src.height);
    // Rounded edges can repeat for tiny sources: keep each once, strictly below `top`.
    let mut ladder: Vec<u32> = t
        .ladder_permille
        .iter()
        .map(|&p| ladder_edge(top, p))
        .filter(|&e| e < top)
        .collect();
    ladder.dedup();
    let mut edges: Vec<Option<u32>> = vec![None];
    edges.extend(ladder.into_iter().map(Some));

    let encode = |pix: &PixelBuf, level: u8, speed: u8| {
        encoder.encode(
            pix,
            &CompressSettings {
                avif_level: level,
                avif_speed: speed,
                ..settings.clone()
            },
        )
    };

    // Smallest over-budget output so far and, when it came from a ladder edge, its pixels.
    let mut best: Option<(Vec<u8>, u8)> = None;
    let mut best_pixels: Option<PixelBuf> = None;

    for (i, edge) in edges.iter().enumerate() {
        let last = i + 1 == edges.len();
        if remaining < TargetBytes::MIN_ENCODES {
            break;
        }
        let cur: Cow<'_, PixelBuf> = match edge {
            None => Cow::Borrowed(src),
            Some(e) => Cow::Owned(resize(src, *e)?),
        };
        // Probe image: the mosaic; else a downscaled copy when the image has over twice the
        // mosaic's pixels (e.g. a very narrow panorama); else the image itself.
        let probe_long = u32::from(t.probe_grid).saturating_mul(t.probe_tile_px);
        let tile = match mosaic(&cur, t.probe_grid, t.probe_tile_px, t.probe_tile_h()) {
            Some(m) => Some(m),
            None if probe_long > 0 && more_than_twice_the_mosaic(t, &cur) => {
                Some(resize(&cur, probe_long)?)
            }
            None => None,
        };
        let probe_img: &PixelBuf = tile.as_ref().unwrap_or(&cur);
        let b_lo = encode(probe_img, t.probe_lo, t.probe_speed)?.len();
        let b_hi = encode(probe_img, t.probe_hi, t.probe_speed)?.len();
        remaining -= 2;
        let scale = probe_scale(t, &cur, probe_img, tile.is_none());
        let (q_pred, slope) = predict(t, b_lo, b_hi, scale);
        if q_pred < i64::from(t.min_quality) && !last && remaining >= TargetBytes::MIN_ENCODES {
            continue; // too soft at this edge: try the next smaller one
        }
        let mut q = clamp_level(q_pred, t.min_quality, t.max_quality);
        let mut corrections = 0_u8;
        let mut from_here = false;
        loop {
            let bytes = encode(&cur, q, settings.avif_speed)?;
            remaining -= 1;
            if bytes.len() <= budget {
                return Ok(RateOutcome {
                    bytes,
                    level: q,
                    flags: Vec::new(),
                    encodes: total - remaining,
                    pixels: match cur {
                        Cow::Owned(p) => Some(p),
                        Cow::Borrowed(_) => None,
                    },
                });
            }
            let len = bytes.len();
            if best.as_ref().is_none_or(|(b, _)| len < b.len()) {
                best = Some((bytes, q));
                from_here = true;
            }
            if corrections >= t.max_corrections || q <= t.min_quality || remaining == 0 {
                break;
            }
            let step = correction_step(t, len, slope);
            if go_to_ladder(t, len, q, step, slope, remaining, last) {
                break;
            }
            q = clamp_level(
                i64::from(q).saturating_sub(step),
                t.min_quality,
                t.max_quality,
            );
            corrections += 1;
        }
        if from_here {
            best_pixels = match cur {
                Cow::Owned(p) => Some(p),
                Cow::Borrowed(_) => None,
            };
        }
    }
    let (bytes, level) = best.ok_or(PortError::EncodeFailed {
        step: "rate_budget",
    })?;
    Ok(RateOutcome {
        bytes,
        level,
        flags: vec![SizeFlag::OverSizeCap],
        encodes: total - remaining,
        pixels: best_pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Fake encoder: size = `a * exp(-slope * q)` per edge scale, records every call.
    /// `len_for(edge, level)`; edge is the long edge of the buffer encoded.
    struct Fake {
        len_for: fn(u32, u8, u8) -> usize,
        calls: RefCell<Vec<(u32, u8, u8)>>, // (edge, level, speed)
    }

    impl Fake {
        fn new(len_for: fn(u32, u8, u8) -> usize) -> Self {
            Self {
                len_for,
                calls: RefCell::new(Vec::new()),
            }
        }
        fn levels(&self) -> Vec<u8> {
            self.calls.borrow().iter().map(|c| c.1).collect()
        }
    }

    impl Encoder for Fake {
        fn encode(&self, src: &PixelBuf, s: &CompressSettings) -> Result<Vec<u8>, PortError> {
            let edge = src.width.max(src.height);
            self.calls
                .borrow_mut()
                .push((edge, s.avif_level, s.avif_speed));
            Ok(vec![0u8; (self.len_for)(edge, s.avif_level, s.avif_speed)])
        }
    }

    fn px(w: u32) -> PixelBuf {
        PixelBuf::rgb8(w, 1, vec![0; usize::try_from(w).unwrap_or(0)])
    }

    fn rs(p: &PixelBuf, e: u32) -> Result<PixelBuf, PortError> {
        Ok(px(e.min(p.width)))
    }

    /// Defaults with the old speeds (final 6, probes 8) so a fake can tell probes from finals;
    /// the probes encode the 1-row test images themselves (no mosaic fits, scale 1).
    fn base() -> CompressSettings {
        CompressSettings {
            avif_speed: 6,
            rate_control: RateControl::TargetBytes(TargetBytes {
                probe_speed: 8,
                ..TargetBytes::default()
            }),
            ..CompressSettings::default()
        }
    }

    fn run(f: &Fake) -> RateOutcome {
        rate_control(f, &px(1440), &base(), rs).unwrap()
    }

    /// Exponential curve: 80,000 B at q 35 scaled by `k/100`, factor e^0.1 per level.
    fn curve(k: u32, level: u8) -> usize {
        let v = f64::from(k) * 800.0 * (0.1 * (f64::from(level) - 35.0)).exp();
        usize::try_from(floor_i64(v)).unwrap_or(0)
    }

    #[test]
    fn maxima_inputs_saturate_instead_of_wrapping() {
        let t = TargetBytes {
            bytes: u32::MAX,
            safety_permille: u32::MAX,
            calib_permille: u32::MAX,
            ..TargetBytes::default()
        };
        // Wrapped math would give a tiny numerator and a hugely negative rise.
        let (q, slope) = predict(&t, 1_000, 2_000, 1.0);
        assert!(slope.is_finite() && q >= i64::from(t.probe_lo));
        assert!(correction_step(&t, usize::MAX, slope) >= 1);
        assert!(correction_step(&t, 1, slope) >= 1);
    }

    #[test]
    fn fits_first_time_is_three_encodes() {
        // the probes aim at the whole budget and the curve is 10% under it: the final fits.
        let f = Fake::new(|_, q, _| curve(90, q));
        let out = run(&f);
        assert_eq!(f.calls.borrow().len(), 3);
        assert_eq!(out.encodes, 3);
        assert!(out.flags.is_empty());
        assert!(out.bytes.len() <= 80_000);
        assert_eq!(f.levels()[..2], [40, 48]);
        let speeds: Vec<u8> = f.calls.borrow().iter().map(|c| c.2).collect();
        assert_eq!(speeds, vec![8, 8, 6]);
        assert!(out.pixels.is_none());
    }

    #[test]
    fn prediction_math_matches_the_formula() {
        // slope 0.1/level exactly: ln(80000) - ln(b40) over 0.1 => q = 40 + floor(...)
        let f = Fake::new(|_, q, _| curve(100, q));
        run(&f);
        let b40 = curve(100, 40);
        let expect =
            40.0 + ((80_000.0_f64).ln() - (f64::from(u32::try_from(b40).unwrap_or(0))).ln()) / 0.1;
        let want = u8::try_from(floor_i64(expect)).unwrap_or(0).min(60);
        assert_eq!(f.levels()[2], want);
    }

    #[test]
    fn easy_photo_is_clamped_to_max_quality_not_inflated() {
        let f = Fake::new(|_, q, _| curve(1, q)); // 800 B at q35
        let out = run(&f);
        assert_eq!(out.level, 60);
        assert_eq!(f.levels(), vec![40, 48, 60]);
        assert!(out.bytes.len() < 80_000);
    }

    #[test]
    fn flat_probes_hit_the_slope_floor_without_panic() {
        let f = Fake::new(|_, _, _| 20_000);
        let out = run(&f);
        assert_eq!(out.level, 60);
        assert_eq!(out.encodes, 3);
    }

    #[test]
    fn over_budget_triggers_correction_by_formula() {
        // Final encode lands over: the probes (speed 8) read cheap but the final (speed 6) is 4x larger.
        fn len(_: u32, q: u8, sp: u8) -> usize {
            if sp == 6 {
                curve(30, q) * 4
            } else {
                curve(30, q)
            }
        }
        let f = Fake::new(len);
        let out = run(&f);
        assert!(out.encodes > 3 && out.encodes <= 6);
        assert!(out.bytes.len() <= 80_000);
        let lv = f.levels();
        let first_final = lv[2];
        assert!(first_final > 40);
        // second final is lower by ceil(ln(B/(80000*0.97))/slope), at least 1
        assert!(lv[3] < first_final);
        // exact step: ceil(ln(B / (bytes * 0.97)) / slope), the slope read off the two probes
        let t = TargetBytes::default();
        let (_, slope) = predict(&t, curve(30, 40), curve(30, 48), 1.0);
        let over = f64::from(u32::try_from(curve(30, first_final) * 4).unwrap_or(u32::MAX));
        let aim = f64::from(t.bytes) * f64::from(t.safety_permille) / 1000.0;
        let step = ceil_i64((over / aim).ln() / slope).max(1);
        assert_eq!(correction_step(&t, curve(30, first_final) * 4, slope), step);
        assert_eq!(i64::from(first_final) - i64::from(lv[3]), step);
    }

    /// Settings with `max_total_encodes` set (the default frame ladder 900/800/750).
    fn with_encodes(n: u8) -> CompressSettings {
        let mut s = base();
        if let RateControl::TargetBytes(t) = &mut s.rate_control {
            t.max_total_encodes = n;
        }
        s
    }

    /// Predicted quality below 8 at every edge and every output over budget.
    fn hopeless(e: u32, q: u8, _: u8) -> usize {
        curve(100_000, q) + usize::try_from(e).unwrap_or(0)
    }

    #[test]
    fn impossible_budget_enters_the_ladder_and_flags_at_the_last_edge_tried() {
        // default 6 encodes: 2 probes at 1440, 2 probes + the final at 1296, then none left
        let f = Fake::new(hopeless);
        let out = rate_control(&f, &px(1440), &base(), rs).unwrap();
        let edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        assert_eq!(edges, vec![1440, 1440, 1296, 1296, 1296]);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(out.pixels.map(|p| p.width), Some(1296));
    }

    #[test]
    fn larger_encode_limit_reaches_the_80_and_75_percent_steps() {
        let f = Fake::new(hopeless);
        let out = rate_control(&f, &px(1440), &with_encodes(10), rs).unwrap();
        let mut edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        edges.dedup();
        assert_eq!(edges, vec![1440, 1296, 1152, 1080]);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert_eq!(out.pixels.map(|p| p.width), Some(1080));
    }

    #[test]
    fn tiny_edges_do_not_repeat_and_stay_below_the_top() {
        // 5 px: 900 -> 5 (not below), 800 -> 4, 750 -> 4 (repeat)
        let f = Fake::new(|_, _, _| 90_000);
        rate_control(&f, &px(5), &with_encodes(10), rs).unwrap();
        let mut edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        edges.dedup();
        assert_eq!(edges, vec![5, 4]);
    }

    #[test]
    fn encode_count_never_exceeds_six_and_never_fails() {
        let f = Fake::new(|_, _, _| 90_000);
        let out = run(&f);
        assert!(out.encodes <= 6);
        assert!(f.calls.borrow().len() <= 6);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert!(!out.bytes.is_empty());
    }

    #[test]
    fn correction_budget_is_three() {
        // cheap probes (speed 8) predict a high quality, every final (speed 6) is huge
        let f = Fake::new(|_, q, sp| if sp == 8 { curve(100, q) } else { 90_000 });
        let out = run(&f);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        // 2 probes, 1 final + 3 corrections = 6 (min_quality not reached with step >= 1)
        assert_eq!(f.calls.borrow().len(), 6);
    }

    #[test]
    fn low_quality_prediction_climbs_the_ladder() {
        // 1440: huge (q* < 8); 1296 (90%) and below: fits comfortably.
        fn len(e: u32, q: u8, _: u8) -> usize {
            if e > 1296 {
                curve(9000, q)
            } else {
                curve(60, q)
            }
        }
        let f = Fake::new(len);
        let out = run(&f);
        assert!(out.flags.is_empty());
        assert!(out.bytes.len() <= 80_000);
        let px_out = out.pixels.expect("ladder edge used");
        assert_eq!(px_out.width, 1296);
        // 2 probes at 1440, 2 probes + final at 1296
        assert_eq!(out.encodes, 5);
    }

    #[test]
    fn fallback_not_needed_when_prediction_is_eight_or_more() {
        let f = Fake::new(|_, q, _| curve(100, q));
        let out = run(&f);
        assert!(out.pixels.is_none());
        assert!(f.calls.borrow().iter().all(|c| c.0 == 1440));
    }

    #[test]
    fn impossible_budget_flags_only_after_the_ladder_is_exhausted() {
        // every edge always 90 KB: ladder uses the encode budget, result flagged, success.
        let f = Fake::new(|_, _, _| 90_000);
        let out = run(&f);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        assert!(out.encodes <= 6);
    }

    #[test]
    fn hopeless_photo_walks_the_ladder_within_six_encodes() {
        // q* < 8 everywhere (huge, flat-ish): 1440 probes, 1296 probes+final+correction.
        let f = Fake::new(|e, q, _| curve(100_000, q) + usize::try_from(e).unwrap_or(0));
        let out = run(&f);
        assert!(f.calls.borrow().len() <= 6);
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
        let used = f.calls.borrow().iter().map(|c| c.0).collect::<Vec<_>>();
        assert!(used.contains(&1296));
        assert_eq!(out.level, 8);
    }

    #[test]
    fn ladder_edges_scale_with_the_fitted_long_edge() {
        let f = Fake::new(|_, _, _| 90_000);
        let out = rate_control(&f, &px(1000), &base(), rs).unwrap();
        // ladder edges follow the fitted long edge: 900, 800, 750 for 1000 px
        let edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        assert!(edges.iter().all(|&e| [1000, 900, 800, 750].contains(&e)));
        assert!(out.encodes <= 6);
    }

    #[test]
    fn ladder_edge_is_permille_of_long_edge_rounded() {
        assert_eq!(ladder_edge(1440, 900), 1296);
        assert_eq!(ladder_edge(1440, 800), 1152);
        assert_eq!(ladder_edge(1440, 750), 1080);
        assert_eq!(ladder_edge(1919, 900), 1727); // 1727.1
        assert_eq!(ladder_edge(1, 1), 1);
        assert_eq!(ladder_edge(u32::MAX, 999), 4_290_672_328);
    }

    #[test]
    fn encoder_error_propagates() {
        struct Bad;
        impl Encoder for Bad {
            fn encode(&self, _: &PixelBuf, _: &CompressSettings) -> Result<Vec<u8>, PortError> {
                Err(PortError::EncodeFailed { step: "fake" })
            }
        }
        let err = rate_control(&Bad, &px(1440), &base(), rs).unwrap_err();
        assert!(matches!(err, PortError::EncodeFailed { step: "fake" }));
    }

    #[test]
    fn results_are_deterministic_across_runs() {
        let a = run(&Fake::new(|_, q, _| curve(140, q)));
        let b = run(&Fake::new(|_, q, _| curve(140, q)));
        assert_eq!(a, b);
    }

    #[test]
    fn fixed_level_keeps_the_old_ladder() {
        let s = CompressSettings {
            rate_control: RateControl::FixedLevel,
            size_cap_bytes: 1000,
            ..base()
        };
        let f = Fake::new(|_, q, _| if q >= 35 { 1500 } else { 800 });
        let out = rate_control(&f, &px(10), &s, rs).unwrap();
        assert_eq!((out.bytes.len(), out.level, out.encodes), (800, 30, 2));
        assert_eq!(f.levels(), vec![35, 30]);
        assert!(out.flags.is_empty() && out.pixels.is_none());
    }

    #[test]
    fn fixed_level_over_cap_at_floor_is_flagged_not_failed() {
        let s = CompressSettings {
            rate_control: RateControl::FixedLevel,
            size_cap_bytes: 1000,
            ..base()
        };
        let f = Fake::new(|_, _, _| 5000);
        let out = rate_control(&f, &px(10), &s, rs).unwrap();
        assert_eq!((out.level, out.encodes), (25, 3));
        assert_eq!(out.flags, vec![SizeFlag::OverSizeCap]);
    }

    /// A 1440x1080 image, large enough for the default 6x6 mosaic of 96x72 tiles (576x432).
    fn big() -> PixelBuf {
        PixelBuf::rgb8(1440, 1080, vec![0; 1440 * 1080 * 3])
    }

    /// Bytes proportional to the pixel area of the buffer (long edge squared, 4:3), so a
    /// mosaic reads as `(576/1440)^2` of the full image: `calib_permille` 1000 is then exact.
    fn by_area(edge: u32, level: u8, _: u8) -> usize {
        let e = u64::from(edge);
        let v = u64::try_from(curve(100, level)).unwrap_or(0) * e * e / (1440 * 1440);
        usize::try_from(v).unwrap_or(0)
    }

    fn calibrated(permille: u32) -> CompressSettings {
        let mut s = base();
        if let RateControl::TargetBytes(t) = &mut s.rate_control {
            t.calib_permille = permille;
        }
        s
    }

    #[test]
    fn probes_run_on_the_mosaic_and_the_final_on_the_full_image() {
        let f = Fake::new(by_area);
        let out = rate_control(&f, &big(), &calibrated(1000), rs).unwrap();
        let edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        assert_eq!(edges, vec![576, 576, 1440]);
        assert_eq!(f.levels()[..2], [40, 48]);
        assert_eq!((out.encodes, out.flags.is_empty()), (3, true));
        assert!(out.bytes.len() <= 80_000 && out.bytes.len() > 70_000);
        assert!(out.pixels.is_none());
    }

    #[test]
    fn small_image_is_probed_as_itself_without_a_mosaic() {
        // 400x300: a 576x432 mosaic is more than half of it, so no copy is made.
        let src = PixelBuf::rgb8(400, 300, vec![0; 400 * 300 * 3]);
        let f = Fake::new(|_, q, _| curve(90, q));
        rate_control(&f, &src, &base(), rs).unwrap();
        assert!(f.calls.borrow().iter().all(|c| c.0 == 400));
    }

    #[test]
    fn correction_uses_the_actual_full_size_bytes_and_the_probe_slope() {
        // calib 700 under-predicts the full size by 30%: the first full-size encode is over.
        let f = Fake::new(by_area);
        let out = rate_control(&f, &big(), &calibrated(700), rs).unwrap();
        let edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        assert_eq!(edges, vec![576, 576, 1440, 1440]);
        assert_eq!(out.encodes, 4);
        assert!(out.bytes.len() <= 80_000 && out.flags.is_empty());
        let lv = f.levels();
        let t = TargetBytes::default();
        let (_, slope) = predict(&t, by_area(576, 40, 8), by_area(576, 48, 8), 1.0);
        let over = by_area(1440, lv[2], 6);
        assert!(over > 80_000);
        assert_eq!(
            i64::from(lv[2]) - i64::from(lv[3]),
            correction_step(&t, over, slope)
        );
    }

    #[test]
    fn scale_is_area_ratio_times_calibration_and_one_for_the_image_itself() {
        let t = TargetBytes::default();
        let (full, tile) = (big(), PixelBuf::rgb8(576, 432, vec![0; 576 * 432 * 3]));
        assert_eq!(probe_scale(&t, &full, &tile, true), 1.0);
        let s = probe_scale(&t, &full, &tile, false);
        assert!((s - 6.25 * 0.904).abs() < 1e-9, "{s}");
    }

    /// Zero image scaled to `edge` on the long edge, aspect kept (a real resizer stand-in).
    fn rs_real(p: &PixelBuf, edge: u32) -> Result<PixelBuf, PortError> {
        let long = u64::from(p.width.max(p.height)).max(1);
        let side =
            |v: u32| u32::try_from((u64::from(v) * u64::from(edge) / long).max(1)).unwrap_or(1);
        let (w, h) = (side(p.width), side(p.height));
        Ok(PixelBuf::rgb8(
            w,
            h,
            vec![0; usize::try_from(w * h * 3).unwrap_or(0)],
        ))
    }

    #[test]
    fn hopeless_correction_goes_to_the_ladder_instead_of_spending_encodes_at_full_size() {
        // Mosaic predicts q14 (probe slope 0.05); full size at q14 is 120 KB and the correction
        // would land below min_quality: the ladder (1296 px) must run and fit, not OverSizeCap.
        fn len(edge: u32, q: u8, _: u8) -> usize {
            let b40 = 51_900.0_f64;
            match edge {
                576 => usize::try_from(floor_i64(b40 * (0.05 * (f64::from(q) - 40.0)).exp()))
                    .unwrap_or(0),
                1440 => match q {
                    14 => 120_000,
                    9 => 85_000,
                    8 => 82_000,
                    _ => 200_000,
                },
                _ => 70_000,
            }
        }
        let f = Fake::new(len);
        let out = rate_control(&f, &big(), &base(), rs_real).unwrap();
        let edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        assert_eq!(edges, vec![576, 576, 1440, 576, 576, 1296]);
        assert_eq!(f.levels()[2], 14);
        assert!(out.flags.is_empty() && out.bytes.len() <= 80_000);
        assert_eq!(out.pixels.map(|p| p.width), Some(1296));
        assert_eq!(out.encodes, 6);
    }

    #[test]
    fn ladder_decision_follows_the_three_rules() {
        let t = TargetBytes::default();
        // next level (q 20 - step 15 = 5) below min_quality 8
        assert!(go_to_ladder(&t, 120_000, 20, 15, 0.1, 3, false));
        // 100 KB at q 12, slope 0.02: even at q 8 it stays over 80 KB
        assert!(go_to_ladder(&t, 100_000, 12, 2, 0.02, 3, false));
        // ends near min_quality and fewer than 3 encodes would remain
        assert!(go_to_ladder(&t, 90_000, 14, 4, 0.1, 3, false));
        // plenty of room: an ordinary correction goes on
        assert!(!go_to_ladder(&t, 85_000, 40, 1, 0.07, 3, false));
        assert!(!go_to_ladder(&t, 85_000, 14, 4, 0.1, 5, false));
        // last edge or no room for a ladder step: never
        assert!(!go_to_ladder(&t, 120_000, 20, 15, 0.1, 3, true));
        assert!(!go_to_ladder(&t, 120_000, 20, 15, 0.1, 2, false));
    }

    #[test]
    fn tiny_and_very_narrow_images_run_to_a_result() {
        for (w, h) in [
            (1_u32, 1_u32),
            (1, 1920),
            (1920, 1),
            (1, 2),
            (3, 5),
            (1920, 260),
        ] {
            let src = PixelBuf::rgb8(w, h, vec![0; usize::try_from(w * h * 3).unwrap_or(0)]);
            let f = Fake::new(|e, q, _| curve(90, q) + usize::try_from(e).unwrap_or(0));
            let out = rate_control(&f, &src, &base(), rs_real).unwrap();
            assert!(out.encodes <= 6 && !out.bytes.is_empty(), "{w}x{h}");
            assert!(f.calls.borrow().len() <= 6, "{w}x{h}");
        }
    }

    #[test]
    fn narrow_image_probes_a_downscaled_copy_not_the_full_image() {
        // 6000x100 has no room for tiles but many pixels: the probes get the 576 px copy.
        let src = PixelBuf::rgb8(6000, 100, vec![0; 6000 * 100 * 3]);
        let f = Fake::new(|_, _, _| 100);
        rate_control(&f, &src, &base(), rs_real).unwrap();
        let edges: Vec<u32> = f.calls.borrow().iter().map(|c| c.0).collect();
        assert_eq!(edges.get(..3), Some(&[576, 576, 6000][..]));
    }
}
