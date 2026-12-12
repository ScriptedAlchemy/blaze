//! Descriptor-bound directory enumeration.
//!
//! Linux uses `getdents64` directly. macOS uses libSystem's `fdopendir`/`readdir` through the
//! cold symbol table because Apple has no stable raw syscall ABI. The directory descriptor is
//! owned by the returned stream and closed by [`DirStream`]'s `Drop`.

#[cfg(target_os = "macos")]
use core::ffi::c_void;

use crate::{Errno, Fd};

/// The kind of a directory entry as returned by the kernel/libSystem.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirEntryKind {
    /// `DT_UNKNOWN`: the filesystem did not report a kind.
    Unknown,
    /// `DT_DIR`.
    Directory,
    /// `DT_REG`.
    Regular,
    /// `DT_LNK`.
    Symlink,
    /// Another `DT_*` kind.
    Other(u8),
}

/// One directory entry whose name is borrowed from the stream's internal storage.
#[derive(Clone, Copy, Debug)]
pub struct DirEntry<'a> {
    /// The entry's name without its NUL terminator.
    pub name: &'a [u8],
    /// The kind the directory entry reported; callers may still `fstat`/`fstatat`.
    pub kind: DirEntryKind,
}

/// An open directory stream bound to one descriptor.
pub struct DirStream {
    #[cfg(target_os = "linux")]
    fd: crate::linux::OwnedFd,
    #[cfg(target_os = "linux")]
    buffer: [u8; 8192],
    #[cfg(target_os = "linux")]
    len: usize,
    #[cfg(target_os = "linux")]
    pos: usize,
    #[cfg(target_os = "macos")]
    dir: *mut c_void,
    #[cfg(target_os = "macos")]
    name: [u8; 1024],
}

/// The 64-bit macOS `struct dirent` layout (`<dirent.h>`): d_ino@0, d_seekoff@8,
/// d_reclen@16, d_namlen@18, d_type@20, d_name@21.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosDirent {
    d_ino: u64,
    d_seekoff: u64,
    d_reclen: u16,
    d_namlen: u16,
    d_type: u8,
    d_name: [u8; 1024],
}

#[cfg(target_os = "macos")]
const _: () = {
    assert!(core::mem::offset_of!(MacosDirent, d_ino) == 0);
    assert!(core::mem::offset_of!(MacosDirent, d_seekoff) == 8);
    assert!(core::mem::offset_of!(MacosDirent, d_reclen) == 16);
    assert!(core::mem::offset_of!(MacosDirent, d_namlen) == 18);
    assert!(core::mem::offset_of!(MacosDirent, d_type) == 20);
    assert!(core::mem::offset_of!(MacosDirent, d_name) == 21);
};

impl DirStream {
    /// Opens an existing directory descriptor for enumeration. The descriptor is owned by the
    /// returned stream and closed when it drops.
    #[cfg(target_os = "linux")]
    pub fn from_fd(fd: crate::linux::OwnedFd) -> Result<Self, Errno> {
        Ok(Self { fd, buffer: [0; 8192], len: 0, pos: 0 })
    }

    /// Opens an existing directory descriptor through `fdopendir`. On success `fdopendir` owns
    /// the descriptor; [`closedir`] closes it. On failure the descriptor stays owned by `fd`.
    #[cfg(target_os = "macos")]
    pub fn from_fd(fd: crate::posix::io::OwnedFd) -> Result<Self, Errno> {
        let raw = fd.into_raw();
        // SAFETY: `raw` is an open directory descriptor; `fdopendir` reads only the number and
        // takes ownership only when it returns a non-null `DIR *`.
        let dir = unsafe { crate::macos::cold::fdopendir(raw) };
        if dir.is_null() {
            // `fdopendir` failed and did not take ownership; the raw fd must be closed by us.
            // Reconstruct an owner and drop it; the drop closes the descriptor.
            // SAFETY: `raw` is still open and nothing else owns it after `into_raw`.
            let _ = unsafe { crate::posix::io::OwnedFd::from_raw(raw) };
            return Err(crate::posix::signal::errno());
        }
        // `fdopendir` succeeded and now owns `raw`; `into_raw` already forgot the Rust owner.
        Ok(Self { dir, name: [0; 1024] })
    }

    /// The bound descriptor.
    #[cfg(target_os = "linux")]
    pub fn fd(&self) -> Fd {
        self.fd.fd()
    }

    /// The bound descriptor.
    #[cfg(target_os = "macos")]
    pub fn fd(&self) -> Result<Fd, Errno> {
        // SAFETY: `dir` is the live `DIR *` this stream owns.
        let raw = unsafe { crate::macos::cold::dirfd(self.dir) };
        if raw < 0 {
            return Err(crate::posix::signal::errno());
        }
        Ok(Fd::new(raw))
    }

    /// Returns the next non-`.`/`..` entry, or `None` at end of directory.
    #[cfg(target_os = "linux")]
    pub fn next_entry(&mut self) -> Result<Option<DirEntry<'_>>, Errno> {
        loop {
            if self.pos >= self.len {
                let filled = crate::linux::getdents64(self.fd.fd(), &mut self.buffer)?;
                self.len = filled.len();
                self.pos = 0;
                if self.len == 0 {
                    return Ok(None);
                }
            }
            let record = self
                .buffer
                .get(self.pos..self.len)
                .and_then(|rest| parse_linux_dirent(rest))
                .ok_or(Errno::Inval)?;
            self.pos += record.reclen;
            if record.name == b"." || record.name == b".." {
                continue;
            }
            return Ok(Some(DirEntry { name: record.name, kind: record.kind }));
        }
    }

    /// Returns the next non-`.`/`..` entry, or `None` at end of directory.
    #[cfg(target_os = "macos")]
    pub fn next_entry(&mut self) -> Result<Option<DirEntry<'_>>, Errno> {
        loop {
            // `readdir` does not promise to clear errno at end-of-directory; reset it so a
            // stale error from an earlier call cannot turn a clean NULL into a false failure.
            #[cfg(target_os = "macos")]
            crate::posix::signal::set_errno(Errno::from_raw(0));
            // SAFETY: `dir` is a live `DIR *` owned by this stream; `readdir` returns a pointer
            // valid until the next call, and we copy the name into `self.name`.
            let raw = unsafe { crate::macos::cold::readdir(self.dir) };
            if raw.is_null() {
                let error = crate::posix::signal::errno();
                if error.raw() == 0 {
                    return Ok(None);
                }
                return Err(error);
            }
            // SAFETY: `readdir` returned a pointer to a live libSystem `struct dirent` for this
            // stream; the repr(C) layout is asserted above and the name stays valid until the
            // next `readdir` call, which is why it is copied into `self.name`.
            let entry = unsafe { &*raw.cast::<MacosDirent>() };
            let name_len = entry.d_namlen as usize;
            let kind = DirEntryKind::from(entry.d_type);
            let name_ptr = entry.d_name.as_ptr();
            if name_len > self.name.len() {
                return Err(Errno::NameTooLong);
            }
            // SAFETY: `readdir` gives a NUL-terminated name with `d_namlen` valid bytes and
            // `self.name` has room for the copy.
            unsafe {
                core::ptr::copy_nonoverlapping(name_ptr, self.name.as_mut_ptr(), name_len);
            }
            if self.name[..name_len] == *b"." || self.name[..name_len] == *b".." {
                continue;
            }
            return Ok(Some(DirEntry { name: &self.name[..name_len], kind }));
        }
    }
}

impl Drop for DirStream {
    #[cfg(target_os = "linux")]
    fn drop(&mut self) {
        // `OwnedFd` closes the descriptor.
    }

    #[cfg(target_os = "macos")]
    fn drop(&mut self) {
        if !self.dir.is_null() {
            // SAFETY: `dir` is the live `DIR *` this stream owns; `closedir` closes its fd.
            unsafe { _ = crate::macos::cold::closedir(self.dir) };
        }
    }
}

#[cfg(target_os = "linux")]
struct ParsedLinuxEntry<'a> {
    reclen: usize,
    name: &'a [u8],
    kind: DirEntryKind,
}

#[cfg(target_os = "linux")]
fn parse_linux_dirent(bytes: &[u8]) -> Option<ParsedLinuxEntry<'_>> {
    let reclen = u16::from_ne_bytes(*bytes.get(16..18)?.first_chunk::<2>()?) as usize;
    if reclen < 19 || reclen > bytes.len() {
        return None;
    }
    let kind = DirEntryKind::from(*bytes.get(18)?);
    let body = bytes.get(19..reclen)?;
    let nul = body.iter().position(|&byte| byte == 0)?;
    Some(ParsedLinuxEntry { reclen, name: body.get(..nul)?, kind })
}

#[cfg(target_os = "linux")]
impl From<crate::linux::EntryKind> for DirEntryKind {
    fn from(kind: crate::linux::EntryKind) -> Self {
        match kind {
            crate::linux::EntryKind::Unknown => Self::Unknown,
            crate::linux::EntryKind::Dir => Self::Directory,
            crate::linux::EntryKind::Regular => Self::Regular,
            crate::linux::EntryKind::Link => Self::Symlink,
            crate::linux::EntryKind::Other(value) => Self::Other(value),
        }
    }
}

impl From<u8> for DirEntryKind {
    fn from(kind: u8) -> Self {
        match kind {
            0 => Self::Unknown,
            1 => Self::Other(1),
            2 => Self::Other(2),
            4 => Self::Directory,
            8 => Self::Regular,
            10 => Self::Symlink,
            other => Self::Other(other),
        }
    }
}
