//! blaze's formatter on snippets, each against what the pinned nightly's rustfmt writes for it
//! (`harness/fmtdiff.py` compares whole corpora the same way).

use blaze_fmt::{Config, EmitMode, ErrorKind, Input, Session, Verbosity};

struct Formatted {
    text: String,
    result: Result<bool, ErrorKind>,
}

impl Formatted {
    fn refused(&self) -> bool {
        *self.result.as_ref().expect("formatting runs")
    }
}

/// `src` formatted with `options` (`key=value`, as `--config` takes them) set over the defaults
/// for edition 2021, and whether it was refused.
fn format(src: &str, options: &[&str]) -> Formatted {
    format_input(Input::Text(src.to_owned()), options)
}

fn format_input(input: Input, options: &[&str]) -> Formatted {
    let mut config = Config::default();
    config.override_value("edition", "2021");
    for option in options {
        let (key, value) = option.split_once('=').expect("key=value");
        config.override_value(key, value);
    }
    config.set().emit_mode(EmitMode::Stdout);
    config.set().verbose(Verbosity::Quiet);
    let mut out = Vec::new();
    let result = {
        let alloc = blaze_own::testing::heap().alloc();
        let mut session = Session::new(config, Some(&mut out), alloc);
        session.format(input, alloc).map(|_| session.has_parsing_errors())
    };
    Formatted { text: String::from_utf8(out).expect("UTF-8"), result }
}

fn formats_as(src: &str, options: &[&str], want: &str) {
    let got = format(src, options);
    assert!(!got.refused(), "refused:\n{src}");
    assert_eq!(got.text, want);
}

#[test]
fn layout() {
    formats_as(
        "fn main(){let x=1;   println!(\"{}\",x+2);}\nstruct  A{a:u32,b:Vec<String>}\n",
        &[],
        "fn main() {\n    let x = 1;\n    println!(\"{}\", x + 2);\n}\nstruct A {\n    a: u32,\n    b: Vec<String>,\n}\n",
    );
}

#[test]
fn qualified_paths_keep_their_trait() {
    formats_as(
        "fn f<T: Iterator>(t: T) -> <T as Iterator>::Item { <T>::next(&mut t).unwrap_or_else(|| <<T as Iterator>::Item as Default>::default()) }\n",
        &[],
        "fn f<T: Iterator>(t: T) -> <T as Iterator>::Item {\n    <T>::next(&mut t).unwrap_or_else(|| <<T as Iterator>::Item as Default>::default())\n}\n",
    );
}

#[test]
fn imports_are_sorted_and_self_renames_dropped() {
    formats_as(
        "use foo::bar::baz as baz;\nuse a::{c, b};\n",
        &[],
        "use a::{b, c};\nuse foo::bar::baz;\n",
    );
}

#[test]
fn type_alias_keeps_both_where_clauses() {
    formats_as(
        "type Foo<T> where T: Copy = Vec<T> where T: Clone;\n",
        &[],
        "type Foo<T>\nwhere\n    T: Copy,\n= Vec<T>\nwhere\n    T: Clone;\n",
    );
}

#[test]
fn chained_ranges_in_a_macro_are_a_pattern() {
    let src = "fn is_id(c: char) -> bool {\n    matches!(c as u32, 0xB7 | 0xc0..=0xd6 | 0xd8..=0xf6 | 0xf8..=0x37D | 0x37F..=0x1FFF | 0x200C | 0x200D)\n}\n";
    formats_as(src, &[], src);
}

#[test]
fn max_width() {
    formats_as(
        "fn main() { let result = some_function_name(first_argument, second_argument, third_argument); }\n",
        &["max_width=60"],
        "fn main() {\n    let result = some_function_name(\n        first_argument,\n        second_argument,\n        third_argument,\n    );\n}\n",
    );
}

#[test]
fn chains_in_both_indent_styles() {
    let src = "fn main() { let x = aaaaaaaaaaaaaaaaaaaa.bbbbbbbbbbbbbbbbbbbbbbbbb().ccccccccccccccccccccccccc().ddddddddddddddddddddddd(); }\n";
    formats_as(
        src,
        &[],
        "fn main() {\n    let x = aaaaaaaaaaaaaaaaaaaa\n        .bbbbbbbbbbbbbbbbbbbbbbbbb()\n        .ccccccccccccccccccccccccc()\n        .ddddddddddddddddddddddd();\n}\n",
    );
    formats_as(
        src,
        &["indent_style=Visual"],
        "fn main() {\n    let x = aaaaaaaaaaaaaaaaaaaa.bbbbbbbbbbbbbbbbbbbbbbbbb()\n                                .ccccccccccccccccccccccccc()\n                                .ddddddddddddddddddddddd();\n}\n",
    );
}

#[test]
fn a_syntax_error_is_refused() {
    assert!(format("fn main() { let = ; }\n", &[]).refused());
}

// rustc's parser takes a prefix range as the end of a range, and leaves a misplaced `self` to
// name resolution.
#[test]
fn what_rustc_parses_is_formatted() {
    let src = "fn dots() {\n    .. .. ..;\n    (..) .. ..;\n}\nuse self::self;\n";
    let want = "fn dots() {\n    .. .. ..;\n    (..).. ..;\n}\nuse self::self;\n";
    formats_as(src, &[], want);
}

#[test]
fn what_rustc_rejects_is_refused() {
    assert!(format("fn main() { let _ = a < b < c; }\n", &[]).refused());
}

/// blaze's own rustfmt.toml (`.rustfmt.toml` at the repository's root).
const BLAZE_STYLE: &[&str] = &[
    "edition=2024",
    "style_edition=2024",
    "use_small_heuristics=Max",
];

/// `src` formats as `want`, and `want` formats as itself: a second run changes nothing.
fn formats_as_fixpoint(src: &str, options: &[&str], want: &str) {
    formats_as(src, options, want);
    formats_as(want, options, want);
}

// An attribute that is no meta item (`weigh = with_source_map_bytes` names no literal) is kept as
// written. Inside a macro_rules body its lines kept their source columns while the body around
// them was formatted from column 0 and indented after, so each run moved its arguments right by
// the body's indent (the fmt workflow's loop on crates/hir-def/src/signatures.rs). Upstream
// rustfmt still drifts here; blaze fmt keeps the layout as written.
#[test]
fn a_verbatim_attribute_in_a_macro_body_stays_put() {
    let src = r#"macro_rules! signature_queries {
    ($Sig:ident, $Id:ident) => {
        impl $Sig {
            /// The signature with where each part of it is written in its file.
            #[blaze_query::tracked(
                returns(ref),
                lru,
                weigh = with_source_map_bytes,
                mem_tag = Nameres
            )]
            pub fn with_source_map(db: &Db, id: $Id) -> (Arc<$Sig>, ExpressionStoreSourceMap) {
                Self::relative(db, id)
            }
        }
    };
}
"#;
    formats_as_fixpoint(src, BLAZE_STYLE, src);
}

// The same attribute on the body's first line, which the body's trim leaves at column 0, and in
// a `{{ ... }}` body, indented from the branch rather than one level in.
#[test]
fn a_verbatim_attribute_first_in_a_macro_body_stays_put() {
    let src = r#"macro_rules! m {
    ($t:ty) => {
        #[tracked(
            returns(ref),
            weigh = bytes
        )]
        fn f(x: $t) {}
    };
}
"#;
    formats_as_fixpoint(src, BLAZE_STYLE, src);
    let src = r#"macro_rules! m {
    ($t:ty) => {{
        #[tracked(
            returns(ref),
            weigh = bytes
        )]
        fn f(x: $t) {}
        f
    }};
}
"#;
    formats_as_fixpoint(src, BLAZE_STYLE, src);
}

// A meta-item attribute too long for its line is laid out block-indented one level past it, as
// rustfmt writes it, inside a macro body as outside one.
#[test]
fn a_long_meta_attribute_in_a_macro_body_is_block_indented() {
    formats_as_fixpoint(
        r#"macro_rules! m {
    ($t:ident) => {
        #[cfg_attr(feature = "serde_derive_feature", derive(serde::Serialize, serde::Deserialize, Debug, Clone))]
        struct $t;
    };
}
"#,
        BLAZE_STYLE,
        r#"macro_rules! m {
    ($t:ident) => {
        #[cfg_attr(
            feature = "serde_derive_feature",
            derive(serde::Serialize, serde::Deserialize, Debug, Clone)
        )]
        struct $t;
    };
}
"#,
    );
}

// A match arm's `return` body too long for the arm's line goes in a block with a `;`, its line
// exactly max_width wide. Formatted again, that block's statement kept the `;`'s column twice
// and broke the line (upstream rustfmt does); blaze fmt counts it once both times.
#[test]
fn a_return_arm_moved_into_a_block_stays_one_line() {
    formats_as_fixpoint(
        "fn f() -> R {\n    match a {\n        _ => return Err(usage(\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\")),\n    }\n}\n",
        BLAZE_STYLE,
        "fn f() -> R {\n    match a {\n        _ => {\n            return Err(usage(\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"));\n        }\n    }\n}\n",
    );
}

// The owned reflection library's predicate and loop, with comments and a const-block inner
// attribute added to make their preservation observable as well as the compile-time markers.
const REFLECTION_PREDICATE: &str = r#"impl<E: UnitEnum> FromLowercaseStr for E
where const{#![allow(unused)] has_unique_lowercase_variants::<E>()&& true},
{
fn from_lowercase_str(s:&str)->Option<Self>{
// Select a variant at compile time.
inline /* keep the compile-time loop */
for v in variants::<Self>(){if s==v.lower{return Some(v.value);}}
None
}
}
"#;

fn same_tokens(before: &str, after: &str) -> bool {
    let before = parser::LexedStr::new(parser::Edition::Edition2024, before);
    let after = parser::LexedStr::new(parser::Edition::Edition2024, after);
    (0..before.len())
        .filter(|&i| before.kind(i) != parser::SyntaxKind::WHITESPACE)
        .map(|i| (before.kind(i), before.text(i)))
        .eq((0..after.len())
            .filter(|&i| after.kind(i) != parser::SyntaxKind::WHITESPACE)
            .map(|i| (after.kind(i), after.text(i))))
}

/// The invariant: formatting an owned const predicate and inline loop preserves every
/// non-whitespace token, including their compile-time markers, comments and inner attributes,
/// and reaches a fixed point after the first semantic rewrite.
#[test]
fn reflection_predicates_and_inline_loops_keep_their_meaning() {
    let formatted = format(REFLECTION_PREDICATE, BLAZE_STYLE);
    assert!(!formatted.refused());
    assert_ne!(formatted.text, REFLECTION_PREDICATE);
    assert!(formatted.text.contains("&& true"));
    assert!(same_tokens(REFLECTION_PREDICATE, &formatted.text));
    let again = format(&formatted.text, BLAZE_STYLE);
    assert!(!again.refused());
    assert_eq!(again.text, formatted.text);
}

#[test]
fn the_oracle_catches_erased_comptime_markers() {
    for altered in [
        REFLECTION_PREDICATE.replacen("inline", "", 1),
        REFLECTION_PREDICATE.replacen("const{", "{", 1),
        REFLECTION_PREDICATE.replacen("has_unique_lowercase_variants", "different_condition", 1),
    ] {
        assert!(!same_tokens(REFLECTION_PREDICATE, &altered));
    }
}

#[test]
fn malformed_conditions_and_unported_comptime_forms_are_refused() {
    for source in [
        "fn f<T>() where const true {}",
        "fn f<T>() where const { let = ; } {}",
        "fn f() { for const value in values {} }",
        "fn f() { let value = base.[field]; }",
    ] {
        assert!(format(source, BLAZE_STYLE).refused(), "unexpectedly formatted {source}");
    }
}

/// The invariant: nested pair formatting preserves the measured inline/multiline style,
/// operator grouping and comments, and its completed layout is a fixed point.
#[test]
fn nested_polynomials_keep_their_style_tokens_and_fixed_point() {
    // Exact output of the immutable pre-repair formatter for the measured depth-10 input.
    let recorded = "fn polynomial(x: f64) -> f64 {\n    1.0 + x\n        * (1.0\n            + x * (1.0\n                + x * (1.0\n                    + x * (1.0\n                        + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0))))))))))\n}\n";
    let source = "fn polynomial(x: f64) -> f64 { 1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0)))))))))) }\n";
    assert!(same_tokens(source, recorded));
    formats_as_fixpoint(source, BLAZE_STYLE, recorded);

    let nested = "fn polynomial(x: f64) -> f64 { 1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0 + x * (1.0)))))) }\n";
    let commented = "fn polynomial(x: f64) -> f64 { 1.0 /* head */ + x * (2.0 + x * (3.0 + x * (4.0))) }\n";
    for options in [
        ["edition=2024", "style_edition=2024", "use_small_heuristics=Max", "indent_style=Block", "binop_separator=Front", "max_width=60"],
        ["edition=2024", "style_edition=2024", "use_small_heuristics=Max", "indent_style=Visual", "binop_separator=Front", "max_width=80"],
        ["edition=2024", "style_edition=2024", "use_small_heuristics=Max", "indent_style=Block", "binop_separator=Back", "max_width=60"],
    ] {
        for source in [nested, commented] {
            let formatted = format(source, &options);
            assert!(!formatted.refused());
            assert!(same_tokens(source, &formatted.text));
            let again = format(&formatted.text, &options);
            assert!(!again.refused());
            assert_eq!(again.text, formatted.text);
        }
    }
}

fn conditional_module_fixture(file: &str) -> Formatted {
    // test_data is the repository's corpus boundary for deliberately malformed source.
    // Keep stdout mode so real module discovery cannot change the shared fixture files.
    let path = [env!("CARGO_MANIFEST_DIR"), "test_data/conditional_modules", file]
        .iter()
        .collect();
    format_input(Input::File(path), &["show_parse_errors=false"])
}

#[test]
fn conditional_module_failures_are_named_and_valid_files_continue() {
    for (file, module, failed, functions) in [
        ("bad_alternate.rs", "good", "bad.rs", &["default", "alternate", "nested", "sibling"][..]),
        ("reused_bad.rs", "bad", "bad.rs", &["alternate", "nested", "sibling"][..]),
        ("bad_default.rs", "bad", "bad.rs", &["alternate", "nested", "sibling"][..]),
        ("unsupported_alternate.rs", "good", "unsupported.txt", &["default", "sibling"][..]),
        ("explicit_bad.rs", "chosen", "bad.rs", &["sibling"][..]),
    ] {
        let formatted = conditional_module_fixture(file);
        let Err(ErrorKind::ModuleResolutionError(errors)) = formatted.result else {
            panic!("{file}: expected a typed module resolution error, got {:?}", formatted.result);
        };
        let message = errors.to_string();
        assert_eq!(message.lines().count(), 1, "{file}: {message}");
        assert!(message.starts_with(&format!("failed to resolve `mod {module}` declared at ")), "{message}");
        assert!(message.contains(&format!("{file}:")), "{message}");
        assert!(message.contains(": cannot parse ") && message.ends_with(failed), "{message}");
        for function in functions {
            assert!(formatted.text.contains(&format!("pub fn {function}() {{\n    let value = ")), "{file}: missing {function}: {}", formatted.text);
        }
        assert_eq!(formatted.text.matches("mod sibling;").count(), 1,
            "{file}: a failed file reused its declaration's source: {}", formatted.text);
        assert!(!formatted.text.contains("fn bad"), "{file}: a failed file was formatted");
    }
}

#[test]
fn conditional_module_success_missing_and_skip_controls_stay_distinct() {
    for (file, functions) in [
        ("valid.rs", &["default", "alternate", "nested", "sibling"][..]),
        ("missing.rs", &["default", "sibling"][..]),
        ("skipped.rs", &["default", "sibling"][..]),
        ("skipped_default.rs", &["alternate", "nested", "sibling"][..]),
    ] {
        let formatted = conditional_module_fixture(file);
        assert!(!formatted.refused(), "{file}");
        for function in functions {
            assert!(formatted.text.contains(&format!("pub fn {function}() {{\n    let value = ")), "{file}: missing {function}: {}", formatted.text);
        }
        assert!(!formatted.text.contains("fn skipped"), "{file}: a skipped file was formatted");
        assert!(!formatted.text.contains("fn bad"), "{file}: a skipped declaration was parsed");
        assert_eq!(formatted.text.matches("mod sibling;").count(), 1,
            "{file}: a skipped file reused its declaration's source: {}", formatted.text);
    }
}
