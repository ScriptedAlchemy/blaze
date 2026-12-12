//! The command's proc-macro runner: the ONE path a function-like, attribute or derive proc
//! macro is expanded by, wherever its call is written (an item, a body): blaze-proc-macro's
//! hook, `ProcMacros::run`, which keys the call by the module's digest, the exported
//! macro, the calling edition and the call's input tokens (`record::base_key`, rule 21), finds
//! its record or runs the native shared-library module under `Limits::STANDARD` (rules 9, 10)
//! and keeps the answer (rule 51).
//!
//! Why it is here (pm-small, 2026-11-16 20:05, port27/tempo-deps/pm-6.out): `blaze check`
//! never registered a macro crate with the hook, so the names job's `JobTexts` answered
//! `SourceTexts::proc_macro_key` with the trait's default `None`, the macro crate's items
//! record held no runner key, and a body call of `mac::same!` was lowered through
//! `blaze_scope::resolve::definition_of`'s `MacroBody::Proc` arm with `runner: None`: the
//! finding "its source makes no definition: NoDefinition { shape: FnLike, name: \"same\" }".
//! And the body check's `Store::sources` was never set, so even with a key every body proc
//! macro was refused.
//!
//! A macro crate's key is its ADMITTED MODULE's (`hook::crate_key` of the selection's module
//! key): the `MacroModule` task's record, as the engine admitted it, holds the exact
//! `NativeSelection` the compiler sealed, and the runner reads that record and no other source.
//! The runner never recomputes a module identity, never looks a module up in the catalog a
//! second time and never falls back to an older record (rule 3): a crate whose `MacroModule`
//! record is not admitted, or does not decode to a proc macro's selection, gets no key here,
//! each of its calls is refused by the hook, and the `MacroModule` task's own failure names the
//! crate (rule 19), never `NoDefinition`.
//!
//! A call is routed by the calling crate's index in the names world, and the macro reads that
//! crate's own environment (`CrateEnv`, per unit: a package's lib and bin are two callers),
//! through proc_env.rs (macro-env-per-unit).
//!
//! Made once a command on the main thread, by the first `CrateScope` task after the names
//! world ([`make`], held in `Names`), and lent read-only to the pool's names and body jobs. A
//! macro crate whose module is admitted after the runner was made (the engine may admit a
//! `MacroModule` after another crate began expanding) is published to its reserved slot by
//! [`ProcRunner::publish`], from that record alone.
//! The calling crate's package (what the macro is shown) is where the names world placed it
//! (proc_callers.rs): a checkout folder, or a fetched package's record read in place.

use blaze_expand::{Edition, HostAsk, HostError, HostWhy, MacroDefinition, ProcCall, Produced};
use blaze_drive::{Input, Name};
use crate::CliError;
use blaze_id::CrateItemKey;
use blaze_own::Alloc;
use blaze_build_script::{
    module_record::{NATIVE_SELECTION_BYTES, NativeSelection},
    safety::TargetKind,
};

/// A module payload belongs to its admitted engine result. Only a proc macro may carry
/// a trailing canonical dependency-probe tag. Callers also require the expected unit kind.
pub(crate) fn decode_selection(
    payload: &[u8],
    out: blaze_ids::ContentId,
) -> Option<Selection> {
    let (claim, suffix) = payload.split_at_checked(NATIVE_SELECTION_BYTES)?;
    let selected = NativeSelection::decode(claim)?;
    if crate::script_modules::selected_out(selected) != out {
        return None;
    }
    let probes = if suffix.is_empty() {
        None
    } else {
        if selected.kind() != TargetKind::ProcMacro || suffix.iter().any(u8::is_ascii_uppercase) {
            return None;
        }
        Some(crate::native_module_compile::Hex64::from_hex_bytes(suffix)?)
    };
    Some((selected, probes))
}

/// What the command gives [`make`]: the macro crates' place (the home holding the module store,
/// the checkout, the members' folders and their `MacroFiles` rows). The lock and the members'
/// rows are the `MacroModule` task's own inputs (engine_scripts.rs `Proc`), which is what
/// compiles a module; the runner reads only what that task admitted ([`ModuleInputs`]).
pub(crate) struct MacroSide<'s, 'p, 'r> {
    pub lock: &'s crate::fetch::Lockfile<'s>,
    pub place: crate::macros::Place<'p, 'r>,
    /// Shared lazy command-level probe/pin handle so proc-macro module lookup matches
    /// `macros::list` and `native_module_compile` when a proc-macro has dependency build scripts.
    pub probes: crate::scripts::CommandProbes<'s>,
    /// The process's heap, handed from `main` (`FetchEnv::heap`): the runtime's.
    pub heap: &'static blaze_own::Heap,
}

pub(crate) type Selection = (NativeSelection, Option<crate::native_module_compile::Hex64>);

/// Only a pending or failed row may have no selection. A settled input must
/// name a complete record for the very same task, output and executable.
pub(crate) type ModuleInputs<'m> = dyn FnMut(Name) -> Result<Option<Selection>, CliError> + 'm;

pub(crate) fn read_selection(cx: &bstd::cx::Cx, store: &mut dyn crate::store::Store<'_>, input: Input) -> Result<Selection, CliError> {
    let held = store.get(cx, input.at)?.ok_or(CliError::Input { name: input.name, why: crate::work::InputWhy::Absent })?;
    from_record(input, held.bytes)
}

pub(crate) fn from_record(input: Input, bytes: &[u8]) -> Result<Selection, CliError> {
    let view = match blaze_drive::record::open(bytes) {
        Ok(blaze_drive::record::Stored::Whole(view)) => view,
        Ok(blaze_drive::record::Stored::Shape(_)) => return Err(CliError::Input { name: input.name, why: crate::work::InputWhy::Shape }),
        Err(error) => return Err(CliError::Input { name: input.name, why: crate::work::InputWhy::Malformed(error) }),
    };
    if view.name != input.name || view.out != input.out || input.name.kind != blaze_drive::Kind::MacroModule {
        return Err(CliError::Text { what: "the admitted native module record names a different task or output" });
    }
    decode_selection(view.payload, input.out).ok_or(CliError::Text { what: "the admitted native module selection does not match its output" })
}

/// Why the runner could not be made: names what and where (rule 19).
#[derive(Debug)]
pub(crate) enum MakeError {
    /// The binary was built without the `sandbox` feature: no proc macro can run.
    NoSandbox,
    /// No home: the module store is under it.
    NoHome,
    /// The module store's folder could not be opened (its expansion records).
    Store(std::string::String),
    /// The native proc-macro runtime could not be made.
    Runtime(std::string::String),
    /// A macro crate whose admitted module record could not be read from the store.
    Record { krate: std::string::String, why: std::string::String },
    /// A macro crate's admitted `MacroModule` record is not the selection it claims: its payload
    /// does not decode, names another output or kind, or carries a probe tag its unit's
    /// dependency build scripts do not call for. The crate gets no key (rule 3): never a module
    /// read under another claim.
    Selection { krate: std::string::String, why: &'static str },
    /// A macro crate whose module the engine admitted could not be opened by its selection
    /// (blaze-proc-macro `module::read_selected`).
    Module { krate: std::string::String, why: std::string::String },
    /// The command's derived-fact pin setting for dependency build scripts could not be opened.
    Probes(crate::scripts::ProbeSetupError),
    /// The lazy caller pack opener could not reserve room on the command heap.
    Trees(&'static str),
}

impl core::fmt::Display for MakeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MakeError::NoSandbox => f.write_str("this blaze was built without the proc-macro sandbox (feature `sandbox`), so no proc macro can run"),
            MakeError::NoHome => f.write_str("no home: the proc-macro module store is under it, and HOME is not set"),
            MakeError::Store(why) => write!(f, "the proc-macro module store: {why}"),
            MakeError::Runtime(why) => write!(f, "the native proc-macro runtime: {why}"),
            MakeError::Record { krate, why } => write!(f, "the proc-macro module record of {krate} could not be read: {why}"),
            MakeError::Selection { krate, why } => write!(f, "the proc-macro module record of {krate} is not a proc macro's admitted selection: {why}"),
            MakeError::Module { krate, why } => write!(f, "the proc-macro module of {krate} could not be read: {why}"),
            MakeError::Probes(why) => write!(f, "{why}"),
            MakeError::Trees(why) => write!(f, "the proc-macro runner's lazy pack table: {why}"),
        }
    }
}

/// Where [`ProcRunner::keep`] writes: the store [`make`] opens under the home.
pub(crate) const ANSWERS_STORE: &str = "<home>/.blaze/proc-macro/expansions";

/// The expansion records' folder beneath scripts.rs `STORE_UNDER_HOME` ([`make`] joins it; the
/// layout's row, layout.rs, is this joined, a test holds [`ANSWERS_STORE`] to it).
#[cfg_attr(not(any(test, feature = "sandbox")), expect(dead_code, reason = "only the sandboxed `make` opens the expansions; layout.rs's test reads it"))]
pub(crate) const EXPANSIONS: &str = "proc-macro/expansions";

/// The answers this command's proc-macro calls made could not be written to their store
/// ([`ProcRunner::keep`]): names the store and the record that refused (rule 19). The command
/// fails with it, never quietly leaving the next command to run the calls again (rule 3).
#[derive(Debug)]
pub(crate) struct KeepError {
    pub error: blaze_proc_macro::record::RecordError,
}

impl core::fmt::Display for KeepError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "the proc-macro answers of this command could not be written to their store ({ANSWERS_STORE}): {}", self.error)
    }
}

#[cfg(feature = "sandbox")]
pub(crate) use with_sandbox::{ProcRunner, make};
#[cfg(all(test, feature = "sandbox"))]
pub(crate) use with_sandbox::TestProcEnv;
#[cfg(not(feature = "sandbox"))]
pub(crate) use without_sandbox::{ProcRunner, make};

#[cfg(feature = "sandbox")]
mod with_sandbox {
    use super::*;

    use std::alloc::Global;
    use std::sync::Arc;

    use blaze_proc_macro::hook::{MacroSlot, ProcMacros, RunRefused};
    use blaze_proc_macro::module::ModuleError;
    use blaze_proc_macro::sandbox::Package;
    use blaze_world::crate_list::{CrateGraph, CrateList};
    use blaze_world::procs::files::{PackageAt, sandbox_files};

    /// Typed error when constructing a calling crate's sandbox package lazily.
    #[derive(Clone, Copy)]
    struct CallerError(&'static str);

    /// Shared sandbox package handle for one calling crate.
    struct CallerPkg(Arc<Package>);

    /// Per-crate lazy sandbox package table: constructs each calling crate's `Package` (files +
    /// `CrateEnv`) on first proc-macro invocation in that crate, instead of eagerly building all
    /// 1,200+ crates up front in `proc_runner::make`.
    struct LazyCallers {
        slots: &'static [bstd::sync::PublishOnce<Result<CallerPkg, CallerError>>],
        list: CrateList<'static>,
        placed: &'static [(blaze_manifest::lock::LockId, blaze_world::Place<'static>)],
        package_of: &'static [Option<blaze_manifest::lock::LockId>],
        checkout: &'static str,
        heap: &'static blaze_own::Heap,
    }

    impl LazyCallers {
        fn new(
            list: CrateList<'static>,
            names: &crate::names::NamesWorld<'_>,
            checkout: &str,
            heap: &'static blaze_own::Heap,
        ) -> Result<LazyCallers, MakeError> {
            let g = heap.alloc();
            let mut slots: blaze_own::AVec<'static, bstd::sync::PublishOnce<Result<CallerPkg, CallerError>>> = blaze_own::AVec::new_in(g);
            if slots.try_reserve_exact(list.len()).is_err() {
                return Err(MakeError::Trees("the heap refused room for the proc-macro callers table"));
            }
            slots.extend((0..list.len()).map(|_| bstd::sync::PublishOnce::new()));
            let graph = names.graph();
            let world = names.world();
            let mut package_of: blaze_own::AVec<'static, Option<blaze_manifest::lock::LockId>> = blaze_own::AVec::new_in(g);
            if package_of.try_reserve_exact(world.crates.len()).is_err() {
                return Err(MakeError::Trees("the heap refused room for the proc-macro caller packages"));
            }
            package_of.extend(world.crates.iter().map(|krate| match krate.origin {
                blaze_world::Origin::Unit(unit) => graph.units.get(unit.index()).map(|u| u.package),
                blaze_world::Origin::Toolchain(_) => None,
            }));
            let checkout: &'static str = &*blaze_own::Box::leak_static(blaze_own::AString::from_str_in(checkout, g).into_boxed_str());
            Ok(LazyCallers { slots: slots.leak_static(), list, placed: names.placed(), package_of: package_of.leak_static(), checkout, heap })
        }

        fn keep_err(&self, words: &str) -> CallerError {
            CallerError(&*blaze_own::Box::leak_static(blaze_own::AString::from_str_in(words, self.heap.alloc()).into_boxed_str()))
        }

        fn of(&self, cx: &bstd::cx::Cx, packs: crate::job_texts::Packs<'_>, krate: usize) -> Result<&CallerPkg, CallerError> {
            let Some(slot) = self.slots.get(krate) else {
                let mut msg = blaze_own::AString::new_in(self.heap.alloc());
                let _ = core::fmt::Write::write_fmt(&mut msg, format_args!("the calling crate (index {krate} of the names world) was given no package, so no proc macro runs for it (proc_env.rs)"));
                return Err(CallerError(&*blaze_own::Box::leak_static(msg.into_boxed_str())));
            };
            let got = match slot.get() {
                Some(got) => got,
                None => {
                    let built = self.build(cx, packs, krate);
                    let _ = slot.set(built);
                    slot.get().expect("just set")
                }
            };
            got.as_ref().map_err(|err| *err)
        }

        fn build(&self, cx: &bstd::cx::Cx, packs: crate::job_texts::Packs<'_>, krate: usize) -> Result<CallerPkg, CallerError> {
            let pkg = self.list.package(krate);
            let kname = CrateGraph::name(&self.list, krate);
            let frame = bstd::mem::Frame::with_reserve(1 << 20, bstd::mem::Tag::Other)
                .map_err(|_| self.keep_err("could not reserve scratch frame for proc-macro caller setup"))?;
            let fail = |args: core::fmt::Arguments<'_>| -> CallerError {
                let words = bstd::mem::format_in!(&frame, "{pkg} (crate {kname}): {args}");
                self.keep_err(words.as_str())
            };
            let files = if CrateGraph::toolchain(&self.list, krate) {
                sandbox_files(PackageAt::Toolchain).map_err(|e| fail(format_args!("{e}")))?
            } else if let Some(place) = self.package_of.get(krate).copied().flatten().and_then(|pkg_id| crate::proc_callers::placed_of(self.placed, pkg_id)) {
                crate::proc_callers::shown(place, self.checkout, self.heap.shared()).map_err(|e| fail(format_args!("{e}")))?
            } else if self.list.member(krate) {
                let dir = self.list.shown_from(krate).strip_prefix("/0/").unwrap_or("").trim_end_matches('/');
                crate::proc_callers::shown(blaze_world::Place::Checkout { dir }, self.checkout, self.heap.shared())
                    .map_err(|e| fail(format_args!("{e}")))?
            } else if let Some(rest) = self.list.shown_from(krate).strip_prefix("/0/") {
                let dir = rest.trim_end_matches('/');
                crate::proc_callers::shown(blaze_world::Place::Path { dir }, self.checkout, self.heap.shared())
                    .map_err(|e| fail(format_args!("{e}")))?
            } else {
                let shown_from = self.list.shown_from(krate);
                let rest = shown_from.strip_prefix('/').ok_or_else(|| fail(format_args!("invalid shown_from `{shown_from}`")))?;
                let (tree_str, dir_rest) = rest.split_once('/').ok_or_else(|| fail(format_args!("invalid shown_from `{shown_from}`")))?;
                let tree: usize = tree_str.parse().map_err(|_| fail(format_args!("invalid tree index in `{shown_from}`")))?;
                let dir = dir_rest.trim_end_matches('/');
                let view = match packs {
                    crate::job_texts::Packs::SyncLazy(lazy, fs) => lazy.tree(cx, fs, &frame, tree)
                        .ok_or_else(|| match lazy.refused() {
                            Some(why) => fail(format_args!("{why}")),
                            None => fail(format_args!("tree {tree} is not in the crate list")),
                        })?,
                    crate::job_texts::Packs::Shared(shared) => shared.tree(cx, &frame, tree)
                        .ok_or_else(|| match shared.refused() {
                            Some(why) => fail(format_args!("{why}")),
                            None => fail(format_args!("tree {tree} is not in the crate list")),
                        })?,
                    crate::job_texts::Packs::Open(_) | crate::job_texts::Packs::OnFirstRead(_) => {
                        return Err(fail(format_args!("the names world never placed its package, so a proc macro called in it cannot be shown its files")));
                    }
                };
                crate::proc_callers::shown(blaze_world::Place::Pack { view, dir }, self.checkout, self.heap.shared())
                    .map_err(|e| fail(format_args!("{e}")))?
            };
            let erased = blaze_own::Erased::new(&frame);
            let env = blaze_scope::crate_env::CrateEnv::of(self.list.env_facts(krate), erased.handle())
                .map_err(|e| fail(format_args!("{e}")))?;
            let package = crate::proc_env::unit_package(&env, files).map_err(|error| match error {
                crate::proc_env::UnitPackageError::Env(why) => fail(format_args!("the variables a proc macro called in it is shown: {why}")),
                crate::proc_env::UnitPackageError::Seen(why) => fail(format_args!("{why}")),
            })?;
            Ok(CallerPkg(Arc::new(package)))
        }
    }

    /// One proc-macro crate of the names world: where its module is published and what admits it.
    struct MacroCrate {
        /// The crate's index in the names world.
        at: usize,
        /// The slot its module is published to, reserved before any worker runs.
        slot: MacroSlot,
        /// Its `Kind::MacroModule` task: the record that admits its module.
        module: Name,
        /// The package's name and version, as the lock writes them: what the admitted module's
        /// record must name (a record of another package is refused). Held on the command's heap:
        /// the world's own text lives only as long as the names world's frame.
        package: blaze_own::String<blaze_own::SharedAlloc<'static>>,
        version: blaze_own::String<blaze_own::SharedAlloc<'static>>,
        /// Whether the crate's unit runs dependency build scripts (the planner's classifier,
        /// engine_scripts.rs `plan_dep_probe_tags`): its record must carry a dependency-probe
        /// tag exactly when this is set. Decided once here, from the unit graph the runner is
        /// made with; the runner keeps the answer, never the graph.
        needs_probes: bool,
    }

    /// The runner: see the module's doc.
    pub(crate) struct ProcRunner<'r> {
        procs: ProcMacros<'r>,
        /// Each proc-macro crate of the world, sorted by its world index.
        crates: std::vec::Vec<MacroCrate, Global>,
        /// The module store's root (`<home>/.blaze`): where an admitted module is opened.
        modules: std::path::PathBuf,
        /// The process's heap: an admitted module's record is read in it.
        heap: &'static blaze_own::Heap,
        /// The one refusal of a macro crate whose slot is reserved and not yet published: its
        /// module is not admitted, so there is nothing to run (rule 3, never `Ok(None)`).
        unpublished: ModuleError,
        /// Each crate's package as the macro is shown it, constructed lazily by world index.
        callers: LazyCallers,
    }

    /// What a macro crate's admitted `MacroModule` record must be, checked by the one rule
    /// [`make`] registers by and [`ProcRunner::publish`] re-reads by: the record's selection is
    /// a proc macro's, it is the output the engine admitted, and it carries a dependency-probe
    /// tag exactly when the crate's own unit needs one (the planner's classifier,
    /// engine_scripts.rs `plan_dep_probe_tags`: one tag a plan). A record that is not admitted,
    /// or is not this, is refused by name (rule 3): never a module read under another claim.
    fn admitted(krate: &MacroCrate, (selected, probes): Selection) -> Result<NativeSelection, MakeError> {
        let name = || format!("{} {}", krate.package.as_str(), krate.version.as_str());
        // The kind is the record's own claim, checked here and not only where a probe tag
        // forces it: a build script's selection never runs a proc macro.
        if selected.kind() != TargetKind::ProcMacro {
            return Err(MakeError::Selection { krate: name(), why: "its `MacroModule` record's selection is not a proc macro's" });
        }
        if krate.needs_probes != probes.is_some() {
            return Err(MakeError::Selection {
                krate: name(),
                why: if krate.needs_probes {
                    "its unit runs dependency build scripts, and its record carries no dependency-probe tag"
                } else {
                    "its unit runs no dependency build script, and its record carries a dependency-probe tag"
                },
            });
        }
        Ok(selected)
    }

    /// Opens `selected`'s module (blaze-proc-macro `module::read_selected`: the exact
    /// receipt-bearing module, no catalog search) and holds it to the crate it admits: the
    /// record must name `krate`'s package and version, as the lock writes them. A record of
    /// another package under this selection is refused (rule 3).
    fn open(modules: &std::path::Path, heap: &'static blaze_own::Heap, krate: &MacroCrate, selected: NativeSelection) -> Result<blaze_proc_macro::module::ModuleRecord, MakeError> {
        let name = || format!("{} {}", krate.package.as_str(), krate.version.as_str());
        let module = blaze_proc_macro::module::read_selected(modules, selected, heap.alloc())
            .map_err(|error| MakeError::Module { krate: name(), why: error.to_string() })?;
        if module.name != krate.package.as_str() || module.version != krate.version.as_str() {
            return Err(MakeError::Selection { krate: name(), why: "the module its selection opens is another package's" });
        }
        Ok(module)
    }

    impl<'r> ProcRunner<'r> {
        /// The proc-macro crate at world index `krate`.
        fn crate_at(&self, krate: usize) -> Option<&MacroCrate> {
            let at = self.crates.binary_search_by_key(&krate, |krate| krate.at).ok()?;
            self.crates.get(at)
        }

        /// The slot reserved for the proc-macro crate at world index `krate`.
        fn slot_of(&self, krate: usize) -> Option<MacroSlot> {
            self.crate_at(krate).map(|krate| krate.slot)
        }

        /// The runner key of the proc-macro crate at world index `krate`: what its items record
        /// holds and its definitions carry. `None`: no proc-macro crate at that index, or one
        /// whose admitted module is not published yet (the `MacroModule` task names it).
        pub(crate) fn key_of(&self, krate: usize) -> Option<CrateItemKey> {
            self.procs.key_at(self.slot_of(krate)?)
        }

        /// Publishes to `krate`'s reserved slot the module its `MacroModule` record admits now:
        /// the late call, for a macro crate whose module the engine admitted after the runner
        /// was made (the engine may admit a `MacroModule` after another crate began expanding).
        /// The record is read and checked by the one rule [`make`] registers by
        /// ([`admitted`]). A slot already bound to the same selection is left as it is; one
        /// bound to another selection is refused, as is a crate with no slot, a record that is
        /// not admitted or not a proc macro's selection, or a module the selection cannot open
        /// (rule 3: never a module under another claim).
        pub(crate) fn publish(&self, krate: usize, name: Name, selection: Selection) -> Result<(), MakeError> {
            let Some(krate) = self.crate_at(krate) else {
                return Err(MakeError::Selection { krate: format!("crate {krate}"), why: "no proc-macro crate of the names world is at that index" });
            };
            if krate.module != name {
                return Err(MakeError::Selection { krate: krate.package.as_str().into(), why: "the record belongs to another macro task" });
            }
            let selected = admitted(krate, selection)?;
            // A slot bound already is held to the record read now: the same selection leaves it,
            // another is refused. Only an unbound slot opens the module.
            if let Some(bound) = self.procs.selection_at(krate.slot) {
                return if bound == selected {
                    Ok(())
                } else {
                    Err(MakeError::Selection { krate: format!("{} {}", krate.package.as_str(), krate.version.as_str()), why: "its slot is bound to another selection" })
                };
            }
            let module = open(&self.modules, self.heap, krate, selected)?;
            self.procs.publish_selected(krate.slot, module).map_err(|error| MakeError::Module { krate: format!("{} {}", krate.package.as_str(), krate.version.as_str()), why: error.to_string() })
        }

        /// The macros the built module of the proc-macro crate at world index `krate` declares to
        /// the host:
        /// - `Ok(Some(exports))` when its admitted module is published (including an empty slice
        ///   when the module exports zero macros),
        /// - `Ok(None)` when `krate` is not a registered proc-macro crate,
        /// - `Err(error)` when `krate` is registered but its module is not admitted or could not
        ///   be opened (never silently collapsed to `Ok(None)`, rule 3).
        pub(crate) fn exports_of(&self, krate: usize) -> Result<Option<&[blaze_proc_macro::module::Exported]>, &ModuleError> {
            let Some(slot) = self.slot_of(krate) else {
                return Ok(None);
            };
            match self.procs.key_at(slot) {
                Some(key) => self.procs.exports(key),
                None => Err(&self.unpublished),
            }
        }

        /// Package name of the proc-macro crate that defines `def` (for live status attribution).
        pub(crate) fn crate_name(&self, def: &MacroDefinition<'_>) -> Option<&str> {
            let blaze_expand::MacroKind::ProcMacro { krate, .. } = def.kind() else {
                return None;
            };
            self.crates.iter().find(|k| self.procs.key_at(k.slot) == Some(krate)).map(|krate| krate.package.as_str())
        }

        /// Runs the proc macro `def` on `call`, written in the crate at index `krate` of the
        /// names world, at `edition`: through `ProcMacros::run` alone, shown that crate's own
        /// package and variables (a lib's and a bin's of one package are two). A caller with no
        /// package here is refused (the macro is never shown another crate's). A run that
        /// stopped holds its error, naming what stopped it ([`RunRefused`]).
        pub(crate) fn run<'a>(
            &self,
            cx: &bstd::cx::Cx,
            packs: crate::job_texts::Packs<'_>,
            krate: usize,
            edition: Edition,
            def: &MacroDefinition<'_>,
            call: ProcCall<'_>,
            alloc: Alloc<'a>,
        ) -> Result<Produced<'a>, RunRefused> {
            let Ok(package) = self.callers.of(cx, packs, krate) else {
                return Err(RunRefused { host: HostError { ask: HostAsk::ProcMacro, why: HostWhy::Refused }, call: None });
            };
            self.procs.run_why(def, &call, edition, &package.0, alloc)
        }

        /// Why `def` cannot run, called in the crate at index `krate`, in words naming the
        /// macro's crate (blaze-proc-macro `ProcMacros::refusal_of`): a caller with no package
        /// here, or the module the store holds or lacks under the key asked. `None`: nothing
        /// about the module stops it.
        pub(crate) fn unusable(&self, cx: &bstd::cx::Cx, packs: crate::job_texts::Packs<'_>, krate: usize, def: &MacroDefinition<'_>) -> Option<std::string::String> {
            if let Err(CallerError(why)) = self.callers.of(cx, packs, krate) {
                return Some(why.into());
            }
            self.procs.refusal_of(def).map(|finding| finding.to_string())
        }

        /// The answers this command's calls ran, written to the answers store
        /// ([`super::ANSWERS_STORE`]) once every stage that expands (names, heads, bodies) is
        /// done: each crate whose calls ran something new has its results table written again,
        /// whole (blaze-proc-macro `ProcMacros::keep_all`), so the next command finds each call
        /// by its key and reads its answer instead of running the macro (rule 77). A crate with
        /// nothing new is not written. Before lane M14 nothing called it: every command expanded
        /// every proc macro again.
        pub(crate) fn keep(&self) -> Result<blaze_proc_macro::hook::KeptAll, super::KeepError> {
            self.procs.keep_all().map_err(|error| super::KeepError { error })
        }

        /// The command's macro-module loads so far: the profile's `macro modules` line.
        pub(crate) fn module_loads(&self) -> blaze_proc_macro::host::ModuleLoads {
            self.procs.module_loads()
        }
    }

    /// Owned test fixture backing [`ProcRunner`] instances for unit tests with zero `Box::leak`:
    /// owns the native proc-macro runtime and expansion record store on the test's stack and lends them
    /// to each [`ProcRunner<'r>`] created via [`Self::runner`].
    #[cfg(test)]
    pub(crate) struct TestProcEnv {
        runtime: blaze_proc_macro::host::Runtime,
        records: blaze_proc_macro::record::DirStore,
        heap: &'static blaze_own::Heap,
    }

    #[cfg(test)]
    impl TestProcEnv {
        pub(crate) fn new(heap: &'static blaze_own::Heap) -> Self {
            let runtime = blaze_proc_macro::host::Runtime::new(heap).expect("test native proc-macro runtime");
            let sim_io = bstd::io::Io::sim(1);
            let sim_root = sim_io.need_fs().expect("sim fs").root();
            let records = blaze_proc_macro::record::DirStore::expansions(sim_io.spawner(), sim_io.boot().ok(), &sim_root);
            Self { runtime, records, heap }
        }

        pub(crate) fn runner<'r>(
            &'r self,
            entries: std::vec::Vec<(usize, CrateItemKey, &str, Result<blaze_proc_macro::module::ModuleRecord, ModuleError>)>,
        ) -> ProcRunner<'r> {
            use blaze_world::crate_list::{HEADER_LEN, NONE, VERSION};

            static EMPTY_LIST_BYTES: [u8; HEADER_LEN] = {
                let mut buf = [0u8; HEADER_LEN];
                buf[0] = b'B';
                buf[1] = b'Z';
                buf[2] = b'C';
                buf[3] = b'L';
                let ver = VERSION.to_le_bytes();
                buf[4] = ver[0];
                buf[5] = ver[1];
                let none = NONE.to_le_bytes();
                let mut i = 0;
                while i < 5 {
                    let off = 20 + i * 4;
                    buf[off] = none[0];
                    buf[off + 1] = none[1];
                    buf[off + 2] = none[2];
                    buf[off + 3] = none[3];
                    i += 1;
                }
                buf
            };
            let list = CrateList::open(&EMPTY_LIST_BYTES).expect("valid empty BZCL header");
            let mut procs = ProcMacros::new(blaze_proc_macro::hook::ProcMacrosOpts {
                runtime: &self.runtime,
                store: &self.records,
                limits: blaze_proc_macro::host::Limits::STANDARD,
                comptime_patch: blaze_proc_macro::hook::ComptimePatch::On,
            });
            let mut crates = std::vec::Vec::new_in(Global);
            for (at, key, name, module) in entries {
                // A test hands a ready record: its slot is reserved and bound at once, as a
                // crate whose module the engine admitted before the runner was made.
                let slot = procs.add_crate(key, name, "0.1.0", module);
                crates.push(MacroCrate {
                    at,
                    slot,
                    module: Name::new(blaze_drive::Kind::MacroModule, key.0),
                    package: blaze_own::String::from_str_in(name, self.heap.shared()),
                    version: blaze_own::String::from_str_in("0.1.0", self.heap.shared()),
                    needs_probes: false,
                });
            }
            crates.sort_unstable_by_key(|krate| krate.at);
            let callers = LazyCallers {
                slots: &[],
                list,
                placed: &[],
                package_of: &[],
                checkout: "",
                heap: self.heap,
            };
            ProcRunner {
                procs,
                crates,
                modules: std::path::PathBuf::new(),
                heap: self.heap,
                unpublished: ModuleError::InvalidSelection { key: String::from("unpublished"), why: String::from("the crate's module is not admitted") },
                callers,
            }
        }
    }

    /// The runner for `names`' world: each proc-macro crate of a unit given a reserved slot,
    /// bound to the module its `MacroModule` record admits ([`admitted`]; one not admitted yet
    /// stays unbound until [`ProcRunner::publish`]), expansion records kept under
    /// `<home>/.blaze/proc-macro/expansions`, and each calling crate's sandbox package built
    /// lazily on first proc-macro call in that crate.
    pub(crate) fn make(cx: &bstd::cx::Cx, names: &crate::names::NamesWorld<'_>, list: CrateList<'static>, side: &MacroSide<'_, '_, '_>, inputs: &mut ModuleInputs<'_>) -> Result<&'static ProcRunner<'static>, MakeError> {
        let home = side.place.home.ok_or(MakeError::NoHome)?;
        let modules = std::path::Path::new(home).join(blaze_paths::home::ROOT);
        // The process's heap, handed from `main` through the side (D102, D120).
        let runtime = blaze_proc_macro::host::Runtime::new(side.heap).map_err(|e| MakeError::Runtime(e.to_string()))?;
        let runtime: &'static blaze_proc_macro::host::Runtime = std::boxed::Box::leak(std::boxed::Box::new_in(runtime, Global));
        let fs_root = side.probes.fs_root(cx).map_err(MakeError::Probes)?;
        let expansions_path = modules.join(super::EXPANSIONS);
        let expansions_str = expansions_path.to_str().ok_or_else(|| MakeError::Store("expansion store path is not UTF-8".into()))?;
        let records = blaze_proc_macro::record::DirStore::expansions_under(&fs_root, expansions_str)
            .map_err(|e| MakeError::Store(blaze_proc_macro::record::home_why_str(&e.why).into()))?;
        let records: &'static blaze_proc_macro::record::DirStore = std::boxed::Box::leak(std::boxed::Box::new_in(records, Global));
        // The comptime patch is on for every command: no environment variable turns it off
        // (rule 75). A flag that does would be read with the command's options and handed in
        // through `side`, the one place this runner is told its choices.
        let mut procs = ProcMacros::new(blaze_proc_macro::hook::ProcMacrosOpts {
            runtime,
            store: records,
            limits: blaze_proc_macro::host::Limits::STANDARD,
            comptime_patch: blaze_proc_macro::hook::ComptimePatch::On,
        });
        let world = names.world();
        let graph = names.graph();
        let mut crates = std::vec::Vec::new_in(Global);
        let callers = LazyCallers::new(list, names, side.place.checkout, side.heap)?;
        for (at, krate) in world.crates.iter().enumerate() {
            let blaze_world::Origin::Unit(unit) = krate.origin else { continue };
            if !krate.proc_macro {
                continue;
            }
            // A proc-macro crate with no `MacroModule` task in the crate list: nothing admits
            // its module, so it gets no slot (the list names no task to wait on).
            let Some(module) = crate::engine_names::macro_module_of(&list, at) else {
                continue;
            };
            let needs_probes = crate::native_module_compile::unit_has_dep_build_scripts(graph, unit, true, side.heap.shared())
                .map_err(MakeError::Probes)?;
            let slot = procs.reserve_macro();
            let krate = MacroCrate {
                at,
                slot,
                module,
                package: blaze_own::String::from_str_in(krate.package, side.heap.shared()),
                version: blaze_own::String::from_str_in(krate.version, side.heap.shared()),
                needs_probes,
            };
            // Not admitted yet: the crate's `MacroModule` task has not answered (or failed and
            // names itself); its slot stays unbound and each of its calls is refused.
            let Some(selection) = inputs(krate.module)
                .map_err(|why| MakeError::Record { krate: krate.package.as_str().into(), why: why.to_string() })? else {
                crates.push(krate);
                continue;
            };
            let selected = admitted(&krate, selection)?;
            let module = open(&modules, side.heap, &krate, selected)?;
            procs.publish_selected(slot, module).map_err(|error| MakeError::Module { krate: std::format!("{} {}", krate.package.as_str(), krate.version.as_str()), why: error.to_string() })?;
            crates.push(krate);
        }
        crates.sort_unstable_by_key(|krate| krate.at);
        let runner = ProcRunner {
            procs,
            crates,
            modules,
            heap: side.heap,
            unpublished: ModuleError::InvalidSelection { key: String::from("unpublished"), why: String::from("the crate's module is not admitted") },
            callers,
        };
        Ok(std::boxed::Box::leak(std::boxed::Box::new_in(runner, Global)))
    }

}

#[cfg(not(feature = "sandbox"))]
mod without_sandbox {
    use super::*;

    /// No sandbox in this binary: never made ([`make`] refuses), so it has no value.
    pub(crate) enum ProcRunner<'r> {
        #[expect(dead_code, reason = "uninhabited stand-in: the lifetime of the real runner")]
        Never(core::convert::Infallible, core::marker::PhantomData<&'r ()>),
    }

    impl ProcRunner<'_> {
        pub(crate) fn key_of(&self, _krate: usize) -> Option<CrateItemKey> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn exports_of(&self, _krate: usize) -> Result<Option<&[blaze_proc_macro::module::Exported]>, &blaze_proc_macro::module::ModuleError> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn crate_name(&self, _def: &MacroDefinition<'_>) -> Option<&str> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn publish(&self, _: usize, _: Name, _: Selection) -> Result<(), MakeError> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn run<'a>(&self, _: &bstd::cx::Cx, _: crate::job_texts::Packs<'_>, _: usize, _: Edition, _: &MacroDefinition<'_>, _: ProcCall<'_>, _: Alloc<'a>) -> Result<Produced<'a>, blaze_proc_macro::hook::RunRefused> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn unusable(&self, _: &bstd::cx::Cx, _: crate::job_texts::Packs<'_>, _: usize, _: &MacroDefinition<'_>) -> Option<std::string::String> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn keep(&self) -> Result<blaze_proc_macro::hook::KeptAll, super::KeepError> {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }

        pub(crate) fn module_loads(&self) -> blaze_proc_macro::host::ModuleLoads {
            match self {
                ProcRunner::Never(never, _) => match *never {},
            }
        }
    }

    pub(crate) fn make(_: &bstd::cx::Cx, _: &crate::names::NamesWorld<'_>, _: blaze_world::crate_list::CrateList<'static>, _: &MacroSide<'_, '_, '_>, _: &mut ModuleInputs<'_>) -> Result<&'static ProcRunner<'static>, MakeError> {
        Err(MakeError::NoSandbox)
    }
}
