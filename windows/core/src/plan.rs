//! Decides which speculative work is worth doing (proactive-engine §5).
//! Every guess is priced in milliseconds of waiting: what the user saves if it
//! is right, against what the disk does for nothing if it is wrong.

use crate::apps::{AppId, Level};

/// Background disk time counts for less than time the user spends waiting.
pub const WASTE_WEIGHT: f64 = 0.25;
/// Most apps prepared in one round.
pub const MAX_PICKS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bet {
    pub app: AppId,
    /// Chance that the app is used before the bet expires.
    pub p: f64,
    /// Disk time this moves off the user's path, ms.
    pub ms: f64,
    pub bytes: u64,
    pub level: Level,
    pub deopt: u8,
}

impl Bet {
    /// Expected milliseconds saved, net of wasted work.
    pub fn value(&self) -> f64 {
        // Each wrong guess in a row doubles the price of the next one.
        let waste = WASTE_WEIGHT * (1u32 << self.deopt) as f64;
        self.ms * (self.p - (1.0 - self.p) * waste)
    }
}

/// The best bets that fit in `budget` bytes, best value per byte first.
pub fn choose(mut bets: Vec<Bet>, mut budget: u64) -> Vec<Bet> {
    bets.retain(|b| b.level > Level::Cold && b.bytes > 0 && b.value() > 0.0);
    bets.sort_by(|a, b| (b.value() / b.bytes as f64).total_cmp(&(a.value() / a.bytes as f64)));
    bets.retain(|b| {
        let fits = b.bytes <= budget;
        if fits {
            budget -= b.bytes;
        }
        fits
    });
    bets.truncate(MAX_PICKS);
    bets
}

/// A bet is settled after this many app switches (the span `p` was computed for).
pub const SETTLE_SWITCHES: u32 = 3;
/// After this long without enough switches it is void: nobody was there.
pub const VOID_AFTER_MS: u64 = 60 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Open {
    pub app: AppId,
    pub t_ms: u64,
    switches: u32,
}

/// The bets that are still open.
#[derive(Clone, Debug, Default)]
pub struct Book {
    open: Vec<Open>,
}

impl Book {
    pub fn place(&mut self, app: AppId, t_ms: u64) {
        if !self.has(app) {
            self.open.push(Open {
                app,
                t_ms,
                switches: 0,
            });
        }
    }

    pub fn has(&self, app: AppId) -> bool {
        self.open.iter().any(|o| o.app == app)
    }

    pub fn cancel(&mut self, app: AppId) {
        self.open.retain(|o| o.app != app);
    }

    /// The user switched to `app`. Returns the bets this settles, each with
    /// whether it was right.
    pub fn switched(&mut self, app: AppId) -> Vec<(Open, bool)> {
        let mut done = Vec::new();
        self.open.retain_mut(|o| {
            o.switches += 1;
            let hit = o.app == app;
            let settled = hit || o.switches >= SETTLE_SWITCHES;
            if settled {
                done.push((*o, hit));
            }
            !settled
        });
        done
    }

    pub fn drop_void(&mut self, now_ms: u64) {
        self.open
            .retain(|o| now_ms.saturating_sub(o.t_ms) < VOID_AFTER_MS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bet(app: AppId, p: f64, ms: f64, mib: u64) -> Bet {
        Bet {
            app,
            p,
            ms,
            bytes: mib << 20,
            level: Level::Warm,
            deopt: 0,
        }
    }

    #[test]
    fn takes_what_pays_and_fits() {
        let v = choose(
            vec![
                bet(0, 0.9, 1000.0, 400),
                bet(1, 0.1, 1000.0, 10), // too unlikely: 0.1 < 0.9 × 0.25
                bet(2, 0.5, 300.0, 50),
                bet(3, 0.9, 1000.0, 5000), // does not fit
            ],
            600 << 20,
        );
        assert_eq!(v.iter().map(|b| b.app).collect::<Vec<_>>(), [2, 0]);
    }

    #[test]
    fn wrong_guesses_raise_the_bar() {
        let mut b = bet(0, 0.4, 1000.0, 10);
        assert!(b.value() > 0.0);
        b.deopt = 2;
        assert!(b.value() < 0.0);
        b.p = 0.9;
        assert!(b.value() > 0.0);
        b.level = Level::Cold;
        assert!(choose(vec![b], u64::MAX).is_empty());
    }

    #[test]
    fn bets_settle_on_use_or_after_enough_switches() {
        let mut b = Book::default();
        b.place(1, 0);
        b.place(2, 0);
        assert!(b.switched(9).is_empty());
        let s = b.switched(1);
        assert_eq!((s.len(), s[0].0.app, s[0].1), (1, 1, true));
        let s = b.switched(9);
        assert_eq!((s.len(), s[0].0.app, s[0].1), (1, 2, false));
        // Time alone never counts as a wrong guess.
        b.place(3, 0);
        b.drop_void(VOID_AFTER_MS);
        assert!(!b.has(3) && b.switched(9).is_empty());
    }
}
