//! Which read an include asks of the crate's texts (resolve.rs `Host::include`): `include!` of
//! items reads a module file ([`SourceTexts::source`]: its `Surface` is what the names read),
//! `include_str!` and `include_bytes!` read DATA ([`SourceTexts::source_data`]: bytes, any bytes,
//! named with the file whose call read them). Before 2026-11-16 the host ignored the kind and
//! read every include as a module file; blaze-cli names.rs then wanted the `Surface` of a JSON
//! file and stopped (`Unlisted`: tempo's `crates/node/tests/assets/test-genesis.json`).

use std::string::String;
use std::sync::Mutex;
use std::vec::Vec;


use super::entry::input;
use crate::graph::Sysroot;
use crate::resolve::{Found, NamesError, SourceTexts, Unread, resolve_crates};
use crate::task::Serial;

/// core `macros/mod.rs`: `include!` "Parses a file as an expression or an item according to
/// the context"; `include_str!` "Includes a UTF-8 encoded file as a string"; `include_bytes!`
/// "Includes a file as a reference to a byte array". "The file is located relative to the
/// current file (similarly to how modules are found)" for all three.
const LIB: &str = "#![no_core]
#[rustc_builtin_macro]
macro_rules! include { () => {} }
#[rustc_builtin_macro]
macro_rules! include_str { () => {} }
#[rustc_builtin_macro]
macro_rules! include_bytes { () => {} }
mod items {
    include!(\"items.rs\");
}
pub use items::A;
pub fn f() {
    include_str!(\"../tests/assets/g.json\");
    include_bytes!(\"blob.bin\");
}
pub fn g() -> u32 {
    let n = include!(\"expr.in\");
    n
}
";

static FILES: &[(&str, &[u8])] = &[
    ("/w/src/lib.rs", LIB.as_bytes()),
    ("/w/src/items.rs", b"pub struct A;\n"),
    ("/w/src/expr.in", b"{ struct B; impl B { fn n(&self) -> u32 { 7 } } B.n() }\n"),
    ("/w/tests/assets/g.json", b"{\"chainId\": 1337}\n"),
    ("/w/src/blob.bin", b"\xff\xfe\x00\x01"),
];

/// The texts, each ask recorded: module reads by path, data reads by (calling file, path).
#[derive(Default)]
struct Asked {
    modules: Mutex<Vec<String>>,
    data: Mutex<Vec<(String, String)>>,
}

fn bytes_at(path: &str) -> Option<&'static [u8]> {
    FILES.iter().find(|(at, _)| *at == path).map(|(_, bytes)| *bytes)
}

/// Only the fallible entry points have the answers. Asking a table instead would turn
/// each planted error into a missing file.
struct Fallible {
    root: &'static str,
    unread: &'static str,
}

impl SourceTexts<'static> for Fallible {
    fn source(&self, _krate: usize, path: &str) -> Found<&'static str, Unread<'static>> {
        match path {
            "/w/src/lib.rs" => Found::Known(self.root),
            "/w/src/mod.rs" => Found::Known("pub mod child;"),
            _ if path == self.unread => Found::Unknown(Unread { path: self.unread, why: &"item read failed" }),
            _ => Found::of_table(bytes_at(path).and_then(|bytes| core::str::from_utf8(bytes).ok())),
        }
    }

    fn source_data(&self, _krate: usize, from: &str, path: &str) -> Found<&'static [u8], Unread<'static>> {
        assert_eq!(from, "/w/src/lib.rs");
        if path == self.unread {
            return Found::Unknown(Unread { path: self.unread, why: &"data read failed" });
        }
        Found::of_table(bytes_at(path))
    }

    fn module_probe(&self, _krate: usize, path: &str) -> Found<&'static str, Unread<'static>> {
        match path {
            "/w/src/child.rs" => Found::Known("pub struct Child;"),
            "/w/src/child/mod.rs" if path == self.unread => Found::Unknown(Unread { path: self.unread, why: &"probe failed" }),
            "/w/src/child/mod.rs" => Found::Absent,
            _ => panic!("unexpected module probe {path}"),
        }
    }
}

#[test]
fn includes_and_module_alternatives_require_an_answer_even_when_the_flat_file_exists() {
    const INCLUDED: &str = "#![no_core]\n#[rustc_builtin_macro]\nmacro_rules! include { () => {} }\ninclude!(\"mod.rs\");";
    let crates = [input("w", "/w/src/lib.rs", &[])];
    for (root, unread) in [
        (LIB, "/w/src/items.rs"),
        (LIB, "/w/src/expr.in"),
        ("#![no_core]\npub mod child;", "/w/src/child/mod.rs"),
        (INCLUDED, "/w/src/child/mod.rs"),
    ] {
        let solve = |unread| resolve_crates(&crates, Sysroot::default(), &Fallible { root, unread }, &Serial, super::SyncFrame::leaked());
        assert!(solve("").is_ok(), "the same inputs without the planted failure should resolve");
        assert!(matches!(solve(unread), Err(NamesError::SourceUnread { error, .. }) if error.path == unread), "lost the cause of {unread}");
    }
}

#[test]
fn the_recorder_sees_grants_script_overrides_and_missing_or_unreadable_outputs() {
    use core::cell::Cell;
    use blaze_build_script::{Outputs, OutputsRef, env::CallerEnv, instr::OutputLimits, module_record::Digest, outputs::{FileLimits, FileMode}, receipt::EnvAnswer};
    use blaze_expand::{HostAsk, HostError, HostWhy, seen::SeenRoot};
    use blaze_ids::ContentId;
    use crate::crate_env::{BinNames, CrateEnv, EnvFacts};

    struct Observed<'a> {
        env: CrateEnv<'a>,
        fact: Cell<Option<Result<EnvAnswer, HostError>>>,
        output: Cell<Option<Result<Option<Digest>, HostError>>>,
    }
    impl<'a> SourceTexts<'a> for Observed<'a> {
        fn crate_env(&self, krate: usize) -> Option<&CrateEnv<'a>> {
            (krate == 7).then_some(&self.env)
        }

        fn observe_env(&self, krate: usize, name: &str, answer: Result<EnvAnswer, HostError>) -> Result<(), HostError> {
            assert_eq!(krate, 7);
            self.fact.set(Some(answer));
            if name == "FAIL_TO_RECORD" {
                return Err(HostError { ask: HostAsk::Env, why: HostWhy::Failed });
            }
            Ok(())
        }

        fn observe_output(&self, krate: usize, path: &str, answer: Result<Option<&[u8]>, HostError>) -> Result<(), HostError> {
            assert_eq!(krate, 7);
            assert!(path.starts_with("/target/out/"));
            self.output.set(Some(answer.map(|value| value.map(Digest::sha256))));
            Ok(())
        }
    }

    let bump = super::SyncFrame::leaked();
    let alloc = bump.alloc();
    let mut output = Outputs::read(b"cargo:rustc-env=APP_USED=first\ncargo:rustc-env=APP_USED=last\n", "/target/out", OutputLimits::DEFAULT, alloc).unwrap();
    output.add_file("blob", b"\xff", FileLimits::DEFAULT, alloc).unwrap();
    output.add_stored("stored", 2, FileMode::Plain, [1; 32], FileLimits::DEFAULT, alloc).unwrap();
    let mut bytes = blaze_own::AVec::new_in(alloc);
    output.encode(&mut bytes);
    let script = OutputsRef::open(crate::resolve::aligned(&bytes, bump)).unwrap();
    let mut env = CrateEnv::of(EnvFacts {
        crate_name: "app", package: Some(("app", "1.0.0")), bin: None, seen: SeenRoot::Member { dir: "app" },
        read_folder: "/w/app/", build_script: true, script: None, test_or_bench: false, bin_exes: BinNames::NONE, meta: None,
    }, alloc).unwrap();
    let grant = ContentId([2; 32]);
    let rows = [("APP_UNSET", None, ContentId::default()), ("APP_USED", Some(""), grant)];
    env.grant_caller(CallerEnv::new(&rows, ContentId([1; 32])).unwrap(), alloc);
    let source = Observed { env, fact: Cell::new(None), output: Cell::new(None) };
    assert_eq!(source.read_env(7, "APP_USED"), Ok(Some("")));
    assert_eq!(source.fact.take(), Some(Ok(EnvAnswer::Present(Digest::from_content(grant)))));
    assert_eq!(source.read_env(7, "APP_UNSET"), Ok(None));
    assert_eq!(source.fact.take(), Some(Ok(EnvAnswer::Present(Digest::from_content(ContentId::default())))));
    assert_eq!(source.read_env(7, "NO_GRANT"), Ok(None));
    assert_eq!(source.fact.take(), Some(Ok(EnvAnswer::Unset)));
    let denied = HostError { ask: HostAsk::Env, why: HostWhy::Refused };
    assert_eq!(source.read_env(7, "OUT_DIR"), Err(denied));
    assert_eq!(source.fact.take(), Some(Err(denied)));
    assert_eq!(source.read_env_in(7, "APP_USED", Some(script), &[]), Ok(Some("last")));
    let last = Digest::from_content(ContentId::of("blaze compile env 1", b"last"));
    assert_eq!(source.fact.take(), Some(Ok(EnvAnswer::Present(last))));
    assert_eq!(source.read_env(7, "FAIL_TO_RECORD"), Err(HostError { ask: HostAsk::Env, why: HostWhy::Failed }));
    assert_eq!(source.read_output(7, script, "/w/app/blob"), None);
    assert_eq!(source.output.take(), None);
    assert_eq!(source.read_output(7, script, "/target/out/blob"), Some(Ok(Some(b"\xff".as_slice()))));
    assert_eq!(source.output.take(), Some(Ok(Some(Digest::sha256(b"\xff")))));
    assert_eq!(source.read_output(7, script, "/target/out/missing"), Some(Ok(None)));
    assert_eq!(source.output.take(), Some(Ok(None)));
    let unreadable = HostError { ask: HostAsk::Include, why: HostWhy::Unreadable };
    assert_eq!(source.read_output(7, script, "/target/out/stored"), Some(Err(unreadable)));
    assert_eq!(source.output.take(), Some(Err(unreadable)));
}

impl SourceTexts<'static> for Asked {
    fn read(&self, _krate: usize, path: &str) -> Option<&'static str> {
        self.modules.lock().unwrap_or_else(|p| panic!("modules: {p}")).push(String::from(path));
        core::str::from_utf8(bytes_at(path)?).ok()
    }

    fn read_data(&self, _krate: usize, from: &str, path: &str) -> Option<&'static [u8]> {
        self.data.lock().unwrap_or_else(|p| panic!("data: {p}")).push((String::from(from), String::from(path)));
        bytes_at(path)
    }
}

/// The kind and the place decide the read: `include!("items.rs")` in a module is a module read
/// of `/w/src/items.rs` (and `A` from it resolves); `include!("expr.in")` in `g`'s body is a
/// data read named with `/w/src/lib.rs` (one expression whose block declares `B` and its impl:
/// its whole text is what the names read); and neither data file of `f` is ever read as a
/// module. Without the `match how` in `Host::include` every include is a module read and
/// `data` is empty.
///
/// Changed 2026-11-20 (knowingly): `f`'s `include_str!` and `include_bytes!` are no longer read
/// by the names at all. They are calls in a body whose output is a literal, so they declare
/// nothing there (resolve.rs `LITERAL_BUILTINS`) and the names library does not expand them.
/// No reader needed that read: the body's own lowering reads the file (blaze-ladder
/// body_host.rs, the body's WHOLE read, which blaze-cli engine_bodies.rs `missing_data` checks),
/// and the plan lists it from the text (blaze-cli data_include.rs), not from the names' reads.
///
/// Prints `module reads: [..]; data reads: [..]`.
#[test]
fn an_include_reads_a_module_and_include_str_and_include_bytes_read_data() {
    let asked = Asked::default();
    let texts: &'static Asked = std::boxed::Box::leak(std::boxed::Box::new(asked));
    let crates = [input("w", "/w/src/lib.rs", &[])];
    let names = resolve_crates(&crates, Sysroot::default(), texts, &Serial, super::SyncFrame::leaked()).unwrap_or_else(|e| panic!("resolve_crates: {e}"));
    let modules = texts.modules.lock().unwrap_or_else(|p| panic!("modules: {p}")).clone();
    let mut data = texts.data.lock().unwrap_or_else(|p| panic!("data: {p}")).clone();
    data.sort();
    data.dedup();
    std::println!("module reads: {modules:?}; data reads: {data:?}");
    assert!(modules.iter().any(|path| path == "/w/src/items.rs"), "include! of items is a module read: {modules:?}");
    assert!(!modules.iter().any(|path| path.ends_with(".json") || path.ends_with(".bin") || path.ends_with(".in")), "a data file read as a module: {modules:?}");
    assert_eq!(data, [(String::from("/w/src/lib.rs"), String::from("/w/src/expr.in"))]);
    drop(names);
}
