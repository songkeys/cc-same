//! The background agent: notice changes via OS filesystem events, coalesce bursts, sync.

use crate::apply;
use crate::config::State;
use crate::ctx::Ctx;
use crate::desktop;
use crate::fsx;
use crate::model::Surface;
use crate::notify::notify;
use crate::scan;
use crate::service::Heartbeat;
use ::notify::{Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct WatchOptions {
    pub interval: Duration,
    /// Stop after this many passes (tests).
    pub iterations: Option<u64>,
}

impl Default for WatchOptions {
    fn default() -> WatchOptions {
        WatchOptions { interval: Duration::from_secs(2), iterations: None }
    }
}

/// Internal timing knobs so tests can exercise idle eviction and event-driven sync quickly.
#[derive(Clone, Copy, Debug)]
struct WatchTiming {
    heartbeat_every: Duration,
    debounce_quiet: Duration,
    debounce_max: Duration,
    running_check_open: Duration,
    running_check_closed: Duration,
    safety_resync_open: Duration,
    safety_resync_closed: Duration,
    idle_cache_evict: Duration,
}

impl WatchTiming {
    fn production() -> WatchTiming {
        WatchTiming {
            heartbeat_every: Duration::from_secs(20),
            debounce_quiet: Duration::from_millis(800),
            debounce_max: Duration::from_secs(6),
            running_check_open: Duration::from_secs(5),
            running_check_closed: Duration::from_secs(15),
            safety_resync_open: Duration::from_secs(15 * 60),
            safety_resync_closed: Duration::from_secs(60 * 60),
            idle_cache_evict: Duration::from_secs(5 * 60),
        }
    }
}

/// Cheap change detector: index folder listings with mtimes and sizes, Desktop's
/// `config.json`, and whether Desktop runs. Desktop's log is left out: it grows constantly.
pub fn fingerprint(ctx: &Ctx, running: bool) -> u64 {
    let mut h = DefaultHasher::new();
    running.hash(&mut h);
    if let Ok(md) = fs::metadata(ctx.paths.desktop_config()) {
        fsx::mtime_ns(&md).hash(&mut h);
    }
    for surface in Surface::ALL {
        for p in scan::discover(ctx, surface) {
            p.path.hash(&mut h);
            p.is_link.hash(&mut h);
            let Ok(rd) = fs::read_dir(&p.path) else { continue };
            let mut entries: Vec<(String, i128, u64)> = rd
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with(fsx::TMP_PREFIX) {
                        return None;
                    }
                    let md = fs::symlink_metadata(e.path()).ok()?;
                    Some((name, fsx::mtime_ns(&md), md.len()))
                })
                .collect();
            entries.sort();
            entries.hash(&mut h);
            if let Ok(md) = fs::symlink_metadata(p.path.join("backlog").join("tasks.json")) {
                (fsx::mtime_ns(&md), md.len()).hash(&mut h);
            }
        }
    }
    h.finish()
}

/// A brand-new account has no index folder until its first session is saved. Desktop's log
/// already names its account and org, so create the folder and let first-join seeding fill it.
pub fn ensure_active_partition(ctx: &Ctx, app: &crate::model::AppState, state: &State) {
    let cfg = ctx.config();
    if !app.running || !cfg.auto_join_new || state.known(Surface::Code).is_empty() {
        return;
    }
    for (acct, org) in &app.pairs {
        if cfg.is_excluded(acct, org) {
            continue;
        }
        let path = ctx.paths.surface_root(Surface::Code).join(acct).join(org);
        if fs::symlink_metadata(&path).is_ok() {
            continue;
        }
        match fsx::ensure_real_dir(&path, &ctx.paths.user_data) {
            Ok(()) => ctx.log(format!("created index folder for new account {}/{}", &acct[..8], &org[..8])),
            Err(e) => ctx.log(format!("cannot create index folder {}: {e}", path.display())),
        }
    }
}

/// Entry point for background-agent binaries: `[--user-data <dir>] [--state-dir <dir>] [watch]`.
/// Logs to the log file and runs until the process is stopped.
pub fn run_agent(args: impl IntoIterator<Item = std::ffi::OsString>) {
    use crate::{Config, Ctx, FakeDesktop, LogSink, Paths};
    let mut user_data: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--user-data") => user_data = args.next().map(PathBuf::from),
            Some("--state-dir") => state_dir = args.next().map(PathBuf::from),
            _ => {}
        }
    }
    let detected = Paths::detect();
    let paths = Paths::new(user_data.unwrap_or(detected.user_data), state_dir.unwrap_or(detected.state_dir));
    let config = Config::load(&paths).unwrap_or_default();
    let log = LogSink::File(paths.log_file.clone());
    let ctx = Ctx::new(paths, config, FakeDesktop::from_env(), log);
    run(&ctx, &WatchOptions::default(), &AtomicBool::new(false));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsSignal {
    Data,
    Config,
}

/// Canonicalize `path`, or canonicalize its deepest existing ancestor and re-append the tail.
/// Needed on macOS where FSEvents reports `/private/var/...` for `/var/...` tempdirs and for
/// paths (like `claude-code-sessions` or deleted files) that do not exist at check time.
fn canonical_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        cur = parent;
    }
    path.to_path_buf()
}

#[derive(Clone, Debug)]
struct EventFilter {
    desktop_config: PathBuf,
    state_config: PathBuf,
    surface_roots: Vec<PathBuf>,
}

impl EventFilter {
    fn from_ctx(ctx: &Ctx) -> EventFilter {
        EventFilter {
            desktop_config: canonical_or_ancestor(&ctx.paths.desktop_config()),
            state_config: canonical_or_ancestor(&ctx.paths.config_file()),
            surface_roots: Surface::ALL.iter().map(|s| canonical_or_ancestor(&ctx.paths.surface_root(*s))).collect(),
        }
    }

    fn classify(&self, event: &Event) -> Option<FsSignal> {
        if matches!(event.kind, EventKind::Access(_)) {
            return None;
        }
        if event.paths.is_empty() {
            // Rescan / flag-only notification from the OS backend.
            return Some(FsSignal::Data);
        }
        let mut saw_config = false;
        for raw in &event.paths {
            if raw.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(fsx::TMP_PREFIX)) {
                continue;
            }
            let path = canonical_or_ancestor(raw);
            if path == self.desktop_config || self.surface_roots.iter().any(|root| path.starts_with(root)) {
                return Some(FsSignal::Data);
            }
            if path == self.state_config {
                saw_config = true;
            }
        }
        saw_config.then_some(FsSignal::Config)
    }
}

struct FsWatcher {
    watcher: RecommendedWatcher,
    rx: mpsc::Receiver<FsSignal>,
    watched: HashSet<(PathBuf, bool)>,
    user_data: PathBuf,
    state_dir: PathBuf,
    surface_roots: Vec<PathBuf>,
}

impl FsWatcher {
    fn start(ctx: &Ctx) -> Option<FsWatcher> {
        let filter = EventFilter::from_ctx(ctx);
        let (tx, rx) = mpsc::channel();
        let watcher = RecommendedWatcher::new(
            move |res: ::notify::Result<Event>| match res {
                Ok(ev) => {
                    if let Some(sig) = filter.classify(&ev) {
                        let _ = tx.send(sig);
                    }
                }
                Err(_) => {
                    // Backend rescan / overflow: trigger a conservative data sync.
                    let _ = tx.send(FsSignal::Data);
                }
            },
            NotifyConfig::default(),
        )
        .ok()?;
        let mut fw = FsWatcher {
            watcher,
            rx,
            watched: HashSet::new(),
            user_data: ctx.paths.user_data.clone(),
            state_dir: ctx.paths.state_dir.clone(),
            surface_roots: Surface::ALL.iter().map(|s| ctx.paths.surface_root(*s)).collect(),
        };
        fw.ensure_watches();
        if fw.watched.is_empty() {
            return None;
        }
        Some(fw)
    }

    fn watch_dir(&mut self, dir: &Path, recursive: bool) {
        if !dir.is_dir() {
            return;
        }
        let key = (dir.to_path_buf(), recursive);
        if self.watched.contains(&key) {
            return;
        }
        let mode = if recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        if self.watcher.watch(dir, mode).is_ok() {
            self.watched.insert(key);
        }
    }

    /// Attach watches to any watched directory that now exists (e.g. a newly created surface root).
    fn ensure_watches(&mut self) {
        let user_data = self.user_data.clone();
        let state_dir = self.state_dir.clone();
        let roots = self.surface_roots.clone();
        self.watch_dir(&user_data, false);
        self.watch_dir(&state_dir, false);
        for root in &roots {
            self.watch_dir(root, true);
        }
    }

    /// Wait up to `timeout` for a relevant filesystem signal, then drain any queued signals.
    fn wait_signals(&self, timeout: Duration) -> (bool, bool) {
        let mut got_data = false;
        let mut got_config = false;
        match self.rx.recv_timeout(timeout) {
            Ok(FsSignal::Data) => got_data = true,
            Ok(FsSignal::Config) => got_config = true,
            Err(_) => {}
        }
        while let Ok(sig) = self.rx.try_recv() {
            match sig {
                FsSignal::Data => got_data = true,
                FsSignal::Config => got_config = true,
            }
        }
        (got_data, got_config)
    }

    /// Coalesce a burst of writes without scanning directories: wait until `quiet` elapses with no
    /// new data signals, or until `max_wait` is reached.
    fn debounce_data(
        &self,
        quiet: Duration,
        max_wait: Duration,
        stop: &AtomicBool,
        stop_poll: Option<Duration>,
    ) -> bool {
        let max_deadline = Instant::now() + max_wait;
        let mut quiet_deadline = Instant::now() + quiet;
        let mut got_config = false;
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            let target = quiet_deadline.min(max_deadline);
            if now >= target {
                break;
            }
            let mut slice = target.saturating_duration_since(now);
            if let Some(cap) = stop_poll {
                slice = slice.min(cap);
            }
            let (data, cfg) = self.wait_signals(slice);
            got_config |= cfg;
            if data {
                quiet_deadline = Instant::now() + quiet;
            }
        }
        got_config
    }
}

struct SyncSummary {
    pending_deferred: usize,
}

fn perform_sync(ctx: &Ctx) -> SyncSummary {
    let state = State::load(&ctx.paths);
    let app = desktop::detect(ctx);
    ensure_active_partition(ctx, &app, &state);
    // An account Claude signs in to joins the list even with no window open.
    crate::accounts::observe(ctx);
    match apply::run_sync(ctx, "watch") {
        Ok((_, out)) => {
            if out.applied_total() > 0 || !out.errors.is_empty() {
                let kinds: Vec<String> = out.applied.iter().map(|(k, n)| format!("{k:?} {n}")).collect();
                ctx.log(format!(
                    "sync: {}{}",
                    kinds.join(", "),
                    if out.errors.is_empty() { String::new() } else { format!(", {} error(s)", out.errors.len()) }
                ));
            }
            for (key, n) in &out.seeded_while_loaded {
                let mut st = State::load(&ctx.paths);
                if *n > 0 && !st.notified.contains(key) {
                    notify(ctx, &format!("Copied {n} session(s) from your other accounts into the one Claude has open. Quit and reopen Claude to see them."));
                    st.notified.push(key.clone());
                    let _ = st.save(&ctx.paths);
                }
            }
            SyncSummary { pending_deferred: out.deferred + out.skipped_loaded }
        }
        Err(e) => {
            ctx.log(format!("watch: {e:#}"));
            SyncSummary { pending_deferred: 0 }
        }
    }
}

fn sleep_while(stop: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Run until `stop` is set (or forever). Errors are logged and the loop keeps going.
pub fn run(ctx: &Ctx, opts: &WatchOptions, stop: &AtomicBool) {
    run_with_timing(ctx, opts, stop, WatchTiming::production());
}

fn run_with_timing(ctx: &Ctx, opts: &WatchOptions, stop: &AtomicBool, timing: WatchTiming) {
    ctx.log(format!("watch started (pid {}, v{})", std::process::id(), crate::VERSION));
    let started = fsx::now_secs();
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let hb_stop = Arc::new((Mutex::new(false), Condvar::new()));

    // The heartbeat has a thread of its own, from the start: a long first sync must not make a
    // working agent look dead to the app. It sleeps on a Condvar so it wakes once every ~20s
    // instead of polling every 100ms, yet still exits immediately when the main loop stops.
    std::thread::scope(|scope| {
        let hb_flag = hb_stop.clone();
        scope.spawn(move || {
            let (lock, cvar) = &*hb_flag;
            let mut done = lock.lock().unwrap();
            while !*done && !stop.load(Ordering::Relaxed) {
                drop(done);
                Heartbeat {
                    pid: std::process::id(),
                    version: crate::VERSION.into(),
                    exe: exe.clone(),
                    started_at: started,
                    heartbeat_at: fsx::now_secs(),
                }
                .write(&ctx.paths);
                done = lock.lock().unwrap();
                if *done || stop.load(Ordering::Relaxed) {
                    break;
                }
                let (guard, _) = cvar.wait_timeout(done, timing.heartbeat_every).unwrap();
                done = guard;
            }
        });

        match FsWatcher::start(ctx) {
            Some(watcher) => run_event_driven(ctx, opts, stop, timing, watcher),
            None => run_polling_fallback(ctx, opts, stop, timing),
        }

        let (lock, cvar) = &*hb_stop;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    });
}

fn run_event_driven(ctx: &Ctx, opts: &WatchOptions, stop: &AtomicBool, timing: WatchTiming, mut watcher: FsWatcher) {
    let fast_mode = opts.interval < Duration::from_secs(1) || opts.iterations.is_some();
    let stop_poll = fast_mode.then_some(opts.interval);

    let mut passes = 0u64;
    let mut last_running: Option<bool> = None;
    let mut last_running_check = Instant::now();
    let mut last_sync_at = Instant::now();
    let mut caches_evicted = false;
    let mut grace_due_at: Option<Instant> = None;
    let mut first_pass = true;

    while !stop.load(Ordering::Relaxed) {
        passes += 1;

        if first_pass {
            first_pass = false;
            if let Err(e) = ctx.reload_config() {
                ctx.debug(format!("config: {e}"));
            }
            let running = desktop::is_running(ctx);
            let summary = perform_sync(ctx);
            watcher.ensure_watches();
            last_running = Some(running);
            last_running_check = Instant::now();
            last_sync_at = Instant::now();
            caches_evicted = false;
            grace_due_at = (summary.pending_deferred > 0)
                .then(|| desktop::next_grace_expiry(ctx).map(|d| Instant::now() + d + Duration::from_millis(250)))
                .flatten();
            if opts.iterations.is_some_and(|max| passes >= max) {
                break;
            }
            continue;
        }

        let running_now = last_running.unwrap_or(false);
        let running_period = if fast_mode {
            opts.interval
        } else if running_now {
            timing.running_check_open
        } else {
            timing.running_check_closed
        };
        let safety_period = if running_now { timing.safety_resync_open } else { timing.safety_resync_closed };

        let now = Instant::now();
        let mut next_wake = last_running_check + running_period;
        next_wake = next_wake.min(last_sync_at + safety_period);
        if let Some(due) = grace_due_at {
            next_wake = next_wake.min(due);
        }
        if !caches_evicted {
            next_wake = next_wake.min(last_sync_at + timing.idle_cache_evict);
        }
        if let Some(cap) = stop_poll {
            next_wake = next_wake.min(now + cap);
        }
        let wait_dur = next_wake.saturating_duration_since(now);

        let (mut got_data, mut got_config) = watcher.wait_signals(wait_dur);
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let mut config_changed = false;
        if got_config {
            let before = ctx.config();
            match ctx.reload_config() {
                Ok(()) => {
                    let after = ctx.config();
                    config_changed = before.exclude != after.exclude || before.auto_join_new != after.auto_join_new;
                }
                Err(e) => ctx.debug(format!("config: {e}")),
            }
        }

        let mut running = running_now;
        let mut running_changed = false;
        let mut quit_edge = false;
        if got_data || last_running_check.elapsed() >= running_period {
            running = desktop::is_running(ctx);
            last_running_check = Instant::now();
            running_changed = last_running.is_some_and(|r| r != running);
            quit_edge = last_running == Some(true) && !running;
            if running_changed {
                ctx.log(if running { "Claude started" } else { "Claude quit" });
            }
            last_running = Some(running);
        }

        let grace_due = grace_due_at.is_some_and(|due| Instant::now() >= due);
        let safety_due = last_sync_at.elapsed() >= safety_period;
        let need_sync =
            got_data || config_changed || quit_edge || (running_changed && running) || grace_due || safety_due;

        if need_sync {
            if got_data && !quit_edge {
                let extra_cfg = watcher.debounce_data(timing.debounce_quiet, timing.debounce_max, stop, stop_poll);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                got_config |= extra_cfg;
                if extra_cfg {
                    let _ = ctx.reload_config();
                }
                // Re-check running state after debounce in case Desktop quit mid-burst.
                let fresh_running = desktop::is_running(ctx);
                last_running_check = Instant::now();
                if last_running.is_some_and(|r| r != fresh_running) {
                    ctx.log(if fresh_running { "Claude started" } else { "Claude quit" });
                }
                last_running = Some(fresh_running);
            }
            let summary = perform_sync(ctx);
            watcher.ensure_watches();
            last_sync_at = Instant::now();
            caches_evicted = false;
            grace_due_at = (summary.pending_deferred > 0)
                .then(|| desktop::next_grace_expiry(ctx).map(|d| Instant::now() + d + Duration::from_millis(250)))
                .flatten();
            got_data = false;
            let _ = (got_data, got_config);
        } else if !caches_evicted && last_sync_at.elapsed() >= timing.idle_cache_evict {
            ctx.clear_idle_caches();
            caches_evicted = true;
        }

        if opts.iterations.is_some_and(|max| passes >= max) {
            break;
        }
    }
}

/// Fallback when OS filesystem notifications cannot be initialized.
fn run_polling_fallback(ctx: &Ctx, opts: &WatchOptions, stop: &AtomicBool, timing: WatchTiming) {
    let full_every = Duration::from_secs(60);
    let mut last_fp: Option<u64> = None;
    let mut last_full: Option<Instant> = None;
    let mut last_running: Option<bool> = None;
    let mut caches_evicted = false;
    let mut passes = 0u64;

    while !stop.load(Ordering::Relaxed) {
        passes += 1;
        if let Err(e) = ctx.reload_config() {
            ctx.debug(format!("config: {e}"));
        }
        let running = desktop::is_running(ctx);
        let mut fp = fingerprint(ctx, running);
        let quit_edge = last_running == Some(true) && !running;
        if last_fp != Some(fp) || last_full.is_none_or(|t| t.elapsed() > full_every) {
            if !quit_edge && last_fp.is_some() {
                let deadline = Instant::now() + timing.debounce_max;
                while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                    sleep_while(stop, timing.debounce_quiet);
                    let next = fingerprint(ctx, running);
                    if next == fp {
                        break;
                    }
                    fp = next;
                }
            }
            let _ = perform_sync(ctx);
            last_fp = Some(fp);
            last_full = Some(Instant::now());
            caches_evicted = false;
        } else if !caches_evicted && last_full.is_some_and(|t| t.elapsed() >= timing.idle_cache_evict) {
            ctx.clear_idle_caches();
            caches_evicted = true;
        }
        if last_running.is_some_and(|r| r != running) {
            ctx.log(if running { "Claude started" } else { "Claude quit" });
        }
        last_running = Some(running);
        if opts.iterations.is_some_and(|max| passes >= max) {
            break;
        }
        sleep_while(stop, opts.interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, FakeDesktop, LogSink, Paths};
    use ::notify::event::{AccessKind, CreateKind, ModifyKind};
    use serde_json::json;

    #[test]
    fn event_filter_ignores_temp_heartbeat_and_access_noise() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("claude"), dir.path().join("state"));
        fs::create_dir_all(paths.surface_root(Surface::Code)).unwrap();
        fs::create_dir_all(&paths.state_dir).unwrap();
        let ctx = Ctx::new(paths.clone(), Config::default(), FakeDesktop::default(), LogSink::Silent);
        let filter = EventFilter::from_ctx(&ctx);

        let ev = |kind, path: PathBuf| Event { kind, paths: vec![path], attrs: Default::default() };

        // Ignored noise: heartbeat, state.json, temp files, unrelated Electron files, pure reads.
        assert_eq!(filter.classify(&ev(EventKind::Modify(ModifyKind::Any), paths.heartbeat_file())), None);
        assert_eq!(filter.classify(&ev(EventKind::Modify(ModifyKind::Any), paths.state_file())), None);
        assert_eq!(
            filter.classify(&ev(
                EventKind::Create(CreateKind::File),
                paths.surface_root(Surface::Code).join(format!("{}abc", fsx::TMP_PREFIX)),
            )),
            None
        );
        assert_eq!(filter.classify(&ev(EventKind::Modify(ModifyKind::Any), paths.user_data.join("Cookies"))), None);
        assert_eq!(
            filter.classify(&ev(
                EventKind::Access(AccessKind::Any),
                paths.surface_root(Surface::Code).join("acct/org/local_1.json"),
            )),
            None
        );

        // Relevant signals: session writes, desktop config, cc-same config.
        assert_eq!(
            filter.classify(&ev(
                EventKind::Modify(ModifyKind::Any),
                paths.surface_root(Surface::Code).join("acct/org/local_1.json"),
            )),
            Some(FsSignal::Data)
        );
        assert_eq!(
            filter.classify(&ev(EventKind::Modify(ModifyKind::Any), paths.desktop_config())),
            Some(FsSignal::Data)
        );
        assert_eq!(
            filter.classify(&ev(EventKind::Modify(ModifyKind::Any), paths.config_file())),
            Some(FsSignal::Config)
        );
    }

    #[test]
    fn idle_watcher_evicts_cache_and_still_syncs_on_fsevent() {
        let dir = tempfile::tempdir().unwrap();
        let user_data = dir.path().join("claude");
        let state_dir = dir.path().join("state");
        let a = ("11111111-1111-1111-1111-111111111111", "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
        let b = ("22222222-2222-2222-2222-222222222222", "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb");
        let part_a = user_data.join("claude-code-sessions").join(a.0).join(a.1);
        let part_b = user_data.join("claude-code-sessions").join(b.0).join(b.1);
        fs::create_dir_all(&part_a).unwrap();
        fs::create_dir_all(&part_b).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let id1 = "00000001-0000-0000-0000-000000000001";
        let id2 = "00000002-0000-0000-0000-000000000002";
        fs::write(
            part_a.join(format!("local_{id1}.json")),
            json!({"sessionId": format!("local_{id1}"), "title": "first"}).to_string(),
        )
        .unwrap();

        let paths = Paths::new(user_data, state_dir);
        let cfg = Config { switch_grace_seconds: 0.0, notify: false, ..Config::default() };
        cfg.save(&paths).unwrap();
        let ctx =
            Arc::new(Ctx::new(paths.clone(), cfg, FakeDesktop { running: Some(false), active: None }, LogSink::Silent));
        let stop = Arc::new(AtomicBool::new(false));
        let timing = WatchTiming {
            heartbeat_every: Duration::from_secs(60),
            debounce_quiet: Duration::from_millis(120),
            debounce_max: Duration::from_secs(1),
            running_check_open: Duration::from_secs(60),
            running_check_closed: Duration::from_secs(60),
            safety_resync_open: Duration::from_secs(3600),
            safety_resync_closed: Duration::from_secs(3600),
            idle_cache_evict: Duration::from_millis(350),
        };
        let agent = {
            let (ctx, stop) = (ctx.clone(), stop.clone());
            std::thread::spawn(move || {
                run_with_timing(
                    &ctx,
                    &WatchOptions { interval: Duration::from_millis(100), iterations: None },
                    &stop,
                    timing,
                )
            })
        };

        fn wait(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if cond() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        }

        // 1. Initial sync copies id1 -> B and populates the record cache.
        assert!(wait(Duration::from_secs(5), || part_b.join(format!("local_{id1}.json")).exists()));

        // 2. Once idle past idle_cache_evict, cache is evicted and no extra periodic syncs run.
        assert!(
            wait(Duration::from_secs(5), || ctx.cached_record_count() == 0),
            "expected idle cache eviction, still holding {} records",
            ctx.cached_record_count()
        );
        let sync_at_idle = State::load(&paths).last_sync.unwrap().at;
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(State::load(&paths).last_sync.unwrap().at, sync_at_idle, "idle watcher should not resync");

        // 3. A new write triggers FSEvents (despite 1h safety resync) and syncs id2 -> B.
        fs::write(
            part_a.join(format!("local_{id2}.json")),
            json!({"sessionId": format!("local_{id2}"), "title": "second"}).to_string(),
        )
        .unwrap();
        assert!(
            wait(Duration::from_secs(5), || part_b.join(format!("local_{id2}.json")).exists()),
            "FSEvents should wake watcher and sync id2 immediately"
        );

        stop.store(true, Ordering::Relaxed);
        agent.join().unwrap();
    }
}
