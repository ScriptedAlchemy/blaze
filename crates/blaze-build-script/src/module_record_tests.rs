//! Native module identity and selection checks through the compiler receipt codec.

use core::cell::Cell;

use super::*;
use crate::receipt::{Answer, DEFAULT_LIMITS, EnvAnswer, Fact, ReceiptSink, RelPath, Row, Subject, Text, UnitKey};

fn alloc() -> Alloc<'static> { blaze_own::testing::heap().alloc() }

fn request() -> NativeRequest<'static> {
    NativeRequest {
        kind: TargetKind::BuildScript,
        name: "example-sys",
        version: "1.0.0",
        target: "aarch64-apple-darwin",
        producer: Digest::sha256(b"compiler"),
        inputs: Digest::sha256(b"toolchain, graph, profile and probe inputs"),
        owner: NativeOwner::Checkout { package: ".", root: "build.rs", files: None },
    }
}

fn script() -> NativeArtifacts {
    NativeArtifacts::BuildScript {
        binary: Digest::sha256(b"script.bin"),
        dylib: None,
        traced: false,
        safety: NativeSafety::VerifiedSafe { closure_proof: ContentId([3; 32]) },
    }
}

fn path(text: &'static str) -> RelPath<'static> {
    RelPath::new(text, DEFAULT_LIMITS.path_bytes).unwrap()
}

fn inputs(asset: &[u8]) -> SealedReceipt<'static> {
    let mut sink = ReceiptSink::new(alloc(), DEFAULT_LIMITS);
    let unit = UnitKey::new("checkout@./build.rs#host", DEFAULT_LIMITS.unit_bytes).unwrap();
    sink.record(Row::checkout_read(path("build.rs"), Digest::checkout_file(b"fn main() {}"))).unwrap();
    sink.record(Row::checkout_read(path("assets/switch file"), Digest::checkout_file(asset))).unwrap();
    sink.record(Row::checkout_absent(path("src/x/mod.rs"))).unwrap();
    sink.record(Row::compile_env(unit.clone(), "SWITCH", EnvAnswer::Unset)).unwrap();
    sink.record(Row::producer_output(unit, Digest::sha256(b"producer output"))).unwrap();
    sink.seal().unwrap()
}

struct View {
    facts: SealedReceipt<'static>,
    reads: Cell<usize>,
}

impl View {
    fn new(facts: SealedReceipt<'static>) -> Self { Self { facts, reads: Cell::new(0) } }

    fn fact(&self, subject: &Subject<'_>) -> Option<Fact> {
        self.reads.set(self.reads.get() + 1);
        self.facts.rows().iter().find(|row| row.subject == *subject).map(|row| row.fact)
    }
}

impl CurrentInputs for View {
    fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
        match self.fact(subject) {
            Some(Fact::Content(answer)) => Ok(answer),
            _ => Err(ReceiptError::MissingProof { detail: "file" }),
        }
    }

    fn env<'a>(&self, unit: UnitKey<'a>, name: Text<'a>) -> Result<EnvAnswer, ReceiptError<'a>> {
        match self.fact(&Subject::CompileEnv { unit, name }) {
            Some(Fact::Env(answer)) => Ok(answer),
            _ => Err(ReceiptError::MissingProof { detail: "environment" }),
        }
    }

    fn record<'a>(&self, subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
        match self.fact(subject) {
            Some(Fact::Record(answer)) => Ok(answer),
            _ => Err(ReceiptError::MissingProof { detail: "producer output" }),
        }
    }
}

#[test]
fn only_the_current_compiler_receipt_holds_even_when_the_request_stands() {
    let request = request();
    let old = request.seal(&inputs(b"old"), script(), alloc()).unwrap();
    let current = View::new(inputs(b"new"));
    let new = request.seal(&current.facts, script(), alloc()).unwrap();
    assert_ne!(old.key(), new.key());
    assert_eq!(NativeRequest::read_header(new.text()).unwrap(), Some(request));
    assert_eq!(new.key(), Digest::sha256(new.text().rsplit_once("outputs ").unwrap().0.as_bytes()));
    let NativeMatch::Miss(NativeMiss::InputChanged(change)) =
        request.verify(old.key(), old.text(), &current, alloc()).unwrap() else { panic!("stale candidate admitted") };
    assert_eq!(change.subject, Subject::CheckoutFile(path("assets/switch file")));
    current.reads.set(0);
    let NativeMatch::Hit(hit) = request.verify(new.key(), new.text(), &current, alloc()).unwrap() else {
        panic!("the current receipt must hold");
    };
    assert_eq!(hit.selection(), new.selection());
    assert_eq!(hit.receipt(), &current.facts);
    assert_eq!(hit.proof().rows(), current.facts.len());
    let (opened, reads) = hit.selection().check_identity(new.text(), alloc()).unwrap();
    assert_eq!(opened, request);
    assert_eq!(&reads, hit.receipt());
    assert_eq!(current.reads.get(), current.facts.len(), "no second replay on artifact open");
}

#[test]
fn wrong_key_owner_or_static_request_never_queries_untrusted_read_names() {
    let request = request();
    let current = View::new(inputs(b"new"));
    let id = request.seal(&current.facts, script(), alloc()).unwrap();
    let wrong = Digest::sha256(b"another record");
    assert!(matches!(request.verify(wrong, id.text(), &current, alloc()), Err(NativeError::ModuleRecordKeyMismatch { .. })));
    for owner in [
        NativeOwner::Checkout { package: "other", root: "build.rs", files: None },
        NativeOwner::Checkout { package: ".", root: "other.rs", files: None },
        NativeOwner::Pinned { source: wrong },
    ] {
        let ask = NativeRequest { owner, ..request };
        assert_eq!(ask.verify(id.key(), id.text(), &current, alloc()), Err(NativeError::ModuleReceiptOwnerMismatch));
    }
    for ask in [
        NativeRequest { inputs: wrong, ..request },
        NativeRequest { producer: wrong, ..request },
        NativeRequest { target: "x86_64-unknown-linux-gnu", ..request },
        NativeRequest { owner: NativeOwner::Checkout { package: ".", root: "build.rs", files: Some(wrong) }, ..request },
    ] {
        assert_ne!(ask.family(alloc()).unwrap(), request.family(alloc()).unwrap());
        assert_eq!(ask.verify(id.key(), id.text(), &current, alloc()), Ok(NativeMatch::Miss(NativeMiss::RequestMismatch)));
    }
    assert_eq!(current.reads.get(), 0);
}

#[test]
fn previous_native_module_formats_miss_before_receipt_replay() {
    let request = request();
    let current = View::new(inputs(b"new"));
    let id = request.seal(&current.facts, script(), alloc()).unwrap();
    // Freeze the actual old headers here, independent of the reader's constants.
    for header in ["blaze build-script module 3", "blaze build-script module native 1", "blaze proc-macro module native 1"] {
        let legacy = std::format!("{header}\nbuilder blaze-native\n");
        assert_eq!(request.verify(id.key(), &legacy, &current, alloc()), Ok(NativeMatch::Miss(NativeMiss::LegacySchema)));
    }
    assert_eq!(current.reads.get(), 0);
    assert!(matches!(request.verify(id.key(), id.text(), &current, alloc()), Ok(NativeMatch::Hit(_))));
    assert_eq!(current.reads.get(), current.facts.len());
}

#[test]
fn a_checkout_root_requires_positive_proof_and_unobserved_is_not_absent() {
    let request = request();
    let empty = View::new(ReceiptSink::new(alloc(), DEFAULT_LIMITS).seal().unwrap());
    let mut negative = ReceiptSink::new(alloc(), DEFAULT_LIMITS);
    negative.record(Row::checkout_absent(path("build.rs"))).unwrap();
    for reads in [&empty.facts, &negative.seal().unwrap()] {
        assert!(matches!(request.seal(reads, script(), alloc()), Err(NativeError::MissingModuleInputProof { .. })));
    }
    for package in ["", "..", "x/../y", "/host", "x\nroot injected"] {
        let owner = NativeOwner::Checkout { package, root: "build.rs", files: None };
        let bad = NativeRequest { owner, ..request };
        assert!(matches!(bad.seal(&inputs(b""), script(), alloc()), Err(NativeError::InvalidModuleReceipt { .. })));
    }
    let id = request.seal(&inputs(b""), script(), alloc()).unwrap();
    assert!(matches!(request.verify(id.key(), id.text(), &empty, alloc()), Err(NativeError::Receipt(ReceiptError::MissingProof { .. }))));
}

#[test]
fn output_changes_conflict_at_the_same_input_key_and_cannot_upgrade_a_selected_tier() {
    let ask = request();
    let reads = inputs(b"same");
    let id = ask.seal(&reads, script(), alloc()).unwrap();
    let selected = id.selection();
    let binary = selected.digest();
    let safety = script().safety();
    let dylib = Some(Digest::sha256(b"script.dylib"));
    for changed in [
        NativeArtifacts::BuildScript { binary, dylib, traced: false, safety },
        NativeArtifacts::BuildScript { binary, dylib: None, traced: true, safety },
        NativeArtifacts::BuildScript { binary, dylib: None, traced: false, safety: NativeSafety::NativeFfi },
        NativeArtifacts::BuildScript { binary: Digest::sha256(b"new"), dylib: None, traced: false, safety },
    ] {
        let other = ask.seal(&reads, changed, alloc()).unwrap();
        assert_eq!(other.key(), id.key());
        assert_ne!(other.selection(), selected);
        assert_eq!(NativeSelection::decode(&other.selection().encode()), Some(other.selection()));
        assert_eq!(selected.check_identity(other.text(), alloc()), Err(NativeError::ModuleArtifactsMismatch));
    }
    let invalid = NativeArtifacts::BuildScript { binary, dylib, traced: false, safety: NativeSafety::MemUnsafeOnly };
    assert!(ask.seal(&reads, invalid, alloc()).is_err());
    assert_eq!(NativeSafety::parse_marker("verified-safe\n"), None);
    for tier in [safety, NativeSafety::NativeFfi, NativeSafety::MemUnsafeOnly] {
        assert_eq!(NativeSafety::parse_marker(&tier.to_string()), Some(tier));
    }
}

#[test]
fn pinned_macro_binds_library_exports_and_declarations_with_zero_or_more_mutable_reads() {
    let owner = NativeOwner::Pinned { source: Digest::sha256(b"source pin") };
    let ask = NativeRequest { owner, kind: TargetKind::ProcMacro, ..request() };
    let dylib = Digest::sha256(b"module.dylib");
    let macros = Digest::sha256(b"0 derive Export\n");
    let decls = Digest::sha256(b"__macro_decls\n");
    let safety = NativeSafety::MemUnsafeOnly;
    let artifacts = NativeArtifacts::ProcMacro { dylib, macros, decls, safety };
    let current = View::new(ReceiptSink::new(alloc(), DEFAULT_LIMITS).seal().unwrap());
    let id = ask.seal(&current.facts, artifacts, alloc()).unwrap();
    let NativeMatch::Hit(hit) = ask.verify(id.key(), id.text(), &current, alloc()).unwrap() else { panic!("pinned-only hit") };
    assert_eq!(hit.selection().digest(), dylib);
    assert_eq!(NativeSelection::decode(&hit.selection().encode()), Some(id.selection()));
    assert!(ask.seal(&current.facts, script(), alloc()).is_err());
    let changed = Digest::sha256(b"other");
    for actual in [
        NativeArtifacts::ProcMacro { dylib: changed, macros, decls, safety },
        NativeArtifacts::ProcMacro { dylib, macros: changed, decls, safety },
        NativeArtifacts::ProcMacro { dylib, macros, decls: changed, safety },
    ] {
        assert_eq!(hit.selection().check_artifacts(actual), Err(NativeError::ModuleArtifactsMismatch));
    }
    let dependency = ask.seal(&inputs(b"mutable"), artifacts, alloc()).unwrap();
    assert_ne!(id.key(), dependency.key());
    assert!(ask.verify(dependency.key(), dependency.text(), &current, alloc()).is_err());
}

#[test]
fn malformed_current_schema_is_a_hard_error_even_under_a_recomputed_input_key() {
    let ask = request();
    let current = View::new(inputs(b"asset"));
    for rows in [
        "",
        "blaze native compiler receipt 1 rows 0\n",
        "blaze native compiler receipt 1 rows 1\nunknown subject\n",
        "blaze native compiler receipt 1 rows 1\ncheckout-absent ../build.rs\n",
        "blaze native compiler receipt 1 rows 2\ncheckout-absent x\ncheckout-absent x\n",
        "blaze native compiler receipt 1 rows 1\ncheckout-read bad-digest build.rs\n",
    ] {
        let mut text = ask.prefix(alloc()).unwrap();
        text.push_str(rows);
        let key = Digest::sha256(text.as_bytes());
        NativeSelection { key, artifacts: script() }.append_to(&mut text);
        assert!(ask.verify(key, text.as_str(), &current, alloc()).is_err(), "{rows}");
    }
    let id = ask.seal(&current.facts, script(), alloc()).unwrap();
    for bad in [
        id.text().replace("kind build-script", "kind proc-macro"),
        id.text().replace("checkout-package .", "checkout-package .\ncheckout-package ."),
        id.text().replace("root build.rs", "root ../build.rs"),
        id.text().replace("outputs ", "outputs 00"),
        id.text().trim_end().to_owned(),
    ] {
        assert!(ask.verify(id.key(), &bad, &current, alloc()).is_err());
    }
    assert_eq!(current.reads.get(), 0);
    let mut wire = id.selection().encode();
    for i in 0..wire.len() {
        wire[i] ^= 1;
        assert!(NativeSelection::decode(&wire).is_none(), "changed selection byte {i}");
        wire[i] ^= 1;
    }
}
