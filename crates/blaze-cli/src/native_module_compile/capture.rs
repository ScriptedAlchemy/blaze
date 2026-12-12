//! Observations crossing a worker epoch. Worker frames are reset between batches and
//! a receipt's local allocator cannot cross threads. Keep bounded owned observations
//! per worker until the join, then seal them in the coordinator's heap.

use core::cell::Cell;

use blaze_build_script::module_record::Digest;
use blaze_build_script::receipt::{
    Answer, DEFAULT_LIMITS, EnvAnswer, Fact, ReceiptError, ReceiptSink, RelPath, Row, SealedReceipt, Subject,
    Text, UnitKey,
};
use blaze_core::lock::Lock as WorkerLock;
use blaze_ids::{ContentId, Hasher};
use blaze_manifest::lock::{Checksum, Lock, LockId, LockSource};
use blaze_own::{Alloc, BTreeMap, SharedAlloc, String, Vec};
use blaze_scope::crate_env::{CrateEnv, EnvFacts};
use blaze_scope::resolve::SourceTexts;
use blaze_unit_graph::{HostFeatureSide, UnitGraph, UnitId, UnitKind};

use super::{ModuleResult, SelfCompileError};
use crate::native_compile_inputs::{RecordFact, Session};
use crate::sweep::NativeFact;
use crate::engine_script_reads::{CheckoutRead, READS_CAP, ReadList};

/// One module task runs the host producers for its entire closure before checking
/// the candidate receipt. Their outputs belong in the receipt, but their runtime
/// reads must also wake the task that can recompute those outputs on a later edit.
/// These cells are rebuilt on every lookup, including a hit.
pub(crate) struct ModuleReads {
    pub(crate) receipt: Option<SealedReceipt<'static>>,
    runtime: core::cell::RefCell<BTreeMap<blaze_drive::Name, CheckoutRead, SharedAlloc<'static>>>,
}

impl ModuleReads {
    pub(crate) fn new(alloc: SharedAlloc<'static>) -> Self {
        Self { receipt: None, runtime: core::cell::RefCell::new(BTreeMap::new_in(alloc)) }
    }

    pub(super) fn producer(&self, package: &str, reads: ReadList) -> Result<(), SelfCompileError> {
        let mut runtime = self.runtime.borrow_mut();
        for read in reads {
            let name = read.name();
            if let Some(prior) = runtime.get(&name) {
                if prior != &read {
                    return Err(SelfCompileError::StoreError(std::format!(
                        "conflicting dependency build-script reads for {package} at {}", read.path
                    )));
                }
                continue;
            }
            if runtime.len() >= READS_CAP {
                return Err(SelfCompileError::StoreError(std::format!(
                    "dependency build scripts of {package} exceeded {READS_CAP} distinct runtime reads"
                )));
            }
            runtime.insert(name, read);
        }
        Ok(())
    }

    pub(crate) fn finish(self, alloc: SharedAlloc<'static>) -> (Option<SealedReceipt<'static>>, ReadList) {
        let runtime = self.runtime.into_inner();
        let mut reads = ReadList::with_capacity_in(runtime.len(), alloc);
        reads.extend(runtime.into_iter().map(|(_, read)| read));
        (self.receipt, reads)
    }
}

#[cfg(test)]
#[test]
fn nested_producer_reads_coalesce_only_when_the_sandbox_answers_agree() {
    use crate::engine_script_reads::{ReadsPlant, cells_of, file_read};

    let alloc = blaze_own::testing::heap().shared();
    let path = "assets/generated.in";
    let (cell, answer) = file_read(path, Some(b"first")).unwrap();
    let observed = |digest| cells_of([("file:assets/generated.in", digest)].into_iter(), ReadsPlant::None).unwrap();
    let reads = ModuleReads::new(alloc);
    reads.producer("direct", observed(Some(answer))).unwrap();
    reads.producer("transitive", observed(Some(answer))).unwrap();
    let (_, result) = reads.finish(alloc);
    assert_eq!(result.len(), 1);
    assert_eq!((result[0].name(), result[0].answer), (cell, answer));

    let reads = ModuleReads::new(alloc);
    reads.producer("direct", observed(None)).unwrap();
    let conflict = reads.producer("transitive", observed(Some(answer))).unwrap_err();
    assert!(conflict.to_string().contains(path));
}

/// Capture the same opaque answer the builtin receives, including the host's
/// synthesized STD_ENV_ARCH and script output precedence. A nested lookup (for
/// example CARGO_CRATE_NAME) must not stand in for the requested name.
struct Environment<'a, 'n> {
    env: CrateEnv<'a>,
    name: &'n str,
    answer: Cell<Option<EnvAnswer>>,
}

impl<'a> SourceTexts<'a> for Environment<'a, '_> {
    fn crate_env(&self, _krate: usize) -> Option<&CrateEnv<'a>> {
        Some(&self.env)
    }

    fn observe_env(
        &self, _krate: usize, name: &str, answer: Result<EnvAnswer, blaze_expand::HostError>,
    ) -> Result<(), blaze_expand::HostError> {
        if self.name == name {
            self.answer.set(Some(answer?));
        }
        Ok(())
    }
}

/// Recompute the command answer independently from the unit's admitted facts.
pub(super) fn env_answer(
    facts: EnvFacts<'_>, name: &str, atoms: &[(&str, Option<&str>)], alloc: Alloc<'_>,
) -> Result<EnvAnswer, SelfCompileError> {
    let env = CrateEnv::of(facts, alloc).map_err(|why| SelfCompileError::Failed(why.to_string()))?;
    let current = Environment { env, name, answer: Cell::new(None) };
    let unknown = || SelfCompileError::Failed(std::format!("unknown compile environment for {} variable {name}", facts.crate_name));
    current.read_env_in(0, name, facts.script, atoms).map_err(|_| unknown())?;
    current.answer.get().ok_or_else(unknown)
}

/// The same static unit locator for capture and replay. A graph index is only a
/// lookup into these tables. It must never enter the saved receipt.
pub(crate) fn receipt_unit(
    graph: &UnitGraph<'_>,
    lock: &Lock<'_>,
    members: &[(LockId, &str, blaze_world::PathKind)],
    uid: UnitId,
) -> Result<Digest, SelfCompileError> {
    let unit = graph.units.get(uid.index()).ok_or_else(|| {
        SelfCompileError::Failed(std::format!("native receipt unit {} is outside the host graph", uid.0))
    })?;
    let package = lock.packages.get(unit.package.index()).ok_or_else(|| {
        SelfCompileError::Failed(std::format!("native receipt has no package for {}", unit.name.as_str()))
    })?;
    let mut h = Hasher::new("blaze native compiler receipt unit 1");
    h.part(crate::graph::TRIPLE.as_bytes()).part(unit.name.as_str().as_bytes())
        .part(unit.version.as_str().as_bytes()).part(unit.crate_name.as_str().as_bytes())
        .part(unit.root.as_str().as_bytes());
    crate::script_modules::hash_source(&mut h, &package.source);
    if let Checksum::Sha256(sum) = &package.checksum {
        h.part(sum.as_str().as_bytes());
    }
    if matches!(package.source, LockSource::Path) {
        let Some((_, dir, blaze_world::PathKind::Member)) = members.iter().find(|(id, _, _)| *id == unit.package) else {
            return Err(SelfCompileError::Failed(std::format!("NativeReceiptPathRefused for {}", unit.name.as_str())));
        };
        if !dir.is_empty() && RelPath::new(dir, DEFAULT_LIMITS.path_bytes).is_err() {
            return Err(SelfCompileError::Failed(std::format!("NativeReceiptPathRefused for {dir}")));
        }
        h.part(dir.as_bytes());
    }
    let kind = match unit.kind {
        UnitKind::Lib => 1,
        UnitKind::ProcMacro => 2,
        UnitKind::BuildScript => 3,
        _ => return Err(SelfCompileError::Failed(std::format!("unexpected native receipt target for {}", unit.name.as_str()))),
    };
    let side = match unit.feature_side {
        HostFeatureSide::Target => 0,
        HostFeatureSide::Host => 1,
    };
    h.update(&[kind, side, u8::from(unit.for_host)]);
    h.update(&(unit.edition.syntax.number() as u64).to_le_bytes());
    h.part(unit.edition.blaze.map_or("", |edition| edition.manifest()).as_bytes());
    // Both collections are sorted by UnitGraph.
    h.update(&(unit.features.len() as u64).to_le_bytes());
    for feature in &unit.features {
        h.part(feature.as_str().as_bytes());
    }
    h.update(&(unit.cfg.len() as u64).to_le_bytes());
    for atom in &unit.cfg {
        h.part(atom.name.as_str().as_bytes()).update(&[u8::from(atom.value.is_some())]);
        if let Some(value) = &atom.value {
            h.part(value.as_str().as_bytes());
        }
    }
    Ok(Digest::from_content(h.finish()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileUse {
    Source,
    Probe,
    Data { cell: Digest },
}

type Owned = String<SharedAlloc<'static>>;

#[derive(PartialEq, Eq)]
enum Observation {
    File { path: Owned, usage: FileUse, answer: Answer },
    Env { unit: Digest, name: Owned, answer: EnvAnswer },
    Output { producer: Digest, id: ContentId },
}

impl Observation {
    fn row(&self, alloc: Alloc<'static>) -> Result<Row<'static>, ReceiptError<'static>> {
        let text = |s: &str| Text::owned(String::from_str_in(s, alloc));
        let key = |unit: Digest| UnitKey::owned(String::from_str_in(unit.text(), alloc), DEFAULT_LIMITS.unit_bytes);
        Ok(match self {
            Self::File { path, usage, answer } => {
                let path = RelPath::owned(String::from_str_in(path.as_str(), alloc))?;
                let subject = match usage {
                    FileUse::Source => Subject::CheckoutFile(path),
                    FileUse::Probe => Subject::ModuleProbe(path),
                    FileUse::Data { cell } => Subject::IncludeData { cell: text(cell.text()), path },
                };
                Row { subject, fact: Fact::Content(*answer) }
            }
            Self::Env { unit, name, answer } => Row {
                subject: Subject::CompileEnv { unit: key(*unit)?, name: text(name.as_str()) },
                fact: Fact::Env(*answer),
            },
            Self::Output { producer, id } => RecordFact::Output { producer: key(*producer)?, id: *id }.into_row(),
        })
    }
}

struct Log {
    rows: Vec<Observation, SharedAlloc<'static>>,
    extensions: BTreeMap<Owned, NativeFact, SharedAlloc<'static>>,
    failed: Option<Owned>,
}

/// Every callback records either its answer or its failure. The failure is sticky
/// even if a legacy Option callback or the expansion engine suppresses it.
pub(super) struct Worker {
    log: WorkerLock<Log>,
    alloc: SharedAlloc<'static>,
}

impl Worker {
    fn new(alloc: SharedAlloc<'static>) -> Self {
        Self {
            log: WorkerLock::new("native_compile.worker.receipt", Log {
                rows: Vec::new_in(alloc),
                extensions: BTreeMap::new_in(alloc),
                failed: None,
            }),
            alloc,
        }
    }

    pub(super) fn fail(&self, subject: &str, why: impl core::fmt::Display) {
        let mut log = self.log.lock();
        if log.failed.is_none() {
            log.failed = Some(blaze_own::format_in!(self.alloc, "native input {subject} could not be proved ({why})"));
        }
    }

    pub(super) fn extension(&self, path: &str) -> Option<NativeFact> {
        self.log.lock().extensions.get(path).copied()
    }

    pub(super) fn extend(&self, path: &str, fact: NativeFact) -> Result<(), &'static str> {
        let mut log = self.log.lock();
        if let Some(&prior) = log.extensions.get(path) {
            if prior != fact {
                return Err("ModuleInputChangedDuringCompile");
            }
            return Ok(());
        }
        if log.extensions.len() >= DEFAULT_LIMITS.rows {
            return Err("NativeReceiptLimit exceeded for worker sweep extensions");
        }
        log.extensions.insert(String::from_str_in(path, self.alloc), fact);
        Ok(())
    }

    fn record(&self, observation: Observation) -> Result<(), &'static str> {
        let mut log = self.log.lock();
        if log.failed.is_some() {
            return Err("native input observation previously failed");
        }
        if log.rows.last() == Some(&observation) {
            return Ok(());
        }
        if log.rows.len() >= DEFAULT_LIMITS.rows {
            let why = "NativeReceiptLimit exceeded for worker observations";
            log.failed = Some(String::from_str_in(why, self.alloc));
            return Err(why);
        }
        log.rows.push(observation);
        Ok(())
    }

    pub(super) fn file(&self, path: &str, usage: FileUse, answer: Answer) -> Result<(), &'static str> {
        if RelPath::new(path, DEFAULT_LIMITS.path_bytes).is_err() || matches!(answer, Answer::Refused(_)) {
            self.fail(path, "NativeReceiptPathRefused");
            return Err("NativeReceiptPathRefused");
        }
        self.record(Observation::File { path: String::from_str_in(path, self.alloc), usage, answer })
    }

    pub(super) fn env(&self, unit: Digest, name: &str, answer: EnvAnswer) -> Result<(), &'static str> {
        if name.len() > DEFAULT_LIMITS.name_bytes {
            self.fail("environment variable", "NativeReceiptLimit exceeded for variable name");
            return Err("NativeReceiptLimit exceeded for variable name");
        }
        self.record(Observation::Env { unit, name: String::from_str_in(name, self.alloc), answer })
    }

    pub(super) fn output(&self, producer: Digest, id: ContentId) -> Result<(), &'static str> {
        self.record(Observation::Output { producer, id })
    }
}

pub(super) struct Workers {
    coordinator: Worker,
    workers: Vec<Worker, SharedAlloc<'static>>,
}

impl Workers {
    fn new(alloc: SharedAlloc<'static>, workers: usize) -> Self {
        let mut partitions = Vec::with_capacity_in(workers, alloc);
        for _ in 0..workers {
            partitions.push(Worker::new(alloc));
        }
        Self { coordinator: Worker::new(alloc), workers: partitions }
    }

    pub(super) fn coordinator(&self) -> &Worker {
        &self.coordinator
    }

    pub(super) fn worker(&self, index: usize) -> Option<&Worker> {
        self.workers.get(index)
    }
}

/// Only the coordinator imports already verified producers. Worker observations
/// cannot be consulted as independent command facts, even after the last epoch.
pub(super) struct Capture {
    admitted: BTreeMap<Subject<'static>, Fact, Alloc<'static>>,
    workers: Workers,
    alloc: Alloc<'static>,
}

impl Capture {
    pub(super) fn new(shared: SharedAlloc<'static>, workers: usize) -> Self {
        let alloc = shared.alloc();
        Self { admitted: BTreeMap::new_in(alloc), workers: Workers::new(shared, workers), alloc }
    }

    pub(super) fn workers(&self) -> &Workers {
        &self.workers
    }

    fn admit(&mut self, row: Row<'static>) -> Result<(), SelfCompileError> {
        if let Some(old) = self.admitted.get(&row.subject) {
            if *old != row.fact {
                return Err(SelfCompileError::StoreError(std::format!(
                    "ModuleInputChangedDuringCompile for {:?}", row.subject
                )));
            }
            return Ok(());
        }
        if self.admitted.len() >= DEFAULT_LIMITS.rows {
            return Err(SelfCompileError::Failed("NativeReceiptLimit exceeded for dependency reads".into()));
        }
        self.admitted.insert(row.subject, row.fact);
        Ok(())
    }

    pub(super) fn dependency(
        &mut self, unit: Digest, role: &'static str, module: &ModuleResult, output: Option<ContentId>,
    ) -> Result<(), SelfCompileError> {
        let unit = UnitKey::owned(String::from_str_in(unit.text(), self.alloc), DEFAULT_LIMITS.unit_bytes)
            .map_err(|error| SelfCompileError::Failed(error.to_string()))?;
        let selected = module.selection();
        self.admit(RecordFact::Selection { unit: unit.clone(), role, selected }.into_row())?;
        if let Some(id) = output {
            self.admit(RecordFact::Output { producer: unit, id }.into_row())?;
        }
        for row in module.receipt().rows() {
            self.admit(row.clone())?;
        }
        Ok(())
    }

    pub(super) fn current(&self, alloc: Alloc<'static>) -> Result<SealedReceipt<'static>, SelfCompileError> {
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        for (subject, fact) in self.admitted.iter() {
            sink.record(Row { subject: subject.clone(), fact: *fact })
                .map_err(|error| SelfCompileError::Failed(error.to_string()))?;
        }
        sink.seal().map_err(|error| SelfCompileError::Failed(error.to_string()))
    }

    /// Only the independent, pre-consumption sweep extensions may enter
    /// publication evidence. The coordinator compares them across partitions.
    pub(super) fn visit_extensions(
        &self, mut admit: impl FnMut(&str, NativeFact) -> Result<(), SelfCompileError>,
    ) -> Result<(), SelfCompileError> {
        for worker in core::iter::once(&self.workers.coordinator).chain(self.workers.workers.iter()) {
            let log = worker.log.lock();
            for (path, fact) in log.extensions.iter() {
                admit(path.as_str(), *fact)?;
            }
        }
        Ok(())
    }

    pub(super) fn seal(&self, alloc: Alloc<'static>) -> Result<SealedReceipt<'static>, SelfCompileError> {
        let mut session = Session::new(alloc, DEFAULT_LIMITS, self.workers.workers.len() + 1)
            .map_err(|error| SelfCompileError::Failed(error.to_string()))?;
        {
            let mut sink = session.sink(0).map_err(|error| SelfCompileError::Failed(error.to_string()))?;
            for (subject, fact) in self.admitted.iter() {
                sink.record(Row { subject: subject.clone(), fact: *fact })
                    .map_err(|error| SelfCompileError::Failed(error.to_string()))?;
            }
        }
        for (i, worker) in core::iter::once(&self.workers.coordinator).chain(self.workers.workers.iter()).enumerate() {
            let log = worker.log.lock();
            if let Some(why) = &log.failed {
                return Err(SelfCompileError::StoreError(why.as_str().into()));
            }
            let mut sink = session.sink(i).map_err(|error| SelfCompileError::Failed(error.to_string()))?;
            for observation in &log.rows {
                observation.row(alloc).and_then(|row| sink.record(row))
                    .map_err(|error| SelfCompileError::Failed(error.to_string()))?;
            }
        }
        session.seal().map_err(|error| SelfCompileError::Failed(error.to_string()))
    }
}
