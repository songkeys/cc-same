//! End-to-end behaviour of the sync against fake Claude Desktop data folders.
//! Every test builds its own temporary tree; nothing touches real data.

use cc_same_core::apply::{apply_plan, run_sync};
use cc_same_core::plan::build_plan;
use cc_same_core::watch::{self, WatchOptions};
use cc_same_core::{
    accounts, desktop, fsx, scan, snapshot, Config, Ctx, FakeDesktop, LogSink, Partition, Paths, Plan, State, Surface,
};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const A: (&str, &str) = ("aaaaaaaa-0000-4000-8000-000000000001", "0a0a0a0a-0000-4000-8000-000000000001");
const B: (&str, &str) = ("bbbbbbbb-0000-4000-8000-000000000002", "0b0b0b0b-0000-4000-8000-000000000002");
const C: (&str, &str) = ("cccccccc-0000-4000-8000-000000000003", "0c0c0c0c-0000-4000-8000-000000000003");

fn key(p: (&str, &str)) -> String {
    format!("{}/{}", p.0, p.1)
}

fn uid() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (t >> 32) as u32,
        (t >> 16) as u16,
        n & 0xfff,
        (t & 0xfff) as u16,
        n
    )
}

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    user_data: PathBuf,
    state_dir: PathBuf,
    logs: PathBuf,
    projects: PathBuf,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let env = Env {
            user_data: root.join("Claude"),
            state_dir: root.join("state"),
            logs: root.join("logs"),
            projects: root.join("projects"),
            root,
            _tmp: tmp,
        };
        fs::create_dir_all(&env.user_data).unwrap();
        fs::create_dir_all(&env.logs).unwrap();
        fs::create_dir_all(env.projects.join("-tmp-proj")).unwrap();
        env
    }

    fn paths(&self) -> Paths {
        let mut p = Paths::new(self.user_data.clone(), self.state_dir.clone());
        p.desktop_logs = vec![self.logs.clone()];
        p.projects = vec![self.projects.clone()];
        p.claude_settings = self.root.join("claude-settings.json");
        p.claude_json = self.root.join("claude.json");
        p
    }

    /// `running`/`active` simulate Claude Desktop; `None` = read from the fake files.
    fn ctx_with(&self, running: bool, active: Option<Vec<String>>) -> Ctx {
        let paths = self.paths();
        let config = Config::load(&paths).unwrap();
        Ctx::new(paths, config, FakeDesktop { running: Some(running), active, ..Default::default() }, LogSink::Silent)
    }

    fn ctx(&self) -> Ctx {
        self.ctx_with(false, None)
    }

    fn code(&self, p: (&str, &str)) -> PathBuf {
        let d = self.user_data.join(Surface::Code.dir_name()).join(p.0).join(p.1);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn list(&self, p: (&str, &str)) -> Partition {
        let (surface, path) = (Surface::Code, self.code(p));
        Partition { surface, acct: p.0.into(), org: p.1.into(), path, is_link: false }
    }

    fn record(&self, p: (&str, &str), u: &str, mtime_ms: i64, fields: Value) -> PathBuf {
        let mut data = json!({
            "sessionId": format!("local_{u}"), "cliSessionId": format!("cli-{}", &u[..8]),
            "cwd": "/tmp/proj", "originCwd": "/tmp/proj", "title": "t", "isArchived": false,
            "createdAt": 1, "lastActivityAt": mtime_ms, "permissionMode": "default",
            "remoteMcpServersConfig": [], "bridgeSessionIds": [], "sessionPermissionUpdates": [],
        });
        for (k, v) in fields.as_object().unwrap() {
            data[k] = v.clone();
        }
        // The way Desktop saves: through a temporary file, renamed into place.
        let path = self.code(p).join(format!("local_{u}.json"));
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&data).unwrap()).unwrap();
        set_mtime(&tmp, mtime_ms);
        fs::rename(&tmp, &path).unwrap();
        path
    }

    fn tomb(&self, p: (&str, &str), id: &str, ts_ms: i64) {
        fs::write(self.code(p).join(format!("deleted_{id}")), ts_ms.to_string()).unwrap();
    }

    fn read(&self, p: (&str, &str), u: &str) -> Value {
        let path = self.user_data.join(Surface::Code.dir_name()).join(p.0).join(p.1).join(format!("local_{u}.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn exists(&self, p: (&str, &str), name: &str) -> bool {
        self.user_data.join(Surface::Code.dir_name()).join(p.0).join(p.1).join(name).exists()
    }

    fn mtime_ms(&self, p: (&str, &str), name: &str) -> i128 {
        let md = fs::metadata(self.code(p).join(name)).unwrap();
        fsx::mtime_ns(&md).div_euclid(1_000_000)
    }

    fn sync(&self) {
        self.sync_with(&self.ctx());
    }

    fn sync_with(&self, ctx: &Ctx) -> cc_same_core::apply::Outcome {
        let (_, out) = run_sync(ctx, "test").unwrap();
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert!(self.plan(ctx).is_empty(), "a sync leaves nothing for the next one");
        out
    }

    fn plan(&self, ctx: &Ctx) -> Plan {
        build_plan(ctx, None, None).0
    }

    fn tasks(&self, p: (&str, &str), ids: &[&str], mtime_ms: i64) {
        let path = self.code(p).join("scheduled-tasks.json");
        let tasks: Vec<Value> = ids.iter().map(|i| json!({"id": i, "prompt": format!("p-{i}")})).collect();
        let body = serde_json::to_string_pretty(&json!({"scheduledTasks": tasks, "recordedSkips": {}})).unwrap();
        fs::write(&path, body).unwrap();
        set_mtime(&path, mtime_ms);
    }

    fn task_ids(&self, p: (&str, &str)) -> Vec<String> {
        let v: Value = serde_json::from_slice(&fs::read(self.code(p).join("scheduled-tasks.json")).unwrap()).unwrap();
        let mut ids: Vec<String> =
            v["scheduledTasks"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_string()).collect();
        ids.sort();
        ids
    }

    fn trash_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![self.state_dir.join("trash")];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(d) else { continue };
            for e in rd.flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    out.push(e.file_name().to_string_lossy().into_owned());
                }
            }
        }
        out
    }
}

fn set_mtime(path: &Path, ms: i64) {
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_millis(ms as u64)).unwrap();
}

// ---------------------------------------------------------------------------- core merge

#[test]
fn three_accounts_newest_wins_regardless_of_order() {
    let e = Env::new();
    let (x, y) = (uid(), uid());
    e.code(A);
    e.record(B, &x, 100_000, json!({"title": "from B (older)"}));
    e.record(C, &x, 200_000, json!({"title": "from C (newest)"}));
    e.record(A, &y, 150_000, json!({"title": "only in A"}));
    e.sync();
    for p in [A, B, C] {
        assert_eq!(e.read(p, &x)["title"], "from C (newest)");
        assert_eq!(e.read(p, &y)["title"], "only in A");
    }
    // mtime travels with the copy, so a copy never looks newer than its source
    assert_eq!(e.mtime_ms(A, &format!("local_{x}.json")), 200_000);
    assert_eq!(e.mtime_ms(B, &format!("local_{y}.json")), 150_000);
    assert!(e.plan(&e.ctx()).is_empty(), "second run must be a no-op");
}

#[test]
fn written_files_are_private_single_link_regular_files() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({}));
    e.code(B);
    e.sync();
    let md = fs::symlink_metadata(e.code(B).join(format!("local_{x}.json"))).unwrap();
    assert!(md.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
        assert_eq!(md.nlink(), 1);
    }
    let leftovers: Vec<_> = fs::read_dir(e.code(B))
        .unwrap()
        .flatten()
        .filter(|d| d.file_name().to_string_lossy().starts_with(fsx::TMP_PREFIX))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn account_bound_fields_stay_with_their_account() {
    let e = Env::new();
    let x = uid();
    e.record(
        A,
        &x,
        200_000,
        json!({
            "title": "A title", "bridgeSessionIds": ["bridge-A"], "isStarred": true,
            "remoteMcpServersConfig": [{"uuid": "conn-A", "name": "a", "tools": []}],
            "enabledMcpTools": {"conn-A:tool": true}, "remoteControlAutoEligible": true,
            "publishedArtifacts": [{"url": "https://claude.ai/artifact/a"}],
            "sessionPermissionUpdates": [{"type": "addDirectories", "directories": ["/x"]}],
        }),
    );
    e.record(B, &x, 100_000, json!({"title": "B title", "bridgeSessionIds": ["bridge-B"], "isStarred": false}));
    e.code(C);
    e.sync();
    let b = e.read(B, &x);
    assert_eq!(b["title"], "A title");
    assert_eq!(b["bridgeSessionIds"], json!(["bridge-B"]));
    assert_eq!(b["isStarred"], json!(false));
    assert_eq!(b["remoteMcpServersConfig"], json!([])); // B keeps its own (empty) connector list
    assert!(b.get("publishedArtifacts").is_none());
    assert_eq!(b["sessionPermissionUpdates"], json!([{"type": "addDirectories", "directories": ["/x"]}]));
    let c = e.read(C, &x);
    for k in [
        "bridgeSessionIds",
        "isStarred",
        "remoteMcpServersConfig",
        "enabledMcpTools",
        "remoteControlAutoEligible",
        "publishedArtifacts",
    ] {
        assert!(c.get(k).is_none(), "{k} leaked into a new copy");
    }
    // B continues the session later: A gets the new content but keeps its own bindings
    e.record(B, &x, 300_000, json!({"title": "renamed in B", "bridgeSessionIds": ["bridge-B"], "isStarred": false}));
    e.sync();
    let a = e.read(A, &x);
    assert_eq!(a["title"], "renamed in B");
    assert_eq!(a["bridgeSessionIds"], json!(["bridge-A"]));
    assert_eq!(a["isStarred"], json!(true));
    assert_eq!(a["remoteMcpServersConfig"][0]["uuid"], "conn-A");
    assert!(e.plan(&e.ctx()).is_empty());
}

/// A session over SSH leaves Claude running on the host, signed in to the account that started
/// it. Another account must not reconnect to that process (it would run on the first account's
/// plan), but the conversation still carries over.
#[test]
fn ssh_processes_stay_with_the_account_that_started_them() {
    let e = Env::new();
    let x = uid();
    e.record(
        A,
        &x,
        200_000,
        json!({
            "title": "continued in A",
            "sshConfig": {"sshHost": "user@example.invalid"},
            "sshRemoteTranscriptPath": "/home/user/.claude/projects/test/transcript.jsonl",
            "sshRemoteProcessId": "process-A",
            "sshReattach": {"processId": "process-A", "state": "adoptable"},
        }),
    );
    e.record(
        B,
        &x,
        100_000,
        json!({
            "sshRemoteProcessId": "process-B",
            "sshReattach": {"processId": "process-B", "state": "adoptable"},
        }),
    );
    e.code(C);
    e.sync();
    let (a, b, c) = (e.read(A, &x), e.read(B, &x), e.read(C, &x));
    assert_eq!(b["title"], "continued in A");
    assert_eq!(b["sshRemoteProcessId"], "process-B");
    assert_eq!(b["sshReattach"]["processId"], "process-B");
    assert!(c.get("sshRemoteProcessId").is_none() && c.get("sshReattach").is_none());
    for k in ["sshConfig", "sshRemoteTranscriptPath", "cliSessionId"] {
        assert_eq!(c[k], a[k], "{k} should travel");
    }
    assert!(e.plan(&e.ctx()).is_empty());
}

// ---------------------------------------------------------------------------- deletions

#[test]
fn deletion_travels_as_a_marker_and_goes_to_trash() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({"cliSessionId": "cli-x"}));
    e.code(B);
    e.sync();
    assert!(e.exists(B, &format!("local_{x}.json")));
    // Desktop deletes in A: record removed, markers for the session id and its transcript
    fs::remove_file(e.code(A).join(format!("local_{x}.json"))).unwrap();
    e.tomb(A, &x, 500_000);
    e.tomb(A, "cli-x", 500_000);
    e.sync();
    assert!(!e.exists(B, &format!("local_{x}.json")));
    assert!(e.exists(B, &format!("deleted_{x}")));
    assert!(e.exists(B, "deleted_cli-x"));
    assert!(e.trash_files().contains(&format!("local_{x}.json")));
}

#[test]
fn newer_session_beats_an_older_marker() {
    let e = Env::new();
    let x = uid();
    e.tomb(A, &x, 100_000);
    e.record(B, &x, 200_000, json!({"title": "alive again"}));
    e.sync();
    assert_eq!(e.read(A, &x)["title"], "alive again");
    assert!(!e.exists(A, &format!("deleted_{x}")));
}

#[test]
fn deleted_session_is_not_seeded_anywhere() {
    let e = Env::new();
    let x = uid();
    e.record(B, &x, 100_000, json!({}));
    e.tomb(A, &x, 200_000);
    e.code(C);
    e.sync();
    for p in [A, B, C] {
        assert!(!e.exists(p, &format!("local_{x}.json")));
        assert!(e.exists(p, &format!("deleted_{x}")));
    }
}

// ---------------------------------------------------------------------------- Desktop running

#[test]
fn loaded_index_is_never_modified_then_catches_up_after_quit() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({"title": "old"}));
    e.code(B);
    e.sync(); // both known now
    e.record(B, &x, 200_000, json!({"title": "newer in B"}));
    let path_a = e.code(A).join(format!("local_{x}.json"));
    let before = fs::read(&path_a).unwrap();
    let running = e.ctx_with(true, Some(vec![key(A)]));
    let plan = e.plan(&running);
    assert!(plan.actions.iter().all(|a| a.part.acct != A.0));
    assert!(plan.deferred_total() > 0);
    e.sync_with(&running);
    assert_eq!(fs::read(&path_a).unwrap(), before);
    e.sync(); // Desktop quit
    assert_eq!(e.read(A, &x)["title"], "newer in B");
}

#[test]
fn unknown_active_account_means_hands_off_everything() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({}));
    e.code(B);
    e.sync();
    e.record(A, &x, 200_000, json!({"title": "changed"}));
    let ctx = e.ctx_with(true, Some(vec![]));
    assert!(e.plan(&ctx).is_empty());
}

#[test]
fn first_join_seeds_a_loaded_new_account_additively() {
    let e = Env::new();
    let (x, y, z) = (uid(), uid(), uid());
    e.record(A, &x, 100_000, json!({"title": "x"}));
    e.record(B, &y, 100_000, json!({"title": "y"}));
    e.sync();
    // a brand-new account C signs in; Desktop has it loaded and already saved session z
    e.record(C, &z, 300_000, json!({"title": "z made in C"}));
    let running = e.ctx_with(true, Some(vec![key(C)]));
    let out = e.sync_with(&running);
    assert!(out.seeded_while_loaded.get(&key(C)).copied().unwrap_or(0) >= 2);
    assert_eq!(e.read(C, &x)["title"], "x");
    assert_eq!(e.read(C, &y)["title"], "y");
    assert_eq!(e.read(A, &z)["title"], "z made in C");
    assert!(State::load(&running.paths).pending_restart.is_some());
    // C is known now: later changes wait while it is loaded
    e.record(A, &x, 400_000, json!({"title": "x v2"}));
    e.sync_with(&running);
    assert_eq!(e.read(C, &x)["title"], "x");
    e.sync();
    assert_eq!(e.read(C, &x)["title"], "x v2");
    assert!(State::load(&running.paths).pending_restart.is_none(), "the hint clears once Claude quits");
}

#[test]
fn additive_write_never_clobbers_a_file_that_appeared() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({"title": "from A"}));
    e.code(B);
    let ctx = e.ctx();
    let mut state = State::load(&ctx.paths);
    let (plan, _, _) = build_plan(&ctx, None, Some(&state));
    e.record(B, &x, 150_000, json!({"title": "Desktop wrote this meanwhile"}));
    apply_plan(&ctx, plan, &mut state, "test").unwrap();
    assert_eq!(e.read(B, &x)["title"], "Desktop wrote this meanwhile");
}

// ---------------------------------------------------------------------------- robustness

#[test]
fn unreadable_record_is_left_alone() {
    let e = Env::new();
    let x = uid();
    let bad = e.code(A).join(format!("local_{x}.json"));
    fs::write(&bad, "{not json").unwrap();
    e.record(B, &x, 100_000, json!({"title": "good"}));
    e.code(C);
    let plan = e.plan(&e.ctx());
    assert!(plan.notes.iter().any(|n| n.contains("unreadable")));
    e.sync();
    assert_eq!(fs::read_to_string(&bad).unwrap(), "{not json");
    assert_eq!(e.read(C, &x)["title"], "good");
}

#[test]
fn mismatched_session_id_is_rejected() {
    let e = Env::new();
    let (x, other) = (uid(), uid());
    e.record(A, &x, 100_000, json!({"sessionId": format!("local_{other}")}));
    e.code(B);
    e.sync();
    assert!(!e.exists(B, &format!("local_{x}.json")));
}

#[cfg(unix)]
#[test]
fn symlinked_index_is_skipped_and_can_be_fixed() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({}));
    let link_parent = e.user_data.join(Surface::Code.dir_name()).join(B.0);
    fs::create_dir_all(&link_parent).unwrap();
    std::os::unix::fs::symlink(e.code(A), link_parent.join(B.1)).unwrap();
    let plan = e.plan(&e.ctx());
    assert!(plan.notes.iter().any(|n| n.contains("symlink")));
    assert!(plan.actions.iter().all(|a| a.part.acct != B.0));
    let fixed = snapshot::fix_symlinks(&e.ctx()).unwrap();
    assert_eq!(fixed.len(), 1);
    assert!(!fsx::is_symlink(&link_parent.join(B.1)));
    assert!(e.exists(B, &format!("local_{x}.json")));
    assert!(e.exists(A, &format!("local_{x}.json")));
}

#[test]
fn damaged_newest_copy_loses_to_a_healthy_copy_with_transcript() {
    let e = Env::new();
    let x = uid();
    fs::write(e.projects.join("-tmp-proj").join("cli-good.jsonl"), "{}\n").unwrap();
    // It remembers an earlier transcript, not the one the healthy copy points at.
    let damaged = json!({
        "cliSessionId": null, "transcriptUnavailable": true, "priorCliSessionIds": ["cli-earlier"], "title": "damaged",
    });
    e.record(A, &x, 300_000, damaged);
    e.record(B, &x, 200_000, json!({"cliSessionId": "cli-good", "title": "healthy"}));
    let plan = e.plan(&e.ctx());
    assert!(plan.notes.iter().any(|n| n.contains("transcript")));
    e.sync();
    assert_eq!(e.read(A, &x)["cliSessionId"], "cli-good");
    assert!(e.read(A, &x).get("transcriptUnavailable").is_none());
}

#[test]
fn a_cleared_conversation_is_not_a_lost_transcript() {
    let e = Env::new();
    let x = uid();
    fs::write(e.projects.join("-tmp-proj").join("cli-old.jsonl"), "{}\n").unwrap();
    e.record(A, &x, 100_000, json!({"cliSessionId": "cli-old"}));
    e.code(B);
    e.sync();
    // Cleared, then archived, in the account Claude has open. Desktop lists the transcript it
    // left in priorCliSessionIds before dropping cliSessionId.
    e.record(A, &x, 200_000, json!({"cliSessionId": null, "priorCliSessionIds": ["cli-old"], "isArchived": true}));
    let running = e.ctx_with(true, Some(vec![key(A)]));
    let plan = e.plan(&running);
    assert_eq!(plan.deferred_total(), 0);
    assert!(!plan.notes.iter().any(|n| n.contains("transcript")));
    e.sync_with(&running);
    assert!(e.read(B, &x)["cliSessionId"].is_null());
    assert_eq!(e.read(B, &x)["isArchived"], true);
    e.sync(); // Claude quit
    assert!(e.read(A, &x)["cliSessionId"].is_null());
    assert_eq!(e.read(A, &x)["isArchived"], true);
}

#[test]
fn excluded_partition_is_untouched() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({}));
    e.code(B);
    let ctx = e.ctx();
    let mut cfg = ctx.config();
    cfg.exclude.push(B.0.to_string());
    ctx.set_config(cfg);
    e.sync_with(&ctx);
    assert!(!e.exists(B, &format!("local_{x}.json")));
}

// ---------------------------------------------------------------------------- collections & hint

#[test]
fn collection_three_way_merge() {
    let e = Env::new();
    e.tasks(A, &["t1", "t2"], 200_000);
    e.tasks(B, &["t1", "t3"], 100_000);
    e.sync();
    assert_eq!(e.task_ids(A), ["t1", "t2", "t3"]);
    assert_eq!(e.task_ids(B), ["t1", "t2", "t3"]);
    // formatting follows Desktop's file
    assert!(fs::read_to_string(e.code(B).join("scheduled-tasks.json")).unwrap().starts_with("{\n  \""));
    // A deletes t2 -> gone everywhere
    e.tasks(A, &["t1", "t3"], 300_000);
    e.sync();
    assert_eq!(e.task_ids(B), ["t1", "t3"]);
    // a new account joining with its own task can add, not remove
    e.tasks(C, &["t9"], 400_000);
    e.sync();
    for p in [A, B, C] {
        assert_eq!(e.task_ids(p), ["t1", "t3", "t9"]);
    }
    assert!(e.plan(&e.ctx()).is_empty());
}

/// An account whose folder went away, removed here or by hand, starts over when it comes back.
/// Claude gives it an empty task list then, which deletes nothing anywhere.
#[test]
fn an_account_that_comes_back_starts_over() {
    for by_hand in [false, true] {
        let e = Env::new();
        let x = uid();
        e.record(A, &x, 100_000, json!({"title": "x"}));
        e.tasks(A, &["t1", "t2"], 100_000);
        e.tasks(B, &["t1"], 100_000);
        e.code(C);
        e.sync();
        assert!(e.exists(B, &format!("local_{x}.json")));
        if by_hand {
            fs::remove_dir_all(e.code(B).parent().unwrap()).unwrap();
            e.sync(); // the background agent notices
        } else {
            accounts::remove(&e.ctx(), B.0, true).unwrap();
        }
        assert_eq!(State::load(&e.paths()).known(Surface::Code), [key(A), key(C)]);
        e.tasks(B, &[], 900_000);
        e.sync();
        for p in [A, B, C] {
            assert_eq!(e.task_ids(p), ["t1", "t2"]);
            assert_eq!(e.read(p, &x)["title"], "x");
        }
    }
}

#[test]
fn collection_write_skipped_at_apply_keeps_the_old_base() {
    let e = Env::new();
    e.tasks(A, &["t1", "t2"], 100_000);
    e.tasks(B, &["t1", "t2"], 100_000);
    e.sync();
    e.tasks(A, &["t1"], 200_000); // A deletes t2
    let planner = e.ctx();
    let mut state = State::load(&planner.paths);
    let (plan, _, _) = build_plan(&planner, None, Some(&state));
    // Claude loads B between planning and applying: the write to B must be skipped
    let loaded_b = e.ctx_with(true, Some(vec![key(B)]));
    apply_plan(&loaded_b, plan, &mut state, "test").unwrap();
    assert_eq!(e.task_ids(B), ["t1", "t2"]);
    e.sync(); // Claude quit: B must now lose t2, not resurrect it in A
    assert_eq!(e.task_ids(A), ["t1"]);
    assert_eq!(e.task_ids(B), ["t1"]);
}

#[test]
fn archive_hint_matches_desktop_format() {
    let e = Env::new();
    let (x, y) = (uid(), uid());
    e.record(A, &x, 100_000, json!({"isArchived": true}));
    e.record(A, &y, 100_000, json!({"isArchived": false}));
    e.code(B);
    e.sync();
    let raw = fs::read(e.code(B).join("archived-sessions.idx")).unwrap();
    assert_eq!(raw, format!("{{\"v\":1,\"archived\":[\"local_{x}\"]}}").into_bytes());
}

// ---------------------------------------------------------------------------- snapshots

#[test]
fn baseline_snapshot_and_restore() {
    let e = Env::new();
    let x = uid();
    e.record(A, &x, 100_000, json!({}));
    e.code(B);
    e.sync();
    let base = State::load(&e.paths()).baseline.expect("baseline snapshot");
    let snap_b = e.state_dir.join("snapshots").join(&base).join("code").join(B.0).join(B.1);
    assert_eq!(fs::read_dir(&snap_b).unwrap().count(), 0, "B was empty before the first sync");
    snapshot::restore(&e.ctx(), &base).unwrap();
    assert!(!e.exists(B, &format!("local_{x}.json")));
    assert!(e.exists(A, &format!("local_{x}.json")));
}

#[test]
fn restore_refuses_while_claude_runs() {
    let e = Env::new();
    e.record(A, &uid(), 100_000, json!({}));
    e.code(B);
    e.sync();
    let base = State::load(&e.paths()).baseline.unwrap();
    assert!(snapshot::restore(&e.ctx_with(true, None), &base).is_err());
}

/// A `state.json` that cannot be read is never saved over: that would forget which indexes were
/// synced before (so the one Claude has open would count as new and be added to), the collection
/// bases, and which snapshot is the baseline. Nothing is synced until it can be read again.
#[test]
fn an_unreadable_state_is_never_saved_over() {
    let e = Env::new();
    e.record(A, &uid(), 100_000, json!({}));
    e.code(B);
    e.sync();
    let saved = fs::read(e.paths().state_file()).unwrap();
    let x = uid();
    e.record(A, &x, 200_000, json!({}));
    fs::write(e.paths().state_file(), "{ not json").unwrap();
    let state = State::load(&e.paths());
    assert!(state.unreadable.is_some() && state.known.is_empty());

    // Claude has B open.
    let ctx = e.ctx_with(true, Some(vec![key(B)]));
    let err = run_sync(&ctx, "test").unwrap_err();
    assert!(format!("{err:#}").contains("state.json cannot be read"), "{err:#}");
    let mut state = State::load(&e.paths());
    assert!(apply_plan(&ctx, e.plan(&ctx), &mut state, "test").is_err());
    assert!(state.save(&e.paths()).is_err());
    let base = snapshot::list(&e.ctx())[0].id.clone();
    assert!(snapshot::restore(&e.ctx(), &base).is_err());
    assert_eq!(fs::read_to_string(e.paths().state_file()).unwrap(), "{ not json", "left as it was");
    assert!(!e.exists(B, &format!("local_{x}.json")));
    assert_eq!(snapshot::list(&e.ctx()).len(), 1, "no snapshot taken either");

    // Readable again: B is known, so it waits until Claude lets go of it.
    fs::write(e.paths().state_file(), saved).unwrap();
    let out = e.sync_with(&ctx);
    assert!(out.deferred > 0, "{out:?}");
    assert!(!e.exists(B, &format!("local_{x}.json")));
    e.sync();
    assert!(e.exists(B, &format!("local_{x}.json")));
}

// ---------------------------------------------------------------------------- Cowork

#[test]
fn cowork_sessions_are_left_alone() {
    let e = Env::new();
    // Up to 0.1.9 a config could ask for Cowork too.
    fs::create_dir_all(&e.state_dir).unwrap();
    fs::write(e.paths().config_file(), r#"{"surfaces": ["code", "cowork"]}"#).unwrap();
    let cowork = |p: (&str, &str)| {
        let d = e.paths().cowork_sessions().join(p.0).join(p.1);
        fs::create_dir_all(&d).unwrap();
        d
    };
    let x = uid();
    let record = json!({"sessionId": format!("local_{x}"), "emailAddress": "a@example.com"});
    fs::write(cowork(A).join(format!("local_{x}.json")), record.to_string()).unwrap();
    fs::create_dir_all(cowork(A).join(format!("local_{x}")).join("outputs")).unwrap();
    let y = uid();
    e.record(A, &y, 100_000, json!({}));
    e.code(B);
    let b = cowork(B);
    let ctx = e.ctx();
    e.sync_with(&ctx);
    assert!(e.read(B, &y).is_object());
    assert_eq!(fs::read_dir(&b).unwrap().count(), 0);
    // Their records still tell which account is whose.
    assert_eq!(scan::account_labels(&ctx).get(A.0).map(String::as_str), Some("a@example.com"));
}

// ---------------------------------------------------------------------------- the agent

fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn activate(e: &Env, p: (&str, &str)) {
    use std::io::Write;
    let mut log = fs::OpenOptions::new().create(true).append(true).open(e.logs.join("main.log")).unwrap();
    writeln!(
        log,
        "2026-09-28 10:00:00 [info] [LocalSessionManager] Initialization succeeded \u{2014} accountId={}, orgId={}, existingSessions=0",
        p.0, p.1
    )
    .unwrap();
    fs::write(e.user_data.join("config.json"), json!({"lastKnownAccountUuid": p.0}).to_string()).unwrap();
}

/// What people are told is open: the account Claude signed in to last, with the organization
/// its log names for that account. Writing stays as careful as before.
#[test]
fn the_open_account_is_the_one_signed_in_to() {
    let e = Env::new();
    let list = |p| e.list(p);
    let running = |on: bool| {
        Ctx::new(e.paths(), Config::default(), FakeDesktop { running: Some(on), ..Default::default() }, LogSink::Silent)
    };
    activate(&e, A);
    let app = desktop::detect(&running(true));
    assert_eq!((app.open_account.as_deref(), app.open_org.as_deref()), (Some(A.0), Some(A.1)));
    assert!(app.showing(&list(A)) && !app.showing(&list((A.0, B.1))) && !app.showing(&list(B)));
    // Signed in to B since, and the newest log line is still about A (an older log file, say):
    // B is open, in an organization we cannot name; both wait to be written.
    fs::write(e.user_data.join("config.json"), json!({"lastKnownAccountUuid": B.0}).to_string()).unwrap();
    let app = desktop::detect(&running(true));
    assert_eq!((app.open_account.as_deref(), app.open_org.as_deref()), (Some(B.0), None));
    assert!(app.showing(&list(B)) && app.showing(&list((B.0, A.1))) && !app.showing(&list(A)));
    assert!(app.loaded(&list(A)) && app.loaded(&list(B)));
    // Claude waits on its sign-in page, as after `cc-same add`: nothing is open.
    fs::write(e.user_data.join("config.json"), "{}").unwrap();
    let app = desktop::detect(&running(true));
    assert_eq!((&app.open_account, &app.open_org), (&None, &None));
    assert!(app.loaded(&list(A)));
    // Closed: nothing is open.
    activate(&e, A);
    let app = desktop::detect(&running(false));
    assert_eq!((app.open_account, app.open_org), (None, None));
}

/// One login in two organizations: Claude has only one of them open, and says which in a line it
/// writes in every run.
#[test]
fn an_organization_that_is_not_open_is_kept_in_step() {
    let e = Env::new();
    let (work, home) = (A, (A.0, B.1));
    let claude = |since| {
        let fake = FakeDesktop { running: Some(true), since, ..Default::default() };
        Ctx::new(e.paths(), Config::default(), fake, LogSink::Silent)
    };
    let loaded = |ctx: &Ctx| {
        let app = desktop::detect(ctx);
        [work, home, B].map(|p| app.loaded(&e.list(p)))
    };
    activate(&e, work);
    let line = desktop::last_init(&claude(None)).unwrap().at.unwrap();
    assert_eq!(loaded(&claude(None)), [true, true, false], "no telling when Claude started");
    assert_eq!(loaded(&claude(Some(line + 1.0))), [true, true, false], "the line is from an earlier run");
    let mut ctx = claude(Some(line + 0.9));
    assert_eq!(loaded(&ctx), [true, false, false]);
    let x = uid();
    for (at, title) in [(100_000, "v1"), (200_000, "v2")] {
        e.record(work, &x, at, json!({"title": title}));
        e.sync_with(&ctx);
        assert_eq!(e.read(home, &x)["title"], title);
    }
    // In the other organization now, Claude may still be saving the list it left.
    activate(&e, home);
    assert_eq!(loaded(&ctx), [true, true, false]);
    // Started again, signed in to B, it saves neither.
    activate(&e, B);
    ctx.fake.since = Some(fsx::now_secs());
    assert_eq!(loaded(&ctx), [false, false, true]);
}

/// Claude was closed when it was switched from B to A, and B was removed. When Claude opens, the
/// newest line in its log is still about B: that does not bring B's folder back. Nor does it when
/// Claude opens on its sign-in page.
#[test]
fn a_removed_account_is_not_brought_back_by_an_old_log_line() {
    let e = Env::new();
    e.record(A, &uid(), 100_000, json!({}));
    e.code(B);
    e.sync();
    activate(&e, B);
    fs::write(e.user_data.join("config.json"), json!({"lastKnownAccountUuid": A.0}).to_string()).unwrap();
    accounts::remove(&e.ctx(), B.0, true).unwrap();
    let sessions = e.user_data.join(Surface::Code.dir_name());
    let opened = Ctx::new(
        e.paths(),
        Config::default(),
        FakeDesktop { running: Some(true), ..Default::default() },
        LogSink::Silent,
    );
    let create = || watch::ensure_active_partition(&opened, &desktop::detect(&opened), &State::load(&opened.paths));
    create();
    assert!(!sessions.join(B.0).exists());
    fs::write(e.user_data.join("config.json"), "{}").unwrap();
    create();
    assert!(!sessions.join(B.0).exists());
    // One that is signed in to gets its folder.
    activate(&e, C);
    create();
    assert!(sessions.join(C.0).join(C.1).is_dir());
}

/// After days of running, the line about the account in use sits far back in `main.log`. It
/// still wins over an older log file's line about another account.
#[test]
fn a_line_far_back_in_the_log_still_counts() {
    use std::io::Write;
    let e = Env::new();
    let line = |p: (&str, &str)| {
        format!(
            "2026-09-28 10:00:00 [info] [LocalSessionManager] Initialization succeeded \u{2014} accountId={}, orgId={}, existingSessions=0\n",
            p.0, p.1
        )
    };
    let older = e.logs.join("main1.log");
    fs::write(&older, line(B)).unwrap();
    set_mtime(&older, 1_000_000);
    let mut log = fs::File::create(e.logs.join("main.log")).unwrap();
    log.write_all(line(A).as_bytes()).unwrap();
    let chatter = "2026-09-28 10:00:01 [info] [other] something else happened\n".repeat(100_000);
    log.write_all(chatter.as_bytes()).unwrap();
    assert!(fs::metadata(e.logs.join("main.log")).unwrap().len() > 5 * 1024 * 1024);
    let ctx = Ctx::new(
        e.paths(),
        Config::default(),
        FakeDesktop { running: Some(true), ..Default::default() },
        LogSink::Silent,
    );
    let app = desktop::detect(&ctx);
    assert_eq!(app.pairs.iter().collect::<Vec<_>>(), [&(A.0.to_string(), A.1.to_string())]);
}

/// Claude runs the whole time; the active account is read the real way, from its config.json
/// and main.log, while the agent loop runs on its own thread.
#[test]
fn switching_accounts_while_claude_runs() {
    let e = Env::new();
    let (x, y) = (uid(), uid());
    activate(&e, A);
    e.record(A, &x, 100_000, json!({"title": "v1"}));
    e.code(B);
    let paths = e.paths();
    // Long enough that the account left at step 2 is still read-only when the agent notices the
    // changes there: they have to follow by themselves once the grace period is over.
    let config = Config { switch_grace_seconds: 3.0, notify: false, ..Config::default() };
    let ctx = Arc::new(Ctx::new(
        paths,
        config.clone(),
        FakeDesktop { running: Some(true), ..Default::default() },
        LogSink::Silent,
    ));
    config.save(&ctx.paths).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let agent = {
        let (ctx, stop) = (ctx.clone(), stop.clone());
        std::thread::spawn(move || {
            watch::run(&ctx, &WatchOptions { interval: Duration::from_millis(150), iterations: None }, &stop)
        })
    };
    let t = Duration::from_secs(20);
    // 1. A is in use: its changes flow out to B, and A itself is never written
    assert!(wait_for(t, || e.exists(B, &format!("local_{x}.json")) && e.read(B, &x)["title"] == "v1"));
    let path_a = e.record(A, &x, 200_000, json!({"title": "v2"}));
    assert!(wait_for(t, || e.read(B, &x)["title"] == "v2"));
    assert_eq!(fsx::mtime_ns(&fs::metadata(&path_a).unwrap()), 200_000 * 1_000_000);
    // 2. switch to B, continue the session there and start a new one
    activate(&e, B);
    std::thread::sleep(Duration::from_millis(600));
    e.record(B, &x, 300_000, json!({"title": "v3 in B"}));
    e.record(B, &y, 310_000, json!({"title": "new in B"}));
    assert!(wait_for(t, || e.read(A, &x)["title"] == "v3 in B"));
    assert!(wait_for(t, || e.exists(A, &format!("local_{y}.json")) && e.read(A, &y)["title"] == "new in B"));
    // 3. delete x in B -> it leaves A too
    fs::remove_file(e.code(B).join(format!("local_{x}.json"))).unwrap();
    e.tomb(B, &x, 400_000);
    assert!(wait_for(t, || !e.exists(A, &format!("local_{x}.json"))));
    // 4. sign in to a brand-new account C: its folder is created and seeded
    activate(&e, C);
    assert!(wait_for(t, || e.exists(C, &format!("local_{y}.json"))));
    assert!(!e.exists(C, &format!("local_{x}.json")));
    assert!(wait_for(t, || State::load(&ctx.paths).notified.contains(&key(C))));
    assert!(e.state_dir.join("agent.json").exists(), "the agent writes a heartbeat");
    stop.store(true, Ordering::Relaxed);
    agent.join().unwrap();
}
