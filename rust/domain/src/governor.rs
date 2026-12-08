//! Device tier and speed governor (`fast-round-one` D9-D10). Pure and deterministic: no clock,
//! no IO; the host feeds in the measured engine time of each photo.

use crate::error::DomainError;

/// Fastest and slowest libaom speed the engine uses for a final encode.
pub const FASTEST_SPEED: u8 = 9;
pub const SLOWEST_SPEED: u8 = 6;

const GIB: u64 = 1 << 30;
/// Reported RAM at or below this is `Low`. Android reports less than the nominal size, so the
/// thresholds sit half a GiB above 2 and 4 GB.
const LOW_MAX_BYTES: u64 = 5 * GIB / 2;
const MID_MAX_BYTES: u64 = 9 * GIB / 2;
/// Reported RAM above this (1 TiB) is not believed.
const MAX_PLAUSIBLE_BYTES: u64 = 1 << 40;

/// Device class by total RAM. Tiers change encoder quality (speed) only; frame, byte budget and
/// RAM cap are the same for every tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTier {
    Low,
    Mid,
    High,
}

impl DeviceTier {
    /// Reported total RAM: at most 2.5 GiB is `Low`, at most 4.5 GiB `Mid`, otherwise `High`.
    pub const fn from_total_ram_bytes(bytes: u64) -> Self {
        if bytes <= LOW_MAX_BYTES {
            Self::Low
        } else if bytes <= MID_MAX_BYTES {
            Self::Mid
        } else {
            Self::High
        }
    }

    /// Tier for a detection result: `Low` (the safe choice) when RAM is unknown, zero or implausible.
    pub const fn detect(total_ram_bytes: Option<u64>) -> Self {
        match total_ram_bytes {
            Some(b) if b > 0 && b <= MAX_PLAUSIBLE_BYTES => Self::from_total_ram_bytes(b),
            _ => Self::Low,
        }
    }

    /// Speed the governor starts at.
    pub const fn start_speed(self) -> u8 {
        match self {
            Self::Low => 9,
            Self::Mid => 8,
            Self::High => 7,
        }
    }
}

/// Governor thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GovernorConfig {
    /// A photo slower than this (engine ms) makes the next one a step faster.
    pub slow_ms: u32,
    /// A photo faster than this counts toward recovering a step.
    pub fast_ms: u32,
    /// Consecutive fast photos needed to go one step back toward the start speed.
    pub recover_after: u8,
}

impl GovernorConfig {
    /// Largest accepted `slow_ms`.
    pub const MAX_MS: u32 = 600_000;
    /// Largest accepted `recover_after`.
    pub const MAX_RECOVER: u8 = 100;

    /// `0 < fast_ms < slow_ms <= MAX_MS` and `recover_after` in `1..=MAX_RECOVER`.
    pub fn validate(&self) -> Result<(), DomainError> {
        let bad = |field: &'static str| Err(DomainError::InvalidSettings { field });
        if self.fast_ms == 0 || self.fast_ms >= self.slow_ms {
            return bad("governor.fast_ms");
        }
        if self.slow_ms > Self::MAX_MS {
            return bad("governor.slow_ms");
        }
        if !(1..=Self::MAX_RECOVER).contains(&self.recover_after) {
            return bad("governor.recover_after");
        }
        Ok(())
    }
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            slow_ms: 2000,
            fast_ms: 1200,
            recover_after: 3,
        }
    }
}

/// Picks the encoder speed per photo. Starts at the tier speed; one step faster (capped at
/// `FASTEST_SPEED`) after a slow photo, and that slow speed is barred for the rest of the session
/// (no oscillation); one step back toward the start after `recover_after` consecutive fast
/// photos, never below the start or a barred speed. The speed always stays in `6..=9`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeedGovernor {
    cfg: GovernorConfig,
    start: u8,
    /// Lowest speed recovery may reach: the start, raised above every speed that was too slow.
    floor: u8,
    speed: u8,
    fast_streak: u8,
}

impl SpeedGovernor {
    /// `start` is clamped into `SLOWEST_SPEED..=FASTEST_SPEED`; `cfg` must validate.
    pub fn new(start: u8, cfg: GovernorConfig) -> Result<Self, DomainError> {
        cfg.validate()?;
        let start = start.clamp(SLOWEST_SPEED, FASTEST_SPEED);
        Ok(Self {
            cfg,
            start,
            floor: start,
            speed: start,
            fast_streak: 0,
        })
    }

    /// Governor for a tier with the default thresholds.
    pub fn for_tier(tier: DeviceTier) -> Self {
        Self {
            cfg: GovernorConfig::default(),
            start: tier.start_speed(),
            floor: tier.start_speed(),
            speed: tier.start_speed(),
            fast_streak: 0,
        }
    }

    /// Speed for the next photo.
    pub const fn speed(&self) -> u8 {
        self.speed
    }

    /// Feeds the engine time of the photo just done.
    pub fn record(&mut self, engine_ms: u64) {
        if engine_ms > u64::from(self.cfg.slow_ms) {
            self.speed = self.speed.saturating_add(1).min(FASTEST_SPEED);
            self.floor = self.floor.max(self.speed);
            self.fast_streak = 0;
        } else if engine_ms < u64::from(self.cfg.fast_ms) {
            self.fast_streak = self.fast_streak.saturating_add(1);
            if self.fast_streak >= self.cfg.recover_after && self.speed > self.floor.max(self.start)
            {
                self.speed -= 1;
                self.fast_streak = 0;
            }
        } else {
            self.fast_streak = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    #[test]
    fn tier_boundaries() {
        let t = DeviceTier::from_total_ram_bytes;
        assert_eq!(t(0), DeviceTier::Low);
        assert_eq!(t(2 * G), DeviceTier::Low);
        assert_eq!(t(5 * G / 2), DeviceTier::Low);
        assert_eq!(t(5 * G / 2 + 1), DeviceTier::Mid);
        assert_eq!(t(4 * G), DeviceTier::Mid);
        assert_eq!(t(9 * G / 2), DeviceTier::Mid);
        assert_eq!(t(9 * G / 2 + 1), DeviceTier::High);
        assert_eq!(t(u64::MAX), DeviceTier::High);
    }

    #[test]
    fn detect_falls_back_to_low() {
        assert_eq!(DeviceTier::detect(None), DeviceTier::Low);
        assert_eq!(DeviceTier::detect(Some(0)), DeviceTier::Low);
        assert_eq!(DeviceTier::detect(Some(u64::MAX)), DeviceTier::Low);
        assert_eq!(DeviceTier::detect(Some((1 << 40) + 1)), DeviceTier::Low);
        assert_eq!(DeviceTier::detect(Some(3 * G)), DeviceTier::Mid);
        assert_eq!(DeviceTier::detect(Some(8 * G)), DeviceTier::High);
    }

    #[test]
    fn start_speeds_are_in_range() {
        for t in [DeviceTier::Low, DeviceTier::Mid, DeviceTier::High] {
            assert!((SLOWEST_SPEED..=FASTEST_SPEED).contains(&t.start_speed()));
        }
        assert_eq!(DeviceTier::Low.start_speed(), 9);
    }

    #[test]
    fn config_bounds() {
        let ok = |f: fn(&mut GovernorConfig)| {
            let mut c = GovernorConfig::default();
            f(&mut c);
            c.validate().is_ok()
        };
        assert!(ok(|_| {}));
        assert!(ok(|c| c.fast_ms = 1));
        assert!(ok(|c| c.slow_ms = GovernorConfig::MAX_MS));
        assert!(ok(|c| c.recover_after = 1));
        assert!(ok(|c| c.recover_after = GovernorConfig::MAX_RECOVER));
        assert!(!ok(|c| c.fast_ms = 0));
        assert!(!ok(|c| c.fast_ms = c.slow_ms));
        assert!(!ok(|c| c.slow_ms = GovernorConfig::MAX_MS + 1));
        assert!(!ok(|c| c.recover_after = 0));
        assert!(!ok(|c| c.recover_after = GovernorConfig::MAX_RECOVER + 1));
        let bad = GovernorConfig {
            fast_ms: 0,
            ..GovernorConfig::default()
        };
        assert!(SpeedGovernor::new(9, bad).is_err());
    }

    fn gov(start: u8) -> SpeedGovernor {
        SpeedGovernor::new(start, GovernorConfig::default()).unwrap()
    }

    #[test]
    fn slow_photo_steps_faster_and_caps_at_nine() {
        let mut g = gov(6);
        assert_eq!(g.speed(), 6);
        g.record(2001);
        assert_eq!(g.speed(), 7);
        g.record(5000);
        g.record(5000);
        g.record(5000);
        g.record(u64::MAX);
        assert_eq!(g.speed(), 9);
        let mut low = gov(9);
        low.record(9999);
        assert_eq!(low.speed(), 9);
    }

    #[test]
    fn exactly_slow_ms_is_not_slow_and_exactly_fast_ms_is_not_fast() {
        let mut g = gov(8);
        g.record(2000);
        assert_eq!(g.speed(), 8);
        let mut g = gov(8);
        g.record(5000);
        assert_eq!(g.speed(), 9);
        for _ in 0..10 {
            g.record(1200);
        }
        assert_eq!(g.speed(), 9, "1200 ms is not under fast_ms");
    }

    #[test]
    fn recovery_goes_down_to_the_start_but_not_below_a_barred_speed() {
        // Nothing barred above the start: a governor that went up through `floor` cannot happen
        // without a slow photo, so recovery is always limited by the highest slow speed + 1.
        let mut g = gov(7);
        g.record(5000); // slow at 7: 8, and 7 is barred
        g.record(5000); // slow at 8: 9, and 8 is barred
        assert_eq!(g.speed(), 9);
        for _ in 0..30 {
            g.record(1);
        }
        assert_eq!(g.speed(), 9, "8 and 7 are barred");
        // A start above every barred speed recovers down to the start.
        let mut h = gov(6);
        h.record(1000);
        assert_eq!(h.speed(), 6);
    }

    #[test]
    fn a_speed_that_was_too_slow_is_barred_so_the_governor_settles() {
        // The photo is slow (2100 ms) at speeds 7 or below and fast (1000 ms) at 8 and 9.
        let mut g = gov(7);
        let mut speeds = Vec::new();
        for _ in 0..40 {
            let ms = if g.speed() <= 7 { 2100 } else { 1000 };
            g.record(ms);
            speeds.push(g.speed());
        }
        assert!(speeds.iter().all(|&s| s == 8), "{speeds:?}");
    }

    #[test]
    fn alternating_slow_and_fast_photos_never_return_below_the_barred_speed() {
        let mut g = gov(7);
        let mut lowest = 9;
        for i in 0..40 {
            g.record(if i % 2 == 0 { 2100 } else { 1000 });
            lowest = lowest.min(g.speed());
        }
        assert!(lowest >= 8 && g.speed() == 9, "{lowest} {}", g.speed());
    }

    #[test]
    fn a_middling_or_slow_photo_resets_the_streak() {
        let mut g = gov(8);
        g.record(5000); // 9, 8 barred
        assert_eq!(g.speed(), 9);
        let mut h = gov(8);
        h.record(1000);
        h.record(1000);
        h.record(1500); // between fast and slow: streak resets
        h.record(1000);
        h.record(1000);
        assert_eq!(h.speed(), 8);
    }

    #[test]
    fn start_is_clamped_and_speed_never_leaves_the_range() {
        assert_eq!(gov(0).speed(), 6);
        assert_eq!(gov(200).speed(), 9);
        let mut g = gov(6);
        let mut seed: u64 = 7;
        for _ in 0..5000 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            g.record(seed >> 50);
            assert!((6..=9).contains(&g.speed()));
        }
    }

    #[test]
    fn same_inputs_give_same_speeds() {
        let run = || {
            let mut g = SpeedGovernor::for_tier(DeviceTier::Mid);
            [100_u64, 3000, 900, 900, 900, 2500, 100]
                .iter()
                .map(|&m| {
                    g.record(m);
                    g.speed()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(run(), run());
    }
}
