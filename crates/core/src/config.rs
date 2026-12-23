//! `config.json` (what the user chose) and `state.json` (what we remember between runs).
//! Both keep the key names of the original Python prototype, so an existing install upgrades
//! in place.

use crate::fsx;
use crate::model::Surface;
use crate::paths::Paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// `<account>` or `<account>/<org>` entries that stay separate.
    pub exclude: Vec<String>,
    /// Accounts and orgs that appear later join automatically.
    pub auto_join_new: bool,
    /// Rolling snapshots kept (the baseline is kept forever).
    #[serde(deserialize_with = "de_count")]
    pub keep_snapshots: usize,
    #[serde(deserialize_with = "de_number")]
    pub snapshot_every_seconds: f64,
    #[serde(deserialize_with = "de_number")]
    pub trash_days: f64,
    /// Keep a just-left account read-only while Desktop flushes it.
    #[serde(deserialize_with = "de_number")]
    pub switch_grace_seconds: f64,
    pub notify: bool,
    /// Desktop app: `system`, `light` or `dark`.
    pub appearance: String,
    /// Desktop app: `system` or a language code such as `zh-CN`.
    pub language: String,
    /// Desktop app: show the menu bar / notification area icon.
    pub tray: bool,
    /// Desktop app, macOS: keep the app in the Dock with its window closed (it is there while the
    /// window is open).
    pub dock: bool,
    /// Desktop app: look for a new version on GitHub once a day.
    pub check_updates: bool,
    /// Desktop app: download new versions in the background and install them while the window
    /// is closed.
    pub auto_update: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            exclude: Vec::new(),
            auto_join_new: true,
            keep_snapshots: 20,
            snapshot_every_seconds: 3600.0,
            trash_days: 30.0,
            switch_grace_seconds: 30.0,
            notify: true,
            appearance: "system".into(),
            language: "system".into(),
            tray: true,
            dock: false,
            check_updates: true,
            auto_update: true,
        }
    }
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Config> {
        let path = paths.config_file();
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        serde_json::from_slice(&raw).with_context(|| format!("cannot parse {}", path.display()))
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        fsx::create_private_dir_all(&paths.state_dir)?;
        let mut body = serde_json::to_vec_pretty(self)?;
        body.push(b'\n');
        fsx::atomic_write(&paths.config_file(), &body, None, false)?;
        Ok(())
    }

    pub fn is_excluded(&self, acct: &str, org: &str) -> bool {
        let key = format!("{acct}/{org}");
        self.exclude.iter().any(|e| e == acct || *e == key)
    }
}

fn de_number<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(Value::deserialize(d)?.as_f64().unwrap_or(0.0))
}

fn de_count<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    Ok(Value::deserialize(d)?.as_f64().map(|n| n.max(0.0) as usize).unwrap_or(0))
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LastSync {
    pub at: f64,
    pub reason: String,
    pub applied: u64,
    pub errors: u64,
    pub deferred: u64,
}

/// In [`State::bases`], the key of what the last sync made of a collection file for everyone.
pub const GROUP: &str = "__group__";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub version: u32,
    /// Snapshot taken before the very first change. Never pruned.
    pub baseline: Option<String>,
    /// surface -> partition keys that have been synced at least once.
    pub known: BTreeMap<String, Vec<String>>,
    /// surface -> collection file -> member key (or [`GROUP`]) -> value at the last sync.
    pub bases: BTreeMap<String, BTreeMap<String, BTreeMap<String, Value>>>,
    pub last_snapshot_at: f64,
    pub last_sync: Option<LastSync>,
    /// Partitions we already told the user to restart Claude for.
    pub notified: Vec<String>,
    /// Sessions were copied into the index Claude has open; they show after it reloads.
    pub pending_restart: Option<PendingRestart>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// Why `state.json` could not be read, when it is there but could not be read or parsed. What
    /// it holds is then unknown rather than empty, and it is never saved over (see
    /// [`State::ensure_readable`]).
    #[serde(skip)]
    pub unreadable: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PendingRestart {
    /// Partition keys that received sessions while loaded.
    pub keys: Vec<String>,
    pub sessions: u64,
    /// Desktop's `init_marker` at the time; a different marker means it reloaded.
    pub init_marker: Option<String>,
    pub at: f64,
}

impl State {
    /// What was saved: a new state when there is none, and an empty one marked
    /// [`unreadable`](State::unreadable) when it cannot be read or parsed.
    pub fn load(paths: &Paths) -> State {
        let unreadable = |why: String| State { unreadable: Some(why), ..State::default() };
        let mut state: State = match fs::read(paths.state_file()) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| unreadable(format!("cannot parse it: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => unreadable(e.to_string()),
        };
        // Up to 0.1.9, local Cowork sessions could be synced too.
        state.known.retain(|surface, _| Surface::parse(surface).is_some());
        state.bases.retain(|surface, _| Surface::parse(surface).is_some());
        state.forget_gone(paths);
        state
    }

    /// Forget the indexes whose folder is gone: the account was removed, here or by hand. A folder
    /// that comes back is a new one. Held against what the old one had at the last sync, its empty
    /// task list would read as every task deleted, and they would be deleted everywhere.
    fn forget_gone(&mut self, paths: &Paths) {
        for surface in Surface::ALL {
            let root = paths.surface_root(surface);
            if !root.is_dir() {
                continue; // Claude's data folder itself is out of reach
            }
            let gone = |key: &String| {
                fs::symlink_metadata(root.join(key)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            };
            if let Some(keys) = self.known.get_mut(surface.as_str()) {
                keys.retain(|key| !gone(key));
            }
            for members in self.bases.get_mut(surface.as_str()).into_iter().flat_map(|files| files.values_mut()) {
                members.retain(|key, _| key == GROUP || !gone(key));
            }
            self.notified.retain(|key| !gone(key));
        }
    }

    /// An error when `state.json` could not be read. Saving over it would forget which indexes were
    /// synced before (each would count as new, so sessions could be added to the one Claude has
    /// open), what collection files held at the last sync (so the next merge has no base), and
    /// which snapshot is the baseline (so it would be pruned like any other).
    pub fn ensure_readable(&self, paths: &Paths) -> Result<()> {
        match &self.unreadable {
            Some(why) => anyhow::bail!(
                "{} cannot be read ({why}), so nothing was changed; if it stays that way, move it aside \
                 and try again (every index then counts as new)",
                paths.state_file().display()
            ),
            None => Ok(()),
        }
    }

    /// Write the state, unless it was loaded from a `state.json` that could not be read.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        self.ensure_readable(paths)?;
        fsx::create_private_dir_all(&paths.state_dir)?;
        let mut state = self.clone();
        state.version = 1;
        let mut body = serde_json::to_vec_pretty(&state)?;
        body.push(b'\n');
        fsx::atomic_write(&paths.state_file(), &body, None, false)?;
        Ok(())
    }

    pub fn known(&self, surface: Surface) -> Vec<String> {
        self.known.get(surface.as_str()).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No `state.json` yet is a new state; one that cannot be parsed is unknown, and is not saved
    /// over.
    #[test]
    fn an_unreadable_state_is_told_from_a_missing_one() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("data"), tmp.path().join("state"));
        let state = State::load(&paths);
        assert_eq!(state.unreadable, None);
        state.save(&paths).unwrap();
        assert_eq!(State::load(&paths).unreadable, None);
        fs::write(paths.state_file(), b"{\"known\": 5}").unwrap();
        let state = State::load(&paths);
        assert!(state.unreadable.as_deref().is_some_and(|why| why.starts_with("cannot parse it")), "{state:?}");
        assert!(state.save(&paths).is_err());
        assert_eq!(fs::read(paths.state_file()).unwrap(), b"{\"known\": 5}");
    }

    /// A `state.json` that is there but cannot be read at all (here a folder of that name) is
    /// unknown too, and is not saved over.
    #[test]
    fn a_state_that_cannot_be_read_is_not_saved_over() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("data"), tmp.path().join("state"));
        fs::create_dir_all(paths.state_file().join("kept")).unwrap();
        let state = State::load(&paths);
        assert!(state.unreadable.is_some() && state.known.is_empty(), "{state:?}");
        assert!(!state.unreadable.as_deref().unwrap().starts_with("cannot parse it"));
        let err = state.save(&paths).unwrap_err().to_string();
        assert!(err.contains("state.json") && err.contains("nothing was changed"), "{err}");
        assert!(paths.state_file().join("kept").is_dir());
    }
}
