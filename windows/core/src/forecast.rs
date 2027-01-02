//! Short-term forecast of available memory (proactive-engine §4): a level and
//! a trend, both smoothed over time, plus the usual size of a surprise.

/// Smoothing time constants, seconds.
const TAU_LEVEL: f64 = 15.0;
const TAU_TREND: f64 = 45.0;
const TAU_ERR: f64 = 120.0;
/// Trends are not trusted further ahead than this.
pub const HORIZON_S: f64 = 120.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Forecast {
    t_ms: u64,
    level: f64,
    /// Bytes per second.
    trend: f64,
    /// Mean absolute one-step error, bytes.
    err: f64,
    n: u32,
}

impl Forecast {
    pub fn observe(&mut self, t_ms: u64, available: u64) {
        let x = available as f64;
        let dt = t_ms.saturating_sub(self.t_ms) as f64 / 1000.0;
        // After a long gap (sleep, display off) the old trend means nothing.
        if self.n == 0 || dt > 2.0 * HORIZON_S {
            *self = Forecast {
                t_ms,
                level: x,
                n: 1,
                ..Default::default()
            };
            return;
        }
        if dt <= 0.0 {
            return;
        }
        let a = |tau: f64| 1.0 - (-dt / tau).exp();
        let expected = self.level + self.trend * dt;
        let level = expected + a(TAU_LEVEL) * (x - expected);
        self.trend += a(TAU_TREND) * ((level - self.level) / dt - self.trend);
        self.err += a(TAU_ERR) * ((x - expected).abs() - self.err);
        self.level = level;
        self.t_ms = t_ms;
        self.n = self.n.saturating_add(1);
    }

    pub fn trend_per_s(&self) -> f64 {
        self.trend
    }

    /// Seconds until available memory falls to `floor`, if it is heading there
    /// within the horizon by a margin that noise does not explain.
    pub fn time_to(&self, floor: u64) -> Option<f64> {
        if self.n < 4 || self.trend >= 0.0 {
            return None;
        }
        let gap = self.level - floor as f64;
        if gap <= 0.0 {
            return Some(0.0);
        }
        let t = gap / -self.trend;
        (t <= HORIZON_S && -self.trend * HORIZON_S > 2.0 * self.err).then_some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const GIB: u64 = 1 << 30;

    #[test]
    fn sees_a_ramp_coming() {
        let mut f = Forecast::default();
        // 100 MiB/s drain from 12 GiB, sampled every 5 s.
        let mut warned = None;
        for i in 0..24u64 {
            let avail = 12 * GIB - i * 500 * (1 << 20);
            f.observe(i * 5000, avail);
            if warned.is_none() && f.time_to(GIB).is_some() {
                warned = Some(avail);
            }
        }
        // It warns while several GiB are still there.
        assert!(warned.unwrap() > 4 * GIB, "{warned:?}");
    }

    #[test]
    fn noise_and_steady_memory_stay_quiet() {
        let mut f = Forecast::default();
        let mut x = 3u64;
        for i in 0..500u64 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            f.observe(i * 10_000, 6 * GIB + (x >> 34) % GIB);
            assert_eq!(f.time_to(GIB), None);
        }
    }

    #[test]
    fn forgets_across_sleep() {
        let mut f = Forecast::default();
        for i in 0..10u64 {
            f.observe(i * 5000, 8 * GIB - i * GIB / 2);
        }
        f.observe(10_000_000, 2 * GIB);
        assert_eq!(f.time_to(GIB), None);
    }
}
