//! CLI adapter for the sans-IO native compiler-input receipt core.
//!
//! The core in `blaze_build_script::receipt` owns subjects, answers, sinks, sealing, codec and
//! replay.  This module is the thin command-side driver: it owns one per-worker
//! [`ReceiptSink`], performs only the sweep/question boundary, and implements
//! [`CurrentInputs`] over facts the command already owns.
//!
//! The full source-seam forwarding (`resolve_kept`, `SourceTexts`, `BodyHost`) is slice 2b and
//! is not yet wired.  This adapter deliberately exposes named typed failures rather than
//! guessing a path answer from `stat` or manufacturing an absence.

use core::fmt;

use bstd::cx::Cx;
use bstd::fs::{Dir, EntryKind, FsKind, ReadWrite};
use bstd::mem::Bytes;
use bstd::path::Path;

use blaze_build_script::module_record::Digest;
use blaze_build_script::receipt::{
    self, Answer, CurrentInputs, EnvAnswer, Limits, ReceiptError, ReceiptSink, SealedReceipt,
    Subject, Text, UnitKey,
};
use blaze_own::{Alloc, Vec};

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
/// `fact` is the existing opaque `CrateEnv::caller_fact`/deterministic fact digest.  The adapter
/// never carries or serializes the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvFact<'a> {
    pub unit: UnitKey<'a>,
    pub name: &'a str,
    pub answer: EnvAnswer,
}

/// The current-input view over the command's settled sweep and environment facts.
///
/// `root` and `stamps`/`plant` are the same arguments `sweep::look_confined` uses.  Direct
/// observations through [`SweepInputs::read_confined`] preserve the sweep's stamp/digest
/// answer and map not-found to [`Answer::Absent`]; deterministic directory, link and
/// unsupported-policy entries become [`Answer::Refused`]. Operational failures return a typed
/// path-named [`ReceiptError`] instead of becoming comparable facts.
pub(crate) struct SweepInputs<'a, 's, S> {
    cx: &'s Cx,
    root: &'s Dir<ReadWrite>,
    stamps: &'s S,
    plant: crate::sweep::Plant,
    frame: &'s bstd::mem::Frame,
    envs: &'a [EnvFact<'a>],
}

impl<'a, 's, S: crate::sweep::Stamps> SweepInputs<'a, 's, S> {
    pub(crate) fn new(
        cx: &'s Cx,
        root: &'s Dir<ReadWrite>,
        stamps: &'s S,
        plant: crate::sweep::Plant,
        frame: &'s bstd::mem::Frame,
        envs: &'a [EnvFact<'a>],
    ) -> Self {
        Self { cx, root, stamps, plant, frame, envs }
    }

    /// Performs one confined sweep read and returns the typed answer plus content digest.
    pub(crate) fn read_confined<'a>(&self, path: &'a str) -> Result<Answer, ReceiptError<'a>> {
        if receipt::RelPath::new(path, DEFAULT_PATH_LIMIT).is_err() {
            return Ok(Answer::Refused(receipt::Refusal::UnsupportedPath));
        }
        let path_ref = Path::new(path).map_err(|_| ReceiptError::ObservationFailed {
            path: Text::borrowed(path),
            reason: "invalid path",
        })?;
        let looked = match self.root.look(self.cx, &path_ref) {
            Ok(looked) => looked,
            Err(_) => return Err(observation_error(path, "filesystem look failed")),
        };
        match looked.look.kind {
            EntryKind::Gone => return Ok(Answer::Absent),
            EntryKind::Dir => return Ok(Answer::Refused(receipt::Refusal::Directory)),
            EntryKind::Link => return Ok(Answer::Refused(receipt::Refusal::LinkPolicy)),
            EntryKind::Other => return Ok(Answer::Refused(receipt::Refusal::UnsupportedPath)),
            // Unknown means the system could not classify the entry: an observation failure.
            EntryKind::Unknown => {
                return Err(ReceiptError::ObservationFailed {
                    path: Text::borrowed(path),
                    reason: "entry kind unknown",
                });
            }
            EntryKind::File => {}
        }
        // SLICE 2b: replace this live-disk read with membership in the command's settled sweep
        // view. Unsettled coverage must become SnapshotUnsettled before any fact comparison.
        let mut bytes = Bytes::new_in(self.frame, "native compiler receipt input");
        let found = match crate::sweep::look_confined(
            self.cx,
            self.root,
            self.stamps,
            self.plant,
            path,
            None,
            &mut bytes,
        ) {
            Ok(found) => found,
            // A deterministic confined-policy answer remains a fact; operational failures stop
            // the replay before equality can turn them into Holds or a rebuild Miss.
            Err(crate::CliError::Fs(error)) => match error.kind {
                FsKind::IsADirectory => return Ok(Answer::Refused(receipt::Refusal::Directory)),
                FsKind::Confined(_) => return Ok(Answer::Refused(receipt::Refusal::LinkPolicy)),
                _ => return Err(observation_error(path, "confined read failed")),
            },
            Err(_) => {
                return Err(ReceiptError::ObservationFailed {
                    path: Text::borrowed(path),
                    reason: "sweep read failed",
                });
            }
        };
        match found {
            // The no-follow look proved a file. A later None is a race/IO failure, not absence.
            None => Err(ReceiptError::ObservationFailed {
                path: Text::borrowed(path),
                reason: "file vanished during read",
            }),
            Some((_stamp, id)) => Ok(Answer::Present(Digest::from_content(id))),
        }
    }
}

impl<S: crate::sweep::Stamps> CurrentInputs for SweepInputs<'_, '_, S> {
    fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
        let path = match subject {
            Subject::CheckoutFile(path) | Subject::ModuleProbe(path) => path.as_str(),
            Subject::IncludeData { path, .. } => path.as_str(),
            _ => {
                return Err(ReceiptError::InvalidModuleReceipt {
                    detail: "content replay received non-content subject",
                });
            }
        };
        match self.read_confined(path) {
            Ok(answer) => Ok(answer),
            Err(error) => Err(error),
        }
    }

    fn env<'a>(
        &self,
        unit: UnitKey<'a>,
        name: blaze_build_script::receipt::Text<'a>,
    ) -> Result<EnvAnswer, ReceiptError<'a>> {
        match self
            .envs
            .iter()
            .find(|fact| fact.unit.as_str() == unit.as_str() && fact.name == name.as_str())
        {
            Some(fact) => Ok(fact.answer),
            None => Err(ReceiptError::UnknownCompileEnv { unit, name }),
        }
    }

    fn record<'a>(&self, _subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
        // Slice 3 supplies the verified `Selected`/output record map.  Until then a record
        // subject cannot be replayed by this adapter; fail by name rather than inventing a
        // digest or falling back to a second lookup.
        Err(ReceiptError::MissingProof {
            detail: "verified producer/output record map is not wired to SweepInputs",
        })
    }
}

const DEFAULT_PATH_LIMIT: usize = receipt::DEFAULT_LIMITS.path_bytes;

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

fn observation_error<'a>(path: &'a str, reason: &'static str) -> ReceiptError<'a> {
    ReceiptError::ObservationFailed { path: Text::borrowed(path), reason }
}
