//! A build script's compiled native host binary (`script.bin`), resolved and self-compiled on
//! miss by a `MacroModule` task (decision D115 (c); ONE mechanism with proc-macro modules in
//! `macros.rs`, rule 30).
//!
//! - **Hit**: returns a record whose `out` is the module's `bin-sha256` and whose payload is empty.
//! - **Miss**: self-compiles the `build.rs` crate and its build-dep closure directly to a signed
//!   native host executable (`script.bin`) via `blaze-ladder -> blaze-emit -> blaze-export`
//!   (`native_module_compile::compile_build_script`, zero `rustc`), atomically publishes the
//!   content-addressed record to `<home>/.blaze/build-script/modules/<key>`, and returns
//!   `Did::Done` immediately so wave 1 `Script` tasks execute it in the same command.
//! - **Unsupported native requirement**: fails with a clear, typed error naming the crate,
//!   version, features, and cause (rules 1 & 3: no fallback to `rustc`).
//!
//! The fork's exact `Selected` proof and checkout-input rows are retained: the proof is the
//! lookup output, and the sweep rows make checkout reads part of the task key.

use blaze_build_script::module_record::{CheckoutRead, Digest, Executable, Selected, checkout_owner};
use blaze_build_script::producer_outputs::Binding;
use blaze_drive::{Kind, Name, Task, TaskFailure, Why};
use blaze_ids::ContentId;
use blaze_keyed::proof::{Snapshot, scope};
use blaze_keyed::tracked::{CoarseDigest, KeyProof, MacroGrain, Tracked};
use bstd::cx::Cx;

use crate::CliError;
use crate::work::{Did, Made, held_str};

/// Build-script module lookup is native-only in this merge slice; the retired Wasm64 path is
/// removed by the scripts worker. Keep this alias so identity helpers retain explicit placement.
pub(crate) use crate::scripts::RanAs;
use crate::sweep::{LeafKind, Plant, Rows, Stamps};

// "4": build scripts include optional `files <sha256>` (path packages) AND optional `deps <sha256>`
// (transitive build-dependencies, rule 21) so editing `build.rs` or any build-dependency
// invalidates the module lookup and distinct packages never collide.
// "5": the subject is the graph's alone (placement, package, version, features): the `files` and
// `deps` digests are of checkout content the graph's key does not cover, so a subject holding
// them put that content into the crate list sealed under the graph's key (two values under one
// key, rule 21). The content keys the lookup's SOURCE instead ([`part_source`]).
const SUBJECT_DOMAIN: &str = "blaze-cli build-script module subject 6";
// "7": the source holds the lock closure's files digest beside the graph's source and the
// subject (the content the subject held before subject 5).
// "8": preserve exact selected-record proofs for bootstrap WASI and self-compiled Wasm64.
// "8": combines v7's lock-closure files digest with direct native host binaries (`script.bin`,
// `blaze build-script module native 1`), invalidating pre-native and pre-v7 cached `MacroModule`
// task records (Rule 21).
const SOURCE_DOMAIN: &str = "blaze-cli build-script module source 8";
// "4": the output is the complete selected-record proof consumed by `scripts.rs`.
const OUT_DOMAIN: &str = "blaze-cli build-script module out 4";

/// The rule a lookup's failure names.
pub(crate) const RULE: &str = "script_modules.rs";

/// What a build script's module is named by: the run's placement (D112/D175: a native host
/// binary), the script unit's package, version and features (sorted and without repeats,
/// as the graph holds them), each field length-prefixed. Only what the graph's key covers: the
/// subject is in the crate list (blaze-world crate_list.rs, a module row), sealed with the
/// graph's record, so a fact of the checkout's files here would be two values under one key
/// (rule 21). The files the module is compiled from key its lookup's source ([`part_source`]).
/// A lock source's unique identity, serialised for hashing (names.rs module subject, units.rs
/// closure-root lookup). Two packages that share `name` and `version` but differ in source
/// (crates.io registry vs alternate registry vs git vs path) must hash apart.
pub(crate) fn hash_source(h: &mut blaze_ids::Hasher, source: &blaze_manifest::lock::LockSource<'_>) {
    use blaze_manifest::lock::{GitReference, LockSource};
    match source {
        LockSource::Path => {
            h.update(&[0u8]);
        }
        LockSource::Registry { url, sparse } => {
            h.update(&[1u8, *sparse as u8]);
            h.part(url.as_str().as_bytes());
        }
        LockSource::Git { url, reference, commit } => {
            h.update(&[2u8]);
            h.part(url.as_str().as_bytes());
            match reference {
                GitReference::DefaultBranch => { h.update(&[0]); }
                GitReference::Branch(branch) => { h.update(&[1]).part(branch.as_str().as_bytes()); }
                GitReference::Tag(tag) => { h.update(&[2]).part(tag.as_str().as_bytes()); }
                GitReference::Rev(rev) => { h.update(&[3]).part(rev.as_str().as_bytes()); }
            }
            h.part(commit.as_str().as_bytes());
        }
    };
}

pub(crate) fn subject(ran_as: RanAs, package: &str, version: &str, features: &[&str], source: &blaze_manifest::lock::LockSource<'_>) -> ContentId {
    let mut hasher = blaze_ids::Hasher::new(SUBJECT_DOMAIN);
    hasher.update(&[ran_as as u8]);
    for field in [package, version].into_iter().chain(features.iter().copied()) {
        hasher.update(&(field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    hash_source(&mut hasher, source);
    hasher.finish()
}

/// The lookup task's name for the module of `subject`.
pub(crate) fn name(subject: ContentId) -> Name {
    Name::new(Kind::MacroModule, subject)
}

/// A standalone producer uses the exact package revision. A checked script can still
/// reuse a module when just its compiler reads agree.
pub(crate) fn producer_subject(module: ContentId) -> ContentId {
    ContentId::of("blaze-cli WASI producer module subject 1", &module.0)
}

/// Tracked read tags for build-script module source keys under [`MacroGrain`].
const GRAPH_SOURCE_FACT_TAG: u16 = 1;
const CLOSURE_FACT_TAG: u16 = 2;
const DEP_PROBES_FACT_TAG: u16 = 3;

/// Seals a build-script module lookup's key proof under [`MacroGrain`] in snapshot `'s`, folding
/// the explicit [`CoarseDigest`] graph source and checkout `closure` digest through [`Tracked`]
/// (rule 21).
pub(crate) fn seal_part_source<'s>(
    snap: Snapshot<'s>,
    graph_source: CoarseDigest,
    subject: ContentId,
    closure: ContentId,
) -> KeyProof<'s, MacroGrain> {
    let domain_subject = ContentId::of(SOURCE_DOMAIN, &subject.0);
    let mut tracked = Tracked::<'s, '_, MacroGrain, ()>::new(snap, &(), domain_subject);
    let _ = tracked.read(GRAPH_SOURCE_FACT_TAG, subject, |_| ((), graph_source.as_content_id()));
    let _ = tracked.read(CLOSURE_FACT_TAG, subject, |_| ((), closure));
    tracked.seal(domain_subject)
}

/// The lookup's part source: the graph's source (which holds the module store's listing and the
/// script's own files, units.rs `lay`), the subject, and `closure`, the files digest of the
/// checkout path packages the script's package reaches in `Cargo.lock` (units.rs
/// `script_closure_digests`): every input the module is compiled from (rule 21). Made by names.rs
/// `Names::script_module_source` alone, which holds the digests.
pub(crate) fn part_source(graph_source: ContentId, subject: ContentId, closure: ContentId) -> ContentId {
    let coarse_graph = CoarseDigest::new(graph_source);
    scope(|snap| {
        let proof = seal_part_source(snap, coarse_graph, subject, closure);
        let key = proof.key();
        proof.discard();
        key
    })
}

pub(crate) fn selected_out(selected: Selected) -> ContentId {
    ContentId::of(OUT_DOMAIN, &selected.encode())
}

/// Read the identity authenticated by a selected record's content-addressed key.
pub(crate) fn selected_identity(store: &std::path::Path, selected: Selected) -> Result<String, String> {
    let record = store.join("build-script/modules").join(selected.key());
    let path = record.join("identity");
    let identity = std::fs::read_to_string(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let expected = blaze_proc_macro::module::sha256_hex(identity.as_bytes());
    if record.file_name().and_then(|name| name.to_str()) != Some(expected.as_str()) {
        return Err(format!(
            "{}: the module identity has SHA-256 {expected}",
            record.display()
        ));
    }
    Ok(identity)
}

/// Reconstruct the executable proof for a native record after lookup or publish.
pub(crate) fn selected_native_record(record: &std::path::Path) -> Result<Selected, String> {
    let key = record
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(Digest::parse)
        .ok_or_else(|| format!("{}: its folder name is not a lower-case SHA-256", record.display()))?;
    let identity_path = record.join("identity");
    let identity = std::fs::read_to_string(&identity_path)
        .map_err(|error| format!("{}: {error}", identity_path.display()))?;
    let identity_key = blaze_proc_macro::module::sha256_hex(identity.as_bytes());
    if identity_key != key.text() {
        return Err(format!(
            "{}: its identity has SHA-256 {identity_key}, but the record folder is {}",
            record.display(),
            key.text()
        ));
    }
    let digest_path = record.join("bin-sha256");
    let digest = std::fs::read_to_string(&digest_path)
        .map_err(|error| format!("{}: {error}", digest_path.display()))?;
    let bytes = Digest::parse(digest.trim())
        .ok_or_else(|| format!("{}: its digest is not a lower-case SHA-256", digest_path.display()))?;
    Ok(Selected::from_lookup(key, Executable::Native, bytes))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckoutPolicy {
    Untracked,
    CompilerReads,
    ProducerRevision,
}

/// Seals a build-script module lookup's key proof under [`MacroGrain`] when its host-unit closure
/// executes dependency build scripts, folding both the explicit [`CoarseDigest`] graph/closure
/// source and the dependency-probe identity digest through [`Tracked`] (rules 21 and 60).
pub(crate) fn seal_part_source_with_dep_probes<'s>(
    snap: Snapshot<'s>,
    graph_source: CoarseDigest,
    subject: ContentId,
    probes_hex: &str,
) -> KeyProof<'s, MacroGrain> {
    let domain_subject = ContentId::of(SOURCE_DOMAIN, &subject.0);
    let probes_digest = ContentId::of(SOURCE_DOMAIN, probes_hex.as_bytes());
    let mut tracked = Tracked::<'s, '_, MacroGrain, ()>::new(snap, &(), domain_subject);
    let _ = tracked.read(GRAPH_SOURCE_FACT_TAG, subject, |_| ((), graph_source.as_content_id()));
    let _ = tracked.read(DEP_PROBES_FACT_TAG, subject, |_| ((), probes_digest));
    tracked.seal(domain_subject)
}

/// The lookup's part source when the build script's host-unit closure executes
/// dependency build scripts: mixes `probes_hex` into `part_source` so derived-fact pin or live
/// C-probe answerer changes invalidate the `MacroModule` task itself (rules 21 and 60).
pub(crate) fn part_source_with_dep_probes(
    graph_source: ContentId,
    subject: ContentId,
    probes_hex: &str,
) -> ContentId {
    let coarse_graph = CoarseDigest::new(graph_source);
    scope(|snap| {
        let proof = seal_part_source_with_dep_probes(snap, coarse_graph, subject, probes_hex);
        let key = proof.key();
        proof.discard();
        key
    })
}

/// A module lookup a crate's script reads: its subject, the world index of the crate reading
/// it, and the script unit's package, version, features, and digests (from the graph, held to the
/// end of the command with the names world). Made in names.rs `world`.
pub(crate) struct ScriptModule {
    pub subject: ContentId,
    pub crate_at: Option<usize>,
    pub script_unit: blaze_unit_graph::UnitId,
    pub ran_as: RanAs,
    pub package: &'static str,
    pub version: &'static str,
    pub package_id: blaze_manifest::lock::LockId,
    pub root: &'static str,
    pub checkout: CheckoutPolicy,
    pub features: &'static [&'static str],
    pub files: Option<&'static str>,
    pub deps: Option<&'static str>,
}

/// A local root can use a compile-file receipt when its compiled dependencies are archived
/// libraries with no build script and no procedural macro. Their sources are pinned by the
/// resolution, and nothing from a dependency's execution becomes a compiler input.
pub(crate) fn tracks_checkout(
    graph: &blaze_unit_graph::UnitGraph<'_>,
    lock: &blaze_manifest::lock::Lock<'_>,
    script: blaze_unit_graph::UnitId,
    alloc: blaze_own::Alloc<'_>,
) -> bool {
    use blaze_manifest::lock::LockSource;
    use blaze_unit_graph::UnitKind;

    let root = &graph.units[script.index()];
    if !matches!(lock.package(root.package).source, LockSource::Path) {
        return false;
    }
    let mut pending = blaze_own::AVec::new_in(alloc);
    pending.extend(root.deps.iter().map(|dep| dep.unit));
    let mut seen = blaze_own::AVec::new_in(alloc);
    seen.resize(graph.units.len(), false);
    let mut path_dependencies = false;
    let mut path_producers = false;
    while let Some(id) = pending.pop() {
        if core::mem::replace(&mut seen[id.index()], true) {
            continue;
        }
        let unit = &graph.units[id.index()];
        if unit.kind != UnitKind::Lib {
            return false;
        }
        match lock.package(unit.package).source {
            LockSource::Path => {
                path_dependencies = true;
                path_producers |= unit.build_script.is_some();
            }
            LockSource::Registry { .. } if unit.build_script.is_none() => {}
            _ => return false,
        }
        pending.extend(unit.deps.iter().map(|dep| dep.unit));
    }
    !path_dependencies || path_producers
}

/// What one lookup is for: the run's placement and the script unit's package, version and
/// features.
pub(crate) struct Wanted<'w> {
    pub script_unit: blaze_unit_graph::UnitId,
    pub ran_as: RanAs,
    pub package: &'w str,
    pub version: &'w str,
    pub features: &'w [&'w str],
    pub files: Option<&'w str>,
    pub deps: Option<&'w str>,
    /// Planned dependency-probe identity frozen during planning (when this build script's
    /// host-unit closure executes dependency build scripts), verified again before publishing
    /// on a cache miss (Rule 21).
    pub expected_probes: Option<crate::native_module_compile::Hex64>,
    pub checkout: Option<Checkout<'w>>,
}

pub(crate) struct Checkout<'a> {
    pub directory: &'a str,
    pub required: &'a [&'a str],
    pub files: &'a [(&'a str, Digest)],
    pub source: Option<Digest>,
}

/// Supply the source facts of provisioned local modules. The receipt scan is local to this
/// merged CLI because the upstream `script_unit` lookup no longer exposes receipt enumeration.
#[expect(clippy::too_many_arguments, reason = "the receipt's store, proved layout, stamps and checkout capability")]
pub(crate) fn read_checkout_receipts(
    cx: &Cx,
    root: &bstd::fs::Dir<bstd::fs::ReadWrite>,
    stamps: &impl Stamps,
    home: &str,
    lock: &blaze_manifest::lock::Lock<'_>,
    members: &[crate::graph::CheckoutDir],
    prior: Option<&Rows<'_>>,
    rows: &mut Rows<'_>,
    frame: &bstd::mem::Frame,
) -> Result<(), CliError> {
    let _span = cx.span("build-script modules: track checkout compilation inputs");
    let store = std::path::Path::new(home).join(crate::scripts::STORE_UNDER_HOME);
    let modules = store.join("build-script/modules");
    let mut identities = blaze_own::Vec::new_in(frame);
    match std::fs::read_dir(&modules) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| {
                    CliError::BuildScriptModule(blaze_proc_macro::script_unit::ModuleLookupError::List {
                        folder: modules.clone(),
                        error,
                    })
                })?;
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let path = entry.path().join("identity");
                let identity = std::fs::read_to_string(&path).map_err(|error| {
                    CliError::BuildScriptModule(blaze_proc_macro::script_unit::ModuleLookupError::Identity { path, error })
                })?;
                identities.push(identity);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CliError::BuildScriptModule(
                blaze_proc_macro::script_unit::ModuleLookupError::List { folder: modules, error },
            ));
        }
    }
    let mut paths = blaze_own::Vec::new_in(frame);
    let mut producer_dirs = blaze_own::Vec::new_in(frame);
    for identity in &identities {
        let Some((name, version, directory)) = checkout_owner(identity) else { continue };
        let directory = if directory == "." { "" } else { directory };
        if !lock.named(name).any(|id| {
            lock.package(id).version.to_string() == version
                && members.iter().any(|member| member.id == id && member.dir.as_str() == directory)
        }) {
            continue;
        }
        paths.extend(CheckoutRead::inputs(identity).flatten().map(|read| read.path));
        for binding in Binding::in_identity(identity).flatten() {
            if binding.source.strip_prefix("files:").and_then(Digest::parse).is_none() {
                continue;
            }
            for id in lock.named(binding.name).filter(|&id| lock.package(id).version.to_string() == binding.version) {
                producer_dirs.extend(members.iter().filter(|member| member.id == id).map(|member| member.dir.as_str()));
            }
        }
    }
    producer_dirs.sort_unstable();
    producer_dirs.dedup();
    for dir in producer_dirs {
        if rows.of(LeafKind::MacroFiles).any(|leaf| rows.path(leaf) == dir) {
            continue;
        }
        crate::macro_files::read_row(cx, root, stamps, dir, rows, frame)?;
    }
    paths.sort_unstable();
    paths.dedup();
    let mut bytes = bstd::mem::Bytes::new_in(frame, "a build-script module's source file");
    for path in &paths {
        if rows.of(LeafKind::MacroFile).any(|leaf| rows.path(leaf) == *path) {
            continue;
        }
        let old = prior.and_then(|prior| prior.of(LeafKind::MacroFile).find(|leaf| prior.path(leaf) == *path));
        let found = match old {
            Some(leaf) => (!leaf.absent()).then_some((leaf.stamp, leaf.id)),
            None => crate::sweep::look_confined(cx, root, stamps, Plant::None, path, None, &mut bytes)?,
        };
        match found {
            Some((stamp, id)) => rows.push(LeafKind::MacroFile, 0, path, stamp, id),
            None => rows.push(LeafKind::MacroFile, crate::sweep::ABSENT, path, None, ContentId([0; 32])),
        }
    }
    Ok(())
}

/// One build-script module lookup & on-miss native self-compile: looks up
/// `<home>/.blaze/build-script/modules/<key>` matching `wanted`, and on a cache miss
/// self-compiles the build script directly to a signed native host executable (`script.bin`)
/// via `blaze-ladder -> blaze-emit -> blaze-export` (zero `rustc`).
#[expect(clippy::too_many_arguments, reason = "build-script module lookup takes cx, home, wanted, scripts_producer, compile inputs, live slot handle, task, and frame")]
pub(crate) fn run<'b>(
    cx: &Cx,
    home: Option<&str>,
    wanted: Wanted<'_>,
    scripts_producer: blaze_ids::producer::ProducerId<blaze_ids::producer::Scripts>,
    compile: Option<crate::native_module_compile::CompileInputs<'_>>,
    slot: crate::engine_status::SlotHandle<'_>,
    task: &Task<'_>,
    held: &'b bstd::mem::Frame,
) -> Result<Did<'b>, CliError> {
    let _cx = cx.span("script module: look the module up");
    let name = task.name;
    let refused = |what: &'static str| TaskFailure { name, why: Why::Refused { what, rule: RULE } };
    let Some(home) = home else {
        return Ok(Did::Hole(refused("no home: the module store is under it"), "the build-script module store is under the home, and HOME is not set"));
    };
    let store = std::path::Path::new(home).join(blaze_paths::home::ROOT);
    let Wanted { script_unit, ran_as, package, version, features, checkout, files, deps, expected_probes } = wanted;
    let host = crate::graph::TRIPLE;
    let producer_id = crate::producers::proc_macro_compiler_id(scripts_producer);
    let found = blaze_proc_macro::script_unit::module_of_native_files_with_deps(
        &store,
        package,
        version,
        features,
        host,
        files,
        deps,
        Some(producer_id.as_str()),
    );
    let unread = |error: &blaze_proc_macro::script_unit::ModuleLookupError| {
        let words = bstd::mem::format_in!(held, "the build script of {package} {version}: {error}");
        Did::Hole(refused("the module store could not be read"), held_str(words.as_str(), held))
    };
    let found = match found {
        Ok(found) => found,
        Err(error) => return Ok(unread(&error)),
    };
    let found = match found {
        Some(record) => match verify_native_checkout_receipt(&record, checkout.as_ref()) {
            Ok(()) => Some(record),
            Err(error) => {
                return Ok(Did::Hole(
                    refused("the selected native module does not prove its checkout inputs"),
                    held_str(error.as_str(), held),
                ));
            }
        },
        None => None,
    };
    // `module_of_native_files_with_deps` applies absence as well as equality before the
    // ambiguity check; the old post-uniqueness guard could select an Ambiguous record first.
    let completed = |selected: Selected| {
        let mut made = Made::new_in(name, held);
        made.out = selected_out(selected);
        made.payload.extend_from_slice(&selected.encode());
        Did::Done(made)
    };
    let Some(record) = found else {
        if let Some(inputs) = compile {
            let _compile_cx = cx.span("script module: self-compile build.rs to native binary");
            match crate::native_module_compile::compile_build_script(cx, &store, inputs, script_unit, package, version, features, files, deps, expected_probes, slot) {
                Ok(selected) => {
                    // `compile_build_script` returns the checked `Selected` from the actual
                    // record that was cached or published, so we don't rescans; the recursive
                    // path and the top-level path must agree on this exact proof (rule 21).
                    return Ok(completed(selected));
                }
                Err(why) => {
                    let words = bstd::mem::format_in!(
                        held,
                        "the build script of {package} {version}: native self-compilation failed: {why}"
                    );
                    if why.is_hole() {
                        return Ok(Did::Hole(
                            refused("the host sysroot/module store could not be read"),
                            held_str(words.as_str(), held),
                        ));
                    }
                    let what = if why.is_tier2() {
                        "build-script requires unsupported native/host build features"
                    } else {
                        "build-script native self-compilation failed"
                    };
                    return Ok(Did::FailedSaying(
                        refused(what),
                        held_str(words.as_str(), held),
                    ));
                }
            }
        }
        let asked = asked_lines(ran_as, package, version, features, host, files, deps, Some(producer_id.as_str()));
        let nearest = match blaze_proc_macro::script_unit::records_named(&store, package, version) {
            Ok(nearest) => nearest,
            Err(error) => return Ok(unread(&error)),
        };
        let mut beside = std::string::String::new();
        match nearest.iter().min_by_key(|(_, identity)| differing(&asked, ran_as, identity.as_str()).count()) {
            None => beside.push_str(" the store holds no record of this package and version;"),
            Some((folder, identity)) => {
                let key = folder.file_name().map(|it| it.to_string_lossy()).unwrap_or_default();
                beside.push_str(&std::format!(" the nearest of the store's {} record(s) of {package} {version}, {key}, differs in:", nearest.len()));
                for line in differing(&asked, ran_as, identity) {
                    beside.push_str(&std::format!(" `{line}`"));
                }
                beside.push(';');
            }
        }
        let (what, how) = (
            "a build-script binary could not be self-compiled (no on-disk checkout)",
            "native build-script self-compilation requires an on-disk checkout (no rustc fallback, rules 1 & 3)",
        );
        let scope = if checkout.is_some() { " matching the checkout's compiler source inputs" } else { "" };
        let words = bstd::mem::format_in!(
            held,
            "the build script of {package} {version}: no build-script module of {package} {version} with features [{}]{scope} in {}: asked for the identity lines {};{beside} {how}",
            features.join(","),
            store.join("build-script/modules").display(),
            asked.iter().map(|line| std::format!("`{line}`")).collect::<std::vec::Vec<_>>().join(" "),
        );
        // Filed: the store's listing is in this part's source, so the failure stands until a
        // module comes or goes.
        return Ok(Did::FailedSaying(refused(what), held_str(words.as_str(), held)));
    };
    let selected = match selected_native_record(&record) {
        Ok(selected) => selected,
        Err(error) => return Ok(Did::Hole(refused("the module proof could not be read"), held_str(error.as_str(), held))),
    };
    Ok(completed(selected))
}

/// Apply the exact-revision/compiler-read receipt checks from fork commits 82fc9d0415 and
/// 676cf9c22e to a native selection. The sweep rows already make the current files part of the
/// task key; this check ensures the selected record's stored receipt still names those same
/// checkout paths/digests before its `Selected` proof is emitted.
fn verify_native_checkout_receipt(record: &std::path::Path, checkout: Option<&Checkout<'_>>) -> Result<(), String> {
    let identity = std::fs::read_to_string(record.join("identity"))
        .map_err(|error| format!("{}: {error}", record.join("identity").display()))?;
    let has_checkout_receipt = identity.lines().any(|line| {
        line.starts_with("checkout-package ") || line.starts_with("checkout-read ")
    });
    let Some(checkout) = checkout else {
        if has_checkout_receipt {
            return Err(format!(
                "{}: the selected native record carries checkout receipts but no current sweep proof was supplied; refusing the tracked lookup",
                record.display()
            ));
        }
        return Ok(());
    };
    if checkout.source.is_some()
        && blaze_build_script::module_record::checkout_files(&identity) != checkout.source
    {
        return Err(format!(
            "{}: the native module's exact checkout revision does not match the checked MacroFiles receipt",
            record.display()
        ));
    }
    if checkout.directory != "."
        && blaze_build_script::module_record::checkout_package(&identity) != Some(checkout.directory)
    {
        return Err(format!(
            "{}: checkout-package is not `{}`",
            record.display(), checkout.directory
        ));
    }
    let receipt_paths: std::collections::BTreeSet<&str> =
        CheckoutRead::inputs(&identity).flatten().map(|read| read.path).collect();
    for required in checkout.required {
        if !receipt_paths.contains(*required) {
            return Err(format!(
                "{}: the native module receipt lacks required checkout read `{required}`",
                record.display()
            ));
        }
    }
    let expected: std::collections::BTreeMap<&str, Digest> =
        checkout.files.iter().map(|(path, digest)| (*path, *digest)).collect();
    for read in CheckoutRead::inputs(&identity).flatten() {
        let Some(want) = expected.get(read.path) else {
            return Err(format!(
                "{}: checkout read `{}` is absent from the current sweep receipt",
                record.display(), read.path
            ));
        };
        if read.content != *want {
            return Err(format!(
                "{}: checkout read `{}` has digest {} but the current sweep has {}",
                record.display(), read.path, read.content.text(), want.text()
            ));
        }
    }
    Ok(())
}

/// The identity lines a lookup asks a record for (what `script_unit::module_where` matches):
/// name, version, the sorted features, optional `files`, `deps`, and `producer` digests, and for a
/// native run `NATIVE_MODULE_HEADER` + `target <host>`.
#[expect(clippy::too_many_arguments, reason = "formats the exact identity lines checked by module_where")]
pub(crate) fn asked_lines(
    _ran_as: RanAs,
    package: &str,
    version: &str,
    features: &[&str],
    host: &str,
    files: Option<&str>,
    deps: Option<&str>,
    producer: Option<&str>,
) -> std::vec::Vec<std::string::String> {
    let mut sorted = features.to_vec();
    sorted.sort_unstable();
    let mut lines = std::vec![std::format!("name {package}"), std::format!("version {version}"), std::format!("features {}", sorted.join(","))];
    if let Some(hex) = files {
        lines.push(std::format!("files {hex}"));
    }
    if let Some(hex) = deps {
        lines.push(std::format!("deps {hex}"));
    }
    if let Some(hex) = producer {
        lines.push(std::format!("{}{hex}", blaze_proc_macro::script_unit::PRODUCED_ID_PREFIX));
    }
    lines.push(blaze_proc_macro::script_unit::NATIVE_MODULE_HEADER.to_owned());
    lines.push(std::format!("target {host}"));
    lines
}

/// What of `identity` keeps it from answering `asked`: each asked line it lacks, as the record
/// has that line instead (`features ..`, `target ..`) or `(no <line>)`.
pub(crate) fn differing<'i>(asked: &'i [std::string::String], ran_as: RanAs, identity: &'i str) -> impl Iterator<Item = std::string::String> + 'i {
    let _ = ran_as;
    asked.iter().filter(|want| !identity.lines().any(|line| line == want.as_str())).map(move |want| {
        let field = want.split(' ').next().unwrap_or_default();
        match identity.lines().find(|line| line.split(' ').next() == Some(field)) {
            Some(has) => std::format!("{has} (asked: {want})"),
            None => std::format!("no `{want}` line"),
        }
    })
}

#[cfg(test)]
mod tests {
    use blaze_text::Code;

    use super::{RanAs, asked_lines, differing, subject};

    /// tempo 2026-11-17: libproc's store record is a native host binary (`target` line); a native
    /// ask is answered by it, a stale v2 native header is named explicitly, and nix's record
    /// lacking the `time` feature shows the record's own features line.
    #[test]
    fn a_lookup_names_the_line_that_differs() {
        let native_header = blaze_proc_macro::script_unit::NATIVE_MODULE_HEADER;
        let libproc = std::format!("{native_header}\nname libproc\nversion 0.14.11\nfeatures \ntoolchain nightly-2026-10-27\ntarget aarch64-apple-darwin\nbuilder bootstrap\n");
        let host = "aarch64-apple-darwin";
        let native = asked_lines(RanAs::Native, "libproc", "0.14.11", &[], host, None, None, None);
        assert_eq!(differing(&native, RanAs::Native, &libproc).count(), 0);
        let stale_native_v2 = "blaze build-script module 2\nname libproc\nversion 0.14.11\nfeatures \ntoolchain nightly-2026-10-27\ntarget aarch64-apple-darwin\nbuilder bootstrap\n";
        let said_native_v2: std::vec::Vec<_> = differing(&native, RanAs::Native, stale_native_v2).collect();
        assert_eq!(said_native_v2, [std::format!("blaze build-script module 2 (asked: {native_header})")]);
        let nix = std::format!("{native_header}\nname nix\nversion 0.31.3\nfeatures default,ioctl,memoffset,socket\ntarget {host}\nbuilder bootstrap\n");
        let asked = asked_lines(RanAs::Native, "nix", "0.31.3", &["time", "default", "ioctl", "memoffset", "socket"], host, None, None, None);
        let said: std::vec::Vec<_> = differing(&asked, RanAs::Native, &nix).collect();
        assert_eq!(said, ["features default,ioctl,memoffset,socket (asked: features default,ioctl,memoffset,socket,time)"]);
        let other_target = std::format!("{native_header}\nname nix\nversion 0.31.3\nfeatures default,ioctl,memoffset,socket\ntarget x86_64-unknown-linux-gnu\nbuilder bootstrap\n");
        let asked = asked_lines(RanAs::Native, "nix", "0.31.3", &["default", "ioctl", "memoffset", "socket"], host, None, None, None);
        let said: std::vec::Vec<_> = differing(&asked, RanAs::Native, &other_target).collect();
        assert_eq!(said, ["target x86_64-unknown-linux-gnu (asked: target aarch64-apple-darwin)"]);
        assert_eq!(differing(&asked, RanAs::Native, &nix).count(), 0, "CONTROL: the record with this host's header and target answers the ask");

        // Producer mismatch is also named explicitly (Issue #3075, Rule 19).
        let old_prod = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let new_prod = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let old_record = std::format!("{native_header}\nname nix\nversion 0.31.3\nfeatures default\ntarget {host}\nproducer {old_prod}\nbuilder blaze-native\n");
        let asked_new = asked_lines(RanAs::Native, "nix", "0.31.3", &["default"], host, None, None, Some(new_prod));
        let said_prod: std::vec::Vec<_> = differing(&asked_new, RanAs::Native, &old_record).collect();
        assert_eq!(said_prod, [std::format!("producer {old_prod} (asked: producer {new_prod})")]);
    }

    /// Rule 21, the subject in the crate list: a module's subject is the graph's facts alone,
    /// and the files its build dependencies hold key the lookup's source. One script, its
    /// closure's files edited: one subject (so one crate list under one graph key), two sources
    /// (so the lookup runs again). And two closures under one graph source never share a source.
    #[test]
    fn a_closure_edit_moves_the_lookup_s_source_and_not_its_subject() {
        use super::{part_source, part_source_with_dep_probes, seal_part_source};
        use blaze_ids::ContentId;
        use blaze_keyed::proof::scope;
        use blaze_keyed::tracked::CoarseDigest;
        let one = subject(RanAs::Native, "app", "0.1.0", &["default"], &blaze_manifest::lock::LockSource::Path);
        assert_eq!(one, subject(RanAs::Native, "app", "0.1.0", &["default"], &blaze_manifest::lock::LockSource::Path), "the subject is a function of the graph's facts");
        let graph = ContentId::of("test graph source", b"g");
        let (before, after) = (ContentId::of("test closure", b"dep v1"), ContentId::of("test closure", b"dep v2"));
        assert_ne!(part_source(graph, one, before), part_source(graph, one, after), "an edit under the closure moves the lookup's source");
        assert_ne!(part_source(graph, one, before), part_source(ContentId::of("test graph source", b"h"), one, before), "the graph's source is in it");
        assert_ne!(subject(RanAs::Native, "app", "0.1.0", &[], &blaze_manifest::lock::LockSource::Path), one, "features are in the subject");
        assert_ne!(
            part_source_with_dep_probes(graph, one, "aaaa"),
            part_source_with_dep_probes(graph, one, "bbbb"),
            "distinct probe digests move the lookup's source"
        );
        scope(|snap| {
            let proof = seal_part_source(snap, CoarseDigest::new(graph), one, before);
            assert_eq!(proof.read_count(), 2);
            assert_eq!(proof.key(), part_source(graph, one, before));
            proof.discard();
        });
    }

    /// Rule 21 regression (names.rs #module-subject-hash): two packages with the same name and
    /// version from different lock sources (crates.io vs alternate registry vs git vs path) must
    /// hash apart at the subject. Without the source in the subject, two independent packages
    /// could share one `MacroModule` task, read each other's closure, or write records one
    /// clobbers the other.
    #[test]
    fn two_packages_same_name_version_different_sources_hash_apart() {
        use blaze_manifest::lock::{GitReference, LockSource};
        use bstd::mem::Frame;

        let frame = Frame::new(bstd::mem::Tag::Other).expect("frame");
        let alloc = blaze_own::Alloc::of(&frame);
        let text_in = |s: &str| blaze_text::Text::from_str_in(s, alloc);

        let ran_as = RanAs::Native;
        let pkg = "dup-name";
        let ver = "1.2.3";
        let feats = &["feat-a"];

        let path_s = LockSource::Path;
        let crates_io_s = LockSource::Registry { url: text_in("https://index.crates.io/"), sparse: true };
        let alt_s = LockSource::Registry { url: text_in("https://my-registry.example.com/"), sparse: false };
        let git_s = LockSource::Git {
            url: text_in("https://github.com/zackjackson/dup-name.git"),
            reference: GitReference::Rev(text_in("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")),
            commit: text_in("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
        };

        let s_path = subject(ran_as, pkg, ver, feats, &path_s);
        let s_crates_io = subject(ran_as, pkg, ver, feats, &crates_io_s);
        let s_alt = subject(ran_as, pkg, ver, feats, &alt_s);
        let s_git = subject(ran_as, pkg, ver, feats, &git_s);

        let mut all = [s_path, s_crates_io, s_alt, s_git];
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 4, "all four sources must produce distinct subjects; got duplicates");

        // Same source + same inputs = same subject (idempotent).
        assert_eq!(s_path, subject(ran_as, pkg, ver, feats, &path_s), "same source must yield same subject");
    }

    /// Causal regression for Issue #3075 (Rule 21, Rule 23, Rule 102):
    /// Calling `script_modules::run` with two distinct `ProducerId<Scripts>` (`prod_a` vs `prod_b`):
    /// - `prod_a` hits its own published `builder blaze-native` build-script record (`Did::Done`).
    /// - `prod_b` misses `prod_a`'s record (never reuses it) and names the differing `producer` line.
    /// - Neither hits a legacy untagged `builder blaze-native` record lacking a `producer` line.
    #[test]
    fn script_modules_run_isolates_native_build_script_records_by_scripts_producer() {
        use super::{OUT_DOMAIN, Wanted, name, run, subject};
        use crate::work::Did;
        use blaze_drive::Key;
        use blaze_ids::ContentId;
        use blaze_ids::producer::{Producers, Scripts};
        use blaze_proc_macro::script_unit::{
            NATIVE_BOOTSTRAP_HEADER, NATIVE_SELF_LINE, PRODUCED_ID_PREFIX,
        };
        use bstd::io::{Io, Limits, SimWorld};

        let home = std::env::temp_dir().join(std::format!(
            "blaze-script-modules-producer-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let modules = home.join(blaze_paths::home::ROOT).join("build-script/modules");
        let host = crate::graph::TRIPLE;

        let prod_a = Producers::for_tests(b"script-modules-prod-a").get::<Scripts>();
        let prod_b = Producers::for_tests(b"script-modules-prod-b").get::<Scripts>();
        let hex_a = crate::producers::proc_macro_compiler_id(prod_a);
        let hex_b = crate::producers::proc_macro_compiler_id(prod_b);
        assert_ne!(hex_a, hex_b);

        // Seed a legacy untagged `builder blaze-native` record AND a `prod_a` record.
        let stale = modules.join("stale-untagged");
        std::fs::create_dir_all(&stale).expect("stale dir");
        std::fs::write(
            stale.join("identity"),
            std::format!(
                "{NATIVE_BOOTSTRAP_HEADER}\nname demo\nversion 0.1.0\nfeatures default\ntarget {host}\n{NATIVE_SELF_LINE}\n"
            ),
        )
        .expect("stale identity");
        let stale_sha = "0000000000000000000000000000000000000000000000000000000000000000";
        std::fs::write(stale.join("bin-sha256"), format!("{stale_sha}\n")).expect("stale sha");

        let identity_a = std::format!(
            "{NATIVE_BOOTSTRAP_HEADER}\nname demo\nversion 0.1.0\nfeatures default\ntarget {host}\n{PRODUCED_ID_PREFIX}{hex_a}\n{NATIVE_SELF_LINE}\n"
        );
        let dir_a = modules.join(blaze_proc_macro::module::sha256_hex(identity_a.as_bytes()));
        std::fs::create_dir_all(&dir_a).expect("dir_a");
        std::fs::write(
            dir_a.join("identity"),
            identity_a,
        )
        .expect("dir_a identity");
        let prod_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        std::fs::write(dir_a.join("bin-sha256"), format!("{prod_sha}\n")).expect("dir_a sha");

        let io = Io::simulated(SimWorld::new(3075, Limits::USUAL));
        let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("cx");
        let frame = cx.frame();
        let erased = blaze_own::Erased::new(frame);
        let alloc = erased.handle();
        let subj = subject(RanAs::Native, "demo", "0.1.0", &["default"], &blaze_manifest::lock::LockSource::Path);
        let task = crate::engine_units::drive_task(
            name(subj),
            Key(subj),
            subj,
            blaze_own::Vec::new_in(alloc),
            blaze_own::Vec::new_in(alloc),
            alloc,
        );
        let home_s = home.to_str().expect("utf8 home");
        let make_wanted = || Wanted {
            script_unit: blaze_unit_graph::UnitId(0),
            ran_as: RanAs::Native,
            package: "demo",
            version: "0.1.0",
            features: &["default"],
            files: None,
            deps: None,
            expected_probes: None,
            checkout: None,
        };

        // `prod_a` hits its exact record and returns its `bin-sha256` output digest.
        let res_a = run(
            &cx,
            Some(home_s),
            make_wanted(),
            prod_a,
            None,
            crate::engine_status::SlotHandle::NONE,
            &task,
            frame,
        )
        .expect("run prod_a");
        match res_a {
            Did::Done(made) => {
                let selected = blaze_build_script::module_record::Selected::decode(&made.payload)
                    .expect("encoded selected proof");
                assert_eq!(selected.digest(), prod_sha);
                assert_eq!(made.out, ContentId::of(OUT_DOMAIN, &selected.encode()));
            }
            _ => panic!("expected Did::Done for prod_a"),
        }

        // `prod_b` MUST NOT reuse `prod_a` or the stale untagged record; with `compile: None` it
        // misses and reports the differing `producer` line.
        let res_b = run(
            &cx,
            Some(home_s),
            make_wanted(),
            prod_b,
            None,
            crate::engine_status::SlotHandle::NONE,
            &task,
            frame,
        )
        .expect("run prod_b");
        match res_b {
            Did::FailedSaying(_, words) => {
                assert!(
                    words.contains(&std::format!("producer {hex_b}")),
                    "expected refusal to name asked producer `{hex_b}`, got: {words}"
                );
            }
            _ => panic!("expected Did::FailedSaying miss for upgraded prod_b"),
        }

        let _ = std::fs::remove_dir_all(&home);
    }
}
