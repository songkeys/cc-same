//! Is Claude Desktop running, and which account has it loaded?
//!
//! Desktop writes only the loaded account's index and reads it only when that account
//! loads, so this decides what we may touch. Signals, most exact first:
//! * `main.log`: `[LocalSessionManager] Initialization succeeded — accountId=…, orgId=…`
//! * `config.json`: `lastKnownAccountUuid`
//!
//! When Desktop runs but neither signal is readable, every index counts as loaded. The log names the
//! organization that is open, so with a line from this run of Desktop the other organizations of the
//! same account are free to be written. Without one, all of them count as loaded.
//!
//! What we tell people is open is narrower: the account Desktop signed in to last, with the
//! organization from the log only when the newest line is about that account.

use crate::ctx::{Ctx, LogScan};
use crate::fsx;
use crate::model::{is_uuid, AppState};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const INIT_MARKER: &str = "[LocalSessionManager] Initialization succeeded";
/// How much of a log to read the first time: all of it, as Desktop starts a new `main.log` at
/// about 10 MB. A shorter tail can miss the line of the account in use after a few days, and
/// fall back to an older file's line about another account.
const TAIL_BYTES: u64 = 12 * 1024 * 1024;

pub fn detect(ctx: &Ctx) -> AppState {
    let (running, since) = running(ctx);
    let mut accounts = BTreeSet::new();
    let mut pairs = BTreeSet::new();
    let mut sources = Vec::new();
    // What Desktop shows, for telling people: an account, and its organization when known.
    let mut open: Option<(String, Option<String>)> = None;
    if let Some(active) = &ctx.fake.active {
        for item in active {
            let (acct, org) = match item.split_once('/') {
                Some((a, o)) => (a.to_string(), Some(o.to_string())),
                None => (item.clone(), None),
            };
            if let Some(org) = &org {
                pairs.insert((acct.clone(), org.clone()));
            }
            accounts.insert(acct.clone());
            open.get_or_insert((acct, org));
        }
        sources.push("override");
    }
    let mut init_marker = None;
    if ctx.fake.active.is_none() {
        if let Some(acct) = last_known_account(ctx) {
            accounts.insert(acct.clone());
            open = Some((acct, None));
            sources.push("config.json");
        }
    }
    if let Some(init) = last_init(ctx) {
        init_marker = Some(init.marker);
        if ctx.fake.active.is_none() {
            // The newest line can predate the last sign-in (it may sit in an older log file), so
            // it only names the organization of the account signed in to.
            match &mut open {
                Some((acct, org)) if *acct == init.acct => *org = Some(init.org.clone()),
                Some(_) => {}
                None => open = Some((init.acct.clone(), Some(init.org.clone()))),
            }
            // The log cuts its times to the second.
            match since.zip(init.at).map(|(since, at)| at >= since.floor()) {
                // This run of Desktop has that organization open, and no other of the account's.
                Some(true) => {
                    accounts.remove(&init.acct);
                    pairs.insert((init.acct, init.org));
                }
                // An earlier run had, which says nothing about this one.
                Some(false) => {}
                None => {
                    accounts.insert(init.acct.clone());
                    pairs.insert((init.acct, init.org));
                }
            }
            if !pairs.is_empty() {
                sources.push("Desktop log");
            }
        }
    }
    let (open_account, open_org) = match open.filter(|_| running) {
        Some((acct, org)) => (Some(acct), org),
        None => (None, None),
    };
    // Keep what Desktop just left read-only for a moment: it flushes it after switching. What an
    // earlier run of it had open is written by nobody any more.
    let (now, grace) = (fsx::now_secs(), ctx.config().switch_grace_seconds);
    let mut recent = ctx.caches.recently_open.lock().unwrap();
    if running {
        recent.extend(accounts.iter().map(|a| ((a.clone(), None), now)));
        recent.extend(pairs.iter().map(|(a, o)| ((a.clone(), Some(o.clone())), now)));
    }
    recent.retain(|_, seen| (0.0..=grace).contains(&(now - *seen)) && since.is_none_or(|since| *seen >= since));
    for (acct, org) in recent.keys().cloned() {
        match org {
            Some(org) => pairs.insert((acct, org)),
            None => accounts.insert(acct),
        };
    }
    AppState {
        running,
        uncertain: accounts.is_empty() && pairs.is_empty(),
        accounts,
        pairs,
        source: if sources.is_empty() { "unknown".into() } else { sources.join(" + ") },
        init_marker,
        open_account,
        open_org,
    }
}

pub fn is_running(ctx: &Ctx) -> bool {
    running(ctx).0
}

/// Whether Desktop runs, and since when (in Unix seconds), if the system tells.
fn running(ctx: &Ctx) -> (bool, Option<f64>) {
    if let Some(running) = ctx.fake.running {
        return (running, ctx.fake.since);
    }
    match process::claude() {
        Some(pids) => (!pids.is_empty(), pids.into_iter().filter_map(process::started).min_by(f64::total_cmp)),
        // If the process table cannot be read, assume Desktop runs: the safe side.
        None => (true, None),
    }
}

/// Why Claude could not be made ready for a change to its sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotReady {
    /// Claude did not quit: it may be asking something, or a task keeps it open.
    StillOpen,
    /// Claude's updater is replacing the app.
    Updating,
    /// Whoever asked stopped waiting for Claude to quit.
    Stopped,
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NotReady::StillOpen => "Claude did not quit, so nothing was changed",
            NotReady::Updating => "Claude is updating; try again in a minute",
            NotReady::Stopped => "stopped waiting for Claude to quit, so nothing was changed",
        })
    }
}

impl std::error::Error for NotReady {}

/// How a request to quit is going, as Claude's log tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quitting {
    /// Asked; Claude is closing, or has said nothing yet.
    Asked,
    /// Claude is asking whether to stop its work in progress ("Claude is still working").
    Confirming,
    /// The answer was "Wait for Claude": it quits by itself once that work is done.
    AfterWork,
}

/// How whoever asked Claude to quit follows along, and stops waiting.
#[derive(Default)]
pub struct Watch<'a> {
    pub progress: Option<&'a (dyn Fn(Quitting) + Sync)>,
    pub stop: Option<&'a AtomicBool>,
}

impl Watch<'_> {
    fn tell(&self, quitting: Quitting) {
        if let Some(progress) = self.progress {
            progress(quitting);
        }
    }

    fn stopped(&self) -> bool {
        self.stop.is_some_and(|s| s.load(Ordering::Relaxed))
    }
}

/// How long Claude may keep a "Claude is still working" question open: someone who chose Cancel
/// there may never stop waiting here.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Ask Claude to quit, the way the Dock's Quit does, and wait for it and its helpers to be gone:
/// up to `timeout` while it says nothing, up to ten minutes while it asks whether to stop its
/// work in progress, and for as long as that work takes when the answer was to wait. `watch`
/// hears how it goes, and can stop waiting.
pub fn quit(ctx: &Ctx, timeout: Duration, watch: &Watch) -> anyhow::Result<()> {
    if ctx.fake.running.is_some() {
        return Ok(());
    }
    // The `main.log` Desktop writes to now.
    let log = log_files(ctx).into_iter().find(|path| path.ends_with("main.log")).unwrap_or_default();
    let mut log = QuitLog::start(&log);
    process::ask_to_quit();
    wait_for_quit(process::app_running, process::ask_to_quit, &mut log, (timeout, CONFIRM_TIMEOUT), watch)
}

/// Wait while `running`, following the quit in `log`: `limits` is how long Claude may say nothing,
/// then how long it may keep its question open. `ask` asks it to quit once more.
fn wait_for_quit(
    running: impl Fn() -> bool,
    ask: impl Fn(),
    log: &mut QuitLog,
    limits: (Duration, Duration),
    watch: &Watch,
) -> anyhow::Result<()> {
    let mut quitting = Quitting::Asked;
    watch.tell(quitting);
    let mut deadline = Some(Instant::now() + limits.0);
    while running() {
        match log.read() {
            Some(Quitting::Asked) => ask(),
            Some(news) if news != quitting => {
                quitting = news;
                deadline = (quitting == Quitting::Confirming).then(|| Instant::now() + limits.1);
                watch.tell(quitting);
            }
            _ => {}
        }
        if watch.stopped() {
            return Err(NotReady::Stopped.into());
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(NotReady::StillOpen.into());
        }
        // Waiting for Claude's work can take hours: look less often then.
        let pause = if quitting == Quitting::AfterWork { 1000 } else { 250 };
        std::thread::sleep(Duration::from_millis(pause));
    }
    Ok(())
}

/// What Claude writes to `main.log` while it quits, read as it comes.
struct QuitLog {
    path: PathBuf,
    offset: u64,
}

impl QuitLog {
    fn start(path: &Path) -> QuitLog {
        let offset = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        QuitLog { path: path.to_path_buf(), offset }
    }

    /// The latest word on the quit in what was written since the last look.
    fn read(&mut self) -> Option<Quitting> {
        let len = fs::metadata(&self.path).ok()?.len();
        if len < self.offset {
            self.offset = 0; // a new log file
        }
        if len == self.offset {
            return None;
        }
        let mut f = fs::File::open(&self.path).ok()?;
        f.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut text = Vec::new();
        f.take(len - self.offset).read_to_end(&mut text).ok()?;
        // Only whole lines; a line still being written is read next time.
        let end = text.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
        self.offset += end as u64;
        quit_news(&text[..end])
    }
}

/// The latest word on a quit in some of Claude's log: its quit guard vetoing the quit to ask,
/// then deferring it when the answer is to wait. `Asked` when Claude has to be asked once more:
/// while an artifact installed as an app is open, the first quit only takes Claude out of sight.
fn quit_news(text: &[u8]) -> Option<Quitting> {
    let has = |line: &[u8], needle: &[u8]| line.windows(needle.len()).any(|w| w == needle);
    text.split(|b| *b == b'\n').fold(None, |news, line| {
        if has(line, b"vetoed by before-quit interceptor") {
            Some(Quitting::Confirming)
        } else if has(line, b"[updater-guard] restart deferred") {
            Some(Quitting::AfterWork)
        } else if has(line, b"staying up out of sight instead of quitting") {
            Some(Quitting::Asked)
        } else {
            news
        }
    })
}

/// Wait up to `timeout` while Claude's updater replaces the app: starting Claude, or changing
/// its data, in the middle of that leaves it broken.
pub fn wait_for_update(ctx: &Ctx, timeout: Duration) -> anyhow::Result<()> {
    if ctx.fake.running.is_some() {
        return Ok(());
    }
    let deadline = Instant::now() + timeout;
    while process::updating() {
        if Instant::now() >= deadline {
            return Err(NotReady::Updating.into());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Whether Claude can be quit and started again on this system.
pub fn can_restart() -> bool {
    process::can_launch()
}

/// Start Claude.
pub fn launch(ctx: &Ctx) -> anyhow::Result<()> {
    if ctx.fake.running.is_some() {
        return Ok(());
    }
    process::launch()
}

pub fn last_known_account(ctx: &Ctx) -> Option<String> {
    let Ok(Value::Object(cfg)) = fsx::read_json(&ctx.paths.desktop_config(), 16 * 1024 * 1024) else {
        return None;
    };
    cfg.get("lastKnownAccountUuid").and_then(Value::as_str).filter(|s| is_uuid(s)).map(str::to_string)
}

/// The newest "Initialization succeeded" line in Desktop's log.
pub struct InitLine {
    pub acct: String,
    pub org: String,
    /// `<log file>@<byte offset>`: changes whenever Desktop loads a session list again.
    pub marker: String,
    /// When Desktop wrote it (Unix seconds), when its timestamp can be read.
    pub at: Option<f64>,
}

/// Desktop's `main*.log` files, newest first.
fn log_files(ctx: &Ctx) -> Vec<PathBuf> {
    let entries = ctx.paths.desktop_logs.iter().filter_map(|dir| fs::read_dir(dir).ok()).flatten().flatten();
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("main") && n.ends_with(".log")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files.into_iter().map(|(_, path)| path).collect()
}

pub fn last_init(ctx: &Ctx) -> Option<InitLine> {
    let files = log_files(ctx);
    let mut scans = ctx.caches.log_scan.lock().unwrap();
    for path in files.into_iter().take(4) {
        let scan = scans.entry(path.clone()).or_default();
        if let Some((acct, org)) = scan_log(&path, scan) {
            let marker = format!("{}@{}", path.display(), scan.found_at);
            return Some(InitLine { acct, org, marker, at: scan.found_time });
        }
    }
    None
}

/// Account and org from the newest "Initialization succeeded" line in Desktop's log.
pub fn last_init_pair(ctx: &Ctx) -> Option<(String, String)> {
    last_init(ctx).map(|i| (i.acct, i.org))
}

fn find_all(hay: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if hay[i] == needle[0] && &hay[i..i + needle.len()] == needle {
            out.push(i);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    out
}

/// Re-read only what was appended since the last call (with some overlap).
fn scan_log(path: &Path, scan: &mut LogScan) -> Option<(String, String)> {
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    // At about 10 MB `main.log` becomes `main1.log`, and so on: another file under each name,
    // which can be longer than the last one. Their first lines have different times.
    let mut head = Vec::new();
    (&mut f).take(64).read_to_end(&mut head).ok()?;
    if !head.starts_with(&scan.head) || len < scan.offset {
        *scan = LogScan::default();
    }
    scan.head = head;
    if scan.offset == 0 {
        scan.offset = len.saturating_sub(TAIL_BYTES);
    }
    let start = scan.offset.saturating_sub(512);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(len - start).read_to_end(&mut buf).ok()?;
    let needle = INIT_MARKER.as_bytes();
    for idx in find_all(&buf, needle) {
        let from = idx + needle.len();
        let tail = String::from_utf8_lossy(&buf[from..buf.len().min(from + 200)]);
        let at = start + idx as u64;
        // The overlap can start inside the time of the line found last, which would then be lost.
        if scan.found.is_some() && at <= scan.found_at {
            continue;
        }
        if let (Some(acct), Some(org)) = (value_after(&tail, "accountId="), value_after(&tail, "orgId=")) {
            scan.found = Some((acct, org));
            scan.found_at = at;
            let line = buf[..idx].iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
            scan.found_time = line_time(&buf[line..idx]);
        }
    }
    scan.offset = start + buf.len() as u64;
    scan.found.clone()
}

/// The local time a log line starts with, as electron-log writes it (`2026-09-30 11:57:01 …`,
/// or `[2026-09-30 11:57:01.123] …`), in Unix seconds.
fn line_time(line: &[u8]) -> Option<f64> {
    use chrono::{Local, NaiveDateTime, TimeZone as _};
    let text = String::from_utf8_lossy(line.get(..24.min(line.len()))?);
    let text = text.trim_start_matches('[');
    let stamp = NaiveDateTime::parse_from_str(text.get(..19)?, "%Y-%m-%d %H:%M:%S").ok()?;
    Local.from_local_datetime(&stamp).earliest().map(|t| t.timestamp() as f64)
}

fn value_after(text: &str, key: &str) -> Option<String> {
    let at = text.find(key)? + key.len();
    let v = text.get(at..at + 36)?;
    is_uuid(v).then(|| v.to_string())
}

/// Desktop's version, where it can be read cheaply.
pub fn desktop_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let plist = fs::read_to_string("/Applications/Claude.app/Contents/Info.plist").ok()?;
        let at = plist.find("<key>CFBundleShortVersionString</key>")?;
        let rest = &plist[at..];
        let start = rest.find("<string>")? + "<string>".len();
        let end = rest[start..].find("</string>")?;
        Some(rest[start..start + end].trim().to_string())
    }
    #[cfg(windows)]
    {
        // Squirrel installs live in %LOCALAPPDATA%\AnthropicClaude\app-<version>.
        let dir = dirs::data_local_dir()?.join("AnthropicClaude");
        let mut versions: Vec<String> = fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().strip_prefix("app-").map(str::to_string))
            .collect();
        versions.sort_by_key(|v| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>());
        versions.pop()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        None
    }
}

mod process {
    //! A tiny process-table reader per platform, just enough to spot Claude Desktop.

    /// Claude Desktop's main executable.
    #[cfg(target_os = "macos")]
    const MAIN: &[u8] = b"Claude.app/Contents/MacOS/Claude";
    /// Its helper apps (`Claude Helper.app`, `Claude Helper (Renderer).app`, …), which run with it:
    /// the network service that writes its cookies is one of them.
    #[cfg(target_os = "macos")]
    const HELPERS: &[u8] = b"Claude.app/Contents/Frameworks/Claude Helper";
    /// The framework of Squirrel's installer (`ShipIt`), which replaces the app during an update.
    #[cfg(target_os = "macos")]
    const SQUIRREL: &[u8] = b"Claude.app/Contents/Frameworks/Squirrel.framework/";

    /// Process ids whose executable path `matches`; `None` when the table cannot be read.
    #[cfg(target_os = "macos")]
    fn pids(matches: impl Fn(&[u8]) -> bool) -> Option<Vec<i32>> {
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return None;
        }
        let mut pids = vec![0i32; count as usize + 256];
        let size = (pids.len() * std::mem::size_of::<i32>()) as i32;
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        if count <= 0 {
            return None;
        }
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let mut found = Vec::new();
        for &pid in pids.iter().take(count as usize) {
            if pid <= 0 {
                continue;
            }
            let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
            if n > 0 && matches(&path[..n as usize]) {
                found.push(pid);
            }
        }
        Some(found)
    }

    #[cfg(target_os = "macos")]
    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// Claude itself: its main executable or one of its helpers. Not the other programs in its
    /// bundle, which can outlive it and never touch its sign-in: its crash reporter (which can stay
    /// behind for good once Claude has quit), its updater, the tool its Code sessions run in, the
    /// Chrome extension's native host.
    #[cfg(target_os = "macos")]
    pub fn is_app(path: &[u8]) -> bool {
        path.ends_with(MAIN) || contains(path, HELPERS)
    }

    /// Squirrel's installer, by the path the system gives (inside the framework's `Versions/A`)
    /// or the short one.
    #[cfg(target_os = "macos")]
    pub fn is_updater(path: &[u8]) -> bool {
        contains(path, SQUIRREL) && path.ends_with(b"/ShipIt")
    }

    /// Claude's main process, without its helpers.
    #[cfg(target_os = "macos")]
    pub fn claude() -> Option<Vec<i32>> {
        pids(|p| p.ends_with(MAIN))
    }

    /// When a process started, in Unix seconds.
    #[cfg(target_os = "macos")]
    pub fn started(pid: i32) -> Option<f64> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
        (read == size).then(|| info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6)
    }

    /// Claude or any of its helpers.
    #[cfg(target_os = "macos")]
    pub fn app_running() -> bool {
        pids(is_app).is_none_or(|found| !found.is_empty())
    }

    #[cfg(target_os = "macos")]
    pub fn updating() -> bool {
        pids(is_updater).is_some_and(|found| !found.is_empty())
    }

    /// The way the Dock's Quit does, so that Claude asks before it stops work in progress: on a
    /// signal it no longer does. AppKit's request needs no "control Claude" permission, which an
    /// Apple event of our own would.
    #[cfg(target_os = "macos")]
    pub fn ask_to_quit() {
        use std::process::{Command, Stdio};
        const TERMINATE: &str = "ObjC.import('AppKit'); function run(pids) { pids.forEach(pid => \
             $.NSRunningApplication.runningApplicationWithProcessIdentifier(+pid).terminate) }";
        let claude = claude().unwrap_or_default();
        // Should this fail, Claude stays open, and that is what whoever waits for it says.
        let _ = Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", TERMINATE])
            .args(claude.iter().map(i32::to_string))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    #[cfg(target_os = "macos")]
    pub fn can_launch() -> bool {
        true
    }

    #[cfg(target_os = "macos")]
    pub fn launch() -> anyhow::Result<()> {
        use anyhow::Context as _;
        let status = std::process::Command::new("/usr/bin/open")
            .args(["-b", "com.anthropic.claudefordesktop"])
            .stdin(std::process::Stdio::null())
            .status()
            .context("starting Claude")?;
        anyhow::ensure!(status.success(), "could not start Claude ({status})");
        Ok(())
    }

    /// What starts Claude on Linux, as its menu entry does.
    #[cfg(target_os = "linux")]
    const COMMAND: &str = "claude-desktop";

    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Role {
        Main,
        /// The network service that writes Claude's cookies is one of them.
        Helper,
    }

    /// What a process is to Claude, by its name and command line. The official package runs as
    /// `claude-desktop`; community builds run as `Claude`, or as Electron with claude-desktop on its
    /// command line. The helpers of an Electron that other apps use too name only the folder Claude
    /// keeps its data in. Claude's crash reporter, which stays behind once Claude has quit, and
    /// Claude Code (`claude`) are neither. A process that has ended, but that its parent has not
    /// noted yet, has no command line left.
    #[cfg(target_os = "linux")]
    pub fn role(name: &str, command: impl FnOnce() -> Vec<u8>) -> Option<Role> {
        let electron = name == "electron";
        if !electron && name != "Claude" && !name.starts_with("claude-desktop") {
            return None;
        }
        // NUL bytes end the arguments, but one that Chromium forked and renamed has spaces.
        let command = String::from_utf8_lossy(&command()).replace('\0', " ");
        let has_its_data = |arg: &str| arg.starts_with("user-data-dir=") && arg.trim_end().ends_with("/Claude");
        let is_claude = !electron || command.contains("claude-desktop") || command.split(" --").any(has_its_data);
        if command.is_empty() || !is_claude {
            return None;
        }
        // Chromium starts each of its helpers with one.
        Some(if command.contains(" --type=") { Role::Helper } else { Role::Main })
    }

    /// This user's processes that are Claude's; `None` when the table cannot be read.
    #[cfg(target_os = "linux")]
    fn pids(wanted: &[Role]) -> Option<Vec<i32>> {
        use std::os::unix::fs::MetadataExt as _;
        let me = unsafe { libc::geteuid() };
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else { continue };
            if !entry.metadata().is_ok_and(|md| md.uid() == me) {
                continue;
            }
            let path = entry.path();
            let name = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
            let command = || std::fs::read(path.join("cmdline")).unwrap_or_default();
            if role(name.trim_end(), command).is_some_and(|role| wanted.contains(&role)) {
                found.push(pid);
            }
        }
        Some(found)
    }

    #[cfg(target_os = "linux")]
    pub fn claude() -> Option<Vec<i32>> {
        pids(&[Role::Main])
    }

    #[cfg(target_os = "linux")]
    pub fn started(pid: i32) -> Option<f64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Counted after the name, the second field, which can have spaces and parentheses: the 22nd,
        // in clock ticks since the system started.
        let ticks: f64 = stat.rsplit(')').next()?.split_whitespace().nth(19)?.parse().ok()?;
        let up: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
        let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        Some(crate::fsx::now_secs() - (up - ticks / per_second))
    }

    /// Claude or any of its helpers.
    #[cfg(target_os = "linux")]
    pub fn app_running() -> bool {
        pids(&[Role::Main, Role::Helper]).is_none_or(|found| !found.is_empty())
    }

    /// SIGTERM to Claude itself, which then takes its helpers along.
    #[cfg(target_os = "linux")]
    pub fn ask_to_quit() {
        for pid in claude().unwrap_or_default() {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }

    /// Whether Claude can be started: community builds go by other names.
    #[cfg(target_os = "linux")]
    pub fn can_launch() -> bool {
        std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(COMMAND).is_file()))
    }

    /// Start Claude in a session of its own: it must not end with the terminal CC Same runs in, nor
    /// get its Ctrl-C.
    #[cfg(target_os = "linux")]
    pub fn launch() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};
        let mut claude = Command::new(COMMAND);
        claude.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let own_session = || match unsafe { libc::setsid() } {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        };
        let mut claude = unsafe { claude.pre_exec(own_session) }.spawn().context("starting Claude")?;
        // Until its end is noted, a process that has ended stays in the table.
        std::thread::spawn(move || claude.wait());
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn app_running() -> bool {
        claude().is_none_or(|found| !found.is_empty())
    }

    /// On Linux the system's package manager updates Claude.
    #[cfg(not(target_os = "macos"))]
    pub fn updating() -> bool {
        false
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn ask_to_quit() {}

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn can_launch() -> bool {
        false
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn launch() -> anyhow::Result<()> {
        anyhow::bail!("starting Claude is not supported on this system yet")
    }

    /// Claude and its helpers, which are the same program.
    #[cfg(windows)]
    pub fn claude() -> Option<Vec<u32>> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut found = Vec::new();
            let mut ok = Process32FirstW(snap, &mut entry) != 0;
            while ok {
                let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if exe.eq_ignore_ascii_case("claude.exe") {
                    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
                    if !handle.is_null() {
                        let mut buf = [0u16; 1024];
                        let mut size = buf.len() as u32;
                        if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0 {
                            let path = String::from_utf16_lossy(&buf[..size as usize]).to_lowercase();
                            // Desktop lives in ...\AnthropicClaude\app-<version>\ or a Store
                            // package; the Claude Code CLI (also claude.exe) does not.
                            if path.contains("anthropicclaude")
                                || path.contains("\\windowsapps\\claude")
                                || path.contains("\\app-")
                            {
                                found.push(entry.th32ProcessID);
                            }
                        }
                        CloseHandle(handle);
                    }
                }
                ok = Process32NextW(snap, &mut entry) != 0;
            }
            CloseHandle(snap);
            Some(found)
        }
    }

    #[cfg(windows)]
    pub fn started(pid: u32) -> Option<f64> {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        let mut times = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
        let [started, ended, kernel, user] = &mut times;
        let read = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let read = GetProcessTimes(handle, started, ended, kernel, user) != 0;
            CloseHandle(handle);
            read
        };
        // Counted from 1601, in steps of 100 ns.
        let steps = u64::from(started.dwHighDateTime) << 32 | u64::from(started.dwLowDateTime);
        read.then(|| steps as f64 / 1e7 - 11_644_473_600.0)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    pub fn claude() -> Option<Vec<u32>> {
        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    pub fn started(_: u32) -> Option<f64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_asking_and_waiting_shows_in_its_log() {
        let asked = b"2026-10-01 20:00:00 [info] beforeQuit: handler fired, going down\n\
2026-10-01 20:00:00 [info] beforeQuit: vetoed by before-quit interceptor\n";
        assert_eq!(quit_news(asked), Some(Quitting::Confirming));
        let waiting =
            b"2026-10-01 20:00:09 [info] [updater-guard] restart deferred; 2 local session(s) still running\n";
        assert_eq!(quit_news(waiting), Some(Quitting::AfterWork));
        assert_eq!(quit_news(b"2026-10-01 20:00:00 [info] willQuit: handler is ready for quit, so quitting\n"), None);
        let hidden = b"2026-12-23 20:00:00 [info] beforeQuit: staying up out of sight instead of quitting\n";
        assert_eq!(quit_news(hidden), Some(Quitting::Asked));
    }

    /// A stand-in for Claude while it quits: whether it runs, and its log.
    struct Claude {
        _dir: tempfile::TempDir,
        log: PathBuf,
        running: std::sync::Arc<AtomicBool>,
    }

    impl Claude {
        fn new() -> Claude {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("main.log");
            fs::write(&log, "2026-10-01 20:00:00 [info] started\n").unwrap();
            Claude { _dir: dir, log, running: std::sync::Arc::new(AtomicBool::new(true)) }
        }

        fn says(&self, line: &str) {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&self.log).unwrap();
            writeln!(f, "2026-10-01 20:00:01 [info] {line}").unwrap();
        }

        /// Its log from now on, as `quit` reads it right before asking Claude to quit.
        fn log(&self) -> QuitLog {
            QuitLog::start(&self.log)
        }

        /// Wait for it to quit as `quit` does, with `limits` in milliseconds; what was heard, and how
        /// it ended.
        fn wait(
            &self,
            mut log: QuitLog,
            stop: &AtomicBool,
            limits: (u64, u64),
        ) -> (Vec<Quitting>, Result<(), NotReady>) {
            let heard = std::sync::Mutex::new(Vec::new());
            let tell = |q: Quitting| heard.lock().unwrap().push(q);
            let watch = Watch { progress: Some(&tell), stop: Some(stop) };
            let running = self.running.clone();
            let limits = (Duration::from_millis(limits.0), Duration::from_millis(limits.1));
            // Asked once more, it does quit.
            let ask = || self.running.store(false, Ordering::Relaxed);
            let result = wait_for_quit(|| running.load(Ordering::Relaxed), ask, &mut log, limits, &watch)
                .map_err(|e| *e.downcast_ref::<NotReady>().unwrap());
            (heard.into_inner().unwrap(), result)
        }
    }

    #[test]
    fn cancelling_in_claude_then_stopping_here_changes_nothing() {
        let claude = Claude::new();
        let stop = AtomicBool::new(false);
        let log = claude.log();
        std::thread::scope(|s| {
            s.spawn(|| {
                claude.says("beforeQuit: vetoed by before-quit interceptor");
                // Cancel in Claude says nothing; the user stops waiting here instead.
                std::thread::sleep(Duration::from_millis(200));
                stop.store(true, Ordering::Relaxed);
            });
            let (heard, result) = claude.wait(log, &stop, (5000, 5000));
            assert_eq!(heard, [Quitting::Asked, Quitting::Confirming]);
            assert_eq!(result, Err(NotReady::Stopped));
        });
    }

    #[test]
    fn waiting_for_claudes_work_waits_as_long_as_it_takes() {
        let claude = Claude::new();
        let stop = AtomicBool::new(false);
        let log = claude.log();
        std::thread::scope(|s| {
            s.spawn(|| {
                claude.says("beforeQuit: vetoed by before-quit interceptor");
                // The user reads the question for a moment (longer than one look at the log).
                std::thread::sleep(Duration::from_millis(400));
                claude.says("[updater-guard] restart deferred; 1 local session(s) still running");
                // Longer than either limit: the user chose to wait.
                std::thread::sleep(Duration::from_millis(1800));
                claude.says("[updater-guard] all local sessions idle; restarting");
                claude.running.store(false, Ordering::Relaxed);
            });
            let (heard, result) = claude.wait(log, &stop, (300, 1500));
            assert_eq!(heard, [Quitting::Asked, Quitting::Confirming, Quitting::AfterWork]);
            assert_eq!(result, Ok(()));
        });
    }

    #[test]
    fn claude_that_only_goes_out_of_sight_is_asked_once_more() {
        let claude = Claude::new();
        let log = claude.log();
        claude.says("beforeQuit: staying up out of sight instead of quitting");
        let (heard, result) = claude.wait(log, &AtomicBool::new(false), (5000, 5000));
        assert_eq!((heard, result), (vec![Quitting::Asked], Ok(())));
    }

    #[test]
    fn claude_gets_a_limit_for_saying_nothing_and_for_asking() {
        let claude = Claude::new();
        let stop = AtomicBool::new(false);
        assert_eq!(claude.wait(claude.log(), &stop, (300, 5000)), (vec![Quitting::Asked], Err(NotReady::StillOpen)));
        // Asked, and nobody answers: the longer limit, then give up.
        claude.says("beforeQuit: vetoed by before-quit interceptor");
        let started = Instant::now();
        let mut log = QuitLog::start(&claude.log);
        log.offset = 0;
        let running = claude.running.clone();
        let result = wait_for_quit(
            || running.load(Ordering::Relaxed),
            || (),
            &mut log,
            (Duration::from_millis(100), Duration::from_millis(400)),
            &Watch::default(),
        );
        assert_eq!(result.unwrap_err().downcast_ref::<NotReady>(), Some(&NotReady::StillOpen));
        assert!(started.elapsed() >= Duration::from_millis(400), "{:?}", started.elapsed());
    }

    #[test]
    fn the_quit_log_is_read_as_it_grows() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.log");
        fs::write(&path, "an old veto: beforeQuit: vetoed by before-quit interceptor\n").unwrap();
        let mut log = QuitLog::start(&path);
        assert_eq!(log.read(), None, "only what comes after the request counts");
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        // Half a line is left for the next look.
        write!(f, "beforeQuit: vetoed by before-quit").unwrap();
        assert_eq!(log.read(), None);
        writeln!(f, " interceptor").unwrap();
        assert_eq!(log.read(), Some(Quitting::Confirming));
        writeln!(f, "[updater-guard] restart deferred; 1 local session(s) still running").unwrap();
        assert_eq!(log.read(), Some(Quitting::AfterWork));
        // Claude started a new log.
        fs::write(&path, "x\n").unwrap();
        assert_eq!(log.read(), None);
    }

    /// The paths macOS gives for what Claude Desktop 4 runs.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_claude_and_its_helpers_keep_a_switch_waiting() {
        let at = |p: &str| format!("/Applications/Claude.app/Contents/{p}");
        let app = |p: &str| process::is_app(at(p).as_bytes());
        assert!(app("MacOS/Claude"));
        assert!(app("Frameworks/Claude Helper.app/Contents/MacOS/Claude Helper"));
        assert!(app("Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer)"));
        // These can keep running once Claude has quit, and never touch its sign-in.
        assert!(!app("Frameworks/Electron Framework.framework/Versions/A/Helpers/chrome_crashpad_handler"));
        assert!(!app("Helpers/disclaimer"));
        assert!(!app("Helpers/chrome-native-host"));
        assert!(!app("Frameworks/Squirrel.framework/Versions/A/Resources/ShipIt"));
        // The updater, by its real path or the short one, and only Claude's.
        assert!(process::is_updater(at("Frameworks/Squirrel.framework/Versions/A/Resources/ShipIt").as_bytes()));
        assert!(process::is_updater(at("Frameworks/Squirrel.framework/Resources/ShipIt").as_bytes()));
        let other =
            b"/Applications/GitHub Desktop.app/Contents/Frameworks/Squirrel.framework/Versions/A/Resources/ShipIt";
        assert!(!process::is_updater(other));
    }

    /// What /proc gives for the official package (19.56994.1) and for community builds.
    #[cfg(target_os = "linux")]
    #[test]
    fn claude_and_its_helpers_are_told_from_what_can_outlive_them() {
        use process::Role::{Helper, Main};
        let role = |name: &str, command: &str| process::role(name, || command.replace(' ', "\0").into_bytes());
        let claude = "/usr/lib/claude-desktop/claude-desktop";
        assert_eq!(role("claude-desktop", claude), Some(Main));
        assert_eq!(role("claude-desktop", &format!("{claude} claude://code/new")), Some(Main));
        assert_eq!(role("claude-desktop", &format!("{claude} --type=zygote --no-zygote-sandbox")), Some(Helper));
        let renamed = |name: &str, command: String| process::role(name, || command.into_bytes());
        assert_eq!(renamed("claude-desktop", format!("{claude} --type=renderer --lang=en-US")), Some(Helper));
        assert_eq!(role("claude-desktop", ""), None, "ended, not cleaned up yet");
        assert_eq!(role("electron", "/usr/bin/electron /usr/lib/claude-desktop/app.asar"), Some(Main));
        assert_eq!(role("electron", "/usr/bin/electron /usr/lib/other/app.asar"), None);
        // An Electron that several apps share.
        let helper = |of: &str| {
            format!("/usr/lib/electron/electron --type=utility --user-data-dir=/home/a/.config/{of} --lang=C")
        };
        assert_eq!(role("electron", &helper("Claude")), Some(Helper));
        assert_eq!(renamed("electron", helper("Claude")), Some(Helper));
        assert_eq!(role("electron", &helper("Other")), None);
        assert_eq!(role("chrome_crashpad", "/usr/lib/claude-desktop/chrome_crashpad_handler --no-rate-limit"), None);
        assert_eq!(role("claude", "claude --plugin-dir /usr/lib/claude-desktop/resources"), None);
    }

    const ACCT: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const ORG_A: &str = "0a0a0a0a-0000-4000-8000-000000000001";
    const ORG_B: &str = "0b0b0b0b-0000-4000-8000-000000000002";

    /// An "Initialization succeeded" line about `ACCT` and `org`, as Desktop writes it.
    fn init_line(org: &str) -> String {
        format!("2026-08-18 17:26:17 [info] {INIT_MARKER} \u{2014} accountId={ACCT}, orgId={org}, existingSessions=0\n")
    }

    /// Log lines of no interest, `n` bytes or a little more.
    fn noise(tag: &str, n: usize) -> String {
        let line = format!("2026-08-18 17:26:18 [info] [process-memory] {tag} tree_rss_sum=2671MB\n");
        line.repeat(n / line.len() + 1)
    }

    /// Write a log last changed `secs` after the epoch.
    fn log_file(path: &Path, text: &str, secs: u64) {
        fs::write(path, text).unwrap();
        let t = std::time::UNIX_EPOCH + Duration::from_secs(secs);
        fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn the_system_tells_when_a_process_started() {
        use std::process::{Command, Stdio};
        // Either waits for its input.
        let program = if cfg!(windows) { "cmd" } else { "cat" };
        let before = fsx::now_secs();
        let mut child = Command::new(program).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        let after = fsx::now_secs();
        let started = process::started(child.id() as _);
        child.kill().unwrap();
        child.wait().unwrap();
        // Linux counts in steps of 10 ms, and Windows keeps time in steps of 16.
        assert!((before - 0.1..after + 0.1).contains(&started.unwrap()), "{started:?}, not in {before}..{after}");
    }

    /// A context reading Desktop's log from the folders `names` in `tmp`.
    fn log_ctx<const N: usize>(tmp: &Path, names: [&str; N]) -> (Ctx, [PathBuf; N]) {
        use crate::{Config, FakeDesktop, LogSink, Paths};
        let dirs = names.map(|name| tmp.join(name));
        dirs.iter().for_each(|dir| fs::create_dir_all(dir).unwrap());
        let mut paths = Paths::new(tmp.join("data"), tmp.join("state"));
        paths.desktop_logs = dirs.to_vec();
        (Ctx::new(paths, Config::default(), FakeDesktop::default(), LogSink::Silent), dirs)
    }

    /// Where Desktop has moved its log, the `main.log` it left behind stands still for months.
    #[test]
    fn the_newest_log_of_all_folders_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, [old, new]) = log_ctx(tmp.path(), ["old", "new"]);
        log_file(&old.join("main.log"), &init_line(ORG_A), 1_000);
        let before = last_init(&ctx).unwrap();
        assert_eq!(before.org, ORG_A);
        log_file(&new.join("main.log"), &init_line(ORG_B), 2_000);
        let after = last_init(&ctx).unwrap();
        assert_eq!(after.org, ORG_B);
        assert_ne!(before.marker, after.marker, "the same place in another main.log");
        assert_eq!(log_files(&ctx), [new.join("main.log"), old.join("main.log")]);
    }

    /// The file called `main1.log` after a rotation is another one than before, and can be longer.
    #[test]
    fn a_rotated_log_is_read_afresh() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, [logs]) = log_ctx(tmp.path(), ["logs"]);
        let (main, main1) = (logs.join("main.log"), logs.join("main1.log"));
        log_file(&main1, &(init_line(ORG_A) + &noise("old", 2_000)), 1_000);
        log_file(&main, &noise("new", 100), 2_000);
        assert_eq!(last_init(&ctx).unwrap().org, ORG_A);
        // Desktop loads organization B, writes on, and rotates its logs.
        log_file(&main1, &(noise("new", 100) + &init_line(ORG_B) + &noise("more", 4_000)), 2_000);
        log_file(&main, &noise("fresh", 50), 3_000);
        assert_eq!(last_init(&ctx).unwrap().org, ORG_B);
    }

    /// A re-read starts 512 bytes before where the last one ended, which can be inside the time
    /// stamp of the line found last time. That line keeps its time.
    #[test]
    fn a_line_found_again_in_the_overlap_keeps_its_time() {
        use std::io::Write as _;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.log");
        let head = noise("head", 1_100);
        let line = init_line(ORG_A);
        // Pad so that the next read starts 5 bytes into the line's time stamp.
        let pad = "x".repeat(512 + 5 - line.len() - 1) + "\n";
        fs::write(&path, format!("{head}{line}{pad}")).unwrap();
        let mut scan = LogScan::default();
        assert_eq!(scan_log(&path, &mut scan), Some((ACCT.into(), ORG_A.into())));
        let (at, time) = (scan.found_at, scan.found_time);
        assert!(time.is_some());
        assert_eq!(scan.offset - 512, head.len() as u64 + 5, "the overlap starts in the time stamp");
        write!(fs::OpenOptions::new().append(true).open(&path).unwrap(), "{}", noise("later", 10)).unwrap();
        assert_eq!(scan_log(&path, &mut scan), Some((ACCT.into(), ORG_A.into())));
        assert_eq!((scan.found_at, scan.found_time), (at, time));
    }
}
