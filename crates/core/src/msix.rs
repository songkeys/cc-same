//! Installing from inside Claude Desktop's Store package.
//!
//! A Store build of Claude Desktop is an MSIX package, and the processes it starts run inside the
//! package's container: the shells of its Claude Code sessions, and through WSL interop the
//! Windows programs started from those. A folder such a process makes under `%APPDATA%` or
//! `%LOCALAPPDATA%` is redirected to the package's private copy,
//! `%LOCALAPPDATA%\Packages\<package>\LocalCache\Roaming|Local\…`, which only processes in the
//! container see (a process with package identity has its writes under `HKCU\Software`
//! redirected as well). The background agent installed from there lands in that private copy, and
//! the `Run` value that starts it at sign-in points at a file Windows does not find: background
//! sync stops at the next restart, without a word.
//!
//! Two checks tell. A process with package identity (`GetCurrentPackageFamilyName` names a
//! package) runs inside one. A Windows program started through WSL interop has none and is
//! redirected all the same, so then a probe: a new, uniquely named folder with a file in it, made
//! where the agent's folder would be made, and then looked for in every Claude package's private
//! copy. It has to be a new folder, as the agent's `bin` folder would be: a file written into a
//! folder that already exists for real can land for real.

use crate::paths::Paths;
#[cfg(any(windows, test))]
use std::fs;
#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

/// Why installing the background agent from this process would not work, in words for people;
/// `None` when it would. May make, and then removes, a probe folder near `paths.bin_dir()`.
pub fn install_blocker(paths: &Paths) -> Option<String> {
    #[cfg(windows)]
    {
        if let Some(package) = current_package() {
            return Some(package_advice(&package));
        }
        let (roaming, local) = (dirs::config_dir()?, dirs::data_local_dir()?);
        let bin = paths.bin_dir();
        redirected_in(&bin, &roaming, &local).map(|copy| redirected_advice(&bin, &copy))
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        None
    }
}

/// [`install_blocker`] for `doctor`, which changes nothing: whether this process has package
/// identity, and whether a package keeps a private copy of the state folder, left by a run inside
/// one.
pub fn doctor_note(paths: &Paths) -> Option<String> {
    #[cfg(windows)]
    {
        if let Some(package) = current_package() {
            return Some(package_advice(&package));
        }
        let (roaming, local) = (dirs::config_dir()?, dirs::data_local_dir()?);
        private_copy_of(&paths.state_dir, &roaming, &local).map(|copy| leftover_advice(&paths.state_dir, &copy))
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        None
    }
}

/// The package family this process runs in, if it has package identity.
#[cfg(windows)]
fn current_package() -> Option<String> {
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName;
    const APPMODEL_ERROR_NO_PACKAGE: u32 = 15700;
    let mut len = 0u32;
    let first = unsafe { GetCurrentPackageFamilyName(&mut len, std::ptr::null_mut()) };
    if first == APPMODEL_ERROR_NO_PACKAGE {
        return None;
    }
    let mut buf = vec![0u16; len.max(1) as usize];
    let second = unsafe { GetCurrentPackageFamilyName(&mut len, buf.as_mut_ptr()) };
    let name = match second {
        0 => String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(buf.len())]),
        _ => String::new(),
    };
    // Any other answer than "no package" counts as one: that is the safe side.
    Some(if name.is_empty() { "an unknown package".into() } else { name })
}

/// Which AppData folder `dir` is in (`Roaming` or `Local`, and never a package's private copy),
/// and the rest of its path.
#[cfg(any(windows, test))]
fn split<'a>(dir: &'a Path, roaming: &Path, local: &Path) -> Option<(&'static str, &'a Path)> {
    if let Ok(rel) = dir.strip_prefix(roaming) {
        Some(("Roaming", rel))
    } else if let (Ok(rel), false) = (dir.strip_prefix(local), dir.starts_with(local.join("Packages"))) {
        Some(("Local", rel))
    } else {
        None
    }
}

/// Where each Claude package would keep its private copy of `rel` in the AppData folder `base`.
#[cfg(any(windows, test))]
fn private_copies(local: &Path, base: &str, rel: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(local.join("Packages")) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| crate::paths::is_claude_package(&e.file_name().to_string_lossy()))
        .map(|e| e.path().join("LocalCache").join(base).join(rel))
        .collect()
}

/// Where a folder made at `dir` really lands when this process runs inside a Claude package;
/// `None` outside one, or when it cannot be told. `roaming` and `local` are the AppData folders.
/// Probes in the nearest folder of `dir`'s that exists, and leaves nothing behind.
#[cfg(any(windows, test))]
fn redirected_in(dir: &Path, roaming: &Path, local: &Path) -> Option<PathBuf> {
    probe(dir, roaming, local, &|p| fs::create_dir(p))
}

/// [`redirected_in`], making folders with `make_dir` (tests play the container with it).
#[cfg(any(windows, test))]
fn probe(dir: &Path, roaming: &Path, local: &Path, make_dir: &dyn Fn(&Path) -> std::io::Result<()>) -> Option<PathBuf> {
    split(dir, roaming, local)?;
    let at = dir.ancestors().find(|a| a.is_dir())?;
    let (base, rel) = split(at, roaming, local)?;
    let copies = private_copies(local, base, rel);
    if copies.is_empty() {
        return None;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!(".cc-same-probe-{}-{nanos}", std::process::id());
    let folder = at.join(&name);
    make_dir(&folder).ok()?;
    let written = fs::write(folder.join("probe"), b"").is_ok();
    let found = copies.into_iter().find(|c| written && c.join(&name).join("probe").is_file());
    let _ = fs::remove_dir_all(&folder);
    if let Some(copy) = &found {
        let _ = fs::remove_dir_all(copy.join(&name));
    }
    Some(found?.join(dir.strip_prefix(at).ok()?))
}

/// A Claude package's private copy of `dir`, if there is one. Only reads.
#[cfg(any(windows, test))]
fn private_copy_of(dir: &Path, roaming: &Path, local: &Path) -> Option<PathBuf> {
    let (base, rel) = split(dir, roaming, local)?;
    private_copies(local, base, rel).into_iter().find(|c| c.is_dir())
}

#[cfg(windows)]
const RUN_OUTSIDE: &str = "Run it from a terminal you open yourself (Start menu > Terminal or PowerShell), not \
                           from a shell or Claude Code session started by Claude.";

#[cfg(windows)]
fn redirected_advice(dir: &Path, copy: &Path) -> String {
    format!(
        "this program runs inside Claude Desktop's Store package, so {} would really be made at {}, \
         which Windows does not see outside Claude. {RUN_OUTSIDE}",
        dir.display(),
        copy.display()
    )
}

#[cfg(windows)]
fn package_advice(package: &str) -> String {
    format!(
        "this program runs inside the package {package} (Claude Desktop's, when started from it), so \
         the files and the sign-in entry it would set up would be redirected into the package, where \
         Windows does not see them outside it. {RUN_OUTSIDE}"
    )
}

#[cfg(windows)]
fn leftover_advice(dir: &Path, copy: &Path) -> String {
    format!(
        "{} has a private copy at {}, left by a run inside Claude Desktop's Store package. A background \
         agent installed from there does not start at sign-in; if background sync stopped, install it \
         again from a terminal you open yourself (Start menu > Terminal or PowerShell).",
        dir.display(),
        copy.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = "Claude_0abc1def2ghj3";

    /// Roaming and Local AppData folders, with another app's package in Local.
    fn appdata() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (roaming, local) = (tmp.path().join("Roaming"), tmp.path().join("Local"));
        fs::create_dir_all(&roaming).unwrap();
        fs::create_dir_all(local.join("Packages").join("Other_1a2b3c4d5e6f7").join("LocalCache").join("Roaming"))
            .unwrap();
        (tmp, roaming, local)
    }

    /// Claude's package, with its private copy of the AppData folder `base`.
    fn private(local: &Path, base: &str) -> PathBuf {
        let p = local.join("Packages").join(PACKAGE).join("LocalCache").join(base);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn a_real_folder_is_not_redirected() {
        let (_tmp, roaming, local) = appdata();
        private(&local, "Roaming");
        let state = roaming.join("cc-same");
        fs::create_dir_all(&state).unwrap();
        assert_eq!(redirected_in(&state.join("bin"), &roaming, &local), None);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0, "the probe is cleaned up");
        // A state folder not made yet: probed beside it, and nothing is left.
        let other = roaming.join("not-yet");
        assert_eq!(redirected_in(&other.join("bin"), &roaming, &local), None);
        assert!(!other.exists());
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 1, "only cc-same");
    }

    #[test]
    fn folders_outside_appdata_or_without_claude_are_left_alone() {
        let (tmp, roaming, local) = appdata();
        assert_eq!(redirected_in(&tmp.path().join("elsewhere"), &roaming, &local), None);
        assert_eq!(redirected_in(&roaming.join("cc-same"), &roaming, &local), None, "no Claude package");
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 0, "nothing probed");
    }

    /// The container's redirection, played by a symlink: what is made at the real path shows in
    /// the package's private copy.
    #[cfg(unix)]
    #[test]
    fn a_redirected_folder_is_found_in_the_package() {
        let (_tmp, roaming, local) = appdata();
        let private_roaming = private(&local, "Roaming");
        let state = roaming.join("cc-same");
        fs::create_dir_all(&state).unwrap();
        std::os::unix::fs::symlink(&state, private_roaming.join("cc-same")).unwrap();
        let bin = state.join("bin");
        assert_eq!(redirected_in(&bin, &roaming, &local), Some(private_roaming.join("cc-same").join("bin")));
        let local_state = local.join("Programs").join("cc-same");
        let private_local = private(&local, "Local");
        fs::create_dir_all(&local_state).unwrap();
        std::os::unix::fs::symlink(local.join("Programs"), private_local.join("Programs")).unwrap();
        let expected = private_local.join("Programs").join("cc-same");
        assert_eq!(redirected_in(&local_state, &roaming, &local), Some(expected));
    }

    /// The state folder exists for real, so a file written straight into it lands for real, while
    /// a folder made in it (as `bin` would be) is redirected. Played by making each new folder in
    /// the private copy and showing it at the real path.
    #[cfg(unix)]
    #[test]
    fn a_new_folder_in_a_real_state_folder_is_found_redirected() {
        let (_tmp, roaming, local) = appdata();
        let private_roaming = private(&local, "Roaming");
        let state = roaming.join("cc-same");
        fs::create_dir_all(&state).unwrap();
        let container = |p: &Path| -> std::io::Result<()> {
            let hidden = private_roaming.join(p.strip_prefix(&roaming).unwrap());
            fs::create_dir_all(&hidden)?;
            std::os::unix::fs::symlink(&hidden, p)
        };
        let bin = state.join("bin");
        assert_eq!(probe(&bin, &roaming, &local, &container), Some(private_roaming.join("cc-same").join("bin")));
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0, "the probe is cleaned up");
        assert_eq!(fs::read_dir(private_roaming.join("cc-same")).unwrap().count(), 0, "in the private copy too");
    }

    /// What `doctor` uses only reads: a private copy of the state folder is reported, and nothing
    /// is made either way.
    #[test]
    fn a_private_copy_is_found_without_making_anything() {
        let (_tmp, roaming, local) = appdata();
        let state = roaming.join("cc-same");
        assert_eq!(private_copy_of(&state, &roaming, &local), None);
        let private_roaming = private(&local, "Roaming");
        assert_eq!(private_copy_of(&state, &roaming, &local), None);
        fs::create_dir_all(private_roaming.join("cc-same")).unwrap();
        assert_eq!(private_copy_of(&state, &roaming, &local), Some(private_roaming.join("cc-same")));
        assert!(!state.exists());
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 0);
    }
}
