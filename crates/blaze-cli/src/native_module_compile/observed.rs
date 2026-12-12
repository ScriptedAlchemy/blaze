//! Native source reads, including failures a legacy Option callback cannot return.

use blaze_build_script::module_record::Digest;
use blaze_build_script::receipt::{Answer, DEFAULT_LIMITS, EnvAnswer, RelPath};
use blaze_expand::{HostAsk, HostError, HostWhy, ProcCall, Produced, ReadAnswer, ReadKind};
use blaze_fetch::FileBytes;
use blaze_ids::Hasher;
use blaze_proc_macro::{sandbox, vfs::Filetype};
use blaze_scope::resolve::{Found, SourceTexts, Unread};

use super::{CrateOrigin, FileUse, WorkerNativeSources};
use crate::sweep::{self, NativeFact};

impl<'a: 'w, 'p, 'w> WorkerNativeSources<'a, 'p, 'w> {
    fn unknown(&self, path: &str, why: &'static str) -> Unread<'w> {
        self.observations.fail(path, why);
        Unread { path: self.frame.alloc_str(path), why: self.frame.alloc(why) }
    }

    pub(super) fn host_failure(&self, ask: HostAsk, subject: &str, why: &'static str) -> HostError {
        self.observations.fail(subject, why);
        HostError { ask, why: HostWhy::Unreadable }
    }

    /// Resolve an exact command fact before consuming a newly discovered path.
    /// Known paths always retain their first answer. Each worker's independent
    /// extensions survive epoch resets and are compared at the coordinator join.
    fn settled(&self, path: &str, bytes: &mut bstd::mem::Bytes<'_>) -> Result<NativeFact, Unread<'w>> {
        for table in self.shared.covered {
            if let Ok(at) = table.binary_search_by(|(name, _)| name.cmp(&path)) {
                return Ok(table[at].1);
            }
        }
        if let Some(fact) = self.observations.extension(path) {
            return Ok(fact);
        }
        let relative = RelPath::new(path, DEFAULT_LIMITS.path_bytes)
            .map_err(|_| self.unknown(path, "NativeReceiptPathRefused"))?;
        // Keep the independent sweep answer, without building a one-row
        // certificate in the worker frame for every discovered path.
        let fact = sweep::settled_native_input(self.cx, self.shared.checkout, &self.shared.stamps, &relative, bytes)
            .map_err(|error| {
                self.observations.fail(path, error);
                self.unknown(path, "ModuleInputSnapshotUnproved")
            })?;
        self.observations.extend(path, fact).map_err(|why| self.unknown(path, why))?;
        Ok(fact)
    }

    fn checkout_bytes(&self, path: &str, usage: FileUse) -> Result<Option<&'w [u8]>, Unread<'w>> {
        self.checkout_read(path, usage, |bytes| -> &'w [u8] { self.frame.alloc_slice_copy(bytes) })
    }

    /// Keep the command's first answer and the consuming read independent.
    /// A sandbox digest can be checked in scratch without retaining another copy.
    fn checkout_read<T>(
        &self, path: &str, usage: FileUse, consume: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, Unread<'w>> {
        let mut bytes = self.scratch.borrow_mut();
        let expected = self.settled(path, &mut bytes)?;
        let answer = crate::native_compile_inputs::read_confined(self.cx, self.shared.checkout, &self.shared.stamps, path, &mut bytes)
            .map_err(|error| {
                self.observations.fail(path, error);
                self.unknown(path, "confined source observation failed")
            })?;
        let agreed = match (expected, answer) {
            (NativeFact::File { id, .. }, Answer::Present(digest)) => Digest::from_content(id) == digest,
            (NativeFact::Absent, Answer::Absent) => true,
            (_, Answer::Refused(_)) => return Err(self.unknown(path, "NativeReceiptPathRefused")),
            _ => false,
        };
        if !agreed {
            return Err(self.unknown(path, "ModuleInputChangedDuringCompile"));
        }
        self.observations.file(path, usage, answer).map_err(|why| self.unknown(path, why))?;
        match answer {
            Answer::Present(_) => Ok(Some(consume(bytes.as_slice()))),
            Answer::Absent => Ok(None),
            Answer::Refused(_) => Err(self.unknown(path, "NativeReceiptPathRefused")),
        }
    }

    fn bytes(&self, krate: usize, path: &str, usage: FileUse) -> Result<Option<&'w [u8]>, Unread<'w>> {
        let origin = self.shared.origins.get(krate).ok_or_else(|| self.unknown(path, "missing native crate origin"))?;
        let invalid = || self.unknown(path, "NativeReceiptPathRefused");
        let (view, prefix, dir) = match origin {
            CrateOrigin::Virtual { root, text } => return Ok((path == *root).then_some(text.as_bytes())),
            CrateOrigin::Checkout(member) => {
                let relative = path.strip_prefix(member.ws_prefix).ok_or_else(invalid)?;
                return self.checkout_bytes(relative, usage);
            }
            CrateOrigin::Toolchain { view, prefix } => (view, *prefix, ""),
            CrateOrigin::Pack { view, prefix, dir } => (view, *prefix, *dir),
        };
        // An opened immutable pack's index can prove absence. An unreadable entry
        // or a submodule without its own admitted pack cannot.
        let rel = path.strip_prefix(prefix).ok_or_else(invalid)?;
        let name;
        let inner = if dir.is_empty() {
            rel
        } else {
            name = blaze_own::format_in!(self.alloc, "{dir}/{rel}");
            name.as_str()
        };
        if view.submodule_covering(inner).is_some() {
            return Err(self.unknown(path, "unavailable source submodule"));
        }
        let Some(entry) = view.find_entry(inner) else { return Ok(None) };
        match entry.read_in(self.frame) {
            Ok(FileBytes::Borrowed(bytes)) => Ok(Some(bytes)),
            Ok(FileBytes::Owned(bytes)) => Ok(Some(self.frame.alloc_slice_copy(bytes.as_slice()))),
            Err(_) => Err(self.unknown(path, "cannot decode pinned source entry")),
        }
    }

    pub(super) fn observed_text(&self, krate: usize, path: &str, usage: FileUse) -> Found<&'w str, Unread<'w>> {
        match self.bytes(krate, path, usage) {
            Ok(Some(bytes)) => match core::str::from_utf8(bytes) {
                Ok(text) => Found::Known(text),
                Err(_) => Found::Unknown(self.unknown(path, "native source is not UTF-8")),
            },
            Ok(None) => Found::Absent,
            Err(error) => Found::Unknown(error),
        }
    }

    pub(super) fn observed_data(&self, krate: usize, from: &str, path: &str) -> Found<&'w [u8], Unread<'w>> {
        let usage = match self.shared.origins.get(krate) {
            Some(CrateOrigin::Checkout(member)) => {
                let Some(caller) = from.strip_prefix(member.ws_prefix) else {
                    return Found::Unknown(self.unknown(from, "unanchored native include caller"));
                };
                let Some(unit) = self.shared.units.get(krate) else {
                    return Found::Unknown(self.unknown(from, "missing include unit"));
                };
                let mut cell = Hasher::new("blaze native compiler include cell 1");
                cell.part(unit.text().as_bytes()).part(caller.as_bytes());
                FileUse::Data { cell: Digest::from_content(cell.finish()) }
            }
            // Immutable packs and compiler-owned virtual sources require no checkout row.
            _ => FileUse::Source,
        };
        match self.bytes(krate, path, usage) {
            Ok(bytes) => Found::of_table(bytes),
            Err(error) => Found::Unknown(error),
        }
    }

    pub(super) fn observed_env(
        &self, krate: usize, name: &str, answer: Result<EnvAnswer, HostError>,
    ) -> Result<(), HostError> {
        let answer = answer.inspect_err(|_| self.observations.fail(name, "unknown compile environment"))?;
        let unit = self.shared.units.get(krate).ok_or_else(|| self.host_failure(HostAsk::Env, name, "missing native unit"))?;
        self.observations.env(*unit, name, answer).map_err(|why| self.host_failure(HostAsk::Env, name, why))
    }

    pub(super) fn observed_output(
        &self, krate: usize, path: &str, answer: Result<Option<&[u8]>, HostError>,
    ) -> Result<(), HostError> {
        answer.inspect_err(|_| self.observations.fail(path, "unreadable generated output"))?;
        // Both a successful read and an explicit absence depend on the joined
        // output record. A producer-less absence would not be evidence.
        let Some(Some((producer, id))) = self.shared.outputs.get(krate) else {
            return Err(self.host_failure(HostAsk::Include, path, "missing output producer"));
        };
        self.observations.output(*producer, *id).map_err(|why| self.host_failure(HostAsk::Include, path, why))
    }

    /// The hook returns the sandbox's read list on a fresh run and on a kept
    /// expansion. Match its digest before translating it to the receipt domain.
    pub(super) fn observed_expansion(
        &self, krate: usize, call: &ProcCall<'_>, produced: &Produced<'_>,
    ) -> Result<(), HostError> {
        for read in produced.reads.list() {
            let subject = produced.reads.subject(read);
            let fail = |why| self.host_failure(HostAsk::ProcMacro, subject, why);
            if read.kind != ReadKind::ProcMacro {
                return Err(fail("unsupported native macro observation"));
            }
            let digest = if subject == sandbox::CALL_FILE {
                Some(sandbox::call_file_digest(call.file.map_err(|_| fail("unknown call file"))?))
            } else if let Some(name) = subject.strip_prefix("env:") {
                self.read_env(krate, name)?.map(|value| sandbox::digest(value.as_bytes()))
            } else if let Some((kind, path)) = subject.split_once(':') {
                let usage = match kind {
                    "file" => FileUse::Source,
                    "stat" | "lstat" => FileUse::Probe,
                    "dir" => return Err(fail("native receipt cannot prove a directory listing")),
                    "link" => return Err(fail("NativeReceiptPathRefused")),
                    _ if kind.ends_with("-hex") => return Err(fail("NativeReceiptPathRefused")),
                    _ => return Err(fail("native receipt cannot prove this sandbox subject")),
                };
                match self.shared.origins.get(krate) {
                    // The no-follow read proves a regular file or an explicit
                    // absence. Stat and lstat agree on both. The receipt keeps
                    // the stronger content fact used by module probe replay.
                    Some(CrateOrigin::Checkout(_)) => self.checkout_read(path, usage, |bytes| {
                        if usage == FileUse::Probe {
                            sandbox::stat_digest(Filetype::RegularFile, bytes.len() as u64)
                        } else {
                            sandbox::digest(bytes)
                        }
                    }).map_err(|_| fail("unproved sandbox file"))?,
                    // The package was built exclusively from an admitted immutable pack.
                    Some(CrateOrigin::Pack { .. }) => continue,
                    _ => return Err(fail("unknown macro package")),
                }
            } else {
                return Err(fail("native receipt cannot prove this sandbox subject"));
            };
            if read.answer != digest.map_or(ReadAnswer::Absent, ReadAnswer::Digest) {
                return Err(fail("ModuleInputChangedDuringCompile"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_module_compile::{Capture, FrozenNativeSources, WorkspaceMember, capture, toolchain_env_facts};
    use blaze_build_script::receipt::{Fact, Subject};
    use blaze_ids::ContentId;
    use blaze_scope::crate_env::SeenRoot;
    use blaze_surface::Edition;
    use bstd::fs::{Content, Durable};
    use bstd::path::Path;

    fn with_sources(run: impl FnOnce(&bstd::cx::Cx, &FrozenNativeSources<'_, '_>, &Capture)) {
        let io = bstd::io::Io::sim(37);
        let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("simulation");
        let root = io.need_fs().expect("checkout").root();
        let clock = io.need_clock().expect("clock");
        let heap = blaze_own::testing::heap();
        let capture = Capture::new(heap.shared(), 2);
        let member = WorkspaceMember { ws_dir: std::path::PathBuf::new(), ws_prefix: "/checkout/7/", rel_dir: "pkg" };
        let mut facts = toolchain_env_facts("demo", "/checkout/7/pkg/");
        facts.package = Some(("demo", "1.0.0"));
        facts.seen = SeenRoot::member("pkg").expect("member");
        for (name, contents) in [
            ("pkg/build.rs", b"fn main() {}".as_slice()),
            ("pkg/module.rs", b"pub fn run() {}".as_slice()),
            ("shared.bin", b"\xff\x00".as_slice()),
        ] {
            root.publish(&cx, &Path::new(name).expect("path"), Content::bytes(contents), Durable::No).expect("write");
        }
        clock.sleep(&cx, core::time::Duration::from_millis(50)).expect("settle virtual checkout");
        let sources = FrozenNativeSources {
            origins: &[CrateOrigin::Checkout(member)],
            checkout: &root,
            stamps: crate::sweep::FromMeta::now(&clock),
            covered: [&[], &[]],
            capture: capture.workers(),
            units: &[Digest::sha256(b"demo unit")],
            outputs: &[Some((Digest::sha256(b"producer"), ContentId([3; 32])))],
            env_facts: &[Some(facts)],
            editions: &[Edition::E2024],
            proc_keys: &[],
            procs: None,
            heap,
        };
        run(&cx, &sources, &capture);
    }

    #[test]
    fn scope_and_body_reads_survive_worker_resets_without_becoming_admitted_command_facts() {
        with_sources(|cx, sources, capture| {
            let alloc = sources.heap.alloc();
            let main = "/checkout/7/pkg/build.rs";
            {
                let frame = blaze_mem::Frame::with_reserve(8 << 20, blaze_mem::Tag::Other).expect("scope frame");
                let scope = WorkerNativeSources::new_in(sources, cx, sources.capture.coordinator(), &frame);
                assert!(matches!(scope.source(0, main), Found::Known("fn main() {}")));
                assert!(matches!(scope.module_probe(0, "/checkout/7/pkg/module.rs"), Found::Known(_)));
                assert!(matches!(scope.module_probe(0, "/checkout/7/pkg/module/mod.rs"), Found::Absent));
            }
            for index in [0, 1] {
                let frame = blaze_mem::Frame::with_reserve(8 << 20, blaze_mem::Tag::Other).expect("worker frame");
                let partition = sources.capture.worker(index).expect("worker");
                let worker = WorkerNativeSources::new_in(sources, cx, partition, &frame);
                assert!(matches!(worker.source_data(0, main, "/checkout/7/shared.bin"), Found::Known(bytes) if bytes == b"\xff\x00"));
                assert_eq!(worker.read_env(0, "CARGO_CRATE_NAME"), Ok(Some("demo")));
                assert_eq!(worker.read_env(0, "NOT_DEFINED"), Ok(None));
                worker.observe_output(0, "generated/out", Ok(None)).expect("absent in joined output");
            }
            assert!(capture.current(alloc).expect("current evidence").is_empty());
            let receipt = capture.seal(alloc).expect("merged receipt");
            let rows = receipt.rows();
            assert_eq!(rows.len(), 7);
            assert!(rows.iter().any(|row| matches!(&row.subject, Subject::CheckoutFile(path) if path.as_str() == "pkg/build.rs")));
            assert!(rows.iter().any(|row| matches!(&row.subject, Subject::ModuleProbe(path) if path.as_str() == "pkg/module/mod.rs")
                && row.fact == Fact::Content(Answer::Absent)));
            assert!(rows.iter().any(|row| matches!(&row.subject, Subject::IncludeData { path, .. } if path.as_str() == "shared.bin")
                && row.fact == Fact::Content(Answer::Present(Digest::checkout_file(b"\xff\x00")))));
            let actual = capture::env_answer(sources.env_facts[0].expect("facts"), "CARGO_CRATE_NAME", &[], alloc).expect("env");
            assert!(rows.iter().any(|row| matches!(&row.subject, Subject::CompileEnv { unit, name }
                if name.as_str() == "CARGO_CRATE_NAME" && unit.as_str() == sources.units[0].text()) && row.fact == Fact::Env(actual)));
            assert!(rows.iter().any(|row| matches!(&row.subject, Subject::ProducerOutput { producer }
                if producer.as_str() == Digest::sha256(b"producer").text()) && row.fact == Fact::Record(Digest::from_content(ContentId([3; 32])))));
        });
    }

    #[test]
    fn macro_expansion_reads_are_workspace_relative_and_must_match_the_sandbox() {
        use blaze_expand::{CallPath, ProcKind, Reads, TokenStream};
        use blaze_own::Vec;

        let actual = b"\xff\x00".as_slice();
        for (bytes, size) in [(actual, 2u64), (b"changed".as_slice(), 2), (actual, 3)] {
            with_sources(|cx, sources, capture| {
                let alloc = sources.heap.alloc();
                let reader = WorkerNativeSources::new_in(sources, cx, sources.capture.coordinator(), cx.frame());
                let input = TokenStream::new_in(alloc);
                let call = ProcCall {
                    kind: ProcKind::FnLike, input: &input, attr_args: None,
                    file: Ok("pkg/build.rs"), call_path: CallPath::Written,
                };
                let mut reads = Reads::new_in(alloc);
                for (subject, answer) in [
                    (sandbox::CALL_FILE, ReadAnswer::Digest(sandbox::call_file_digest("pkg/build.rs"))),
                    ("env:CARGO_MANIFEST_DIR", ReadAnswer::Digest(sandbox::digest(b"/workspace/pkg"))),
                    ("lstat:pkg/config", ReadAnswer::Absent),
                    ("stat:shared.bin", ReadAnswer::Digest(sandbox::stat_digest(Filetype::RegularFile, size))),
                    ("file:pkg/missing.rs", ReadAnswer::Absent),
                    ("file:shared.bin", ReadAnswer::Digest(sandbox::digest(bytes))),
                ] {
                    reads.push(ReadKind::ProcMacro, subject, answer).expect("sandbox read");
                }
                let produced = Produced {
                    tokens: TokenStream::new_in(alloc), origins: Vec::new_in(alloc), reads,
                    diagnostics: Vec::new_in(alloc), text: Vec::new_in(alloc),
                };
                let result = reader.observed_expansion(0, &call, &produced);
                if bytes != actual || size != 2 {
                    assert!(result.is_err());
                    let why = capture.seal(alloc).expect_err("mismatched sandbox digest must prevent publication");
                    assert!(why.to_string().contains("ModuleInputChangedDuringCompile"));
                    return;
                }
                result.expect("the sandbox and command agree");
                let receipt = capture.seal(alloc).expect("checkout and environment reads");
                let rows = receipt.rows();
                assert_eq!(rows.len(), 5);
                assert!(rows.iter().any(|row| matches!(&row.subject, Subject::ModuleProbe(path) if path.as_str() == "pkg/config")
                    && row.fact == Fact::Content(Answer::Absent)));
                assert!(rows.iter().any(|row| matches!(&row.subject, Subject::ModuleProbe(path) if path.as_str() == "shared.bin")
                    && row.fact == Fact::Content(Answer::Present(Digest::checkout_file(actual)))));
                assert!(rows.iter().any(|row| matches!(&row.subject, Subject::CheckoutFile(path) if path.as_str() == "shared.bin")
                    && row.fact == Fact::Content(Answer::Present(Digest::checkout_file(bytes)))));
                assert!(rows.iter().any(|row| matches!(&row.subject, Subject::CheckoutFile(path) if path.as_str() == "pkg/missing.rs")
                    && row.fact == Fact::Content(Answer::Absent)));
                assert!(rows.iter().any(|row| matches!(&row.subject, Subject::CompileEnv { name, .. } if name.as_str() == "CARGO_MANIFEST_DIR")
                    && row.fact == Fact::Env(blaze_scope::resolve::compile_env_answer(Some("/workspace/pkg"), None))));
            });
        }
    }

    #[test]
    fn std_arch_is_synthesized_for_std_only_and_unknown_metadata_stays_unknown() {
        let alloc = blaze_own::testing::heap().alloc();
        let std = toolchain_env_facts("std", "/sysroot/std/");
        let core = toolchain_env_facts("core", "/sysroot/core/");
        let arch = "test-target";
        let atoms = [("target_arch", Some(arch))];
        assert_eq!(
            capture::env_answer(std, "STD_ENV_ARCH", &atoms, alloc).expect("synthesized cfg"),
            blaze_scope::resolve::compile_env_answer(Some(arch), None),
        );
        assert_eq!(capture::env_answer(std, "STD_ENV_ARCH", &[], alloc).expect("no arch"), EnvAnswer::Unset);
        assert_eq!(capture::env_answer(core, "STD_ENV_ARCH", &atoms, alloc).expect("not std"), EnvAnswer::Unset);
        assert!(capture::env_answer(std, "CARGO_PKG_NAME", &atoms, alloc).is_err());
    }

    #[test]
    fn an_unknown_hidden_by_an_option_callback_still_prevents_sealing() {
        with_sources(|cx, sources, capture| {
            let reader = WorkerNativeSources::new_in(sources, cx, sources.capture.coordinator(), cx.frame());
            assert_eq!(reader.read(0, "/checkout/7/shared.bin"), None, "the file exists but is not text");
            let error = capture.seal(sources.heap.alloc()).expect_err("UTF-8 error must stick");
            assert!(error.to_string().contains("UTF-8"));
        });
    }

    #[test]
    fn a_failed_output_lookup_or_missing_producer_cannot_prove_absence() {
        for krate in [0, 1] {
            with_sources(|cx, sources, capture| {
                let reader = WorkerNativeSources::new_in(sources, cx, sources.capture.coordinator(), cx.frame());
                let input = if krate == 0 {
                    Err(HostError { ask: HostAsk::Include, why: HostWhy::Unreadable })
                } else {
                    Ok(None)
                };
                assert!(reader.observe_output(krate, "generated/out", input).is_err());
                assert!(capture.seal(sources.heap.alloc()).is_err());
            });
        }
    }

    #[test]
    fn disagreements_across_workers_cannot_be_ordered_away() {
        with_sources(|cx, sources, capture| {
            for (index, answer) in [EnvAnswer::Unset, EnvAnswer::Present(Digest::sha256(b"grant"))].into_iter().enumerate() {
                let worker = WorkerNativeSources::new_in(sources, cx, sources.capture.worker(index).expect("worker"), cx.frame());
                worker.observe_env(0, "FEATURE", Ok(answer)).expect("individual answer");
            }
            assert!(capture.seal(sources.heap.alloc()).expect_err("conflicting answers").to_string().contains("conflicting module read"));
        });
    }
}
