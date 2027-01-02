//! Learns which idle apps are worth trimming (proactive-engine §6).
//!
//! Trimming an idle app is a guess that it will stay idle. An app that takes
//! its memory straight back while still in the background proves the guess
//! wrong, and is left alone for twice as long each time.

use std::collections::HashMap;

/// Judged this long after the trim.
pub const JUDGE_AFTER_MS: u64 = 60_000;
/// Taking back this share of the trimmed memory counts as a wrong guess.
pub const REGROWN_BAD: f64 = 0.35;
const FIRST_REST_MS: u64 = 15 * 60_000;
const MAX_STRIKES: u32 = 7;
const MAX_KEYS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Trim {
    pub t_ms: u64,
    pub before: u64,
    pub after: u64,
}

impl Trim {
    pub fn freed(&self) -> u64 {
        self.before.saturating_sub(self.after)
    }

    /// Share of the trimmed memory that came back.
    pub fn regrown(&self, now_ws: u64) -> f64 {
        let back = now_ws.saturating_sub(self.after) as f64;
        (back / self.freed().max(1) as f64).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Record {
    strikes: u32,
    until_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct TrimCoach {
    map: HashMap<String, Record>,
}

impl TrimCoach {
    pub fn allowed(&self, key: &str, now_ms: u64) -> bool {
        self.map.get(key).is_none_or(|r| now_ms >= r.until_ms)
    }

    /// Learns from a finished trim. Returns whether the guess was right.
    pub fn judge(&mut self, key: &str, t: &Trim, now_ws: u64, now_ms: u64) -> bool {
        let good = t.regrown(now_ws) < REGROWN_BAD;
        if good {
            if let Some(r) = self.map.get_mut(key) {
                r.strikes = r.strikes.saturating_sub(1);
            }
            return true;
        }
        if self.map.len() >= MAX_KEYS && !self.map.contains_key(key) {
            self.map.retain(|_, r| r.until_ms > now_ms);
            if self.map.len() >= MAX_KEYS {
                return false;
            }
        }
        let r = self.map.entry(key.to_string()).or_default();
        r.until_ms = now_ms + (FIRST_REST_MS << r.strikes);
        r.strikes = (r.strikes + 1).min(MAX_STRIKES);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_apps_are_left_alone_for_longer_each_time() {
        let mut c = TrimCoach::default();
        let t = Trim {
            t_ms: 0,
            before: 1000,
            after: 100,
        };
        assert!(c.judge("quiet", &t, 150, 0) && c.allowed("quiet", 0));
        assert!(!c.judge("busy", &t, 900, 0));
        assert!(!c.allowed("busy", FIRST_REST_MS - 1) && c.allowed("busy", FIRST_REST_MS));
        assert!(!c.judge("busy", &t, 900, FIRST_REST_MS));
        assert!(!c.allowed("busy", FIRST_REST_MS * 3 - 1));
        for _ in 0..50 {
            c.judge("busy", &t, 900, 0);
        }
        assert!(c.allowed("busy", FIRST_REST_MS << MAX_STRIKES));
    }
}
