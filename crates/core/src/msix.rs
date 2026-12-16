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
//! A process with package identity (`GetCurrentPackageFamilyName` names a package) runs inside
//! one, but not every package redirects: one can declare that its writes land for real. So it is
//! asked of that package what it does with a new folder: a probe, a new, uniquely named folder
//! with a file in it, made where the agent's folder would be made, and then looked for in that
//! package's private copy. When that cannot be told, the answer is no. A Windows program started
//! through WSL interop has no package identity and is redirected all the same, so without one the
//! same probe is looked for in every Claude package's private copy instead. It has to be a new
//! folder, as the agent's `bin` folder would be: a file written into a folder that already exists
//! for real can land for real. (The probe tells about files only: a package could keep files
//! real and still redirect the `Run` value under `HKCU\Software`. No such package is known here.)
//!
//! The check can be overruled: `cc-same install --allow-packaged`, or `CC_SAME_ALLOW_PACKAGED=1`
//! (which covers the app's switch as well).

use crate::paths::Paths;
#[cfg(any(windows, test))]
use std::fs;
#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

/// Set to `1` to install even where [`install_blocker`] says not to.
pub const ALLOW_ENV: &str = "CC_SAME_ALLOW_PACKAGED";

/// [`install_blocker`], unless overruled by `allow` (`cc-same install --allow-packaged`) or by
/// `CC_SAME_ALLOW_PACKAGED=1`.
pub fn install_refusal(paths: &Paths, allow: bool) -> Option<String> {
    let allowed = allow || std::env::var_os(ALLOW_ENV).is_some_and(|v| v == "1");
    if allowed {
        None
    } else {
        install_blocker(paths)
    }
}

/// Why installing the background agent from this process would not work, in words for people;
/// `None` when it would. May make, and then removes, a probe folder near `paths.bin_dir()`.
pub fn install_blocker(paths: &Paths) -> Option<String> {
    #[cfg(windows)]
    {
        let appdata = dirs::config_dir().zip(dirs::data_local_dir());
        blocker(&current_package(), &paths.bin_dir(), appdata.as_ref(), &|p| fs::create_dir(p))
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        None
    }
}

/// [`install_blocker`] for `doctor`, which changes nothing, as sentences: whether this process has
/// package identity, and whether a package keeps a private copy of the state folder, left by a run
/// inside one.
pub fn doctor_notes(paths: &Paths) -> Vec<String> {
    #[cfg(windows)]
    {
        let appdata = dirs::config_dir().zip(dirs::data_local_dir());
        notes(&current_package(), &paths.state_dir, appdata.as_ref())
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Vec::new()
    }
}

/// Whether this process has package identity, and which.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Identity {
    None,
    Package(String),
    /// Some answer other than "no package", without a name.
    Unreadable,
}

/// The package family this process runs in, if it has package identity.
#[cfg(windows)]
fn current_package() -> Identity {
    use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName;
    const APPMODEL_ERROR_NO_PACKAGE: u32 = 15700;
    let mut len = 0u32;
    let first = unsafe { GetCurrentPackageFamilyName(&mut len, std::ptr::null_mut()) };
    if first == APPMODEL_ERROR_NO_PACKAGE {
        return Identity::None;
    }
    let mut buf = vec![0u16; len.max(1) as usize];
    let second = unsafe { GetCurrentPackageFamilyName(&mut len, buf.as_mut_ptr()) };
    let name = match second {
        0 => String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(buf.len())]),
        _ => String::new(),
    };
    // Any other answer than "no package" counts as one: that is the safe side.
    if name.is_empty() {
        Identity::Unreadable
    } else {
        Identity::Package(name)
    }
}

/// Where a new folder made in AppData really lands.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Landing {
    /// Where it was made (or outside AppData, or no package to be redirected into).
    Real,
    /// In a package's private copy, here.
    Redirected(PathBuf),
    /// The probe could not be made, or the folders it needs cannot be found.
    Unknown,
}

/// Whose private copies of AppData to look in.
#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
enum Packages<'a> {
    /// Every Claude package's: for a process without package identity.
    Claude,
    /// This package family's own.
    Own(&'a str),
}

/// [`install_blocker`] for a process with `identity`, `appdata` the Roaming and Local AppData
/// folders, making folders with `make_dir` (tests play the container with it).
#[cfg(any(windows, test))]
fn blocker(
    identity: &Identity,
    bin: &Path,
    appdata: Option<&(PathBuf, PathBuf)>,
    make_dir: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Option<String> {
    let probe_in =
        |which| appdata.map_or(Landing::Unknown, |(roaming, local)| probe(bin, roaming, local, which, make_dir));
    match identity {
        // Started through WSL interop from inside Claude's package, say: only a Claude package
        // can be redirecting, and when that cannot be told, it is not.
        Identity::None => match probe_in(Packages::Claude) {
            Landing::Redirected(copy) => Some(redirected_advice("Claude Desktop's Store package", bin, &copy)),
            Landing::Real | Landing::Unknown => None,
        },
        Identity::Package(family) => match probe_in(Packages::Own(family)) {
            Landing::Real => None,
            Landing::Redirected(copy) => Some(redirected_advice(&format!("the package {family}"), bin, &copy)),
            Landing::Unknown => Some(unknown_advice(&format!("the package {family}"), bin)),
        },
        Identity::Unreadable => Some(unknown_advice("an app package", bin)),
    }
}

/// [`doctor_notes`] for a process with `identity`; only reads.
#[cfg(any(windows, test))]
fn notes(identity: &Identity, state: &Path, appdata: Option<&(PathBuf, PathBuf)>) -> Vec<String> {
    let copy_in = |which| appdata.and_then(|(roaming, local)| private_copy_of(state, roaming, local, which));
    let mut out = Vec::new();
    match identity {
        Identity::None => {}
        Identity::Package(family) => match copy_in(Packages::Own(family)) {
            Some(copy) => out.push(format!(
                "This program runs inside the package {family}, which keeps a private copy of {} at {}: \
                 what it writes there is not seen outside the package. {RUN_OUTSIDE}",
                state.display(),
                copy.display()
            )),
            None => out.push(format!(
                "This program runs inside the package {family}. `cc-same install` checks whether that \
                 package keeps new folders in AppData to itself, and if so does not install from here."
            )),
        },
        Identity::Unreadable => out.push(format!(
            "This program runs inside an app package whose name could not be read, so `cc-same install` \
             does not install from here. {RUN_OUTSIDE}"
        )),
    }
    if let Some(copy) = copy_in(Packages::Claude) {
        out.push(format!(
            "The state folder {} has a private copy at {}, left by a run inside Claude Desktop's Store package. A background \
             agent installed from there does not start at sign-in; if background sync stopped, install it \
             again from a terminal you open yourself, e.g. Windows PowerShell or cmd from the Start menu.",
            state.display(),
            copy.display()
        ));
    }
    out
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

/// Where the packages `which` would keep their private copy of `rel` in the AppData folder `base`.
#[cfg(any(windows, test))]
fn private_copies(local: &Path, base: &str, rel: &Path, which: Packages) -> Vec<PathBuf> {
    let in_package = |package: PathBuf| package.join("LocalCache").join(base).join(rel);
    match which {
        Packages::Own(family) => vec![in_package(local.join("Packages").join(family))],
        Packages::Claude => {
            let Ok(entries) = fs::read_dir(local.join("Packages")) else { return Vec::new() };
            entries
                .flatten()
                .filter(|e| crate::paths::is_claude_package(&e.file_name().to_string_lossy()))
                .map(|e| in_package(e.path()))
                .collect()
        }
    }
}

/// Where a folder made at `dir` really lands, as a probe in the nearest folder of `dir`'s that
/// exists tells, made with `make_dir`. `roaming` and `local` are the AppData folders, `which` the
/// packages that may be redirecting. Leaves nothing behind.
#[cfg(any(windows, test))]
fn probe(
    dir: &Path,
    roaming: &Path,
    local: &Path,
    which: Packages,
    make_dir: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Landing {
    if split(dir, roaming, local).is_none() {
        return Landing::Real; // only AppData is redirected
    }
    let Some(at) = dir.ancestors().find(|a| a.is_dir()) else { return Landing::Unknown };
    let Some((base, rel)) = split(at, roaming, local) else { return Landing::Unknown };
    let copies = private_copies(local, base, rel, which);
    if copies.is_empty() {
        return Landing::Real;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!(".cc-same-probe-{}-{nanos}", std::process::id());
    let folder = at.join(&name);
    if make_dir(&folder).is_err() {
        return Landing::Unknown;
    }
    let written = fs::write(folder.join("probe"), b"").is_ok();
    let found = copies.into_iter().find(|c| written && c.join(&name).join("probe").is_file());
    let _ = fs::remove_dir_all(&folder);
    if let Some(copy) = &found {
        let _ = fs::remove_dir_all(copy.join(&name));
    }
    match (written, found) {
        (false, _) => Landing::Unknown,
        (true, Some(copy)) => Landing::Redirected(copy.join(dir.strip_prefix(at).unwrap_or(Path::new("")))),
        (true, None) => Landing::Real,
    }
}

/// A private copy of `dir` kept by the packages `which`, if there is one. Only reads.
#[cfg(any(windows, test))]
fn private_copy_of(dir: &Path, roaming: &Path, local: &Path, which: Packages) -> Option<PathBuf> {
    let (base, rel) = split(dir, roaming, local)?;
    private_copies(local, base, rel, which).into_iter().find(|c| c.is_dir())
}

#[cfg(any(windows, test))]
const RUN_OUTSIDE: &str = "Run it from a terminal you open yourself, e.g. Windows PowerShell or cmd from the \
                           Start menu, not from a shell or Claude Code session started by Claude.";

#[cfg(any(windows, test))]
const OVERRULE: &str = "If you are sure it lands where Windows sees it, `cc-same install --allow-packaged` (or \
                        CC_SAME_ALLOW_PACKAGED=1, which the app's switch heeds as well) installs anyway.";

#[cfg(any(windows, test))]
fn redirected_advice(package: &str, dir: &Path, copy: &Path) -> String {
    format!(
        "this program runs inside {package}, so {} would really be made at {}, which Windows does not \
         see outside the package. {RUN_OUTSIDE} {OVERRULE}",
        dir.display(),
        copy.display()
    )
}

#[cfg(any(windows, test))]
fn unknown_advice(package: &str, dir: &Path) -> String {
    format!(
        "this program runs inside {package}, and whether {} would be made where Windows sees it outside \
         the package could not be told. {RUN_OUTSIDE} {OVERRULE}",
        dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = "Claude_0abc1def2ghj3";
    const TERMINAL: &str = "Some.Terminal_4klm5npq6rst7";

    /// The probe as made outside a package: where it was asked for.
    fn real(p: &Path) -> std::io::Result<()> {
        fs::create_dir(p)
    }

    /// The probe for a process without package identity, looked for in Claude's packages.
    fn redirected_in(dir: &Path, roaming: &Path, local: &Path) -> Landing {
        probe(dir, roaming, local, Packages::Claude, &real)
    }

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
        assert_eq!(redirected_in(&state.join("bin"), &roaming, &local), Landing::Real);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0, "the probe is cleaned up");
        // A state folder not made yet: probed beside it, and nothing is left.
        let other = roaming.join("not-yet");
        assert_eq!(redirected_in(&other.join("bin"), &roaming, &local), Landing::Real);
        assert!(!other.exists());
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 1, "only cc-same");
    }

    #[test]
    fn folders_outside_appdata_or_without_claude_are_left_alone() {
        let (tmp, roaming, local) = appdata();
        assert_eq!(redirected_in(&tmp.path().join("elsewhere"), &roaming, &local), Landing::Real);
        assert_eq!(redirected_in(&roaming.join("cc-same"), &roaming, &local), Landing::Real, "no Claude package");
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
        assert_eq!(
            redirected_in(&bin, &roaming, &local),
            Landing::Redirected(private_roaming.join("cc-same").join("bin"))
        );
        let local_state = local.join("Programs").join("cc-same");
        let private_local = private(&local, "Local");
        fs::create_dir_all(&local_state).unwrap();
        std::os::unix::fs::symlink(local.join("Programs"), private_local.join("Programs")).unwrap();
        let expected = private_local.join("Programs").join("cc-same");
        assert_eq!(redirected_in(&local_state, &roaming, &local), Landing::Redirected(expected));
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
        assert_eq!(
            probe(&bin, &roaming, &local, Packages::Claude, &container),
            Landing::Redirected(private_roaming.join("cc-same").join("bin"))
        );
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0, "the probe is cleaned up");
        assert_eq!(fs::read_dir(private_roaming.join("cc-same")).unwrap().count(), 0, "in the private copy too");
    }

    /// What `doctor` uses only reads: a private copy of the state folder is reported, and nothing
    /// is made either way.
    #[test]
    fn a_private_copy_is_found_without_making_anything() {
        let (_tmp, roaming, local) = appdata();
        let state = roaming.join("cc-same");
        assert_eq!(private_copy_of(&state, &roaming, &local, Packages::Claude), None);
        let private_roaming = private(&local, "Roaming");
        assert_eq!(private_copy_of(&state, &roaming, &local, Packages::Claude), None);
        fs::create_dir_all(private_roaming.join("cc-same")).unwrap();
        assert_eq!(private_copy_of(&state, &roaming, &local, Packages::Claude), Some(private_roaming.join("cc-same")));
        assert!(!state.exists());
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 0);
    }

    /// A package's container, played by making each new folder in `package`'s private copy of
    /// Roaming and showing it at the real path.
    #[cfg(unix)]
    fn container<'a>(
        roaming: &'a Path,
        local: &'a Path,
        package: &'a str,
    ) -> impl Fn(&Path) -> std::io::Result<()> + 'a {
        move |p: &Path| {
            let hidden = local
                .join("Packages")
                .join(package)
                .join("LocalCache")
                .join("Roaming")
                .join(p.strip_prefix(roaming).unwrap());
            fs::create_dir_all(&hidden)?;
            std::os::unix::fs::symlink(&hidden, p)
        }
    }

    /// With package identity, the package's own private copy tells: a package that leaves new
    /// folders where they are made (as a terminal's may) is no reason not to install.
    #[test]
    fn a_package_that_does_not_redirect_may_install() {
        let (_tmp, roaming, local) = appdata();
        private(&local, "Roaming");
        let bin = roaming.join("cc-same").join("bin");
        let appdata = (roaming.clone(), local.clone());
        let terminal = Identity::Package(TERMINAL.into());
        assert_eq!(blocker(&terminal, &bin, Some(&appdata), &real), None);
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 0, "the probe is cleaned up");
        assert_eq!(blocker(&Identity::None, &bin, Some(&appdata), &real), None);
    }

    /// With package identity, a package that keeps new folders to itself is refused, and so is
    /// one that cannot be told: the probe cannot be made, AppData is not known, or the package has
    /// no name. The refusal says how to overrule it.
    #[test]
    fn a_package_that_redirects_or_cannot_be_told_may_not_install() {
        let (_tmp, roaming, local) = appdata();
        let bin = roaming.join("cc-same").join("bin");
        let appdata = (roaming.clone(), local.clone());
        let terminal = Identity::Package(TERMINAL.into());
        #[cfg(unix)]
        {
            let why = blocker(&terminal, &bin, Some(&appdata), &container(&roaming, &local, TERMINAL)).unwrap();
            assert!(why.contains(TERMINAL) && why.contains("--allow-packaged"), "{why}");
            let copy = local.join("Packages").join(TERMINAL).join("LocalCache").join("Roaming");
            assert_eq!(fs::read_dir(&copy).unwrap().count(), 0, "the probe is cleaned up");
            // The same container, when another package's identity is asked about: not seen.
            let other = Identity::Package("Other.App_8uvw9xyz0abc1".into());
            assert_eq!(blocker(&other, &bin, Some(&appdata), &container(&roaming, &local, TERMINAL)), None);
        }
        let cannot = |_: &Path| -> std::io::Result<()> { Err(std::io::ErrorKind::PermissionDenied.into()) };
        let why = blocker(&terminal, &bin, Some(&appdata), &cannot).unwrap();
        assert!(why.contains("could not be told") && why.contains("CC_SAME_ALLOW_PACKAGED=1"), "{why}");
        assert!(blocker(&terminal, &bin, None, &real).is_some(), "AppData not known");
        assert!(blocker(&Identity::Unreadable, &bin, Some(&appdata), &real).is_some());
        // Without package identity, only a Claude package found redirecting is a reason.
        assert_eq!(blocker(&Identity::None, &bin, Some(&appdata), &cannot), None);
        assert_eq!(blocker(&Identity::None, &bin, None, &real), None);
    }

    /// `doctor`'s notes are sentences, and reading them makes nothing.
    #[test]
    fn doctor_notes_are_sentences_and_make_nothing() {
        let (_tmp, roaming, local) = appdata();
        let state = roaming.join("cc-same");
        let appdata = (roaming.clone(), local.clone());
        assert!(notes(&Identity::None, &state, Some(&appdata)).is_empty());
        fs::create_dir_all(private(&local, "Roaming").join("cc-same")).unwrap();
        let own = local.join("Packages").join(TERMINAL).join("LocalCache").join("Roaming").join("cc-same");
        fs::create_dir_all(&own).unwrap();
        let all = [Identity::None, Identity::Package(TERMINAL.into()), Identity::Unreadable];
        for identity in &all {
            let notes = notes(identity, &state, Some(&appdata));
            assert_eq!(notes.len(), if *identity == Identity::None { 1 } else { 2 });
            for note in notes {
                assert!(note.starts_with(|c: char| c.is_uppercase()), "{note}");
            }
        }
        assert!(notes(&all[1], &state, Some(&appdata))[0].contains(&own.display().to_string()));
        assert!(!state.exists());
        assert_eq!(fs::read_dir(&roaming).unwrap().count(), 0);
    }
}
