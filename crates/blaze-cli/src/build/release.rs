//! The native release path plans once over the completed LIR-only walk.
//! A solo build and a coordinated build place the same immutable outputs.

use super::assemble::{AssembledProgram, materialize_positionless};
use super::error::{ExportCliError, box_err, owned_fmt};
use super::walk_cache::{RowOutcome, lir_key_ctx_for};
use crate::CliError;
use crate::code_store::HomeCodeStore;
use crate::engine_dist::{DistConfig, OutputImage, prepared::{self, ResultImage, Row}};
use crate::engine_seeds::CrateAt;
use crate::store::plain_place::StoreAlloc;
use blaze_code::record::Symbol;
use blaze_core::Driver;
use blaze_export::{RecordFunction, Tier};
use blaze_ids::{ContentId, Hasher};
use blaze_ladder::backend_plan::{Static, Unit, WorkSet, execute::{self, OutputKind}, lir::{Captured, Compiler}};
use blaze_ladder::body_ids::{LirStubView, RowKind, Walk};
use blaze_ladder::code_records::{Builder, CodeKey, CodeStore, content_key};
use blaze_ladder::front2::builtins_shim::BoundRef;
use blaze_ladder::run::make_one::{EmitMode, NamesRecords, export_lto::{ExportLtoMachine, LtoProducerId}};
use blaze_own::{AVec, Bump, Heap, Vec};
use bstd::mem::Frame;
use core::fmt;

pub(super) struct Placement {
    pub(super) image: ResultImage,
    extra: AVec<'static, (Symbol, CodeKey)>,
}

/// Only owned replacements leave the planning pass. The captured LIR and datum
/// views borrow the original walk rows until that pass and its compiler drop.
pub(super) struct Prepared {
    placement: Placement,
    replacements: AVec<'static, (usize, RowOutcome)>,
}

impl Prepared {
    pub(super) fn install(self, outcomes: &mut [RowOutcome]) -> Placement {
        for (at, replacement) in self.replacements {
            outcomes[at] = replacement;
        }
        self.placement
    }
}

fn failure(why: fmt::Arguments<'_>, frame: &Frame, heap: &'static Heap) -> CliError {
    box_err(ExportCliError::Native { shown: owned_fmt(why, frame, heap.alloc()) }, heap)
}

fn captured_bytes<'a, D: Driver>(
    lent: &'a blaze_cas::plain::Lent<D, StoreAlloc>,
    symbol: Symbol,
    key: ContentId,
    frame: &Frame,
    heap: &'static Heap,
) -> Result<&'a [u8], CliError> {
    let found = lent.get(&blaze_cas::Key(key))
        .map_err(|why| box_err(ExportCliError::StoreRead { symbol: symbol.0, why }, heap))?
        .ok_or_else(|| box_err(ExportCliError::MissingEntry { symbol: symbol.0 }, heap))?;
    if !blaze_keyed::kind::ReservedTag::Code.is(found.tag) {
        return Err(failure(format_args!("release input {key} for {symbol} has the wrong record kind"), frame, heap));
    }
    Ok(found.bytes)
}

/// Keep producer, target, public ABI, optimization policy and soft-float
/// bindings in the recipe even if the emitted instructions happen to match.
fn settings(machine: ExportLtoMachine, producer: LtoProducerId, routines: Option<BoundRef<'_>>) -> ContentId {
    let mut hash = Hasher::new("blaze native release public ABI hot 1");
    hash.update(producer.as_bytes()).update(&[machine.arch as u8, machine.os as u8])
        .update(&machine.features.to_le_bytes()).update(&[u8::from(routines.is_some())]);
    if let Some(bound) = routines {
        bound.hash_into(&mut hash);
    }
    hash.finish()
}

#[expect(clippy::too_many_arguments, reason = "release joins the finished walk, compiler inputs, local store and optional coordinator")]
pub(super) fn prepare<D: Driver>(
    names: NamesRecords<'_>,
    closure: &[CrateAt],
    builder: &Builder,
    product: blaze_wire::Digest,
    native_image: ContentId,
    program: &str,
    walk: &Walk<'_>,
    root_count: usize,
    ids: &crate::run_ids::RunIds<'_>,
    outcomes: &[RowOutcome],
    row_lir_keys: &[Option<[u8; 32]>],
    machine: ExportLtoMachine,
    producer: LtoProducerId,
    routines: Option<BoundRef<'_>>,
    lent: &blaze_cas::plain::Lent<D, StoreAlloc>,
    codes: &mut HomeCodeStore<'_, D>,
    dist: Option<&DistConfig>,
    checked: Option<ContentId>,
    existing: Option<&OutputImage>,
    frame: &Frame,
    heap: &'static Heap,
) -> Result<Prepared, CliError> {
    let alloc = heap.alloc();
    let fail = |why: fmt::Arguments<'_>| failure(why, frame, heap);
    if outcomes.len() != walk.len() || root_count > walk.len() {
        return Err(fail(format_args!("incomplete native release walk for {program}")));
    }
    let compiler = settings(machine, producer, routines);
    let mut rows = Vec::with_capacity_in(walk.len(), alloc);
    let mut captured = Vec::new_in(alloc);
    let mut statics = Vec::new_in(alloc);
    let mut roots = Vec::with_capacity_in(root_count, alloc);
    for (at, outcome) in outcomes.iter().enumerate() {
        let symbol = walk.symbol(at);
        if at < root_count {
            roots.push(symbol);
        }
        if walk.kind(at) != RowKind::Instance {
            let bytes = match outcome {
                RowOutcome::Keyed(key) => captured_bytes(lent, symbol, key.0, frame, heap)?,
                RowOutcome::Unkeyed(bytes) => bytes.as_slice(),
                _ => return Err(fail(format_args!("missing release datum {symbol}"))),
            };
            statics.push(Static { symbol, value: content_key(bytes).0, references: &[] });
            rows.push(Row::Datum(bytes));
            continue;
        }
        let (stub, lir) = match outcome {
            RowOutcome::LirStubKeyed(key) => {
                let payload = row_lir_keys.get(at).copied().flatten().or_else(|| {
                    lir_key_ctx_for(walk, at, ids, Some((machine, producer, EmitMode::LirOnly)))
                        .map(|ctx| ctx.key_for(*key))
                }).ok_or_else(|| fail(format_args!("missing captured LIR key for {symbol}")))?;
                (captured_bytes(lent, symbol, key.0, frame, heap)?,
                 captured_bytes(lent, symbol, ContentId(payload), frame, heap)?)
            }
            RowOutcome::LirStub { stub, lir: Some(bytes) } => (stub.as_slice(), bytes.as_slice()),
            _ => return Err(fail(format_args!("missing captured LIR for release function {symbol}"))),
        };
        let invalid = |why| fail(format_args!("release walk entry {symbol}: {why}"));
        let view = LirStubView::read(stub).map_err(invalid)?;
        let mut vtables = Vec::new_in(alloc);
        view.each_vtable_bytes(|name, bytes| {
            vtables.push((name, bytes));
            Ok(())
        }, invalid)?;
        captured.push(Captured::read(symbol, lir, content_key(stub).0, alloc)
            .map_err(|why| fail(format_args!("{why}")))?);
        rows.push(Row::Function { vtables });
    }
    let mut functions = Vec::with_capacity_in(captured.len(), alloc);
    for input in &captured {
        functions.push(input.function(compiler));
    }
    let work = WorkSet::plan(Unit {
        product: ContentId(product), functions: &functions, statics: &statics, roots: &roots,
    }, alloc).map_err(|why| fail(format_args!("planning native release: {why}")))?;
    let mut backend = Compiler::new(&captured, machine, routines, alloc)
        .map_err(|why| fail(format_args!("{why}")))?;
    let request = prepared::Request {
        names, closure, builder, product, native_image, compiler, checked, program, walk, rows: &rows, heap,
    };
    let image = prepared::run(&request, &work, &mut backend, codes, dist, |inputs| match existing {
        Some(image) => image.kept(inputs, lent),
        None => Ok(None),
    }).map_err(|why| box_err(ExportCliError::Dist(why), heap))?;
    let mut extra = Vec::new_in(alloc);
    if matches!(image, ResultImage::UpToDate { .. }) {
        return Ok(Prepared { placement: Placement { image, extra }, replacements: Vec::new_in(alloc) });
    }
    let mut bindings = Vec::new_in(alloc);
    for (_, task) in work.tasks() {
        task.outputs(|output, recipe| bindings.push((output, recipe)));
    }
    let mut replacements = Vec::with_capacity_in(functions.len(), alloc);
    for (output, recipe) in bindings {
        let symbol = output.symbol;
        let bound = execute::read::<core::convert::Infallible>(codes, output, recipe)
            .map_err(|why| fail(format_args!("checking release output {symbol}: {why}")))?
            .ok_or_else(|| fail(format_args!("missing native release receipt for {symbol}")))?;
        if output.kind == OutputKind::FoldedBody {
            if walk.row_of(&symbol).is_some() {
                return Err(fail(format_args!("shared release body collides with {symbol}")));
            }
            extra.push((symbol, bound.content));
            continue;
        }
        let Some(at) = walk.row_of(&symbol) else {
            return Err(fail(format_args!("release output {symbol} is outside the walk")));
        };
        let Some(Row::Function { vtables }) = rows.get(at) else {
            return Err(fail(format_args!("release output {symbol} has no function row")));
        };
        let mut vtable_data = Vec::with_capacity_in(vtables.len(), heap.shared());
        for &(name, bytes) in vtables {
            let mut copy = Vec::with_capacity_in(bytes.len(), heap.shared());
            copy.extend_from_slice(bytes);
            vtable_data.push((name, copy));
        }
        replacements.push((at, RowOutcome::Native { content: bound.content, vtable_data }));
    }
    if replacements.len() != functions.len() {
        return Err(fail(format_args!("incomplete release bindings for {program}")));
    }
    Ok(Prepared { placement: Placement { image, extra }, replacements })
}

pub(super) fn machine_bytes<'a>(
    codes: &'a dyn CodeStore,
    symbol: Symbol,
    content: CodeKey,
    frame: &Frame,
    heap: &'static Heap,
) -> Result<&'a [u8], CliError> {
    codes.get(content).map_err(|why| failure(format_args!("release record {symbol}: {why}"), frame, heap))?
        .ok_or_else(|| box_err(ExportCliError::MissingEntry { symbol: symbol.0 }, heap))
}

impl Placement {
    /// Folded bodies have no source row. Add them in deterministic grant
    /// order, keeping the original member symbols on their ABI thunks.
    pub(super) fn append_shared<'a>(
        &self,
        assembled: &mut AssembledProgram<'a>,
        codes: &'a dyn CodeStore,
        bump: Bump<'a>,
        frame: &Frame,
        heap: &'static Heap,
    ) -> Result<(), CliError> {
        for &(symbol, key) in &self.extra {
            let bytes = machine_bytes(codes, symbol, key, frame, heap)?;
            let record = materialize_positionless(
                symbol, bytes, "folded release body", |_, _| Err("unexpected position on a scalar leaf"),
                frame, bump, heap,
            ).map_err(|why| box_err(why, heap))?;
            with alloc = heap.alloc() {
                assembled.functions.push(RecordFunction { symbol, record, tier: Tier::Optimized });
                assembled.symbol_names.push((symbol, "folded release body"));
            }
        }
        Ok(())
    }
}
