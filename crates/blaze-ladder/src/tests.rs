//! The front end (front2, through [`crate::run::build_new`]) on small programs: what it does
//! not take is a typed refusal naming the construct and its place, and a body that breaks a
//! bound is refused. The rungs themselves run in tests/ladder_front2.rs.

use std::alloc::Global;
use std::vec::Vec;

use crate::refusal::{NOT_YET, Refusal, RefusalRule, SourceFile, syntax_name};
use crate::front2::check::CheckFail;
use crate::front2::program::Front2Refusal;
use crate::run::{NewFront, OverflowChecks, RunError, build_new};

/// A package with no toolchain crate, its edition 2024, overflow checks on.
const NEW: NewFront<'static> = NewFront { package: "ladder", edition: "2024", shelf: None, overflow: OverflowChecks::On };

/// The refusals of the program of `files` (crate root `src/main.rs`): none when it builds, else
/// its build's error as findings ([`crate::run::RunError::refusals`]).
fn refusals(files: &[SourceFile<'_>]) -> Vec<Refusal, Global> {
    match build_new(files, "src/main.rs", NEW, blaze_own::testing::heap().shared().local()) {
        Ok(_) => Vec::new_in(Global),
        Err(error) => error.refusals(),
    }
}

/// A call whose bound no impl meets and a method no trait in scope has are refused, while the
/// same file with the impl builds (the control).
#[test]
fn an_unmet_bound_is_refused() {
    let head = "#![feature(no_core, lang_items)]\n#![no_core]\n#[lang = \"sized\"] trait Sized {}\n\
                trait Size { fn size(&self) -> usize; }\nstruct A { n: usize }\nstruct B { n: usize }\n\
                impl Size for A { fn size(&self) -> usize { self.n } }\n\
                fn of<T: Size>(t: &T) -> usize { t.size() }\n";
    let found = |main: &str| {
        let text = std::format!("{head}{main}");
        refusals(&[SourceFile { path: "src/main.rs", text: &text }])
    };
    let met = found("fn main() { let a = A { n: 1 }; let _x = of(&a); let _y = a.size(); }");
    assert!(met.is_empty(), "`A: Size` holds: {met:?}");
    assert!(!found("fn main() { let b = B { n: 1 }; let _x = of(&b); }").is_empty(), "`B: Size` has no impl");
    assert!(!found("fn main() { let b = B { n: 1 }; let _x = b.size(); }").is_empty(), "`B` has no method `size`");
}

/// The type checker accepts `[..]` as an irrefutable pattern on a slice. The builder's
/// irrefutable binder refuses it at the pattern. The plain rendering names the construct
/// and its source location, then closes with what this build runs today.
#[test]
fn a_slice_pattern_over_a_slice_in_a_let_is_a_named_refusal() {
    let heap = blaze_own::testing::heap();
    let alloc = heap.alloc();
    let text = "fn main() {\n    let array = [1u8];\n    let slice: &[u8] = &array;\n    let [..] = slice;\n}";
    let files = [SourceFile { path: "src/main.rs", text }];
    let all = refusals(&files);
    assert_eq!(all.len(), 1, "{all:?}");
    let r = &all[0];
    let construct = "a slice pattern over a slice `[T]` in a `let` or parameter pattern";
    assert_eq!(r.rule, RefusalRule::Unsupported, "{r:?}");
    assert_eq!(r.construct, Some(construct), "{r:?}");
    let message = blaze_own::format_in!(alloc, "{construct} {NOT_YET}");
    assert_eq!(&*r.message, message.as_str());
    let at = (r.place + r.start) as usize;
    let end = (r.place + r.end) as usize;
    assert_eq!(text.get(at..end), Some("[..]"), "{r:?}");
    let shown = crate::run::plain(&files, &all);
    let lines: Vec<&str> = shown.lines().collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0], std::format!("src/main.rs:4:9: {construct} {NOT_YET}"));
    assert_eq!(lines[1], crate::run::RUNS_TODAY);
}

#[test]
fn an_irrefutable_or_pattern_in_a_let_builds() {
    let text = "enum E { A(u8), B(u8) }\nfn main() { let (E::A(x) | E::B(x)) = E::A(1); }";
    let files = [SourceFile { path: "src/main.rs", text }];
    let all = refusals(&files);
    assert!(all.is_empty(), "{all:?}");
}
/// `where const { COND }` is evaluated at the impl's arguments, through a `const fn` over the
/// type: `true` lets `0u8.flat()` check; `false`, and a condition that calls a fn that is not
/// `const` (an evaluation error), leave the impl's method unfound: the probe drops the impl,
/// so the finding is `main`'s `NoMethod`, E0599 (it does not carry the condition's reason yet).
/// Never true.
#[test]
fn a_where_const_condition_is_evaluated_at_the_impl_arguments() {
    for (value, body, call, holds) in [
        ("true", "const fn", "0u8.flat()", true),
        ("true", "const fn", "{ let value = 0u8; value.flat() }", true),
        ("false", "const fn", "0u8.flat()", false),
        ("true", "fn", "0u8.flat()", false),
    ] {
        let text = std::format!(
            "#![feature(no_core, lang_items, blaze_comptime)]\n#![no_core]\n#[lang = \"sized\"] trait Sized {{}}\n\
             {body} small<T>() -> bool {{ {value} }}\n\
             trait Flat {{ fn flat(&self) -> i32 {{ 42 }} }}\nimpl<T> Flat for T where const {{ small::<T>() }} {{}}\n\
             fn main() {{ let _ = {call}; }}"
        );
        let files = [SourceFile { path: "src/main.rs", text: &text }];
        let built = build_new(&files, "src/main.rs", NEW, blaze_own::testing::heap().shared().local());
        if holds {
            assert!(built.is_ok(), "{value} {body}: {:?}", built.err().map(crate::run::RunError::refusals));
        } else {
            // `main` fails its check with exactly one E0599 at the call (its range is
            // `main`-relative). The refusal it becomes does not place it yet: rule 19's gap.
            let Err(RunError::Front2(Front2Refusal::Check(CheckFail::Diags { diags, .. }))) = built else {
                panic!("{value} {body}: not main's check: {:?}", built.err().map(crate::run::RunError::refusals));
            };
            let [(code, range, _)] = diags.as_slice() else { panic!("{value} {body}: {diags:?}") };
            assert_eq!(*code, blaze_typeck::DiagCode::NoMethod, "{value} {body}");
            let main_at = text.find("fn main").expect("the program has main");
            assert_eq!(&text[main_at + range.start as usize..main_at + range.end as usize], call, "{value} {body}");
        }
    }
}

/// A `mod` with no file is one refusal of the program naming the module (rustc's E0583), never
/// an empty module; the same program with the module's file builds (the control).
#[test]
fn a_missing_module_file_is_named() {
    let files = [SourceFile { path: "src/main.rs", text: "mod gone;\nfn main() {}" }];
    let built = build_new(&files, "src/main.rs", NEW, blaze_own::testing::heap().shared().local());
    let Err(RunError::Front2(Front2Refusal::ModuleFile { module, in_file, .. })) = built else {
        panic!("not the missing module: {:?}", built.err().map(RunError::refusals));
    };
    assert_eq!((module.as_deref(), in_file.ends_with("src/main.rs")), (Some("gone"), true));
    let all = refusals(&files);
    assert_eq!(all.iter().map(|it| it.rule).collect::<Vec<_>>(), [RefusalRule::Program], "{all:?}");
    let found = [SourceFile { path: "src/main.rs", text: "mod gone;\nfn main() {}" }, SourceFile { path: "src/gone.rs", text: "" }];
    let none = refusals(&found);
    assert!(none.is_empty(), "{none:?}");
}

/// Every node kind the parser makes has the words a Rust programmer uses for it, so no
/// refusal shows a parser's kind name.
#[test]
fn every_node_kind_has_a_plain_name() {
    use parser::SyntaxKind;
    let late = [
        SyntaxKind::UNSAFE_BINDER_CAST_EXPR,
        SyntaxKind::UNSAFE_BINDER_TYPE,
        SyntaxKind::SPEC_CLAUSE,
        SyntaxKind::UNION_TYPE,
        SyntaxKind::RECORD_TYPE,
        SyntaxKind::DO_EXPR,
        SyntaxKind::DEFER_EXPR,
        SyntaxKind::USING_CLAUSE,
        SyntaxKind::USING_PARAM,
        SyntaxKind::WITH_EXPR,
        SyntaxKind::WITH_BINDING,
        SyntaxKind::REGION_STMT,
        SyntaxKind::IN_REGION_TYPE,
        SyntaxKind::EFFECT_ROW,
        SyntaxKind::REFINED_TYPE,
        SyntaxKind::MACHINE_DEF,
        SyntaxKind::MACHINE_STATE,
        SyntaxKind::MACHINE_TRANSITION,
    ];
    let nodes = (SyntaxKind::ABI as u16..=SyntaxKind::YIELD_EXPR as u16).map(SyntaxKind::from).chain(late);
    let missing: Vec<SyntaxKind> = nodes.filter(|&k| syntax_name(k).is_none()).collect();
    assert!(missing.is_empty(), "node kinds with no plain name: {missing:?}");
    for k in [SyntaxKind::TRY_EXPR, SyntaxKind::CLOSURE_EXPR, SyntaxKind::FOR_EXPR, SyntaxKind::MACRO_CALL, SyntaxKind::ENUM] {
        let words = syntax_name(k).expect("named");
        assert!(!words.contains('_') || words.contains('`'), "{k:?}: {words}");
    }
    assert_eq!(syntax_name(SyntaxKind::TRY_EXPR), Some("the `?` operator"));
}
