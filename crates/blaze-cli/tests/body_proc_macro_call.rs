//! A body-position call of a function-like proc macro goes through the ONE proc-macro path
//! (piece pm-call-expand, 2026-11-16; rules 3, 9, 19, 21, 30).
//!
//! The shape is pm-small's (port27/tempo-deps NOTES.md "### pm-small"): `mac` with
//! `[lib] proc-macro = true` and `#[proc_macro] pub fn same`, and `app` whose `main` body writes
//! `mac::same!(1 + 2)`. Rust's rule: the Reference, "Procedural Macros": "Function-like
//! procedural macros are procedural macros that are invoked using the macro invocation operator
//! (`!`)", and "Procedural macros must be defined in the root of a crate with the crate type of
//! `proc-macro`": the call names a proc macro, never a `macro_rules!` source.
//!
//! What was wrong (pm-6.out): the macro crate's items record held no runner key (the names
//! job's texts answered `SourceTexts::proc_macro_key` with `None`), so blaze-scope's
//! `definition_of` (resolve.rs, the `MacroBody::Proc` arm) gave
//! "its source makes no definition: NoDefinition { shape: FnLike, name: \"same\" }" and the body
//! was not type checked. Now the names job gives the crate its module-identity key
//! (crates/blaze-cli/src/proc_runner.rs) and the body's host runs the call through
//! blaze-proc-macro's hook, `ProcMacros::run`, keyed by the module's digest, the export, the
//! edition and the input tokens, running the native shared library directly in-process.
//!
//! Each fixture starts with the pinned toolchain and an empty module catalog.
//! Independent edits exercise the caller's tokens and the macro's included file.

mod support;

use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use support::fresh_home;

/// How long one `blaze check` of the two small members may take; a hang is a bug (rule 18).
const DEADLINE: Duration = Duration::from_secs(300);
/// How long the child killed at [`DEADLINE`] may take to be reaped (the kill is SIGKILL).
const REAP: Duration = Duration::from_secs(10);
/// The words of the finding this piece removes (blaze-scope resolve.rs `ExpandNote::NoDefinition`).
const NO_DEFINITION: &str = "NoDefinition";

/// pm-small at `dir`.
fn workspace(dir: &Path) {
    let files: [(&str, &str); 6] = [
        ("Cargo.toml", "[workspace]\nmembers = [\"mac\", \"app\"]\nresolver = \"2\"\n"),
        ("Cargo.lock", "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"mac\",\n]\n\n[[package]]\nname = \"mac\"\nversion = \"0.1.0\"\n"),
        ("mac/Cargo.toml", "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n"),
        ("mac/src/lib.rs", "use proc_macro::TokenStream;\n\n#[proc_macro]\npub fn same(input: TokenStream) -> TokenStream {\n    input\n}\n"),
        ("app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmac = { path = \"../mac\" }\n"),
        ("app/src/main.rs", "fn main() {\n    let x: u32 = mac::same!(1 + 2);\n    let _ = x;\n}\n"),
    ];
    for (path, text) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("a file's folder")).unwrap_or_else(|error| panic!("making the folder of {}: {error}", at.display()));
        std::fs::write(&at, text).unwrap_or_else(|error| panic!("writing {}: {error}", at.display()));
    }
}

/// `blaze check` in `dir` with the home `home`: its standard output and error, together, through
/// a file; waited for in a loop bounded by [`DEADLINE`].
fn check(dir: &Path, home: &Path) -> String {
    let result = check_status(dir, home, "check");
    assert_complete_clean("check", &result);
    result.1
}

/// A bounded `blaze check` that keeps its exit status as well as its combined output.
fn check_status(dir: &Path, home: &Path, label: &str) -> (Option<i32>, String) {
    let said = dir.with_file_name(format!(
        "{}-{label}.said",
        dir.file_name().expect("workspace name").to_string_lossy()
    ));
    check_with_output(dir, home, &said, label, &[])
}

fn check_with_output(dir: &Path, home: &Path, said: &Path, label: &str, args: &[&str]) -> (Option<i32>, String) {
    let file = File::create(said).unwrap_or_else(|error| panic!("making {}: {error}", said.display()));
    let file_err = file.try_clone().expect("the output file, twice");
    let mut child = Command::new(env!("CARGO_BIN_EXE_blaze"))
        .arg("check")
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("CARGO_HOME", home.join(".cargo"))
        .env("PWD", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(file_err))
        .spawn()
        .expect("blaze starts");
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < DEADLINE => std::thread::sleep(Duration::from_millis(5)),
            stopped => {
                let killed = child.kill();
                let reaping = Instant::now();
                let reaped = loop {
                    match child.try_wait() {
                        Ok(None) if reaping.elapsed() < REAP => std::thread::sleep(Duration::from_millis(5)),
                        result => break result,
                    }
                };
                panic!("waiting for `blaze check` ({label}) in {} after {:?}: {stopped:?}, kill {killed:?}, reap {reaped:?}",
                    dir.display(), started.elapsed());
            }
        }
    };
    let text = fs::read_to_string(said).unwrap_or_else(|error| panic!("reading {}: {error}", said.display()));
    (status.code(), text)
}

const MARKER_V1: &str = "0u32";
const MARKER_V2: &str = "1u64";
const UNRELATED_V1: &str = "alpha";
const UNRELATED_V2: &str = "beta";
const E0308: &str = "(E0308 Mismatch)";

fn write_file(dir: &Path, rel: &str, text: &str) {
    let at = dir.join(rel);
    fs::create_dir_all(at.parent().expect("a file's folder")).unwrap_or_else(|error| panic!("making {}: {error}", at.display()));
    fs::write(&at, text).unwrap_or_else(|error| panic!("writing {}: {error}", at.display()));
}

/// Reuses pm-small's manifests and then replaces only the two source files and adds the
/// out-of-package inputs the macro reads or does not read.
fn causal_workspace(dir: &Path) {
    workspace(dir);
    write_file(
        dir,
        "mac/src/lib.rs",
        "use proc_macro::TokenStream;\n\n#[proc_macro]\npub fn same(_input: TokenStream) -> TokenStream {\n    include_str!(\"../../assets/marker.txt\").parse().unwrap()\n}\n",
    );
    write_file(
        dir,
        "app/src/main.rs",
        "fn main() {\n    let value: u32 = mac::same!();\n    let _ = value;\n}\n",
    );
    write_file(dir, "assets/marker.txt", MARKER_V1);
    write_file(dir, "assets/unrelated.txt", UNRELATED_V1);
}

fn write_marker(dir: &Path, text: &str) {
    write_file(dir, "assets/marker.txt", text);
}

fn write_unrelated(dir: &Path, text: &str) {
    write_file(dir, "assets/unrelated.txt", text);
}

fn assert_complete_clean(label: &str, (status, said): &(Option<i32>, String)) {
    assert_eq!(*status, Some(0), "{label}: expected success, got {status:?}:\n{said}");
    // include_str! outside the package can emit an include-outside-package warning.
    let closing = said.lines().rev().find(|line| line.contains(": blaze check")).expect("missing check verdict");
    assert!(closing.starts_with("0 errors:") || closing.starts_with("0 errors,"), "{label}: clean closing verdict:\n{said}");
    assert!(!said.contains("check is incomplete"), "{label}: the check was incomplete:\n{said}");
    let unchecked: Vec<&str> = said.lines().filter(|line| line.to_ascii_lowercase().contains("not checked")).collect();
    assert!(unchecked.is_empty(), "{label}: an item/body was unchecked: {unchecked:?}\n{said}");
    assert!(!said.contains(E0308), "{label}: the marker version should type check:\n{said}");
}

fn assert_caller_mismatch(label: &str, (status, said): &(Option<i32>, String)) {
    assert_eq!(*status, Some(1), "{label}: expected the caller to fail with a type error:\n{said}");
    let closing = said.lines().rev().find(|line| line.contains(": blaze check")).expect("missing check verdict");
    assert!(closing.starts_with("1 error:") || closing.starts_with("1 error,"), "{label}: the caller should be the only error:\n{said}");
    assert!(said.lines().any(|line| line.contains(E0308) && line.contains("app/src/main.rs")),
        "{label}: the macro's result should give E0308 at the call site:\n{said}");
    assert!(!said.contains("NOT checked") && !said.contains("check is incomplete"), "{label}: {said}");
    assert!(!said.contains(NO_DEFINITION) && !said.contains("error[macro-call-failed]"), "{label}: {said}");
}

#[test]
fn a_body_only_edit_expands_with_the_standing_macro_on_both_drivers() {
    let base = fresh_home("body_proc_macro_standing", true);
    let ws = base.join("ws");
    let home = base.join("home");
    workspace(&ws);
    assert_complete_clean("cold", &check_status(&ws, &home, "cold"));
    // New tokens on each command rule out a cache hit for the call itself.
    // The macro, caller signature, dependencies and all other inputs stand.
    for (driver, bad, good) in [("--driver=ready", "1u64", "2u32"), ("--driver=phases", "3u64", "4u32")] {
        let edit = |tokens: &str| {
            let source = format!("fn main() {{\n    let x: u32 = mac::same!({tokens});\n    let _ = x;\n}}\n");
            write_file(&ws, "app/src/main.rs", &source);
            check_with_output(&ws, &home, &base.join(format!("{tokens}.said")), driver, &[driver])
        };
        assert_caller_mismatch(driver, &edit(bad));
        assert_complete_clean(driver, &edit(good));
    }
}

#[test]
fn a_body_call_of_a_fn_like_proc_macro_goes_to_the_runner() {
    let home = fresh_home("body_proc_macro_call", true);
    let at = home.join("pm");
    let user_home = home.join("home");
    workspace(&at);
    let said = check(&at, &user_home);
    assert!(!said.contains(NO_DEFINITION), "the body call was looked up as a source definition (NoDefinition):\n{said}");
    assert!(!said.contains("error[macro-call-failed]"), "the self-compiled native proc-macro failed to expand in body position:\n{said}");
    assert!(!said.contains("error[types]"), "type checking failed after expanding `mac::same!(1 + 2)`:\n{said}");
    let modules_dir = user_home.join(blaze_paths::home::PROC_MACRO).join("modules");
    let published: Vec<_> = std::fs::read_dir(&modules_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", modules_dir.display()))
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join(blaze_proc_macro::module::NATIVE_MODULE_FILE).is_file())
        .collect();
    assert_eq!(published.len(), 1, "expected 1 self-compiled native proc-macro module in {}:\n{said}", modules_dir.display());
}

#[test]
fn an_included_proc_macro_input_alone_changes_a_warm_body_call() {
    let base = fresh_home("body_proc_macro_included_input", true);
    let ws = base.join("included");
    let home = base.join("home");
    causal_workspace(&ws);

    let cold = check_status(&ws, &home, "cold");
    assert_complete_clean("cold", &cold);

    let warm = check_status(&ws, &home, "warm");
    assert_complete_clean("warm", &warm);

    write_unrelated(&ws, UNRELATED_V2);
    let unrelated = check_status(&ws, &home, "unrelated");
    assert_complete_clean("unrelated control", &unrelated);

    write_marker(&ws, MARKER_V2);
    assert_caller_mismatch("included input", &check_status(&ws, &home, "changed"));

    write_marker(&ws, MARKER_V1);
    let reverted = check_status(&ws, &home, "reverted");
    assert_complete_clean("reverted", &reverted);
}
