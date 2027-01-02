//! Learns which apps are hot and which one comes next (proactive-engine §2–3).
//!
//! The model borrows from a JIT compiler. Counters with decay promote an app
//! from cold to warm to hot, memory pressure raises the thresholds, and a guess
//! that turns out wrong is "deoptimised": it needs a better reason next time.
//! The next app is predicted from short switch histories, backing off from two
//! apps of context to one to overall popularity (prediction by partial matching).

pub type AppId = u16;

pub const MAX_APPS: usize = 64;
pub const MAX_CONTEXTS: usize = 256;
pub const MAX_SUCCESSORS: usize = 8;
/// Heat halves every three days without use.
pub const HALF_LIFE_MIN: f64 = 3.0 * 24.0 * 60.0;
/// Counts in one context are halved at this total, so new habits win.
const CONTEXT_LIMIT: f64 = 32.0;
/// Doubt that a context starts with: three sightings are not yet a habit.
const PRIOR: f64 = 2.0;
pub const WARM_AT: f64 = 2.0;
pub const HOT_AT: f64 = 8.0;
const MAX_DEOPT: u8 = 4;
/// Four-hour slots, weekdays and weekends apart.
pub const SLOTS: usize = 12;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[default]
    Cold,
    Warm,
    Hot,
}

/// Local wall-clock time, as far as the model needs it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Clock {
    /// Minutes since any fixed origin.
    pub min: f64,
    /// 0..SLOTS, see [`slot`].
    pub slot: usize,
}

/// Habit slot for an hour (0..24) and day type.
pub fn slot(hour: u32, weekend: bool) -> usize {
    (hour as usize % 24) / 4 + if weekend { 6 } else { 0 }
}

#[derive(Clone, Debug, PartialEq)]
pub struct App {
    pub key: String,
    heat: f64,
    heat_min: f64,
    /// How often it was used per habit slot.
    pub slots: [f32; SLOTS],
    /// Consecutive wrong guesses, capped (0 = trusted).
    pub deopt: u8,
    pub hits: u32,
    pub misses: u32,
}

impl App {
    /// Heat now, after decay.
    pub fn heat(&self, now: Clock) -> f64 {
        self.heat * 0.5f64.powf((now.min - self.heat_min).max(0.0) / HALF_LIFE_MIN)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Context {
    /// (app before, current app); `NONE` before = first-order context.
    key: (AppId, AppId),
    next: Vec<(AppId, f32)>,
    used_min: f64,
}

const NONE: AppId = AppId::MAX;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppModel {
    apps: Vec<App>,
    contexts: Vec<Context>,
    /// Current and previous app in front.
    cur: Option<AppId>,
    prev: Option<AppId>,
}

/// Scales promotion thresholds with memory load, as HotSpot does when its code
/// cache fills up: 1 while at least a quarter of RAM is available, 4 at zero.
pub fn threshold_scale(available_frac: f64) -> f64 {
    let short = (1.0 - available_frac / 0.25).clamp(0.0, 1.0);
    4f64.powf(short)
}

impl AppModel {
    pub fn apps(&self) -> &[App] {
        &self.apps
    }

    pub fn get(&self, id: AppId) -> Option<&App> {
        self.apps.get(id as usize)
    }

    pub fn find(&self, key: &str) -> Option<AppId> {
        self.apps
            .iter()
            .position(|a| a.key == key)
            .map(|i| i as AppId)
    }

    pub fn level(&self, id: AppId, now: Clock, scale: f64) -> Level {
        match self.get(id).map_or(0.0, |a| a.heat(now)) / scale {
            h if h >= HOT_AT => Level::Hot,
            h if h >= WARM_AT => Level::Warm,
            _ => Level::Cold,
        }
    }

    /// An app came to the front. `launched`: it was not running before.
    pub fn activate(&mut self, key: &str, launched: bool, now: Clock) -> AppId {
        let id = self.intern(key, now);
        if self.cur == Some(id) {
            return id;
        }
        let a = &mut self.apps[id as usize];
        a.heat = a.heat(now) + if launched { 1.0 } else { 0.25 };
        a.heat_min = now.min;
        let s = &mut a.slots[now.slot % SLOTS];
        *s += 1.0;
        if *s >= 64.0 {
            a.slots.iter_mut().for_each(|v| *v /= 2.0);
        }
        if let Some(c) = self.cur {
            self.learn((NONE, c), id, now);
            if let Some(p) = self.prev {
                self.learn((p, c), id, now);
            }
        }
        self.prev = self.cur;
        self.cur = Some(id);
        id
    }

    fn intern(&mut self, key: &str, now: Clock) -> AppId {
        if let Some(id) = self.find(key) {
            return id;
        }
        let app = App {
            key: key.to_string(),
            heat: 0.0,
            heat_min: now.min,
            slots: [0.0; SLOTS],
            deopt: 0,
            hits: 0,
            misses: 0,
        };
        if self.apps.len() < MAX_APPS {
            self.apps.push(app);
            return (self.apps.len() - 1) as AppId;
        }
        // Replace the coldest app that is not part of the current context.
        let id = (0..self.apps.len())
            .filter(|&i| Some(i as AppId) != self.cur && Some(i as AppId) != self.prev)
            .min_by(|&a, &b| self.apps[a].heat(now).total_cmp(&self.apps[b].heat(now)))
            .unwrap_or(0);
        self.apps[id] = app;
        let id = id as AppId;
        self.contexts.retain(|c| c.key.0 != id && c.key.1 != id);
        for c in &mut self.contexts {
            c.next.retain(|n| n.0 != id);
        }
        id
    }

    fn learn(&mut self, key: (AppId, AppId), next: AppId, now: Clock) {
        let i = match self.contexts.iter().position(|c| c.key == key) {
            Some(i) => i,
            None => {
                if self.contexts.len() >= MAX_CONTEXTS {
                    let old = (0..self.contexts.len())
                        .min_by(|&a, &b| {
                            self.contexts[a]
                                .used_min
                                .total_cmp(&self.contexts[b].used_min)
                        })
                        .unwrap_or(0);
                    self.contexts.swap_remove(old);
                }
                self.contexts.push(Context {
                    key,
                    next: Vec::new(),
                    used_min: now.min,
                });
                self.contexts.len() - 1
            }
        };
        let c = &mut self.contexts[i];
        c.used_min = now.min;
        match c.next.iter_mut().find(|n| n.0 == next) {
            Some(n) => n.1 += 1.0,
            None => {
                if c.next.len() >= MAX_SUCCESSORS {
                    let rare = (0..c.next.len())
                        .min_by(|&a, &b| c.next[a].1.total_cmp(&c.next[b].1))
                        .unwrap_or(0);
                    c.next.swap_remove(rare);
                }
                c.next.push((next, 1.0));
            }
        }
        if c.next.iter().map(|n| n.1 as f64).sum::<f64>() > CONTEXT_LIMIT {
            c.next.iter_mut().for_each(|n| n.1 /= 2.0);
        }
    }

    /// Probability that each app is the next one in front, most likely first.
    pub fn predict(&self, now: Clock) -> Vec<(AppId, f64)> {
        let mut p = vec![0.0f64; self.apps.len()];
        let mut left = 1.0;
        let orders = [self.prev.zip(self.cur), self.cur.map(|c| (NONE, c))];
        for key in orders.into_iter().flatten() {
            let Some(c) = self.contexts.iter().find(|c| c.key == key) else {
                continue;
            };
            let total: f64 = c.next.iter().map(|n| n.1 as f64).sum();
            // Escape mass: how often this context saw something new.
            let d = c.next.len() as f64;
            for n in &c.next {
                p[n.0 as usize] += left * n.1 as f64 / (total + d + PRIOR);
            }
            left *= (d + PRIOR) / (total + d + PRIOR);
        }
        // Order 0: overall heat, shifted towards what is usual at this time.
        let weight: Vec<f64> = self
            .apps
            .iter()
            .enumerate()
            .map(|(i, a)| {
                if self.cur == Some(i as AppId) {
                    return 0.0;
                }
                let all: f32 = a.slots.iter().sum();
                let here = a.slots[now.slot % SLOTS];
                let usual = (here as f64 + 0.5) / (all as f64 + 0.5 * SLOTS as f64);
                a.heat(now) * usual
            })
            .collect();
        let sum: f64 = weight.iter().sum();
        if sum > 0.0 {
            for (q, w) in p.iter_mut().zip(&weight) {
                *q += left * w / sum;
            }
        }
        let mut v: Vec<(AppId, f64)> = p
            .into_iter()
            .enumerate()
            .filter(|(_, q)| *q > 0.0)
            .map(|(i, q)| (i as AppId, q))
            .collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }

    /// Chance that `id` is used within the next few switches, given the chance
    /// that it is the very next one.
    pub fn soon(p_next: f64, switches: u32) -> f64 {
        1.0 - (1.0 - p_next.clamp(0.0, 1.0)).powi(switches as i32)
    }

    /// Records how a guess about an app turned out.
    pub fn judge(&mut self, id: AppId, used: bool) {
        if let Some(a) = self.apps.get_mut(id as usize) {
            if used {
                a.hits += 1;
                a.deopt = 0;
            } else {
                a.misses += 1;
                a.deopt = (a.deopt + 1).min(MAX_DEOPT);
            }
        }
    }

    // --- persistence -----------------------------------------------------

    /// One line per record; the format is versioned by its caller.
    pub fn serialize(&self) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        for a in &self.apps {
            let slots: Vec<String> = a.slots.iter().map(|v| format!("{v}")).collect();
            let _ = writeln!(
                s,
                "app\t{}\t{:.4}\t{:.1}\t{}\t{}\t{}\t{}",
                a.key,
                a.heat,
                a.heat_min,
                a.deopt,
                a.hits,
                a.misses,
                slots.join(",")
            );
        }
        for c in &self.contexts {
            let next: Vec<String> = c.next.iter().map(|n| format!("{}:{}", n.0, n.1)).collect();
            let _ = writeln!(
                s,
                "ctx\t{}\t{}\t{:.1}\t{}",
                c.key.0,
                c.key.1,
                c.used_min,
                next.join(",")
            );
        }
        s
    }

    /// Reads what `serialize` wrote. Damaged records are dropped.
    pub fn parse(text: &str) -> AppModel {
        let num = |s: Option<&&str>| -> Option<f64> {
            s?.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
        };
        let mut m = AppModel::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            match f.first() {
                Some(&"app") if m.apps.len() < MAX_APPS => {
                    // Ids are positions, so a damaged app keeps its place.
                    let mut a = App {
                        key: f.get(1).unwrap_or(&"").to_string(),
                        heat: num(f.get(2)).unwrap_or(0.0),
                        heat_min: num(f.get(3)).unwrap_or(0.0),
                        slots: [0.0; SLOTS],
                        deopt: num(f.get(4)).map_or(0, |v| v.min(MAX_DEOPT as f64) as u8),
                        hits: num(f.get(5)).unwrap_or(0.0) as u32,
                        misses: num(f.get(6)).unwrap_or(0.0) as u32,
                    };
                    for (d, v) in a.slots.iter_mut().zip(f.get(7).unwrap_or(&"").split(',')) {
                        *d = num(Some(&v)).unwrap_or(0.0).min(64.0) as f32;
                    }
                    m.apps.push(a);
                }
                Some(&"ctx") if m.contexts.len() < MAX_CONTEXTS => {
                    let n = m.apps.len();
                    let id = |s: Option<&&str>| s.and_then(|v| v.parse::<AppId>().ok());
                    let (Some(a), Some(b), Some(t)) = (id(f.get(1)), id(f.get(2)), num(f.get(3)))
                    else {
                        continue;
                    };
                    if (a as usize >= n && a != NONE) || b as usize >= n {
                        continue;
                    }
                    let next = f
                        .get(4)
                        .unwrap_or(&"")
                        .split(',')
                        .filter_map(|e| {
                            let (i, c) = e.split_once(':')?;
                            let i: AppId = i.parse().ok()?;
                            let c = num(Some(&c))?.min(CONTEXT_LIMIT);
                            ((i as usize) < n).then_some((i, c as f32))
                        })
                        .take(MAX_SUCCESSORS)
                        .collect();
                    m.contexts.push(Context {
                        key: (a, b),
                        next,
                        used_min: t,
                    });
                }
                _ => {}
            }
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(min: f64) -> Clock {
        Clock { min, slot: 2 }
    }

    #[test]
    fn heat_promotes_and_decays() {
        let mut m = AppModel::default();
        for i in 0..9 {
            m.activate("code.exe", true, at(i as f64));
            m.activate("other.exe", false, at(i as f64));
        }
        let id = m.find("code.exe").unwrap();
        assert_eq!(m.level(id, at(9.0), 1.0), Level::Hot);
        // Memory pressure raises the bar.
        assert_eq!(m.level(id, at(9.0), threshold_scale(0.0)), Level::Warm);
        assert_eq!(m.level(id, at(9.0 + 3.0 * HALF_LIFE_MIN), 1.0), Level::Cold);
        assert_eq!(threshold_scale(0.5), 1.0);
    }

    #[test]
    fn learns_a_routine() {
        let mut m = AppModel::default();
        for i in 0..6 {
            for (j, a) in ["mail", "browser", "editor"].iter().enumerate() {
                m.activate(a, true, at((i * 10 + j) as f64));
            }
        }
        m.activate("mail", true, at(100.0));
        let p = m.predict(at(100.0));
        assert_eq!(Some(p[0].0), m.find("browser"));
        assert!(p[0].1 > 0.8, "{p:?}");
        assert!(p.iter().map(|x| x.1).sum::<f64>() < 1.0 + 1e-9);
    }

    #[test]
    fn two_apps_of_context_beat_one() {
        let mut m = AppModel::default();
        // After "b": "c" when coming from "a", "d" when coming from "x".
        for i in 0..8 {
            for (j, a) in ["a", "b", "c", "x", "b", "d"].iter().enumerate() {
                m.activate(a, true, at((i * 10 + j) as f64));
            }
        }
        m.activate("a", true, at(200.0));
        m.activate("b", true, at(201.0));
        assert_eq!(Some(m.predict(at(201.0))[0].0), m.find("c"));
    }

    /// Replays a stream and compares the confidence of the top guess with how
    /// often it came true: (mean confidence, hit rate) over the second half.
    fn calibration(stream: &[usize]) -> (f64, f64) {
        let mut m = AppModel::default();
        let (mut conf, mut hit, mut n) = (0.0, 0.0, 0.0);
        for (i, a) in stream.iter().enumerate() {
            let key = format!("app{a}");
            if i > stream.len() / 2 {
                if let Some(top) = m.predict(at(i as f64)).first() {
                    conf += top.1;
                    hit += (m.get(top.0).unwrap().key == key) as u8 as f64;
                    n += 1.0;
                }
            }
            m.activate(&key, true, at(i as f64));
        }
        (conf / n, hit / n)
    }

    #[test]
    fn confidence_matches_reality() {
        let mut x = 7u64;
        let mut rnd = |n: u64| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            (x >> 33) % n
        };
        // No habit at all: 12 apps at random.
        let mut random = vec![0usize];
        while random.len() < 2000 {
            let a = rnd(12) as usize;
            if random.last() != Some(&a) {
                random.push(a);
            }
        }
        // A routine followed 70% of the time.
        let mut habit = vec![0usize];
        while habit.len() < 2000 {
            let last = *habit.last().unwrap();
            let a = if rnd(10) < 7 {
                (last + 1) % 12
            } else {
                rnd(12) as usize
            };
            if a != last {
                habit.push(a);
            }
        }
        let (c, h) = calibration(&random);
        eprintln!("random: confidence {c:.3}, right {h:.3}");
        assert!(c < 0.3 && c - h < 0.2);
        let (c, h) = calibration(&habit);
        eprintln!("habit: confidence {c:.3}, right {h:.3}");
        assert!(h > 0.6 && (c - h).abs() < 0.15);
    }

    #[test]
    fn stays_bounded_and_round_trips() {
        let mut m = AppModel::default();
        let mut x = 1u64;
        for i in 0..5000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            m.activate(&format!("app{}", (x >> 33) % 100), true, at(i as f64));
        }
        assert!(m.apps.len() <= MAX_APPS && m.contexts.len() <= MAX_CONTEXTS);
        m.judge(3, false);
        let r = AppModel::parse(&m.serialize());
        assert_eq!(r.apps.len(), m.apps.len());
        assert_eq!(r.contexts.len(), m.contexts.len());
        assert_eq!(r.apps[3].deopt, 1);
        assert_eq!(r.serialize(), AppModel::parse(&r.serialize()).serialize());
    }

    #[test]
    fn damaged_files_are_harmless() {
        let m = AppModel::parse(
            "app\tx\tNaN\t-3\t99\nctx\t0\t9\t1\t0:1\nctx\t0\t0\t1\t7:1,0:inf\njunk\n",
        );
        assert_eq!(m.apps.len(), 1);
        assert_eq!(m.contexts.len(), 1);
        assert!(m.contexts[0].next.is_empty());
        let _ = m.predict(at(0.0));
    }
}
