//! Controlled experiments: stock Windows against one proactive intervention at
//! a time. `memmanager.exe --lab[=names] [--out=PATH]`, run elevated.
//!
//! Every experiment alternates the two arms and repeats them, so a one-off
//! disk hiccup cannot decide the result.

use crate::config::Config;
use crate::nt::{self, MemCommand};
use crate::proactive::{Done, Proactive};
use crate::shared::Shared;
use crate::sysmem::SysSampler;
use crate::util::{json_str, now_ms};
use crate::worker::{Engine, self_memory};
use crate::{privilege, procs, warm, winactions as wa};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Memory::{
    SETPROCESSWORKINGSETSIZEEX_FLAGS, SetProcessWorkingSetSizeEx,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
};

const CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
const CHROME_IDLE: &[&str] = &[
    "--headless=new",
    "--no-first-run",
    "--user-data-dir={T}",
    "--remote-debugging-port=0",
    "about:blank",
];
const CHROME_ONCE: &[&str] = &[
    "--headless=new",
    "--no-first-run",
    "--user-data-dir={T}-run",
    "--dump-dom",
    "about:blank",
];
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Child side: a line protocol on stdin/stdout.
pub fn child() -> i32 {
    let mut bufs: Vec<Vec<u8>> = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let (cmd, arg) = line.split_once(' ').unwrap_or((&line, ""));
        let t = Instant::now();
        match cmd {
            "alloc" => {
                let n: u64 = arg.parse().unwrap_or(0);
                let mut b = vec![0u8; (n * MIB) as usize];
                let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ n;
                for page in b.chunks_mut(4096) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    page[..8].copy_from_slice(&x.to_le_bytes());
                }
                bufs.push(b);
            }
            "touch" => {
                let mut s = 0u64;
                for b in &bufs {
                    for p in b.chunks(4096) {
                        s = s.wrapping_add(p[0] as u64);
                    }
                }
                std::hint::black_box(s);
            }
            "free" => bufs.clear(),
            "read" => {
                read_file(Path::new(arg));
            }
            _ => break,
        }
        println!("{:.2}", t.elapsed().as_secs_f64() * 1000.0);
    }
    0
}

fn read_file(p: &Path) {
    if let Ok(mut f) = std::fs::File::open(p) {
        let mut b = vec![0u8; 1 << 20];
        while f.read(&mut b).is_ok_and(|n| n > 0) {}
    }
}

struct Kid {
    c: Child,
    i: ChildStdin,
    o: BufReader<ChildStdout>,
}

impl Kid {
    fn new() -> Kid {
        let mut c = Command::new(std::env::current_exe().expect("own path"))
            .arg("--lab-child")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn child");
        let i = c.stdin.take().expect("stdin");
        let o = BufReader::new(c.stdout.take().expect("stdout"));
        Kid { c, i, o }
    }
    fn pid(&self) -> u32 {
        self.c.id()
    }
    /// Runs one command and returns its time in ms (-1 if the child died).
    fn run(&mut self, cmd: &str) -> f64 {
        let _ = writeln!(self.i, "{cmd}");
        let mut s = String::new();
        let _ = self.o.read_line(&mut s);
        s.trim().parse().unwrap_or(-1.0)
    }
}

impl Drop for Kid {
    fn drop(&mut self) {
        let _ = self.c.kill();
        let _ = self.c.wait();
    }
}

/// Guarantees a process at least `bytes` of resident memory. `None` lifts it.
fn set_ws_floor(pid: u32, bytes: Option<usize>) -> bool {
    const MIN_ENABLE: u32 = 0x1;
    const MIN_DISABLE: u32 = 0x2;
    const MAX_DISABLE: u32 = 0x8;
    let Ok(h) = (unsafe {
        OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }) else {
        return false;
    };
    let (min, max, flags) = match bytes {
        Some(b) => (b, b + (64 << 20), MIN_ENABLE | MAX_DISABLE),
        // The Windows defaults: 50 and 345 pages, both soft.
        None => (50 * 4096, 345 * 4096, MIN_DISABLE | MAX_DISABLE),
    };
    unsafe {
        let ok = SetProcessWorkingSetSizeEx(h, min, max, SETPROCESSWORKINGSETSIZEEX_FLAGS(flags))
            .is_ok();
        let _ = CloseHandle(h);
        ok
    }
}

fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn purge() {
    nt::mem_command(MemCommand::FlushModifiedList);
    nap(300);
    nt::mem_command(MemCommand::PurgeStandbyList);
    nap(200);
}

fn available() -> u64 {
    SysSampler::new()
        .sample(now_ms())
        .map_or(0, |r| r.standby + r.free_zero)
}

fn lists() -> String {
    let l = nt::memory_lists().unwrap_or_default();
    let m = |p: usize| p as u64 * 4096 / MIB;
    let s: Vec<String> = l
        .standby_by_priority
        .iter()
        .map(|&p| m(p).to_string())
        .collect();
    format!(
        "free {} zero {} mod {} standby [{}]",
        m(l.free),
        m(l.zero),
        m(l.modified),
        s.join(" ")
    )
}

fn make_file(path: &Path, bytes: u64) {
    let mut f = std::fs::File::create(path).expect("temp file");
    let mut b = vec![0u8; MIB as usize];
    let mut x = bytes | 1;
    for _ in 0..bytes / MIB {
        for w in b.chunks_mut(512) {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            w[..8].copy_from_slice(&x.to_le_bytes());
        }
        f.write_all(&b).expect("disk space");
    }
    f.sync_all().expect("sync");
}

struct Lab {
    dir: PathBuf,
    out: Vec<String>,
}

impl Lab {
    fn note(&mut self, exp: &str, arm: &str, vals: &[(&str, f64)], note: &str) {
        let v: Vec<String> = vals
            .iter()
            .map(|(k, v)| format!("{}:{v:.1}", json_str(k)))
            .collect();
        let line = format!(
            "{{\"exp\":{},\"arm\":{},{},\"note\":{}}}",
            json_str(exp),
            json_str(arm),
            v.join(","),
            json_str(note)
        );
        eprintln!("{line}");
        println!("{line}");
        self.out.push(line);
    }

    /// Ballast that leaves about `leave` bytes available.
    fn ballast(&self, leave: u64) -> Kid {
        let mut k = Kid::new();
        let n = available().saturating_sub(leave) / MIB;
        k.run(&format!("alloc {n}"));
        k
    }

    /// Does lowering a bulk reader's memory priority keep other cached files in RAM?
    fn scan(&mut self) {
        let (hot, bulk) = (self.dir.join("hot.bin"), self.dir.join("bulk.bin"));
        make_file(&hot, GIB);
        make_file(&bulk, 5 * GIB);
        let _ballast = self.ballast(3 * GIB);
        for rep in 0..3 {
            for arm in ["stock", "low", "cap", "low+cap"] {
                purge();
                let mut user = Kid::new();
                user.run(&format!("read {}", hot.display()));
                let warm = user.run(&format!("read {}", hot.display()));
                let mut copier = Kid::new();
                if arm.contains("low") {
                    wa::set_memory_priority(copier.pid(), 2);
                }
                if arm.contains("cap") {
                    wa::set_file_cache_cap(Some(256 << 20));
                }
                let pid = copier.pid();
                let (scan, trace) = std::thread::scope(|sc| {
                    let bulk = &bulk;
                    let t = sc.spawn(move || copier.run(&format!("read {}", bulk.display())));
                    let mut trace = Vec::new();
                    while !t.is_finished() {
                        nap(1500);
                        let r = SysSampler::new().sample(now_ms()).unwrap_or_default();
                        trace.push(format!("cachews {} {}", r.system_cache / MIB, lists()));
                    }
                    (t.join().unwrap_or(-1.0), trace)
                });
                if arm.contains("cap") {
                    wa::set_file_cache_cap(None);
                }
                let after = user.run(&format!("read {}", hot.display()));
                self.note(
                    "scan",
                    arm,
                    &[
                        ("rep", rep as f64),
                        ("pid", pid as f64),
                        ("warm_ms", warm),
                        ("reread_ms", after),
                        ("bulk_ms", scan),
                    ],
                    &trace.join(" | "),
                );
            }
        }
        let _ = std::fs::remove_file(hot);
        let _ = std::fs::remove_file(bulk);
    }

    /// Does prefetching an app's paged-out memory beat letting it fault back in?
    fn swapin(&mut self) {
        let mut app = Kid::new();
        app.run("alloc 1024");
        let warm = app.run("touch");
        for rep in 0..3 {
            for (arm, purged) in [
                ("disk/stock", true),
                ("disk/ahead", true),
                ("disk/race", true),
                ("trimmed/stock", false),
                ("trimmed/ahead", false),
            ] {
                wa::trim(app.pid());
                nap(if purged { 300 } else { 3000 });
                if purged {
                    purge();
                    purge();
                }
                let l = lists();
                let pid = app.pid();
                let pull = move || {
                    let t = Instant::now();
                    let got = warm::swap_in(pid, 4 * GIB);
                    (t.elapsed().as_secs_f64() * 1000.0, got)
                };
                let ((prefetch, got), back) = if arm.ends_with("ahead") {
                    let r = pull();
                    (r, app.run("touch"))
                } else if arm.ends_with("race") {
                    std::thread::scope(|sc| {
                        let t = sc.spawn(pull);
                        let back = app.run("touch");
                        (t.join().unwrap_or((-1.0, 0)), back)
                    })
                } else {
                    ((0.0, 0), app.run("touch"))
                };
                self.note(
                    "swapin",
                    arm,
                    &[
                        ("rep", rep as f64),
                        ("warm_ms", warm),
                        ("touch_ms", back),
                        ("prefetch_ms", prefetch),
                        ("asked_mib", (got / MIB) as f64),
                    ],
                    &l,
                );
            }
        }
    }

    /// Launch time of a real app: cold, warmed naively, and warmed from its profile.
    fn launch(&mut self, name: &str, exe: &str, idle: &[&str], once: &[&str]) {
        let Some(exe) = find_exe(exe) else {
            self.note(
                "launch",
                name,
                &[("missing", 1.0)],
                "app not on this machine",
            );
            return;
        };
        let tmp = self.dir.join(format!("prof-{name}"));
        let fill = |a: &[&str]| -> Vec<String> {
            a.iter()
                .map(|s| s.replace("{T}", &tmp.display().to_string()))
                .collect()
        };
        let run = || {
            let t = Instant::now();
            let _ = Command::new(&exe)
                .args(fill(once))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            t.elapsed().as_secs_f64() * 1000.0
        };
        run(); // first-run work
        let key = exe
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let Ok(mut live) = Command::new(&exe)
            .args(fill(idle))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        nap(4000);
        let t = Instant::now();
        let mut table = procs::ProcTable::new(now_ms());
        let _ = table.update(now_ms(), &crate::config::Config::default());
        let pids: Vec<u32> = table
            .map
            .values()
            .filter(|p| p.key == key)
            .map(|p| p.pid)
            .collect();
        let mut prof: Vec<warm::FileProfile> = Vec::new();
        for pid in &pids {
            for f in warm::capture(*pid) {
                match prof
                    .iter_mut()
                    .find(|p| p.path == f.path && p.image == f.image)
                {
                    Some(p) => p.extents.extend(f.extents),
                    None => prof.push(f),
                }
            }
        }
        let cap_ms = t.elapsed().as_secs_f64() * 1000.0;
        let bytes: u64 = prof.iter().map(|p| p.bytes()).sum();
        let runs: usize = prof.iter().map(|p| p.extents.len()).sum();
        self.note(
            "launch",
            &format!("{name}/profile"),
            &[
                ("capture_ms", cap_ms),
                ("processes", pids.len() as f64),
                ("files", prof.len() as f64),
                ("runs", runs as f64),
                ("mib", bytes as f64 / MIB as f64),
            ],
            "",
        );
        for pid in pids {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = live.kill();
        let _ = live.wait();
        nap(500);
        let hot = (0..3).map(|_| run()).fold(f64::MAX, f64::min);
        for rep in 0..4 {
            for arm in ["cold", "readfile", "profile", "profile+data"] {
                purge();
                let t = Instant::now();
                match arm {
                    "readfile" => {
                        for p in &prof {
                            read_file(Path::new(&format!("\\\\?\\GLOBALROOT{}", p.path)));
                        }
                    }
                    "profile" => {
                        for p in &prof {
                            warm::warm_file(p);
                        }
                    }
                    "profile+data" => {
                        for p in &prof {
                            warm::warm_file(p);
                            if p.image {
                                warm::warm_file(&warm::FileProfile {
                                    image: false,
                                    ..p.clone()
                                });
                            }
                        }
                    }
                    _ => {}
                }
                let w = t.elapsed().as_secs_f64() * 1000.0;
                let l = lists();
                let ms = run();
                self.note(
                    "launch",
                    &format!("{name}/{arm}"),
                    &[
                        ("rep", rep as f64),
                        ("launch_ms", ms),
                        ("warm_ms", w),
                        ("hot_ms", hot),
                    ],
                    &l,
                );
            }
        }
    }

    /// How fast can an app get 1 GiB when RAM is full of cache?
    fn burst(&mut self) {
        let (hot, low) = (self.dir.join("hot.bin"), self.dir.join("low.bin"));
        make_file(&hot, GIB);
        make_file(&low, 3 * GIB);
        let _ballast = self.ballast(3 * GIB + 400 * MIB);
        for rep in 0..3 {
            for arm in ["stock", "reserve", "purge"] {
                purge();
                let mut user = Kid::new();
                user.run(&format!("read {}", hot.display()));
                let mut filler = Kid::new();
                wa::set_memory_priority(filler.pid(), 2);
                filler.run(&format!("read {}", low.display()));
                let before = lists();
                let t = Instant::now();
                match arm {
                    "reserve" => {
                        let mut b = Kid::new();
                        b.run("alloc 1280");
                        drop(b);
                    }
                    "purge" => {
                        nt::mem_command(MemCommand::PurgeStandbyList);
                    }
                    _ => {}
                }
                let prep = t.elapsed().as_secs_f64() * 1000.0;
                nap(2500); // let the zero-page thread run
                let l = lists();
                let mut app = Kid::new();
                let burst = app.run("alloc 1024");
                drop(app);
                let hot_ms = user.run(&format!("read {}", hot.display()));
                self.note(
                    "burst",
                    arm,
                    &[
                        ("rep", rep as f64),
                        ("burst_ms", burst),
                        ("prep_ms", prep),
                        ("hot_reread_ms", hot_ms),
                    ],
                    &format!("{before} => {l}"),
                );
            }
        }
        let _ = std::fs::remove_file(hot);
        let _ = std::fs::remove_file(low);
    }

    /// A hog takes the machine's memory while the user's app sits in front.
    fn hog(&mut self) {
        let _ballast = self.ballast(5 * GIB);
        for rep in 0..3 {
            for arm in ["stock", "demote-hog", "floor"] {
                purge();
                let mut app = Kid::new();
                app.run("alloc 1536");
                let warm = app.run("touch");
                let mut hog = Kid::new();
                match arm {
                    "demote-hog" => {
                        wa::set_memory_priority(hog.pid(), 1);
                    }
                    "floor" => {
                        set_ws_floor(app.pid(), Some(1500 << 20));
                    }
                    _ => {}
                }
                let n = available() / MIB + 512;
                let took = hog.run(&format!("alloc {n}"));
                nap(1000);
                let l = lists();
                let back = app.run("touch");
                self.note(
                    "hog",
                    arm,
                    &[
                        ("rep", rep as f64),
                        ("warm_ms", warm),
                        ("touch_ms", back),
                        ("hog_ms", took),
                    ],
                    &l,
                );
            }
        }
    }
}

/// Starts a program that stays up until it is dropped (with its children).
struct App(Child);

impl App {
    fn start(exe: &Path, args: &[String]) -> Option<App> {
        Command::new(exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
            .map(App)
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &self.0.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.0.wait();
    }
}

impl Lab {
    /// The whole engine, end to end: it watches a routine (Node, then Chrome),
    /// and has to have Chrome ready the next time Node comes to the front.
    fn engine(&mut self) {
        let (Some(chrome), Some(node)) = (find_exe(CHROME), find_exe("node.exe")) else {
            return;
        };
        let tmp = self.dir.join("prof-engine").display().to_string();
        let fill =
            |a: &[&str]| -> Vec<String> { a.iter().map(|s| s.replace("{T}", &tmp)).collect() };
        let (idle, once) = (fill(CHROME_IDLE), fill(CHROME_ONCE));
        let timed = || {
            let t = Instant::now();
            let _ = Command::new(&chrome)
                .args(&once)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            t.elapsed().as_secs_f64() * 1000.0
        };
        let Ok(shared) = Shared::new() else { return };
        let shared = Arc::new(shared);
        let cfg = Config {
            learn: false,
            ..Config::default()
        };
        let p = privilege::enable_all();
        let mut eng = Engine::new(shared.clone(), cfg.clone(), p, now_ms());
        eng.cfg.learn = true;
        eng.proactive = Proactive::new(shared.clone(), Some(self.dir.join("apps")), now_ms());
        eng.proactive.any_session = true;
        // Runs the engine the way the worker thread does, for `ms`.
        let go = |eng: &mut Engine, ms: u64| -> Vec<Done> {
            let mut done = Vec::new();
            let end = now_ms() + ms;
            let mut tick = 0;
            while now_ms() < end {
                let now = now_ms();
                if now >= tick {
                    eng.tick_procs(now);
                    eng.tick_system(now, false);
                    tick = now + 1000;
                }
                eng.tick_proactive(now);
                for c in shared.take_commands() {
                    if let crate::shared::Command::Done(d) = &c {
                        done.push(d.clone());
                    }
                    eng.handle(c, now);
                }
                nap(100);
            }
            done
        };
        let Some(editor) = App::start(&node, &["-i".into()]) else {
            return;
        };
        timed(); // first-run work
        for day in 0..3 {
            eng.foreground(editor.0.id(), now_ms());
            go(&mut eng, 3_500);
            let Some(app) = App::start(&chrome, &idle) else {
                return;
            };
            nap(1500);
            eng.foreground(app.0.id(), now_ms());
            go(&mut eng, if day == 0 { 25_000 } else { 3_500 });
        }
        for rep in 0..4 {
            for arm in ["stock", "engine"] {
                nap(500);
                purge();
                let before = lists();
                let mut read = 0.0;
                let mut ms = 0.0;
                if arm == "engine" {
                    eng.foreground(editor.0.id(), now_ms());
                    for d in go(&mut eng, 8_000) {
                        if let Done::Prepared { read: r, ms: m, .. } = d {
                            read += r as f64 / MIB as f64;
                            ms += m;
                        }
                    }
                } else {
                    nap(8_000);
                }
                let l = lists();
                let launch = timed();
                if arm == "engine" {
                    if let Some(app) = App::start(&chrome, &idle) {
                        nap(1500);
                        eng.foreground(app.0.id(), now_ms());
                        go(&mut eng, 3_500);
                    }
                }
                let (hits, misses) = eng.proactive.score();
                self.note(
                    "engine",
                    arm,
                    &[
                        ("rep", rep as f64),
                        ("launch_ms", launch),
                        ("read_mib", read),
                        ("prepare_ms", ms),
                        ("hits", hits as f64),
                        ("misses", misses as f64),
                        ("private_kib", self_memory().0 as f64 / 1024.0),
                    ],
                    &format!("{before} => {l}"),
                );
            }
        }
        let rows = {
            let _ = eng.handle(crate::shared::Command::PopupVisible(true), now_ms());
            eng.snapshot(now_ms()).activity
        };
        for a in rows {
            self.note(
                "engine",
                "log",
                &[("t", 0.0)],
                &format!("{} | {} | {}", a.title, a.why, a.detail),
            );
        }
        eng.shutdown();
    }
}

fn find_exe(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(name);
    if p.is_absolute() {
        return p.exists().then_some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.exists())
}

pub fn run(which: &str, out: Option<String>) -> i32 {
    let p = privilege::enable_all();
    let r = SysSampler::new().sample(now_ms()).unwrap_or_default();
    let dir = std::env::var_os("MEMMANAGER_LAB_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("memmanager-lab");
    let _ = std::fs::create_dir_all(&dir);
    let mut lab = Lab {
        dir: dir.clone(),
        out: Vec::new(),
    };
    lab.note(
        "machine",
        "info",
        &[
            ("build", nt::os_build() as f64),
            ("ram_mib", (r.total / MIB) as f64),
            ("commit_limit_mib", (r.commit_limit / MIB) as f64),
            ("elevated", p.profile as u8 as f64),
        ],
        &lists(),
    );
    let all = which.is_empty() || which == "all";
    let want = |n: &str| all || which.split(',').any(|w| w == n);
    if want("launch") {
        lab.launch("chrome", CHROME, CHROME_IDLE, CHROME_ONCE);
        lab.launch("node", "node.exe", &["-i"], &["-e", "0"]);
    }
    if want("engine") {
        lab.engine();
    }
    if want("swapin") {
        lab.swapin();
    }
    if want("scan") {
        lab.scan();
    }
    if want("burst") {
        lab.burst();
    }
    if want("hog") {
        lab.hog();
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Some(o) = out {
        let _ = std::fs::write(o, format!("[{}]\n", lab.out.join(",\n")));
    }
    0
}
