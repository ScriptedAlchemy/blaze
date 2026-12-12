//! CLI adapter for the sans-IO native compiler-input receipt core.
//!
//! The core in `blaze_build_script::receipt` owns subjects, answers, sinks, sealing, codec and
//! replay.  This module is the thin command-side driver: it owns one per-worker
//! [`ReceiptSink`], performs only the sweep/question boundary, and implements
//! [`CurrentInputs`] over facts the command already owns.
//!
//! Live observation is separate from replay. [`SweepInputs`] has no filesystem capability.

use core::fmt;

use blaze_build_script::module_record::{Digest, NativeSelection};
use blaze_build_script::receipt::{
    self, Answer, CurrentInputs, EnvAnswer, Fact, Limits, ReceiptError, ReceiptSink, Refusal,
    RelPath, Row, SealedReceipt, Subject, Text, UnitKey,
};
use blaze_ids::ContentId;
use blaze_own::{Alloc, Vec};
use bstd::cx::Cx;
use bstd::fs::{Dir, ReadWrite};
use bstd::mem::Bytes;

use crate::sweep::{self, NativeFact, NativeRead, NativeSnapshotError, Rows, Stamps};

/// The command's mutable session for one native module compilation.
///
/// Workers obtain [`WorkerSink`] handles.  The coordinator calls [`Session::seal`] after all
/// workers finish; `CurrentInputs` is supplied by [`SweepInputs`] at lookup/publication time.
#[derive(Debug)]
pub(crate) struct Session<'a> {
    limits: Limits,
    alloc: Alloc<'a>,
    sinks: Vec<ReceiptSink<'a>, Alloc<'a>>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(
        alloc: Alloc<'a>,
        limits: Limits,
        workers: usize,
    ) -> Result<Self, AdapterError> {
        if workers == 0 {
            return Err(AdapterError::NoWorkers);
        }
        let mut sinks = Vec::new_in(alloc);
        for _ in 0..workers {
            sinks.push(ReceiptSink::new(alloc, limits));
        }
        Ok(Self { limits, alloc, sinks })
    }

    pub(crate) fn sink(&mut self, worker: usize) -> Result<WorkerSink<'_, 'a>, AdapterError> {
        // The count is read before `get_mut` borrows the vector for the returned element.
        let count = self.sinks.len();
        let sink =
            self.sinks.get_mut(worker).ok_or(AdapterError::UnknownWorker { worker, count })?;
        Ok(WorkerSink { sink })
    }

    pub(crate) fn seal(self) -> Result<SealedReceipt<'a>, ReceiptError<'a>> {
        SealedReceipt::merge(&self.sinks, self.limits, self.alloc)
    }
}

/// A worker's narrow handle to its partition.
#[derive(Debug)]
pub(crate) struct WorkerSink<'w, 'a> {
    sink: &'w mut ReceiptSink<'a>,
}

impl<'w, 'a> WorkerSink<'w, 'a> {
    pub(crate) fn record(&mut self, row: receipt::Row<'a>) -> Result<(), ReceiptError<'a>> {
        self.sink.record(row)
    }
}

/// Environment facts captured by the command for one stable unit.
///
/// `answer` is the existing opaque `CrateEnv::caller_fact`/deterministic fact digest.  The adapter
/// never carries or serializes the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvFact<'a> {
    pub unit: UnitKey<'a>,
    pub name: &'a str,
    pub answer: EnvAnswer,
}

/// The command supplies the result of its trusted producer lookup or admitted output
/// record. A selection binds the executable digest and its key, even for identical bytes.
#[derive(Clone, Debug)]
pub(crate) enum RecordFact<'a> {
    Selection { unit: UnitKey<'a>, role: &'a str, selected: NativeSelection },
    Output { producer: UnitKey<'a>, id: ContentId },
}

impl<'a> RecordFact<'a> {
    pub(crate) fn into_row(self) -> Row<'a> {
        match self {
            Self::Selection { unit, role, selected } => {
                Row::dependency_selection(unit, role, Digest::from_content(crate::script_modules::selected_out(selected)))
            }
            Self::Output { producer, id } => Row::producer_output(producer, Digest::from_content(id)),
        }
    }
}

/// Compile-time capture. On success `bytes` contains the exact bytes the compiler must
/// consume. It is not a source of publication evidence.
pub(crate) fn read_confined<'p>(
    cx: &Cx, root: &Dir<ReadWrite>, stamps: &impl Stamps, path: &'p str, bytes: &mut Bytes<'_>,
) -> Result<Answer, ReceiptError<'p>> {
    let Ok(path) = RelPath::new(path, receipt::DEFAULT_LIMITS.path_bytes) else {
        bytes.truncate(0);
        return Ok(Answer::Refused(Refusal::UnsupportedPath));
    };
    match sweep::read_native_input(cx, root, stamps, &path, bytes)? {
        NativeRead::File { id, .. } => Ok(Answer::Present(Digest::from_content(id))),
        NativeRead::Absent => Ok(Answer::Absent),
        NativeRead::Refused(reason) => Ok(Answer::Refused(reason)),
    }
}

/// A frozen projection of the current sweep and this module's command-side facts.
/// The path index borrows the command's rows. The remaining answers are admitted
/// through the same bounded, conflict-checking subject codec used for capture.
#[derive(Debug)]
pub(crate) struct SweepInputs<'a> {
    files: Vec<(&'a str, NativeFact), Alloc<'a>>,
    admitted: SealedReceipt<'a>,
}

impl<'a> SweepInputs<'a> {
    pub(crate) fn new(
        rows: &'a Rows<'_>, stamps: &impl Stamps,
        envs: impl IntoIterator<Item = EnvFact<'a>>,
        records: impl IntoIterator<Item = RecordFact<'a>>,
        alloc: Alloc<'a>,
    ) -> Result<Self, ReceiptError<'a>> {
        let files = rows.native_snapshot(stamps, alloc, |path| path).map_err(|error| match error {
            NativeSnapshotError::Unsettled(path) | NativeSnapshotError::Conflicting(path) => {
                ReceiptError::SnapshotUnsettled { path: Text::borrowed(path) }
            }
        })?;
        let mut admitted = ReceiptSink::new(alloc, receipt::DEFAULT_LIMITS);
        for env in envs {
            admitted.record(Row::compile_env(env.unit, env.name, env.answer))?;
        }
        for record in records {
            admitted.record(record.into_row())?;
        }
        Ok(Self { files, admitted: admitted.seal()? })
    }

    fn fact(&self, subject: &Subject<'_>) -> Option<Fact> {
        let rows = self.admitted.rows();
        rows.binary_search_by(|row| row.subject.cmp(subject)).ok().map(|i| rows[i].fact)
    }

    /// A candidate miss can request compilation. A publication mismatch must stop it.
    pub(crate) fn verify_publication<'r>(
        &self, receipt: &SealedReceipt<'r>, alloc: Alloc<'r>,
    ) -> Result<receipt::CurrentProof, PublicationError<'r>> {
        match receipt::replay(receipt, self, alloc).map_err(PublicationError::Unproved)? {
            receipt::Replay::Holds(proof) => Ok(proof),
            receipt::Replay::Miss(change) => Err(PublicationError::Changed(change)),
        }
    }
}

#[derive(Debug)]
pub(crate) enum PublicationError<'a> {
    Changed(receipt::InputChanged<'a>),
    Unproved(ReceiptError<'a>),
}

impl fmt::Display for PublicationError<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed(change) => write!(out, "ModuleInputChangedDuringCompile for {:?}", change.subject),
            Self::Unproved(error) => write!(out, "ModuleInputSnapshotUnproved ({error})"),
        }
    }
}

impl core::error::Error for PublicationError<'_> {}

impl CurrentInputs for SweepInputs<'_> {
    fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
        let path = match subject {
            Subject::CheckoutFile(path) | Subject::ModuleProbe(path) | Subject::IncludeData { path, .. } => path,
            _ => {
                return Err(ReceiptError::InvalidModuleReceipt {
                    detail: "content replay received non-content subject",
                });
            }
        };
        match self.files.binary_search_by(|(name, _)| name.cmp(&path.as_str())).ok().map(|i| self.files[i].1) {
            Some(NativeFact::File { id, .. }) => Ok(Answer::Present(Digest::from_content(id))),
            Some(NativeFact::Absent) => Ok(Answer::Absent),
            None => Err(ReceiptError::SnapshotUnsettled { path: path.text().clone() }),
        }
    }

    fn env<'a>(
        &self,
        unit: UnitKey<'a>,
        name: Text<'a>,
    ) -> Result<EnvAnswer, ReceiptError<'a>> {
        let subject = Subject::CompileEnv { unit, name };
        if let Some(Fact::Env(answer)) = self.fact(&subject) {
            return Ok(answer);
        }
        match subject {
            Subject::CompileEnv { unit, name } => Err(ReceiptError::UnknownCompileEnv { unit, name }),
            _ => unreachable!("constructed as compile environment"),
        }
    }

    fn record<'a>(&self, subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
        match self.fact(subject) {
            Some(Fact::Record(digest)) => Ok(digest),
            _ => Err(ReceiptError::MissingProof { detail: "no admitted producer selection or output for this subject" }),
        }
    }
}

/// Adapter session/worker failures. Observation failures use [`ReceiptError`] so replay cannot
/// compare an operational failure as a fact.
#[derive(Debug)]
pub(crate) enum AdapterError {
    NoWorkers,
    UnknownWorker { worker: usize, count: usize },
}

impl fmt::Display for AdapterError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoWorkers => {
                out.write_str("native compiler input session has no worker partitions")
            }
            Self::UnknownWorker { worker, count } => {
                write!(out, "unknown receipt worker {worker}; session has {count} partitions")
            }
        }
    }
}

impl core::error::Error for AdapterError {}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use blaze_build_script::module_record::{NativeArtifacts, NativeOwner, NativeRequest, NativeSafety};
    use blaze_build_script::safety::TargetKind;
    use bstd::fs::{Content, Unsynced};
    use bstd::path::Path;

    use super::*;
    use crate::sweep::{ABSENT, FromMeta, LeafKind, POST_GRAPH_MACRO};

    #[test]
    fn replay_uses_the_explicit_sweep_answer_even_if_the_file_has_since_appeared() {
        let io = bstd::io::Io::sim(17);
        let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("simulation context");
        let root = io.need_fs().expect("simulated checkout").root();
        let clock = io.need_clock().expect("simulated clock");
        let initial = FromMeta::now(&clock);
        let alloc = blaze_own::testing::heap().alloc();
        let limits = receipt::DEFAULT_LIMITS;
        let file = "build.rs";
        let source = b"fn main() {}";
        let path = RelPath::new(file, limits.path_bytes).expect("checkout path");
        let mut bytes = Bytes::new_in(cx.frame(), "observed source");
        let mut before = Rows::new_in(cx.frame());
        sweep::sweep_native_input(&cx, &root, &initial, &path, &mut before, &mut bytes).expect("absent candidate");
        let inputs = SweepInputs::new(&before, &initial, [], [], alloc).expect("initial sweep");
        let probe = Subject::ModuleProbe(path.clone());
        assert_eq!(inputs.content(&probe), Ok(Answer::Absent));
        assert_eq!(read_confined(&cx, &root, &initial, ".", &mut bytes), Ok(Answer::Refused(Refusal::Directory)));
        assert_eq!(read_confined(&cx, &root, &initial, "../build.rs", &mut bytes), Ok(Answer::Refused(Refusal::UnsupportedPath)));
        root.publish_unsynced(&cx, &Path::new(file).expect("file"), Content::bytes(source), Unsynced::No)
            .expect("publish source");
        let digest = Digest::checkout_file(source);
        assert_eq!(read_confined(&cx, &root, &initial, file, &mut bytes), Ok(Answer::Present(digest)));
        assert_eq!(bytes.as_slice(), source);
        assert_eq!(inputs.content(&probe), Ok(Answer::Absent), "replay must not re-stat the file");
        let expired = cx.until(bstd::Deadline::at(Duration::ZERO));
        assert!(matches!(
            read_confined(&expired, &root, &initial, file, &mut bytes),
            Err(ReceiptError::ObservationFailed { path, .. }) if path.as_str() == file
        ));

        let mut session = Session::new(alloc, limits, 1).expect("one worker");
        session.sink(0).expect("worker").record(Row::checkout_read(path.clone(), digest)).expect("row");
        let receipt = session.seal().expect("seal");
        let Ok(receipt::Replay::Miss(change)) = receipt::replay(&receipt, &inputs, alloc) else {
            panic!("candidate changed");
        };
        assert_eq!(change.current, Fact::Content(Answer::Absent));
        assert!(matches!(inputs.verify_publication(&receipt, alloc), Err(PublicationError::Changed(changed)) if changed == change));

        let mut after = Rows::new_in(cx.frame());
        assert!(matches!(
            sweep::sweep_native_input(&cx, &root, &initial, &path, &mut after, &mut bytes),
            Err(ReceiptError::SnapshotUnsettled { .. })
        ));
        assert!(after.rows.is_empty(), "a racy read must leave no usable answer");
        clock.sleep(&cx, Duration::from_millis(50)).expect("advance simulation past stamp granularity");
        let settled = FromMeta::now(&clock);
        sweep::sweep_native_input(&cx, &root, &settled, &path, &mut after, &mut bytes).expect("settled source");
        {
            let current = SweepInputs::new(&after, &settled, [], [], alloc).expect("settled sweep");
            assert_eq!(current.content(&probe), Ok(Answer::Present(digest)));
            assert_eq!(current.verify_publication(&receipt, alloc).expect("same command facts").rows(), 1);
            assert!(matches!(SweepInputs::new(&after, &initial, [], [], alloc), Err(ReceiptError::SnapshotUnsettled { .. })));
        }
        let same = after.rows[0].native_input(file).expect("settled file");
        same.push(file, &mut after);
        assert_eq!(after.native_files(&settled, cx.frame()).expect("one distinct answer"), &[(file, same)]);
        NativeFact::Absent.push(file, &mut after);
        assert!(matches!(SweepInputs::new(&after, &settled, [], [], alloc),
            Err(ReceiptError::SnapshotUnsettled { path }) if path.as_str() == file));
        match bstd::test::expect_err(after.native_files(&settled, cx.frame())) {
            crate::CliError::NativeInput { why } => assert!(why.contains("conflicting native input snapshots for build.rs")),
            other => panic!("wrong conflict refusal: {other}"),
        }
    }

    #[test]
    fn unknown_and_legacy_rows_do_not_prove_a_negative_even_for_a_decoded_receipt() {
        let io = bstd::io::Io::sim(19);
        let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("simulation context");
        let stamps = FromMeta::now(&io.need_clock().expect("simulated clock"));
        let alloc = blaze_own::testing::heap().alloc();
        let limits = receipt::DEFAULT_LIMITS;
        let file = "src/optional.rs";
        let mut rows = Rows::new_in(cx.frame());
        for kind in [LeafKind::Slot, LeafKind::MacroFile, LeafKind::ScriptFile] {
            rows.push(kind, ABSENT, file, None, ContentId([0; 32]));
        }
        let error = {
            let inputs = SweepInputs::new(&rows, &stamps, [], [], alloc).expect("legacy inputs");
            let mut sink = ReceiptSink::new(alloc, limits);
            sink.record(Row::checkout_absent(RelPath::new(file, limits.path_bytes).expect("path"))).expect("row");
            let encoded = receipt::encode(&sink.seal().expect("seal"), alloc);
            let decoded = receipt::decode(encoded.as_str(), limits, alloc).expect("decode");
            inputs.verify_publication(&decoded, alloc).expect_err("no exact negative")
        };
        assert!(matches!(error, PublicationError::Unproved(ReceiptError::SnapshotUnsettled { path }) if path.as_str() == file));
        rows.push(LeafKind::NativeInput, POST_GRAPH_MACRO, file, None, ContentId([1; 32]));
        assert!(matches!(SweepInputs::new(&rows, &stamps, [], [], alloc), Err(ReceiptError::SnapshotUnsettled { .. })));
    }

    #[test]
    fn command_facts_are_bound_to_the_exact_unit_name_role_and_selected_record() {
        let io = bstd::io::Io::sim(23);
        let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("simulation context");
        let stamps = FromMeta::now(&io.need_clock().expect("simulated clock"));
        let rows = Rows::new_in(cx.frame());
        let alloc = blaze_own::testing::heap().alloc();
        let key = |name| UnitKey::new(name, receipt::DEFAULT_LIMITS.unit_bytes).expect("unit");
        let unit = key("source/pkg/build");
        let other = key("source/pkg/lib");
        let env = EnvFact { unit: unit.clone(), name: "FEATURE", answer: EnvAnswer::Unset };
        let present = EnvAnswer::Present(Digest::sha256(b"caller fact"));
        let empty = ReceiptSink::new(alloc, receipt::DEFAULT_LIMITS).seal().expect("pinned sources");
        let selection = |key| {
            let request = NativeRequest {
                kind: TargetKind::BuildScript, name: "producer", version: "1.0.0",
                target: crate::graph::TRIPLE, producer: Digest::sha256(b"compiler"),
                inputs: Digest::sha256(key), owner: NativeOwner::Pinned { source: Digest::sha256(b"source") },
            };
            let outputs = NativeArtifacts::BuildScript {
                binary: Digest::sha256(b"same binary"), dylib: None, traced: false, safety: NativeSafety::MemUnsafeOnly,
            };
            let selected = request.seal(&empty, outputs, alloc).expect("verified artifact set").selection();
            RecordFact::Selection { unit: unit.clone(), role: "build", selected }
        };
        let output_id = ContentId([8; 32]);
        let output = RecordFact::Output { producer: unit.clone(), id: output_id };
        let inputs = SweepInputs::new(
            &rows, &stamps,
            [env.clone(), EnvFact { unit: other.clone(), name: "FEATURE", answer: present }],
            [selection(b"key1"), output.clone()], alloc,
        ).expect("command facts");
        assert_eq!(inputs.env(unit.clone(), Text::borrowed("FEATURE")), Ok(EnvAnswer::Unset));
        assert_eq!(inputs.env(other.clone(), Text::borrowed("FEATURE")), Ok(present));
        assert!(matches!(inputs.env(unit.clone(), Text::borrowed("MISSING")), Err(ReceiptError::UnknownCompileEnv { .. })));
        assert_eq!(inputs.record(&output.into_row().subject), Ok(Digest::from_content(output_id)));
        let selected = selection(b"key1").into_row();
        assert_eq!(inputs.record(&selected.subject).map(Fact::Record), Ok(selected.fact));
        let different = selection(b"key2").into_row();
        assert_ne!(selected.fact, different.fact, "a selection binds the key even for identical executables");
        assert!(matches!(
            inputs.record(&Subject::DependencySelection { unit: unit.clone(), role: Text::borrowed("proc-macro") }),
            Err(ReceiptError::MissingProof { .. })
        ));
        assert!(matches!(inputs.record(&Subject::ProducerOutput { producer: other }), Err(ReceiptError::MissingProof { .. })));
        assert!(matches!(
            SweepInputs::new(&rows, &stamps, [], [selection(b"key1"), selection(b"key2")], alloc),
            Err(ReceiptError::ConflictingModuleRead { .. })
        ));
        assert!(matches!(
            SweepInputs::new(&rows, &stamps, [env.clone(), EnvFact { answer: present, ..env }], [], alloc),
            Err(ReceiptError::ConflictingModuleRead { .. })
        ));
    }
}
