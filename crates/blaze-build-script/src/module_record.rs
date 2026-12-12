//! Module record identities, native compiler receipts and executable selections.

use core::fmt::{self, Write as _};

use blaze_ids::ContentId;
use blaze_own::{AString, Alloc};

use crate::receipt::{self, CurrentInputs, CurrentProof, InputChanged, ReceiptError, SealedReceipt};
use crate::safety::{ScriptSafety, TargetKind};

/// The checkout sweep's file-content identity, shared with the bootstrap read receipt.
pub const CHECKOUT_FILE_DOMAIN: &str = "blaze v2 vfs file 1";

/// A 32-byte digest written as 64 lower-case hexadecimal digits in the D52 store. Record
/// keys and executable digests are SHA-256, and checkout file digests use the sweep's domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digest([u8; 64]);

impl Digest {
    pub fn sha256(bytes: &[u8]) -> Self {
        Self(blaze_hex::encode_array(&blaze_sha256::digest(bytes)))
    }

    pub fn parse(hex: &str) -> Option<Self> {
        let bytes: [u8; 64] = hex.as_bytes().try_into().ok()?;
        bytes.iter().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte)).then_some(Self(bytes))
    }

    pub fn text(&self) -> &str {
        // The parser admits only ASCII hexadecimal bytes.
        core::str::from_utf8(&self.0).expect("the digest was checked as ASCII")
    }

    /// The digest of bytes as the checkout sweep observes them.
    pub fn checkout_file(bytes: &[u8]) -> Self {
        Self::from_content(blaze_ids::ContentId::of(CHECKOUT_FILE_DOMAIN, bytes))
    }

    pub fn from_content(id: blaze_ids::ContentId) -> Self {
        Self(blaze_hex::encode_array(&id.0))
    }

    pub fn content(self) -> blaze_ids::ContentId {
        ContentId(blaze_hex::decode_lower_array(&self.0).expect("Digest admitted canonical lower-case hex"))
    }
}

/// The same source receipt spelling each D52 module has used since module format 3.
pub const FORMAT: &str = "blaze build-script module 3";

/// The input source whose bytes the module implements.
#[derive(Clone, Copy)]
pub enum Source<'s> {
    Checkout { files: &'s str },
    Registry { checksum: &'s str },
    Git { commit: &'s str, path: &'s str },
}

impl fmt::Display for Source<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Checkout { files } => write!(out, "files {files}"),
            Self::Registry { checksum } => write!(out, "checksum {checksum}"),
            Self::Git { commit, path } => write!(out, "git {commit} {path}"),
        }
    }
}

/// One checkout file the compiler read or whose contents control its isolated resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckoutRead<'s> {
    pub path: &'s str,
    pub content: Digest,
}

/// A confined checkout spelling: the package root is represented by `.`.
pub fn checkout_path(path: &str) -> bool {
    path == "." || (!path.is_empty() && !path.contains(['\\', '\n', '\r', '\0']) && path.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

impl<'s> CheckoutRead<'s> {
    pub fn inputs(record: &'s str) -> impl Iterator<Item = Option<Self>> + 's {
        record.lines().filter_map(|line| line.strip_prefix("checkout-read ")).map(|line| {
            let (digest, path) = line.split_once(' ')?;
            (checkout_path(path) && path != ".").then_some(Self { path, content: Digest::parse(digest)? })
        })
    }
}

impl fmt::Display for CheckoutRead<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(out, "checkout-read {} {}", self.content.text(), self.path)
    }
}

/// Where the checkout placed the package this receipt was made for.
pub fn checkout_package(record: &str) -> Option<&str> {
    let path = one(record, "checkout-package").ok()??;
    checkout_path(path).then_some(path)
}

/// The source digest written for a checkout package.
pub fn checkout_files(record: &str) -> Option<Digest> {
    if one(record, "checksum") != Ok(None) || one(record, "git") != Ok(None) {
        return None;
    }
    Digest::parse(one(record, "files").ok()??)
}

/// The package and location a checkout receipt belongs to.
pub fn checkout_owner(record: &str) -> Option<(&str, &str, &str)> {
    Some((one(record, "name").ok()??, one(record, "version").ok()??, checkout_package(record)?))
}

/// Who compiled a module record: its one `builder` line. The two builders bind a consumer's
/// WASI build-dependency outputs differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builder {
    /// The bootstrap builder (scripts proc_macro_modules): compiled against the outputs of its
    /// build-dependencies' own runs, which its `producer-output-wasi` receipts bind.
    Bootstrap,
    /// blaze's wasm64 self-compile (blaze-cli wasm64_compile.rs): compiles and runs its
    /// build-dependency closure's scripts itself, keyed by its `deps` line, and binds no
    /// producer's outputs.
    BlazeWasm64,
}

impl Builder {
    /// The word of its `builder` line.
    pub fn word(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::BlazeWasm64 => "blaze-wasm64",
        }
    }

    /// The builder `record` names; `None` when it names none, two, or one of no builder here.
    pub fn of(record: &str) -> Option<Self> {
        [Self::Bootstrap, Self::BlazeWasm64].into_iter().find(|builder| one(record, "builder") == Ok(Some(builder.word())))
    }
}

/// The package and its dependencies as they are given to the module compiler.
pub struct Identity<'s> {
    pub name: &'s str,
    pub version: &'s str,
    pub source: Source<'s>,
    pub dependencies: Digest,
    pub features: &'s [&'s str],
    pub toolchain: &'s str,
}

impl fmt::Display for Identity<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(out, "{FORMAT}\nname {}\nversion {}\n{}\ndeps {}\nfeatures {}\ntoolchain {}", self.name, self.version, self.source, self.dependencies.text(), Features(self.features), self.toolchain)
    }
}

struct Features<'s>(&'s [&'s str]);

impl fmt::Display for Features<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, feature) in self.0.iter().enumerate() {
            if index != 0 {
                out.write_str(",")?;
            }
            out.write_str(feature)?;
        }
        Ok(())
    }
}

/// The declared compiler and target that can execute a module.
#[derive(Clone, Copy)]
pub enum Runner<'s> {
    Wasi { shim: &'s str, recipe: &'s str },
    Native { target: &'s str, clang: Digest, sdk_settings: Digest },
}

/// A field may occur once, or be absent. A duplicate never establishes either fact.
fn one<'s>(record: &'s str, field: &str) -> Result<Option<&'s str>, ()> {
    let mut values = record.lines().filter_map(|line| line.strip_prefix(field)?.strip_prefix(' '));
    let first = values.next();
    if values.next().is_some() { Err(()) } else { Ok(first) }
}

/// A lookup for an exact revision, including the inherited and reached source inputs supplied
/// by its caller in `identity`. Feature names are sorted and unique on both sides.
pub struct Request<'s> {
    pub identity: Identity<'s>,
    pub runner: Runner<'s>,
}

impl Request<'_> {
    pub fn executable(&self) -> Executable {
        match self.runner {
            Runner::Wasi { .. } => Executable::Wasm,
            Runner::Native { .. } => Executable::Native,
        }
    }

    /// Whether this record answers the exact request. Listing order cannot select a revision.
    pub fn accepts(&self, record: &str) -> bool {
        let identity = &self.identity;
        if record.lines().next() != Some(FORMAT)
            || one(record, "name") != Ok(Some(identity.name))
            || one(record, "version") != Ok(Some(identity.version))
            || one(record, "deps") != Ok(Some(identity.dependencies.text()))
            || one(record, "toolchain") != Ok(Some(identity.toolchain))
            || Builder::of(record) != Some(Builder::Bootstrap)
        {
            return false;
        }
        let Ok(Some(features)) = one(record, "features") else { return false };
        if !features.split_terminator(',').eq(identity.features.iter().copied()) || features.ends_with(',') {
            return false;
        }
        let Ok(files) = one(record, "files") else { return false };
        let Ok(checksum) = one(record, "checksum") else { return false };
        let Ok(git) = one(record, "git") else { return false };
        let source = match identity.source {
            Source::Checkout { files: expected } => files == Some(expected) && checksum.is_none() && git.is_none(),
            Source::Registry { checksum: expected } => checksum == Some(expected) && files.is_none() && git.is_none(),
            Source::Git { commit, path } => git.and_then(|git| git.split_once(' ')) == Some((commit, path)) && files.is_none() && checksum.is_none(),
        };
        source && match self.runner {
            Runner::Wasi { shim, recipe } => one(record, "target") == Ok(None)
                && one(record, "shim") == Ok(Some(shim))
                && one(record, crate::wasi_std::IDENTITY_FIELD) == Ok(Some(recipe)),
            Runner::Native { target, clang, sdk_settings } => one(record, "target") == Ok(Some(target))
                && one(record, "shim") == Ok(None)
                && one(record, crate::wasi_std::IDENTITY_FIELD) == Ok(None)
                && one(record, "linker").ok().flatten().and_then(|line| line.strip_prefix("clang ")) == Some(clang.text())
                && one(record, "sdk").ok().flatten().and_then(|line| line.strip_prefix("settings ")) == Some(sdk_settings.text()),
        }
    }
}

/// The executable form proved by the module lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Executable {
    Wasm,
    Native,
}

impl Executable {
    pub fn filename(self) -> &'static str {
        match self {
            Self::Wasm => "module.wasm",
            Self::Native => "script.bin",
        }
    }

    pub fn digest_filename(self) -> &'static str {
        match self {
            Self::Wasm => "wasm-sha256",
            Self::Native => "bin-sha256",
        }
    }
}

/// The module key and digest passed from its lookup to the runtime. Decoding is for a
/// verified task payload. The driver still checks the executable bytes before running them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    key: Digest,
    executable: Executable,
    bytes: Digest,
}

impl Selected {
    pub fn from_lookup(key: Digest, executable: Executable, bytes: Digest) -> Self {
        Self { key, executable, bytes }
    }

    pub fn key(&self) -> &str { self.key.text() }
    pub fn digest(&self) -> &str { self.bytes.text() }
    pub fn executable(&self) -> Executable { self.executable }

    pub fn encode(self) -> [u8; 129] {
        let mut record = [0; 129];
        record[0] = match self.executable { Executable::Wasm => b'w', Executable::Native => b'n' };
        record[1..65].copy_from_slice(&self.key.0);
        record[65..].copy_from_slice(&self.bytes.0);
        record
    }

    pub fn decode(record: &[u8]) -> Option<Self> {
        let bytes: &[u8; 129] = record.try_into().ok()?;
        let executable = match bytes[0] { b'w' => Executable::Wasm, b'n' => Executable::Native, _ => return None };
        let key = Digest::parse(core::str::from_utf8(&bytes[1..65]).ok()?)?;
        let contents = Digest::parse(core::str::from_utf8(&bytes[65..]).ok()?)?;
        Some(Self::from_lookup(key, executable, contents))
    }
}

/// Shared by native build scripts and proc macros. The kind is part of the keyed request.
pub const NATIVE_FORMAT: &str = "blaze native module 2";
pub const LEGACY_NATIVE_SCRIPT: &str = "blaze build-script module native 1";
pub const LEGACY_NATIVE_MACRO: &str = "blaze proc-macro module native 1";

/// Maximum bytes to read from an identity file, including the static request and output line.
pub const NATIVE_IDENTITY_BYTES: usize = receipt::DEFAULT_LIMITS.bytes + 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeOwner<'s> {
    /// Both paths are anchor-relative. The package at the anchor is spelled exactly `.`.
    /// An exact producer revision is additional evidence, never a substitute for the receipt.
    Checkout { package: &'s str, root: &'s str, files: Option<Digest> },
    /// A verified immutable package source pin. Its dependencies can still read the checkout.
    Pinned { source: Digest },
}

/// The pre-read request. `inputs` commits to the compiler's canonical static identity, including
/// toolchain, features, graph/lock, dependencies, profile and probe constraints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeRequest<'s> {
    pub kind: TargetKind,
    pub name: &'s str,
    pub version: &'s str,
    pub target: &'s str,
    pub producer: Digest,
    pub inputs: Digest,
    pub owner: NativeOwner<'s>,
}

/// An output claim only. Decoding it cannot manufacture a compiler safety proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeSafety {
    VerifiedSafe { closure_proof: ContentId },
    MemUnsafeOnly,
    NativeFfi,
}

impl NativeSafety {
    pub fn from_proof(proof: &ScriptSafety) -> Self {
        match proof {
            ScriptSafety::VerifiedSafe { closure_proof, .. } => Self::VerifiedSafe { closure_proof: *closure_proof },
            ScriptSafety::MemUnsafeOnly { .. } => Self::MemUnsafeOnly,
            ScriptSafety::NativeFfi { .. } => Self::NativeFfi,
        }
    }

    pub fn parse_marker(text: &str) -> Option<Self> {
        match text.strip_suffix('\n')? {
            "mem-unsafe-only" => Some(Self::MemUnsafeOnly),
            "native-ffi" => Some(Self::NativeFfi),
            line => Some(Self::VerifiedSafe {
                closure_proof: Digest::parse(line.strip_prefix("verified-safe ")?)?.content(),
            }),
        }
    }

    pub fn format_marker(self) -> impl fmt::Display { self }
}

impl fmt::Display for NativeSafety {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::VerifiedSafe { closure_proof } => writeln!(out, "verified-safe {}", Digest::from_content(closure_proof).text()),
            Self::MemUnsafeOnly => writeln!(out, "mem-unsafe-only"),
            Self::NativeFfi => writeln!(out, "native-ffi"),
        }
    }
}

/// Digests cover exact artifact bytes, including newlines in the export and declaration files.
/// A build script's transport and safety are bound along with its executable. Extra artifacts
/// found on disk cannot upgrade the selected execution tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeArtifacts {
    BuildScript { binary: Digest, dylib: Option<Digest>, traced: bool, safety: NativeSafety },
    ProcMacro { dylib: Digest, macros: Digest, decls: Digest, safety: NativeSafety },
}

impl NativeArtifacts {
    pub fn kind(self) -> TargetKind {
        match self {
            Self::BuildScript { .. } => TargetKind::BuildScript,
            Self::ProcMacro { .. } => TargetKind::ProcMacro,
        }
    }

    pub fn safety(self) -> NativeSafety {
        match self {
            Self::BuildScript { safety, .. } | Self::ProcMacro { safety, .. } => safety,
        }
    }

    fn valid(self) -> bool {
        match self {
            Self::BuildScript { dylib, traced, safety, .. } => {
                (dylib.is_none() || matches!(safety, NativeSafety::VerifiedSafe { .. }))
                    && (!traced || safety != NativeSafety::NativeFfi)
            }
            Self::ProcMacro { .. } => true,
        }
    }
}

/// A persisted selection is a claim to be received from a trusted compiler or admitted engine
/// answer. Its checksum detects corruption. It does not authenticate an untrusted publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeSelection {
    key: Digest,
    artifacts: NativeArtifacts,
}

// Header, target kind, script transport flags, safety, five digest slots, then their checksum.
const SELECTION_PAYLOAD: usize = 7 + 5 * 32;
pub const NATIVE_SELECTION_BYTES: usize = SELECTION_PAYLOAD + 32;

impl NativeSelection {
    pub fn key(self) -> Digest { self.key }
    pub fn artifacts(self) -> NativeArtifacts { self.artifacts }
    pub fn kind(self) -> TargetKind { self.artifacts.kind() }
    pub fn digest(self) -> Digest {
        match self.artifacts {
            NativeArtifacts::BuildScript { binary, .. } => binary,
            NativeArtifacts::ProcMacro { dylib, .. } => dylib,
        }
    }

    /// The same wire bytes are used in the identity footer and the engine answer.
    pub fn encode(self) -> [u8; NATIVE_SELECTION_BYTES] {
        let mut out = [0; NATIVE_SELECTION_BYTES];
        out[..4].copy_from_slice(b"BNS2");
        out[4] = self.kind().tag();
        out[7..39].copy_from_slice(&self.key.content().0);
        out[39..71].copy_from_slice(&self.digest().content().0);
        match self.artifacts {
            NativeArtifacts::BuildScript { dylib, traced, .. } => {
                out[5] = u8::from(dylib.is_some()) | (u8::from(traced) << 1);
                if let Some(digest) = dylib {
                    out[71..103].copy_from_slice(&digest.content().0);
                }
            }
            NativeArtifacts::ProcMacro { macros, decls, .. } => {
                out[71..103].copy_from_slice(&macros.content().0);
                out[103..135].copy_from_slice(&decls.content().0);
            }
        }
        out[6] = match self.artifacts.safety() {
            NativeSafety::VerifiedSafe { closure_proof } => {
                out[135..SELECTION_PAYLOAD].copy_from_slice(&closure_proof.0);
                1
            }
            NativeSafety::MemUnsafeOnly => 2,
            NativeSafety::NativeFfi => 3,
        };
        let checksum = blaze_sha256::digest(&out[..SELECTION_PAYLOAD]);
        out[SELECTION_PAYLOAD..].copy_from_slice(&checksum);
        out
    }

    pub fn decode(record: &[u8]) -> Option<Self> {
        let bytes: &[u8; NATIVE_SELECTION_BYTES] = record.try_into().ok()?;
        let read = |offset: usize| Digest::from_content(ContentId(
            bytes[offset..offset + 32].try_into().expect("fixed digest slot"),
        ));
        let safety = match bytes[6] {
            1 => NativeSafety::VerifiedSafe { closure_proof: read(135).content() },
            2 => NativeSafety::MemUnsafeOnly,
            3 => NativeSafety::NativeFfi,
            _ => return None,
        };
        let artifacts = match TargetKind::from_tag(bytes[4])? {
            TargetKind::BuildScript => NativeArtifacts::BuildScript {
                binary: read(39), dylib: (bytes[5] & 1 != 0).then(|| read(71)), traced: bytes[5] & 2 != 0, safety,
            },
            TargetKind::ProcMacro => NativeArtifacts::ProcMacro {
                dylib: read(39), macros: read(71), decls: read(103), safety,
            },
        };
        let selection = Self { key: read(7), artifacts };
        // Includes the magic, all reserved bits, unused digest slots and checksum.
        (artifacts.valid() && selection.encode() == *bytes).then_some(selection)
    }

    pub fn check_artifacts(self, actual: NativeArtifacts) -> Result<(), NativeError<'static>> {
        if actual != self.artifacts {
            return Err(NativeError::ModuleArtifactsMismatch);
        }
        Ok(())
    }

    /// Return the request and reads authenticated by this selection. Opening a stored
    /// identity does not replay the checkout or establish a current-input proof.
    pub fn check_identity<'s, 'a>(
        self, text: &'s str, alloc: Alloc<'a>,
    ) -> Result<(NativeRequest<'s>, SealedReceipt<'a>), NativeError<'a>> {
        let record = open_native(self.key, text, alloc)?.ok_or(invalid("selected legacy native identity"))?;
        self.check_artifacts(record.selection.artifacts)?;
        Ok((record.request, record.receipt))
    }

    fn append_to(self, text: &mut AString<'_>) {
        text.push_str("outputs ");
        blaze_hex::encode_append(&self.encode(), text);
        text.push('\n');
    }
}

/// The immutable publication payload. The key ends at the last byte of the compiler receipt.
/// A different result for identical inputs must conflict at that key.
#[derive(Debug)]
pub struct NativeIdentity<'a> {
    text: AString<'a>,
    selection: NativeSelection,
}

impl NativeIdentity<'_> {
    pub fn text(&self) -> &str { self.text.as_str() }
    pub fn key(&self) -> Digest { self.selection.key() }
    pub fn selection(&self) -> NativeSelection { self.selection }
}

#[derive(Debug, PartialEq, Eq)]
pub enum NativeError<'a> {
    InvalidModuleReceipt { detail: &'static str },
    ModuleRecordKeyMismatch { expected: Digest, actual: Digest },
    ModuleReceiptOwnerMismatch,
    MissingModuleInputProof { detail: &'static str },
    ModuleArtifactsMismatch,
    Receipt(ReceiptError<'a>),
}

impl fmt::Display for NativeError<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidModuleReceipt { detail } => write!(out, "invalid native module receipt: {detail}"),
            Self::ModuleRecordKeyMismatch { expected, actual } => {
                write!(out, "native module key {} disagrees with {}", expected.text(), actual.text())
            }
            Self::ModuleReceiptOwnerMismatch => out.write_str("native module receipt belongs to a different package or source root"),
            Self::MissingModuleInputProof { detail } => write!(out, "missing native module input proof: {detail}"),
            Self::ModuleArtifactsMismatch => out.write_str("native module artifacts disagree with the selected output"),
            Self::Receipt(error) => error.fmt(out),
        }
    }
}

impl core::error::Error for NativeError<'_> {}

fn invalid<'a>(detail: &'static str) -> NativeError<'a> {
    NativeError::InvalidModuleReceipt { detail }
}

#[derive(Debug, PartialEq, Eq)]
pub enum NativeMiss<'a> {
    LegacySchema,
    RequestMismatch,
    InputChanged(InputChanged<'a>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum NativeMatch<'command, 'a> {
    Hit(VerifiedNativeModule<'command, 'a>),
    Miss(NativeMiss<'a>),
}

/// A receipt that holds for this command's input view. The actual artifact bytes still have
/// to match the selection at use time. Neither an on-disk identity nor a decoded selection
/// alone carries this proof.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedNativeModule<'command, 'a> {
    selection: NativeSelection,
    receipt: SealedReceipt<'a>,
    proof: CurrentProof,
    command: core::marker::PhantomData<&'command ()>,
}

impl<'a> VerifiedNativeModule<'_, 'a> {
    pub fn selection(&self) -> NativeSelection { self.selection }
    pub fn receipt(&self) -> &SealedReceipt<'a> { &self.receipt }
    pub fn proof(&self) -> &CurrentProof { &self.proof }
    /// The worker can pass the observed rows to the engine after relinquishing the
    /// command-local proof. The rows alone never authorize another lookup.
    pub fn into_receipt(self) -> SealedReceipt<'a> { self.receipt }
}

/// Read exactly one LF-terminated field. Paths occupy the whole value, so embedded spaces
/// round-trip without trimming or quoting. All fields reject control characters.
fn field<'s, 'a>(rest: &mut &'s str, tag: &'static str) -> Result<&'s str, NativeError<'a>> {
    let (line, tail) = rest.split_once('\n').ok_or(invalid(tag))?;
    *rest = tail;
    line.strip_prefix(tag).and_then(|value| value.strip_prefix(' ')).ok_or(invalid(tag))
}

impl<'s> NativeRequest<'s> {
    fn validate<'a>(&self) -> Result<(), NativeError<'a>> {
        for value in [self.name, self.version, self.target] {
            if value.is_empty() || value.len() > 512 || matches!(value, "." | "..")
                || value.contains(['/', '\\']) || value.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(invalid("bad name, version or target"));
            }
        }
        if let NativeOwner::Checkout { package, root, .. } = self.owner {
            let limit = receipt::DEFAULT_LIMITS.path_bytes;
            if root == "." || receipt::RelPath::new(package, limit).is_err() || receipt::RelPath::new(root, limit).is_err() {
                return Err(invalid("noncanonical checkout package or root source"));
            }
        }
        Ok(())
    }

    fn require_root<'a>(&self, reads: &SealedReceipt<'_>) -> Result<(), NativeError<'a>> {
        if let NativeOwner::Checkout { root, .. } = self.owner {
            let present = reads.rows().iter().any(|row| {
                matches!(&row.subject, receipt::Subject::CheckoutFile(path) if path.as_str() == root)
                    && matches!(row.fact, receipt::Fact::Content(receipt::Answer::Present(_)))
            });
            if !present {
                return Err(NativeError::MissingModuleInputProof { detail: "no positive checkout read for the root source" });
            }
        }
        Ok(())
    }

    fn prefix<'a>(&self, alloc: Alloc<'a>) -> Result<AString<'a>, NativeError<'a>> {
        self.validate()?;
        let mut text = AString::new_in(alloc);
        let kind = match self.kind {
            TargetKind::BuildScript => "build-script",
            TargetKind::ProcMacro => "proc-macro",
        };
        writeln!(text, "{NATIVE_FORMAT}\nkind {kind}\nname {}\nversion {}\ntarget {}\nproducer {}\ninputs {}",
            self.name, self.version, self.target, self.producer.text(), self.inputs.text(),
        ).expect("writing to a string");
        match self.owner {
            NativeOwner::Checkout { package, root, files } => {
                writeln!(text, "checkout-package {package}\nroot {root}\nfiles {}", files.as_ref().map_or("-", Digest::text))
            }
            NativeOwner::Pinned { source } => writeln!(text, "pinned-source {}", source.text()),
        }.expect("writing to a string");
        Ok(text)
    }

    /// A bounded catalog may use this digest as a discovery hint. Only `verify` admits a hit.
    pub fn family<'a>(&self, alloc: Alloc<'a>) -> Result<Digest, NativeError<'a>> {
        Ok(Digest::sha256(self.prefix(alloc)?.as_bytes()))
    }

    /// A discovery hint only. The suffix and storage key have not yet been checked.
    pub fn read_header<'a>(text: &'s str) -> Result<Option<Self>, NativeError<'a>> {
        Ok(Self::parse_prefix(text)?.map(|(request, _)| request))
    }

    fn parse_prefix<'a>(text: &'s str) -> Result<Option<(Self, &'s str)>, NativeError<'a>> {
        if text.len() > NATIVE_IDENTITY_BYTES {
            return Err(invalid("native identity exceeds the byte limit"));
        }
        let (header, mut rest) = text.split_once('\n').ok_or(invalid("missing module header"))?;
        match header {
            LEGACY_NATIVE_SCRIPT | LEGACY_NATIVE_MACRO | FORMAT => return Ok(None),
            NATIVE_FORMAT => {}
            _ => return Err(invalid("unknown native module header")),
        }
        let kind = match field(&mut rest, "kind")? {
            "build-script" => TargetKind::BuildScript,
            "proc-macro" => TargetKind::ProcMacro,
            _ => return Err(invalid("unknown native module kind")),
        };
        let name = field(&mut rest, "name")?;
        let version = field(&mut rest, "version")?;
        let target = field(&mut rest, "target")?;
        let producer = Digest::parse(field(&mut rest, "producer")?).ok_or(invalid("producer digest"))?;
        let inputs = Digest::parse(field(&mut rest, "inputs")?).ok_or(invalid("static inputs digest"))?;
        let owner = if rest.starts_with("checkout-package ") {
            let package = field(&mut rest, "checkout-package")?;
            let root = field(&mut rest, "root")?;
            let files = match field(&mut rest, "files")? {
                "-" => None,
                text => Some(Digest::parse(text).ok_or(invalid("exact checkout revision"))?),
            };
            NativeOwner::Checkout { package, root, files }
        } else {
            let source = Digest::parse(field(&mut rest, "pinned-source")?).ok_or(invalid("pinned source digest"))?;
            NativeOwner::Pinned { source }
        };
        let request = Self { kind, name, version, target, producer, inputs, owner };
        request.validate()?;
        Ok(Some((request, rest)))
    }

    /// Bind the compiler's exact observations before appending the output claim.
    pub fn seal<'a>(
        &self,
        reads: &SealedReceipt<'_>,
        artifacts: NativeArtifacts,
        alloc: Alloc<'a>,
    ) -> Result<NativeIdentity<'a>, NativeError<'a>> {
        let mut text = self.prefix(alloc)?;
        if artifacts.kind() != self.kind || !artifacts.valid() {
            return Err(invalid("artifact kind or transport disagrees with the native request or safety class"));
        }
        // A collector may have been given custom limits. Every published identity must
        // still be readable under the schema's limits.
        if reads.len() > receipt::DEFAULT_LIMITS.rows {
            return Err(invalid("compiler receipt exceeds the module row limit"));
        }
        for row in reads.rows() {
            receipt::validate_row(row, receipt::DEFAULT_LIMITS)
                .map_err(|_| invalid("compiler receipt row exceeds the module field limits"))?;
        }
        self.require_root(reads)?;
        let prefix_len = text.len();
        receipt::write_receipt(&mut text, reads);
        if text.len() - prefix_len > receipt::DEFAULT_LIMITS.bytes {
            return Err(invalid("compiler receipt exceeds the module byte limit"));
        }
        let selection = NativeSelection { key: Digest::sha256(text.as_bytes()), artifacts };
        selection.append_to(&mut text);
        Ok(NativeIdentity { text, selection })
    }

    /// Authenticate the candidate before consulting any of its read names. Only a candidate
    /// for the same request and owner gets to query the current command's input capabilities.
    pub fn verify<'command, 'a>(
        &self,
        key: Digest,
        text: &str,
        current: &'command impl CurrentInputs,
        alloc: Alloc<'a>,
    ) -> Result<NativeMatch<'command, 'a>, NativeError<'a>> {
        self.validate()?;
        let Some(record) = open_native(key, text, alloc)? else {
            return Ok(NativeMatch::Miss(NativeMiss::LegacySchema));
        };
        let candidate = record.request;
        if candidate.kind != self.kind || candidate.name != self.name || candidate.version != self.version
            || candidate.target != self.target || candidate.producer != self.producer || candidate.inputs != self.inputs
        {
            return Ok(NativeMatch::Miss(NativeMiss::RequestMismatch));
        }
        match (self.owner, candidate.owner) {
            (NativeOwner::Checkout { package, root, .. }, NativeOwner::Checkout { package: other, root: other_root, .. })
                if package == other && root == other_root => {}
            (NativeOwner::Pinned { .. }, NativeOwner::Pinned { .. }) => {}
            _ => return Err(NativeError::ModuleReceiptOwnerMismatch),
        }
        if self.owner != candidate.owner {
            return Ok(NativeMatch::Miss(NativeMiss::RequestMismatch));
        }
        match receipt::replay(&record.receipt, current, alloc).map_err(NativeError::Receipt)? {
            receipt::Replay::Miss(changed) => Ok(NativeMatch::Miss(NativeMiss::InputChanged(changed))),
            receipt::Replay::Holds(proof) => Ok(NativeMatch::Hit(VerifiedNativeModule {
                selection: record.selection, receipt: record.receipt, proof, command: core::marker::PhantomData,
            })),
        }
    }
}

struct OpenedNative<'s, 'a> {
    request: NativeRequest<'s>,
    receipt: SealedReceipt<'a>,
    selection: NativeSelection,
}

fn open_native<'s, 'a>(
    key: Digest,
    text: &'s str,
    alloc: Alloc<'a>,
) -> Result<Option<OpenedNative<'s, 'a>>, NativeError<'a>> {
    let Some((request, rest)) = NativeRequest::parse_prefix(text)? else { return Ok(None) };
    let (rows, outputs) = rest.strip_suffix('\n').and_then(|body| body.rsplit_once('\n'))
        .ok_or(invalid("missing compiler receipt or outputs"))?;
    let hex = outputs.strip_prefix("outputs ").ok_or(invalid("missing native output claim"))?;
    let wire = blaze_hex::decode_lower_array::<NATIVE_SELECTION_BYTES>(hex.as_bytes())
        .map_err(|_| invalid("invalid output encoding"))?;
    let selection = NativeSelection::decode(&wire).ok_or(invalid("invalid native output claim"))?;
    if selection.kind() != request.kind {
        return Err(invalid("native output kind disagrees with its request"));
    }
    // Keep the last newline of the receipt in the exact byte range the compiler hashed.
    let inputs_len = text.len() - outputs.len() - 1;
    let actual = Digest::sha256(&text.as_bytes()[..inputs_len]);
    for expected in [key, selection.key()] {
        if expected != actual {
            return Err(NativeError::ModuleRecordKeyMismatch { expected, actual });
        }
    }
    let receipt = receipt::decode(&rest[..rows.len() + 1], receipt::DEFAULT_LIMITS, alloc).map_err(NativeError::Receipt)?;
    request.require_root(&receipt)?;
    Ok(Some(OpenedNative { request, receipt, selection }))
}

#[cfg(test)]
#[path = "module_record_tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn identity(files: &str) -> Identity<'_> {
        Identity { name: "package_b", version: "0.1.0", source: Source::Checkout { files }, dependencies: Digest::parse(OLD).unwrap(), features: &["a", "b"], toolchain: "nightly" }
    }

    #[test]
    fn checkout_module_reads_exact_revision_and_round_trips_proof() {
        let ask = Request { identity: identity(NEW), runner: Runner::Wasi { shim: "shim", recipe: "recipe" } };
        let record = |files| std::format!("{}shim shim\n{} recipe\nbuilder bootstrap\n", identity(files), crate::wasi_std::IDENTITY_FIELD);
        let old = record(OLD);
        let new = record(NEW);
        let accepted: std::vec::Vec<_> = [old.as_str(), new.as_str()].into_iter().filter(|record| ask.accepts(record)).collect();
        assert_eq!(accepted, [new.as_str()]);
        assert!(!ask.accepts(&std::format!("{old}files {NEW}\n")));
        assert!(!ask.accepts(&record(NEW).replace("deps a", "deps b")));
        assert!(!ask.accepts(&record(NEW).replace("features a,b", "features b,a")));
        let proof = Selected::from_lookup(Digest::parse(OLD).unwrap(), Executable::Wasm, Digest::parse(NEW).unwrap());
        let encoded = proof.encode();
        assert_eq!(Selected::decode(&encoded), Some(proof));
        let mut invalid = encoded;
        invalid[1] = b'/';
        assert!(Selected::decode(&invalid).is_none());
    }
}
