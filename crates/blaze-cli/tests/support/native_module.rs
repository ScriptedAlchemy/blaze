//! Process and catalog evidence shared by the native compiler fixtures.

use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use blaze_build_script::module_record::{Digest, NATIVE_SELECTION_BYTES, NativeSelection};
use blaze_build_script::receipt::{Answer, Fact, SealedReceipt, Subject};
use blaze_build_script::safety::TargetKind;

const DEADLINE: Duration = Duration::from_secs(300);
const REAP: Duration = Duration::from_secs(10);

/// Redirect both streams to a file so the process cannot block on a full pipe.
/// The PID identifies the jobserver FIFO in the native script fixture.
pub fn run(dir: &Path, home: &Path, word: &str, args: &[&str], said: &Path) -> (u32, ExitStatus, String) {
    let file = File::create(said).unwrap_or_else(|error| panic!("making {}: {error}", said.display()));
    let file_err = file.try_clone().expect("the output file, twice");
    let mut child = Command::new(env!("CARGO_BIN_EXE_blaze"))
        .arg(word)
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env_remove(blaze_paths::env_vars::BLAZE_HOME)
        .env("CARGO_HOME", home.join(".cargo"))
        .env("PWD", dir)
        .env_remove("SDKROOT")
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(file_err))
        .spawn()
        .expect("blaze starts");
    let pid = child.id();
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
                panic!("waiting for blaze {word} {args:?} in {} after {:?}: {stopped:?}, kill {killed:?}, reap {reaped:?}",
                    dir.display(), started.elapsed());
            }
        }
    };
    let text = fs::read_to_string(said).unwrap_or_else(|error| panic!("reading {}: {error}", said.display()));
    assert!(status.code().is_some(), "blaze {word} {args:?} terminated by a signal ({status}):\n{text}");
    (pid, status, text)
}

pub fn assert_clean(label: &str, ok: bool, said: &str) {
    assert!(ok, "{label} failed:\n{said}");
    let closing = said.lines().rev().find(|line| line.contains(": blaze check"))
        .unwrap_or_else(|| panic!("{label} has no check verdict:\n{said}"));
    assert!(closing.starts_with("0 errors:") || closing.starts_with("0 errors,"), "{label}: {said}");
    assert!(!said.contains("check is incomplete") && !said.to_ascii_lowercase().contains("not checked"), "{label}: {said}");
}

/// A certificate hit has no phase table. A missing or unfamiliar profile is no evidence of reuse.
pub fn engine_phases(dir: &Path) -> Vec<(String, u32, u32, u32)> {
    let at = dir.join(blaze_paths::checkout::PROFILE);
    let text = fs::read_to_string(&at).unwrap_or_else(|error| panic!("reading {}: {error}", at.display()));
    let mut phases = Vec::new();
    if text.starts_with("certificate stood:") {
        return phases;
    }
    let mut lines = text.lines();
    assert!(lines.any(|line| line.starts_with("engine phases")), "unrecognized profile in {}:\n{text}", at.display());
    for line in lines.take_while(|line| line.starts_with("  ")) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let number = |at: usize| words[at].trim_end_matches(':').parse::<u32>().unwrap_or_else(|_| panic!("a phase row's numbers: {line}"));
        phases.push((words[0].to_owned(), number(1), number(2), number(3)));
    }
    phases
}

/// These fixtures start with an empty catalog. Every revision must name its own sealed
/// inputs and the executable that was actually published under that key.
pub fn inspect_revisions(home: &Path, kind: TargetKind, mut visit: impl FnMut(Digest, &SealedReceipt<'_>)) {
    let (catalog, image) = match kind {
        TargetKind::BuildScript => (home.join(blaze_paths::home::BUILD_SCRIPT_MODULES), "script.bin"),
        TargetKind::ProcMacro => (home.join(blaze_paths::home::PROC_MACRO).join("modules"), blaze_proc_macro::module::NATIVE_MODULE_FILE),
    };
    let alloc = blaze_own::testing::heap().alloc();
    for entry in fs::read_dir(&catalog).unwrap_or_else(|error| panic!("reading {}: {error}", catalog.display())) {
        let dir = entry.expect("a native module directory").path();
        let identity = fs::read_to_string(dir.join("identity")).expect("published identity");
        let (_, footer) = identity.rsplit_once("\noutputs ").expect("sealed native identity");
        let wire = blaze_hex::decode_lower_array::<NATIVE_SELECTION_BYTES>(footer.trim_end().as_bytes()).unwrap();
        let selected = NativeSelection::decode(&wire).expect("native selection");
        assert_eq!(selected.kind(), kind);
        assert_eq!(dir.file_name().unwrap().to_str().unwrap(), selected.key().text());
        let (_, receipt) = selected.check_identity(&identity, alloc).expect("selected identity");
        let bytes = fs::read(dir.join(image)).expect("published native image");
        assert_eq!(Digest::sha256(&bytes), selected.digest(), "image in {}", dir.display());
        visit(selected.key(), &receipt);
    }
}

/// Pair the included bytes with the module key. A control asset must be absent
/// from every kind of checkout observation, including a missing-file probe.
pub fn include_revisions(home: &Path, kind: TargetKind, included: &str, unread: &str) -> Vec<(Digest, Digest)> {
    let mut revisions = Vec::new();
    inspect_revisions(home, kind, |key, receipt| {
        let mut asset = None;
        for row in receipt.rows() {
            match &row.subject {
                Subject::IncludeData { path, .. } if path.as_str() == included => {
                    let Fact::Content(Answer::Present(digest)) = row.fact else { panic!("missing asset answer for {included}") };
                    if let Some(previous) = asset {
                        assert_eq!(previous, digest, "inconsistent reads of {included}");
                    }
                    asset = Some(digest);
                }
                Subject::IncludeData { path, .. } | Subject::CheckoutFile(path) | Subject::ModuleProbe(path) => {
                    assert_ne!(path.as_str(), unread, "control asset entered the compiler receipt");
                }
                Subject::CompileEnv { .. } | Subject::DependencySelection { .. } | Subject::ProducerOutput { .. } => {}
            }
        }
        revisions.push((asset.expect("body include missing from compiler receipt"), key));
    });
    revisions.sort_by(|a, b| a.0.text().cmp(b.0.text()));
    revisions
}
