//! The one place blaze makes a directory under the system's temporary directory (rule
//! `blaze::tmp_path`): [`TempDir`], a directory of its own that is
//! removed with all it holds when it drops, so a test's home or a probe's scratch never
//! outlives what made it. Nothing else names `/tmp`, `/private/tmp`, `/var/tmp` or calls
//! `std::env::temp_dir`: a home left there leaked, and a reboot wiped a round's notes kept
//! there.

use std::{
    env, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

/// [`base_in`] and [`platform`]: the temporary directory from values its caller read.
mod given;

pub use given::base_in;
#[cfg(unix)]
pub use given::platform;

/// The system's temporary directory: `TMPDIR` where it is set and not empty, else the
/// platform's ([`platform`]: `/tmp` on Linux, the user's under `/var/folders` on macOS). Only
/// [`TempDir`] and what makes a temporary file next to it read it.
///
/// Ambient (rule 75): reads this process's environment from nowhere. The capability form is
/// [`base_in`] of the `TMPDIR` its caller read from its `Env`. Deleted by batch P5-temp once
/// its callers have moved.
#[allow(clippy::disallowed_methods, reason = "the ambient form's one read of TMPDIR, kept until batch P5-temp")]
pub fn base() -> PathBuf {
    #[cfg(unix)]
    {
        base_in(env::var_os("TMPDIR").as_deref().map(Path::new), &platform())
    }
    #[cfg(not(unix))]
    {
        env::temp_dir()
    }
}

/// A new directory under [`base`], removed with all it holds when this drops.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// A new empty directory named `<prefix><pid>-<n>`, `n` counting the directories this
    /// process made. One left by a killed process of the same id is removed first: it is not
    /// this one's. `Err` names the directory that could not be made.
    pub fn new(prefix: &str) -> io::Result<TempDir> {
        Self::create(base().join(Self::name(prefix)))
    }

    /// Make room for `socket` relative to the new directory. A sandbox can give us a
    /// writable `TMPDIR` under a read-only `/tmp`. Choose the short root only when the
    /// complete socket address would be too long, before attempting any writes.
    pub fn for_socket(prefix: &str, socket: impl AsRef<Path>) -> io::Result<TempDir> {
        let name = Self::name(prefix);
        #[cfg(unix)]
        let path = socket_directory(&base(), Path::new("/tmp"), &name, socket.as_ref())?;
        #[cfg(not(unix))]
        let path = {
            let _ = socket;
            base().join(name)
        };
        Self::create(path)
    }

    /// [`TempDir::for_socket`] for a test: a failure to make it fails the test, naming the
    /// directory.
    pub fn for_test_socket(prefix: &str, socket: impl AsRef<Path>) -> TempDir {
        match TempDir::for_socket(prefix, socket) {
            Ok(dir) => dir,
            Err(e) => panic!("a test's socket directory: {e}"),
        }
    }

    fn name(prefix: &str) -> String {
        static MADE: AtomicU32 = AtomicU32::new(0);
        let n = MADE.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}{}-{n}", std::process::id())
    }

    fn create(path: PathBuf) -> io::Result<TempDir> {
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(named(&path, "could not be cleared", e)),
        }
        std::fs::create_dir_all(&path).map_err(|e| named(&path, "could not be made", e))?;
        Ok(TempDir { path })
    }

    /// A new directory as [`TempDir::new`] makes it, for a test: a failure to make it fails
    /// the test, naming the directory.
    pub fn for_test(prefix: &str) -> TempDir {
        match TempDir::new(prefix) {
            Ok(dir) => dir,
            Err(e) => panic!("a test's directory: {e}"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `path` joined to the directory.
    pub fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.path.join(path)
    }
}

#[cfg(unix)]
fn socket_directory(assigned: &Path, short: &Path, name: &str, socket: &Path) -> io::Result<PathBuf> {
    use std::os::unix::net::SocketAddr;

    if socket.as_os_str().is_empty() || !socket.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a socket path inside the temporary directory"));
    }
    let dir = assigned.join(name);
    if SocketAddr::from_pathname(dir.join(socket)).is_ok() {
        return Ok(dir);
    }
    let dir = short.join(name);
    let path = dir.join(socket);
    SocketAddr::from_pathname(&path).map_err(|error| named(&path, "is not a valid Unix socket address", error))?;
    Ok(dir)
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<std::ffi::OsStr> for TempDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

/// The guard reads as the directory's path (`&*dir`, `dir.display()`), so it is passed where a
/// `&Path` is wanted and lives to the end of what made it.
impl core::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    #[expect(
        clippy::print_stderr,
        reason = "a drop returns nothing and must not panic: a directory left behind is said on stderr, \
                  the one place blaze-core, which has no tracing, can say it"
    )]
    fn drop(&mut self) {
        // A directory already gone is what drop wants; anything else is said, not hidden, and
        // never panics a drop.
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("blaze: {} could not be removed: {e}", self.path.display()),
        }
    }
}

fn named(path: &Path, what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{} {what}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory_removed(path: &Path) -> bool {
        !path.exists()
    }

    fn populate(dir: &TempDir) {
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/c"), b"x").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_complete_socket_address_selects_the_temporary_root() {
        let short = Path::new("/s");
        let assigned = short.join("t");
        let socket = Path::new("run/daemon.sock");
        assert_eq!(socket_directory(&assigned, short, "test-1-0", socket).unwrap(), assigned.join("test-1-0"));
        // The directory itself fits. Adding the relative socket name takes it past
        // sun_path on both macOS and Linux. The kernel counts bytes, including UTF-8.
        let long = short.join("é".repeat(43));
        let dir = long.join("test-1-0");
        assert!(std::os::unix::net::SocketAddr::from_pathname(&dir).is_ok());
        assert!(std::os::unix::net::SocketAddr::from_pathname(dir.join(socket)).is_err());
        assert_eq!(socket_directory(&long, short, "test-1-0", socket).unwrap(), short.join("test-1-0"));
        let oversized = "x".repeat(120);
        for invalid in ["", "/outside", "../outside", oversized.as_str()] {
            assert_eq!(socket_directory(&assigned, short, "test-1-0", Path::new(invalid)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_in_the_assigned_temp_directory_is_removed_with_its_guard() {
        use std::os::unix::net::{SocketAddr, UnixListener};
        let dir = TempDir::for_test_socket("bz-socket-", "blaze.sock");
        let path = dir.join("blaze.sock");
        let assigned = base().join(dir.file_name().unwrap()).join("blaze.sock");
        if SocketAddr::from_pathname(&assigned).is_ok() {
            assert_eq!(path, assigned);
        }
        let listener = UnixListener::bind(&path).unwrap();
        assert!(path.exists());
        drop(listener);
        drop(dir);
        assert!(directory_removed(path.parent().unwrap()));
    }

    /// The invariant: a `TempDir` is a new empty directory of its own, and is gone, with what
    /// it held, once dropped.
    #[test]
    fn a_dir_is_fresh_and_gone_once_dropped() {
        let first = TempDir::for_test("blaze-core-temp-");
        let second = TempDir::for_test("blaze-core-temp-");
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir());
        assert_eq!(std::fs::read_dir(first.path()).unwrap().count(), 0);
        populate(&first);
        let path = first.path().to_path_buf();
        drop(first);
        assert!(directory_removed(&path), "{} outlived its TempDir", path.display());
        assert!(second.path().is_dir());
    }

    #[test]
    fn the_oracle_catches_a_temp_directory_whose_drop_does_not_run() {
        let held = core::mem::ManuallyDrop::new(TempDir::for_test("blaze-core-temp-control-"));
        populate(&held);
        let path = held.path().to_path_buf();
        // The planted bug removes the destructor, so its files survive the supposed drop.
        assert!(!directory_removed(&path), "the oracle missed a retained directory");
        drop(core::mem::ManuallyDrop::into_inner(held));
        assert!(directory_removed(&path), "the control cleans up through the real destructor");
    }
}
