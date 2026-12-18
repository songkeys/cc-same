//! Holding a LevelDB database's `LOCK` file for as long as a run needs it.
//!
//! Chromium (so Claude Desktop) takes the lock of a database it has open: with `LockFile` on
//! Windows and with an `fcntl` record lock on Linux and macOS. To keep Claude out of a database for
//! the whole of a write, and of the restore after a failed one, a run has to hold such a lock
//! itself, not look for one once and open the database afterwards.
//!
//! - Windows: `LockFileEx`, which excludes Chromium's `LockFile`.
//! - Linux: an `fcntl` write lock (the kind Chromium takes) and a `flock` (the kind the LevelDB
//!   crate takes), so another run of this program is kept out as well.
//! - macOS and the BSDs: a `flock` alone. There the two kinds are one lock in one list per file, so
//!   it keeps Chromium's `fcntl` lock out already, and an `fcntl` lock taken after it would be
//!   refused as held by someone else (the `flock`). (Found by mosleyit, from failures on macOS.)
//!
//! The `fcntl` lock is the kind a process loses as soon as it closes *any* handle to the file. The
//! LevelDB crate opens the lock file itself and closes it again when a database is closed, which
//! would silently end our hold in the middle of a run. So the database is opened with
//! [`HeldElsewhere`], an environment that is the crate's own in every way but one: it leaves
//! locking to the [`DbLock`] its caller holds. Nothing else in this process may open `LOCK` while a
//! [`DbLock`] is alive.

use rusty_leveldb::env::{Env, FileLock, Logger, RandomAccess};
use rusty_leveldb::{PosixDiskEnv, Result as LdbResult};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// An exclusive hold on the lock file of a database folder, kept until it is dropped.
#[derive(Debug)]
pub struct DbLock {
    _file: File,
}

impl DbLock {
    /// Take the lock of the database in `dir` without waiting. `Ok(None)` when someone else holds
    /// it: Claude above all. An error when it could not be told either way.
    pub fn try_acquire(dir: &Path) -> io::Result<Option<DbLock>> {
        let file = match OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("LOCK")) {
            Ok(file) => file,
            Err(e) if refused_because_in_use(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        if os::try_lock(&file)? {
            Ok(Some(DbLock { _file: file }))
        } else {
            Ok(None)
        }
    }
}

/// Windows tells a lock file that another process has open without sharing from one that cannot be
/// opened for other reasons: 32 (sharing violation) and 33 (lock violation) mean it is in use.
#[cfg(windows)]
fn refused_because_in_use(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32) | Some(33))
}

#[cfg(not(windows))]
fn refused_because_in_use(_: &io::Error) -> bool {
    false
}

#[cfg(unix)]
mod os {
    use std::fs::File;
    use std::io;
    use std::os::unix::io::AsRawFd;

    pub fn try_lock(f: &File) -> io::Result<bool> {
        let fd = f.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(false) } else { Err(e) };
        }
        record_lock(fd)
    }

    /// On macOS and the BSDs `flock` and `fcntl` locks are one kind of lock in one list per file,
    /// so the `flock` above already keeps Chromium's `fcntl` lock out (and is kept out by it). A
    /// second, `fcntl` lock taken on top of it would be refused as someone else's: our own `flock`.
    /// It is not dropped when another handle to the file is closed, either.
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "dragonfly"))]
    fn record_lock(_fd: i32) -> io::Result<bool> {
        Ok(true)
    }

    /// Linux keeps the two kinds apart, so the lock Chromium takes is taken as well: a write lock on
    /// the whole file. Taking it (not asking about it) is what keeps Claude out from now on.
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "dragonfly")))]
    fn record_lock(fd: i32) -> io::Result<bool> {
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        if unsafe { libc::fcntl(fd, libc::F_SETLK, &lock) } == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(code) if code == libc::EACCES || code == libc::EAGAIN => Ok(false),
            _ => Err(e),
        }
    }
}

#[cfg(windows)]
mod os {
    use std::fs::File;
    use std::io;

    pub fn try_lock(f: &File) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
        let mut overlapped = unsafe { std::mem::zeroed() };
        let flags = LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY;
        if unsafe { LockFileEx(f.as_raw_handle() as _, flags, 0, u32::MAX, u32::MAX, &mut overlapped) } != 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(33) {
            Ok(false) // ERROR_LOCK_VIOLATION: someone else holds it
        } else {
            Err(e)
        }
    }
}

/// The LevelDB crate's own disk environment, except that locking is a no-op: the caller holds a
/// [`DbLock`] for as long as the database is open, and the crate must not open, lock or close the
/// lock file as well (see the module notes).
pub struct HeldElsewhere {
    inner: PosixDiskEnv,
}

impl HeldElsewhere {
    pub fn new() -> HeldElsewhere {
        HeldElsewhere { inner: PosixDiskEnv::new() }
    }
}

impl Default for HeldElsewhere {
    fn default() -> Self {
        Self::new()
    }
}

impl Env for HeldElsewhere {
    fn open_sequential_file(&self, p: &Path) -> LdbResult<Box<dyn Read>> {
        self.inner.open_sequential_file(p)
    }
    fn open_random_access_file(&self, p: &Path) -> LdbResult<Box<dyn RandomAccess>> {
        self.inner.open_random_access_file(p)
    }
    fn open_writable_file(&self, p: &Path) -> LdbResult<Box<dyn Write>> {
        self.inner.open_writable_file(p)
    }
    fn open_appendable_file(&self, p: &Path) -> LdbResult<Box<dyn Write>> {
        self.inner.open_appendable_file(p)
    }
    fn exists(&self, p: &Path) -> LdbResult<bool> {
        self.inner.exists(p)
    }
    fn children(&self, p: &Path) -> LdbResult<Vec<PathBuf>> {
        self.inner.children(p)
    }
    fn size_of(&self, p: &Path) -> LdbResult<usize> {
        self.inner.size_of(p)
    }
    fn delete(&self, p: &Path) -> LdbResult<()> {
        self.inner.delete(p)
    }
    fn mkdir(&self, p: &Path) -> LdbResult<()> {
        self.inner.mkdir(p)
    }
    fn rmdir(&self, p: &Path) -> LdbResult<()> {
        self.inner.rmdir(p)
    }
    fn rename(&self, from: &Path, to: &Path) -> LdbResult<()> {
        self.inner.rename(from, to)
    }
    fn lock(&self, p: &Path) -> LdbResult<FileLock> {
        Ok(FileLock { id: p.to_string_lossy().into_owned() })
    }
    fn unlock(&self, _: FileLock) -> LdbResult<()> {
        Ok(())
    }
    fn new_logger(&self, p: &Path) -> LdbResult<Logger> {
        self.inner.new_logger(p)
    }
    fn micros(&self) -> u64 {
        self.inner.micros()
    }
    fn sleep_for(&self, micros: u32) {
        self.inner.sleep_for(micros)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_lock_keeps_a_second_taker_out_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = DbLock::try_acquire(dir.path()).unwrap().expect("free");
        assert!(DbLock::try_acquire(dir.path()).unwrap().is_none(), "held");
        drop(first);
        assert!(DbLock::try_acquire(dir.path()).unwrap().is_some(), "free again");
    }

    /// Not a test on its own: tries to take a POSIX record lock on the file named in
    /// `CC_SAME_TEST_TRY_RECORD_LOCK`, the way Chromium takes the lock of its database, and says
    /// whether it got it. Run in a process of its own by `a_record_locker_is_kept_out...`, as such a
    /// lock is never refused to the process that holds it.
    #[cfg(unix)]
    #[test]
    #[ignore = "run by a_record_locker_is_kept_out_for_as_long_as_the_lock_is_held"]
    fn try_a_record_lock() {
        use std::os::unix::io::AsRawFd;
        let Some(path) = std::env::var_os("CC_SAME_TEST_TRY_RECORD_LOCK") else { return };
        let file = OpenOptions::new().read(true).write(true).open(path).unwrap();
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        let got = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0;
        println!("\nRECORD-LOCK-{}", if got { "GRANTED" } else { "REFUSED" });
    }

    #[cfg(unix)]
    fn another_process_gets_the_record_lock(path: &Path) -> bool {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "dblock::tests::try_a_record_lock", "--ignored", "--nocapture", "--test-threads=1"])
            .env("CC_SAME_TEST_TRY_RECORD_LOCK", path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}");
        if text.contains("RECORD-LOCK-GRANTED") {
            true
        } else {
            assert!(text.contains("RECORD-LOCK-REFUSED"), "{text}");
            false
        }
    }

    /// What keeps Claude out on Linux and macOS: another process asking for the lock Chromium
    /// takes is refused for the whole time a [`DbLock`] is held, also after a database has been
    /// opened and closed under it, which would end a naive hold (see the module notes).
    #[cfg(unix)]
    #[test]
    fn a_record_locker_is_kept_out_for_as_long_as_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        let mut db = rusty_leveldb::DB::open(&db_dir, rusty_leveldb::Options::default()).unwrap();
        db.put(b"k", b"1").unwrap();
        db.close().unwrap();
        let lock_file = db_dir.join("LOCK");
        assert!(another_process_gets_the_record_lock(&lock_file), "free before");
        let held = DbLock::try_acquire(&db_dir).unwrap().expect("free");
        assert!(!another_process_gets_the_record_lock(&lock_file), "refused while held");
        let options = rusty_leveldb::Options {
            create_if_missing: false,
            env: std::rc::Rc::new(Box::new(HeldElsewhere::new())),
            ..rusty_leveldb::Options::default()
        };
        let mut db = rusty_leveldb::DB::open(&db_dir, options).unwrap();
        db.put(b"k", b"2").unwrap();
        db.close().unwrap();
        assert!(!another_process_gets_the_record_lock(&lock_file), "refused after a database was opened and closed");
        drop(held);
        assert!(another_process_gets_the_record_lock(&lock_file), "free after the lock is dropped");
    }

    #[test]
    fn a_database_opens_and_closes_under_a_held_lock_without_ending_it() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        {
            // Create it with the crate's own environment first.
            let mut db = rusty_leveldb::DB::open(&db_dir, rusty_leveldb::Options::default()).unwrap();
            db.put(b"k", b"1").unwrap();
            db.close().unwrap();
        }
        let held = DbLock::try_acquire(&db_dir).unwrap().expect("free");
        for round in 0..2 {
            let options = rusty_leveldb::Options {
                create_if_missing: false,
                env: std::rc::Rc::new(Box::new(HeldElsewhere::new())),
                ..rusty_leveldb::Options::default()
            };
            let mut db = rusty_leveldb::DB::open(&db_dir, options).unwrap();
            assert_eq!(db.get(b"k").as_deref(), Some(&b"1"[..]), "round {round}");
            db.close().unwrap();
            assert!(DbLock::try_acquire(&db_dir).unwrap().is_none(), "still held after closing round {round}");
        }
        drop(held);
        assert!(DbLock::try_acquire(&db_dir).unwrap().is_some());
    }
}
