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
}
