//! Resolve a build script through the same compiler-read admission path as nested host
//! dependencies. The engine output includes the complete selected
//! artifact claim. The worker also hands the engine the dynamic compiler reads of that claim.

use blaze_build_script::module_record::NativeSelection;
use blaze_drive::{Kind, Name, Task, TaskFailure, Why};
use blaze_ids::ContentId;
use blaze_keyed::proof::{Snapshot, scope};
use blaze_keyed::tracked::{CoarseDigest, KeyProof, MacroGrain, Tracked};
use bstd::cx::Cx;

use crate::CliError;
use crate::work::{Did, Made, held_str};

pub(crate) use crate::scripts::RanAs;

// "4": build scripts include optional `files <sha256>` (path packages) AND optional `deps <sha256>`
// (transitive build-dependencies, rule 21) so editing `build.rs` or any build-dependency
// invalidates the module lookup and distinct packages never collide.
// "5": the subject is the graph's alone (placement, package, version, features): the `files` and
// `deps` digests are of checkout content the graph's key does not cover, so a subject holding
// them put that content into the crate list sealed under the graph's key (two values under one
// key, rule 21). The content keys the lookup's SOURCE instead ([`part_source`]).
const SUBJECT_DOMAIN: &str = "blaze-cli build-script module subject 6";
// Native receipt-bearing selections invalidate the old, executable-only module answers.
const SOURCE_DOMAIN: &str = "blaze-cli build-script module source 9";
const OUT_DOMAIN: &str = "blaze-cli native module selection 1";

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

pub(crate) fn selected_out(selected: NativeSelection) -> ContentId {
    ContentId::of(OUT_DOMAIN, &selected.encode())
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
    pub root: &'static str,
    pub features: &'static [&'static str],
    pub files: Option<&'static str>,
    pub deps: Option<&'static str>,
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
    observed: &mut crate::native_module_compile::ModuleReads,
) -> Result<Did<'b>, CliError> {
    let _cx = cx.span("script module: look the module up");
    let name = task.name;
    let refused = |what: &'static str| TaskFailure { name, why: Why::Refused { what, rule: RULE } };
    let Some(home) = home else {
        return Ok(Did::Hole(refused("no home: the module store is under it"), "the build-script module store is under the home, and HOME is not set"));
    };
    let store = std::path::Path::new(home).join(blaze_paths::home::ROOT);
    let Wanted { script_unit, ran_as: _, package, version, features, files, deps, expected_probes } = wanted;
    let Some(inputs) = compile else {
        let producer = crate::producers::proc_macro_compiler_id(scripts_producer);
        let words = bstd::mem::format_in!(held, "no current compiler input view for {package} {version} producer {producer}");
        return Ok(Did::Hole(refused("the native module inputs cannot be proved"), held_str(words.as_str(), held)));
    };
    if inputs.producers.get::<blaze_ids::producer::Scripts>().id() != scripts_producer.id() {
        return Ok(Did::Hole(refused("the native compiler changed"), "the planned and worker compiler identities disagree"));
    }
    match crate::native_module_compile::compile_build_script(
        cx, &store, inputs, observed, script_unit, package, version, features, files, deps, expected_probes, slot,
    ) {
        Ok(module) => {
            let selected = module.selection();
            let mut made = Made::new_in(name, held);
            made.out = selected_out(selected);
            made.payload.extend_from_slice(&selected.encode());
            observed.receipt = Some(module.into_receipt());
            Ok(Did::Done(made))
        }
        Err(why) => {
            // A failed compile may have read a missing file. Until its reads can be attached
            // to the failure, the engine must keep it owed.
            let words = bstd::mem::format_in!(held, "the build script of {package} {version}: native self-compilation failed: {why}");
            Ok(Did::Hole(refused("native build-script module could not be established"), held_str(words.as_str(), held)))
        }
    }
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
        let text_in = |s: &str| blaze_manifest::lock::Text::from_str_in(s, alloc);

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
        assert!(all.windows(2).all(|pair| pair[0] != pair[1]), "different sources shared a subject");

        // Same source + same inputs = same subject (idempotent).
        assert_eq!(s_path, subject(ran_as, pkg, ver, feats, &path_s), "same source must yield same subject");
    }

    /// Causal regression for Issue #3075 (Rule 21, Rule 23, Rule 102):
    /// Neither a matching nor a foreign producer can turn an old record into a checked hit.
    #[test]
    fn script_modules_run_isolates_native_build_script_records_by_scripts_producer() {
        use super::{Wanted, name, run, subject};
        use crate::work::Did;
        use blaze_drive::Key;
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
        };

        // A matching producer is necessary but no legacy record is proof of current
        // compiler reads. Neither producer may execute this fixture without a command view.
        for (producer, hex) in [(prod_a, hex_a), (prod_b, hex_b)] {
            let mut reads = crate::native_module_compile::ModuleReads::new(blaze_own::testing::heap().shared());
            let result = run(
                &cx, Some(home_s), make_wanted(), producer, None,
                crate::engine_status::SlotHandle::NONE, &task, frame, &mut reads,
            ).expect("module lookup");
            assert!(matches!(result, Did::Hole(_, words) if words.contains(&std::format!("producer {hex}"))));
            assert!(reads.receipt.is_none());
        }

        let _ = std::fs::remove_dir_all(&home);
    }
}
