//! A declared consuming call owns a closure's captured references; a reusable call borrows
//! them for that call. The scoped shape is the source protocol failure reduced to its types.
//! Needs the canonical toolchain shelf under `$HOME/.blaze/v2/toolchain`.

#![feature(allocator_api)]

use blaze_flow_lower::closure::External;
use blaze_ladder::crates::{DirShelf, Inputs, Toolchain, UserCrate};
use blaze_ladder::front2::borrows::BorrowRefused;
use blaze_ladder::front2::project::{BodyRef, ProjectWorld};
use blaze_ladder::refusal::SourceFile;

const MAIN: &str = r#"fn main() {}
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

struct Case {
    name: &'static str,
    types_clean: bool,
    checked: bool,
    findings: usize,
    reusable_escape: bool,
    shown: String,
}

fn check_cases(wanted: &[&'static str]) -> Vec<Case> {
    let heap = blaze_own::testing::heap();
    let home = std::env::var("HOME").expect("HOME is set");
    let shelf = format!("{home}/.blaze/v2/toolchain");
    let tc = Toolchain::open(&mut DirShelf::new(shelf.clone())).unwrap_or_else(|e| panic!("the toolchain at {shelf}: {e}"));
    let files = [("/closure-kinds/src/main.rs".to_string(), MAIN.to_string())];
    let edition = edition::PackageEdition::of_manifest("2024").expect("Rust 2024");
    let user = UserCrate {
        name: "closure_kinds", dir: "/closure-kinds/", root: "/closure-kinds/src/main.rs",
        files: &files, edition, panic: blaze_build::Panic::Unwind,
    };
    let inputs = Inputs::new(&user, &tc).unwrap_or_else(|e| panic!("the crates: {e}"));
    let crates = inputs.crates();
    let names = inputs.resolve(&crates, blaze_own::testing::bump()).unwrap_or_else(|e| panic!("resolve_crates: {e}"));
    let sources = [SourceFile { path: "src/main.rs", text: MAIN }];
    let frame = blaze_mem::Frame::new(blaze_mem::tag::Tag::Infer).expect("the command's frame");
    let mut world = ProjectWorld::new(&names, &frame, &sources, heap.alloc()).unwrap_or_else(|e| panic!("front2: {e}"));
    let bodies = world.bodies(heap.alloc());
    let mut cases = Vec::new();
    for &name in wanted {
        let body = bodies.iter().find_map(|(body, _)| match body {
            BodyRef::Free(key) if names.item_text(*key).and_then(|text| text.name) == Some(name) => Some(*body),
            _ => None,
        }).unwrap_or_else(|| panic!("`{name}` listed"));
        let (types, verdict) = world.check_borrows(body, heap.alloc());
        let shown = format!("types clean {}, findings {:?}, refused {:?}", types.is_clean(), verdict.findings, verdict.refused);
        println!("borrows {name}: {shown}");
        let reusable_escape = matches!(verdict.refused, Some(BorrowRefused::NestedOutlives {
            from: Some(External::Env), into: Some(External::Late), ..
        }));
        cases.push(Case {
            name, types_clean: types.is_clean(), checked: verdict.refused.is_none(),
            findings: verdict.findings.len(), reusable_escape, shown,
        });
    }
    assert_eq!(cases.len(), wanted.len(), "every requested body was checked");
    cases
}

/// The invariant: a consumed closure may use its captured mutable reference for the lifetime
/// proved by its owner, including a scope chosen by the callee, without inventing an outlives edge.
#[test]
fn consuming_callbacks_preserve_owned_capture_lifetimes() {
    for case in check_cases(&["consuming_scope", "captured_referent"]) {
        assert!(case.types_clean && case.checked && case.findings == 0, "{}: {}", case.name, case.shown);
    }
}

#[test]
fn the_oracle_catches_reusable_and_escaping_capture_borrows() {
    for case in check_cases(&["reusable_scope", "local_escapes", "input_escapes"]) {
        assert!(case.types_clean, "{}: {}", case.name, case.shown);
        if case.name == "reusable_scope" {
            assert!(case.reusable_escape, "a reusable callback cannot lend its capture past the call: {}", case.shown);
        } else {
            assert!(case.checked && case.findings > 0, "{} must retain its lifetime finding: {}", case.name, case.shown);
        }
    }
}
