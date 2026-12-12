//! Rule-74 proof and exact-byte staging for native build-script executables.
//!
//! A [`VerifiedExecutable`] can only be minted by [`VerifiedExecutable::verify`], which hashes
//! the bytes the caller read from the selected module and compares that digest to the `Selected`
//! proof. Executors receive this proof rather than a bare store path, then stage the same bytes
//! into a kernel-sealed memfd (Linux) or a private owner-only copy (macOS). Nothing here reopens
//! the mutable store path as an execution source.

#![blaze::host_glue]

use std::{
    fs::{self, OpenOptions},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

/// Builds a proof for a test fixture's exact bytes and digest. This is the one test-only
/// constructor used by unit and integration tests; production code uses
/// [`VerifiedExecutable::verify`] with a `Selected` proof.
#[doc(hidden)]
pub fn test_proof_for_file(path: &Path) -> VerifiedExecutable {
    let bytes = fs::read(path).expect("read test executable bytes");
    let digest = crate::module::sha256_hex(&bytes);
    VerifiedExecutable::verify(bytes, &digest, path.display().to_string())
        .expect("test executable digest")
}

static NEXT_PRIVATE_EXEC_SEQ: AtomicU64 = AtomicU64::new(0);

/// The SHA-256 digest proving the exact executable bytes, as lowercase hex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutableDigest(String);

impl ExecutableDigest {
    /// A fixed 16-character hex prefix used only for unique private staging names.
    pub fn prefix16(&self) -> &str {
        &self.0[..16]
    }

    /// Builds the proof's digest view from the selected proof text after checking its spelling.
    pub fn from_selected(expected: &str) -> Result<Self, VerifiedExecError> {
        let valid = expected.len() == 64
            && expected.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if valid {
            let mut bytes = [0u8; 32];
            for (out, at) in bytes.iter_mut().zip((0..64).step_by(2)) {
                *out = u8::from_str_radix(&expected[at..at + 2], 16)
                    .expect("validated lowercase hex digest");
            }
            Ok(Self(expected.to_owned()))
        } else {
            Err(VerifiedExecError::DigestProof {
                expected: expected.to_owned(),
                actual: String::new(),
            })
        }
    }

    /// The authenticated lowercase hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A Rule-74 proof that `bytes` are exactly the executable authenticated by `digest`.
///
/// The constructor is the only mint path. The bytes are reference-counted so child and in-process
/// routes can borrow the same verified snapshot without copying a potentially large executable.
#[derive(Clone, Debug)]
pub struct VerifiedExecutable {
    bytes: Arc<Vec<u8>>,
    digest: ExecutableDigest,
    source_label: String,
}

impl VerifiedExecutable {
    /// Hashes `bytes` and mints the proof only when they match the selected digest.
    pub fn verify(
        bytes: Vec<u8>,
        expected_digest: &str,
        source_label: impl Into<String>,
    ) -> Result<Self, VerifiedExecError> {
        let digest = ExecutableDigest::from_selected(expected_digest)?;
        let actual = crate::module::sha256_hex(&bytes);
        if actual != digest.as_str() {
            return Err(VerifiedExecError::DigestMismatch {
                source: source_label.into(),
                expected: digest.0,
                actual,
            });
        }
        Ok(Self { bytes: Arc::new(bytes), digest, source_label: source_label.into() })
    }

    /// The exact verified bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The authenticated digest.
    pub fn digest(&self) -> &ExecutableDigest {
        &self.digest
    }

    /// A stable label naming the selected source for typed errors.
    pub fn source_label(&self) -> &str {
        &self.source_label
    }
}

/// A platform-private execution artifact containing exactly the verified bytes.
///
/// On Linux this owns a sealed anonymous memfd. On macOS it owns a private `0700` directory and
/// `0500` regular file; the file path is the only path passed to the sandboxed `execve`.
#[derive(Debug)]
pub struct StagedExecutable {
    kind: StagedKind,
}

/// A private, owner-only file containing exactly the verified bytes.
///
/// Used for macOS child execution (which has no `fexecve`) and for Unix `dlopen` routes. The
/// leaf is created with `O_EXCL|O_NOFOLLOW`, re-opened with `O_NOFOLLOW`, re-hashed, then made
/// read-only/executable. Dropping the handle removes both the leaf and its private directory.
#[derive(Debug)]
pub struct StagedPrivateFile {
    dir: PathBuf,
    path: PathBuf,
}

impl StagedPrivateFile {
    /// Writes the verified file beneath `base` in a fresh `0700` leaf directory.
    pub fn stage_in_directory(verified: &VerifiedExecutable, base: &Path, file_name: &str) -> Result<Self, VerifiedExecError> {
        let nonce = NEXT_PRIVATE_EXEC_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!(
            "blaze-verified-{}-{}-{nonce}",
            std::process::id(),
            verified.digest().prefix16()
        ));
        fs::create_dir_all(base).map_err(|error| VerifiedExecError::Io {
            op: "create private verified base directory",
            path: base.display().to_string(),
            error,
        })?;
        fs::create_dir(&dir).map_err(|error| VerifiedExecError::Io {
            op: "create private verified directory",
            path: dir.display().to_string(),
            error,
        })?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|error| VerifiedExecError::Io {
            op: "chmod private verified directory",
            path: dir.display().to_string(),
            error,
        })?;

        let path = dir.join(file_name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        #[cfg(unix)]
        options.custom_flags(o_no_follow());
        let mut file = options.open(&path).map_err(|error| VerifiedExecError::Io {
            op: "O_NOFOLLOW create private verified file",
            path: path.display().to_string(),
            error,
        })?;
        file.write_all(verified.bytes()).map_err(|error| VerifiedExecError::Io {
            op: "write verified bytes",
            path: path.display().to_string(),
            error,
        })?;
        file.sync_all().map_err(|error| VerifiedExecError::Io {
            op: "fsync verified file",
            path: path.display().to_string(),
            error,
        })?;
        drop(file);

        let mut read_options = OpenOptions::new();
        read_options.read(true);
        #[cfg(unix)]
        read_options.custom_flags(o_no_follow());
        let mut check = read_options.open(&path).map_err(|error| VerifiedExecError::Io {
            op: "O_NOFOLLOW reopen verified file",
            path: path.display().to_string(),
            error,
        })?;
        let mut actual = Vec::new();
        check.read_to_end(&mut actual).map_err(|error| VerifiedExecError::Io {
            op: "re-hash private verified file",
            path: path.display().to_string(),
            error,
        })?;
        if crate::module::sha256_hex(&actual) != verified.digest().as_str() {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_dir(&dir);
            return Err(VerifiedExecError::PrivateCopyMismatch { path: path.display().to_string() });
        }
        drop(check);
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).map_err(|error| VerifiedExecError::Io {
            op: "chmod verified file read-only executable",
            path: path.display().to_string(),
            error,
        })?;
        // Seatbelt and path matching use the canonical `/private/var/...` spelling on macOS;
        // canonicalizing the already O_NOFOLLOW-opened leaf does not reopen or trust a link.
        let path = fs::canonicalize(&path).map_err(|error| VerifiedExecError::Io {
            op: "canonicalize private verified file",
            path: path.display().to_string(),
            error,
        })?;
        Ok(Self { dir, path })
    }

    /// The exact private path the loader/executor should use.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagedPrivateFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.dir);
    }
}

#[derive(Debug)]
enum StagedKind {
    #[cfg(target_os = "linux")]
    Memfd(blaze_sys::linux::OwnedFd),
    #[cfg(target_os = "macos")]
    PrivateFile(StagedPrivateFile),
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Unsupported,
}

impl StagedExecutable {
    /// Stages verified bytes into a sealed Linux memfd without consulting a pathname.
    #[cfg(target_os = "linux")]
    pub fn stage_memfd(verified: &VerifiedExecutable) -> Result<Self, VerifiedExecError> {
        Self::stage_memfd_inner(verified)
    }

    /// The Linux descriptor bound to the sealed exact bytes.
    #[cfg(target_os = "linux")]
    pub fn exec_fd(&self) -> blaze_sys::Fd {
        match &self.kind {
            StagedKind::Memfd(exec) => exec.fd(),
            _ => unreachable!("Linux staging always returns a memfd"),
        }
    }

    /// The macOS private executable path.
    #[cfg(target_os = "macos")]
    pub fn path(&self) -> &Path {
        match &self.kind {
            StagedKind::PrivateFile(file) => file.path(),
        }
    }

    #[cfg(target_os = "linux")]
    fn stage_memfd_inner(verified: &VerifiedExecutable) -> Result<Self, VerifiedExecError> {
        use blaze_sys::posix::io::{MemfdFlags, Seals};

        let memfd_flags = match blaze_sys::posix::io::probe_memfd_exec()
            .map_err(|errno| VerifiedExecError::Os {
                op: "memfd_create (probe MFD_EXEC)",
                path: verified.source_label().to_owned(),
                errno,
            })?
        {
            blaze_sys::posix::io::MemfdExec::Supported => MemfdFlags::CLOSE_ON_EXEC
                .with(MemfdFlags::ALLOW_SEALING)
                .with(MemfdFlags::EXEC),
            blaze_sys::posix::io::MemfdExec::LegacyKernel => MemfdFlags::CLOSE_ON_EXEC
                .with(MemfdFlags::ALLOW_SEALING),
            blaze_sys::posix::io::MemfdExec::Denied(errno) => {
                return Err(VerifiedExecError::ExecMemfdDenied(errno));
            }
        };
        let fd = blaze_sys::posix::io::memfd_create(
            blaze_sys::Path::new(c"blaze-verified-build-script"),
            memfd_flags,
        )
        .map_err(|errno| VerifiedExecError::Os {
            op: "memfd_create",
            path: verified.source_label().to_owned(),
            errno,
        })?;
        let bytes = verified.bytes();
        let mut written = 0usize;
        while written < bytes.len() {
            let n = blaze_sys::linux::write(fd.fd(), &bytes[written..]).map_err(|errno| VerifiedExecError::Os {
                op: "write verified bytes to memfd",
                path: verified.source_label().to_owned(),
                errno,
            })?;
            if n == 0 {
                return Err(VerifiedExecError::ShortWrite {
                    op: "write verified bytes to memfd",
                    written,
                    total: bytes.len(),
                });
            }
            written += n;
        }
        let seals = Seals::WRITE
            .with(Seals::GROW)
            .with(Seals::SHRINK)
            .with(Seals::SEAL);
        blaze_sys::posix::io::add_seals(fd.fd(), seals).map_err(|errno| VerifiedExecError::Os {
            op: "fcntl(F_ADD_SEALS)",
            path: verified.source_label().to_owned(),
            errno,
        })?;
        Ok(Self { kind: StagedKind::Memfd(fd) })
    }

    /// Stages a macOS private copy beneath an explicit run scratch directory.
    #[cfg(target_os = "macos")]
    pub fn stage_in_directory(
        verified: &VerifiedExecutable,
        directory: &Path,
        file_name: &str,
    ) -> Result<Self, VerifiedExecError> {
        StagedPrivateFile::stage_in_directory(verified, directory, file_name)
            .map(|file| Self { kind: StagedKind::PrivateFile(file) })
    }
}

#[cfg(unix)]
fn o_no_follow() -> i32 {
    // macOS and Linux both define O_NOFOLLOW as 0x0100; this crate already builds host glue
    // against std's Unix flags, but keeping the local constant avoids a new libc dependency.
    0x0100
}

impl Drop for StagedExecutable {
    fn drop(&mut self) {
        // StagedPrivateFile performs the recursive cleanup for its private directory.
    }
}

/// Failures in proof verification or exact-byte staging. Every variant names the operation and
/// artifact; callers never fall back to path execution.
#[derive(Debug)]
pub enum VerifiedExecError {
    DigestProof { expected: String, actual: String },
    DigestMismatch { source: String, expected: String, actual: String },
    PrivateCopyMismatch { path: String },
    Io { op: &'static str, path: String, error: std::io::Error },
    Os { op: &'static str, path: String, errno: blaze_sys::Errno },
    ShortWrite { op: &'static str, written: usize, total: usize },
    ExecMemfdDenied(blaze_sys::Errno),
    Hermetic { path: String, why: String },
    UnsupportedPlatform,
}

impl core::fmt::Display for VerifiedExecError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::DigestProof { expected, actual } => write!(
                f,
                "verified executable digest proof is invalid: expected {expected}, got {actual}"
            ),
            Self::DigestMismatch { source, expected, actual } => write!(
                f,
                "{source}: verified executable bytes digest {actual} do not match Selected proof {expected}; refusing execution"
            ),
            Self::PrivateCopyMismatch { path } => {
                write!(f, "{path}: private verified copy changed between write and re-hash; refusing execution")
            }
            Self::Io { op, path, error } => write!(f, "{op} for {path} failed: {error}"),
            Self::Os { op, path, errno } => write!(f, "{op} for {path} failed with errno {} ({errno:?})", errno.raw()),
            Self::ShortWrite { op, written, total } => {
                write!(f, "{op}: short write {written}/{total} bytes")
            }
            Self::ExecMemfdDenied(errno) => write!(
                f,
                "kernel/namespace forbids executable memfd (vm.memfd_noexec=2 or seccomp, errno {})",
                errno.raw()
            ),
            Self::Hermetic { path, why } => write!(f, "{path}: sealed verified execution failed: {why}"),
            Self::UnsupportedPlatform => f.write_str("verified executable staging is supported on Linux and macOS only"),
        }
    }
}

impl core::error::Error for VerifiedExecError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_refuses_bytes_whose_digest_mismatches_the_proof() {
        let bytes = b"exact verified executable bytes".to_vec();
        let good = crate::module::sha256_hex(&bytes);
        let mut bad = good.clone();
        bad.replace_range(..1, if good.as_bytes()[0] == b'0' { "1" } else { "0" });

        assert!(VerifiedExecutable::verify(bytes.clone(), &good, "script.bin").is_ok());
        let err = VerifiedExecutable::verify(bytes, &bad, "script.bin").expect_err("mismatch must refuse");
        match err {
            VerifiedExecError::DigestMismatch { source, expected, actual } => {
                assert_eq!(source, "script.bin");
                assert_eq!(expected, bad);
                assert_eq!(actual, good);
            }
            other => panic!("expected DigestMismatch, got {other:?}"),
        }
    }

    #[test]
    fn tampering_the_store_file_after_verification_does_not_change_staged_bytes() {
        let directory = std::env::temp_dir().join(format!(
            "blaze-verified-test-{}-{}",
            std::process::id(),
            NEXT_PRIVATE_EXEC_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("test dir");
        let store = directory.join("script.bin");
        let original = b"#!/bin/sh\nprintf 'verified-original'\n";
        std::fs::write(&store, original).expect("write store");
        let bytes = std::fs::read(&store).expect("read store");
        let digest = crate::module::sha256_hex(&bytes);
        let verified = VerifiedExecutable::verify(bytes, &digest, store.display().to_string()).expect("proof");

        // Attacker replaces/mutates the mutable store path after the proof exists.
        std::fs::write(&store, b"#!/bin/sh\nprintf 'tampered'\n").expect("tamper in place");
        let replacement = directory.join("replacement.bin");
        std::fs::write(&replacement, b"#!/bin/sh\nprintf 'replacement'\n").expect("replacement");
        std::fs::rename(&replacement, &store).expect("atomic replacement");

        let staged = StagedPrivateFile::stage_in_directory(&verified, &directory, "verified-copy").expect("stage");
        let staged_bytes = std::fs::read(staged.path()).expect("read staged copy");
        assert_eq!(staged_bytes, original);
        assert_ne!(std::fs::read(&store).expect("store changed"), original);

        #[cfg(unix)]
        {
            let output = std::process::Command::new(staged.path())
                .output()
                .expect("execute private verified copy");
            assert!(output.status.success(), "private verified copy must run");
            assert_eq!(output.stdout, b"verified-original");
        }

        #[cfg(target_os = "linux")]
        {
            let memfd = StagedExecutable::stage_memfd(&verified).expect("seal memfd");
            let fd = memfd.exec_fd();
            let mut seen = Vec::with_capacity(original.len());
            let mut offset = 0u64;
            let mut buf = [0u8; 64];
            while offset < original.len() as u64 {
                let n = blaze_sys::linux::pread(fd, &mut buf, offset).expect("pread sealed memfd");
                assert!(n > 0, "sealed memfd must contain all verified bytes");
                seen.extend_from_slice(&buf[..n]);
                offset += n as u64;
            }
            assert_eq!(seen, original);

            let proc_fd = format!("/proc/self/fd/{}", fd.raw());
            let output = std::process::Command::new(proc_fd)
                .output()
                .expect("execute sealed memfd through /proc/self/fd");
            assert!(output.status.success(), "sealed memfd must run");
            assert_eq!(output.stdout, b"verified-original");
        }

        let _ = std::fs::remove_dir_all(&directory);
    }
}

impl VerifiedExecError {
    /// The artifact/path named by this failure, when one is available.
    pub fn path(&self) -> &str {
        match self {
            Self::DigestProof { expected, .. } => expected.as_str(),
            Self::DigestMismatch { source, .. } => source.as_str(),
            Self::PrivateCopyMismatch { path } => path.as_str(),
            Self::Io { path, .. } | Self::Os { path, .. } => path.as_str(),
            Self::ShortWrite { .. } | Self::ExecMemfdDenied(_) => "verified-executable",
            Self::Hermetic { path, .. } => path.as_str(),
            Self::UnsupportedPlatform => "verified-executable",
        }
    }
}
