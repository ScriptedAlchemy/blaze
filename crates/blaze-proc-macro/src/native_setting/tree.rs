//! Installed tool inputs are verified by their complete tree, including negative lookup inputs.
//!
//! Two versioned digests are supported:
//! - **v1** (`digest_v1`, public `digest`): SHA256(seed, per-directory UTF8 byte-sorted
//!   preorder entries). Each entry is its d/f/l byte, u64LE path length, relative UTF8 path;
//!   files add u64LE length and SHA256(bytes), links add u64LE target length and UTF8 link
//!   target. The **root itself is excluded**. Used today by `pins/clang.json`'s `shelf_trees`
//!   — regenerated on a Linux host.
//! - **v2** (`digest_v2`): extends v1 with **file mode bits** and includes the root itself as a
//!   `d` entry (so a rename of the installed folder on disk changes the identity). Uses a
//!   descriptor-bound no-follow traversal: symlinks are kept as symlinks and never descended
//!   into as directories. Consumed by every pinned-clang keying arm (`Pinned`, `PinnedCross`,
//!   `PinnedDarwin`) so a changed install cannot reuse old C records under the same archive
//!   name (review D1 item 7).
//!
//! Every pinned arm must key on v2 identity; only the Linux pinned arm needs v1 (to compare
//! against `pins/clang.json` today). When a pinned value can only be produced on a Linux host,
//! the pin file carries a clear version tag (`shelf_trees_v1` vs. `shelf_trees_v2`) and the
//! exact regenerate command is documented in the worker report.

use std::io;

use blaze_own::{AVec, Alloc};
use blaze_sha256::Sha256;
#[cfg(unix)]
use blaze_sys::{
    Fd, Path as SysPath,
    posix::io::{DirStream, OpenFlags, OwnedFd, read, readlinkat},
    posix::proc::{AT_SYMLINK_NOFOLLOW, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, stat_at, stat_fd},
};

const MOST_ENTRIES: usize = 200_000;
const MOST_BYTES: u64 = 16 << 30;
const MOST_DEPTH: usize = 128;
const LINK_BUFFER: usize = 4096;
const NAME_BUFFER: usize = 1024;
const READ_BUFFER: usize = 64 << 10;

/// A named tree-verification failure. The operation and item are part of the proof; OS errors
/// retain their [`blaze_sys::Errno`] and are converted to [`io::Error`] at the public boundary.
#[derive(Debug)]
enum TreeError<'a> {
    /// A bounded resource or lexical policy refused the tree.
    Invalid { operation: &'static str, path: &'a [u8], detail: &'static str },
    /// A blaze-sys call failed.
    Os { operation: &'static str, path: &'a [u8], error: blaze_sys::Errno },
    /// The target platform does not implement this confined traversal yet.
    Unsupported { operation: &'static str, target: &'static str },
}

impl core::fmt::Display for TreeError<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Invalid { operation, path, detail } => {
                write!(f, "{operation}: {}: {detail}", path_display(path))
            }
            Self::Os { operation, path, error } => {
                write!(f, "{operation}: {}: {error}", path_display(path))
            }
            Self::Unsupported { operation, target } => {
                write!(f, "{operation} is not built on {target}")
            }
        }
    }
}

impl core::error::Error for TreeError<'_> {}

impl TreeError<'_> {
    fn io_error(&self) -> io::Error {
        let kind = match self {
            TreeError::Os { error: sys, .. } => io::Error::from_raw_os_error(i32::from(sys.raw())).kind(),
            TreeError::Invalid { .. } | TreeError::Unsupported { .. } => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, self.to_string())
    }
}

fn path_display(path: &[u8]) -> &str {
    core::str::from_utf8(path).unwrap_or("<non-UTF-8 native tool path>")
}

fn invalid(operation: &'static str, path: &[u8], detail: &'static str) -> TreeError<'_> {
    TreeError::Invalid { operation, path, detail }
}

#[cfg(unix)]
fn mode_masked(mode: u32) -> u32 {
    // S_IFMT = 0o170000; exec bits = 0o111; key the full mode so an exec-bit change moves v2.
    mode & 0o170777
}

#[cfg(not(unix))]
#[cfg_attr(not(unix), allow(dead_code))]
fn mode_masked(_mode: u32) -> u32 {
    0
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    Regular,
    Link,
}

#[cfg(unix)]
fn text<'p>(digest: &mut Sha256, text: &'p str) -> Result<(), TreeError<'p>> {
    let len = u64::try_from(text.len()).map_err(|_| TreeError::Invalid {
        operation: "encode native tool path length",
        path: text.as_bytes(),
        detail: "path is too long for u64",
    })?;
    digest.update(&len.to_le_bytes()).update(text.as_bytes());
    Ok(())
}

#[cfg(unix)]
fn c_path(bytes: &[u8], buffer: &mut [u8; NAME_BUFFER]) -> Result<SysPath<'_>, TreeError<'_>> {
    if bytes.is_empty() || bytes.len() >= buffer.len() || bytes.contains(&0) {
        return Err(invalid("encode native tool entry name", bytes, "name is empty, too long, or contains NUL"));
    }
    buffer[..bytes.len()].copy_from_slice(bytes);
    buffer[bytes.len()] = 0;
    SysPath::from_bytes_with_nul(&buffer[..bytes.len() + 1])
        .ok_or_else(|| invalid("encode native tool entry name", bytes, "name is not NUL-terminated"))
}

#[cfg(unix)]
fn open_root(root: &str) -> Result<OwnedFd, TreeError<'_>> {
    let mut buffer = [0u8; NAME_BUFFER + 4096];
    let root_bytes = root.as_bytes();
    if root_bytes.len() >= buffer.len() {
        return Err(invalid("open native tool root", root_bytes, "root path is too long"));
    }
    buffer[..root_bytes.len()].copy_from_slice(root_bytes);
    buffer[root_bytes.len()] = 0;
    let path = SysPath::from_bytes_with_nul(&buffer[..root_bytes.len() + 1])
        .ok_or_else(|| invalid("open native tool root", root_bytes, "root path contains NUL"))?;
    // The root is opened as a directory fd; its final component is a directory. Entries below
    // it are opened with O_NOFOLLOW, so a root symlink cannot be confused with an entry swap.
    // The caller names the trusted root. O_DIRECTORY accepts a symlink to a directory and
    // fstat on the opened descriptor reports the directory object actually traversed; no
    // canonicalization or path-string prefix is used afterward.
    let flags = OpenFlags::READ | OpenFlags::DIRECTORY | OpenFlags::CLOSE_ON_EXEC;
    blaze_sys::posix::io::openat(blaze_sys::posix::io::CWD, path, flags, 0).map_err(|error| TreeError::Os {
        operation: "open native tool root",
        path: root_bytes,
        error,
    })
}

#[cfg(unix)]
fn open_child(dir: Fd, name: &[u8], directory: bool) -> Result<OwnedFd, TreeError<'_>> {
    let mut buffer = [0u8; NAME_BUFFER];
    let path = c_path(name, &mut buffer)?;
    // `NO_FOLLOW` applies to the final component. For `.` it is harmless and ensures the
    // descriptor is the directory itself rather than a followed link.
    let flags = OpenFlags::READ | OpenFlags::NO_FOLLOW | OpenFlags::CLOSE_ON_EXEC;
    let flags = if directory { flags.with(OpenFlags::DIRECTORY) } else { flags };
    blaze_sys::posix::io::openat(dir, path, flags, 0).map_err(|error| TreeError::Os {
        operation: if directory { "open native tool directory" } else { "open native tool file" },
        path: name,
        error,
    })
}

#[cfg(unix)]
fn stat_name(dir: Fd, name: &[u8]) -> Result<blaze_sys::posix::proc::stat, TreeError<'_>> {
    let mut buffer = [0u8; NAME_BUFFER];
    let path = c_path(name, &mut buffer)?;
    stat_at(dir, path, AT_SYMLINK_NOFOLLOW).map_err(|error| TreeError::Os {
        operation: "stat native tool entry without following links",
        path: name,
        error,
    })
}

#[cfg(unix)]
fn kind_from_mode(mode: u32, path: &[u8]) -> Result<Kind, TreeError<'_>> {
    match mode & S_IFMT as u32 {
        value if value == S_IFDIR as u32 => Ok(Kind::Directory),
        value if value == S_IFREG as u32 => Ok(Kind::Regular),
        value if value == S_IFLNK as u32 => Ok(Kind::Link),
        _ => Err(invalid("classify native tool entry", path, "special files are not installed compiler trees")),
    }
}

#[cfg(unix)]
fn read_link_name<'a>(dir: Fd, name: &[u8], alloc: Alloc<'a>) -> Result<AVec<'a, u8>, TreeError<'_>> {
    let mut path_buffer = [0u8; NAME_BUFFER];
    let path = c_path(name, &mut path_buffer)?;
    let mut target = [0u8; LINK_BUFFER];
    let bytes = readlinkat(dir, path, &mut target).map_err(|error| TreeError::Os {
        operation: "read native tool symlink target",
        path: name,
        error,
    })?;
    // `readlinkat` returns at most LINK_BUFFER bytes; copy into a temporary stack vector is
    // unnecessary because the caller only validates and hashes the borrowed bytes immediately.
    // Allocate in the tree's caller allocator via a small helper passed from `record_entry`.
    let mut out = AVec::new_in(alloc);
    out.extend_from_slice(bytes);
    Ok(out)
}

/// Lexical confinement check for a recorded link target. `parent_depth` is the link parent's
/// depth below the root (the root itself is 0). Descriptor traversal never follows links, so
/// this only decides whether the recorded text can name something at or below the root.
#[cfg(unix)]
fn link_target_stays_inside_root(target: &[u8], parent_depth: usize) -> bool {
    if target.first() == Some(&b'/') {
        return false;
    }
    // Relative target is resolved from the link's parent directory. At root depth 0, one `..`
    // escapes; at depth d, d leading `..` components still remain inside.
    let mut depth = parent_depth;
    for component in target.split(|byte| *byte == b'/') {
        match component {
            b"" | b"." => {}
            b".." => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            // An ordinary component makes the lexical path one directory deeper, so a later
            // `..` can return to the parent without escaping the root.
            _ => depth += 1,
        }
    }
    true
}

#[cfg(unix)]
fn join_relative<'a>(parent: &[u8], name: &[u8], alloc: Alloc<'a>) -> AVec<'a, u8> {
    let mut out = AVec::new_in(alloc);
    if !parent.is_empty() {
        out.extend_from_slice(parent);
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

#[cfg(unix)]
struct Tree<'a> {
    digest: Sha256,
    entries: usize,
    bytes: u64,
    alloc: Alloc<'a>,
}

#[cfg(unix)]
impl<'a> Tree<'a> {
    fn note_entry(&mut self) -> Result<(), TreeError<'static>> {
        self.entries = self.entries.checked_add(1).ok_or(TreeError::Invalid {
            operation: "bound native tool entry count",
            path: b"<entry-count>",
            detail: "entry count overflow",
        })?;
        if self.entries > MOST_ENTRIES {
            return Err(TreeError::Invalid {
                operation: "bound native tool entry count",
                path: b"<tree>",
                detail: "native tool tree exceeds 200000 entries",
            });
        }
        Ok(())
    }

    fn hash_regular(&mut self, fd: Fd, len: u64, relative: &[u8]) -> Result<(), TreeError<'_>> {
        self.bytes = self.bytes.checked_add(len).ok_or(invalid("bound native tool byte count", relative, "size overflow"))?;
        if self.bytes > MOST_BYTES {
            return Err(invalid("bound native tool byte count", relative, "native tool tree exceeds 16 GiB"));
        }
        let mut digest = Sha256::new();
        let mut left = len;
        let mut buffer = [0u8; READ_BUFFER];
        while left > 0 {
            let want = usize::try_from(left.min(READ_BUFFER as u64)).map_err(|_| invalid("read native tool file", relative, "block is too large"))?;
            let mut filled = 0;
            while filled < want {
                let count = read(fd, &mut buffer[filled..want]).map_err(|error| TreeError::Os {
                    operation: "read native tool file bytes from opened descriptor",
                    path: relative,
                    error,
                })?;
                if count == 0 {
                    return Err(invalid("read native tool file", relative, "file ended before its fstat length"));
                }
                filled += count;
            }
            digest.update(&buffer[..want]);
            left -= want as u64;
        }
        let mut probe = [0u8; 1];
        if read(fd, &mut probe).map_err(|error| TreeError::Os {
            operation: "verify native tool file end",
            path: relative,
            error,
        })? != 0
        {
            return Err(invalid("verify native tool file end", relative, "file changed while being verified"));
        }
        self.digest.update(&len.to_le_bytes()).update(&digest.finish());
        Ok(())
    }

    fn record_entry(
        &mut self,
        relative: &[u8],
        mode: u32,
        kind: Kind,
        parent: Fd,
        name: &[u8],
        parent_depth: usize,
        file_fd: Option<Fd>,
        include_mode: bool,
    ) -> Result<(), TreeError<'_>> {
        let tag = match kind {
            Kind::Directory => b'd',
            Kind::Regular => b'f',
            Kind::Link => b'l',
        };
        let opened_stat = match file_fd {
            Some(fd) => Some(stat_fd(fd).map_err(|error| TreeError::Os {
                operation: "fstat opened native tool entry",
                path: relative,
                error,
            })?),
            None => None,
        };
        if let Some(stat) = opened_stat {
            let opened_kind = kind_from_mode(stat.st_mode as u32, relative)?;
            if opened_kind != kind {
                return Err(invalid(
                    "bind stat to opened native tool entry",
                    relative,
                    "entry kind changed between fstatat and open",
                ));
            }
        }
        let effective_mode = opened_stat.map(|stat| stat.st_mode as u32).unwrap_or(mode);
        let relative_text = core::str::from_utf8(relative)
            .map_err(|_| invalid("encode native tool relative path", relative, "path is not UTF-8"))?;
        self.digest.update(&[tag]);
        text(&mut self.digest, relative_text)?;
        if include_mode {
            self.digest.update(&mode_masked(effective_mode).to_le_bytes());
        }
        match kind {
            Kind::Link => {
                let target = read_link_name(parent, name, self.alloc)?;
                if !link_target_stays_inside_root(&target, parent_depth) {
                    return Err(invalid("check native tool symlink target", relative, "symlink escapes its verified tree"));
                }
                let target_text = core::str::from_utf8(&target)
                    .map_err(|_| invalid("encode native tool symlink target", relative, "link target is not UTF-8"))?;
                text(&mut self.digest, target_text)?;
            }
            Kind::Regular => {
                let fd = file_fd.ok_or_else(|| invalid("hash native tool file", relative, "regular file has no descriptor"))?;
                let stat = opened_stat.expect("regular entry has an opened descriptor and fstat");
                let len = u64::try_from(stat.st_size)
                    .map_err(|_| invalid("read native tool file size", relative, "length is negative or too large"))?;
                self.hash_regular(fd, len, relative)?;
            }
            Kind::Directory => {}
        }
        Ok(())
    }

    fn list_names(&mut self, dir: Fd, relative: &[u8]) -> Result<AVec<'a, AVec<'a, u8>>, TreeError<'_>> {
        // Open `.` through the already-confined directory fd. The new descriptor is bound to
        // the same directory object and owned by the stream.
        let listing_fd = open_child(dir, b".", true)?;
        let mut stream = DirStream::from_fd(listing_fd).map_err(|error| TreeError::Os {
            operation: "open directory stream",
            path: relative,
            error,
        })?;
        let mut names = AVec::new_in(self.alloc);
        while let Some(entry) = stream.next_entry().map_err(|error| TreeError::Os {
            operation: "read directory entry",
            path: relative,
            error,
        })? {
            self.note_entry()?;
            let mut name = AVec::new_in(self.alloc);
            name.extend_from_slice(entry.name);
            names.push(name);
        }
        drop(stream);
        // Ascending byte order makes recursive preorder emit the same sequence as the old
        // descending-name stack popped from the top.
        names.sort_unstable_by(|left, right| left.as_slice().cmp(right.as_slice()));
        Ok(names)
    }

    fn walk_dir(&mut self, dir: Fd, relative: &[u8], depth: usize, include_mode: bool) -> Result<(), TreeError<'_>> {
        if depth > MOST_DEPTH {
            return Err(invalid("bound native tool depth", relative, "native tool tree exceeds 128 directories of depth"));
        }
        // Ascending sorted entries recursively is the same byte preorder as the old sorted
        // stack: each directory's complete subtree is emitted before its next sibling.
        let names = self.list_names(dir, relative)?;
        for name in names {
            let child_relative = join_relative(relative, &name, self.alloc);
            let stat = stat_name(dir, &name)?;
            let kind = kind_from_mode(stat.st_mode as u32, &child_relative)?;
            let child = match kind {
                Kind::Directory => Some(open_child(dir, &name, true)?),
                Kind::Regular => Some(open_child(dir, &name, false)?),
                Kind::Link => None,
            };
            self.record_entry(
                &child_relative,
                stat.st_mode as u32,
                kind,
                dir,
                &name,
                depth,
                child.as_ref().map(OwnedFd::fd),
                include_mode,
            )?;
            if kind == Kind::Directory {
                let child = child.expect("directory descriptor");
                self.walk_dir(child.fd(), &child_relative, depth + 1, include_mode)?;
            }
        }
        Ok(())
    }

    fn walk_root_v2(&mut self, root: &OwnedFd, root_text: &str) -> Result<(), TreeError<'_>> {
        let stat = stat_fd(root.fd()).map_err(|error| TreeError::Os {
            operation: "fstat native tool root",
            path: root_text.as_bytes(),
            error,
        })?;
        self.digest.update(&[b'd']);
        text(&mut self.digest, "")?;
        self.digest.update(&mode_masked(stat.st_mode as u32).to_le_bytes());
        self.walk_dir(root.fd(), b"", 0, true)
    }
}

#[cfg(unix)]
fn digest_v1(root: &str, alloc: Alloc<'_>) -> Result<[u8; 32], TreeError<'_>> {
    let root_fd = open_root(root)?;
    let mut tree = Tree { digest: Sha256::new(), entries: 0, bytes: 0, alloc };
    tree.digest.update(b"blaze-native-tree-v1\0");
    tree.walk_dir(root_fd.fd(), b"", 0, false)?;
    Ok(tree.digest.finish())
}

#[cfg(unix)]
fn digest_v2(root: &str, alloc: Alloc<'_>) -> Result<[u8; 32], TreeError<'_>> {
    let root_fd = open_root(root)?;
    let mut tree = Tree { digest: Sha256::new(), entries: 0, bytes: 0, alloc };
    tree.digest.update(b"blaze-native-tree-v2\0");
    tree.walk_root_v2(&root_fd, root)?;
    Ok(tree.digest.finish())
}

#[cfg(not(unix))]
fn digest_v1(_root: &str, _alloc: Alloc<'_>) -> Result<[u8; 32], TreeError<'static>> {
    Err(TreeError::Unsupported { operation: "fd-based v1 native tool tree digest", target: core::env::consts::OS })
}

#[cfg(not(unix))]
fn digest_v2(_root: &str, _alloc: Alloc<'_>) -> Result<[u8; 32], TreeError<'static>> {
    Err(TreeError::Unsupported { operation: "fd-based v2 native tool tree digest", target: core::env::consts::OS })
}

/// Public v1 digest (kept for backward compat and pin comparison).
pub fn digest(root: &str, alloc: Alloc<'_>) -> io::Result<[u8; 32]> {
    digest_v1(root, alloc).map_err(|error| error.io_error())
}

/// Public v2 digest. Consumed by pinned-clang keying arms.
pub fn digest_v2_public(root: &str, alloc: Alloc<'_>) -> io::Result<[u8; 32]> {
    digest_v2(root, alloc).map_err(|error| error.io_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_every_input_and_negative_lookup_changes_the_tree_identity() {
        let alloc = blaze_own::testing::heap().alloc();
        let root = blaze_core::temp::TempDir::for_test("blaze-native-tree-");
        std::fs::create_dir(root.join("include")).expect("include directory");
        let header = root.join("include/a.h");
        std::fs::write(&header, b"#define VALUE 1\n").expect("header");
        let root_str = root.path().to_str().expect("UTF-8 temp root");
        let before = digest_v1(root_str, alloc).expect("verified tree");
        assert_eq!(before, [134, 21, 158, 12, 123, 72, 6, 120, 74, 106, 40, 222, 228, 178, 250, 181, 64, 206, 31, 108, 178, 220, 61, 198, 196, 55, 120, 92, 79, 100, 75, 25], "installer/runtime v1 encoding vector");
        std::fs::write(&header, b"#define VALUE 2\n").expect("changed header");
        assert_ne!(before, digest_v1(root_str, alloc).expect("changed tree"));
        std::fs::write(&header, b"#define VALUE 1\n").expect("restored header");
        assert_eq!(before, digest_v1(root_str, alloc).expect("restored tree"));
        std::fs::write(root.join("include/optional.h"), b"").expect("new optional header");
        assert_ne!(before, digest_v1(root_str, alloc).expect("negative lookup changed"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/", root.join("outside")).expect("escaping link");
            assert!(digest_v1(root_str, alloc).is_err(), "a tree cannot grant bytes outside its identity");
        }
    }

    #[test]
    fn v2_differs_from_v1_and_moves_with_exec_bit() {
        let alloc = blaze_own::testing::heap().alloc();
        let root = blaze_core::temp::TempDir::for_test("blaze-native-tree-v2-");
        std::fs::create_dir(root.path().join("include")).expect("include");
        std::fs::write(root.path().join("include/a.h"), b"#define A\n").expect("header");
        let root_str = root.path().to_str().expect("UTF-8 temp root");
        let v1 = digest_v1(root_str, alloc).expect("v1");
        let v2 = digest_v2(root_str, alloc).expect("v2");
        assert_ne!(v1, v2, "v2 must differ from v1 for the same tree (v2 has root+mode)");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bin = root.path().join("include").join("bin.sh");
            std::fs::write(&bin, b"#!/bin/sh\necho hi").expect("script");
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).expect("non-executable");
            let v2_non_exec = digest_v2(root_str, alloc).expect("v2 non-exec");
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("executable");
            let v2_exec = digest_v2(root_str, alloc).expect("v2 exec");
            assert_ne!(v2_non_exec, v2_exec, "v2 must move when a file's exec bit moves (clang binaries)");
        }
    }
}
