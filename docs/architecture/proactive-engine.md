# Proactive engine (Windows)

> The half of MemManager that acts *before* you wait for something. The other half, which reacts to
> pressure, is [`policy-engine.md`](policy-engine.md). Citation tags refer to
> [`../research/sources.md`](../research/sources.md). Every number here was measured; the full
> tables are in [`../benchmarks.md`](../benchmarks.md#proactive-experiments-windows).

## 1. What Windows leaves on the table

Windows' memory manager decides per page, inside the kernel, in nanoseconds. A tray app can't beat
it at that and doesn't try. Windows already keeps files in otherwise unused RAM, hands that RAM to
an app at once when it asks, and files bulk reads at low priority by itself.

It is weaker where deciding needs to know what the *person* is about to do:

| Situation | Stock Windows | What MemManager does |
|---|---|---|
| You go back to an app whose memory went to the page file | Reads it back in small pieces, as the app stumbles over them | Reads it back in bulk, when you switch or earlier (§5) |
| You open an app whose files have left the cache | SysMain may have loaded it; otherwise the disk is read while you wait | Predicts the app and reads exactly the pages it uses (§2, §3) |
| Memory is filling up | Reacts when the low-memory line is crossed | Extrapolates, and takes the cheap steps early (§4) |
| An idle app is trimmed and grabs its memory straight back | Trims it again next time | Remembers, and leaves it alone for longer each time (§6) |

The loop is the one a Java virtual machine runs for code [P5][P6], applied to apps: observe cheaply,
find what is hot, spend effort only there, guess, check the guess, and undo bad ones.

```
 foreground switches ──► model (§2) ──► which apps next? ──► planner (§5) ──► helper thread ──► cache
 page profiles (§3) ───────────────────────────────────────────┘                   │
 memory forecast (§4) ─────────────────────────────────────────┘                   │
        ▲                                                                          │
        └────────────── was it used? ◄──── next switches ◄─────────────────────────┘
```

Code: the decisions are platform-neutral and tested without Windows (`windows/core/src/`: `apps.rs`,
`forecast.rs`, `plan.rs`, `trims.rs`). `windows/app/src/proactive.rs` connects them to the system, and
`warm.rs` holds the page-level calls.

## 2. The app model: hotspots and sequences

An app counts as used after 2.5 s in front, so Alt+Tab-ing past it teaches nothing.

- **Heat.** A launch adds 1, a switch ¼, and everything halves every 3 days. Like HotSpot's decaying
  invocation counters, it answers "is this hot *now*". An app is *warm* from 2 and *hot* from 8. Cold
  apps are never prepared. Thresholds rise up to 4× as memory gets short, as HotSpot raises its
  compile thresholds when the compiler queue is long.
- **Sequences.** Which app usually follows the last two, then the last one, then which are used at
  this time of day. This is prediction by partial matching, the method used for app prelaunch on
  phones [P4]: the longest context that has been seen gets most of the weight, and the rest falls
  through to the shorter ones.
- **Deoptimisation.** Each wrong guess in a row doubles the price of guessing that app again (§5).
  One right guess clears it.

The model is bounded (64 apps, 256 contexts of 8 successors). On synthetic streams its confidence
matches reality: a 70% habit is predicted with 69% confidence and comes true 76% of the time, and on
random input it stays at 21% or lower. **It has not been validated on a real person's history.** The
Activity view therefore shows the running score on your PC.

## 3. Page profiles

About 20 s after an app's launch, MemManager asks Windows which pages of which files the app's
processes have in memory (`QueryWorkingSetEx`) and stores the list. Chrome: 185 files, about 120 MB
of the 530 MB those files hold, in roughly 0.2 s of background CPU. Profiles are renewed weekly.

To warm an app, each file is mapped read-only and its profiled pages go to
`PrefetchVirtualMemory` [W18] in one batch. Code is mapped as `SEC_IMAGE_NO_EXECUTE`, because Windows
caches a program image separately from the same file read as data, and nothing in it can run.
Reading whole files instead launched Chrome about 0.15 s sooner, but took four times the memory.

Nothing is locked. The pages sit on the standby list like any cache, so Windows can still take them
back at any time, and "available" memory does not go down.

## 4. Forecast

A level and a trend of available memory, smoothed over 15 s and 45 s. If the trend reaches the
pressure line within two minutes, by more than the noise explains, tiers 1 and 2 of the policy engine
may run while the state is still Normal. They are the two that cost nothing: idle apps go last in
line, and cache Windows was about to discard is released.

## 5. Planner

After each switch, and every 5 minutes, each candidate becomes a bet:

```
value = ms × (p − (1 − p) × ¼ × 2^misses)        p  = chance of use within the next 3 switches
                                                 ms = disk time moved off your path (measured)
```

Background disk time counts a quarter of time you spend waiting. Bets are taken best value per byte
first, at most three at a time, within a budget: a tenth of RAM, and no more than half of what is
free or cached at low priority. Useful cache is not traded for a guess.

- App not running: warm its page profile.
- App running but paged out: bring its private memory back (`PrefetchVirtualMemory` on that process).
- App already in memory: nothing is done, and it does not count as a correct guess.

A bet is right if the app is used within three switches and wrong if not. If you walk away it is void.

**It stays out of the way:** no preparing under pressure, in game mode, on battery, while paused, or
while the disk is busy. Disk and CPU work runs at background priority on a helper thread that exits
when it is done.

**Rush.** If you switch to an app with 128 MB or more missing before it could be predicted, its memory
is fetched in bulk straight away, in parallel with the app's own faults.

## 6. Trims are bets too

One minute after trimming an idle app, MemManager looks at how much it took back on its own. More
than 35% was a wrong guess: that app is left alone for 15 minutes, then 30, and so on up to a day.
Apps likely to be used soon are not trimmed or quieted in the first place.

## 7. What was removed, and why

- **Automatic clearing of the whole standby cache.** The app used to do this at High pressure and in
  game mode. Measured: it makes a sudden 1 GiB allocation about 0.1 s faster, and then reading 1 GiB
  back from disk takes 2.6 s instead of 0.13 s. It remains in the manual Deep clean.
- **"Free" memory as the pressure signal.** Cache is handed over almost instantly, so pressure is now
  judged on available memory (free plus cache). A full cache is no longer "High".
- In their place, for games and the Aggressive profile: a **free reserve** of 5% of RAM, at most
  1 GiB. It is taken from the least useful cache only and gives the same 0.1 s.

Tried and **not** shipped:

- **Demoting bulk readers** so that big copies don't flush the cache: no effect. Windows already
  files such reads at low priority.
- **Demoting a memory hog**: no effect on the app in front.
- **A guaranteed minimum for the app in front**: usually saved 0.15–0.35 s on 1.5 GiB, too little for
  a hard limit that takes memory away from everything else. In one stock run out of six the app
  stalled for minutes, which a minimum might prevent, so this one deserves a closer look.

## 8. Privacy and safety

- What is learned stays in `%APPDATA%\MemManager\apps`: image names, counts, times of day, and file
  page lists. No window titles, documents or URLs, and nothing is sent anywhere.
- **Settings → Learn my apps and prepare them ahead** turns it off and deletes it.
- Stored profiles are treated as untrusted input: only local volume paths are opened, read-only, and
  sizes are bounded.

## 9. Limits

- Store apps share one host process (`ApplicationFrameHost`), so they are not learned.
- On a PC with plenty of RAM and a fast SSD, your usual apps are mostly in the cache already, and
  there is little left to gain. The gains appear after a restart, after something large pushed your
  apps out, and when apps were paged out.
- SysMain also preloads apps. MemManager works next to it and skips what is already in memory.
