//! The running image's linker id, read in place from its mapped header: Mach-O's `LC_UUID` on
//! macOS, the GNU build-id note on Linux. No file is opened and nothing is hashed: the linker
//! wrote the id from the image's content, and the loader mapped it with the image.
//!
//! - macOS: `_dyld_get_image_header(0)` (mach-o/dyld.h; public dyld API, Darwin-only, rule 45):
//!   image 0 is the main executable, its header and load commands mapped for the process's
//!   life. Chosen over reading the binary's file: no open, no path, the image actually running.
//! - Linux: `dl_iterate_phdr` (glibc, link.h): its first callback is the main program, whose
//!   `PT_NOTE` segments are mapped with it. A binary linked without `--build-id` has none.

use crate::host::BuildId;

/// A little-endian-or-native `u32` at `at`, when `bytes` holds one there.
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_ne_bytes([word[0], word[1], word[2], word[3]]))
}

/// The id in a run of Mach-O load commands: `LC_UUID`'s 16 bytes.
fn uuid_in(commands: &[u8], ncmds: u32) -> Option<BuildId> {
    const LC_UUID: u32 = 0x1b;
    let mut at = 0usize;
    for _ in 0..ncmds {
        let cmd = u32_at(commands, at)?;
        let size = u32_at(commands, at.checked_add(4)?)? as usize;
        if cmd == LC_UUID {
            // `struct uuid_command`: cmd, cmdsize, then uuid[16].
            return BuildId::of(commands.get(at.checked_add(8)?..at.checked_add(24)?)?);
        }
        if size == 0 {
            return None;
        }
        at = at.checked_add(size)?;
    }
    None
}

/// The id in a run of ELF notes: `NT_GNU_BUILD_ID`'s descriptor, named `GNU`.
fn note_in(notes: &[u8]) -> Option<BuildId> {
    const NT_GNU_BUILD_ID: u32 = 3;
    let mut at = 0usize;
    while let (Some(namesz), Some(descsz), Some(kind)) = (u32_at(notes, at), u32_at(notes, at + 4), u32_at(notes, at + 8)) {
        let name = at.checked_add(12)?;
        let desc = name.checked_add((namesz as usize).next_multiple_of(4))?;
        if kind == NT_GNU_BUILD_ID && notes.get(name..name.checked_add(namesz as usize)?) == Some(b"GNU\0".as_slice()) {
            return BuildId::of(notes.get(desc..desc.checked_add(descsz as usize)?)?);
        }
        at = desc.checked_add((descsz as usize).next_multiple_of(4))?;
    }
    None
}

/// A little-endian `u16` at `at`, when `bytes` holds one there.
fn le_u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let word = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([word[0], word[1]]))
}

/// A little-endian `u64` at `at`, when `bytes` holds one there, as an offset or a length.
fn le_usize_at(bytes: &[u8], at: usize) -> Option<usize> {
    let word = bytes.get(at..at.checked_add(8)?)?;
    usize::try_from(u64::from_le_bytes([word[0], word[1], word[2], word[3], word[4], word[5], word[6], word[7]])).ok()
}

/// The linker id of ANOTHER program, from the first bytes of its file (the roster reads 64 KiB,
/// blaze-cli roster.rs): the format chosen by its magic, then the same readers as the running
/// image's. A 64-bit little-endian Mach-O (`MH_MAGIC_64`) gives its `LC_UUID`; a 64-bit
/// little-endian ELF gives the `NT_GNU_BUILD_ID` note of its first `PT_NOTE` segment that holds
/// one. Everything else is `None`, by form: a universal (fat) Mach-O, a 32-bit or big-endian
/// image, a script, an id lying past `file`'s end. The two readers take the host's byte order,
/// so a big-endian host reads no id at all.
///
/// TO VERIFY BY A TEST (`own_file_carries_the_running_image_id`): the linkers blaze is built
/// with put the load commands (Mach-O) and the build-id note (ELF, `.note.gnu.build-id`, in the
/// first page) inside a file's first 64 KiB.
#[blaze::nonblocking]
pub fn build_id_in(file: &[u8]) -> Option<BuildId> {
    const MH_MAGIC_64: [u8; 4] = 0xfeed_facf_u32.to_le_bytes();
    const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
    /// `struct mach_header_64`'s size: the load commands follow it.
    const MACH_HEADER_64: usize = 32;
    /// `Elf64_Phdr`'s size.
    const ELF64_PHDR: usize = 56;
    const PT_NOTE: u32 = 4;
    if cfg!(target_endian = "big") {
        return None;
    }
    let magic = file.get(..4)?;
    if magic == MH_MAGIC_64 {
        let ncmds = u32_at(file, 16)?;
        let sizeofcmds = u32_at(file, 20)? as usize;
        let commands = file.get(MACH_HEADER_64..MACH_HEADER_64.checked_add(sizeofcmds)?)?;
        return uuid_in(commands, ncmds);
    }
    if magic != ELF_MAGIC {
        return None;
    }
    // e_ident: EI_CLASS 2 (64-bit), EI_DATA 1 (little-endian).
    if file.get(4..6)? != [2, 1] {
        return None;
    }
    let phoff = le_usize_at(file, 0x20)?;
    let phentsize = usize::from(le_u16_at(file, 0x36)?);
    let phnum = usize::from(le_u16_at(file, 0x38)?);
    if phentsize < ELF64_PHDR {
        return None;
    }
    for index in 0..phnum {
        let header = phoff.checked_add(index.checked_mul(phentsize)?)?;
        if u32_at(file, header)? != PT_NOTE {
            continue;
        }
        let offset = le_usize_at(file, header.checked_add(8)?)?;
        let size = le_usize_at(file, header.checked_add(32)?)?;
        let Some(notes) = file.get(offset..offset.checked_add(size)?) else { continue };
        if let Some(id) = note_in(notes) {
            return Some(id);
        }
    }
    None
}

/// The running program's own file, as the kernel names it, written into `out`: its length,
/// or `None` when the host cannot say or `out` is too short. macOS: `proc_pidpath`
/// (libproc.h; the kernel's executable vnode, independent of the launch symlink). Linux:
/// `readlink("/proc/self/exe")` (a file replaced since the start reads with " (deleted)"
/// appended: the roster then finds no file there, which is the truth).
#[cfg(target_os = "macos")]
pub(crate) fn exe_path(out: &mut [u8]) -> Option<usize> {
    use core::ffi::{c_int, c_void};
    unsafe extern "C" {
        fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }
    // libproc's PROC_PIDPATHINFO_MAXSIZE is 4 * MAXPATHLEN (sys/proc_info.h).
    // XNU's proc_pidpathinfo_internal reads p_textvp and vn_getpath_fsenter: it names the
    // loaded image even if an installer has already switched the symlink used by exec.
    // realpath(_NSGetExecutablePath(...)) would instead follow the new release in that race.
    const PATH_BYTES: usize = 4096;
    let mut path = [0u8; PATH_BYTES];
    let pid = c_int::try_from(crate::rt::process_id()).ok()?;
    // SAFETY: `path` holds the maximum writable buffer libproc accepts. The call reads only
    // this process's identity and writes a NUL-terminated path, returning its non-NUL length
    // or zero on refusal; it retains no pointer. The symbol's availability is tested below.
    let written = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), PATH_BYTES as u32) };
    let written = usize::try_from(written).ok()?;
    if written == 0 || path.get(written) != Some(&0) {
        return None;
    }
    out.get_mut(..written)?.copy_from_slice(path.get(..written)?);
    Some(written)
}

#[cfg(target_os = "linux")]
pub(crate) fn exe_path(out: &mut [u8]) -> Option<usize> {
    use core::ffi::c_char;
    unsafe extern "C" {
        fn readlink(path: *const c_char, buf: *mut c_char, len: usize) -> isize;
    }
    // SAFETY: the path is a NUL-terminated literal; `out` is writable for `out.len()` bytes and
    // readlink writes at most that many (no NUL), returning the count or -1.
    let written = unsafe { readlink(c"/proc/self/exe".as_ptr(), out.as_mut_ptr().cast(), out.len()) };
    let written = usize::try_from(written).ok()?;
    // A full buffer may be a cut path: no answer rather than a wrong one.
    (written < out.len()).then_some(written)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn exe_path(_out: &mut [u8]) -> Option<usize> {
    None
}

#[cfg(target_os = "macos")]
pub(crate) fn build_id() -> Option<BuildId> {
    /// `struct mach_header_64` (mach-o/loader.h): its load commands follow it.
    #[repr(C)]
    struct MachHeader64 {
        magic: u32,
        cputype: i32,
        cpusubtype: i32,
        filetype: u32,
        ncmds: u32,
        sizeofcmds: u32,
        flags: u32,
        reserved: u32,
    }
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    unsafe extern "C" {
        fn _dyld_get_image_header(image_index: u32) -> *const MachHeader64;
    }
    // SAFETY: a dyld call with no preconditions; index 0 names the main executable.
    let header = unsafe { _dyld_get_image_header(0) };
    if header.is_null() {
        return None;
    }
    // SAFETY: dyld returned the main image's mapped header, aligned and live for the process.
    let head = unsafe { &*header };
    if head.magic != MH_MAGIC_64 {
        return None;
    }
    let start = header.cast::<u8>().wrapping_add(size_of::<MachHeader64>());
    // SAFETY: the load commands follow the header in the same read-only mapping, `sizeofcmds`
    // bytes (mach-o/loader.h), live for the process.
    let commands = unsafe { core::slice::from_raw_parts(start, head.sizeofcmds as usize) };
    uuid_in(commands, head.ncmds)
}

#[cfg(target_os = "linux")]
pub(crate) fn build_id() -> Option<BuildId> {
    use core::ffi::{c_int, c_void};

    /// `struct dl_phdr_info` (link.h), its first four fields.
    #[repr(C)]
    struct DlPhdrInfo {
        dlpi_addr: usize,
        dlpi_name: *const u8,
        dlpi_phdr: *const Elf64Phdr,
        dlpi_phnum: u16,
    }
    /// `Elf64_Phdr` (elf.h).
    #[repr(C)]
    struct Elf64Phdr {
        p_type: u32,
        p_flags: u32,
        p_offset: u64,
        p_vaddr: u64,
        p_paddr: u64,
        p_filesz: u64,
        p_memsz: u64,
        p_align: u64,
    }
    const PT_NOTE: u32 = 4;
    unsafe extern "C" {
        fn dl_iterate_phdr(
            callback: unsafe extern "C" fn(info: *mut DlPhdrInfo, size: usize, data: *mut c_void) -> c_int,
            data: *mut c_void,
        ) -> c_int;
    }
    unsafe extern "C" fn first(info: *mut DlPhdrInfo, _size: usize, data: *mut c_void) -> c_int {
        // SAFETY: `data` is the `Option<BuildId>` below, alive across the call.
        let out = unsafe { &mut *data.cast::<Option<BuildId>>() };
        // SAFETY: glibc hands a valid `dl_phdr_info` for the callback's duration.
        let info = unsafe { &*info };
        // SAFETY: `dlpi_phdr` points at `dlpi_phnum` program headers, mapped with the image.
        let headers = unsafe { core::slice::from_raw_parts(info.dlpi_phdr, usize::from(info.dlpi_phnum)) };
        for header in headers.iter().filter(|h| h.p_type == PT_NOTE) {
            let start = (info.dlpi_addr as *const u8).wrapping_add(header.p_vaddr as usize);
            // SAFETY: a PT_NOTE segment is loaded at `dlpi_addr + p_vaddr`, `p_memsz` bytes.
            let notes = unsafe { core::slice::from_raw_parts(start, header.p_memsz as usize) };
            if let Some(id) = note_in(notes) {
                *out = Some(id);
                return 1;
            }
        }
        // The main program came first and had no build id: stop; `None` stands.
        1
    }
    let mut out: Option<BuildId> = None;
    // SAFETY: `first` has the callback's C signature, and `out` outlives the call.
    unsafe { dl_iterate_phdr(first, (&raw mut out).cast()) };
    out
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn build_id() -> Option<BuildId> {
    None
}

#[cfg(test)]
mod tests {
    /// The image-path call resolves at run time (rule macos-private-apis). An OS update that
    /// removes it must fail naming the dependency, without silently using a launch symlink.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_image_path_symbol_exists() {
        use blaze_sys::posix::thread::{RTLD_DEFAULT, symbol};
        // SAFETY: RTLD_DEFAULT searches the loaded images; the name is NUL-terminated.
        assert!(unsafe { symbol(RTLD_DEFAULT, c"proc_pidpath") }.is_some(), "proc_pidpath is missing from libSystem");
    }

    /// Re-exec this real test binary through the installer's two symlinks. The child flips
    /// `current` atomically, both before its first lookup and after one lookup; its own image
    /// and sibling worker must still be the old release. A dyld launch path, even realpath'ed
    /// on demand, fails this oracle. The parent caps each child at 30 seconds.
    #[cfg(target_os = "macos")]
    #[test]
    #[expect(clippy::disallowed_methods, reason = "a native re-exec regression: its two explicit child settings and command with an explicit cwd")]
    fn executable_identity_survives_atomic_symlink_switch() {
        use std::{fs, os::unix::{ffi::OsStrExt as _, fs::symlink}, path::PathBuf, process::{Command, Stdio}, time::Duration};
        use blaze_core::wait::{Clock as _, Deadline, Monotonic, sleep_until};
        const ROOT: &str = "BLAZE_IMAGE_PATH_TEST_ROOT";
        const WHEN: &str = "BLAZE_IMAGE_PATH_TEST_WHEN";
        let own_path = || {
            let mut bytes = [0u8; 4096];
            let len = crate::host::exe_path_self(&mut bytes).expect("the kernel names this running executable");
            PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..len]))
        };
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let original = root.join("old/program");
            if std::env::var_os(WHEN).as_deref() == Some(std::ffi::OsStr::new("after")) {
                assert_eq!(own_path(), original, "the first lookup names the loaded image");
            }
            symlink("new", root.join("next")).expect("stage new current selector");
            fs::rename(root.join("next"), root.join("current")).expect("atomically switch the release");
            assert_eq!(fs::canonicalize(root.join("bin/program")).unwrap(), root.join("new/program"));
            let observed = own_path();
            assert_eq!(observed, original, "a running old image must never select a new release's siblings");
            assert_eq!(fs::read(observed.with_file_name("worker")).unwrap(), b"old worker");
            assert_eq!(super::exe_path(&mut [0u8; 1]), None, "a short destination is refused");
            return;
        }
        struct Folder(PathBuf);
        impl Drop for Folder {
            fn drop(&mut self) {
                if !std::thread::panicking() { let _ = fs::remove_dir_all(&self.0); }
            }
        }
        let root = std::env::temp_dir().join(std::format!("blaze-image-path-{}", std::process::id()));
        fs::create_dir(&root).expect("fresh native executable-path fixture");
        let folder = Folder(fs::canonicalize(&root).unwrap());
        let root = folder.0.as_path();
        for name in ["old", "new", "bin"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::copy(own_path(), root.join("old/program")).expect("copy this signed native test executable");
        fs::write(root.join("new/program"), b"new image must not be read by the old process").unwrap();
        fs::write(root.join("old/worker"), b"old worker").unwrap();
        fs::write(root.join("new/worker"), b"new worker").unwrap();
        symlink("../current/program", root.join("bin/program")).unwrap();
        for when in ["before", "after"] {
            symlink("old", root.join("reset")).unwrap();
            fs::rename(root.join("reset"), root.join("current")).unwrap();
            let log = root.join(std::format!("{when}.log"));
            let output = fs::File::create(&log).unwrap();
            let mut child = Command::new(root.join("bin/program"))
                .args(["rt::image::tests::executable_identity_survives_atomic_symlink_switch", "--exact", "--nocapture", "--test-threads=1"])
                .current_dir(root)
                .env(ROOT, root)
                .env(WHEN, when)
                .stdout(Stdio::from(output.try_clone().unwrap()))
                .stderr(Stdio::from(output))
                .spawn().expect("start through the installed symlink");
            let clock = Monotonic::new();
            let until = Duration::from_secs(30);
            let mut status = None;
            for _ in 0..6001 {
                status = child.try_wait().expect("read the child status");
                if status.is_some() || clock.now() >= until { break; }
                let next = (clock.now() + Duration::from_millis(5)).min(until);
                sleep_until("native executable identity regression child", Deadline::at(next), &clock).unwrap();
            }
            if status.is_none() {
                child.kill().expect("kill the child after its deadline");
                let reap_until = clock.now() + Duration::from_secs(5);
                for _ in 0..1001 {
                    status = child.try_wait().expect("reap the killed executable-path child");
                    if status.is_some() || clock.now() >= reap_until { break; }
                    let next = (clock.now() + Duration::from_millis(5)).min(reap_until);
                    sleep_until("reap native executable identity regression child", Deadline::at(next), &clock).unwrap();
                }
                assert!(status.is_some(), "killed executable-path child ({when}) was not reaped in 5 seconds; evidence: {}: {:?}", log.display(), fs::read_to_string(&log));
                panic!("executable-path child ({when}) exceeded 30 seconds; evidence: {}: {:?}", log.display(), fs::read_to_string(&log));
            }
            assert!(status.unwrap().success(), "executable-path child ({when}) failed: {}", fs::read_to_string(&log).unwrap());
            assert!(fs::read_to_string(&log).unwrap().contains("1 passed"), "the native child ran no test");
        }
    }

    /// The linker stamped this test binary, and the reader finds it at this OS's length: 16
    /// bytes (a UUID) on macOS, 20 (`--build-id=sha1`, the GNU default) on Linux.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_running_image_has_its_linker_id() {
        let id = super::build_id().expect("the linker wrote no id into this test binary");
        let want = if cfg!(target_os = "macos") { 16 } else { 20 };
        assert_eq!(id.as_bytes().len(), want);
        assert!(id.as_bytes().iter().any(|b| *b != 0), "an empty id");
    }

    /// Each reader on bytes laid out as its format says, on every host.
    #[test]
    fn each_reader_finds_its_id_in_its_format() {
        let mut commands = alloc::vec::Vec::new();
        for word in [0x19u32, 16, 0, 0, 0x1b, 24] {
            commands.extend_from_slice(&word.to_ne_bytes());
        }
        commands.extend_from_slice(&[7; 16]);
        assert_eq!(super::uuid_in(&commands, 2).map(|it| it.as_bytes().to_vec()), Some(alloc::vec![7; 16]));
        assert_eq!(super::uuid_in(&commands[..20], 2), None, "a cut command is no id");
        let mut notes = alloc::vec::Vec::new();
        for word in [4u32, 20, 3] {
            notes.extend_from_slice(&word.to_ne_bytes());
        }
        notes.extend_from_slice(b"GNU\0");
        notes.extend_from_slice(&[9; 20]);
        assert_eq!(super::note_in(&notes).map(|it| it.as_bytes().to_vec()), Some(alloc::vec![9; 20]));
    }

    /// A file's id by its magic: a Mach-O header then `LC_UUID`; an ELF header, one program
    /// header naming a `PT_NOTE` at offset 120, the GNU note there. Passes when both give their
    /// ids, a cut ELF note and a fat Mach-O magic give none.
    #[test]
    fn a_file_gives_its_id_by_its_magic() {
        let mut macho = alloc::vec::Vec::new();
        // magic, cputype, cpusubtype, filetype, ncmds 1, sizeofcmds 24, flags, reserved.
        for word in [0xfeed_facfu32, 0x0100_000c, 0, 2, 1, 24, 0, 0, 0x1b, 24] {
            macho.extend_from_slice(&word.to_le_bytes());
        }
        macho.extend_from_slice(&[7; 16]);
        assert_eq!(super::build_id_in(&macho).map(|it| it.as_bytes().to_vec()), Some(alloc::vec![7; 16]));
        let mut fat = macho.clone();
        fat[..4].copy_from_slice(&0xcafe_babeu32.to_be_bytes());
        assert_eq!(super::build_id_in(&fat), None, "a universal binary is not read");

        let mut elf = alloc::vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[0x20..0x28].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let mut phdr = alloc::vec![0u8; 56];
        phdr[..4].copy_from_slice(&4u32.to_le_bytes()); // PT_NOTE
        phdr[8..16].copy_from_slice(&120u64.to_le_bytes()); // p_offset
        phdr[32..40].copy_from_slice(&36u64.to_le_bytes()); // p_filesz
        elf.extend_from_slice(&phdr);
        for word in [4u32, 20, 3] {
            elf.extend_from_slice(&word.to_le_bytes());
        }
        elf.extend_from_slice(b"GNU\0");
        elf.extend_from_slice(&[9; 20]);
        assert_eq!(super::build_id_in(&elf).map(|it| it.as_bytes().to_vec()), Some(alloc::vec![9; 20]));
        assert_eq!(super::build_id_in(&elf[..150]), None, "a note past the bytes read is no id");
    }

    /// TO VERIFY BY A TEST: this test binary's own file, found by `exe_path` and read for its
    /// first 64 KiB, carries the id the loader mapped (`build_id`). Passes when they are equal.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn own_file_carries_the_running_image_id() {
        use std::io::Read as _;
        let mut path = [0u8; 4096];
        let len = super::exe_path(&mut path).expect("the kernel names this test binary's file");
        let path = core::str::from_utf8(&path[..len]).expect("a UTF-8 path");
        let mut head = alloc::vec::Vec::new();
        std::fs::File::open(path)
            .expect("this test binary's file opens")
            .take(64 << 10)
            .read_to_end(&mut head)
            .expect("its first 64 KiB read");
        assert_eq!(super::build_id_in(&head), super::build_id(), "the file's id and the running image's");
        assert!(super::build_id_in(&head).is_some(), "the id lies in the first 64 KiB");
    }
}
