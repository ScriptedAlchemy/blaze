//! Native module requests are made after dependency scripts and macro selections have been
//! established. Both a hit and a new publication use that same command view.

use core::cell::RefCell;
use std::path::Path;

use blaze_build_script::module_record::{
    Digest, NativeMatch, NativeOwner, NativeRequest, NativeSelection, VerifiedNativeModule,
};
use blaze_build_script::receipt::{
    Answer, CurrentInputs, DEFAULT_LIMITS, EnvAnswer, Fact, LimitKind, ReceiptError,
    SealedReceipt, Subject, Text, UnitKey,
};
use blaze_build_script::safety::TargetKind;
use blaze_ids::{ContentId, producer::{Producers, Scripts}};
use blaze_manifest::lock::LockId;
use blaze_own::{Alloc, BTreeMap, Bump};
use blaze_scope::crate_env::EnvFacts;
use blaze_unit_graph::{UnitGraph, UnitId, UnitKind};
use bstd::{cx::Cx, fs::{Dir, ReadWrite}, mem::Bytes};

use super::{Hex64, SelfCompileError, capture};
use crate::sweep::{self, FromMeta, NativeFact, Rows, Stamps};

/// Only the module worker extracts this from a command-local proof. The engine needs both
/// parts even on a hit, since its previous answer may belong to a different checkout.
pub(crate) struct ModuleResult {
    selected: NativeSelection,
    reads: SealedReceipt<'static>,
}

impl ModuleResult {
    fn take(hit: VerifiedNativeModule<'_, 'static>) -> Self {
        Self { selected: hit.selection(), reads: hit.into_receipt() }
    }

    pub(crate) fn selection(&self) -> NativeSelection { self.selected }
    pub(super) fn receipt(&self) -> &SealedReceipt<'static> { &self.reads }
    pub(crate) fn into_receipt(self) -> SealedReceipt<'static> { self.reads }
}

pub(super) struct NativePlan {
    kind: TargetKind,
    files: Option<Digest>,
    deps: Option<Digest>,
}

fn digest(hex: &str) -> Result<Digest, SelfCompileError> {
    Digest::parse(hex).ok_or_else(|| SelfCompileError::Failed("invalid planned native input digest".into()))
}

impl NativePlan {
    pub(super) fn script(files: Option<&str>, deps: Option<&str>) -> Result<Self, SelfCompileError> {
        Ok(Self {
            kind: TargetKind::BuildScript,
            files: files.map(digest).transpose()?,
            deps: deps.map(digest).transpose()?,
        })
    }

    pub(super) fn proc_macro(identity: &blaze_world::procs::MacroIdentity) -> Result<Self, SelfCompileError> {
        identity.with_id(|id| {
            let files = match id.source {
                blaze_proc_macro::module::Source::Path { files_sha256 } => Some(digest(files_sha256)?),
                _ => None,
            };
            Ok(Self {
                kind: TargetKind::ProcMacro, files,
                deps: Some(Digest::sha256(blaze_proc_macro::module::identity(id).as_bytes())),
            })
        })
    }

    /// Hash only this host closure. Encode each dependency by its extern name and stable
    /// unit key, including the exact lock source, feature side, cfg and edition. Unit indices
    /// are local to a graph and never enter the hash.
    pub(super) fn request<'a>(
        self, graph: &'a UnitGraph<'_>, root: UnitId, members: &[(LockId, &str, blaze_world::PathKind)],
        order: &[UnitId], keys: &[Digest], producers: &Producers, probes: Option<Hex64>, bump: Bump<'a>,
    ) -> Result<NativeRequest<'a>, SelfCompileError> {
        let invalid = || SelfCompileError::Failed("inconsistent native module closure".into());
        let unit = graph.units.get(root.index()).ok_or_else(invalid)?;
        if order.first() != Some(&root) || order.len() > keys.len()
            || !matches!((self.kind, &unit.kind),
                (TargetKind::BuildScript, UnitKind::BuildScript) | (TargetKind::ProcMacro, UnitKind::ProcMacro))
        {
            return Err(invalid());
        }
        let mut by_unit = BTreeMap::new_in(bump.alloc());
        for (&uid, &key) in order.iter().zip(keys) {
            if by_unit.insert(uid, key).is_some() { return Err(invalid()); }
        }
        let mut hash = blaze_sha256::Sha256::new();
        let mut part = |bytes: &[u8]| {
            hash.update(&(bytes.len() as u64).to_le_bytes()).update(bytes);
        };
        part(b"blaze native host closure 1");
        part(std::format!("{}", blaze_toolchain::PINNED).as_bytes());
        part(self.deps.as_ref().map_or("", Digest::text).as_bytes());
        part(probes.as_ref().map_or("", Hex64::as_str).as_bytes());
        part(&(order.len() as u64).to_le_bytes());
        for &uid in order {
            let entry = graph.units.get(uid.index()).ok_or_else(invalid)?;
            part(by_unit.get(&uid).ok_or_else(invalid)?.text().as_bytes());
            part(entry.links.as_ref().map_or("", |s| s.as_str()).as_bytes());
            part(&[u8::from(entry.build_script.is_some())]);
            part(&(entry.deps.len() as u64).to_le_bytes());
            for edge in &entry.deps {
                part(edge.name.as_str().as_bytes());
                part(by_unit.get(&edge.unit).ok_or_else(invalid)?.text().as_bytes());
            }
        }
        // The remaining entries identify the synthetic shim and verified sysroot crates.
        for key in &keys[order.len()..] { part(key.text().as_bytes()); }
        let owner = match members.iter().find(|(id, _, _)| *id == unit.package) {
            Some((_, directory, blaze_world::PathKind::Member)) => {
                let package = if directory.is_empty() { "." } else { *directory };
                let source = unit.root.as_str().trim_start_matches("./");
                let root = if package == "." { source } else {
                    bump.alloc_str(&std::format!("{package}/{source}"))
                };
                NativeOwner::Checkout { package: bump.alloc_str(package), root, files: self.files }
            }
            Some(_) => return Err(SelfCompileError::Failed("NativeReceiptPathRefused for external module".into())),
            None if self.files.is_some() => return Err(invalid()),
            None => NativeOwner::Pinned { source: keys[0] },
        };
        Ok(NativeRequest {
            name: unit.name.as_str(), version: unit.version.as_str(), kind: self.kind,
            producer: Digest::from_content(*producers.get::<Scripts>().id()),
            target: crate::graph::TRIPLE, inputs: Digest::from_content(ContentId(hash.finish())), owner,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct CommandSweep<'a> {
    pub(super) stamps: FromMeta,
    pub(super) root: &'a Dir<ReadWrite>,
    pub(super) files: &'a [(&'a str, NativeFact)],
}

struct Extension<'a> {
    files: BTreeMap<&'a str, NativeFact, &'a bstd::mem::Frame>,
    bytes: Bytes<'a>,
    frozen: bool,
}

pub(super) struct Current<'a> {
    cx: &'a Cx,
    sweep: CommandSweep<'a>,
    extension: RefCell<Extension<'a>>,
    units: &'a [Digest],
    envs: &'a [Option<EnvFacts<'a>>],
    cfgs: &'a [&'a [(&'a str, Option<&'a str>)]],
    dependencies: SealedReceipt<'static>,
    alloc: Alloc<'static>,
}

impl<'a> Current<'a> {
    pub(super) fn new(
        cx: &'a Cx, sweep: CommandSweep<'a>, units: &'a [Digest], envs: &'a [Option<EnvFacts<'a>>],
        cfgs: &'a [&'a [(&'a str, Option<&'a str>)]],
        dependencies: SealedReceipt<'static>, alloc: Alloc<'static>,
    ) -> Self {
        Self {
            cx, sweep, units, envs, cfgs, dependencies, alloc,
            extension: RefCell::new(Extension {
                files: BTreeMap::new_in(cx.frame()),
                bytes: Bytes::new_in(cx.frame(), "settled native module input"),
                frozen: false,
            }),
        }
    }

    fn admitted(&self, subject: &Subject<'_>) -> Option<Fact> {
        let rows = self.dependencies.rows();
        rows.binary_search_by(|row| row.subject.cmp(subject)).ok().map(|at| rows[at].fact)
    }

    /// A parent need not itself open the files compiled into a nested producer. Establish
    /// their sweep rows now, while the command can still discover candidate paths.
    pub(super) fn admit_dependencies(&self) -> Result<(), SelfCompileError> {
        for row in self.dependencies.rows() {
            if let Fact::Content(expected) = row.fact {
                let actual = self.content(&row.subject).map_err(|error| {
                    SelfCompileError::StoreError(std::format!("ModuleInputSnapshotUnproved for dependency ({error})"))
                })?;
                if actual != expected {
                    return Err(SelfCompileError::StoreError(std::format!(
                        "ModuleInputChangedDuringCompile for dependency {:?}", row.subject
                    )));
                }
            }
        }
        Ok(())
    }

    /// Workers inherit every candidate fact, including negatives. Once dispatch begins
    /// publication can only use these or first-observation sweep rows from the workers.
    pub(super) fn freeze(&self) -> &'a [(&'a str, NativeFact)] {
        let mut extra = self.extension.borrow_mut();
        extra.frozen = true;
        let mut rows = blaze_own::Vec::with_capacity_in(extra.files.len(), self.cx.frame());
        rows.extend(extra.files.iter().map(|(&name, &fact)| (name, fact)));
        rows.into_bump_slice()
    }

    pub(super) fn admit(&self, name: &str, fact: NativeFact) -> Result<(), SelfCompileError> {
        let mut extra = self.extension.borrow_mut();
        let prior = self.sweep.files.binary_search_by(|(key, _)| key.cmp(&name)).ok()
            .map(|at| self.sweep.files[at].1).or_else(|| extra.files.get(name).copied());
        if let Some(old) = prior {
            if old != fact {
                return Err(SelfCompileError::StoreError(std::format!("ModuleInputChangedDuringCompile for {name}")));
            }
        } else {
            if extra.files.len() >= DEFAULT_LIMITS.rows {
                return Err(SelfCompileError::StoreError("NativeReceiptLimit exceeded for native sweep".into()));
            }
            extra.files.insert(self.cx.frame().alloc_str(name), fact);
        }
        Ok(())
    }
}

impl CurrentInputs for Current<'_> {
    fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
        let path = match subject {
            Subject::CheckoutFile(path) | Subject::ModuleProbe(path) | Subject::IncludeData { path, .. } => path,
            _ => return Err(ReceiptError::InvalidModuleReceipt { detail: "expected a file observation" }),
        };
        let name = path.as_str();
        let unsettled = || ReceiptError::SnapshotUnsettled { path: path.text().clone() };
        let mut extra = self.extension.borrow_mut();
        let fact = if let Ok(at) = self.sweep.files.binary_search_by(|(key, _)| key.cmp(&name)) {
            self.sweep.files[at].1
        } else if let Some(&known) = extra.files.get(name) {
            known
        } else if extra.frozen {
            return Err(unsettled());
        } else {
            // Cold discovery is an extension of the original sweep. A new positive stamp
            // must already have settled at its cutoff. Never replace an earlier answer.
            if extra.files.len() >= DEFAULT_LIMITS.rows {
                return Err(ReceiptError::NativeReceiptLimit { kind: LimitKind::Rows, limit: DEFAULT_LIMITS.rows });
            }
            let mut rows = Rows::new_in(self.cx.frame());
            sweep::sweep_native_input(self.cx, self.sweep.root, &self.sweep.stamps, path, &mut rows, &mut extra.bytes)?;
            let found = rows.rows.first().and_then(|leaf| leaf.native_input(name)).ok_or_else(unsettled)?;
            extra.files.insert(self.cx.frame().alloc_str(name), found);
            found
        };
        match fact {
            NativeFact::Absent => Ok(Answer::Absent),
            NativeFact::File { stamp, id } if stamp.settled(self.sweep.stamps.swept_at_ns(), self.sweep.stamps.granularity_ns()) =>
                Ok(Answer::Present(Digest::from_content(id))),
            NativeFact::File { .. } => Err(unsettled()),
        }
    }

    fn env<'a>(&self, unit: UnitKey<'a>, name: Text<'a>) -> Result<EnvAnswer, ReceiptError<'a>> {
        let subject = Subject::CompileEnv { unit, name };
        let nested = self.admitted(&subject);
        let Subject::CompileEnv { unit, name } = subject else { unreachable!() };
        if let Some(at) = self.units.iter().position(|key| key.text() == unit.as_str()) {
            let (Some(Some(facts)), Some(cfg)) = (self.envs.get(at), self.cfgs.get(at)) else {
                return Err(ReceiptError::UnknownCompileEnv { unit, name });
            };
            let Ok(answer) = capture::env_answer(*facts, name.as_str(), cfg, self.alloc) else {
                return Err(ReceiptError::UnknownCompileEnv { unit, name });
            };
            if nested.is_some_and(|value| value != Fact::Env(answer)) {
                return Err(ReceiptError::MissingProof { detail: "dependency and local environments disagree" });
            }
            return Ok(answer);
        }
        if let Some(Fact::Env(answer)) = nested { return Ok(answer); }
        Err(ReceiptError::UnknownCompileEnv { unit, name })
    }

    fn record<'a>(&self, subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
        match self.admitted(subject) {
            Some(Fact::Record(id)) => Ok(id),
            _ => Err(ReceiptError::MissingProof { detail: "no current native dependency selection or producer output" }),
        }
    }
}

pub(super) fn lookup(
    store: &Path, request: &NativeRequest<'_>, current: &impl CurrentInputs, alloc: Alloc<'static>,
) -> Result<Option<ModuleResult>, SelfCompileError> {
    blaze_proc_macro::native_lookup::lookup(store, request, current, alloc)
        .map(|hit| hit.map(ModuleResult::take))
        .map_err(|error| SelfCompileError::StoreError(std::format!("checking native module {}: {error}", request.name)))
}

pub(super) fn check_publication(
    request: &NativeRequest<'_>, identity: &blaze_build_script::module_record::NativeIdentity<'_>,
    current: &impl CurrentInputs, alloc: Alloc<'static>,
) -> Result<ModuleResult, SelfCompileError> {
    match request.verify(identity.key(), identity.text(), current, alloc) {
        Ok(NativeMatch::Hit(hit)) => Ok(ModuleResult::take(hit)),
        Ok(NativeMatch::Miss(change)) => Err(SelfCompileError::StoreError(std::format!(
            "ModuleInputChangedDuringCompile for {} ({change:?})", request.name
        ))),
        Err(error) => Err(SelfCompileError::StoreError(std::format!(
            "ModuleInputSnapshotUnproved for {} ({error})", request.name
        ))),
    }
}
