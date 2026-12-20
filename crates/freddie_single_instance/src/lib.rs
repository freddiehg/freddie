//! One process at a time, per app.
//!
//! [`acquire`] takes an exclusive lock on a file under [`lock_path`]. The lock belongs
//! to the open file description, so the kernel drops it when the holder dies. The pid
//! lives in a sibling file: a mandatory lock (Windows) refuses reads of the bytes it
//! covers. The pid is read only when the lock is refused, so a pid of a process that
//! has since died is never reported.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Per-user directory for app state. Not cache or runtime: those are swept, and a
/// lock file is never touched after it is opened, so a sweep would collect it and
/// let the next process lock a fresh inode at the same path.
#[cfg(target_os = "macos")]
fn state_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
}

/// `%LOCALAPPDATA%`, per-machine: a roaming profile must not sync one machine's lock
/// file onto another.
#[cfg(target_os = "windows")]
fn state_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

/// `$XDG_STATE_HOME`, defaulting to `~/.local/state`.
#[cfg(all(unix, not(target_os = "macos")))]
fn state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
}

#[cfg(not(any(unix, target_os = "windows")))]
compile_error!("freddie_single_instance has no per-user state directory for this platform");

/// Where `app`'s lock file lives. Absolute: a relative path would resolve against the
/// current directory, so two copies started from two directories would both run.
#[must_use]
pub fn lock_path(app: &str) -> Option<PathBuf> {
    Some(state_dir()?.join(app).join(format!("{app}.lock")))
}

/// Sibling of the lock file. A mandatory lock (Windows) refuses reads of the range it
/// covers, so the pid lives in a file the lock does not touch.
fn pid_path(lock: &Path) -> PathBuf {
    lock.with_extension("pid")
}

/// A held claim on being the only instance of an app. Dropping it lets the next one in.
#[derive(Debug)]
pub struct Instance {
    _file: File,
}

/// A process id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pid(pub u32);

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Who holds a lock, at the moment of asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// Nobody. Whatever the file contains belongs to a run that has ended.
    Free,
    /// A live process, which recorded which one it is.
    By(Pid),
    /// A live process that has taken the lock and not yet written its pid.
    /// [`acquire_at`] only hands back an [`Instance`] once the pid is recorded.
    Unnamed,
}

/// The lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another instance holds it.
    AlreadyRunning(PathBuf),
    /// The environment names no per-user directory to keep the lock file in.
    NoStateDir,
    /// The lock file could not be created, opened, or locked.
    Unavailable(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning(path) => write!(
                f,
                "another instance is already running (it holds {})",
                path.display()
            ),
            Self::NoStateDir => {
                f.write_str("no per-user directory to keep the lock file in; is HOME set?")
            }
            Self::Unavailable(e) => write!(f, "could not take the single-instance lock: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Claim the lock for `app`, at its per-user path.
///
/// # Errors
///
/// Returns [`LockError::NoStateDir`] when the environment names no per-user directory,
/// and otherwise whatever [`acquire_at`] returns.
pub fn acquire(app: &str) -> Result<Instance, LockError> {
    acquire_at(&lock_path(app).ok_or(LockError::NoStateDir)?)
}

/// Open `path`, creating the parent directory if it is missing.
/// Read and write: some platforms want the handle to carry the access the lock grants.
/// `truncate(false)`: this file is a lock target, never written.
fn open(path: &Path) -> Result<File, LockError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(LockError::Unavailable)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(LockError::Unavailable)
}

fn locked(path: &Path, result: Result<(), std::fs::TryLockError>) -> Result<(), LockError> {
    match result {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => Err(LockError::AlreadyRunning(path.to_owned())),
        Err(std::fs::TryLockError::Error(e)) => Err(LockError::Unavailable(e)),
    }
}

fn lock_exclusive(path: &Path) -> Result<File, LockError> {
    let file = open(path)?;
    locked(path, file.try_lock())?;
    Ok(file)
}

/// Shared rather than exclusive so two probes do not refuse each other. An exclusive
/// probe would report a dead pid from an earlier run as live.
fn lock_shared(path: &Path) -> Result<File, LockError> {
    let file = open(path)?;
    locked(path, file.try_lock_shared())?;
    Ok(file)
}

/// Write this process's pid into the sibling file.
/// `truncate(true)`: a shorter pid written over a longer one would leave trailing digits.
fn record_pid(path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(std::process::id().to_string().as_bytes())?;
    file.flush()
}

fn read_pid(path: &Path) -> Option<Pid> {
    let mut text = String::new();
    File::open(path).ok()?.read_to_string(&mut text).ok()?;
    text.trim().parse().ok().map(Pid)
}

/// Claim `path` for this process, or report that another process holds it.
///
/// Acquisition waits for concurrent probes or PID publication to finish.
/// It never waits for a running instance to exit.
/// Failing to write the pid fails the acquire, so an instance always has a pid.
///
/// # Errors
///
/// [`LockError::AlreadyRunning`] when another process holds the lock,
/// [`LockError::Unavailable`] when the file cannot be created, opened, locked, or written.
pub fn acquire_at(path: &Path) -> Result<Instance, LockError> {
    // A shared probe would make the exclusive try_lock fail even with
    // no daemon running. Keep probes out until the new pid is readable.
    let gate = open(&path.with_added_extension("gate"))?;
    gate.lock().map_err(LockError::Unavailable)?;
    let file = lock_exclusive(path)?;
    record_pid(&pid_path(path)).map_err(LockError::Unavailable)?;
    Ok(Instance { _file: file })
}

/// Who holds `app`'s lock right now.
///
/// # Errors
///
/// Returns [`LockError::NoStateDir`] when the environment names no per-user directory,
/// and otherwise whatever [`holder_at`] returns.
pub fn holder(app: &str) -> Result<Held, LockError> {
    holder_at(&lock_path(app).ok_or(LockError::NoStateDir)?)
}

/// Who holds `path` right now. Taking a shared lock is the proof that no exclusive
/// holder had it. The answer describes the instant it was asked.
///
/// # Errors
///
/// [`LockError::Unavailable`] when the file cannot be created, opened, or locked.
pub fn holder_at(path: &Path) -> Result<Held, LockError> {
    let gate = open(&path.with_added_extension("gate"))?;
    gate.lock_shared().map_err(LockError::Unavailable)?;
    match lock_shared(path) {
        Ok(_probe) => Ok(Held::Free),
        Err(LockError::AlreadyRunning(_)) => {
            Ok(read_pid(&pid_path(path)).map_or(Held::Unnamed, Held::By))
        }
        Err(e) => Err(e),
    }
}

/// Wait until nothing holds `app`'s lock.
///
/// # Errors
///
/// Returns [`LockError::NoStateDir`] when the environment names no per-user directory,
/// and otherwise whatever [`await_free_at`] returns.
pub fn await_free(app: &str) -> Result<(), LockError> {
    await_free_at(&lock_path(app).ok_or(LockError::NoStateDir)?)
}

/// Wait until nothing holds `path`'s lock. Blocks in flock; no timeout. Shared so
/// several waiters are all granted when the holder releases.
///
/// # Errors
///
/// [`LockError::Unavailable`] when the file cannot be created, opened, or locked.
pub fn await_free_at(path: &Path) -> Result<(), LockError> {
    let file = open(path)?;
    file.lock_shared().map_err(LockError::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::{
        Held, Instance, LockError, Pid, acquire_at, await_free_at, holder_at, lock_path, pid_path,
        state_dir,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    // `name` keeps libtest threads off each other's files; the pid keeps concurrent
    // test binaries off each other's.
    fn temp_lock(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "freddie-single-instance-{}-{name}.lock",
            std::process::id()
        ))
    }

    #[test]
    fn a_second_acquire_is_refused() {
        let path = temp_lock("second");
        let _held = acquire_at(&path).expect("the first acquire takes the lock");
        assert!(matches!(acquire_at(&path), Err(LockError::AlreadyRunning(p)) if p == path));
    }

    #[test]
    fn releasing_lets_the_next_one_in() {
        let path = temp_lock("release");
        let held = acquire_at(&path).expect("the first acquire takes the lock");
        drop(held);
        acquire_at(&path).expect("the lock is free once the holder drops");
    }

    #[test]
    fn separate_paths_do_not_contend() {
        let (a, b) = (temp_lock("sep-a"), temp_lock("sep-b"));
        let _first: Instance = acquire_at(&a).expect("a is free");
        let _second: Instance = acquire_at(&b).expect("b is free and unrelated to a");
    }

    // A relative path would lock two files if started from two directories.
    #[test]
    fn the_lock_path_is_absolute_and_named_for_its_app() {
        let path = lock_path("mercury").expect("the test environment names a state directory");
        assert!(path.is_absolute());
        assert!(path.ends_with("mercury/mercury.lock"));
    }

    #[test]
    fn the_lock_sits_under_the_platform_state_directory() {
        let dir = state_dir().expect("the test environment names a state directory");
        assert!(lock_path("mercury").expect("as above").starts_with(&dir));
    }

    #[test]
    fn the_holder_is_named_by_pid() {
        let path = temp_lock("holder-pid");
        let _held = acquire_at(&path).expect("the path is free");
        assert_eq!(
            holder_at(&path).expect("probing"),
            Held::By(Pid(std::process::id()))
        );
    }

    #[test]
    fn an_unlocked_path_is_free() {
        let path = temp_lock("holder-free");
        assert_eq!(holder_at(&path).expect("probing"), Held::Free);
    }

    // A pid outlives its process in the file, and is never reported once the lock is gone.
    #[test]
    fn a_released_lock_is_free_though_its_pid_remains() {
        let path = temp_lock("holder-stale");
        let held = acquire_at(&path).expect("the path is free");
        drop(held);
        assert_eq!(holder_at(&path).expect("probing"), Held::Free);
        let left = std::fs::read_to_string(pid_path(&path)).expect("the pid outlives the lock");
        assert_eq!(left.trim(), std::process::id().to_string());
    }

    // A probe must not stamp itself into a file it only asked about.
    #[test]
    fn probing_writes_nothing() {
        let path = temp_lock("holder-readonly");
        assert_eq!(holder_at(&path).expect("probing"), Held::Free);
        assert!(
            std::fs::read_to_string(&path)
                .expect("the probe created it")
                .is_empty()
        );
    }

    // Under an exclusive probe, one probe would refuse the others and report a dead pid.
    #[test]
    fn probes_do_not_refuse_each_other() {
        let path = temp_lock("holder-concurrent");
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("the directory");
        std::fs::write(pid_path(&path), "4294967295").expect("a pid from an earlier run");
        std::thread::scope(|scope| {
            let probes: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| holder_at(&path).expect("probing")))
                .collect();
            for probe in probes {
                assert_eq!(probe.join().expect("the probing thread"), Held::Free);
            }
        });
    }

    // A probe must be refused by the daemon.
    #[test]
    fn a_probe_is_refused_by_the_holder() {
        let path = temp_lock("holder-exclusive");
        let _held = acquire_at(&path).expect("the path is free");
        assert!(matches!(holder_at(&path).expect("probing"), Held::By(_)));
    }

    // A longer pid from a previous run must not leave a tail behind a shorter one.
    #[test]
    fn a_recorded_pid_replaces_the_whole_file() {
        let path = temp_lock("holder-truncate");
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("the directory");
        std::fs::write(pid_path(&path), "4294967295").expect("a longer pid from an earlier run");
        let _held = acquire_at(&path).expect("the path is free");
        let written = std::fs::read_to_string(pid_path(&path)).expect("reading it back");
        assert_eq!(written, std::process::id().to_string());
    }

    #[test]
    fn waiting_blocks_until_the_holder_releases() {
        let path = temp_lock("await-release");
        let held = acquire_at(&path).expect("the path is free");
        let waiter = std::thread::spawn(move || await_free_at(&path));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "the lock is still held");
        drop(held);
        waiter
            .join()
            .expect("the waiting thread")
            .expect("the lock came free");
    }

    #[test]
    fn waiting_on_a_free_path_returns_at_once() {
        let path = temp_lock("await-free");
        await_free_at(&path).expect("nothing holds it");
    }

    // Every waiter on one holder is released.
    #[test]
    fn every_waiter_is_released() {
        let path = temp_lock("await-many");
        let held = acquire_at(&path).expect("the path is free");
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || await_free_at(&path))
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        for waiter in waiters {
            waiter
                .join()
                .expect("the waiting thread")
                .expect("the lock came free");
        }
    }

    // The wait must let go, or the next acquire would be refused by the waiter.
    #[test]
    fn waiting_leaves_the_path_free() {
        let path = temp_lock("await-releases");
        await_free_at(&path).expect("nothing holds it");
        acquire_at(&path).expect("the wait let go of what it took");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn on_macos_that_is_application_support() {
        let path = lock_path("mercury").expect("the test environment sets HOME");
        assert!(path.ends_with("Library/Application Support/mercury/mercury.lock"));
    }
}
