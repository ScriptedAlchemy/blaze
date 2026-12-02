//! A closure's signature taken from a higher-ranked `Fn` bound when the bound's input is a trait
//! object (blaze-flow-lower closure.rs `lay_sig_typed`, the `(Dynamic, Dynamic)` arm), and a
//! body's own signature whose parameter is a projection the body has normalized (lib.rs
//! `Lower::lay_over`). Both come from tempo's refusal groups (c2135wave69 refused-by-cause.txt:
//! 192 `ClosureSigUnaligned`, 239 `SigPositionsUnaligned`).
//!
//! Closures. `fn on<F: FnMut(&dyn E)>(f: F)` is `for<'x> FnMut(&'x (dyn E + 'x))`: the object
//! lifetime of `&dyn E` defaults to the reference's own (the Reference, "Default trait object
//! lifetime bounds"), so the binder's region is the object's lifetime too. In the flow a trait
//! object is one position (its object lifetime), so the clause's slots for `dyn E + 'x` are that
//! one slot, then its predicates' (none here).
//! - `user`: `on(|e| { let _ = e; })`: CLEAN.
//! - TWIN `user_keeps` (rule 23): the closure stores `e` in a captured `Option<&dyn E>`: rustc
//!   E0521 "borrowed data escapes outside of closure" (`'x` is the bound's, chosen per call,
//!   and the capture's region outlives the closure). It must be a FINDING: not clean, and not a
//!   refusal. `FnMut`, not `Fn`, in both: an assignment to a capture in an `Fn` closure is E0594
//!   first.
//! Before the arm, `user` was refused `ClosureSigUnaligned { why: Shape { declared: "dyn",
//! closure: "dyn" } }`.
//!
//! Projections. `impl<'a> Tr for Wrap<'a> { type A = Inner<'a>; }`, so `<Wrap<'a> as Tr>::A`
//! is `Inner<'a>` (the Reference, "Associated types").
//! - `peek<'a>(x: <Wrap<'a> as Tr>::A) -> u8 { *x.0 }`: CLEAN (no relation is needed).
//! - `get<'a>(x: <Wrap<'a> as Tr>::A) -> &'a u8 { x.0 }`: rustc ACCEPTS it, because `x.0` is
//!   `&'a u8` once the parameter is normalized. It must be CLEAN: no false "must outlive" note.
//!   UNSURE: `lay_over` gives the normalized positions hidden placeholders, related to nothing.
//!   If the head's column keeps the projection as ONE position, the placeholder at `Inner<'a>`'s
//!   `'a` is not known to outlive `'a`, and this prints a false finding. If it does, that is the
//!   known gap and the assertion names it.
//! - TWIN `get_static<'a>(x: <Wrap<'a> as Tr>::A) -> &'static u8 { x.0 }`: rustc refuses it
//!   ("lifetime may not live long enough"). It must be a FINDING: a placeholder must never be
//!   accepted as outliving what it was not shown to outlive.
//!
//! Needs the installed toolchain under `$HOME/.blaze/v2/toolchain`.

#![feature(allocator_api)]

use blaze_flow_lower::closure::External;
use blaze_ladder::crates::{DirShelf, Inputs, Toolchain, UserCrate};
use blaze_ladder::front2::borrows::BorrowRefused;
use blaze_ladder::front2::project::{BodyRef, ProjectWorld};
use blaze_ladder::refusal::SourceFile;

const MAIN: &str = "fn main() {}

pub trait E {}
fn on<F: FnMut(&dyn E)>(f: F) {
    let _ = f;
}

fn user() {
    on(|e| {
        let _ = e;
    });
}

fn user_keeps() {
    let mut keep: Option<&dyn E> = None;
    on(|e| {
        keep = Some(e);
    });
    let _ = keep;
}

pub struct Inner<'a>(pub &'a u8);
pub struct Wrap<'a>(pub &'a u8);
pub trait Tr {
    type A;
}
impl<'a> Tr for Wrap<'a> {
    type A = Inner<'a>;
}

fn peek<'a>(x: <Wrap<'a> as Tr>::A) -> u8 {
    *x.0
}

fn get<'a>(x: <Wrap<'a> as Tr>::A) -> &'a u8 {
    x.0
}

fn get_static<'a>(x: <Wrap<'a> as Tr>::A) -> &'static u8 {
    x.0
}

struct Value<'a>(&'a [u8]);

fn first_value<'a>(it: &mut dyn Iterator<Item = Value<'a>>) -> Option<Value<'a>> {
    it.next()
}

fn mapped_value(xs: &[Vec<u8>]) -> Option<Value<'_>> {
    let mut it = xs.iter().map(|x| Value(x.as_slice()));
    first_value(&mut it)
}

fn mapped_value_escapes(xs: &[Vec<u8>]) -> Option<Value<'static>> {
    let mut it = xs.iter().map(|x| Value(x.as_slice()));
    first_value(&mut it)
}

struct Token<'a>(&'a [u8]);
type StaticToken = Token<'static>;
struct Entry {
    convert: fn(&[u8], StaticToken) -> Result<StaticToken, ()>,
}

fn convert<'a>(_: &[u8], token: Token<'a>, _: Token<'a>) -> Result<Token<'a>, ()> {
    Ok(token)
}

fn cast_static_token() -> Entry {
    Entry {
        convert: (|data, token| convert(data, token, Token(b\"scratch\")))
            as fn(&[u8], StaticToken) -> Result<StaticToken, ()>,
    }
}

fn cast_static_token_escapes() -> Entry {
    Entry {
        convert: (|data, _token| Ok(Token(data)))
            as fn(&[u8], StaticToken) -> Result<StaticToken, ()>,
    }
}

fn cast_returns_elided_input() {
    let _ = (|data| data) as fn(&[u8]) -> &[u8];
}
";

// A consuming call owns a closure's captured references; a reusable call borrows them for
// that call. This scoped shape is the source protocol failure reduced to its types.
const CAPTURE_CASES: &str = r#"fn main() {}
use std::marker::PhantomData;

struct Scope<'scope, 'env: 'scope> {
    scope: PhantomData<&'scope mut &'scope ()>,
    env: PhantomData<&'env mut &'env ()>,
}
impl<'scope, 'env: 'scope> Scope<'scope, 'env> {
    fn spawn<F>(&'scope self, f: F) where F: FnOnce() + 'scope { f(); }
}
fn scoped<'env, F>(f: F) where F: for<'scope> FnOnce(&'scope Scope<'scope, 'env>) {
    let _ = f;
}
fn reusable<'env, F>(f: F) where F: for<'scope> FnMut(&'scope Scope<'scope, 'env>) {
    let _ = f;
}
fn mutate(value: &mut u8) { *value = 1; }
fn consuming_scope() {
    let mut value = 0u8;
    scoped(|s| s.spawn(|| mutate(&mut value)));
}
fn reusable_scope() {
    let mut value = 0u8;
    reusable(|s| s.spawn(|| mutate(&mut value)));
}
fn once<F, T>(f: F) -> T where F: FnOnce() -> T { f() }
fn captured_referent<'a>(value: &'a mut u8) -> &'a mut u8 {
    once(|| &mut *value)
}
fn needs_static(_: &'static mut u8) {}
fn local_escapes() {
    let mut value = 0u8;
    once(|| needs_static(&mut value));
}
fn late<F>(f: F) where F: for<'a> FnOnce(&'a u8) { let _ = f; }
fn input_escapes() {
    let mut saved: Option<&u8> = None;
    late(|input| saved = Some(input));
    let _ = saved;
}
"#;

#[derive(Debug)]
struct Outcome {
    name: &'static str,
    types_clean: bool,
    checked: bool,
    findings: usize,
    e0521: bool,
    reusable_escape: bool,
}

// Each fixture gets a fresh semantic world. Only bounded verdict metadata leaves it; the
// detailed findings are printed while their original source and allocator still live.
fn check_cases<const N: usize>(source: &str, wanted: [&'static str; N]) -> [Outcome; N] {
    let heap = blaze_own::testing::heap();
    let home = std::env::var("HOME").expect("HOME is set");
    let shelf = format!("{home}/.blaze/v2/toolchain");
    let tc = Toolchain::open(&mut DirShelf::new(shelf.clone())).unwrap_or_else(|e| panic!("the toolchain at {shelf}: {e}"));
    let files = [("/sigs/src/main.rs".to_string(), source.to_string())];
    let edition = edition::PackageEdition::of_manifest("2024").expect("Rust 2024");
    let user = UserCrate { name: "sigs", dir: "/sigs/", root: "/sigs/src/main.rs", files: &files, edition, panic: blaze_build::Panic::Unwind };
    let inputs = Inputs::new(&user, &tc).unwrap_or_else(|e| panic!("the crates: {e}"));
    let crates = inputs.crates();
    let names_arena = blaze_own::testing::TestArena::new(blaze_own::testing::TestArenaOpts { chunk: 16 << 10 });
    let names = inputs.resolve(&crates, blaze_own::Bump::of(&names_arena)).unwrap_or_else(|e| panic!("resolve_crates: {e}"));

    let sources = [SourceFile { path: "src/main.rs", text: source }];
    let frame = blaze_mem::Frame::new(blaze_mem::tag::Tag::Infer).expect("the command's frame");
    let mut world = ProjectWorld::new(&names, &frame, &sources, heap.alloc()).unwrap_or_else(|e| panic!("front2: {e}"));
    let bodies = world.bodies(heap.alloc());
    let find = |name: &str| {
        bodies.iter().find_map(|(body, _)| {
            let item_name = match *body {
                BodyRef::Free(key) => names.item_text(key).and_then(|text| text.name),
                BodyRef::Member { name, .. } => Some(name),
            };
            (item_name == Some(name)).then_some(*body)
        }).unwrap_or_else(|| panic!("`{name}` listed"))
    };
    let text_of = |b: BodyRef<'_>| {
        let k = match b {
            BodyRef::Free(k) => k,
            BodyRef::Member { container, .. } => container,
        };
        names.item_text(k).expect("the body's item text").text
    };

    // Print every verdict first, so one run shows them all, whichever assertion fails.
    wanted.map(|name| {
        let body = find(name);
        let (types, verdict) = world.check_borrows(body, heap.alloc());
        let item = text_of(body);
        println!("borrows {name}: types clean {}, refused {:?}", types.is_clean(), verdict.refused);
        for finding in &verdict.findings {
            println!("{} at {:?}: {}", finding.code, item.get(finding.start as usize..finding.end as usize).unwrap_or("<out of range>"), finding.text);
        }
        let reusable_escape = matches!(verdict.refused.as_ref(), Some(BorrowRefused::NestedOutlives {
            from: Some(External::Env), into: Some(External::Late), ..
        }));
        Outcome {
            name, types_clean: types.is_clean(), checked: verdict.refused.is_none(),
            findings: verdict.findings.len(), e0521: verdict.findings.iter().any(|finding| finding.code == "E0521"),
            reusable_escape,
        }
    })
}

#[test]
fn closure_and_projection_signatures_are_laid_and_checked() {
    let verdicts = check_cases(MAIN, [
        "user", "user_keeps", "peek", "get", "get_static", "mapped_value", "mapped_value_escapes",
        "cast_static_token", "cast_static_token_escapes", "cast_returns_elided_input",
    ]);
    let of = |name: &str| verdicts.iter().find(|row| row.name == name).expect("checked above");

    for n in ["user", "peek", "mapped_value", "cast_static_token", "cast_returns_elided_input"] {
        let case = of(n);
        assert!(case.types_clean, "`{n}`: its types are not clean: {case:?}");
        assert!(case.checked, "`{n}` not borrow-checked (refused): {case:?}");
        assert_eq!(case.findings, 0, "ORACLE `{n}`: rustc accepts it: {case:?}");
    }
    let case = of("cast_static_token_escapes");
    assert!(case.types_clean && case.checked && case.findings > 0 && case.e0521, "the cast's late-bound input escapes into its static result: {case:?}");
    for n in ["user_keeps", "get_static", "mapped_value_escapes"] {
        let case = of(n);
        assert!(case.types_clean, "CONTROL `{n}`: its types are not clean: {case:?}");
        assert!(case.checked, "CONTROL `{n}` not borrow-checked (refused): {case:?}");
        assert!(case.findings > 0, "CONTROL `{n}`: rustc refuses it (a borrow escapes / may not live long enough), yet it checked clean: {case:?}");
    }
    let case = of("get");
    assert!(case.types_clean && case.checked, "`get` not checked: {case:?}");
    assert_eq!(
        case.findings, 0,
        "KNOWN GAP if this fails: `get` relies on `<Wrap<'a> as Tr>::A` being `Inner<'a>`; the normalized position is a hidden placeholder (blaze-flow-lower lib.rs `lay_over`), not `'a`: {case:?}"
    );
}

/// The invariant: a consumed closure may use its captured mutable reference for the lifetime
/// proved by its owner, including a scope chosen by the callee, without inventing an outlives edge.
#[test]
fn consuming_callbacks_preserve_owned_capture_lifetimes() {
    for case in check_cases(CAPTURE_CASES, ["consuming_scope", "captured_referent"]) {
        assert!(case.types_clean && case.checked && case.findings == 0, "{case:?}");
    }
}

#[test]
fn the_oracle_catches_reusable_and_escaping_capture_borrows() {
    for case in check_cases(CAPTURE_CASES, ["reusable_scope", "local_escapes", "input_escapes"]) {
        assert!(case.types_clean, "{case:?}");
        if case.name == "reusable_scope" {
            assert!(case.reusable_escape, "a reusable callback cannot lend its capture past the call: {case:?}");
        } else {
            assert!(case.checked && case.findings > 0, "{} must retain its lifetime finding: {case:?}", case.name);
        }
    }
}
