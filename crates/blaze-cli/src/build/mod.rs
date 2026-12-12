//! `blaze build [dir] [-p pkg] [--bin name] [-o output_path] [--jit | --aot-experimental]`:
//! builds either a fast slot-based JIT + persisted PGO launcher binary (default / `--jit`) or a
//! standalone native AArch64 executable (`--aot-experimental`, Mach-O on macOS arm64 / ELF PIE on
//! Linux arm64).
//!
//! Lifecycle & CAS-root map:
//! ```text
//! command() -> check_for_start() -> run_package::pick()
//!   |
//!   +-> BuildMode::JitOnCall (default / --jit)  [jit.rs]
//!   |     probe RunIds + cached NativeImage + BPG1 PGO
//!   |     -> JitRootBudget::commit_boot_only (linear 1x keep_program under JIT_BUILD_SHAPE:
//!   |          ids_table, native_cas, pgo)
//!   |     -> pin_jit_cert_roots (.answer/.reach*) + O(1) renew_program(RUN_SHAPE) + keep_toolchain
//!   |     -> clone/patch blaze-launcher binary + fast Mach-O ad-hoc re-sign
//!   |
//!   +-> BuildMode::Linked (host dev or native release export, or experimental ThinLTO)
//!         standing.map_all -> StoreMapped -> body_ids -> ReadableRunIds
//!         -> WalkInputs/WalkState -> run_export_walk_phase [walk.rs, walk_cache.rs]
//!         -> run_export_lto_phase [lto.rs] for optimized builds -> emit_tls_specials_if_row_present
//!         -> checkpoint_export_roots (BUILD_SHAPE + toolchain roots)
//!         -> assemble_export_rows [assemble.rs] (fused parallel TLS detection) -> link_export_program [link.rs] -> atomic publish
//! ```

mod assemble;
mod bundle;
mod completeness;
mod error;
mod jit;
mod link;
mod lto;
mod release;
mod walk;
mod walk_cache;
#[cfg(test)]
mod tests;

pub use error::{ExportCliError, OutputPathIssue};
pub(crate) use error::owned_fmt_err;
pub(crate) use walk::root_order;
pub(crate) use walk_cache::build_program_shape;

use core::fmt;
use core::fmt::Write as _;

use blaze_code::record::Symbol as CodeSymbol;
use blaze_export::{ExportLinkTimes, Exported, Panic, Profile, RecordsProgramIn};
use blaze_ladder::body_ids::Scratch;
use blaze_ladder::front2::program::lazy::{SharedLazyFront, SharedLazyFrontHandle, SharedLazyFrontStats};
use blaze_ladder::run::closure::SharedTyping;
use blaze_ladder::run::make_one::EmitMode;
use blaze_ladder::run::make_one::export_lto::ExportLtoTimes;
use blaze_ladder::run::special::{ProductRoots, library_roots, run_roots};
use blaze_manifest::layout::profile::BuiltinProfile;
use blaze_own::{AVec, Erased, SharedAlloc, String, Vec};
use blaze_text::{PutDisplay as _, Writes as _, show_with};
use bstd::Cx;
use bstd::entry::Status;
use bstd::fs::Fs;
use bstd::mem::Frame;
use bstd::out::Out;

use crate::body_types::{SyncPackDirs, TreesSeen};
use crate::code_pool::{CodePool, DepBodyIrPool, DepBodyIrRecord, MAX_WORKERS};
use crate::code_store::HomeCodeStore;
use crate::compile_stats::{CompileTopStats, format_top_fn_tables};
use crate::engine_check::{Standing, StoreMapped, check_for_start};
use crate::engine_dist::prepared::ResultImage;
use crate::engine_records::EngineRecords;
use crate::engine_start::{RunProcs, StartError, body_ids, end_procs, start_facts, write_start_profile};
use crate::guarded::format_into;
use crate::graph::TargetTriple;
use crate::job_texts::ProcsByNeed as _;
use crate::phases::Phases;
use crate::{CliError, run_names, run_package};

use assemble::{assemble_export_rows, emit_tls_specials_if_row_present};
use error::{Ignore, box_err, owned_fmt, owned_str};
use jit::{build_jit_program, print_jit_summary};
use link::{DeltaLinkReport, OutputIoWorkerError, link_export_program, write_export_outputs, write_export_outputs_slices_send};
use lto::run_export_lto_phase;
use walk::{
    ExportWalkCounts, WalkInputs, WalkState, entry_of_product_roots, report_unbuilt_stubs,
    run_export_walk_phase, seed_export_walk_roots,
};
use walk_cache::{
    EXPORT_VERIFIED_DOMAIN, ExportUnifiedState, RowOutcome, WALK_ROW_SCRATCH_FRAME,
    WalkEdgeRecorder, build_program_shape_for_target, checkpoint_export_roots, export_lto_machine,
};

/// Virtual reservation for the export bump frame (native C image layout and long-lived
/// `ProgramIn` slices: symbol names, materialized positionless records, and datum word/outside
/// tables). On 64-bit platforms `Frame::with_reserve` reserves virtual address space only (zero
/// physical pages / zero RSS until touched), so 16 GiB prevents premature bump exhaustion on
/// 100k+ function binaries (`blaze-cli`, `reth`, `tempo`) while transient walk, LTO, assemble,
/// and delta-link buffers live on resettable scratch frames or `Heap`/`SharedAlloc`.
const EXPORT_FRAME_RESERVE: usize = 16 << 30;

/// Validates CLI flags specific to `blaze export`.
fn check_export_flags(flags: &crate::Flags<'_>) -> Result<(), CliError> {
    if flags.export_kind == run_package::ExportKind::Cdylib && flags.select.bin.is_some() {
        return Err(CliError::Usage("blaze build: --lib and --bin select different products; use one"));
    }
    if flags.fix.is_some() {
        return Err(CliError::Usage("--fix is `blaze check`'s"));
    }
    if flags.each {
        return Err(CliError::Usage("--each is `blaze check`'s"));
    }
    if !flags.grants.is_empty() || !flags.raw_grants.is_empty() || !flags.grants_specs.is_empty() || !flags.program.is_empty() {
        return Err(CliError::Usage("--grant/--grants and the words after `--` are `blaze run`'s"));
    }
    if flags.open == blaze_run::viewer::OpenExplore::Open {
        return Err(CliError::Usage("--open is `blaze run`'s"));
    }
    if flags.compile_all && flags.aot_experimental {
        return Err(CliError::Usage(
            "pass either --compile-all or --aot-experimental, not both (`--compile-all` eagerly compiles JIT code records without AOT linking)",
        ));
    }
    if flags.opt_all && !flags.aot_experimental {
        return Err(CliError::Usage("--opt-all requires --aot-experimental"));
    }
    Ok(())
}

/// Build output mode selected for `blaze build`:
/// - default / `--jit` host build (primary): fast slot-based JIT + persisted PGO launcher binary (no whole-program walk/LTO/link).
/// - plain host `export`: standalone executable linked from dev-profile records.
/// - `--aot-experimental` or cross-target `--target <TRIPLE>`: standalone AOT Mach-O/ELF export with LTO + persisted PGO.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BuildMode {
    JitOnCall,
    Linked(ExportMode),
}

/// Local and distributed release share one grant plan. Only ThinLTO may
/// consult the profile stored on this machine and change the call ABI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExportMode {
    Dev,
    NativeRelease,
    ThinLto,
}

/// A plain host `export` links the dev records that workers also produce. The
/// launcher remains the default for `build` and for explicit launcher requests.
fn command_mode(target: TargetTriple, flags: &crate::Flags<'_>, export: bool, distributed: bool) -> Result<BuildMode, CliError> {
    let mode = if export && target.is_host() && flags.export_kind == run_package::ExportKind::Binary
        && !flags.jit && !flags.compile_all && !flags.bundle && !flags.aot_experimental
        && flags.pgo_profile.is_none()
    {
        BuildMode::Linked(if !flags.release {
            ExportMode::Dev
        } else if target.target_arch() == "aarch64" {
            ExportMode::NativeRelease
        } else {
            ExportMode::ThinLto
        })
    } else {
        select_build_mode(target, flags.jit, flags.aot_experimental || (export && flags.release), flags.release, flags.export_kind)?
    };
    if matches!(mode, BuildMode::Linked(_)) && (flags.compile_all || flags.bundle) {
        return Err(CliError::Usage("--compile-all and --bundle require the host JIT launcher"));
    }
    if distributed && !matches!(mode, BuildMode::Linked(ExportMode::Dev | ExportMode::NativeRelease)) {
        return Err(CliError::Usage("distributed compilation requires a host executable from `blaze export` or ARM64 `blaze export --release` without --pgo-profile or --aot-experimental"));
    }
    Ok(mode)
}

/// Sans-IO build mode selector (Rule 14): defaults to slot-based JIT + persisted PGO (`--jit`)
/// for host builds, selects standalone AOT for `--aot-experimental` or cross-target `--target`,
/// refuses `--jit` on non-host targets loudly (Rule 3), refuses both flags together, and guides
/// users who pass legacy `--release` alone.
fn select_build_mode(
    target: TargetTriple,
    jit: bool,
    aot_experimental: bool,
    release: bool,
    kind: run_package::ExportKind,
) -> Result<BuildMode, CliError> {
    if jit && aot_experimental {
        return Err(CliError::Usage("pass either --jit or --aot-experimental, not both"));
    }
    if !jit && !aot_experimental && release && kind != run_package::ExportKind::Cdylib {
        return Err(CliError::Usage(
            "`--release` alone is deprecated on `blaze build`: default `blaze build` (or `--jit`) uses slot-based JIT + persisted PGO; pass `--aot-experimental` for experimental standalone AOT export",
        ));
    }
    if jit && !target.is_host() {
        return Err(CliError::Usage(
            "`--jit` runs on the host launcher and cannot cross-compile; omit `--jit` or pass `--aot-experimental` with `--target <TRIPLE>`",
        ));
    }
    if aot_experimental || !target.is_host() || kind == run_package::ExportKind::Cdylib {
        Ok(BuildMode::Linked(ExportMode::ThinLto))
    } else {
        Ok(BuildMode::JitOnCall)
    }
}

/// Reports one live progress snapshot for `blaze build`'s compiling / LTO / linking stages
/// without allocating (stack arrays only).
fn report_build_activity(
    watch: &dyn blaze_screen::Watch,
    verb: &'static str,
    bin: &str,
    progress: Option<(usize, usize)>,
    active: usize,
    hint: &'static str,
    elapsed_ms: u64,
) {
    let items = [blaze_screen::ActiveItemRef { label: bin, elapsed_ms }];
    let groups = [blaze_screen::ActiveGroupRef {
        kind: blaze_screen::WorkKind::Blaze,
        items: &items,
        extra: 0,
    }];
    let progress = progress.map(|(done, total)| {
        (
            u32::try_from(done).unwrap_or(u32::MAX),
            u32::try_from(total).unwrap_or(u32::MAX),
        )
    });
    watch.see(blaze_screen::Step::Activity(blaze_screen::Activity {
        verb,
        progress,
        active: u32::try_from(active.max(1)).unwrap_or(u32::MAX),
        hint: Some(hint),
        groups: &groups,
    }));
}

/// Top-level `blaze build` command entry point, dispatched from `main.rs`.
#[expect(clippy::too_many_arguments, reason = "top-level command entry: each argument one capability extracted at main")]
pub(crate) fn command(
    cx: &Cx,
    args: &bstd::args::Args,
    fs: &Fs,
    env: Option<&bstd::env::Env>,
    net: Option<&bstd::net::Net>,
    host: &bstd::host::Host,
    clock: &bstd::clock::Clock,
    rng: &mut bstd::rng::Rng,
    out: &Out,
    err: &Out,
    phases: &mut Phases,
    heap: &'static blaze_own::Heap,
) -> Result<Status, CliError> {
    let mut packages = Vec::new_in(cx.frame());
    let flags = crate::parse_flags(args, |name| packages.push(name))?;
    check_export_flags(&flags)?;
    let dist = crate::engine_dist::DistConfig::from_env(env, crate::graph::TRIPLE, heap)
        .map_err(|error| box_err(ExportCliError::Dist(error), heap))?;
    if dist.is_some() && !flags.build_env.is_empty() {
        return Err(CliError::Usage("--build-env grants are private to this home and cannot be used for a distributed export"));
    }
    if let Some(path) = dist.as_ref().and_then(|dist| dist.artifact_keys.as_ref()) {
        if flags.release || flags.export_kind != run_package::ExportKind::Binary {
            return Err(receipt_error(path.as_str(), "the receipt requires a distributed dev executable", heap));
        }
        if !matches!(link::parse_output_target(path.as_str()), Ok(link::OutputTarget::Absolute { .. })) {
            return Err(receipt_error(path.as_str(), "the receipt needs an absolute file path", heap));
        }
    }
    if flags.export_kind == run_package::ExportKind::Cdylib && dist.is_some() {
        return Err(CliError::Usage("distributed compilation serves executable exports; build a cdylib locally"));
    }
    let target = flags.target_triple()?;
    if flags.bundle && (flags.aot_experimental || !target.is_host() || !cfg!(unix)) {
        return Err(CliError::Usage("--bundle requires the Unix host launcher and cannot be combined with --aot-experimental"));
    }
    let invoked_as_export = args.get(1) == Some("export");
    let mode = command_mode(target, &flags, invoked_as_export, dist.is_some())?;
    if !flags.quiet {
        crate::print_blaze_version(cx, out)?;
        if flags.aot_experimental {
            err.line(
                cx,
                "note: `--aot-experimental` compiles an experimental standalone binary ahead-of-time; use `--jit` (primary slot-based JIT + persisted PGO) for normal builds and iteration",
            )?;
            if flags.release {
                err.line(
                    cx,
                    "warning: `--release` is redundant with `--aot-experimental` (`--aot-experimental` already emits PGO/opt-optimized standalone binaries)",
                )?;
            }
        }
    }
    let select = run_package::Select { test_packages: packages.as_slice(), ..flags.select };
    let started_ns = phases.now();
    let stats = flags.stats;
    let output_flag = flags.output;
    let view = flags.view.unwrap_or(blaze_report::frame::plain::View::Person);
    let status_every = flags.status_every.map(|s| core::time::Duration::from_secs(u64::from(s.get())));
    let line = crate::run_line::LineOpts::from_env(env, err, flags.color, blaze_screen::Command::Build, view, status_every.is_some())?;
    let line = crate::run_line::LineOpts { live: line.live && !flags.quiet, ..line };
    let profile_tag = match mode {
        BuildMode::Linked(ExportMode::Dev) => "dev",
        BuildMode::Linked(ExportMode::NativeRelease) => "release",
        BuildMode::Linked(ExportMode::ThinLto) => "aot",
        BuildMode::JitOnCall => "jit",
    };
    let init_target_name = select.bin.or(select.package);
    let lined = crate::run_line::watched_build(cx, err, clock, line, status_every, flags.quiet, |watch, bg| {
        let init_target = match init_target_name {
            Some(name) => bstd::mem::format_in!(cx.frame(), "{name} ({profile_tag})"),
            None => bstd::mem::format_in!(cx.frame(), "({profile_tag})"),
        };
        watch.see(blaze_screen::Step::Target(init_target.as_str()));
        watch.see(blaze_screen::Step::Began(blaze_screen::Stage::Checking));
        let bg_live = if status_every.is_none() && bg.paths() { Some(bg) } else { None };
        let scope = match mode {
            BuildMode::JitOnCall => crate::engine_check::StartScope::Bin(select),
            BuildMode::Linked(_) => {
                crate::engine_check::StartScope::Export(select, flags.export_kind)
            }
        };
        check_for_start(cx, Some(args), fs, env, net, host, rng, err, err, phases, heap, &flags, true, scope, bg_live, |standing, phases, _rng| {
            let (root, frame) = (standing.checkout, standing.frame);
            if let Some(status) = crate::engine_check::check_blocks_start(standing.errors, standing.failures, standing.status, true) {
                write_start_profile(cx, root, phases, frame)?;
                watch.see(blaze_screen::Step::Says);
                return Ok(status);
            }
            let select = run_package::Select { member: standing.member, ..select };
            let picked = match standing.picked {
                Some(picked) => picked,
                None => {
                    if flags.export_kind == run_package::ExportKind::Cdylib {
                        run_package::pick_export(cx, root, select, flags.export_kind, frame)?
                    } else {
                        run_package::pick(cx, root, select, frame)?
                    }
                }
            };
            crate::check_cancelled()?;
            let picked_target = bstd::mem::format_in!(frame, "{} ({profile_tag})", picked.bin);
            watch.see(blaze_screen::Step::Target(picked_target.as_str()));
            match mode {
                BuildMode::JitOnCall => {
                    let summary = build_jit_program(cx, standing, &picked, fs, host, output_flag, flags.compile_all, flags.bundle, flags.pgo_profile, phases, watch)?;
                    if let Some(bundle_dir) = flags.emit_stream_bundle {
                        emit_built_stream_bundle(cx, fs, bundle_dir, &picked, target, summary.output, flags.quiet, out, frame, heap)?;
                    }
                    write_start_profile(cx, root, phases, frame)?;
                    watch.see(blaze_screen::Step::Says);
                    let wall_ns = phases.since(started_ns);
                    print_jit_summary(cx, &summary, wall_ns, stats, out, err)?;
                    Ok(Status::OK)
                }
                BuildMode::Linked(export_mode) => {
                    let summary = export_program(cx, standing, &picked, flags.export_kind, fs, output_flag, target, export_mode, flags.opt_all, flags.pgo_profile, dist.as_ref(), flags.reach_dump.map(crate::reach_dump::ReachDump::new), started_ns, phases, bg)?;
                    if let Some(bundle_dir) = flags.emit_stream_bundle {
                        let path = match &summary {
                            ExportResult::Linked(linked) => linked.output,
                            ExportResult::Reused { output, .. } => *output,
                        };
                        emit_built_stream_bundle(cx, fs, bundle_dir, &picked, target, path, flags.quiet, out, frame, heap)?;
                    }
                    write_start_profile(cx, root, phases, frame)?;
                    watch.see(blaze_screen::Step::Says);
                    let wall_ns = phases.since(started_ns);
                    match summary {
                        ExportResult::Linked(linked) => {
                            print_summary(cx, &linked, phases.top_compile.as_ref(), wall_ns, stats, invoked_as_export, out, err, frame)?;
                        }
                        ExportResult::Reused { output, bytes } => {
                            out.line(cx, format_args!("reused {output} ({bytes} bytes)"))?;
                            if stats {
                                let ms = wall_ns / 1_000_000;
                                err.line(cx, format_args!("export stats: reused=1 compiled=0 cached=0 unkeyed=0 lto=0 bytes={bytes} wall={ms}ms"))?;
                            }
                        }
                    }
                    Ok(Status::OK)
                }
            }
        })
    });
    lined.map_err(CliError::RunLine)?
}

/// Reads the built output executable and emits a canonical `BZST01` streaming bundle +
/// `monorepo-index.bzmi` into `bundle_dir` (`blaze build --emit-stream-bundle <DIR>`).
#[expect(clippy::too_many_arguments, reason = "explicit capabilities and build metadata at command edge (rule 75)")]
fn emit_built_stream_bundle(
    cx: &Cx,
    fs: &Fs,
    bundle_dir: &str,
    picked: &run_package::Program<'_>,
    target: TargetTriple,
    artifact_path: &str,
    quiet: bool,
    out: &Out,
    frame: &Frame,
    heap: &'static blaze_own::Heap,
) -> Result<(), CliError> {
    let artifact_bytes = link::read_existing_output_file(
        cx,
        fs,
        artifact_path,
        frame,
        "built artifact for BZST01 stream bundle",
        heap,
    )?
    .ok_or_else(|| {
        crate::prebuilt_run::stream_error_to_cli(&crate::prebuilt_run::StreamDriverError::BundleIoFailed)
    })?;
    let target_triple = target.as_str();
    let emitted = crate::prebuilt_run::emit_stream_bundle_to_dir(
        cx,
        fs,
        bundle_dir,
        picked.package,
        picked.bin,
        target_triple,
        artifact_bytes.as_slice(),
        &[],
        frame,
    )?;
    if !quiet {
        let mut msg = blaze_own::fixed::FixedString::<256>::new();
        use blaze_text::Writes as _;
        let _ = msg
            .str("emitted BZST01 stream bundle ")
            .str(picked.bin)
            .str("-")
            .str(target_triple)
            .str(" (")
            .int(emitted.chunk_count)
            .str(" chunks, startup=")
            .int(emitted.startup_bytes)
            .str("B, total=")
            .int(emitted.total_bytes)
            .str("B) -> ")
            .str(bundle_dir)
            .str("\n");
        out.write_all(cx, msg.as_bytes()).map_err(CliError::Out)?;
    }
    Ok(())
}

fn receipt_error(path: &str, why: &'static str, heap: &'static blaze_own::Heap) -> CliError {
    box_err(
        ExportCliError::ArtifactKeys {
            path: owned_str(path, heap.alloc()),
            why,
        },
        heap,
    )
}

#[expect(clippy::too_many_arguments, reason = "receipt joins final placement, walk rows, outcomes, code store, and output bytes")]
fn placement_receipt(
    path: &str,
    output_bytes: &[u8],
    placed: &[blaze_export::layout::Placed],
    walk: &blaze_ladder::body_ids::Walk<'_>,
    outcomes: &[RowOutcome],
    codes: &dyn blaze_ladder::code_records::CodeStore,
    frame: &Frame,
    heap: &'static blaze_own::Heap,
) -> Result<blaze_own::AString<'static>, CliError> {
    const MOST: usize = 65_536;
    let mut keys = AVec::new_in(heap.alloc());
    for place in placed {
        if place.tier.is_none() || place.folded || place.len == 0 {
            continue;
        }
        let Some(row) = walk.row_of(&place.symbol).and_then(|row| outcomes.get(row)) else {
            continue;
        };
        if keys.len() == MOST {
            return Err(receipt_error(path, "the receipt exceeds 65,536 placed entries", heap));
        }
        let key = match row {
            RowOutcome::Keyed(key) | RowOutcome::LirStubKeyed(key) => {
                let entry = blaze_ladder::code_records::entry_of(codes, *key)
                    .map_err(|why| box_err(ExportCliError::Store { symbol: place.symbol.0, shown: owned_fmt(format_args!("{why}"), frame, heap.alloc()) }, heap))?
                    .ok_or_else(|| box_err(ExportCliError::MissingEntry { symbol: place.symbol.0 }, heap))?;
                blaze_ladder::code_records::content_key(entry).0.0
            }
            RowOutcome::LtoCached(cas_key) => {
                let key = blaze_ladder::code_records::CodeKey(cas_key.0);
                let entry = blaze_ladder::code_records::entry_of(codes, key)
                    .map_err(|why| box_err(ExportCliError::Store { symbol: place.symbol.0, shown: owned_fmt(format_args!("{why}"), frame, heap.alloc()) }, heap))?
                    .ok_or_else(|| box_err(ExportCliError::MissingEntry { symbol: place.symbol.0 }, heap))?;
                blaze_ladder::code_records::content_key(entry).0.0
            }
            RowOutcome::Lto { record, .. } => blaze_ladder::code_records::content_key(record).0.0,
            RowOutcome::Native { content, .. } => content.0.0,
            RowOutcome::Unkeyed(bytes) => blaze_ladder::code_records::content_key(bytes).0.0,
            RowOutcome::LirStub { stub, .. } => blaze_ladder::code_records::content_key(stub).0.0,
            RowOutcome::UnbuiltStub(_) | RowOutcome::DeadStripped => continue,
        };
        keys.push(key);
    }
    keys.sort_unstable();
    keys.dedup();
    let sha256 = blaze_sha256::digest(output_bytes);
    let mut receipt = String::new_in(heap.alloc());
    let _ = write!(receipt, "{{\"artifact_sha256\":\"{}\",\"keys\":[", blaze_wire::json::hex(&sha256));
    for (i, key) in keys.iter().enumerate() {
        if i != 0 {
            receipt.push(',');
        }
        let _ = write!(receipt, "\"{}\"", blaze_wire::json::hex(key));
    }
    receipt.push_str("]}\n");
    Ok(receipt)
}

/// Wall-clock phase durations (in nanoseconds) recorded across one `blaze build` / `blaze export`.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct ExportPhaseTimes {
    front_ns: u64,
    verify_ns: u64,
    walk_ns: u64,
    lto_ns: u64,
    link_ns: u64,
    lto_times: ExportLtoTimes,
    assemble_ns: u64,
    link_times: ExportLinkTimes,
    io_ns: u64,
}

/// A verified existing executable has no newly linked functions to report.
enum ExportResult<'f> {
    Linked(ExportSummary<'f>),
    Reused { output: &'f str, bytes: usize },
}

/// Summary metrics collected during one `blaze export`.
struct ExportSummary<'f> {
    output: &'f str,
    exported: Exported,
    data_count: usize,
    tls_count: usize,
    compiled: usize,
    cached: usize,
    release_walk: Option<(usize, usize, usize)>,
    edge_cache_hits: usize,
    unkeyed: usize,
    stubs: usize,
    lto_bodies: usize,
    lto_inlined: usize,
    lto_hot: usize,
    delta_report: DeltaLinkReport,
    phase_times: ExportPhaseTimes,
    shared_front_stats: SharedLazyFrontStats,
    completeness: completeness::Stats,
    eager_target_bodies_skipped: usize,
    unified_stats: crate::run_parent::UnifiedFastPathStats,
}

/// Independent front-phase disk I/O prefetched concurrently with `map_all` / `export_native_for` /
/// `body_ids` in `export_program` (`Max`, never `Sum`, Rule 100): single-pass profile
/// manifest parse plus optional external `--pgo-profile` file read.
struct ExportStartupPrefetch {
    profile: Result<(blaze_manifest::layout::panic::ProfilePanic, blaze_ladder::run::OverflowChecks), crate::engine_start::StartupPrefetchError>,
    ext_pgo: Result<Option<Vec<u8, SharedAlloc<'static>>>, crate::engine_start::StartupPrefetchError>,
}

fn prefetch_export_startup(
    cx: &Cx,
    root: &bstd::fs::Dir<bstd::fs::ReadWrite>,
    fs: &Fs,
    profile: BuiltinProfile,
    pgo_profile: Option<&str>,
    heap: &'static blaze_own::Heap,
    frame: &Frame,
) -> ExportStartupPrefetch {
    let profile = crate::engine_start::profile_settings(cx, root, profile, frame)
        .map_err(crate::engine_start::StartupPrefetchError::from_cli);
    let ext_pgo = match pgo_profile {
        Some(ext_path) => crate::pgo_store::load_external_blzpgo(cx, fs, ext_path, frame)
            .map(|(bytes, _digest)| {
                let mut copied = Vec::with_capacity_in(bytes.len(), heap.shared());
                copied.extend_from_slice(bytes.as_slice());
                Some(copied)
            })
            .map_err(crate::engine_start::StartupPrefetchError::from_cli),
        None => Ok(None),
    };
    ExportStartupPrefetch { profile, ext_pgo }
}

/// Loads any cross-run persisted `BPG1` PGO profile recorded by prior JIT runs under the
/// checkout-path-free `build_shape` key, optionally lattice-merging pre-read external `--pgo-profile`
/// `.blzpgo` bytes, and roots both pointer and record in `dep_typed_program`.
#[inline(never)]
fn load_export_pgo<D: blaze_core::Driver>(
    lent: &blaze_cas::plain::Lent<D, crate::store::plain_place::StoreAlloc>,
    build_shape: blaze_ids::ContentId,
    prefetched_ext_pgo: Option<&[u8]>,
    dep_typed_program: &mut crate::guarded::Scratch<'_, blaze_cas::Key>,
    heap: &'static blaze_own::Heap,
) -> Result<Option<AVec<'static, u8>>, CliError> {
    let pgo_ptr_key = crate::pgo_store::pgo_ptr_key(build_shape);
    let existing = match crate::pgo_store::load_pgo(lent, &pgo_ptr_key) {
        Ok(Some((pgo_rec_key, pgo_bytes))) => {
            with alloc = heap.alloc() { dep_typed_program.push(pgo_ptr_key); }
            with alloc = heap.alloc() { dep_typed_program.push(pgo_rec_key); }
            Some(pgo_bytes)
        }
        Ok(None) => None,
        Err(why) => return Err(box_err(ExportCliError::Pgo(why), heap)),
    };
    if let Some(ext_bytes) = prefetched_ext_pgo {
        let merged = crate::pgo_store::merge_bpg1_with_blzpgo(
            existing,
            ext_bytes,
            blaze_lir::portable_pgo::SourceBucketWeights::DEFAULT,
            heap.alloc(),
        )
        .map_err(|why| box_err(ExportCliError::Pgo(why), heap))?;
        return Ok(Some(merged));
    }
    Ok(existing.map(|pgo_bytes| {
        let mut copied = Vec::with_capacity_in(pgo_bytes.len(), heap.alloc());
        copied.extend_from_slice(pgo_bytes);
        copied
    }))
}

/// Runs Lane A (whole-program reachability walk + codegen) and Lane B (target-package
/// completeness drain) concurrently over one shared `SharedLazyFront` singleflight cache,
/// joining Lane B before returning so no target type/borrow error can slip past linking.
fn run_walk_and_completeness<'r, 'f, 'p, 'n, 's, 'a, 'm, 'uh, 'ut, D: blaze_core::Driver>(
    walk_inputs: &WalkInputs<'r, 'f, 'p, 'n, 's>,
    walk_state: &mut WalkState<'a, 'm, 'n, 'uh, 'ut, D>,
    package: &'r str,
    defer_target_bodies: bool,
    err: &'r Out,
) -> Result<(completeness::Stats, u64), CliError> {
    let cx = walk_inputs.cx;
    let heap = walk_inputs.heap;
    let completeness_error = |shown| box_err(ExportCliError::Completeness { shown }, heap);
    let drain = completeness::Drain {
        root: walk_inputs.root,
        crates: walk_inputs.crates,
        package,
        shared: walk_inputs.shared_front,
        impl_shelf: walk_inputs.impl_shelf,
        err,
        heap,
    };
    let overlap = defer_target_bodies && cx.workers() > 1;
    // The runner is coordinator-owned. Resolve it only for a graph with proc macros,
    // then lend the same answer to the walk and the drain.
    let runner = if defer_target_bodies {
        walk_inputs.list.macros().next().map(|_| walk_inputs.maker_procs.procs())
    } else {
        None
    };
    let (completeness, walk_result) = if overlap {
        let scope = cx.scope();
        let drain_ref = &drain;
        let drain_task = scope.may_overlap("export: check all target bodies", 256 << 20, move |wcx| {
            match runner {
                Some(runner) => {
                    let supplied = crate::job_texts::MadeOnce::new(|| runner);
                    drain_ref.run(wcx, crate::job_texts::Procs::ByNeed(&supplied))
                }
                None => drain_ref.run(wcx, crate::job_texts::Procs::None),
            }
        });
        let walk_result = run_export_walk_phase(walk_inputs, walk_state);
        let task_error = |why| {
            let shown = error::ErrorText::show(show_with(|out| _ = out.put_display(&why)), cx.frame(), heap.alloc());
            bstd::error::ignored(why, Ignore::KeptAsWords);
            completeness_error(shown)
        };
        let completeness = drain_task.join(cx).map_err(task_error);
        let completeness = match (completeness, scope.join(cx)) {
            (Ok(checked), Ok(())) => Ok(checked),
            (Ok(_), Err(why)) => Err(task_error(why)),
            (Err(why), settled) => {
                if let Err(scope_why) = settled {
                    bstd::error::ignored(scope_why, Ignore::AfterFailure);
                }
                Err(why)
            }
        };
        (completeness, walk_result)
    } else {
        let walk_result = run_export_walk_phase(walk_inputs, walk_state);
        let completeness = if defer_target_bodies {
            let drained = match runner {
                Some(runner) => {
                    let supplied = crate::job_texts::MadeOnce::new(|| runner);
                    drain.run(cx, crate::job_texts::Procs::ByNeed(&supplied))
                }
                None => drain.run(cx, crate::job_texts::Procs::None),
            };
            drained.map_err(completeness_error)
        } else {
            Ok(completeness::Stats::default())
        };
        (completeness, walk_result)
    };
    let completeness = completeness.and_then(|checked| {
        if checked.errors != 0 {
            return Err(completeness_error(error::ErrorText::show(
                show_with(|out| _ = out.int(checked.errors).str(" target bodies failed type or borrow checking")),
                cx.frame(),
                heap.alloc(),
            )));
        }
        Ok(checked)
    });
    match (completeness, walk_result) {
        (Ok(checked), walk) => Ok((checked, walk?)),
        (Err(why), walk) => {
            if let Err(walk_why) = walk {
                if let Err(write_err) = err.line(cx, show_with(|out| _ = out.put_display(&walk_why))) {
                    bstd::error::ignored(write_err, Ignore::AfterFailure);
                }
                bstd::error::ignored(walk_why, Ignore::AfterFailure);
            }
            Err(why)
        }
    }
}

/// A coordinator imports closed dependency heads from the same snapshot as its names.
/// Workers share the checker's backing heads, but only the coordinator owns the freezes
/// that can be published when the last source and position reads have succeeded.
struct ExportHeads<'s> {
    finder: crate::engine_seeds::DependencyFinder<&'s crate::store::StoreSnapshot>,
    tools: blaze_engine::Tools,
}

impl ExportHeads<'_> {
    fn finish<'n, T: blaze_ladder::run::make_one::Typing<blaze_ladder::run::make_one::RecordsProgram<'n>>>(
        &self,
        cx: &Cx,
        standing: &mut Standing<'_, '_>,
        phases: &mut Phases,
        maker: crate::code_pool::SerialMaker<'n, crate::run_ids::Runnable, T>,
    ) -> Result<(T, AVec<'static, blaze_cas::Key>), CliError> {
        use crate::engine_seeds::publish::{Batch, CommitOpts, RootState};

        let heap = standing.heap;
        let span = cx.span("export: publish frozen dependency heads");
        phases.export_heads = Some(maker.as_maker().head_counts());
        let (finished, typing) = maker.finish_heads()
            .map_err(|why| box_err(ExportCliError::Heads(blaze_own::Box::new_in(why, heap.alloc())), heap))?;
        let batch = Batch::stage_export(&finished, &self.finder, heap.alloc()).map_err(CliError::HeadPublication)?;
        let root = crate::engine_seeds::root_name(&self.tools, standing.frame);
        let prior = RootState::read(&*standing.store, root.as_str())?;
        let mut toolchain = AVec::new_in(heap.alloc());
        toolchain.extend(batch.toolchain_keys().map(|key| blaze_cas::Key(key.0)));
        let mut ledger = crate::engine_store::Ledger::new();
        phases.export_head_publication = Some(batch.commit(CommitOpts {
            cx: &span, store: &mut *standing.store, root: root.as_str(), prior, added: &[],
            stage: blaze_engine::Stage::Heads, ledger: &mut ledger,
        })?);
        Ok((typing, toolchain))
    }

    /// An up-to-date linked image skips the final code checkpoint. Keep any newly
    /// frozen toolchain records here before the program root is renewed.
    fn finish_reused<'n, T: blaze_ladder::run::make_one::Typing<blaze_ladder::run::make_one::RecordsProgram<'n>>>(
        &self,
        cx: &Cx,
        standing: &mut Standing<'_, '_>,
        phases: &mut Phases,
        toolchain: blaze_toolchain::ToolchainId,
        maker: crate::code_pool::SerialMaker<'n, crate::run_ids::Runnable, T>,
    ) -> Result<(), CliError> {
        let (_, keys) = self.finish(cx, standing, phases, maker)?;
        if !keys.is_empty() {
            crate::store::roots::keep_toolchain(standing.lent, toolchain, &keys, &[])
                .map_err(|why| box_err(ExportCliError::KeepRoots { class: "reused export heads", why }, standing.heap))?;
        }
        Ok(())
    }
}

/// Core whole-program reachability closure + `blaze_export::export` + atomic write.
#[expect(clippy::too_many_arguments, reason = "build pipeline entry: each argument one handle or selected option")]
fn export_program<'f>(
    cx: &Cx,
    mut standing: Standing<'f, '_>,
    picked: &run_package::Program<'f>,
    kind: run_package::ExportKind,
    fs: &Fs,
    output_flag: Option<&str>,
    target: TargetTriple,
    export_mode: ExportMode,
    opt_all: bool,
    pgo_profile: Option<&str>,
    dist: Option<&crate::engine_dist::DistConfig>,
    reach_dump: Option<crate::reach_dump::ReachDump<'_>>,
    started_at: bstd::clock::Instant,
    phases: &mut Phases,
    watch: &(dyn blaze_screen::Watch + Sync),
) -> Result<ExportResult<'f>, CliError> {
    let (frame, heap) = (standing.frame, standing.heap);
    let profile = match export_mode {
        ExportMode::Dev => BuiltinProfile::Dev,
        ExportMode::NativeRelease | ExportMode::ThinLto => BuiltinProfile::Release,
    };
    let link_platform = crate::native_image::link_platform(target);
    let Some(platform) = link_platform.export_platform() else {
        return Err(box_err(
            ExportCliError::UnsupportedTarget {
                triple: target.as_str(),
                format: link_platform.object_format().as_str(),
            },
            heap,
        ));
    };
    let output_path: &'f str = match output_flag {
        Some(path) => frame.alloc_str(path),
        None if kind == run_package::ExportKind::Cdylib => {
            let suffix = match platform {
                blaze_export::Platform::MacosArm64 => "dylib",
                blaze_export::Platform::LinuxArm64 | blaze_export::Platform::LinuxX86_64 => "so",
            };
            frame.alloc_str(bstd::mem::format_in!(frame, "lib{}.{suffix}", picked.bin).as_str())
        }
        None => picked.bin,
    };
    let receipt_path = dist.and_then(|dist| dist.artifact_keys.as_ref()).map(|path| path.as_str());
    if receipt_path == Some(output_path) {
        return Err(receipt_error(output_path, "the receipt would overwrite the executable", heap));
    }
    let export_frame = Frame::with_reserve(EXPORT_FRAME_RESERVE, bstd::mem::Tag::Other).map_err(|_| box_err(ExportCliError::Frame, heap))?;
    let export_erased = Erased::new(&export_frame);
    let export_bump = export_erased.bump();
    let alloc = export_bump.alloc();

    let erased = Erased::new(frame);
    let bump = erased.bump();

    watch.see(blaze_screen::Step::Began(blaze_screen::Stage::Crates));
    let mut read = EngineRecords::new(heap.alloc());
    let seen = TreesSeen::default();
    let pack_dirs = SyncPackDirs::default();
    let root = standing.checkout;
    // The start/export path does not run lints (`Standing::tools` already uses `Lints::NONE`);
    // skip reading/parsing root `Cargo.toml` for unused lint rules, and overlap the single-pass
    // profile manifest parse + external `--pgo-profile` read with `map_all`,
    // `found_answered`, and `export_native_for` (`Max`, never `Sum`, Rule 100).
    let mut facts = start_facts(&standing, fs, phases, crate::lints::Lints::NONE);
    let answered = run_names::FromEngine { graph: standing.graph, names: standing.names };
    let asked = crate::run_ids::Asked::default();
    let (front_res, export_prefetch) = {
        let scope = (cx.workers() > 1).then(|| cx.scope());
        let prefetch_handle = scope.as_ref().map(|scope| {
            scope.may_overlap(
                "export: prefetch profile and pgo",
                2 << 20,
                move |wcx: &Cx| -> Result<ExportStartupPrefetch, core::convert::Infallible> {
                    Ok(prefetch_export_startup(wcx, root, fs, profile, pgo_profile, heap, wcx.frame()))
                },
            )
        });
        let front_res = (|| -> Result<_, CliError> {
            // Ensure the store is mapped before reading records: on a warm certificate hit,
            // `engine_check` skipped pool tasks and never triggered `Store::map_all`.
            let _store_mapped: StoreMapped = standing.map_all(cx)?;
            let at = run_names::export_row(cx, root, &answered, &mut *standing.store, &mut facts, picked, kind, heap, frame).map_err(CliError::RunNames)?;
            let owner = run_names::Owner::At(at);
            let found = run_names::found_answered(cx, &answered, owner, &mut *standing.store, &mut facts.bodies, &mut read, heap, frame).map_err(CliError::RunNames)?;
            let program_found = found.program().ok_or_else(|| CliError::Start(StartError::NoProgram))?;
            if let Some(list) = found.list() {
                crate::engine_start::validate_crate_list_invariants(list, bump.alloc()).map_err(|error| {
                    let shown = bstd::mem::format_in!(frame, "{error}").as_str().into();
                    bstd::error::ignored(error, Ignore::KeptAsWords);
                    CliError::Start(StartError::BodyIds { shown })
                })?;
            }
            let closure = program_found.closure_in(bump.alloc());

            // Native C image layout & C exports (returns `None` when the program links no C objects or
            // non-system libraries).
            let native_export = crate::engine_native::export_native_for(cx, &mut standing, &closure, kind, watch, &export_frame, export_bump).map_err(|error| {
                let shown = owned_fmt(format_args!("{error}"), frame, heap.alloc());
                bstd::error::ignored(error, Ignore::KeptAsWords);
                box_err(ExportCliError::Native { shown }, heap)
            })?;
            phases.mark_cx(cx, "export_crates", frame);
            Ok((at, owner, found, closure, native_export))
        })();
        let prefetch = match prefetch_handle {
            Some(handle) => match handle.join(cx) {
                Ok(p) => p,
                Err(_) => prefetch_export_startup(cx, root, fs, profile, pgo_profile, heap, frame),
            },
            None => prefetch_export_startup(cx, root, fs, profile, pgo_profile, heap, frame),
        };
        if let Some(scope) = scope {
            let _ = scope.join(cx);
        }
        (front_res, prefetch)
    };
    let (at, owner, found, closure, crate::engine_native::ExportNative { key: native_key, public, layout: native_export }) = front_res?;
    watch.see(blaze_screen::Step::Began(blaze_screen::Stage::BodyIds));
    let list = found.list().ok_or_else(|| CliError::Start(StartError::NoProgram))?;
    let ids_snap = standing.store.snapshot()?;
    let began_ids = phases.now();
    let ids = body_ids(cx, &mut standing, list, &asked, ids_snap.as_deref(), bump)?;
    let ids_ns = phases.since(began_ids);
    let ids_line = ids.line(&asked, ids_ns);
    phases.mark_cx(cx, "export_body_ids", frame);
    let cert = crate::engine_start::body_ids_cert(standing.root, standing.scope);
    let workspace_id = crate::engine_start::workspace_anchor_id(list, heap.alloc());
    let build_shape = build_program_shape_for_target(picked, workspace_id, list.key(at), target, kind);
    let optimize = profile == BuiltinProfile::Release;
    let build_shape = match export_mode {
        ExportMode::Dev => blaze_ids::ContentId::of("blaze dev export shape 1", &build_shape.0),
        ExportMode::NativeRelease => blaze_ids::ContentId::of("blaze native release shape 1", &build_shape.0),
        ExportMode::ThinLto => build_shape,
    };
    let ids_table = blaze_cas::Key(crate::run_ids::table_key(cert, standing.toolchain, &standing.tools).0);
    let today = crate::start_list::Today {
        certificate: crate::start_list::Certificate::of_answer(&standing),
        name: crate::start_list::ListName::of(&build_shape),
        tables: [ids_table, ids_table],
    };

    let (panic_profile, overflow) = match export_prefetch.profile {
        Ok(v) => v,
        Err(err) => err.into_cli_or(|| crate::engine_start::profile_settings(cx, root, profile, frame))?,
    };
    let prefetched_ext_pgo = match export_prefetch.ext_pgo {
        Ok(v) => v,
        Err(err) => err.into_cli_or(|| match pgo_profile {
            Some(ext_path) => crate::pgo_store::load_external_blzpgo(cx, fs, ext_path, frame).map(|(bytes, _)| {
                let mut copied = Vec::with_capacity_in(bytes.len(), heap.shared());
                copied.extend_from_slice(bytes.as_slice());
                Some(copied)
            }),
            None => Ok(None),
        })?,
    };
    let panic_ladder = blaze_ladder::panic_strategy::of_profile(panic_profile);
    let export_panic = match panic_profile {
        blaze_manifest::layout::panic::ProfilePanic::Unwind => Panic::Unwind,
        blaze_manifest::layout::panic::ProfilePanic::Abort => Panic::Abort,
    };
    let Some(isa) = target.emit_isa() else {
        return Err(box_err(
            ExportCliError::UnsupportedTargetCodegen {
                triple: target.as_str(),
                abi: target.abi().as_str(),
            },
            heap,
        ));
    };
    let producer = standing.producers.get::<blaze_ids::producer::CodeBuilder>();
    let builder = crate::run_parent::builder_for(picked.edition, overflow, panic_ladder, producer, isa)
        .map_err(|why| box_err(ExportCliError::Builder(why), heap))?;

    let lent = standing.lent;
    let typed = crate::engine_body_record::TypedFrom { cx, lent, records: standing.records(), alloc: heap.alloc() };
    let env = &facts.fetch_env;
    let sdk = standing.sdk_for_procs();
    let probes = standing.probes_for_procs();
    let inputs = RunProcs { cx, root, snapshot: found.snapshot(), graph: standing.graph, env, sdk, probes, names: standing.names, frame };
    let maker_procs = crate::job_texts::MadeOnce::new(|| inputs.make());
    let procs = crate::job_texts::Procs::ByNeed(&maker_procs);

    let head_tools = crate::engine_store::tools(&standing.tools);
    let heads = ExportHeads {
        finder: crate::engine_seeds::DependencyFinder::new(
            found.snapshot(),
            crate::engine_seeds::crates_by(list, &|name| (standing.names)(name).map(|input| input.at), heap.shared()),
            crate::engine_seeds::tool_of(&head_tools),
        ),
        tools: head_tools,
    };
    let scope_records = crate::front_load::ScopeRecords::new(found.snapshot(), blaze_world::crate_list::CrateGraph::len(list), heap);
    let impl_shelf: Option<&dyn blaze_ladder::front2::buckets::ShelfSource> = Some(standing.impl_shelf);
    let crates = run_names::crates_of_by_need(cx, &found, owner, &mut *standing.store, &mut facts.bodies, &mut read, &scope_records, env, &pack_dirs, frame, heap).map_err(CliError::RunNames)?;
    let names = run_names::names_in(cx, root, crates, procs, &seen, impl_shelf, frame).map_err(|why| CliError::RunNames(why.into()))?;

    watch.see(blaze_screen::Step::Began(blaze_screen::Stage::Roots));
    let export_items: &[blaze_id::ItemKey] = native_export.items.as_slice();
    let product_roots = match kind {
        run_package::ExportKind::Binary => run_roots(names.records, names.lang_crates, builder.settings.panic, export_items, names.frame, heap.alloc(), alloc).map(ProductRoots::Executable),
        run_package::ExportKind::Cdylib => library_roots(names.records, names.lang_crates, builder.settings.panic, export_items, names.frame, heap.alloc(), alloc).map(ProductRoots::Library),
    }.map_err(|why| {
        box_err(
            ExportCliError::Roots { shown: owned_fmt(format_args!("{why}"), frame, heap.alloc()) },
            heap,
        )
    })?;
    let mut init_items = AVec::new_in(alloc);
    for (item, _) in native_export.inits.iter() {
        init_items.push(blaze_ladder::front2::keys::checker_of(*item));
    }
    let roots = ProductRoots::Initialized { product: &product_roots, statics: init_items.as_slice() };

    let entry = entry_of_product_roots(&roots);
    let personality = roots.personality();
    let maker_entry = match roots.product() {
        ProductRoots::Executable(roots) => match roots.shim() {
            Some(shim) => Some(shim.main.tabled),
            None => (!roots.is_empty()).then(|| roots.root(0).tabled),
        },
        ProductRoots::Library(_) | ProductRoots::Initialized { .. } => None,
    };
    let backing_heads = standing.frozen_heads_for(list)?;
    let shared_front: SharedLazyFrontHandle = std::sync::Arc::new_in(
        SharedLazyFront::new_in(heap.shared()).with_backing_heads(backing_heads),
        heap.shared(),
    );
    let export_workers = usize::try_from(standing.workers.get().min(cx.workers()).saturating_sub(1))
        .unwrap_or(0)
        .min(MAX_WORKERS);

    let checked_export = match dist {
        Some(config) => Some((
            config,
            crate::engine_dist::reach_inputs::checked_export(
                &standing,
                found.program().ok_or_else(|| CliError::Start(StartError::NoProgram))?,
                ids,
                config.report.as_deref(),
                bump,
            )
            .map_err(|error| box_err(ExportCliError::Dist(error), heap))?,
        )),
        None => None,
    };
    let ids = checked_export
        .as_ref()
        .map_or(ids, |(_, checked)| checked.ids());

    let maker_start = match roots.product() {
        ProductRoots::Executable(roots) => roots.maker_start,
        ProductRoots::Library(_) => blaze_ladder::run::special::MakerStart::Library,
        ProductRoots::Initialized { .. } => unreachable!("product roots are unwrapped"),
    };
    let mut maker = CodePool::serial_maker_with_start::<crate::run_ids::Runnable, _>(
        blaze_ladder::run::make_one::MakerOpts {
            names, entry: maker_entry, start: maker_start,
            typing: SharedTyping::new(typed.over(ids), &shared_front, heap.alloc()),
            builder: &builder,
            known_heads: Some(blaze_ladder::front2::tables::head::KnownSource { heads: &heads.finder, errors: heap.shared() }),
            watch: Some(blaze_ladder::run::make_one::MakeWatch::silent()),
            alloc: heap.alloc(),
        },
        None,
        None,
        None,
    );
    let mut codes = HomeCodeStore::new(lent);
    let mut dist_fp: Option<blaze_wire::Digest> = None;
    let mut dist_reach = None;
    let existing = if dist.is_some_and(|config| config.permits_output_reuse()) {
        link::existing_image(cx, fs, output_path, heap)?
    } else {
        None
    };
    if export_mode == ExportMode::Dev && let Some((dist_cfg, checked)) = checked_export.as_ref() {
        let _dist_span = cx.span("export: distributed dev code");
        let mut dist_store = crate::engine_dist::DistStore::new(&mut codes, dist_cfg.wire_alloc);
        let (outcome, fp) = crate::engine_dist::run_distributed(
            cx,
            dist_cfg,
            names,
            closure.as_slice(),
            picked.bin,
            &ids,
            &builder,
            maker.as_maker_mut(),
            &mut dist_store,
            &roots,
            native_key,
            checked.context(),
            false,
            |inputs| crate::engine_dist::OutputImage::reusable_bytes(existing.as_ref(), inputs, lent),
            reach_dump,
            alloc,
            frame,
            heap,
        )
        .map_err(|error| box_err(ExportCliError::Dist(error), heap))?;
        drop(dist_store);
        match outcome {
            crate::engine_dist::DistExportOutcome::NoOp { bytes } => {
                end_procs(cx, &maker_procs, standing.err, "export")?;
                if let Some(why) = seen.refused() {
                    return Err(CliError::RunNames(run_names::RunNamesError::Trees { why }));
                }
                heads.finish_reused(cx, &mut standing, phases, builder.toolchain, maker)?;
                crate::store::roots::renew_program(lent, &today.name);
                return Ok(ExportResult::Reused { output: output_path, bytes });
            }
            crate::engine_dist::DistExportOutcome::Completed { reach, .. } => {
                dist_fp = Some(fp);
                dist_reach = Some(reach);
            }
            crate::engine_dist::DistExportOutcome::FallbackLocal => {
                if receipt_path.is_some() {
                    return Err(receipt_error(receipt_path.unwrap_or(""), "the distributed export did not complete", heap));
                }
            }
        }
    }

    // Whole-program reachability closure from all roots (entry, C-called Rust exports, personality,
    // and Rust `.init_array` / `__mod_init_func` initializer statics). Seed roots in deterministic
    // LPT order so heavy roots launch at `t = 0 ms`.
    // Walk/scratch/edge tables live on `heap.alloc()` (not `export_frame`) so growing Vecs free
    // old buffers on reallocation and are reclaimed before linking.
    let (walk, rust_inits) = seed_export_walk_roots(&roots, native_export.inits.as_slice(), frame, heap)?;

    let scratch = Scratch::new_in(heap.alloc());
    let row_scratch = Frame::with_reserve(WALK_ROW_SCRATCH_FRAME, bstd::mem::Tag::Other)
        .map_err(|_| box_err(ExportCliError::Frame, heap))?;
    let outcomes = with alloc = heap.alloc() { crate::guarded::Scratch::new() };
    let mut dep_typed_program = with alloc = heap.alloc() { crate::guarded::Scratch::new() };
    let dep_typed_toolchain = with alloc = heap.alloc() { crate::guarded::Scratch::new() };
    let persisted_pgo = if export_mode == ExportMode::ThinLto {
        load_export_pgo(lent, build_shape, prefetched_ext_pgo.as_deref(), &mut dep_typed_program, heap)?
    } else {
        None
    };
    drop(prefetched_ext_pgo);
    let closed_crates_digest = crate::test_cache::closed_crates_digest_of_list(&builder, list, &ids, &standing.tools, heap.alloc());
    let export_verified_id = blaze_ids::ContentId::of(EXPORT_VERIFIED_DOMAIN, &today.name.id().0);
    let mut verified = crate::test_cache::VerifiedCache::new(heap.alloc());
    verified
        .load_split(lent, export_verified_id, *today.certificate.bytes(), closed_crates_digest)
        .map_err(|why| box_err(ExportCliError::VerifiedCache { at: "load", why }, heap))?;
    let counts = ExportWalkCounts::default();
    let root_count = walk.len();

    let lto_machine = export_lto_machine(isa);
    let lto_producer = crate::producers::lto_producer_id(&builder);
    let lto_producer_digest = if optimize { *lto_producer.as_bytes() } else { jit::dev_producer_digest_of(&builder) };
    let edge_recorder = WalkEdgeRecorder::load_in(
        lent,
        build_shape,
        *today.certificate.bytes(),
        closed_crates_digest,
        lto_producer_digest,
        &verified,
        &mut dep_typed_program,
        frame,
        heap.alloc(),
        heap,
    )?;
    let walk_lto_capture = optimize.then_some((lto_machine, lto_producer, EmitMode::LirOnly));
    if let Some((machine, _, _)) = walk_lto_capture {
        maker.enable_lto_lir_only(machine, heap.shared());
    }
    let sync_typed_export = crate::engine_body_record::SyncTypedFrom { records: standing.records(), ids: ids.lookup() };
    let dep_bzir_pool = DepBodyIrPool::new_in(heap.shared());
    let unified = ExportUnifiedState::new(
        sync_typed_export,
        crates.snapshot(),
        &dep_bzir_pool,
        &shared_front,
        names.records,
        builder,
        walk_lto_capture.map(|(m, _, _)| m),
        walk_lto_capture.map_or(EmitMode::Full, |(_, _, mode)| mode),
        heap.shared(),
    );

    let row_lir_keys = with alloc = heap.alloc() { crate::guarded::Scratch::new() };
    let pending_typed_batches: Vec<crate::engine_body_record::WorkerTypedBatch, SharedAlloc<'static>> =
        Vec::new_in(heap.shared());
    let pending_body_ir_puts: Vec<DepBodyIrRecord, SharedAlloc<'static>> =
        Vec::new_in(heap.shared());

    let top_stats = CompileTopStats::new_in(heap.shared());
    let front_ns = phases.since(started_at);
    phases.mark_cx(cx, "export_front", frame);
    let mut walk_state = WalkState {
        walk,
        next_row: 0,
        lent,
        codes,
        row_lir_keys,
        pending_typed_batches,
        pending_body_ir_puts,
        dep_typed_program,
        dep_typed_toolchain,
        maker,
        unified,
        verified,
        edge_recorder,
        scratch,
        outcomes,
        counts,
        top_stats: Some(top_stats),
        row_scratch,
    };
    let (completeness, walk_ns) = {
        let walk_inputs = WalkInputs {
            cx,
            clock: &env.clock,
            root,
            crates,
            sync_typed_export,
            dep_bzir_pool: &dep_bzir_pool,
            shared_front: &shared_front,
            impl_shelf,
            maker_procs: &maker_procs,
            list,
            ids: &ids,
            builder: &builder,
            maker_entry,
            maker_start,
            export_workers,
            root_count,
            build_shape,
            today: &today,
            closed_crates_digest,
            export_verified_id,
            lto_producer_digest,
            walk_lto_capture,
            publication: dist_reach.as_ref(),
            phases,
            watch,
            bin_label: picked.bin,
            frame,
            heap,
        };
        run_walk_and_completeness(
            &walk_inputs,
            &mut walk_state,
            picked.package,
            standing.defer_target_bodies,
            standing.err,
        )?
    };
    let WalkState {
        mut walk,
        mut next_row,
        lent: _,
        mut codes,
        row_lir_keys,
        pending_typed_batches,
        pending_body_ir_puts,
        mut dep_typed_program,
        mut dep_typed_toolchain,
        mut maker,
        unified,
        verified,
        edge_recorder,
        scratch,
        mut outcomes,
        mut counts,
        mut top_stats,
        row_scratch,
    } = walk_state;
    phases.mark_cx(cx, "export_walk", frame);
    let walk_outcomes_len = outcomes.len();
    if counts.stubs > 0 {
        let report_res = report_unbuilt_stubs(
            cx,
            &walk,
            outcomes.as_slice(),
            0,
            maker.as_maker(),
            names.records,
            list,
            standing.err,
            watch,
            heap,
        );
        watch.see(blaze_screen::Step::Says);
        let procs_res = end_procs(cx, &maker_procs, standing.err, "build");
        if let Err(report_err) = report_res {
            if let Err(procs_err) = procs_res {
                bstd::error::ignored(procs_err, Ignore::AfterFailure);
            }
            return Err(report_err);
        }
        procs_res?;
        return Err(box_err(ExportCliError::UnbuiltStubs { count: counts.stubs }, heap));
    }

    let lto_began = phases.now();
    phases.export_distributed_reach = dist_reach.as_ref().map(|_| counts.cached);
    let mut placement = None;
    let mut release_walk = None;
    let lto_phase = if export_mode == ExportMode::ThinLto {
        run_export_lto_phase(
            cx,
            standing.workers,
            &env.clock,
            root,
            crates,
            sync_typed_export,
            &dep_bzir_pool,
            &shared_front,
            impl_shelf,
            names.records,
            &maker_procs,
            list,
            &ids,
            &builder,
            isa,
            opt_all,
            maker_entry,
            maker_start,
            match roots.product() {
                ProductRoots::Executable(roots) => roots.entry,
                ProductRoots::Library(_) => CodeSymbol([0; 32]),
                ProductRoots::Initialized { .. } => unreachable!("product roots are unwrapped"),
            },
            export_workers,
            root_count,
            build_shape,
            &today,
            closed_crates_digest,
            lto_producer,
            lto_began,
            &mut walk,
            &mut next_row,
            lent,
            &mut codes,
            row_lir_keys,
            persisted_pgo,
            pending_typed_batches,
            pending_body_ir_puts,
            &mut dep_typed_program,
            &mut dep_typed_toolchain,
            &mut maker,
            unified,
            verified,
            edge_recorder,
            scratch,
            row_scratch,
            &mut outcomes,
            &mut counts,
            top_stats.as_mut(),
            phases,
            watch,
            picked.bin,
            frame,
            heap,
        )?
    } else {
        let stats = unified.stats();
        drop((pending_typed_batches, pending_body_ir_puts, unified, verified, edge_recorder, scratch, row_scratch));
        if export_mode == ExportMode::NativeRelease {
            let _span = cx.span("export: native release grants");
            let product = crate::engine_dist::program_roots_digest(picked.bin, &roots, builder.settings.panic);
            let routines = maker.as_maker().prepare_routines().map_err(|why| {
                box_err(ExportCliError::Native { shown: owned_fmt(format_args!("release routines: {why}"), frame, heap.alloc()) }, heap)
            })?;
            let prepared = release::prepare(
                names, closure.as_slice(), &builder, product, native_key.0, picked.bin, &walk,
                root_count, &ids, outcomes.as_slice(), row_lir_keys.as_slice(), lto_machine,
                lto_producer, routines, lent, &mut codes, dist,
                checked_export.as_ref().map(|(_, checked)| checked.context()), existing.as_ref(), frame, heap,
            )?;
            let native = prepared.install(outcomes.as_mut_slice());
            match &native.image {
                ResultImage::UpToDate { bytes } => {
                    end_procs(cx, &maker_procs, standing.err, "export")?;
                    if let Some(why) = seen.refused() {
                        return Err(CliError::RunNames(run_names::RunNamesError::Trees { why }));
                    }
                    heads.finish_reused(cx, &mut standing, phases, builder.toolchain, maker)?;
                    crate::store::roots::renew_program(lent, &today.name);
                    return Ok(ExportResult::Reused { output: output_path, bytes: *bytes });
                }
                ResultImage::Ready { compiled, cached, fingerprint } => {
                    // The walk captured IR and data. Only the grants emitted
                    // machine code, and every native output has a recipe.
                    release_walk = Some((counts.compiled, counts.cached, counts.unkeyed));
                    counts.compiled = *compiled;
                    counts.cached = *cached;
                    counts.unkeyed = 0;
                    dist_fp = *fingerprint;
                    phases.export_distributed_reach = dist_fp.map(|_| walk.len());
                }
            }
            placement = Some(native);
        }
        drop(row_lir_keys);
        lto::ExportLtoPhaseOut::without_lto(stats, heap)
    };
    end_procs(cx, &maker_procs, standing.err, "build")?;
    if counts.stubs > 0 {
        report_unbuilt_stubs(
            cx,
            &walk,
            outcomes.as_slice(),
            walk_outcomes_len,
            maker.as_maker(),
            names.records,
            list,
            standing.err,
            watch,
            heap,
        )?;
        watch.see(blaze_screen::Step::Says);
        return Err(box_err(ExportCliError::UnbuiltStubs { count: counts.stubs }, heap));
    }
    let lto_ns = if optimize { phases.since(lto_began) } else { 0 };
    phases.mark_cx(cx, "export_lto", frame);
    if let Some(dump) = reach_dump.as_ref()
        && !walk.is_empty()
    {
        let label = if dist_fp.is_some() { "placement" } else { "solo" };
        dump.walk(label, &walk, &ids, &builder, maker.program(), heap.alloc())
            .map_err(|why| box_err(ExportCliError::ReachDump { shown: owned_str(why.into_text(heap.alloc()).as_str(), heap.alloc()) }, heap))?;
    }
    let link_began = phases.now();
    watch.see(blaze_screen::Step::Began(blaze_screen::Stage::Assembling));
    report_build_activity(
        watch,
        "assembling",
        picked.bin,
        Some((0, outcomes.len())),
        export_workers.max(1),
        "records",
        0,
    );

    let ids_line = crate::run_ids::IdsLine { read: asked.bodies(), folded: asked.reads(), ..ids_line };
    phases.run_names = Some(run_names::NamesRead::of(read.counts(), &seen).with_ids(ids_line));
    if let Some(why) = seen.refused() {
        return Err(CliError::RunNames(run_names::RunNamesError::Trees { why }));
    }

    let tls_keys = emit_tls_specials_if_row_present(
        &walk,
        outcomes.len(),
        &mut codes,
        &builder,
        frame,
        heap,
    )?;

    // Commit and root any extra LTO-discovered, local LTO cache, or TLS special records BEFORE
    // `ProgramIn` borrows `&codes` and BEFORE `blaze_export::export_par()` runs, so a linker error
    // never discards them.
    if lent.needs_commit()
        || lto_phase.extra_walked
        || tls_keys.is_some()
        || !lto_phase.lto_touched_keys.is_empty()
        || lto_phase.lto_touched_toolchain_any
    {
        checkpoint_export_roots(
            lent,
            &today,
            builder.toolchain,
            &mut codes,
            &maker.typing().kept,
            dep_typed_program.as_slice(),
            dep_typed_toolchain.as_slice(),
            lto_phase.lto_touched_keys.as_slice(),
            heap,
        )?;
    }

    // Assemble `ProgramIn` functions and data: pre-resolve store slices once on the coordinator,
    // then fan out per-row `BLZOLT01`/entry decode, `materialize_positionless`, fused TLS target
    // detection (Rule 100), `DatumView` decode, and symbol formatting across `cx.scope()`
    // chunk-stealing workers with bounded per-worker frames and deterministic linear merge in
    // exact `0..N` order (Rule 25).
    let assemble_began = phases.now();
    let mut assembled = assemble_export_rows(
        cx,
        standing.workers,
        &env.clock,
        root,
        crates,
        impl_shelf,
        list,
        &walk,
        maker.as_maker(),
        names.records,
        lent,
        &codes,
        &builder,
        outcomes.as_slice(),
        tls_keys,
        assemble_began,
        phases,
        watch,
        picked.bin,
        export_bump,
        frame,
        heap,
    )?;
    if let Some(native) = &placement {
        native.append_shared(&mut assembled, &codes, export_bump, frame, heap)?;
    }
    let edge_cache_hits = walk.edge_cache_hits();
    let has_late_tls = !assembled.late_tls_program_roots.is_empty() || !assembled.late_tls_toolchain_roots.is_empty();
    if has_late_tls {
        with alloc = heap.alloc() { dep_typed_program.extend_from_slice(assembled.late_tls_program_roots.as_slice()); }
        with alloc = heap.alloc() { dep_typed_toolchain.extend_from_slice(assembled.late_tls_toolchain_roots.as_slice()); }
    }

    let lto_hot = lto_phase.lto_hot_symbols.len();
    let export_profile = (!lto_phase.lto_hot_symbols.is_empty()).then_some(Profile {
        digest: lto_phase.lto_profile_digest,
        hot: lto_phase.lto_hot_symbols.as_slice(),
    });
    let data_count = assembled.data.len();
    let tls_count = assembled.tls_count;
    let program_in = RecordsProgramIn {
        name: picked.bin,
        functions: assembled.functions.as_slice(),
        data: assembled.data.as_slice(),
        entry,
        panic: export_panic,
        personality,
        tls: assembled.tls_runtime,
        profile: export_profile,
        natives: native_export.image.as_ref(),
        exports: native_export.bindings.as_slice(),
        inits: rust_inits.as_slice(),
        bootstrap_init: None,
        symbol_names: assembled.symbol_names.as_slice(),
        producer: Some(concat!("blaze ", env!("CARGO_PKG_VERSION"))),
    };

    let assemble_ns = phases.since(assemble_began);
    phases.mark_cx(cx, "export_assemble", frame);
    let mut linked = link_export_program(
        cx,
        fs,
        standing.workers,
        &env.clock,
        platform,
        output_path,
        &program_in,
        export_workers,
        public.as_deref(),
        link_began,
        phases,
        watch,
        frame,
        heap,
        receipt_path,
    )?;
    phases.mark_cx(cx, "export_link", frame);

    // No executable, placement receipt or reusable output may escape a refused source read.
    let (typing, head_keys) = heads.finish(cx, &mut standing, phases, maker)?;
    with alloc = heap.alloc() { dep_typed_toolchain.extend_from_slice(&head_keys); }

    // Collect keys while the walk and code store are live. Only publish a receipt
    // after both the store checkpoint and the executable write have succeeded.
    let receipt = if let Some(path) = receipt_path {
        let placed = linked.placed.as_deref()
            .ok_or_else(|| receipt_error(path, "the linker did not report placement", heap))?;
        Some((path, placement_receipt(path, &linked.exe_bytes, placed, &walk, &outcomes, &codes, frame, heap)?))
    } else {
        None
    };
    if let Some(inputs) = dist_fp {
        let key = crate::engine_dist::OutputImage::of(&linked.exe_bytes).keep(inputs, lent)
            .map_err(|why| box_err(ExportCliError::KeepStore { class: "distributed output receipt", why }, heap))?;
        with alloc = heap.alloc() { dep_typed_program.push(key); }
    }
    // Release the buffers before overlapping the last checkpoint with output I/O.
    drop(walk);
    drop(assembled);
    drop(outcomes);
    drop(linked.placed.take());
    let need_final_checkpoint = lent.needs_commit() || !head_keys.is_empty() || has_late_tls || dist_fp.is_some();
    let io_ns = if need_final_checkpoint && cx.workers() > 1 {
        let exe_bytes = (!linked.skip_exe_write).then_some(linked.exe_bytes.as_slice());
        let slot_pair = linked
            .slot_path
            .as_ref()
            .map(|path| path.0.as_str())
            .zip(linked.next_slot_table_bytes.as_deref());
        let phases_ref: &Phases = &*phases;
        let shared = heap.shared();
        let write_executable_bit = kind != run_package::ExportKind::Cdylib;
        let (ckpt_res, io_res) = {
            let scope = cx.scope();
            let io_handle = scope.may_overlap(
                "export: write linked executable and sidecar",
                1 << 20,
                move |wcx: &Cx| -> Result<Result<u64, OutputIoWorkerError>, core::convert::Infallible> {
                    Ok(write_export_outputs_slices_send(wcx, fs, output_path, exe_bytes, slot_pair, write_executable_bit, phases_ref, shared))
                },
            );
            let ckpt_res = checkpoint_export_roots(
                lent,
                &today,
                builder.toolchain,
                &mut codes,
                &typing.kept,
                dep_typed_program.as_slice(),
                dep_typed_toolchain.as_slice(),
                lto_phase.lto_touched_keys.as_slice(),
                heap,
            );
            let io_res = match io_handle.join(cx) {
                Ok(res) => res.map_err(|err| err.into_cli_error(heap)),
                Err(_) => Err(OutputIoWorkerError::TaskStopped("export output write").into_cli_error(heap)),
            };
            let _ = scope.join(cx);
            (ckpt_res, io_res)
        };
        drop(codes);
        match (ckpt_res, io_res) {
            (Ok(()), Ok(written)) => written,
            (Err(err), Ok(_)) => return Err(err),
            (Ok(()), Err(err)) => return Err(err),
            (Err(ckpt_err), Err(io_err)) => {
                bstd::error::ignored(io_err, Ignore::AfterFailure);
                return Err(ckpt_err);
            }
        }
    } else {
        if need_final_checkpoint {
            checkpoint_export_roots(
                lent,
                &today,
                builder.toolchain,
                &mut codes,
                &typing.kept,
                dep_typed_program.as_slice(),
                dep_typed_toolchain.as_slice(),
                lto_phase.lto_touched_keys.as_slice(),
                heap,
            )?;
        }
        drop(codes);
        write_export_outputs(cx, fs, output_path, &linked, kind != run_package::ExportKind::Cdylib, phases, heap)?
    };
    if let Some((path, bytes)) = receipt {
        link::publish_placement_receipt(cx, fs, output_path, path, bytes.as_bytes(), heap)?;
    }
    phases.mark_cx(cx, "export_io", frame);
    let link_ns = phases.since(link_began);
    let phase_times = ExportPhaseTimes {
        front_ns,
        verify_ns: counts.verify_ns,
        walk_ns,
        lto_ns,
        link_ns,
        lto_times: lto_phase.lto_times,
        assemble_ns,
        link_times: linked.link_times,
        io_ns,
    };
    phases.export = Some(crate::phases::ExportProfile {
        is_jit: false,
        front_ns: phase_times.front_ns,
        verify_ns: phase_times.verify_ns,
        walk_ns: phase_times.walk_ns,
        lto_ns: phase_times.lto_ns,
        assemble_ns: phase_times.assemble_ns,
        link_ns: phase_times.link_ns,
        io_ns: phase_times.io_ns,
        launcher_ns: 0,
        compiled: counts.compiled,
        cached: counts.cached,
        edge_hits: edge_cache_hits,
        unkeyed: counts.unkeyed,
        stubs: counts.stubs,
        lto_times: phase_times.lto_times,
        link_times: phase_times.link_times,
    });
    phases.top_compile = top_stats.filter(|t| !t.is_empty());
    Ok(ExportResult::Linked(ExportSummary {
        output: output_path,
        exported: linked.exported,
        data_count,
        tls_count,
        compiled: counts.compiled,
        cached: counts.cached,
        release_walk,
        edge_cache_hits,
        unkeyed: counts.unkeyed,
        stubs: counts.stubs,
        lto_bodies: lto_phase.lto_bodies,
        lto_inlined: lto_phase.lto_inlined,
        lto_hot,
        delta_report: linked.delta_report,
        phase_times,
        shared_front_stats: shared_front.stats(),
        completeness,
        eager_target_bodies_skipped: standing.eager_target_bodies_skipped as usize,
        unified_stats: lto_phase.unified_stats,
    }))
}

/// Formats the per-phase wall-clock summary line (and optional peak RSS / footprint in MiB).
fn format_build_phases_line(
    out: &mut impl fmt::Write,
    phase_times: ExportPhaseTimes,
    total_ns: u64,
    peak_rss_bytes: Option<u64>,
) {
    let front_ms = phase_times.front_ns / 1_000_000;
    let walk_ms = phase_times.walk_ns / 1_000_000;
    let verify_ms = phase_times.verify_ns / 1_000_000;
    let lto_ms = phase_times.lto_ns / 1_000_000;
    let link_ms = phase_times.link_ns / 1_000_000;
    let total_ms = total_ns / 1_000_000;
    if phase_times.verify_ns > 0 {
        let _ = write!(
            out,
            "build phases: front={front_ms}ms walk={walk_ms}ms (verify={verify_ms}ms) lto={lto_ms}ms link={link_ms}ms total={total_ms}ms"
        );
    } else {
        let _ = write!(
            out,
            "build phases: front={front_ms}ms walk={walk_ms}ms lto={lto_ms}ms link={link_ms}ms total={total_ms}ms"
        );
    }
    if let Some(bytes) = peak_rss_bytes {
        let mb_tenths = bytes.saturating_mul(10).saturating_add(512 * 1024) / (1024 * 1024);
        let _ = write!(out, " peak_rss_mb={}.{}", mb_tenths / 10, mb_tenths % 10);
    }
}

/// Formats fine-grained LTO sub-phase wall times, cache hit counters, tier counts, and pre-emit
/// LIR dedup counts for `--stats`.
fn format_lto_phases_line(out: &mut impl fmt::Write, t: ExportLtoTimes) {
    let bfs_ms = t.bfs_ns / 1_000_000;
    let pgo_ms = t.pgo_ns / 1_000_000;
    let inline_ms = t.inline_ns / 1_000_000;
    let prep_ms = t.prep_ns / 1_000_000;
    let emit_ms = t.emit_ns / 1_000_000;
    let lir_total = t.lir_hits.saturating_add(t.lir_misses);
    let emit_total = t.emit_hits.saturating_add(t.emit_misses);
    let direct_total = t.direct_isel_hits.saturating_add(t.direct_isel_unsupported);
    let _ = write!(
        out,
        "lto phases: bfs={bfs_ms}ms pgo={pgo_ms}ms inline={inline_ms}ms prep={prep_ms}ms emit={emit_ms}ms (lir_hit={}/{lir_total} emit_hit={}/{emit_total} hot_opt={} mid_opt={} cold_fast={} direct_isel={}/{direct_total} lir_dedup={})",
        t.lir_hits,
        t.emit_hits,
        t.hot_pgo_opt_bodies,
        t.mid_opt_bodies,
        t.cold_fast_bodies,
        t.direct_isel_hits,
        t.pre_emit_lir_dedup_folded,
    );
}

/// Formats fine-grained link/Mach-O/ELF export sub-phase wall times for `--stats`.
fn format_link_phases_line(out: &mut impl fmt::Write, assemble_ns: u64, t: ExportLinkTimes, io_ns: u64) {
    let assemble_ms = assemble_ns / 1_000_000;
    let eh_room_ms = t.eh_room_ns / 1_000_000;
    let order_ms = t.order_ns / 1_000_000;
    let fold_ms = t.fold_ns / 1_000_000;
    let reloc_ms = t.reloc_ns / 1_000_000;
    let fixups_ms = t.fixups_ns / 1_000_000;
    let eh_ms = t.eh_sections_ns / 1_000_000;
    let write_ms = t.write_ns / 1_000_000;
    let uuid_ms = t.uuid_ns / 1_000_000;
    let sign_ms = t.sign_ns / 1_000_000;
    let io_ms = io_ns / 1_000_000;
    let _ = write!(
        out,
        "link phases: assemble={assemble_ms}ms eh_room={eh_room_ms}ms order={order_ms}ms fold={fold_ms}ms reloc={reloc_ms}ms fixups={fixups_ms}ms eh={eh_ms}ms write={write_ms}ms uuid={uuid_ms}ms sign={sign_ms}ms io={io_ms}ms"
    );
}

const SLOW_STAGE_NS: u64 = 2_000_000_000;

/// Prints the concise one-line summary to `out`, detailed metrics to `err` when `--stats` is set,
/// and a single concise stderr phase line whenever `!stats` and any stage exceeded 2 seconds.
#[expect(clippy::too_many_arguments, reason = "build summary renderer takes summary, top stats, wall time, streams, and scratch frame")]
fn print_summary(
    cx: &Cx,
    summary: &ExportSummary<'_>,
    top_stats: Option<&CompileTopStats>,
    wall_ns: u64,
    stats: bool,
    export_alias: bool,
    out: &Out,
    err: &Out,
    frame: &Frame,
) -> Result<(), CliError> {
    let wall_ms = wall_ns / 1_000_000;
    let erased = Erased::new(frame);
    let alloc = erased.handle();
    let past = if export_alias { "exported" } else { "built" };
    let noun = if export_alias { "export" } else { "build" };
    let mut summary_line = crate::guarded::format_scratch(
        alloc,
        format_args!(
            "{past} {} ({} bytes, {} functions",
            summary.output, summary.exported.len, summary.exported.functions
        ),
    );
    with alloc = alloc {
        if summary.stubs > 0 {
            format_into(&mut summary_line.0, format_args!(", {} stubs", summary.stubs));
        }
        format_into(&mut summary_line.0, format_args!(", {} data", summary.data_count));
        if summary.tls_count > 0 {
            format_into(&mut summary_line.0, format_args!(", {} tls", summary.tls_count));
        }
        if let DeltaLinkReport::Patched { patched_fns, total_fns, touched_pages } = summary.delta_report {
            format_into(
                &mut summary_line.0,
                format_args!(", patched {patched_fns}/{total_fns} functions, {touched_pages} pages re-signed"),
            );
        }
        format_into(&mut summary_line.0, format_args!(", {wall_ms} ms)"));
    }
    out.line(cx, format_args!("{}", summary_line.0.as_str()))?;
    if stats {
        let mut report = String::new_in(erased.handle());
        let _ = summary.exported.report(&mut report);
        for line in report.as_str().lines() {
            err.line(cx, format_args!("{noun}: {line}"))?;
        }
        if let Some((made, cached, unkeyed)) = summary.release_walk {
            err.line(cx, format_args!("release walk: captured={made} cached={cached} unkeyed={unkeyed}"))?;
        }
        err.line(
            cx,
            format_args!(
                "{noun} stats: functions={} folded={} stubs={} data={} tls={} compiled={} cached={} edge_hits={} unkeyed={} lto={} inlined={} hot={} bytes={} wall={}ms",
                summary.exported.functions,
                summary.exported.folded,
                summary.stubs,
                summary.data_count,
                summary.tls_count,
                summary.compiled,
                summary.cached,
                summary.edge_cache_hits,
                summary.unkeyed,
                summary.lto_bodies,
                summary.lto_inlined,
                summary.lto_hot,
                summary.exported.len,
                wall_ms
            ),
        )?;
        let peak_rss_bytes = (!cx.is_simulated())
            .then(blaze_core::own_footprint)
            .flatten()
            .map(|(_, most)| most);
        let mut phase_line = String::new_in(erased.handle());
        format_build_phases_line(&mut phase_line, summary.phase_times, wall_ns, peak_rss_bytes);
        err.line(cx, format_args!("{}", phase_line.as_str()))?;
        let mut lto_line = String::new_in(erased.handle());
        format_lto_phases_line(&mut lto_line, summary.phase_times.lto_times);
        err.line(cx, format_args!("{}", lto_line.as_str()))?;
        let mut link_line = String::new_in(erased.handle());
        format_link_phases_line(
            &mut link_line,
            summary.phase_times.assemble_ns,
            summary.phase_times.link_times,
            summary.phase_times.io_ns,
        );
        err.line(cx, format_args!("{}", link_line.as_str()))?;
        match summary.delta_report {
            DeltaLinkReport::NotApplicable => {}
            DeltaLinkReport::Patched { patched_fns, total_fns, touched_pages } => {
                err.line(
                    cx,
                    format_args!("link delta: patched {patched_fns}/{total_fns} functions, {touched_pages} pages re-signed"),
                )?;
            }
            DeltaLinkReport::FullLink { reason } => {
                err.line(cx, format_args!("link delta: full-link ({reason})"))?;
            }
        }
        let sf = summary.shared_front_stats;
        let checked = &summary.completeness;
        if checked.target_bodies_total != 0 {
            err.line_with(cx, |out| out
                .str("build target completeness: eager_target_bodies_skipped=").int(summary.eager_target_bodies_skipped)
                .str(" target_bodies_total=").int(checked.target_bodies_total)
                .str(" lane_b_claimed_and_typed=").int(checked.claimed_and_typed)
                .str(" lane_b_reused_from_lane_a=").int(checked.reused)
                .str(" lane_b_timed_out=").int(checked.timed_out)
                .str(" lane_b_errors=").int(checked.errors)
            )?;
        }
        if sf.head_hits
            + sf.head_misses
            + sf.pure_const_hits
            + sf.pure_const_misses
            + sf.typed_hits
            + sf.typed_misses
            + sf.poly_usage_hits
            + sf.poly_usage_misses
            + sf.poly_generic_calls
            > 0
        {
            err.line(
                cx,
                format_args!(
                    "build shared-front: heads={}/{} (puts={}) const_bits={}/{} pure_consts={}/{} pure_statics={}/{} members={}/{} typed={}/{} (puts={}) poly_usage={}/{} (puts={}) poly_canon={}/{}",
                    sf.head_hits,
                    sf.head_hits + sf.head_misses,
                    sf.head_puts,
                    sf.const_bit_hits,
                    sf.const_bit_hits + sf.const_bit_misses,
                    sf.pure_const_hits,
                    sf.pure_const_hits + sf.pure_const_misses,
                    sf.pure_static_hits,
                    sf.pure_static_hits + sf.pure_static_misses,
                    sf.member_index_hits,
                    sf.member_index_hits + sf.member_index_misses,
                    sf.typed_hits,
                    sf.typed_hits + sf.typed_misses,
                    sf.typed_puts,
                    sf.poly_usage_hits,
                    sf.poly_usage_hits + sf.poly_usage_misses,
                    sf.poly_usage_puts,
                    sf.poly_canonicalized_calls,
                    sf.poly_generic_calls,
                ),
            )?;
        }
        let us = summary.unified_stats;
        if us.unified_hits + us.legacy_fallback > 0 {
            err.line(
                cx,
                format_args!(
                    "build unified-ir: hits={} legacy_fallback={}",
                    us.unified_hits, us.legacy_fallback
                ),
            )?;
        }
        if let Some(top) = top_stats
            && !top.is_empty()
        {
            let mut tables = String::new_in(erased.handle());
            format_top_fn_tables(&mut tables, top);
            for line in tables.as_str().lines() {
                err.line(cx, format_args!("{line}"))?;
            }
        }
    } else {
        let pt = summary.phase_times;
        if pt.front_ns >= SLOW_STAGE_NS
            || pt.walk_ns >= SLOW_STAGE_NS
            || pt.lto_ns >= SLOW_STAGE_NS
            || pt.assemble_ns >= SLOW_STAGE_NS
            || pt.link_ns >= SLOW_STAGE_NS
            || pt.io_ns >= SLOW_STAGE_NS
        {
            err.line(
                cx,
                format_args!(
                    "build phases: front={}ms walk={}ms (verify={}ms) lto={}ms assemble={}ms link={}ms io={}ms; see {}",
                    pt.front_ns / 1_000_000,
                    pt.walk_ns / 1_000_000,
                    pt.verify_ns / 1_000_000,
                    pt.lto_ns / 1_000_000,
                    pt.assemble_ns / 1_000_000,
                    pt.link_ns / 1_000_000,
                    pt.io_ns / 1_000_000,
                    blaze_paths::checkout::START,
                ),
            )?;
        }
    }
    Ok(())
}
