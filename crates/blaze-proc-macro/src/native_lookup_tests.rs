//! Exercise discovery, replay and the exact publication check against real directories.

use core::cell::Cell;
use std::{fs, os::unix::fs::symlink, path::PathBuf};

use blaze_build_script::{
    module_record::{LEGACY_NATIVE_SCRIPT, NativeIdentity, NativeOwner},
    receipt::{Answer, DEFAULT_LIMITS, EnvAnswer, ReceiptError, ReceiptSink, RelPath, Row, Subject, Text, UnitKey},
};
use blaze_core::temp::TempDir;

use super::*;

const SCRIPT: &[u8] = b"script bytes";
const LIBRARY: &[u8] = b"native library";
const EXPORTS: &[u8] = b"0 derive Export\n";
const DECLS: &[u8] = b"__declarations\n";

fn alloc() -> Alloc<'static> { blaze_own::testing::heap().alloc() }

fn request(kind: TargetKind) -> NativeRequest<'static> {
    NativeRequest {
        kind,
        name: "example",
        version: "1.0.0",
        target: "aarch64-apple-darwin",
        inputs: Digest::sha256(b"graph and probes"),
        producer: Digest::sha256(b"compiler"),
        owner: NativeOwner::Pinned { source: Digest::sha256(b"source") },
    }
}

struct View {
    reads: Cell<usize>,
    file: Option<Digest>,
}

impl View {
    fn current() -> Self {
        Self { reads: Cell::new(0), file: Some(Digest::checkout_file(b"current")) }
    }
}

impl CurrentInputs for View {
    fn content<'a>(&self, _: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
        self.reads.set(self.reads.get() + 1);
        self.file.map(Answer::Present).ok_or(ReceiptError::MissingProof { detail: "file" })
    }

    fn env<'a>(&self, _: UnitKey<'a>, _: Text<'a>) -> Result<EnvAnswer, ReceiptError<'a>> {
        Err(ReceiptError::MissingProof { detail: "environment" })
    }

    fn record<'a>(&self, _: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
        Err(ReceiptError::MissingProof { detail: "record" })
    }
}

fn seal(ask: NativeRequest<'_>, file: Option<&[u8]>, transport: bool) -> NativeIdentity<'static> {
    let mut reads = ReceiptSink::new(alloc(), DEFAULT_LIMITS);
    if let Some(bytes) = file {
        let path = RelPath::new("build.rs", DEFAULT_LIMITS.path_bytes).unwrap();
        reads.record(Row::checkout_read(path, Digest::checkout_file(bytes))).unwrap();
    }
    let safety = NativeSafety::VerifiedSafe { closure_proof: blaze_ids::ContentId([7; 32]) };
    let outputs = match ask.kind {
        TargetKind::BuildScript => NativeArtifacts::BuildScript {
            binary: Digest::sha256(SCRIPT),
            dylib: transport.then(|| Digest::sha256(LIBRARY)),
            traced: transport,
            safety,
        },
        TargetKind::ProcMacro => NativeArtifacts::ProcMacro {
            dylib: Digest::sha256(LIBRARY),
            macros: Digest::sha256(EXPORTS),
            decls: Digest::sha256(DECLS),
            safety,
        },
    };
    ask.seal(&reads.seal().unwrap(), outputs, alloc()).unwrap()
}

fn install(store: &Path, id: &NativeIdentity<'_>) -> PathBuf {
    let selected = id.selection();
    let (scope, image, marker, bytes) = match selected.kind() {
        TargetKind::BuildScript => ("build-script", "script.bin", "bin-sha256", SCRIPT),
        TargetKind::ProcMacro => ("proc-macro", NATIVE_MODULE_FILE, MODULE_DIGEST, LIBRARY),
    };
    let path = store.join(scope).join("modules").join(id.key().text());
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join(IDENTITY), id.text()).unwrap();
    fs::write(path.join(SAFETY_MARKER_FILE), selected.artifacts().safety().to_string()).unwrap();
    fs::write(path.join(image), bytes).unwrap();
    fs::write(path.join(marker), format!("{}\n", selected.digest().text())).unwrap();
    match selected.artifacts() {
        NativeArtifacts::BuildScript { dylib, traced, .. } => {
            if dylib.is_some() {
                fs::write(path.join(INPROC_SCRIPT_LIB_FILE), LIBRARY).unwrap();
            }
            if traced {
                fs::write(path.join(COMPTIME_TRACED_MARKER_FILE), b"1\n").unwrap();
            }
        }
        NativeArtifacts::ProcMacro { .. } => {
            fs::write(path.join("macros"), EXPORTS).unwrap();
            fs::write(path.join("decls"), DECLS).unwrap();
        }
    }
    path
}

#[test]
fn only_current_receipts_compete_and_selected_reopens_exactly_one_record() {
    let store = TempDir::for_test("native-lookup-current-");
    let ask = request(TargetKind::BuildScript);
    let view = View::current();
    assert!(lookup(&store, &ask, &view, alloc()).unwrap().is_none());
    let stale = seal(ask, Some(b"previous"), false);
    let old = install(&store, &stale);
    fs::remove_file(old.join("script.bin")).unwrap();
    assert!(lookup(&store, &ask, &view, alloc()).unwrap().is_none());
    let other = NativeRequest { inputs: Digest::sha256(b"other graph"), ..ask };
    install(&store, &seal(other, Some(b"previous"), false));
    let current = seal(ask, Some(b"current"), false);
    install(&store, &current);
    view.reads.set(0);
    let hit = lookup(&store, &ask, &view, alloc()).unwrap().unwrap();
    assert_eq!(hit.selection(), current.selection());
    assert_eq!(hit.proof().rows(), 1);
    assert_eq!(view.reads.get(), 2);
    let second = seal(ask, None, false);
    let dir = install(&store, &second);
    assert!(matches!(lookup(&store, &ask, &view, alloc()), Err(LookupError::AmbiguousVerifiedModule { .. })));
    fs::write(dir.join("script.bin"), b"wrong").unwrap();
    assert!(matches!(lookup(&store, &ask, &view, alloc()), Err(LookupError::Invalid { file: "bin-sha256", .. })));
    let before = view.reads.get();
    check_selected(&store, hit.selection(), alloc()).unwrap();
    assert_eq!(view.reads.get(), before);
}

#[test]
fn checkout_revisions_with_identical_script_bytes_reopen_their_own_proof() {
    let store = TempDir::for_test("native-lookup-revisions-");
    let package = TempDir::for_test("native-lookup-checkout-");
    fs::create_dir(package.join("src")).unwrap();
    fs::write(package.join("Cargo.toml"), "[package]\nname = \"example\"\nversion = \"1.0.0\"\n").unwrap();
    fs::write(package.join("src/lib.rs"), "pub fn unrelated() {}").unwrap();
    let revision = |script: &[u8]| {
        fs::write(package.join("build.rs"), script).unwrap();
        let files = crate::script_unit::script_files_digest(&package, "build.rs").unwrap();
        NativeRequest {
            owner: NativeOwner::Checkout { package: ".", root: "build.rs", files: Some(Digest::parse(&files).unwrap()) },
            ..request(TargetKind::BuildScript)
        }
    };
    let old = b"fn main() {} // A";
    let new = b"fn main() {} // B";
    let first = seal(revision(old), Some(old), false);
    let first_dir = install(&store, &first);
    let second = seal(revision(new), Some(new), false);
    let second_dir = install(&store, &second);
    assert_ne!(first.key(), second.key());
    assert_eq!(first.selection().digest(), second.selection().digest());
    let unknown = b"fn main() {} // C";
    let view = View { reads: Cell::new(0), file: Some(Digest::checkout_file(unknown)) };
    assert!(lookup(&store, &revision(unknown), &view, alloc()).unwrap().is_none());
    assert_eq!(view.reads.get(), 0);
    for (script, identity, dir) in [(old, &first, &first_dir), (new, &second, &second_dir), (old, &first, &first_dir)] {
        let ask = revision(script);
        // The script's own sources and recorded reads decide reuse. An unrelated
        // library edit must not change the request, even when reverting to an old script.
        fs::write(package.join("src/lib.rs"), script).unwrap();
        assert_eq!(revision(script), ask);
        let view = View { reads: Cell::new(0), file: Some(Digest::checkout_file(script)) };
        let hit = lookup(&store, &ask, &view, alloc()).unwrap().unwrap();
        assert_eq!(view.reads.get(), 1);
        let selected = NativeSelection::decode(&hit.selection().encode()).unwrap();
        assert_eq!(selected, identity.selection());
        let text = fs::read_to_string(dir.join(IDENTITY)).unwrap();
        let (checked, reads) = selected.check_identity(&text, alloc()).unwrap();
        assert_eq!(checked, ask);
        assert_eq!(reads.len(), 1);
        check_selected(&store, selected, alloc()).unwrap();
        assert_eq!(fs::read(dir.join("script.bin")).unwrap().as_slice(), SCRIPT);
    }
}

#[test]
fn recognized_legacy_is_a_miss_but_corrupt_current_identity_or_missing_proof_is_fatal() {
    let store = TempDir::for_test("native-lookup-identity-");
    let ask = request(TargetKind::BuildScript);
    let view = View::current();
    let id = seal(ask, Some(b"current"), false);
    let dir = install(&store, &id);
    let identity = dir.join(IDENTITY);
    for header in [LEGACY_NATIVE_SCRIPT, "blaze build-script module wasm64 8"] {
        fs::write(&identity, format!("{header}\n")).unwrap();
        assert!(lookup(&store, &ask, &view, alloc()).unwrap().is_none());
        assert!(check_selected(&store, id.selection(), alloc()).is_err());
    }
    fs::write(&identity, id.text().split_once("outputs ").unwrap().0).unwrap();
    assert!(matches!(lookup(&store, &ask, &view, alloc()), Err(LookupError::Record { .. })));
    fs::write(&identity, id.text()).unwrap();
    let missing = View { file: None, reads: Cell::new(0) };
    assert!(matches!(lookup(&store, &ask, &missing, alloc()),
        Err(LookupError::Record { error: NativeError::Receipt(ReceiptError::MissingProof { .. }), .. })));
    let wrong = dir.with_file_name(Digest::sha256(b"wrong key").text());
    fs::rename(&dir, &wrong).unwrap();
    assert!(matches!(lookup(&store, &ask, &view, alloc()),
        Err(LookupError::Record { error: NativeError::ModuleRecordKeyMismatch { .. }, .. })));
    assert_eq!(view.reads.get(), 0);
    assert!(check_selected(&store, id.selection(), alloc()).is_err());
}

#[test]
fn wrong_checkout_owner_is_never_filtered_as_an_unrelated_family() {
    let store = TempDir::for_test("native-lookup-owner-");
    let ask = request(TargetKind::BuildScript);
    let owner = NativeOwner::Checkout { package: ".", root: "build.rs", files: None };
    install(&store, &seal(NativeRequest { owner, ..ask }, Some(b"current"), false));
    let view = View::current();
    assert!(matches!(lookup(&store, &ask, &view, alloc()),
        Err(LookupError::Record { error: NativeError::ModuleReceiptOwnerMismatch, .. })));
    assert_eq!(view.reads.get(), 0);
}

#[test]
fn exact_winner_requires_the_same_safety_and_every_script_transport() {
    let store = TempDir::for_test("native-lookup-script-");
    let ask = request(TargetKind::BuildScript);
    let plain = seal(ask, None, false);
    let both = seal(ask, None, true);
    assert_eq!(plain.key(), both.key());
    let dir = install(&store, &both);
    check_selected(&store, both.selection(), alloc()).unwrap();
    assert!(check_selected(&store, plain.selection(), alloc()).is_err());
    fs::write(dir.join(IDENTITY), plain.text()).unwrap();
    assert!(check_selected(&store, plain.selection(), alloc()).is_err());
    for file in [SAFETY_MARKER_FILE, INPROC_SCRIPT_LIB_FILE, "script.bin", "bin-sha256"] {
        install(&store, &both);
        fs::write(dir.join(file), b"native-ffi\n").unwrap();
        assert!(check_selected(&store, both.selection(), alloc()).is_err(), "{file}");
    }
    install(&store, &both);
    fs::remove_file(dir.join(COMPTIME_TRACED_MARKER_FILE)).unwrap();
    assert!(check_selected(&store, both.selection(), alloc()).is_err());
}

#[test]
fn coherent_replacement_bytes_and_marker_are_refused_by_the_selection() {
    let replacement = b"coherently replaced script binary";
    let store = TempDir::for_test("native-selection-replacement-");
    let ask = request(TargetKind::BuildScript);
    let identity = seal(ask, None, false);
    let selected = identity.selection();
    let dir = install(&store, &identity);

    // The original bytes and marker form a valid publication.
    check_selected(&store, selected, alloc()).unwrap();

    // A replacement can keep its own byte/marker pair internally consistent, but it still
    // changes the artifact digest authenticated by the persisted NativeSelection.
    fs::write(dir.join("script.bin"), replacement).unwrap();
    fs::write(dir.join("bin-sha256"), format!("{}\n", Digest::sha256(replacement).text())).unwrap();

    assert!(matches!(
        check_selected(&store, selected, alloc()),
        Err(LookupError::Record { key, error: NativeError::ModuleArtifactsMismatch })
            if key == selected.key()
    ));
}

#[test]
fn proc_macro_exports_declarations_dylib_and_marker_are_authenticated() {
    let store = TempDir::for_test("native-lookup-macro-");
    let ask = request(TargetKind::ProcMacro);
    let id = seal(ask, None, false);
    let view = View::current();
    let dir = install(&store, &id);
    let hit = lookup(&store, &ask, &view, alloc()).unwrap().unwrap();
    assert_eq!(hit.selection(), id.selection());
    for file in ["macros", "decls", NATIVE_MODULE_FILE, MODULE_DIGEST, "dylib-sha256"] {
        install(&store, &id);
        fs::write(dir.join(file), b"changed\n").unwrap();
        assert!(check_selected(&store, id.selection(), alloc()).is_err(), "{file}");
        assert!(lookup(&store, &ask, &view, alloc()).is_err(), "{file}");
    }
}

#[test]
fn late_macro_registration_keeps_the_admitted_exports_and_refuses_replacement() {
    use crate::hook::{ComptimePatch, ProcMacros, ProcMacrosOpts, crate_key};
    use crate::host::{Limits, Runtime};
    use crate::module::{ModuleError, ProcMacroExecTier, read_selected};
    use crate::record::DirStore;

    let store = TempDir::for_test("native-macro-registration-");
    let ask = request(TargetKind::ProcMacro);
    let id = seal(ask, Some(b"current"), false);
    let dir = install(&store, &id);
    let runtime = Runtime::new(blaze_own::testing::heap()).unwrap();
    let io = bstd::io::Io::sim(1);
    let root = io.need_fs().unwrap().root();
    let expansions = DirStore::expansions(io.spawner(), io.boot().ok(), &root);
    let mut hook = ProcMacros::new(ProcMacrosOpts {
        runtime: &runtime, store: &expansions, limits: Limits::STANDARD, comptime_patch: ComptimePatch::Off,
    });
    let slot = hook.reserve_macro();
    let view = View::current();
    let hit = lookup(&store, &ask, &view, alloc()).unwrap().unwrap();
    let key = crate_key(hit.selection().key().text());
    assert!(hook.key_at(slot).is_none());
    assert!(hook.selection_at(slot).is_none());
    assert!(hook.exports(key).unwrap().is_none());

    let record = read_selected(&store, hit.selection(), alloc()).unwrap();
    assert_eq!(record.name, ask.name);
    assert_eq!(record.version, ask.version);
    assert_eq!(record.decls, "__declarations");
    fs::write(dir.join("macros"), b"0 derive Replaced\n").unwrap();
    fs::write(dir.join(SAFETY_MARKER_FILE), b"native-ffi\n").unwrap();
    assert!(matches!(read_selected(&store, hit.selection(), alloc()), Err(ModuleError::InvalidSelection { .. })));
    assert_eq!(record.exec_tier().unwrap(), ProcMacroExecTier::InProcVerifiedSafe);
    hook.publish_selected(slot, record).unwrap();
    assert_eq!(hook.key_at(slot), Some(key));
    assert_eq!(hook.selection_at(slot), Some(hit.selection()));
    let exports = hook.exports(key).unwrap().unwrap();
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].name, "Export");

    let next = seal(ask, Some(b"updated"), false);
    install(&store, &next);
    let replacement = read_selected(&store, next.selection(), alloc()).unwrap();
    assert!(matches!(hook.publish_selected(slot, replacement), Err(ModuleError::InvalidSelection { .. })));
    assert_eq!(hook.key_at(slot), Some(key));
    assert_eq!(hook.selection_at(slot), Some(hit.selection()));
    assert!(hook.exports(crate_key(next.key().text())).unwrap().is_none());
}

#[test]
fn reject_symlinks_even_when_their_targets_hold_exact_bytes_and_charge_all_entries() {
    let store = TempDir::for_test("native-lookup-confined-");
    let ask = request(TargetKind::BuildScript);
    let id = seal(ask, None, false);
    let dir = install(&store, &id);
    let modules = catalog(&store, ask.kind).unwrap();
    assert_eq!(modules.keys(1, alloc()).unwrap().len(), 1);
    fs::write(dir.with_file_name(".hidden"), b"").unwrap();
    assert!(matches!(modules.keys(1, alloc()), Err(LookupError::Limit { limit: 1, .. })));
    let image = dir.join("script.bin");
    let outside = store.join("other.bin");
    fs::rename(&image, &outside).unwrap();
    symlink(&outside, &image).unwrap();
    assert!(check_selected(&store, id.selection(), alloc()).is_err());
    let moved = store.join("other-module");
    fs::rename(&dir, &moved).unwrap();
    symlink(&moved, &dir).unwrap();
    assert!(matches!(lookup(&store, &ask, &View::current(), alloc()),
        Err(LookupError::Io { file: "directory", .. })));
}

#[test]
fn only_matching_static_requests_count_toward_the_64_candidate_limit() {
    let store = TempDir::for_test("native-lookup-bound-");
    let ask = request(TargetKind::BuildScript);
    let view = View::current();
    let other = NativeRequest { inputs: Digest::sha256(b"another graph"), ..ask };
    install(&store, &seal(other, None, false));
    for revision in 0u8..64 {
        install(&store, &seal(ask, Some(&[revision]), false));
    }
    assert!(lookup(&store, &ask, &view, alloc()).unwrap().is_none());
    assert_eq!(view.reads.get(), 64);
    install(&store, &seal(ask, Some(&[64]), false));
    assert_eq!(lookup(&store, &ask, &view, alloc()),
        Err(LookupError::NativeReceiptLimit { family: ask.family(alloc()).unwrap(), limit: 64 }));
}

#[test]
fn streamed_bytes_and_identity_limits_are_checked_before_growth() {
    let store = TempDir::for_test("native-lookup-bounds-");
    let ask = request(TargetKind::BuildScript);
    let id = seal(ask, None, false);
    let path = install(&store, &id);
    let dir = catalog(&store, ask.kind).unwrap().candidate(id.key()).unwrap();
    let bytes = AVec::from_elem_in(0x5a, CHUNK + 3, alloc());
    fs::write(path.join("script.bin"), bytes.as_slice()).unwrap();
    let mut scratch = Scratch::new(alloc());
    scratch.artifacts = Budget::new("test artifact bytes", bytes.len());
    assert_eq!(scratch.digest(&dir.file("script.bin").unwrap(), ARTIFACT_BYTES).unwrap(),
        Digest::sha256(bytes.as_slice()));
    assert!(matches!(scratch.marker(&dir.file("bin-sha256").unwrap()), Err(LookupError::Limit { .. })));
    let identity = fs::File::create(path.join(IDENTITY)).unwrap();
    identity.set_len((NATIVE_IDENTITY_BYTES + 1) as u64).unwrap();
    assert!(matches!(lookup(&store, &ask, &View::current(), alloc()),
        Err(LookupError::Limit { resource: IDENTITY, limit: NATIVE_IDENTITY_BYTES })));
}
