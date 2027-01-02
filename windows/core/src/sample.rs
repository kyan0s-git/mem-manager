//! System sample model and the pressure score `P` (policy-engine §2–3).

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    pub t_ms: u64,
    pub page_size: u64,
    pub total_bytes: u64,
    /// Windows: free + zero + standby[prio 0]. macOS: free (incl. speculative).
    pub fast_avail_bytes: u64,
    /// Windows: free + zero + standby (all priorities). macOS: 0.
    pub avail_bytes: u64,
    /// Windows: standby (all priorities). macOS: external + purgeable.
    pub cache_bytes: u64,
    /// Windows only.
    pub commit_bytes: u64,
    pub commit_limit: u64,
    /// Windows: Σ RepurposedPagesByPriority[5..7]. macOS: decompressions.
    pub churn_pages_cum: u64,
    /// Windows: PageReadCount. macOS: pageins.
    pub hard_faults_cum: u64,
    /// macOS: 1 | 2 | 4 from `kern.memorystatus_vm_pressure_level`. Windows: 0.
    pub kernel_level: u32,
    /// macOS: `kern.memorystatus_level`. Windows: 0.
    pub free_pct: u32,
    /// macOS: `vm.swapusage.xsu_used`. Windows: 0.
    pub swap_used_bytes: u64,
}

fn clamp01(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}

fn dt_s(cur: &Sample, prev: Option<&Sample>) -> Option<(f64, Sample)> {
    let prev = *prev?;
    let dt = cur.t_ms.saturating_sub(prev.t_ms) as f64 / 1000.0;
    (dt > 0.0).then_some((dt, prev))
}

/// Sub-scores of the Windows pressure score, for display and debugging.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WinPressure {
    pub phys: f64,
    pub commit: f64,
    pub churn: f64,
}

/// Which sub-score sets the pressure (for explaining the state).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Driver {
    #[default]
    None,
    /// Little fast-available RAM.
    Ram,
    /// Commit charge close to the commit limit (RAM + page file).
    Commit,
    /// Windows recycling its useful cache quickly while RAM is short.
    Churn,
}

impl WinPressure {
    pub fn p(&self) -> f64 {
        self.phys.max(self.commit).max(self.churn)
    }

    /// The dominant sub-score, or `None` when all are negligible.
    pub fn driver(&self) -> Driver {
        let p = self.p();
        if p < 0.05 {
            Driver::None
        } else if self.commit >= p {
            Driver::Commit
        } else if self.phys >= p {
            Driver::Ram
        } else {
            Driver::Churn
        }
    }
}

/// Available memory (free plus cache) below this multiple of the profile's
/// free target starts to count as physical pressure.
pub const AVAIL_PER_TARGET: f64 = 3.0;

pub fn pressure_windows(cur: &Sample, prev: Option<&Sample>, free_target_frac: f64) -> WinPressure {
    let total = cur.total_bytes.max(1) as f64;
    // Cache counts as available: handing 1 GiB of it to an app costs about a
    // tenth of a second, so a full cache with little "free" memory is healthy.
    let target = AVAIL_PER_TARGET * free_target_frac * total;
    let avail = cur.avail_bytes as f64;
    let phys = clamp01((target - avail) / target);
    let commit = if cur.commit_limit > 0 {
        clamp01((cur.commit_bytes as f64 / cur.commit_limit as f64 - 0.70) / 0.25)
    } else {
        0.0
    };
    // Recycling useful cache only signals pressure while available memory is
    // short: full weight at or below the target, none at twice the target.
    let short = clamp01((2.0 * target - avail) / target);
    let churn = match dt_s(cur, prev) {
        Some((dt, prev)) => {
            let pages = cur.churn_pages_cum.saturating_sub(prev.churn_pages_cum) as f64;
            let rate = pages * cur.page_size as f64 / total / dt;
            clamp01(rate / 0.002) * short
        }
        None => 0.0,
    };
    WinPressure {
        phys,
        commit,
        churn,
    }
}

/// Floor contributed by the kernel level (dispatch values 1/2/4).
pub fn mac_level_floor(level: u32) -> f64 {
    match level {
        4 => 0.90,
        2 => 0.60,
        _ => 0.0,
    }
}

pub fn pressure_macos(cur: &Sample, prev: Option<&Sample>) -> f64 {
    let level_floor = mac_level_floor(cur.kernel_level);
    let avail = clamp01((60.0 - cur.free_pct as f64) / 60.0);
    let swap_growth = match dt_s(cur, prev) {
        Some((dt, prev)) => {
            let grew = cur.swap_used_bytes.saturating_sub(prev.swap_used_bytes) as f64;
            clamp01(grew / dt / (64.0 * crate::MIB))
        }
        None => 0.0,
    };
    level_floor.max(0.8 * avail).max(swap_growth)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_subscores() {
        let gib = 1u64 << 30;
        let prev = Sample {
            t_ms: 0,
            page_size: 4096,
            total_bytes: 16 * gib,
            ..Default::default()
        };
        let cur = Sample {
            t_ms: 10_000,
            avail_bytes: 3 * gib / 2,
            commit_bytes: 20 * gib,
            commit_limit: 24 * gib,
            churn_pages_cum: 0,
            ..prev
        };
        let p = pressure_windows(&cur, Some(&prev), 0.06);
        // Target = 3 × 0.96 GiB, available 1.5 GiB ⇒ phys ≈ 0.479
        assert!((p.phys - (2.88 - 1.5) / 2.88).abs() < 1e-9);
        // commit 83.3% ⇒ (0.8333-0.70)/0.25 ≈ 0.533
        assert!((p.commit - (20.0 / 24.0 - 0.70) / 0.25).abs() < 1e-9);
        assert_eq!(p.churn, 0.0);
        assert!((p.p() - p.commit).abs() < 1e-12);
    }

    #[test]
    fn churn_needs_short_memory() {
        let gib = 1u64 << 30;
        let prev = Sample {
            t_ms: 0,
            page_size: 4096,
            total_bytes: 32 * gib,
            commit_limit: 64 * gib,
            commit_bytes: 10 * gib,
            ..Default::default()
        };
        // Heavy recycling (0.4% of RAM per second) …
        let pages = (0.004 * (32 * gib) as f64 * 10.0 / 4096.0) as u64;
        let busy = |free: u64| Sample {
            t_ms: 10_000,
            avail_bytes: free,
            churn_pages_cum: pages,
            ..prev
        };
        // … with 18 GiB free is not pressure.
        let p = pressure_windows(&busy(18 * gib), Some(&prev), 0.06);
        assert_eq!(p.churn, 0.0);
        assert_eq!(p.driver(), Driver::None);
        // … with fast memory below target it is.
        let p = pressure_windows(&busy(gib), Some(&prev), 0.06);
        assert!((p.churn - 1.0).abs() < 1e-9);
        assert_eq!(p.driver(), Driver::Churn);
    }

    #[test]
    fn a_full_cache_is_not_pressure() {
        let gib = 1u64 << 30;
        let s = Sample {
            page_size: 4096,
            total_bytes: 16 * gib,
            fast_avail_bytes: 0,
            cache_bytes: 6 * gib,
            avail_bytes: 6 * gib,
            ..Default::default()
        };
        assert_eq!(pressure_windows(&s, None, 0.06).p(), 0.0);
        let s = Sample {
            cache_bytes: gib / 4,
            avail_bytes: gib / 4,
            ..s
        };
        assert!(pressure_windows(&s, None, 0.06).phys > 0.85);
    }

    #[test]
    fn driver_names_the_cause() {
        let commit_bound = WinPressure {
            phys: 0.0,
            commit: 0.9,
            churn: 0.0,
        };
        assert_eq!(commit_bound.driver(), Driver::Commit);
        let ram_bound = WinPressure {
            phys: 0.7,
            commit: 0.2,
            churn: 0.3,
        };
        assert_eq!(ram_bound.driver(), Driver::Ram);
        assert_eq!(WinPressure::default().driver(), Driver::None);
    }

    #[test]
    fn macos_floor_and_swap() {
        let prev = Sample {
            t_ms: 0,
            free_pct: 70,
            kernel_level: 1,
            ..Default::default()
        };
        let mut cur = Sample { t_ms: 1000, ..prev };
        assert_eq!(pressure_macos(&cur, Some(&prev)), 0.0);
        cur.kernel_level = 2;
        assert_eq!(pressure_macos(&cur, Some(&prev)), 0.6);
        cur.kernel_level = 1;
        cur.swap_used_bytes = (64.0 * crate::MIB) as u64;
        assert!((pressure_macos(&cur, Some(&prev)) - 1.0).abs() < 1e-12);
    }
}
