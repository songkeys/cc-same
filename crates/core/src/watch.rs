//! The background agent: notice changes, wait for Desktop to finish writing, sync.

use crate::apply;
use crate::config::State;
use crate::ctx::Ctx;
use crate::desktop;
use crate::fsx;
use crate::model::{AppState, Partition, Surface};
use crate::notify::notify;
use crate::scan;
use crate::service::Heartbeat;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long to go without a sync when nothing seems to have changed.
const FULL_EVERY: Duration = Duration::from_secs(5 * 60);
/// How soon to try again after a sync that had errors.
const RETRY_AFTER: Duration = Duration::from_secs(60);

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

/// Time and size of a file or folder, when it is there.
type Stamp = Option<(i128, u64)>;

/// What decides a sync, read cheaply enough to do every other second: what Desktop is doing, our
/// settings, and the stamps of each index folder and of the collection files in it. The folder's
/// own time tells of all its sessions, however many: Desktop saves one through a temporary file
/// beside it, and a file that comes or goes changes the time of its folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Look {
    app: AppState,
    settings: Stamp,
    folders: BTreeMap<Partition, Vec<Stamp>>,
}

impl Look {
    pub fn take(ctx: &Ctx) -> Look {
        let stamp = |path: &Path| fs::symlink_metadata(path).ok().map(|md| (fsx::mtime_ns(&md), md.len()));
        let folder = |p: Partition| {
            let files = p.surface.collections().iter().map(|rel| stamp(&p.path.join(rel)));
            let stamps = std::iter::once(stamp(&p.path)).chain(files).collect();
            (p, stamps)
        };
        Look {
            app: desktop::detect(ctx),
            settings: stamp(&ctx.paths.config_file()),
            folders: Surface::ALL.into_iter().flat_map(|s| scan::discover(ctx, s)).map(folder).collect(),
        }
    }

    /// Take the folders Desktop has not loaded as they are `now`, after a sync: what changed there
    /// is our own writing. A loaded one stays as it was before, so that a change Desktop made
    /// meanwhile still brings on the next sync.
    fn absorb(&mut self, now: Look) {
        self.folders.extend(now.folders.into_iter().filter(|(p, _)| !self.app.loaded(p)));
    }
}

/// A brand-new account has no index folder until its first session is saved. Desktop's log
/// already names its organization, so create the folder and let first-join seeding fill it. Only
/// for the account that is open: the newest line in the log can still be about one that was left,
/// and removed since.
pub fn ensure_active_partition(ctx: &Ctx, app: &AppState, state: &State) {
    let (Some(acct), Some(org)) = (&app.open_account, &app.open_org) else { return };
    let cfg = ctx.config();
    if !cfg.auto_join_new || cfg.is_excluded(acct, org) || state.known(Surface::Code).is_empty() {
        return;
    }
    let path = ctx.paths.surface_root(Surface::Code).join(acct).join(org);
    if fs::symlink_metadata(&path).is_ok() {
        return;
    }
    match fsx::ensure_real_dir(&path, &ctx.paths.user_data) {
        Ok(()) => ctx.log(format!("created index folder for new account {}/{}", &acct[..8], &org[..8])),
        Err(e) => ctx.log(format!("cannot create index folder {}: {e}", path.display())),
    }
}

/// Entry point for background-agent binaries: `[--user-data <dir>] [--state-dir <dir>] [watch]`.
/// Logs to the log file and runs until the process is stopped.
pub fn run_agent(args: impl IntoIterator<Item = std::ffi::OsString>) {
    use crate::{Config, Ctx, FakeDesktop, LogSink, Paths};
    use std::path::PathBuf;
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

/// Run until `stop` is set (or forever). Errors are logged and the loop keeps going.
pub fn run(ctx: &Ctx, opts: &WatchOptions, stop: &AtomicBool) {
    ctx.log(format!("watch started (pid {}, v{})", std::process::id(), crate::VERSION));
    let started = fsx::now_secs();
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    // What the last sync started from, and when the next one is due even if nothing changes.
    let mut seen: Option<Look> = None;
    let mut due = Instant::now();
    let mut passes = 0u64;
    // The heartbeat has a thread of its own, from the start: a long first sync must not make a
    // working agent look dead to the app. It stops when the loop below lets go of `beating`.
    let (beating, stopped) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || loop {
            Heartbeat {
                pid: std::process::id(),
                version: crate::VERSION.into(),
                exe: exe.clone(),
                started_at: started,
                heartbeat_at: fsx::now_secs(),
            }
            .write(&ctx.paths);
            if stopped.recv_timeout(Duration::from_secs(15)) != Err(RecvTimeoutError::Timeout) {
                break;
            }
        });
        while !stop.load(Ordering::Relaxed) {
            passes += 1;
            if let Err(e) = ctx.reload_config() {
                ctx.debug(format!("config: {e}"));
            }
            let mut look = Look::take(ctx);
            if seen.as_ref() != Some(&look) || Instant::now() >= due {
                let was_running = seen.as_ref().map(|s| s.app.running);
                let quit = was_running == Some(true) && !look.app.running;
                if seen.is_some() && !quit {
                    // Let Desktop finish a burst of writes before copying anything.
                    let deadline = Instant::now() + Duration::from_secs(6);
                    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(800));
                        let next = Look::take(ctx);
                        if next == look {
                            break;
                        }
                        look = next;
                    }
                }
                ensure_active_partition(ctx, &look.app, &State::load(&ctx.paths));
                // An account Claude signs in to joins the list even with no window open.
                crate::accounts::observe(ctx);
                let clean = match apply::run_sync(ctx, "watch") {
                    Ok((_, out)) => {
                        if out.applied_total() > 0 || !out.errors.is_empty() {
                            let kinds: Vec<String> = out.applied.iter().map(|(k, n)| format!("{k:?} {n}")).collect();
                            ctx.log(format!(
                                "sync: {}{}",
                                kinds.join(", "),
                                if out.errors.is_empty() {
                                    String::new()
                                } else {
                                    format!(", {} error(s)", out.errors.len())
                                }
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
                        out.errors.is_empty()
                    }
                    Err(e) => {
                        ctx.log(format!("watch: {e:#}"));
                        false
                    }
                };
                due = Instant::now() + if clean { FULL_EVERY } else { RETRY_AFTER };
                look.absorb(Look::take(ctx));
                if was_running.is_some_and(|was| was != look.app.running) {
                    ctx.log(if look.app.running { "Claude started" } else { "Claude quit" });
                }
                seen = Some(look);
            }
            if opts.iterations.is_some_and(|max| passes >= max) {
                break;
            }
            // With Claude closed nothing is in a hurry, and most of a look goes into telling whether
            // it runs, by the list of all processes.
            let open = seen.as_ref().is_some_and(|s| s.app.running);
            std::thread::sleep(opts.interval * if open { 1 } else { 5 });
        }
        drop(beating);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, FakeDesktop, LogSink, Paths};

    const OPEN: &str = "aaaaaaaa-0000-4000-8000-000000000001/0a0a0a0a-0000-4000-8000-000000000001";
    const OTHER: &str = "bbbbbbbb-0000-4000-8000-000000000002/0b0b0b0b-0000-4000-8000-000000000002";

    #[test]
    fn what_claude_changes_shows_and_what_we_write_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let mut paths = Paths::new(tmp.path().join("Claude"), tmp.path().join("state"));
        paths.desktop_logs = vec![tmp.path().join("logs")];
        let sessions = paths.surface_root(Surface::Code);
        let fake = FakeDesktop { running: Some(true), active: Some(vec![OPEN.into()]), ..Default::default() };
        let ctx = Ctx::new(paths, Config::default(), fake, LogSink::Silent);
        let save = |account: &str, file: &str| {
            std::thread::sleep(Duration::from_millis(20)); // some file systems keep coarse times
            let path = sessions.join(account).join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path.with_extension("tmp"), "{}").unwrap();
            fs::rename(path.with_extension("tmp"), path).unwrap();
        };
        for account in [OPEN, OTHER] {
            save(account, "local_chat.json");
            save(account, "scheduled-tasks.json");
        }
        let start = Look::take(&ctx);
        assert_eq!(Look::take(&ctx), start);

        // A sync copies a session to the account Claude does not have open: that is no news.
        let mut seen = start.clone();
        save(OTHER, "local_chat.json");
        assert_ne!(Look::take(&ctx), seen);
        seen.absorb(Look::take(&ctx));
        assert_eq!(Look::take(&ctx), seen);

        // Claude saves the session again while a sync runs: the next look still shows it.
        save(OPEN, "local_chat.json");
        seen.absorb(Look::take(&ctx));
        assert_ne!(Look::take(&ctx), seen);

        // A task list written as it is, without a new file in the folder, shows as well.
        let seen = Look::take(&ctx);
        fs::write(sessions.join(OPEN).join("scheduled-tasks.json"), r#"{"scheduledTasks":[]}"#).unwrap();
        assert_ne!(Look::take(&ctx), seen);
    }
}
