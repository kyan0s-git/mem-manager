//! The proactive half of the engine (docs/architecture/proactive-engine.md):
//! learns which apps are used when, and has them in memory before they are
//! opened. Decisions are made here, on the worker thread; anything that reads
//! the disk runs on a short-lived helper thread.

use crate::config::Config;
use crate::nt;
use crate::procs::{Proc, ProcTable, filetime_now};
use crate::shared::{Command, Shared};
use crate::sysmem::SysReading;
use crate::util::now_ms;
use crate::warm;
use crate::winactions as wa;
use memmanager_core::apps::{AppId, AppModel, Clock, Level, slot, threshold_scale};
use memmanager_core::plan::{Bet, Book, SETTLE_SWITCHES, choose};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use windows::Win32::System::SystemInformation::GetLocalTime;

const MIB: u64 = 1 << 20;
/// An app counts as used once it has been in front this long (not while Alt+Tab-ing past it).
const DWELL_MS: u64 = 2_500;
/// Profiles are taken this long after an app starts, when its launch is over.
const SETTLED_S: u64 = 20;
const REFRESH_MIN: f64 = 7.0 * 24.0 * 60.0;
const MAX_PROFILE: u64 = 400 * MIB;
const PLAN_EVERY_MS: u64 = 5 * 60_000;
/// An app found to be in memory already is not looked at again for this long.
const RECHECK_MS: u64 = 20 * 60_000;
const RETRY_MS: u64 = 5_000;
const SAVE_EVERY_MS: u64 = 10 * 60_000;
/// Less missing memory than this is not worth fetching ahead.
const MIN_ABSENT: u64 = 64 * MIB;
/// Switching to an app with this much missing memory fetches it in bulk at once.
const RUSH_ABSENT: u64 = 128 * MIB;
/// Disk time assumed until a real run has measured it, ms per MiB.
const GUESS_MS_PER_MIB: f64 = 1.0;
/// A busier disk than this (pages read per second) is left alone.
const DISK_BUSY: f64 = 500.0;
/// Hosts the windows of many different apps, so it says nothing about any of them.
const SHARED_HOSTS: &[&str] = &["applicationframehost.exe", "lockapp.exe", "logonui.exe"];

#[derive(Debug)]
pub enum Job {
    Capture {
        key: String,
        pids: Vec<u32>,
    },
    Warm {
        id: AppId,
        key: String,
        why: String,
        prio: u32,
    },
    SwapIn {
        id: Option<AppId>,
        key: String,
        pids: Vec<u32>,
        why: String,
        max: u64,
        prio: u32,
    },
    Reserve(u64),
}

#[derive(Clone, Debug)]
pub enum Done {
    Captured {
        key: String,
        bytes: u64,
    },
    /// `read` is what really came from disk; the rest was already in memory.
    Prepared {
        id: Option<AppId>,
        key: String,
        why: String,
        read: u64,
        ms: f64,
        files: bool,
    },
}

/// Something to show in the activity log.
pub enum Event {
    New {
        title: String,
        why: String,
        detail: String,
    },
    /// Adds the outcome to the newest entry with this title.
    Outcome { title: String, text: String },
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    running: bool,
}

struct Helper {
    q: Arc<Mutex<Queue>>,
    shared: Arc<Shared>,
    dir: Option<PathBuf>,
}

impl Helper {
    fn idle(&self) -> bool {
        self.q.lock().is_ok_and(|q| !q.running)
    }

    fn push(&self, job: Job) {
        let Ok(mut q) = self.q.lock() else { return };
        q.jobs.push_back(job);
        if q.running {
            return;
        }
        let (q2, shared, dir) = (self.q.clone(), self.shared.clone(), self.dir.clone());
        q.running = thread(move || {
            loop {
                let job = {
                    let Ok(mut q) = q2.lock() else { return };
                    match q.jobs.pop_front() {
                        Some(j) => j,
                        None => {
                            q.running = false;
                            return;
                        }
                    }
                };
                if let Some(d) = run(job, dir.as_deref()) {
                    shared.send(Command::Done(d));
                }
            }
        });
        if !q.running {
            q.jobs.clear();
        }
    }

    /// Runs next to whatever else is queued: the user is waiting for this one.
    fn rush(&self, job: Job) {
        let shared = self.shared.clone();
        thread(move || {
            if let Some(d) = run(job, None) {
                shared.send(Command::Done(d));
            }
        });
    }
}

fn thread(f: impl FnOnce() + Send + 'static) -> bool {
    std::thread::Builder::new()
        .name("prepare".into())
        .stack_size(256 << 10)
        .spawn(f)
        .is_ok()
}

fn pages_read() -> u32 {
    nt::perf_info().map_or(0, |p| p.page_read_count)
}

/// Runs `f`; returns bytes read from disk meanwhile (by anyone) and the time in ms.
fn measured(f: impl FnOnce()) -> (u64, f64) {
    let (p0, t0) = (pages_read(), std::time::Instant::now());
    f();
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    (pages_read().wrapping_sub(p0) as u64 * warm::PAGE, ms)
}

fn run(job: Job, dir: Option<&Path>) -> Option<Done> {
    match job {
        Job::Capture { key, pids } => {
            let mut files = Vec::new();
            wa::background(wa::MEMORY_PRIORITY_LOW, || {
                for pid in pids {
                    warm::merge(&mut files, warm::capture(pid));
                }
            });
            let bytes = files.iter().map(|f| f.bytes()).sum::<u64>();
            if bytes == 0 || bytes > MAX_PROFILE {
                return None;
            }
            write(&profile_path(dir?, &key), &warm::serialize(&files)).ok()?;
            Some(Done::Captured { key, bytes })
        }
        Job::Warm { id, key, why, prio } => {
            let text = std::fs::read_to_string(profile_path(dir?, &key)).unwrap_or_default();
            let files = warm::parse(&text, MAX_PROFILE);
            drop(text);
            let (read, ms) = measured(|| {
                wa::background(prio, || {
                    for f in &files {
                        warm::warm_file(f);
                    }
                })
            });
            Some(Done::Prepared {
                id: Some(id),
                key,
                why,
                read,
                ms,
                files: true,
            })
        }
        Job::SwapIn {
            id,
            key,
            pids,
            why,
            max,
            prio,
        } => {
            let all = || {
                let mut left = max;
                for pid in pids {
                    left = left.saturating_sub(warm::swap_in(pid, left));
                }
            };
            let (read, ms) = measured(|| {
                if id.is_some() {
                    wa::background(prio, all)
                } else {
                    all()
                }
            });
            Some(Done::Prepared {
                id,
                key,
                why,
                read,
                ms,
                files: false,
            })
        }
        Job::Reserve(bytes) => {
            wa::background(wa::MEMORY_PRIORITY_LOW, || wa::make_reserve(bytes));
            None
        }
    }
}

fn profile_path(dir: &Path, key: &str) -> PathBuf {
    // FNV-1a: image names can hold characters a file name should not.
    let h = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    dir.join(format!("{h:016x}.txt"))
}

/// Replaces a file in one step, so a crash never leaves half of it. Fails if the
/// folder is gone: then the user turned learning off.
fn write(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// What is known about an app's stored profile.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Meta {
    bytes: u64,
    captured_min: f64,
    /// Measured disk time of a cold read; 0 until known.
    ms: f64,
}

pub fn clock() -> Clock {
    let t = unsafe { GetLocalTime() };
    Clock {
        min: filetime_now() as f64 / 600_000_000.0,
        slot: slot(t.wHour as u32, t.wDayOfWeek == 0 || t.wDayOfWeek == 6),
    }
}

/// The state of the system that a plan depends on.
pub struct Ctx<'a> {
    pub procs: &'a ProcTable,
    pub cfg: &'a Config,
    pub r: &'a SysReading,
    /// Nothing argues against background work: normal pressure, on power, no game, not paused.
    pub calm: bool,
    pub paused: bool,
}

pub struct Proactive {
    model: AppModel,
    meta: HashMap<String, Meta>,
    book: Book,
    helper: Helper,
    /// Foreground process waiting out the dwell time.
    candidate: Option<(u32, u64)>,
    current: String,
    capture: Option<(String, u64)>,
    rushed: VecDeque<(u32, u64)>,
    /// Apps found to be in memory already, and when.
    resident: HashMap<AppId, u64>,
    /// Accept processes outside a user session (the lab runs as a service).
    pub any_session: bool,
    next_plan_ms: u64,
    last_save_ms: u64,
    dirty: bool,
}

impl Proactive {
    pub fn default_dir() -> Option<PathBuf> {
        Some(Config::path()?.with_file_name("apps"))
    }

    pub fn new(shared: Arc<Shared>, dir: Option<PathBuf>, now: u64) -> Proactive {
        if let Some(d) = &dir {
            let _ = std::fs::create_dir_all(d);
        }
        let text = dir
            .as_ref()
            .and_then(|d| std::fs::read_to_string(d.join("model.txt")).ok())
            .unwrap_or_default();
        Proactive {
            model: AppModel::parse(&text),
            meta: parse_meta(&text),
            book: Book::default(),
            helper: Helper {
                q: Arc::default(),
                shared,
                dir,
            },
            candidate: None,
            current: String::new(),
            capture: None,
            rushed: VecDeque::new(),
            resident: HashMap::new(),
            any_session: false,
            next_plan_ms: now + 20_000,
            last_save_ms: now,
            dirty: false,
        }
    }

    /// Deletes everything that was learned.
    pub fn forget(self) {
        if let Some(d) = &self.helper.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Hits and misses so far.
    pub fn score(&self) -> (u32, u32) {
        self.model
            .apps()
            .iter()
            .fold((0, 0), |(h, m), a| (h + a.hits, m + a.misses))
    }

    pub fn reserve(&self, bytes: u64) {
        self.helper.push(Job::Reserve(bytes));
    }

    /// Chance that the app comes to the front within the next few switches.
    pub fn soon(&self, key: &str) -> f64 {
        let Some(id) = self.model.find(key) else {
            return 0.0;
        };
        self.model
            .predict(clock())
            .iter()
            .find(|(i, _)| *i == id)
            .map_or(0.0, |(_, p)| AppModel::soon(*p, SETTLE_SWITCHES))
    }

    /// The foreground window changed.
    pub fn foreground(&mut self, pid: u32, c: &Ctx, now: u64) {
        self.candidate = c.cfg.learn.then_some((pid, now));
        let Some(p) = c
            .procs
            .map
            .get(&pid)
            .filter(|p| eligible(p, c.cfg, self.any_session))
        else {
            return;
        };
        // Windows would bring this memory back one small read at a time.
        self.rushed
            .retain(|(_, t)| now.saturating_sub(*t) < 120_000);
        let room = (c.r.free_zero + c.r.standby) / 2;
        if c.cfg.learn
            && !c.paused
            && p.absent() >= RUSH_ABSENT
            && p.absent() <= room
            && !self.rushed.iter().any(|(q, _)| *q == pid)
        {
            self.rushed.push_back((pid, now));
            self.helper.rush(Job::SwapIn {
                id: None,
                key: p.key.clone(),
                pids: vec![pid],
                why: "You switched to it while its memory was on disk".into(),
                max: p.absent(),
                prio: wa::MEMORY_PRIORITY_NORMAL,
            });
        }
    }

    /// When `tick` next has something to do.
    pub fn next_due(&self) -> u64 {
        let c = self.candidate.map_or(u64::MAX, |(_, t)| t + DWELL_MS);
        let p = self.capture.as_ref().map_or(u64::MAX, |(_, t)| *t);
        c.min(p)
    }

    pub fn tick(&mut self, c: &Ctx, now: u64) -> Vec<Event> {
        let mut ev = Vec::new();
        if !c.cfg.learn {
            return ev;
        }
        if let Some((pid, t)) = self.candidate {
            if now.saturating_sub(t) >= DWELL_MS {
                self.candidate = None;
                if let Some(p) = c
                    .procs
                    .map
                    .get(&pid)
                    .filter(|p| eligible(p, c.cfg, self.any_session))
                {
                    self.used(p, now, &mut ev);
                }
            }
        }
        if self.capture.as_ref().is_some_and(|(_, t)| now >= *t) {
            if let Some((key, _)) = self.capture.take() {
                let pids: Vec<u32> = running(c.procs, &key).map(|p| p.pid).take(32).collect();
                if !pids.is_empty() {
                    self.helper.push(Job::Capture { key, pids });
                }
            }
        }
        self.book.drop_void(now);
        if now >= self.next_plan_ms {
            let ready = c.calm && self.helper.idle() && c.r.hard_fault_rate <= DISK_BUSY;
            self.next_plan_ms = now + if ready { PLAN_EVERY_MS } else { RETRY_MS };
            if ready {
                self.plan(c, now);
            }
        }
        if self.dirty && now.saturating_sub(self.last_save_ms) >= SAVE_EVERY_MS {
            self.save(now);
        }
        ev
    }

    fn used(&mut self, p: &Proc, now: u64, ev: &mut Vec<Event>) {
        if p.key == self.current {
            return;
        }
        self.current = p.key.clone();
        self.dirty = true;
        let clock = clock();
        let age_s = (filetime_now() - p.create_time).max(0) as u64 / 10_000_000;
        let fresh = age_s < 60;
        let id = self.model.activate(&p.key, fresh, clock);
        for (bet, hit) in self.book.switched(id) {
            self.model.judge(bet.app, hit);
            if let Some(a) = self.model.get(bet.app) {
                let text = if hit {
                    let min = now.saturating_sub(bet.t_ms) / 60_000;
                    match min {
                        0 => "used within a minute".to_string(),
                        m => format!("used {m} min later"),
                    }
                } else {
                    "not used this time".to_string()
                };
                ev.push(Event::Outcome {
                    title: title(&a.key),
                    text,
                });
            }
        }
        let due = match self.meta.get(&p.key) {
            None => true,
            Some(m) => fresh && clock.min - m.captured_min > REFRESH_MIN,
        };
        if due {
            let wait = SETTLED_S.saturating_sub(age_s) * 1000;
            self.capture = Some((p.key.clone(), now + wait));
        }
        // What comes next depends on what is in front now.
        self.next_plan_ms = now;
    }

    fn plan(&mut self, c: &Ctx, now: u64) {
        self.resident
            .retain(|_, t| now.saturating_sub(*t) < RECHECK_MS);
        let clock = clock();
        let avail = c.r.free_zero + c.r.standby;
        let scale = threshold_scale(avail as f64 / c.r.total.max(1) as f64);
        // Never trade useful cache for a guess: only free and low-priority memory.
        let spare = if c.r.has_lists {
            let low: usize = c.r.lists.standby_by_priority[..4].iter().sum();
            c.r.free_zero + low as u64 * warm::PAGE
        } else {
            avail / 2
        };
        let budget = (c.r.total / 10).min(spare / 2);
        let mut bets = Vec::new();
        let mut chance = HashMap::new();
        for (id, p1) in self.model.predict(clock).into_iter().take(8) {
            let Some(a) = self.model.get(id) else {
                continue;
            };
            if self.book.has(id) || self.resident.contains_key(&id) || c.cfg.is_excluded(&a.key) {
                continue;
            }
            let mut here = running(c.procs, &a.key).peekable();
            let (ms, bytes) = if here.peek().is_some() {
                let b: u64 = here.map(|p| p.absent()).filter(|b| *b >= MIN_ABSENT).sum();
                (b as f64 / MIB as f64 * GUESS_MS_PER_MIB, b)
            } else {
                let m = self.meta.get(&a.key).copied().unwrap_or_default();
                let guess = m.bytes as f64 / MIB as f64 * GUESS_MS_PER_MIB;
                (if m.ms > 0.0 { m.ms } else { guess }, m.bytes)
            };
            let p = AppModel::soon(p1, SETTLE_SWITCHES);
            chance.insert(id, p);
            bets.push(Bet {
                app: id,
                p,
                ms,
                bytes,
                level: self.model.level(id, clock, scale),
                deopt: a.deopt,
            });
        }
        for b in choose(bets, budget) {
            let Some(a) = self.model.get(b.app) else {
                continue;
            };
            self.book.place(b.app, now);
            let prio = match b.level {
                Level::Hot => wa::MEMORY_PRIORITY_NORMAL,
                _ => wa::MEMORY_PRIORITY_MEDIUM,
            };
            // A few days of habits never make anything certain.
            let pct = (chance.get(&b.app).copied().unwrap_or(0.0) * 100.0).min(95.0);
            let why = if self.current.is_empty() {
                format!("You often use it at this time of day ({pct:.0}% likely next)")
            } else {
                let cur = crate::util::display_name(&self.current);
                format!("You often go to it after {cur} ({pct:.0}% likely soon)")
            };
            let pids: Vec<u32> = running(c.procs, &a.key)
                .filter(|p| p.absent() >= MIN_ABSENT)
                .map(|p| p.pid)
                .collect();
            self.helper.push(if pids.is_empty() {
                Job::Warm {
                    id: b.app,
                    key: a.key.clone(),
                    why,
                    prio,
                }
            } else {
                Job::SwapIn {
                    id: Some(b.app),
                    key: a.key.clone(),
                    pids,
                    why,
                    max: b.bytes,
                    prio,
                }
            });
        }
    }

    pub fn done(&mut self, d: Done, now: u64) -> Option<Event> {
        self.dirty = true;
        match d {
            Done::Captured { key, bytes } => {
                let m = self.meta.entry(key).or_default();
                m.bytes = bytes;
                m.captured_min = clock().min;
                None
            }
            Done::Prepared {
                id,
                key,
                why,
                read,
                ms,
                files,
            } => {
                let m = self.meta.get_mut(&key);
                let whole = m.as_ref().map_or(0, |m| m.bytes);
                if files && read * 2 >= whole {
                    if let Some(m) = m {
                        m.ms = if m.ms > 0.0 { (m.ms + ms) / 2.0 } else { ms };
                    }
                }
                // Already in memory: nothing was done, so there is nothing to
                // be right or wrong about.
                if read < 8 * MIB {
                    if let Some(id) = id {
                        self.book.cancel(id);
                        self.resident.insert(id, now);
                    }
                    return None;
                }
                let name = crate::util::display_name(&key);
                let size = crate::util::fmt_bytes(read);
                let s = ms / 1000.0;
                Some(Event::New {
                    title: if id.is_some() {
                        title(&key)
                    } else {
                        format!("Brought {name} back quickly")
                    },
                    why,
                    detail: format!("{size} read from disk in {s:.1} s"),
                })
            }
        }
    }

    pub fn save(&mut self, now: u64) {
        use std::fmt::Write as _;
        self.last_save_ms = now;
        self.dirty = false;
        let Some(dir) = &self.helper.dir else { return };
        let model = &self.model;
        self.meta.retain(|k, _| {
            let keep = model.find(k).is_some();
            if !keep {
                let _ = std::fs::remove_file(profile_path(dir, k));
            }
            keep
        });
        let mut s = self.model.serialize();
        for (k, m) in &self.meta {
            let _ = writeln!(
                s,
                "profile\t{k}\t{}\t{:.0}\t{:.1}",
                m.bytes, m.captured_min, m.ms
            );
        }
        let _ = write(&dir.join("model.txt"), &s);
    }

    pub fn shutdown(&mut self, cfg: &Config) {
        if self.dirty && cfg.learn {
            self.save(now_ms());
        }
    }
}

fn title(key: &str) -> String {
    format!("Prepared {}", crate::util::display_name(key))
}

fn running<'a>(procs: &'a ProcTable, key: &'a str) -> impl Iterator<Item = &'a Proc> {
    procs.map.values().filter(move |p| p.key == key)
}

fn eligible(p: &Proc, cfg: &Config, any_session: bool) -> bool {
    (p.session != 0 || any_session)
        && !p.is_critical()
        && !cfg.is_excluded(&p.key)
        && !SHARED_HOSTS.contains(&p.key.as_str())
}

fn parse_meta(text: &str) -> HashMap<String, Meta> {
    let num = |s: Option<&str>| -> Option<f64> {
        s?.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    text.lines()
        .filter_map(|l| l.strip_prefix("profile\t"))
        .filter_map(|l| {
            let mut f = l.split('\t');
            let key = f.next()?.to_string();
            let m = Meta {
                bytes: num(f.next())?.min(MAX_PROFILE as f64) as u64,
                captured_min: num(f.next())?,
                ms: num(f.next())?.min(60_000.0),
            };
            Some((key, m))
        })
        .take(memmanager_core::apps::MAX_APPS)
        .collect()
}
