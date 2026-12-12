//! Discovery for both native compiler products. A directory is only a hint. Its request,
//! sealed compiler reads, output claim and actual files must all agree before it can win.

use core::fmt;
use std::path::Path;

use blaze_build_script::{
    module_record::{
        Digest, Executable, NATIVE_IDENTITY_BYTES, NativeArtifacts, NativeError, NativeMatch,
        NativeRequest, NativeSafety, NativeSelection, VerifiedNativeModule,
    },
    receipt::CurrentInputs,
    safety::TargetKind,
};
use blaze_own::{AString, AVec, Alloc};
use blaze_sha256::Sha256;
use blaze_sys::{
    Errno, Fd, Path as SysPath,
    posix::{
        io::{CWD, DirStream, OpenFlags, OwnedFd, openat, read},
        proc::{S_IFDIR, S_IFMT, S_IFREG, stat, stat_fd},
        thread::geteuid,
    },
};

use crate::{
    comptime_script::INPROC_SCRIPT_LIB_FILE,
    module::NATIVE_MODULE_FILE,
    native_unit::{COMPTIME_TRACED_MARKER_FILE, SAFETY_MARKER_FILE},
};

// The shared catalog includes historical revisions. Bound the whole search as well as each
// individual identity. Only the reached request's receipts are decoded and replayed.
const CATALOG_ENTRIES: usize = 16_384;
const CATALOG_BYTES: usize = 128 << 20;
const FAMILY_CANDIDATES: usize = 64;
const FAMILY_BYTES: usize = 16 << 20;
pub(crate) const ARTIFACT_BYTES: usize = 1 << 30;
const EXPORT_BYTES: usize = 4 << 20;
const CHUNK: usize = 32 << 10;
const IDENTITY: &str = "identity";
const MODULE_DIGEST: &str = "module-sha256";

#[derive(Debug, PartialEq, Eq)]
pub enum LookupError<'a> {
    Io { key: Option<Digest>, file: &'static str, operation: &'static str, error: Errno },
    Invalid { key: Option<Digest>, file: &'static str, detail: &'static str },
    Limit { resource: &'static str, limit: usize },
    NativeReceiptLimit { family: Digest, limit: usize },
    Record { key: Digest, error: NativeError<'a> },
    AmbiguousVerifiedModule { first: Digest, second: Digest },
}

impl fmt::Display for LookupError<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { key, file, operation, error } => {
                write!(out, "{operation} native module {} {file}: {error}", key.as_ref().map_or("catalog", Digest::text))
            }
            Self::Invalid { key, file, detail } => {
                write!(out, "invalid native module {} {file}: {detail}", key.as_ref().map_or("catalog", Digest::text))
            }
            Self::Limit { resource, limit } => write!(out, "native module lookup exceeds {resource} limit {limit}"),
            Self::NativeReceiptLimit { family, limit } => {
                write!(out, "native module request family {} exceeds {limit} candidates", family.text())
            }
            Self::Record { key, error } => write!(out, "native module {}: {error}", key.text()),
            Self::AmbiguousVerifiedModule { first, second } => {
                write!(out, "ambiguous verified native modules {} and {}", first.text(), second.text())
            }
        }
    }
}

impl core::error::Error for LookupError<'_> {}

/// Resolve a request against one command's input view. Only absence of a catalog or of a
/// matching current receipt is a miss. An unreadable candidate cannot prove absence.
pub fn lookup<'command, 'a>(
    store: &Path,
    request: &NativeRequest<'_>,
    current: &'command impl CurrentInputs,
    alloc: Alloc<'a>,
) -> Result<Option<VerifiedNativeModule<'command, 'a>>, LookupError<'a>> {
    let catalog = match catalog(store, request.kind) {
        Err(LookupError::Io { operation: "open", error: Errno::NoEnt, .. }) => return Ok(None),
        result => result?,
    };
    let keys = catalog.keys(CATALOG_ENTRIES, alloc)?;
    let mut scratch = Scratch::new(alloc);
    let mut candidates = 0;
    let mut family = Budget::new("matching identities in bytes", FAMILY_BYTES);
    let mut winner: Option<VerifiedNativeModule<'command, 'a>> = None;
    for &key in keys.as_slice() {
        let dir = catalog.candidate(key)?;
        let text = scratch.identity(&dir)?;
        if obsolete_header(text) {
            continue;
        }
        let record = |error| LookupError::Record { key, error };
        let Some(header) = NativeRequest::read_header(text).map_err(record)? else { continue };
        // Keep owner differences visible to verify: a substituted package/root on an
        // otherwise identical request is a hard error, even when another candidate holds.
        if (NativeRequest { owner: request.owner, ..header }) != *request {
            continue;
        }
        if header == *request {
            if candidates == FAMILY_CANDIDATES {
                return Err(LookupError::NativeReceiptLimit {
                    family: request.family(alloc).map_err(record)?,
                    limit: FAMILY_CANDIDATES,
                });
            }
            candidates += 1;
        }
        family.charge(text.len())?;
        let NativeMatch::Hit(hit) = request.verify(key, text, current, alloc).map_err(record)? else { continue };
        scratch.check_files(&dir, hit.selection(), None)?;
        if let Some(first) = winner {
            return Err(LookupError::AmbiguousVerifiedModule { first: first.selection().key(), second: key });
        }
        winner = Some(hit);
    }
    Ok(winner)
}

/// Check an exact publication winner against the compiler's selection. This neither searches
/// the catalog nor consults current inputs again. A missing directory is a conflict here.
pub fn check_selected<'a>(
    store: &Path,
    selected: NativeSelection,
    alloc: Alloc<'a>,
) -> Result<(), LookupError<'a>> {
    check_record(store, selected, None, alloc)
}

/// Returned only after the exact bytes used for the export table and declaration symbol
/// were authenticated. A caller must not read these paths again to construct its record.
pub(crate) struct MacroMetadata<'a> {
    pub name: AString<'a>,
    pub version: AString<'a>,
    pub macros: AString<'a>,
    pub decls: AString<'a>,
}

pub(crate) fn macro_metadata<'a>(
    store: &Path,
    selected: NativeSelection,
    alloc: Alloc<'a>,
) -> Result<MacroMetadata<'a>, LookupError<'a>> {
    let mut metadata = MacroMetadata {
        name: AString::new_in(alloc),
        version: AString::new_in(alloc),
        macros: AString::new_in(alloc),
        decls: AString::new_in(alloc),
    };
    if selected.kind() != TargetKind::ProcMacro {
        return Err(Site { key: Some(selected.key()), file: IDENTITY }.invalid("expected a proc macro"));
    }
    check_record(store, selected, Some(&mut metadata), alloc)?;
    Ok(metadata)
}

fn check_record<'a>(
    store: &Path,
    selected: NativeSelection,
    mut metadata: Option<&mut MacroMetadata<'a>>,
    alloc: Alloc<'a>,
) -> Result<(), LookupError<'a>> {
    let key = selected.key();
    let dir = catalog(store, selected.kind())?.candidate(key)?;
    let mut scratch = Scratch::new(alloc);
    let text = scratch.identity(&dir)?;
    let failure = |error| LookupError::Record { key, error };
    selected.check_identity(text, alloc).map_err(failure)?;
    if let Some(output) = metadata.as_deref_mut() {
        let header = NativeRequest::read_header(text).map_err(failure)?
            .ok_or(dir.site.invalid("selected legacy module"))?;
        output.name.push_str(header.name);
        output.version.push_str(header.version);
    }
    scratch.check_files(&dir, selected, metadata)
}

// These pre-native records can share the catalog with native modules. Only known obsolete
// schemas are skipped. The core rejects unknown versions and malformed current records.
fn obsolete_header(text: &str) -> bool {
    matches!(
        text.split_once('\n').map(|(header, _)| header),
        Some("blaze build-script module 2" | "blaze build-script module 4" | "blaze build-script module 5"
            | "blaze build-script module wasm32 5" | "blaze build-script module wasm64 6"
            | "blaze build-script module wasm64 7" | "blaze build-script module wasm64 8"
            | "blaze proc-macro module 4" | "blaze proc-macro module 5" | "blaze proc-macro module 6"
            | "blaze proc-macro module 7" | "blaze proc-macro module wasm32 7"
            | "blaze proc-macro module wasm64 8" | "blaze proc-macro module wasm64 9"
            | "blaze proc-macro module wasm64 10" | "blaze proc-macro module wasm64 11"
            | "blaze proc-macro module wasm64 12")
    )
}

struct Budget {
    resource: &'static str,
    limit: usize,
    left: usize,
}

impl Budget {
    fn new(resource: &'static str, limit: usize) -> Self { Self { resource, limit, left: limit } }

    fn charge<'a>(&mut self, amount: usize) -> Result<(), LookupError<'a>> {
        self.left = self.left.checked_sub(amount)
            .ok_or(LookupError::Limit { resource: self.resource, limit: self.limit })?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Site {
    key: Option<Digest>,
    file: &'static str,
}

impl Site {
    fn io<'a>(self, operation: &'static str, error: Errno) -> LookupError<'a> {
        LookupError::Io { key: self.key, file: self.file, operation, error }
    }

    fn invalid<'a>(self, detail: &'static str) -> LookupError<'a> {
        LookupError::Invalid { key: self.key, file: self.file, detail }
    }
}

struct Opened {
    site: Site,
    handle: OwnedFd,
    before: stat,
}

fn catalog<'a>(store: &Path, kind: TargetKind) -> Result<Opened, LookupError<'a>> {
    let name = match kind {
        TargetKind::BuildScript => "build-script",
        TargetKind::ProcMacro => "proc-macro",
    };
    let store = Opened::open(CWD, store.as_os_str().as_encoded_bytes(), Site { key: None, file: "store" }, true)?;
    let scope = Opened::open(store.handle.fd(), name.as_bytes(), Site { key: None, file: name }, true)?;
    Opened::open(scope.handle.fd(), b"modules", Site { key: None, file: "modules" }, true)
}

impl Opened {
    // After the caller's store anchor every name is one literal component or a parsed
    // lower-case digest. Bind type, permissions, metadata and bytes to the same descriptor.
    fn open<'a>(parent: Fd, name: &[u8], site: Site, directory: bool) -> Result<Self, LookupError<'a>> {
        let mut buffer = [0u8; 4096];
        let path = SysPath::in_buffer(name, &mut buffer).map_err(|error| site.io("encode path", error))?;
        let flags = OpenFlags::READ | OpenFlags::NO_FOLLOW | OpenFlags::CLOSE_ON_EXEC | OpenFlags::NONBLOCK;
        let flags = if directory { flags.with(OpenFlags::DIRECTORY) } else { flags };
        let handle = openat(parent, path, flags, 0).map_err(|error| site.io("open", error))?;
        let before = stat_fd(handle.fd()).map_err(|error| site.io("stat", error))?;
        let expected = if directory { S_IFDIR } else { S_IFREG };
        if before.st_mode & S_IFMT != expected {
            return Err(site.invalid("unexpected file type"));
        }
        if before.st_uid != geteuid() || before.st_mode & 0o022 != 0 {
            return Err(site.invalid("foreign owner or group/other write permission"));
        }
        #[cfg(target_os = "macos")]
        if blaze_sys::macos::has_extended_acl_fd(handle.fd()).map_err(|error| site.io("read ACL", error))? {
            return Err(site.invalid("extended ACL on private store object"));
        }
        Ok(Self { site, handle, before })
    }

    fn candidate<'a>(&self, key: Digest) -> Result<Self, LookupError<'a>> {
        Self::open(self.handle.fd(), key.text().as_bytes(), Site { key: Some(key), file: "directory" }, true)
    }

    fn file<'a>(&self, file: &'static str) -> Result<Self, LookupError<'a>> {
        Self::open(self.handle.fd(), file.as_bytes(), Site { file, ..self.site }, false)
    }

    fn entries<'a>(&self) -> Result<DirStream, LookupError<'a>> {
        let listing = Self::open(self.handle.fd(), b".", self.site, true)?;
        DirStream::from_fd(listing.handle).map_err(|error| self.site.io("list", error))
    }

    fn keys<'a>(&self, limit: usize, alloc: Alloc<'a>) -> Result<AVec<'a, Digest>, LookupError<'a>> {
        let mut entries = self.entries()?;
        let mut keys = AVec::new_in(alloc);
        let mut budget = Budget::new("catalog entries", limit);
        while let Some(entry) = entries.next_entry().map_err(|error| self.site.io("enumerate", error))? {
            budget.charge(1)?;
            if entry.name.starts_with(b".") {
                continue;
            }
            let key = core::str::from_utf8(entry.name).ok().and_then(Digest::parse)
                .ok_or(self.site.invalid("expected a lower-case SHA-256 directory name"))?;
            keys.push(key);
        }
        keys.as_mut_slice().sort_unstable_by(|a, b| a.text().cmp(b.text()));
        // A directory stream can repeat an entry across a concurrent insertion. Only
        // distinct content keys can be ambiguous, and each receipt is replayed at most once.
        keys.dedup();
        Ok(keys)
    }

    fn size<'a>(&self, limit: usize) -> Result<usize, LookupError<'a>> {
        usize::try_from(self.before.st_size).ok().filter(|&size| size <= limit)
            .ok_or(LookupError::Limit { resource: self.site.file, limit })
    }

    fn fill<'a>(&self, mut bytes: &mut [u8]) -> Result<(), LookupError<'a>> {
        while !bytes.is_empty() {
            let got = read(self.handle.fd(), bytes).map_err(|error| self.site.io("read", error))?;
            if got == 0 {
                return Err(self.site.invalid("short read"));
            }
            bytes = &mut bytes[got..];
        }
        Ok(())
    }

    fn finish<'a>(&self) -> Result<(), LookupError<'a>> {
        if read(self.handle.fd(), &mut [0]).map_err(|error| self.site.io("read end", error))? != 0 {
            return Err(self.site.invalid("file grew while reading"));
        }
        self.unchanged()
    }

    fn unchanged<'a>(&self) -> Result<(), LookupError<'a>> {
        let now = stat_fd(self.handle.fd()).map_err(|error| self.site.io("restat", error))?;
        let before = &self.before;
        if now.st_size != before.st_size || now.st_mtime != before.st_mtime
            || now.st_mtime_nsec != before.st_mtime_nsec || now.st_ctime != before.st_ctime
            || now.st_ctime_nsec != before.st_ctime_nsec
        {
            return Err(self.site.invalid("changed while reading"));
        }
        Ok(())
    }
}

/// Reuse one buffer across all historical identities and streamed artifact reads. Nothing
/// in a returned proof borrows it. No executable-sized allocation is made by lookup.
struct Scratch<'a> {
    bytes: AVec<'a, u8>,
    catalog: Budget,
    artifacts: Budget,
}

impl<'a> Scratch<'a> {
    fn new(alloc: Alloc<'a>) -> Self {
        Self {
            bytes: AVec::new_in(alloc),
            catalog: Budget::new("catalog identity bytes", CATALOG_BYTES),
            artifacts: Budget::new("artifact bytes", ARTIFACT_BYTES),
        }
    }

    fn identity(&mut self, dir: &Opened) -> Result<&str, LookupError<'a>> {
        let file = dir.file(IDENTITY)?;
        let size = file.size(NATIVE_IDENTITY_BYTES)?;
        self.catalog.charge(size)?;
        self.text(&file, size)
    }

    fn text(&mut self, file: &Opened, size: usize) -> Result<&str, LookupError<'a>> {
        self.bytes.resize(size, 0);
        file.fill(self.bytes.as_mut_slice())?;
        file.finish()?;
        core::str::from_utf8(self.bytes.as_slice()).map_err(|_| file.site.invalid("expected UTF-8"))
    }

    fn marker(&mut self, file: &Opened) -> Result<&str, LookupError<'a>> {
        let size = file.size(128)?;
        self.artifacts.charge(size)?;
        self.text(file, size)
    }

    fn digest(&mut self, file: &Opened, limit: usize) -> Result<Digest, LookupError<'a>> {
        let mut left = file.size(limit)?;
        self.artifacts.charge(left)?;
        let mut hash = Sha256::new();
        self.bytes.resize(CHUNK.min(left), 0);
        while left != 0 {
            let chunk = &mut self.bytes[..CHUNK.min(left)];
            file.fill(chunk)?;
            hash.update(chunk);
            left -= chunk.len();
        }
        file.finish()?;
        Ok(Digest::from_content(blaze_ids::ContentId(hash.finish())))
    }

    fn export_digest(&mut self, file: &Opened, output: Option<&mut AString<'a>>) -> Result<Digest, LookupError<'a>> {
        let Some(output) = output else { return self.digest(file, EXPORT_BYTES) };
        let size = file.size(EXPORT_BYTES)?;
        self.artifacts.charge(size)?;
        let text = self.text(file, size)?;
        output.push_str(text);
        Ok(Digest::sha256(text.as_bytes()))
    }

    fn check_files(
        &mut self,
        dir: &Opened,
        selected: NativeSelection,
        mut metadata: Option<&mut MacroMetadata<'a>>,
    ) -> Result<(), LookupError<'a>> {
        let (image, marker) = match selected.kind() {
            TargetKind::BuildScript => (Executable::Native.filename(), Executable::Native.digest_filename()),
            TargetKind::ProcMacro => (NATIVE_MODULE_FILE, MODULE_DIGEST),
        };
        // The transport is a property of the directory. Include both optional script files
        // and reject competing loaders' markers (e.g. dylib-sha256) in the current schema.
        let mut entries = dir.entries()?;
        let mut count = Budget::new("files in a module", 6);
        let mut inproc = false;
        let mut traced = false;
        while let Some(entry) = entries.next_entry().map_err(|error| dir.site.io("enumerate", error))? {
            count.charge(1)?;
            let name = core::str::from_utf8(entry.name).map_err(|_| dir.site.invalid("non-UTF-8 artifact name"))?;
            if [IDENTITY, SAFETY_MARKER_FILE, image, marker].contains(&name) {
                continue;
            }
            match (selected.kind(), name) {
                (TargetKind::BuildScript, INPROC_SCRIPT_LIB_FILE) => inproc = true,
                (TargetKind::BuildScript, COMPTIME_TRACED_MARKER_FILE) => traced = true,
                (TargetKind::ProcMacro, "macros" | "decls") => {}
                _ => return Err(dir.site.invalid("unexpected artifact in native module")),
            }
        }
        let safety_file = dir.file(SAFETY_MARKER_FILE)?;
        let safety = NativeSafety::parse_marker(self.marker(&safety_file)?)
            .ok_or(safety_file.site.invalid("expected a canonical compiler safety marker"))?;
        let image_digest = self.digest(&dir.file(image)?, ARTIFACT_BYTES)?;
        let marker = dir.file(marker)?;
        if self.marker(&marker)?.strip_suffix('\n') != Some(image_digest.text()) {
            return Err(marker.site.invalid("digest marker disagrees with the executable bytes"));
        }
        let actual = match selected.kind() {
            TargetKind::BuildScript => {
                let dylib = if inproc {
                    Some(self.digest(&dir.file(INPROC_SCRIPT_LIB_FILE)?, ARTIFACT_BYTES)?)
                } else {
                    None
                };
                if traced {
                    // The transport is indicated by presence. Still require a readable,
                    // bounded regular file in the same trusted directory.
                    self.marker(&dir.file(COMPTIME_TRACED_MARKER_FILE)?)?;
                }
                NativeArtifacts::BuildScript { binary: image_digest, dylib, traced, safety }
            }
            TargetKind::ProcMacro => NativeArtifacts::ProcMacro {
                dylib: image_digest,
                macros: self.export_digest(&dir.file("macros")?, metadata.as_deref_mut().map(|m| &mut m.macros))?,
                decls: self.export_digest(&dir.file("decls")?, metadata.map(|m| &mut m.decls))?,
                safety,
            },
        };
        dir.unchanged()?;
        selected.check_artifacts(actual).map_err(|error| LookupError::Record { key: selected.key(), error })
    }
}

#[cfg(test)]
#[path = "native_lookup_tests.rs"]
mod tests;
