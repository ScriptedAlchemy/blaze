//! A macro-side build-script run is answered from its own side's rows and made with its own
//! side's cfg (decision D115, ruling (2)).

use blaze_build_script::pinned::TEMPO;
use blaze_build_script::probe::Table;
use blaze_build_script::probe_ask::{Ask, By, Verdict, answer, classify};
use blaze_manifest::lock::LockId;
use blaze_own::AVec;
use blaze_unit_graph::{Resolver, Text, Unit, UnitDep, UnitGraph, UnitId, UnitKind};
use blaze_world::Side;
use edition::PackageEdition;

use super::{MACRO_TARGET, links_closure, side_atoms};
use super::plan::{Consumer, links_closure_for};
use super::shared_command_probes_dst::sim_env;
use blaze_proc_macro::script_sandbox::ScriptRoot;
use blaze_proc_macro::script_unit;

/// A side's pinned rows and ships facts as the shared setup makes them (blaze-world
/// `script_setting::pinned_table`, which `probe_table` sorts with the feature listings), sorted.
fn pinned_table<'a, 's>(side: Side, shipped: impl Iterator<Item = &'s str> + Clone, alloc: blaze_own::Alloc<'a>) -> AVec<'a, blaze_build_script::probe::Row> {
    let triple = match side {
        Side::Target => crate::graph::TRIPLE,
        Side::Macro => MACRO_TARGET,
    };
    let mut rows = blaze_world::script_setting::pinned_table(triple, shipped, alloc);
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    rows
}

fn t(s: &str) -> Text<'static> {
    Text::from_str_in(s, blaze_own::testing::heap().alloc())
}

/// One unit of package `name` (its own lock entry `package`), with `deps` by unit index.
fn unit(package: u32, name: &str, kind: UnitKind<'static>, deps: &[u32], build_script: Option<u32>, links: Option<&str>) -> Unit<'static> {
    let alloc = blaze_own::testing::heap().alloc();
    let mut d = AVec::new_in(alloc.clone());
    for u in deps {
        d.push(UnitDep { name: t("dep"), unit: UnitId(*u) });
    }
    Unit {
        package: LockId(package),
        name: t(name),
        version: t("1.0.0"),
        kind,
        for_host: false,
        feature_side: blaze_unit_graph::HostFeatureSide::Target,
        edition: PackageEdition::of_manifest("2021").expect("an edition"),
        crate_name: t(name),
        root: t("src/lib.rs"),
        features: AVec::new_in(alloc.clone()),
        cfg: AVec::new_in(alloc),
        deps: d,
        build_script: build_script.map(UnitId),
        links: links.map(t),
    }
}

/// A links graph: `a`'s script (0) is given `b`'s metadata (`links = "b"`, script 2); `b` depends
/// on `c` (`links = "c"`, script 1), so `c`'s run is upstream of `b`'s (a forwarded path, brief
/// S1b); `e` has a script (7) but no `links`, so it is no producer. With `a_reaches_c`, `a`
/// depends on `c` directly as well. Script ids are chosen so the upstream path to `c` is walked
/// BEFORE the direct one (the work list pops the highest unit first).
fn links_graph(a_reaches_c: bool) -> UnitGraph<'static> {
    let alloc = blaze_own::testing::heap().alloc();
    let mut units = AVec::new_in(alloc.clone());
    let a_deps: &[u32] = if a_reaches_c { &[4, 5, 6] } else { &[4, 6] };
    units.push(unit(0, "a", UnitKind::BuildScript, &[], None, None)); // 0
    units.push(unit(2, "c", UnitKind::BuildScript, &[], None, None)); // 1
    units.push(unit(1, "b", UnitKind::BuildScript, &[], None, None)); // 2
    units.push(unit(0, "a", UnitKind::Lib, a_deps, Some(0), None)); // 3
    units.push(unit(1, "b", UnitKind::Lib, &[5], Some(2), Some("b"))); // 4
    units.push(unit(2, "c", UnitKind::Lib, &[], Some(1), Some("c"))); // 5
    units.push(unit(3, "e", UnitKind::Lib, &[5], Some(7), None)); // 6
    units.push(unit(3, "e", UnitKind::BuildScript, &[], None, None)); // 7
    UnitGraph { units, resolver: Resolver::V3, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) }
}

/// D115 piece 3: the `Script` records a run Needs are its `links` closure: each direct `links`
/// input (its `DEP_<LINKS>_*`) and each producer upstream of those (brief S1b serves a
/// forwarded path from its files), sorted by unit, each once; a producer reached both directly
/// and upstream is direct (its metadata IS given). A script with no `links` is no producer.
/// Prints "ok". Control: in `links_closure`, replace `seen.2 |= direct` by nothing and it fails
/// with "a producer reached directly and upstream is not direct".
#[test]
fn scripts_a_runs_links_closure_holds_its_inputs_and_whats_upstream_of_them() {
    let upstream_only = links_graph(false);
    let found = links_closure(&upstream_only, UnitId(0));
    let found: std::vec::Vec<(u32, &str, bool)> = found.iter().map(|(unit, links, direct)| (unit.0, *links, *direct)).collect();
    assert_eq!(found, [(1, "c", false), (2, "b", true)], "the closure of a's script: b direct, c upstream of b, e's script none");

    let both = links_graph(true);
    let found = links_closure(&both, UnitId(0));
    let found: std::vec::Vec<(u32, &str, bool)> = found.iter().map(|(unit, links, direct)| (unit.0, *links, *direct)).collect();
    assert_eq!(found[0], (1, "c", true), "a producer reached directly and upstream is not direct: {found:?}");
    assert_eq!(found, [(1, "c", true), (2, "b", true)], "each producer once: {found:?}");

    // A producer's own closure: b's script is given c's metadata; c's script is given none.
    let of_b: std::vec::Vec<u32> = links_closure(&both, UnitId(2)).iter().map(|(unit, _, _)| unit.0).collect();
    assert_eq!(of_b, [1], "b's script reads c's run");
    assert!(links_closure(&both, UnitId(1)).is_empty(), "c's script reads no run");
}

#[test]
fn scripts_plan_a_host_only_producer_without_a_checked_crate() {
    use crate::scripts::plan::{self, Consumer, RunId};
    let alloc = blaze_own::testing::heap().alloc();
    let mut units = AVec::new_in(alloc);
    units.push(unit(0, "app", UnitKind::BuildScript, &[3], None, None)); // 0
    units.push(unit(0, "app", UnitKind::Lib, &[], Some(0), None)); // 1
    units.push(unit(1, "tool", UnitKind::Lib, &[], Some(5), None)); // 2
    units.push(unit(1, "tool", UnitKind::Lib, &[4], Some(5), None)); // 3
    units.push(unit(2, "helper", UnitKind::Lib, &[], Some(6), Some("helper"))); // 4
    units.push(unit(1, "tool", UnitKind::BuildScript, &[], None, None)); // 5
    units.push(unit(2, "helper", UnitKind::BuildScript, &[], None, None)); // 6
    for index in [0, 3, 4, 5, 6] {
        units[index].for_host = true;
    }
    let graph = UnitGraph { units, resolver: Resolver::V1, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) };
    let root = RunId { unit: UnitId(0), side: Side::Target, consumer: Consumer::Checked };
    let host = |unit: u32| RunId { unit: UnitId(unit), side: Side::Target, consumer: Consumer::HostDependency };
    let plans = plan::runs(&graph, core::iter::once(root), alloc).expect("planner materializes edges");
    let row = |id: RunId| plans.iter().find(|plan| plan.id == id).expect("the reachable script has a plan");

    assert_eq!(plans.len(), 3, "app script and its two host producers are planned");
    assert_eq!(row(root).inputs.as_slice(), &[host(5), host(6)]);
    assert_eq!(row(host(5)).inputs.as_slice(), &[host(6)]);
    assert!(row(host(6)).inputs.is_empty());
}

/// The runtime keys a try-compile by its `--target` (blaze-proc-macro script_sandbox.rs,
/// `probe_ask::answer`), and a macro-side run's cargo passes `--target wasm32-wasip1`:
/// proc-macro2's `proc_macro_span` probe (a macro-side crate of every proc macro that uses
/// syn), with the exact line tempo's `blaze check` printed, is answered by the macro side's
/// table, and NOT by the target side's, whose rows are keyed for the host triple. A row whose
/// `needs` a side's sysroot lacks is not made for it.
/// Prints "ok". Control: in `pinned_table`, key the macro side's rows by `crate::graph::TRIPLE`
/// and it fails with "the macro side's table does not answer a wasm32-wasip1 probe".
#[test]
fn scripts_the_macro_sides_table_answers_its_probes_for_wasm32_wasip1() {
    let row = TEMPO.iter().find(|known| known.probe.starts_with("proc-macro2") && known.probe.contains("proc_macro_span (")).expect("pinned.rs holds proc-macro2's proc_macro_span probe");
    let line = [
        "--cfg=procmacro2_build_probe",
        "--edition=2021",
        "--crate-name=proc_macro2",
        "--crate-type=lib",
        "--cap-lints=allow",
        "--emit=dep-info,metadata",
        "--out-dir",
        "/target/debug/build/proc-macro2-0f3c/out/probe",
        "src/probe/proc_macro_span.rs",
        "--target",
        MACRO_TARGET,
    ];
    // The test's one frame, made at its top (its memory the OS's), handed down as a handle.
    let frame = bstd::mem::Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("the test's frame");
    let erased = blaze_own::Erased::new(&frame);
    let Ok(Ask::Compile(compile)) = classify(&line, erased.handle()) else { panic!("proc-macro2's line is not a try-compile") };
    let sysroot = ["alloc", "core", "proc_macro", "std"];
    let macro_rows = pinned_table(Side::Macro, sysroot.iter().copied(), erased.handle());
    let target_rows = pinned_table(Side::Target, sysroot.iter().copied(), erased.handle());
    let on = |rows: &[blaze_build_script::probe::Row]| answer(&compile, crate::graph::TRIPLE, row.snippet.as_bytes(), &Table { rows }).verdict;
    assert_eq!(on(&macro_rows), Verdict::Accepted(By::Table), "the macro side's table does not answer a wasm32-wasip1 probe");
    assert!(matches!(on(&target_rows), Verdict::Unanswered(_)), "the target side's table answers a wasm32-wasip1 probe: a row of another triple answered it");
    assert_eq!(macro_rows.len(), TEMPO.len() + sysroot.len(), "one row a known probe and one a shipped crate");
    // A sysroot of core alone (no std, no proc_macro) gets only the rows that rest on core.
    let core_only = pinned_table(Side::Macro, ["core"].iter().copied(), erased.handle());
    let resting_on_core = TEMPO.iter().filter(|known| known.needs == ["core"]).count();
    assert_eq!(core_only.len(), resting_on_core + 1, "a row was made for a sysroot that lacks what it needs");
    assert!(matches!(on(&core_only), Verdict::Unanswered(_)), "proc_macro_span answered where proc_macro is not shipped");
}

/// A world row's cfg becomes the script's atoms in the same order, each value kept: the
/// environment's `CARGO_CFG_<NAME>` joins a name's values (blaze-build-script env.rs), so a
/// lost value would turn `target_arch="wasm32"` into an empty `CARGO_CFG_TARGET_ARCH`.
/// Prints "ok". Control: build every atom with `CfgAtom::flag` and it fails with "a valued atom
/// lost its value".
#[test]
fn scripts_a_side_cfg_atom_list_keeps_the_rows_order_and_values() {
    let row: [(&str, Option<&str>); 4] = [("debug_assertions", None), ("feature", Some("std")), ("target_arch", Some("wasm32")), ("target_os", Some("wasi"))];
    // The test's one frame, made at its top (its memory the OS's), handed down as a handle.
    let frame = bstd::mem::Frame::with_reserve(1 << 16, bstd::mem::Tag::Other).expect("the test's frame");
    let erased = blaze_own::Erased::new(&frame);
    let atoms = side_atoms(&row, erased.handle());
    assert_eq!(atoms.len(), row.len(), "one atom a row atom");
    for ((name, value), atom) in row.iter().zip(atoms.iter()) {
        assert_eq!(atom.name.as_str(), *name, "the atoms are not in the row's order");
        assert_eq!(atom.value.as_ref().map(|v| v.as_str()), *value, "a valued atom lost its value");
    }
}

/// A native run's key holds the macOS SDK's identity (its version) and never its folder: two
/// SDKs of one version in two folders key one run, two versions key two. Prints "sdk keyed by
/// version". Control: drop `sdk_bytes` from `parts` and the second assertion fails with "two SDK
/// versions keyed one native run"; hash the folder in and the first fails.
#[test]
fn scripts_a_native_runs_key_holds_the_sdks_version_not_its_folder() {
    use blaze_apple_sdk::{Sdk, Unread, XcrunFailed, resolve};
    use blaze_ids::ContentId;

    use super::{NativeSysrootId, RanAs, parts, payload_parts, run_is_public};

    let sdk = |folder: &'static str, settings: &'static str, build: &'static str| -> Sdk<'static> {
        resolve(
            Some(folder),
            || -> Result<&'static str, XcrunFailed<'static>> { panic!("SDKROOT is set") },
            |_| -> Result<&'static str, Unread<'static>> { Ok(settings) },
            |_| -> Result<&'static str, Unread<'static>> { Ok(build) },
        )
        .expect("an SDK")
    };
    let b118 = "<key>ProductBuildVersion</key><string>26B118</string>";
    let xcode = sdk("/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk", r#"{"Version":"27.2"}"#, b118);
    let tools = sdk("/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk", r#"{"Version":"27.2"}"#, b118);
    let older = sdk("/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk", r#"{"Version":"26.5"}"#, "<key>ProductBuildVersion</key><string>25F70</string>");
    let beta = sdk("/Library/Developer/CommandLineTools/SDKs/MacOSX27.2.sdk", r#"{"Version":"27.2"}"#, "<key>ProductBuildVersion</key><string>26B5044k</string>");
    let alloc = blaze_own::testing::heap().alloc();
    let key = |ran_as: RanAs, sdk: Option<&Sdk<'_>>| {
        parts([(ContentId([1; 32]), ContentId([2; 32]), ran_as)].into_iter(), sdk.map(|sdk| NativeSysrootId::Macos(sdk.identity())), alloc)[0].1
    };

    assert_eq!(key(RanAs::Native, Some(&xcode)), key(RanAs::Native, Some(&tools)), "one SDK version in two folders keyed two native runs");
    assert_ne!(key(RanAs::Native, Some(&xcode)), key(RanAs::Native, Some(&older)), "two SDK versions keyed one native run");
    assert_ne!(key(RanAs::Native, Some(&xcode)), key(RanAs::Native, Some(&beta)), "two builds of one SDK version keyed one native run");
    assert_ne!(key(RanAs::Native, Some(&xcode)), key(RanAs::Native, None), "a native run with no SDK keyed as one with an SDK");
    assert_eq!(payload_parts(&[2, b'o', b'k']), Some((RanAs::Native, &b"ok"[..])));
    assert_eq!(payload_parts(&[1, b'o', b'k']), None, "legacy wasm tag byte 1 must return None so stale records recompute");
    assert!(!run_is_public(true, RanAs::Native), "native script records stay local");
    assert!(!run_is_public(false, RanAs::Native), "native script records stay local");
    println!("sdk keyed by version");
}

/// Linux `NativeSysrootId::LinuxHost` keys native `Script` tasks by the 32-byte sysroot content
/// digest (Rule 21), moves when `sdk_version` changes, distinguishes missing Linux sysroot
/// (`None`) cleanly, ignores macOS `SDKROOT` on Linux hosts, and refuses deferred `Ok(None)`
/// without touching `/usr/include`.
#[test]
fn scripts_linux_native_sysroot_id_moves_key_and_handles_missing_sysroot() {
    use blaze_ids::ContentId;
    use bstd::io::{Io, Limits, SimWorld};

    use super::{NativeSysrootId, RanAs, parts, sdk_identity_for_host};
    use crate::sdk::{LinuxHostSysroot, ResolvedLinuxHost};

    let linux_a = NativeSysrootId::LinuxHost([0x11; 32]);
    let linux_b = NativeSysrootId::LinuxHost([0x22; 32]);
    let alloc = blaze_own::testing::heap().alloc();
    let key = |ran_as: RanAs, sdk: Option<NativeSysrootId>| {
        parts([(ContentId([1; 32]), ContentId([2; 32]), ran_as)].into_iter(), sdk, alloc)[0].1
    };

    assert_ne!(key(RanAs::Native, Some(linux_a)), key(RanAs::Native, Some(linux_b)), "changing Linux sdk_version must move the native Script key");
    assert_ne!(key(RanAs::Native, Some(linux_a)), key(RanAs::Native, None), "missing Linux sysroot must key distinctly from a resolved Linux sysroot");

    let io = Io::simulated(SimWorld::new(7, Limits::USUAL));
    let mut env = sim_env(&io);
    const LINUX_HOST: &str = "aarch64-unknown-linux-gnu";
    const MACOS_HOST: &str = "aarch64-apple-darwin";
    let blaze_build_script::toolchain::Sysroot::Pinned { sha256 } =
        blaze_proc_macro::native_setting::host_sysroot(LINUX_HOST).expect("Linux host pin")
    else {
        panic!("the arm64 Linux host must have a pinned sysroot");
    };
    let pinned = Some(NativeSysrootId::Pinned(sha256));
    assert!(sdk_identity_for_host(&env, LINUX_HOST) == pinned, "a missing system sysroot cannot erase the pin");
    env.linux_sysroot = Err("broken nix-support/libc-cflags");
    assert!(sdk_identity_for_host(&env, LINUX_HOST) == pinned, "a failed system probe cannot erase the pin");
    env.linux_sysroot = Ok(Some(ResolvedLinuxHost {
        sysroot: LinuxHostSysroot {
            dir: "/nix/store/abc-glibc-dev",
            lib_dir: Some("/nix/store/def-glibc/lib"),
            dynamic_linker: Some("/nix/store/def-glibc/lib/ld-linux-aarch64.so.1"),
            rpaths: &[],
        },
        canonical_sdk: "/nix/store/abc-glibc-dev",
        sdk_extra: None,
        sdk_lib: Some("/nix/store/def-glibc/lib"),
        sdk_gcc_lib: None,
        sdk_dynamic_linker: Some("/nix/store/def-glibc/lib/ld-linux-aarch64.so.1"),
        sdk_rpaths: &[],
        sdk_extra_reads: &[],
        sdk_version: "1111111111111111111111111111111111111111111111111111111111111111",
        id: [0x11; 32],
    }));
    assert!(sdk_identity_for_host(&env, LINUX_HOST) == pinned, "a system sysroot cannot replace the pin");

    // Even with both system SDKs present, a pinned Linux host keeps its pinned identity.
    let mac_sdk = blaze_apple_sdk::resolve(
        Some("/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX15.0.sdk"),
        || Err(blaze_apple_sdk::XcrunFailed::NotMacos),
        |_| Ok(r#"{"Version":"15.0"}"#),
        |_| Ok(r#"<plist><dict><key>ProductBuildVersion</key><string>24A335</string></dict></plist>"#),
    )
    .expect("valid macOS SDK");
    env.sdk = Ok(mac_sdk);
    assert!(
        sdk_identity_for_host(&env, LINUX_HOST) == pinned,
        "Linux host must key by its pinned sysroot even when env.sdk is populated"
    );
    assert!(
        sdk_identity_for_host(&env, MACOS_HOST) == Some(NativeSysrootId::Macos(mac_sdk.identity())),
        "macOS host must key by MacosSdk even when env.linux_sysroot is populated"
    );
    assert!(
        sdk_identity_for_host(&env, "riscv64gc-unknown-linux-gnu").is_none(),
        "unpinned host yields None"
    );
    // No implicit cross sysroot may be taken from the host's home.
    env.home = None;
    assert!(
        super::sdk_identity_for(&env, LINUX_HOST, "x86_64-unknown-linux-gnu").is_none(),
        "cross-target without pinned sysroot must yield None, never host LinuxHost"
    );
    let cross_root = cross_sysroot();
    env.target_sysroot_env = Some(cross_root.path().to_str().expect("utf8 cross root"));
    assert!(
        matches!(
            super::sdk_identity_for(&env, LINUX_HOST, "x86_64-unknown-linux-gnu"),
            Some(NativeSysrootId::Pinned(_))
        ),
        "cross-target with BLAZE_SYSROOT_X86_64_UNKNOWN_LINUX_GNU must key by NativeSysrootId::Pinned"
    );

    // Commands that did not resolve a Linux host sysroot leave `env.linux_sysroot = Ok(None)`:
    // `linux_native_setting_for_env` MUST refuse immediately without touching `/usr/include`.
    let frame = bstd::mem::Frame::new(bstd::mem::Tag::Other).expect("frame");
    let deferred_err = super::linux_native_setting_for_env(
        "/nonexistent-home",
        Ok(None),
        LINUX_HOST,
        blaze_own::testing::heap().alloc(),
        &frame,
    )
    .expect_err("deferred Ok(None) linux_sysroot must skip native setting construction");
    assert!(
        deferred_err.contains("Linux host sysroot was not resolved"),
        "unexpected deferred error: {deferred_err}"
    );
}

/// The refusal a native script fails with when the command has no SDK is the resolution's own
/// words: what was tried and how to set `SDKROOT`, never "SDKROOT is not set" alone (the old
/// refusal, which stopped tempo's check on a plain shell). Prints "refusal names both".
#[test]
fn scripts_no_sdk_refusal_names_both_attempts() {
    use blaze_apple_sdk::{SdkRefused, XcrunFailed};
    let refused = SdkRefused::Neither { xcrun: XcrunFailed::Exited { status: 1, said: "xcrun: error: invalid active developer path" } };
    let words = format!("{refused}");
    assert!(words.contains("SDKROOT is not set, and `xcrun --sdk macosx --show-sdk-path` exited with status 1"), "{words}");
    assert!(words.contains("export SDKROOT="), "{words}");
    println!("refusal names both");
}

fn cross_sysroot() -> blaze_core::temp::TempDir {
    let root = blaze_core::temp::TempDir::for_test("blaze-script-sysroot-");
    std::fs::create_dir(root.path().join("include")).expect("create cross include dir");
    std::fs::write(root.path().join("include/features.h"), b"#define __GLIBC__ 2\n").expect("write features.h");
    root
}

fn cross_target() -> crate::graph::TargetTriple {
    use crate::graph::TargetTriple;
    match TargetTriple::host().expect("supported host") {
        TargetTriple::X86_64UnknownLinuxGnu => TargetTriple::Aarch64UnknownLinuxGnu,
        _ => TargetTriple::X86_64UnknownLinuxGnu,
    }
}

/// A run-only CrateList, ordered by subject. Each row lists the unit, side, host-dependency
/// flag, source and the exact subjects whose records the reader takes as inputs.
fn run_names(rows: &[([u8; 32], u32, Side, bool, [u8; 32], &[[u8; 32]])]) -> crate::names::Names<'static> {
    use blaze_world::crate_list::{HEADER_LEN, NONE, RUN, VERSION};

    let heap = blaze_own::testing::heap().alloc();
    let mut list = blaze_own::Vec::new_in(blaze_own::testing::bump());
    list.resize(HEADER_LEN, 0u8);
    list[..4].copy_from_slice(b"BZCL");
    list[4..6].copy_from_slice(&VERSION.to_le_bytes());
    for entry in list[20..40].chunks_exact_mut(4) {
        entry.copy_from_slice(&NONE.to_le_bytes());
    }
    list[52..56].copy_from_slice(&u32::try_from(rows.len()).expect("runs").to_le_bytes());
    let mut count = 0u32;
    for &(subject, unit, side, host_dependency, source, producers) in rows {
        let mut row = [0u8; RUN];
        row[..32].copy_from_slice(&subject);
        row[32..36].copy_from_slice(&unit.to_le_bytes());
        row[36] = u8::from(side == Side::Macro);
        row[37] = u8::from(host_dependency);
        row[39] = super::RanAs::Native as u8;
        let len = u32::try_from(producers.len()).expect("producer count");
        row[56..60].copy_from_slice(&count.to_le_bytes());
        row[60..64].copy_from_slice(&len.to_le_bytes());
        count += len;
        row[64..96].copy_from_slice(&source);
        row[96..128].copy_from_slice(&[0x66; 32]);
        list.extend_from_slice(&row);
    }
    list[56..60].copy_from_slice(&count.to_le_bytes());
    for row in rows {
        for producer in row.5 {
            list.extend_from_slice(producer);
        }
    }
    crate::names::Names::of_list(list.into_bump_slice(), None, heap).expect("run-only crate list")
}

/// Host dependencies and macros use the host SDK even when a checked run targets a cross SDK.
#[test]
fn scripts_parts_for_places_host_producer_and_target_run_by_their_own_side() {
    use super::{NativeSysrootId, RanAs, parts, parts_for, sdk_identity_for};
    use blaze_ids::ContentId;

    const HOST: [u8; 32] = [0x11; 32];
    const TARGET: [u8; 32] = [0x22; 32];
    const MACRO: [u8; 32] = [0x33; 32];
    const SOURCE: [u8; 32] = [0x44; 32];
    let names = run_names(&[
        (HOST, 7, Side::Target, true, SOURCE, &[]),
        (TARGET, 8, Side::Target, false, SOURCE, &[]),
        (MACRO, 9, Side::Macro, false, SOURCE, &[]),
    ]);
    let cross_root = cross_sysroot();
    let host_sdk = blaze_apple_sdk::resolve(
        Some("/host-sdk"),
        || -> Result<&'static str, blaze_apple_sdk::XcrunFailed<'static>> { panic!("SDKROOT is set") },
        |_| -> Result<&'static str, blaze_apple_sdk::Unread<'static>> { Ok(r#"{"Version":"27.2"}"#) },
        |_| -> Result<&'static str, blaze_apple_sdk::Unread<'static>> {
            Ok("<key>ProductBuildVersion</key><string>26B118</string>")
        },
    )
    .expect("a deterministic host SDK identity");
    let io = bstd::io::Io::simulated(bstd::io::SimWorld::new(11, bstd::io::Limits::USUAL));
    let mut env = sim_env(&io);
    env.sdk = Ok(host_sdk);
    env.target = cross_target();
    env.target_given = true;
    env.target_sysroot_env = Some(cross_root.path().to_str().expect("utf8 cross root"));
    let host = crate::graph::TRIPLE;
    let host_id = sdk_identity_for(&env, host, host);
    let cross_id = sdk_identity_for(&env, host, env.target.as_str());
    assert!(matches!(cross_id, Some(NativeSysrootId::Pinned(_))));
    assert!(host_id != cross_id, "the control needs two different SDK identities");
    let alloc = env.heap.alloc();
    let key = |subject, sdk| {
        parts([(ContentId(subject), ContentId(SOURCE), RanAs::Native)].into_iter(), sdk, alloc)[0]
    };
    let planned = parts_for(&names, &env, alloc);
    assert_eq!(
        planned.sources.as_slice(),
        &[key(HOST, host_id), key(TARGET, cross_id), key(MACRO, host_id)],
    );
    let expected = planned.cross.expect("cross placement").expect("planned sysroot");
    assert!(Some(NativeSysrootId::Pinned(expected)) == cross_id);
    let root_path = cross_root.path().to_str().expect("cross path");
    super::verify_cross_marker(env.target.as_str(), root_path, expected, alloc).expect("unchanged marker");
    std::fs::write(cross_root.path().join("include/features.h"), b"#define __GLIBC__ 3\n").expect("change marker");
    assert!(super::verify_cross_marker(env.target.as_str(), root_path, expected, alloc).is_err());
    let changed = parts_for(&names, &env, alloc);
    assert_ne!(changed.cross.expect("cross placement").expect("changed marker"), expected);
    assert_ne!(changed.sources[1], planned.sources[1]);
    assert_eq!(changed.sources[0], planned.sources[0]);
    assert_eq!(changed.sources[2], planned.sources[2]);
    env.target = crate::graph::TargetTriple::host().expect("supported host");
    env.target_given = false;
    env.target_sysroot_env = None;
    assert_eq!(
        parts_for(&names, &env, alloc).sources.as_slice(),
        &[key(HOST, host_id), key(TARGET, host_id), key(MACRO, host_id)],
    );
    assert_ne!(key(TARGET, cross_id), key(TARGET, host_id));
}

/// A build dependency contributes a task input. Only the separate direct `links` edge
/// contributes metadata to the reader.
#[test]
fn scripts_a_build_dependency_output_is_not_turned_into_dep_metadata() {
    let alloc = blaze_own::testing::heap().alloc();
    let mut units = AVec::new_in(alloc.clone());
    // 0 reader build script; 1 reader served library; 2 real direct links producer lib;
    // 3 real direct links producer script; 4 build-dependency library; 5 build-dep script.
    units.push(unit(0, "reader", UnitKind::BuildScript, &[], None, None));
    units.push(unit(0, "reader", UnitKind::Lib, &[2], Some(0), Some("reader")));
    units.push(unit(1, "linked", UnitKind::Lib, &[], Some(3), Some("linked")));
    units.push(unit(1, "linked", UnitKind::BuildScript, &[], None, None));
    // The reader script itself has the build-dependency edge to unit 4. Unit 4's library has
    // a build script (5) with `links = "builddep"`, but that is not a links edge from reader.
    units.push(unit(2, "builddep-lib", UnitKind::Lib, &[], Some(5), Some("builddep")));
    units.push(unit(2, "builddep", UnitKind::BuildScript, &[], None, None));
    units[4].for_host = true;
    units[5].for_host = true;
    units[0].deps.push(UnitDep { name: t("builddep-lib"), unit: UnitId(4) });
    let graph = UnitGraph { units, resolver: Resolver::V2, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) };
    let reader = super::plan::RunId { unit: UnitId(0), side: Side::Target, consumer: Consumer::Checked };
    let plans = super::plan::runs(&graph, core::iter::once(reader), alloc).expect("reader plan");
    let inputs = &plans.iter().find(|row| row.id == reader).expect("reader").inputs;
    assert!(inputs.contains(&super::plan::RunId { unit: UnitId(5), side: Side::Target, consumer: Consumer::HostDependency }));

    let linked_outputs = blaze_build_script::outputs::Outputs::read(
        b"cargo::metadata=linked=yes\n",
        "/out/linked",
        blaze_build_script::instr::OutputLimits::DEFAULT,
        alloc,
    )
    .expect("linked outputs");
    let mut linked_bytes = AVec::new_in(alloc);
    linked_outputs.encode(&mut linked_bytes);
    let linked_ref = blaze_build_script::outputs::OutputsRef::open(linked_bytes.as_slice()).expect("linked record");

    let builddep_outputs = blaze_build_script::outputs::Outputs::read(
        b"cargo::metadata=secret=build-input\n",
        "/out/builddep",
        blaze_build_script::instr::OutputLimits::DEFAULT,
        alloc,
    )
    .expect("build-dep outputs");
    let mut builddep_bytes = AVec::new_in(alloc);
    builddep_outputs.encode(&mut builddep_bytes);
    let builddep_ref = blaze_build_script::outputs::OutputsRef::open(builddep_bytes.as_slice()).expect("build-dep record");

    let tree = blaze_proc_macro::script_sandbox::mem_tree(core::iter::empty::<(&str, &[u8])>(), "", None);
    let edge_rows = super::plan::links_edges_for(&graph, UnitId(0), Consumer::Checked);
    assert_eq!(edge_rows, std::vec![(UnitId(0), UnitId(3), "linked", true)]);
    let adjacency: std::vec::Vec<_> = edge_rows.into_iter().map(|(parent, script, links, direct)| {
        script_unit::LinkEdge { parent, script, links, direct }
    }).collect();
    // Even if both records are handed to the mounting step, only the links edge contributes.
    let given = [script_unit::GivenRun {
        script: UnitId(3),
        links: "linked",
        outputs: linked_ref,
        tree: tree.clone(),
        root: ScriptRoot::package(),
        direct: true,
    }, script_unit::GivenRun {
        script: UnitId(5),
        links: "builddep",
        outputs: builddep_ref,
        tree,
        root: ScriptRoot::package(),
        direct: false,
    }];

    let served = script_unit::served_links(&graph, UnitId(0), &adjacency, &given).expect("the exact links edges resolve");
    let pairs: std::vec::Vec<(&str, &str, &str)> =
        served.deps.iter().map(|dep| (dep.links, dep.key, dep.value)).collect();
    assert_eq!(pairs, [("linked", "linked", "yes")], "only a real links edge yields DEP_* metadata");
    assert_eq!(served.producers.len(), 1, "only the real links producer is served");
    assert!(
        served.producers.iter().all(|(links, _)| *links == "linked"),
        "a build-dependency task input must not be presented as a links producer"
    );

    assert_eq!(builddep_ref.metadata().next(), Some(("secret", "build-input")));
}

/// A standalone host-dependency producer must walk `links` through the `for_host` library the
/// planner selected. The same script can also have a target-side served library with different
/// links edges; the generic first-library walk must not choose that one for the host run.
#[test]
fn scripts_links_closure_for_uses_the_host_served_library() {
    let alloc = blaze_own::testing::heap().alloc();
    let mut units = AVec::new_in(alloc.clone());
    // 0 script; 1 target server (links target); 2 target links producer lib; 3 target producer
    // script; 4 host server (for_host, links host); 5 host links producer lib; 6 host producer
    // script.
    units.push(unit(0, "root", UnitKind::BuildScript, &[], None, None));
    units.push(unit(0, "root-target", UnitKind::Lib, &[2], Some(0), None));
    units.push(unit(1, "target-link", UnitKind::Lib, &[], Some(3), Some("target")));
    units.push(unit(1, "target-link", UnitKind::BuildScript, &[], None, None));
    units.push(unit(0, "root-host", UnitKind::Lib, &[5], Some(0), None));
    units.push(unit(2, "host-link", UnitKind::Lib, &[], Some(6), Some("host")));
    units.push(unit(2, "host-link", UnitKind::BuildScript, &[], None, None));
    units[4].for_host = true;
    units[5].for_host = true;
    let graph = UnitGraph { units, resolver: Resolver::V2, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) };

    assert_eq!(links_closure_for(&graph, UnitId(0), Consumer::Checked), std::vec![(UnitId(3), "target", true)]);
    assert_eq!(links_closure_for(&graph, UnitId(0), Consumer::HostDependency), std::vec![(UnitId(6), "host", true)]);

    let host_edges = super::plan::links_edges_for(&graph, UnitId(0), Consumer::HostDependency);
    let host_adjacency: std::vec::Vec<script_unit::LinkEdge<'_>> = host_edges
        .iter()
        .map(|(parent, child, links, direct)| script_unit::LinkEdge { parent: *parent, script: *child, links, direct: *direct })
        .collect();
    let target_outputs = blaze_build_script::outputs::Outputs::read(
        b"cargo::metadata=place=target\n",
        "/out/target-link",
        blaze_build_script::instr::OutputLimits::DEFAULT,
        alloc,
    )
    .expect("target outputs");
    let mut target_bytes = AVec::new_in(alloc);
    target_outputs.encode(&mut target_bytes);
    let target_ref = blaze_build_script::outputs::OutputsRef::open(target_bytes.as_slice()).expect("target record");
    let host_outputs = blaze_build_script::outputs::Outputs::read(
        b"cargo::metadata=place=host\n",
        "/out/host-link",
        blaze_build_script::instr::OutputLimits::DEFAULT,
        alloc,
    )
    .expect("host outputs");
    let mut host_bytes = AVec::new_in(alloc);
    host_outputs.encode(&mut host_bytes);
    let host_ref = blaze_build_script::outputs::OutputsRef::open(host_bytes.as_slice()).expect("host record");
    let tree = blaze_proc_macro::script_sandbox::mem_tree(core::iter::empty::<(&str, &[u8])>(), "", None);
    let given = [
        script_unit::GivenRun { script: UnitId(3), links: "target", outputs: target_ref, tree: tree.clone(), root: ScriptRoot::package(), direct: true },
        script_unit::GivenRun { script: UnitId(6), links: "host", outputs: host_ref, tree, root: ScriptRoot::package(), direct: true },
    ];
    let served = script_unit::served_links(&graph, UnitId(0), &host_adjacency, &given).expect("host adjacency validates");
    let pairs: std::vec::Vec<(&str, &str, &str)> = served.deps.iter().map(|d| (d.links, d.key, d.value)).collect();
    assert_eq!(pairs, [("host", "place", "host")], "the host job must consume the host producer, not the checked target row");
    println!("host links closure selects the for_host server");
}

#[test]
fn scripts_planned_name_of_refuses_a_missing_exact_edge_without_fallback() {
    const READER: [u8; 32] = [0x11; 32];
    const PRODUCER: [u8; 32] = [0x22; 32];
    const SOURCE: [u8; 32] = [0x33; 32];
    let reader = blaze_drive::Name::new(blaze_drive::Kind::Script, blaze_ids::ContentId(READER));
    let lookup = |host| {
        let names = run_names(&[
            (READER, 0, Side::Target, false, SOURCE, &[PRODUCER]),
            (PRODUCER, 1, Side::Target, host, SOURCE, &[]),
        ]);
        super::planned_producer_name(UnitId(1), &names, names.script_run(reader.subject).expect("reader"))
    };
    assert_eq!(lookup(false), Ok(blaze_drive::Name::new(blaze_drive::Kind::Script, blaze_ids::ContentId(PRODUCER))));
    assert_eq!(lookup(true), Err(super::MissingPlannedLinkEdge {
        reader, producer: UnitId(1), side: Side::Target, host_dependency: false,
    }));
}

/// Host and cross settings must share both the FIFO and the sequence used for run folders.
#[test]
fn native_placements_share_one_jobserver_until_the_last_run_finishes() {
    use super::SharedCommandProbes;
    let io = bstd::io::Io::sim(44);
    let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("sim context");
    let shared = blaze_own::testing::heap().shared();
    let dir = blaze_core::temp::TempDir::for_test("blaze-script-tools-");
    let work = dir.path().to_str().expect("work folder");
    let shim = dir.path().join("shim");
    std::fs::write(&shim, b"test shim").expect("write shim");
    let workers = core::num::NonZeroU32::new(3).expect("workers");
    let holder = SharedCommandProbes::new();
    let host = holder.native_tools(&cx, work, shim.to_str().expect("shim path"), workers, shared).expect("host");
    let first = host.jobs.next_run_id();
    let cross = holder.native_tools(&cx, work, shim.to_str().expect("shim path"), workers, shared).expect("cross");
    assert!(std::sync::Arc::ptr_eq(&host, &cross));
    assert_eq!(cross.jobs.tokens(), 2);
    assert_eq!(cross.jobs.next_run_id(), (first.0, first.1 + 1));
    let fifo = std::path::PathBuf::from(host.jobs.fifo());
    drop(holder);
    drop(host);
    assert!(fifo.exists());
    assert_eq!(cross.jobs.next_run_id(), (first.0, first.1 + 2));
    drop(cross);
    assert!(!fifo.exists());
}

/// A failed open is sticky only for its placement. Zero workers force the real opener
/// to refuse before it needs a shelf or SDK, even on a machine with a working toolchain.
#[test]
fn scripts_native_runner_splits_host_and_cross_placements_with_distinct_once_slots() {
    use super::{NativePlacement, ProbeErrorKind, SharedCommandProbes};
    use bstd::io::{Io, Limits, SimWorld};

    let io = Io::simulated(SimWorld::new(42, Limits::USUAL));
    let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("root sim cx");
    let host = crate::graph::TargetTriple::host().expect("supported host");
    for target in [cross_target(), host] {
        let mut env = sim_env(&io);
        env.target = target;
        env.target_given = true;
        let holder = SharedCommandProbes::new();
        let probes = holder.with_env(&env);
        let refused = |placement, workers| {
            let Err(error) = probes.native_run(&cx, workers, placement) else {
                panic!("expected a cached runner setup failure for {placement:?}");
            };
            assert_eq!(error.kind, ProbeErrorKind::NativeRunOpen);
            error
        };
        let command = NativePlacement::CommandTarget { expected: [3; 32] };
        let first = refused(command, 0);
        assert!(first.detail.as_str().contains("worker count is 0"));
        assert_eq!(holder.native_run_host.get().is_some(), target == host);
        assert_eq!(holder.native_run_target.get().is_some(), target != host);
        let second = refused(NativePlacement::Host, 0);
        assert!(holder.native_run_host.get().is_some());
        assert_eq!(holder.native_run_target.get().is_some(), target != host);
        // With a valid worker count, opening afresh could not produce the original error.
        assert_eq!(refused(NativePlacement::Host, 1).detail.as_str(), second.detail.as_str());
        assert_eq!(refused(command, 1).detail.as_str(), first.detail.as_str());
    }
}


/// The host reader must use its host producer even if a checked run exists for the
/// same script. The producer's own input is mounted upstream, without a direct DEP_* pair.
#[test]
fn scripts_host_job_on_split_graph_uses_the_host_subject_row_and_refuses_when_edge_missing() {
    let alloc = blaze_own::testing::heap().alloc();
    let mut units = AVec::new_in(alloc);
    units.push(unit(0, "reader-host", UnitKind::BuildScript, &[], None, None));
    units.push(unit(0, "reader-host", UnitKind::Lib, &[2], Some(0), None));
    units.push(unit(1, "producer-host", UnitKind::Lib, &[4], Some(3), Some("producer")));
    units.push(unit(1, "producer-host", UnitKind::BuildScript, &[], None, None));
    units.push(unit(2, "transitive", UnitKind::Lib, &[], Some(5), Some("transitive")));
    units.push(unit(2, "transitive", UnitKind::BuildScript, &[], None, None));
    for u in units.iter_mut() {
        u.for_host = true;
        u.feature_side = blaze_unit_graph::HostFeatureSide::Host;
    }
    let graph = UnitGraph { units, resolver: Resolver::V2, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) };

    const READER: [u8; 32] = [1; 32];
    const CHECKED: [u8; 32] = [2; 32];
    const HOST: [u8; 32] = [3; 32];
    const UPSTREAM: [u8; 32] = [4; 32];
    let names_for = |inputs: &[[u8; 32]]| run_names(&[
        (READER, 0, Side::Target, true, [11; 32], inputs),
        (CHECKED, 3, Side::Target, false, [12; 32], &[]),
        (HOST, 3, Side::Target, true, [13; 32], &[UPSTREAM]),
        (UPSTREAM, 5, Side::Target, true, [14; 32], &[]),
    ]);
    let names = names_for(&[CHECKED, HOST, UPSTREAM]);
    let reader = blaze_drive::Name::new(blaze_drive::Kind::Script, blaze_ids::ContentId(READER));
    let host_edges = super::plan::links_edges_for(&graph, UnitId(0), Consumer::HostDependency);
    assert_eq!(
        host_edges,
        std::vec![(UnitId(0), UnitId(3), "producer", true), (UnitId(3), UnitId(5), "transitive", false)]
    );
    let host_adjacency: std::vec::Vec<script_unit::LinkEdge<'_>> = host_edges
        .iter()
        .map(|(parent, child, links, direct)| script_unit::LinkEdge { parent: *parent, script: *child, links, direct: *direct })
        .collect();
    let record = |output: &[u8], dir: &str| {
        let outputs = blaze_build_script::Outputs::read(
            output, dir, blaze_build_script::instr::OutputLimits::DEFAULT, alloc,
        ).expect("producer outputs");
        let mut bytes = AVec::new_in(alloc);
        outputs.encode(&mut bytes);
        bytes
    };
    let records = [
        (CHECKED, record(b"cargo::metadata=role=checked\n", "/out/checked")),
        (HOST, record(b"cargo::metadata=role=host\n", "/out/host")),
        (UPSTREAM, record(b"cargo::metadata=helper=mount-me\n", "/out/transitive")),
    ];
    let mut given = AVec::new_in(alloc);
    for (script, links, direct) in links_closure_for(&graph, UnitId(0), Consumer::HostDependency) {
        let name = super::planned_producer_name(script, &names, names.script_run(reader.subject).expect("reader")).expect("planned input");
        let (_, bytes) = records.iter().find(|(subject, _)| *subject == name.subject.0).expect("producer record");
        given.push(script_unit::GivenRun {
            script, links, direct,
            outputs: blaze_build_script::OutputsRef::open(bytes.as_slice()).expect("open outputs"),
            tree: blaze_proc_macro::script_sandbox::mem_tree(core::iter::empty(), "", None),
            root: ScriptRoot::package(),
        });
    }
    let served = script_unit::served_links(&graph, UnitId(0), &host_adjacency, &given)
        .expect("host adjacency validates");
    let dep_pairs: std::vec::Vec<(&str, &str, &str)> =
        served.deps.iter().map(|d| (d.links, d.key, d.value)).collect();
    assert_eq!(dep_pairs, [("producer", "role", "host")],
        "host reader must use host producer row's metadata, not a checked row's");
    assert_eq!(served.producers.len(), 1);
    let upstream = &served.producers[0].1.upstream;
    assert_eq!(upstream.len(), 1);
    assert_eq!(upstream[0].0, "transitive");
    assert_eq!(upstream[0].1.out_dir, "/out/transitive");

    let missing = names_for(&[CHECKED, UPSTREAM]);
    let err = super::planned_producer_name(UnitId(3), &missing, missing.script_run(reader.subject).expect("reader"))
        .expect_err("the checked producer cannot replace the missing host edge");
    assert_eq!(err, super::MissingPlannedLinkEdge { reader, producer: UnitId(3), side: Side::Target, host_dependency: true });
    assert!(matches!(
        script_unit::served_links(&graph, UnitId(0), &host_adjacency, &given[1..]),
        Err(script_unit::UnitScriptError::Dependency { links, .. }) if links == "producer"
    ));
}
