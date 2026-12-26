//! Opt-in humanized mouse kinematics and keyboard cadence engine for the
//! host-side automation API (`AUTOMATION_INPUT_STYLE=human` or per-request
//! `"humanize": true`).
//!
//! Zero external crates: uses `getrandom` for CSPRNG seeding and a fast
//! `SplitMix64` PRNG for reproducible seeded testing and natural runtime
//! variation. `InputStyle::Deterministic` (the default) leaves all existing
//! automation input timing and paths 100% unchanged.

use std::fmt;

/// Maximum humanized scroll notches per request (guards against `i32::MAX`/`i32::MIN`
/// allocation amplification and multi-minute lock holds).
pub const MAX_HUMAN_SCROLL_TICKS: usize = 100;
/// Maximum non-paste characters permitted when `humanize: true` (longer text
/// should use `paste: true` or `humanize: false` to avoid starving the console lock).
pub const MAX_HUMAN_TYPE_CHARS: usize = 256;

/// Global or per-request input execution style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputStyle {
    /// Exact, zero-jitter deterministic coordinates and fixed timing (default).
    #[default]
    Deterministic,
    /// Human-like curved Bezier mouse trajectories, Fitts's-law timing, and
    /// natural keyboard dwell / inter-key cadence.
    Human,
}

impl InputStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Human => "human",
        }
    }

    pub fn is_human(self) -> bool {
        matches!(self, Self::Human)
    }

    /// Parses `AUTOMATION_INPUT_STYLE` (`deterministic` | `human`, case-insensitive;
    /// empty defaults to `Deterministic`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "deterministic" => Ok(Self::Deterministic),
            "human" => Ok(Self::Human),
            other => Err(format!(
                "AUTOMATION_INPUT_STYLE {other:?} must be \"deterministic\" or \"human\""
            )),
        }
    }
}

impl fmt::Display for InputStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fast `SplitMix64` PRNG seeded from OS CSPRNG (`getrandom`) in production or
/// an explicit seed in deterministic unit tests.
#[derive(Debug, Clone)]
pub struct HumanRng {
    state: u64,
}

impl HumanRng {
    /// Seeds a new generator from the OS CSPRNG (`getrandom`).
    pub fn from_os() -> Self {
        let mut bytes = [0u8; 8];
        if getrandom::fill(&mut bytes).is_err() {
            // Fallback to pointer/time entropy if OS RNG fails.
            let fallback = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15);
            return Self::from_seed(fallback);
        }
        Self::from_seed(u64::from_le_bytes(bytes))
    }

    /// Creates a deterministic generator from `seed` (useful for unit tests).
    pub fn from_seed(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform `f64` in `[0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        // Use top 53 bits for full IEEE-754 mantissa precision.
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Uniform `f64` in `[min, max]`.
    pub fn range_f64(&mut self, min: f64, max: f64) -> f64 {
        if max <= min {
            return min;
        }
        min + (max - min) * self.next_f64()
    }

    /// Uniform `u64` in `[min, max]` inclusive (safe even for `(0, u64::MAX)`).
    pub fn range_u64(&mut self, min: u64, max: u64) -> u64 {
        if max <= min {
            return min;
        }
        let span = max.wrapping_sub(min);
        if span == u64::MAX {
            return self.next_u64();
        }
        min + (self.next_u64() % (span + 1))
    }

    /// Returns `true` with probability `p` (`0.0..=1.0`).
    pub fn chance(&mut self, p: f64) -> bool {
        self.next_f64() < p
    }

    /// Variable mouse click hold dwell (`45..=105 ms`).
    pub fn click_hold_ms(&mut self) -> u64 {
        self.range_u64(45, 105)
    }

    /// Variable gap between clicks in a multi-click (`75..=135 ms`).
    pub fn click_gap_ms(&mut self) -> u64 {
        self.range_u64(75, 135)
    }

    /// Brief pause after mouse-down before moving in a drag (`35..=75 ms`).
    pub fn drag_grab_pause_ms(&mut self) -> u64 {
        self.range_u64(35, 75)
    }

    /// Brief settle pause before mouse-up at the end of a drag (`25..=60 ms`).
    pub fn drag_settle_pause_ms(&mut self) -> u64 {
        self.range_u64(25, 60)
    }

    /// Inter-notch cadence for chunked humanized scrolling (`25..=55 ms`).
    pub fn scroll_tick_delay_ms(&mut self) -> u64 {
        self.range_u64(25, 55)
    }

    /// Variable key tap hold dwell (`35..=85 ms`).
    pub fn key_tap_hold_ms(&mut self) -> u64 {
        self.range_u64(35, 85)
    }

    /// Staggered modifier press lead before primary key (`12..=28 ms`).
    pub fn modifier_press_lead_ms(&mut self) -> u64 {
        self.range_u64(12, 28)
    }

    /// Staggered modifier release trail after primary key (`10..=24 ms`).
    pub fn modifier_release_trail_ms(&mut self) -> u64 {
        self.range_u64(10, 24)
    }

    /// Non-zero per-key dwell while typing (`25..=65 ms`).
    pub fn type_key_dwell_ms(&mut self) -> u64 {
        self.range_u64(25, 65)
    }

    /// Shift press lead before shifted character (`10..=25 ms`).
    pub fn type_shift_lead_ms(&mut self) -> u64 {
        self.range_u64(10, 25)
    }

    /// Shift release trail after shifted character (`10..=25 ms`).
    pub fn type_shift_trail_ms(&mut self) -> u64 {
        self.range_u64(10, 25)
    }

    /// Inter-key delay while typing (`45..=110 ms`) plus natural micro-pause
    /// (`+35..=85 ms`) after whitespace or punctuation.
    pub fn type_inter_key_ms(&mut self, is_pause_char: bool) -> u64 {
        let base = self.range_u64(45, 110);
        if is_pause_char {
            base + self.range_u64(35, 85)
        } else {
            base
        }
    }

    /// Clipboard settle delay before humanized paste shortcut (`25..=50 ms`).
    pub fn paste_settle_ms(&mut self) -> u64 {
        self.range_u64(25, 50)
    }

    /// Key hold duration for humanized paste shortcut (`20..=45 ms`).
    pub fn paste_hold_ms(&mut self) -> u64 {
        self.range_u64(20, 45)
    }
}

/// One waypoint along a humanized mouse trajectory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MoveStep {
    pub x: f64,
    pub y: f64,
    /// Delay to sleep *after* emitting this waypoint (`0` on the final landing step).
    pub delay_ms: u64,
}

/// Planned humanized mouse movement trajectory with guaranteed exact final landing.
#[derive(Debug, Clone)]
pub struct MovePlan {
    pub steps: Vec<MoveStep>,
    pub total_duration_ms: u64,
}

/// Minimum-jerk (5th-order Hermite / S-curve) easing: `10t³ - 15t⁴ + 6t⁵`.
#[inline]
pub fn minimum_jerk(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    t3 * (10.0 - 15.0 * t + 6.0 * t2)
}

/// Evaluates a 2D cubic Bezier curve at parameter `u in [0, 1]`.
#[inline]
fn cubic_bezier(
    p0: (f64, f64),
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    u: f64,
) -> (f64, f64) {
    let inv = 1.0 - u;
    let inv2 = inv * inv;
    let inv3 = inv2 * inv;
    let u2 = u * u;
    let u3 = u2 * u;
    let x = inv3 * p0.0 + 3.0 * inv2 * u * p1.0 + 3.0 * inv * u2 * p2.0 + u3 * p3.0;
    let y = inv3 * p0.1 + 3.0 * inv2 * u * p1.1 + 3.0 * inv * u2 * p2.1 + u3 * p3.1;
    (x, y)
}

#[inline]
fn clamp_to_bounds(pt: (f64, f64), bounds: (u32, u32)) -> (f64, f64) {
    let max_x = f64::from(bounds.0.saturating_sub(1));
    let max_y = f64::from(bounds.1.saturating_sub(1));
    let x = if pt.0.is_finite() {
        pt.0.clamp(0.0, max_x)
    } else {
        0.0
    };
    let y = if pt.1.is_finite() {
        pt.1.clamp(0.0, max_y)
    } else {
        0.0
    };
    (x, y)
}

/// Plans a humanized mouse move from `from` to `to` within screen `bounds`:
/// - Cubic Bezier curve with perpendicular arc offset (`±6..=16%` of distance)
/// - Fitts's-law duration (`90..=550 ms` scaling with `log2(1 + dist / 32)`)
/// - Minimum-jerk S-curve easing (`10t³ - 15t⁴ + 6t⁵`)
/// - Subtle 1–2 px mid-flight jitter
/// - Optional slight overshoot (`4..=12 px`) + correction on long moves (`> 260 px`)
/// - Guaranteed exact final landing at clamped `to`.
pub fn plan_human_move(
    from: (f64, f64),
    to: (f64, f64),
    bounds: (u32, u32),
    rng: &mut HumanRng,
) -> MovePlan {
    let start = clamp_to_bounds(from, bounds);
    let target = clamp_to_bounds(to, bounds);
    let dx = target.0 - start.0;
    let dy = target.1 - start.1;
    let dist = dx.hypot(dy);

    if !dist.is_finite() || dist < 1.0 {
        return MovePlan {
            steps: vec![MoveStep {
                x: target.0,
                y: target.1,
                delay_ms: 0,
            }],
            total_duration_ms: 0,
        };
    }

    // Fitts's-law duration: 90..=550 ms scaling with log2(1 + dist / 32).
    let index_of_diff = (1.0 + dist / 32.0).log2();
    let fitts_base = 85.0 + 62.0 * index_of_diff;
    let jitter_factor = rng.range_f64(0.88, 1.12);
    let total_ms = (fitts_base * jitter_factor).round().clamp(90.0, 550.0) as u64;

    // Decide optional overshoot (4..=12 px) on long moves (> 260 px).
    let do_overshoot = dist > 260.0 && rng.chance(0.55);
    let (primary_target, primary_ms, corr_ms) = if do_overshoot {
        let over_px = rng.range_f64(4.0, 12.0);
        let ux = dx / dist;
        let uy = dy / dist;
        let lateral = rng.range_f64(-3.0, 3.0);
        let ox = target.0 + ux * over_px - uy * lateral;
        let oy = target.1 + uy * over_px + ux * lateral;
        let over_pt = clamp_to_bounds((ox, oy), bounds);
        let corr = rng.range_u64(35, 70).min(total_ms / 4);
        (over_pt, total_ms.saturating_sub(corr), corr)
    } else {
        (target, total_ms, 0)
    };

    // Perpendicular unit normal for Bezier arc offset (±6%..=16% of distance).
    let pdx = primary_target.0 - start.0;
    let pdy = primary_target.1 - start.1;
    let pdist = pdx.hypot(pdy).max(1.0);
    let nx = -pdy / pdist;
    let ny = pdx / pdist;
    let side = if rng.chance(0.5) { 1.0 } else { -1.0 };
    let arc_frac = rng.range_f64(0.06, 0.16);
    let arc_px = pdist * arc_frac * side;
    let arc_px_2 = arc_px * rng.range_f64(0.55, 0.95);

    let t1 = rng.range_f64(0.24, 0.38);
    let t2 = rng.range_f64(0.62, 0.78);
    let p1 = clamp_to_bounds(
        (
            start.0 + pdx * t1 + nx * arc_px,
            start.1 + pdy * t1 + ny * arc_px,
        ),
        bounds,
    );
    let p2 = clamp_to_bounds(
        (
            start.0 + pdx * t2 + nx * arc_px_2,
            start.1 + pdy * t2 + ny * arc_px_2,
        ),
        bounds,
    );

    let primary_steps = ((primary_ms / 10) as usize).clamp(8, 56);
    let corr_steps = if do_overshoot {
        ((corr_ms / 12) as usize).clamp(3, 6)
    } else {
        0
    };
    let mut steps = Vec::with_capacity(primary_steps + corr_steps);

    let mut elapsed = 0u64;
    let primary_delay_slots = if do_overshoot {
        primary_steps
    } else {
        primary_steps.saturating_sub(1).max(1)
    };
    for i in 1..=primary_steps {
        let frac = i as f64 / primary_steps as f64;
        let u = minimum_jerk(frac);
        let (mut bx, mut by) = cubic_bezier(start, p1, p2, primary_target, u);
        if i < primary_steps {
            // Subtle 1-2 px mid-flight hand tremor, tapering to 0 at endpoints.
            let env = (std::f64::consts::PI * frac).sin();
            bx += rng.range_f64(-1.6, 1.6) * env;
            by += rng.range_f64(-1.6, 1.6) * env;
        }
        let (cx, cy) = clamp_to_bounds((bx, by), bounds);
        let step_delay = if !do_overshoot && i == primary_steps {
            0
        } else {
            let delay_frac = (i as f64 / primary_delay_slots as f64).min(1.0);
            let target_elapsed = ((primary_ms as f64) * delay_frac).round() as u64;
            let d = target_elapsed.saturating_sub(elapsed);
            elapsed = target_elapsed;
            d
        };
        steps.push(MoveStep {
            x: cx,
            y: cy,
            delay_ms: step_delay,
        });
    }

    if do_overshoot {
        let mut corr_elapsed = 0u64;
        let corr_delay_slots = corr_steps.saturating_sub(1).max(1);
        for i in 1..=corr_steps {
            let frac = i as f64 / corr_steps as f64;
            let u = minimum_jerk(frac);
            let cx = primary_target.0 + (target.0 - primary_target.0) * u;
            let cy = primary_target.1 + (target.1 - primary_target.1) * u;
            let (cx, cy) = clamp_to_bounds((cx, cy), bounds);
            let step_delay = if i == corr_steps {
                0
            } else {
                let delay_frac = (i as f64 / corr_delay_slots as f64).min(1.0);
                let target_elapsed = ((corr_ms as f64) * delay_frac).round() as u64;
                let d = target_elapsed.saturating_sub(corr_elapsed);
                corr_elapsed = target_elapsed;
                d
            };
            steps.push(MoveStep {
                x: cx,
                y: cy,
                delay_ms: step_delay,
            });
        }
    }

    // Guarantee exact final landing at target with zero trailing sleep.
    if let Some(last) = steps.last_mut() {
        last.x = target.0;
        last.y = target.1;
        last.delay_ms = 0;
    }

    let total_duration_ms = steps.iter().map(|s| s.delay_ms).sum();
    MovePlan {
        steps,
        total_duration_ms,
    }
}

/// Chunks a multi-notch scroll `(dx, dy)` into single-notch ticks with natural
/// `25..=55 ms` cadence (last tick `delay_ms = 0`), defensively capped at
/// [`MAX_HUMAN_SCROLL_TICKS`] (`100`) so `i32::MIN`/`i32::MAX` can never
/// trigger unbounded allocation or overflow.
pub fn plan_human_scroll(dx: i32, dy: i32, rng: &mut HumanRng) -> Vec<(i32, i32, u64)> {
    let cap = MAX_HUMAN_SCROLL_TICKS as i32;
    let mut rem_x = dx.clamp(-cap, cap);
    let mut rem_y = dy.clamp(-cap, cap);
    let total_ticks = rem_x
        .unsigned_abs()
        .max(rem_y.unsigned_abs())
        .min(MAX_HUMAN_SCROLL_TICKS as u32) as usize;
    if total_ticks == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(total_ticks);
    while rem_x != 0 || rem_y != 0 {
        let sx = rem_x.signum();
        let sy = rem_y.signum();
        rem_x -= sx;
        rem_y -= sy;
        let delay = if rem_x == 0 && rem_y == 0 {
            0
        } else {
            rng.scroll_tick_delay_ms()
        };
        out.push((sx, sy, delay));
    }
    out
}

/// Returns `true` for whitespace or sentence/word-boundary punctuation that
/// warrants a natural typing micro-pause.
pub fn is_typing_pause_char(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | '-' | '/' | '\n')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_style_parsing_defaults_and_rejects_invalid() {
        assert_eq!(InputStyle::parse("").unwrap(), InputStyle::Deterministic);
        assert_eq!(
            InputStyle::parse("deterministic").unwrap(),
            InputStyle::Deterministic
        );
        assert_eq!(InputStyle::parse("HUMAN").unwrap(), InputStyle::Human);
        assert_eq!(InputStyle::Human.as_str(), "human");
        assert!(InputStyle::parse("robotic").is_err());
    }

    #[test]
    fn human_move_is_seeded_deterministic_lands_exactly_and_curves() {
        let mut r1 = HumanRng::from_seed(0xCAFE_BABE_1234_5678);
        let mut r2 = HumanRng::from_seed(0xCAFE_BABE_1234_5678);
        let p1 = plan_human_move((100.0, 100.0), (900.0, 500.0), (1920, 1080), &mut r1);
        let p2 = plan_human_move((100.0, 100.0), (900.0, 500.0), (1920, 1080), &mut r2);
        assert_eq!(p1.steps, p2.steps);
        assert_eq!(p1.total_duration_ms, p2.total_duration_ms);

        // Exact final landing.
        let last = p1.steps.last().unwrap();
        assert_eq!((last.x, last.y), (900.0, 500.0));
        assert_eq!(last.delay_ms, 0);

        // Non-collinear Bezier arc: at least one waypoint deviates meaningfully from chord.
        let dx = 800.0_f64;
        let dy = 400.0_f64;
        let len = dx.hypot(dy);
        let max_perp = p1
            .steps
            .iter()
            .map(|s| ((s.x - 100.0) * (-dy) + (s.y - 100.0) * dx).abs() / len)
            .fold(0.0_f64, f64::max);
        assert!(
            max_perp > 15.0,
            "expected curved Bezier arc > 15 px off chord, got {max_perp:.2}"
        );
    }

    #[test]
    fn fitts_law_duration_scales_with_distance_and_clamps_bounds() {
        let mut rng_short = HumanRng::from_seed(42);
        let mut rng_long = HumanRng::from_seed(42);
        let short = plan_human_move((100.0, 100.0), (120.0, 110.0), (1920, 1080), &mut rng_short);
        let long = plan_human_move((50.0, 50.0), (1850.0, 1020.0), (1920, 1080), &mut rng_long);
        assert!(
            long.total_duration_ms > short.total_duration_ms,
            "expected long ({}) > short ({})",
            long.total_duration_ms,
            short.total_duration_ms
        );
        assert!((80..=560).contains(&short.total_duration_ms));
        assert!((200..=560).contains(&long.total_duration_ms));

        // Edge-hugging moves must stay strictly within [0..width-1, 0..height-1].
        let mut rng_edge = HumanRng::from_seed(99);
        let edge = plan_human_move((0.0, 0.0), (1919.0, 0.0), (1920, 1080), &mut rng_edge);
        for s in &edge.steps {
            assert!((0.0..=1919.0).contains(&s.x), "x out of bounds: {}", s.x);
            assert!((0.0..=1079.0).contains(&s.y), "y out of bounds: {}", s.y);
        }
        let last = edge.steps.last().unwrap();
        assert_eq!((last.x, last.y), (1919.0, 0.0));
    }

    #[test]
    fn human_scroll_chunks_multi_notch_and_keyboard_ranges_are_bounded() {
        let mut rng = HumanRng::from_seed(7);
        let ticks = plan_human_scroll(2, -4, &mut rng);
        assert_eq!(ticks.len(), 4);
        let sum_x: i32 = ticks.iter().map(|t| t.0).sum();
        let sum_y: i32 = ticks.iter().map(|t| t.1).sum();
        assert_eq!((sum_x, sum_y), (2, -4));
        assert_eq!(ticks.last().unwrap().2, 0);
        for &(_, _, d) in &ticks[..ticks.len() - 1] {
            assert!((25..=55).contains(&d));
        }

        for _ in 0..32 {
            assert!((35..=85).contains(&rng.key_tap_hold_ms()));
            assert!((12..=28).contains(&rng.modifier_press_lead_ms()));
            assert!((10..=24).contains(&rng.modifier_release_trail_ms()));
            assert!((25..=65).contains(&rng.type_key_dwell_ms()));
            assert!((10..=25).contains(&rng.type_shift_lead_ms()));
            assert!((45..=110).contains(&rng.type_inter_key_ms(false)));
            assert!((80..=195).contains(&rng.type_inter_key_ms(true)));
        }
    }

    #[test]
    fn hardening_scroll_cap_non_finite_coords_range_u64_and_min_duration() {
        let mut rng = HumanRng::from_seed(12345);

        // H-01: Extreme i32::MIN / i32::MAX scroll values cap cleanly at MAX_HUMAN_SCROLL_TICKS.
        let extreme = plan_human_scroll(i32::MIN, i32::MAX, &mut rng);
        assert_eq!(extreme.len(), MAX_HUMAN_SCROLL_TICKS);
        assert_eq!(extreme.last().unwrap().2, 0);

        // H-04: NaN / Inf coordinates never propagate NaN into waypoints.
        let nan_plan = plan_human_move(
            (f64::NAN, f64::INFINITY),
            (f64::NEG_INFINITY, 50.0),
            (1920, 1080),
            &mut rng,
        );
        for s in &nan_plan.steps {
            assert!(s.x.is_finite() && s.y.is_finite(), "non-finite step: {s:?}");
        }

        // H-05: range_u64(0, u64::MAX) never overflows or divides by zero.
        let _ = rng.range_u64(0, u64::MAX);

        // H-05: Non-trivial moves never undershoot the 90 ms minimum Fitts duration.
        for seed in 1..=25u64 {
            let mut r = HumanRng::from_seed(seed);
            let p = plan_human_move((100.0, 100.0), (105.0, 100.0), (1920, 1080), &mut r);
            assert!(
                p.total_duration_ms >= 90 && p.total_duration_ms <= 550,
                "seed={seed} duration={} out of 90..=550 ms",
                p.total_duration_ms
            );
        }
    }
}
