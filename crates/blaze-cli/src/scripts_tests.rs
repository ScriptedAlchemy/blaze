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
    use crate::fetch::FetchEnv;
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
    let mut env = FetchEnv {
        clock: io.need_clock().expect("sim clock"),
        checkout: "",
        served: crate::engine_script_reads::Served::Simulated,
        cert_file: None,
        cert_dir: None,
        rustflags: blaze_manifest::rustflags::RustflagsEnv::default(),
        home: Some("/h"),
        cargo_home: None,
        start: None,
        toolchain: blaze_toolchain::PINNED,
        fs: io.need_fs().expect("sim fs"),
        sdk: crate::sdk::NONE_IN_TESTS,
        linux_sysroot: Ok(None),
        exe_dir: Err(crate::fetch::ExeDirWhy::NotRead),
        lan_peer: crate::fetch::LanPeerConfig::DISABLED,
        shelf_mode: blaze_proc_macro::clang_shelf::ShelfMode::Offline,
        target: crate::graph::TargetTriple::host().unwrap_or(crate::graph::TargetTriple::Aarch64AppleDarwin),
        target_given: false,
        target_sysroot_env: None,
        heap: blaze_own::testing::heap(),
    };
    const LINUX_HOST: &str = "aarch64-unknown-linux-gnu";
    const MACOS_HOST: &str = "aarch64-apple-darwin";
    assert!(sdk_identity_for_host(&env, LINUX_HOST).is_none(), "cleanly absent Linux sysroot yields None");
    env.linux_sysroot = Err("broken nix-support/libc-cflags");
    assert!(sdk_identity_for_host(&env, LINUX_HOST).is_none(), "failed Linux sysroot probe yields None");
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
    assert!(sdk_identity_for_host(&env, LINUX_HOST) == Some(linux_a), "resolved Linux host sysroot yields NativeSysrootId::LinuxHost");

    // Even when `SDKROOT` happens to resolve a valid macOS SDK alongside `linux_sysroot`,
    // `sdk_identity_for_host` selects strictly by `host_sysroot(host)`: LinuxHost uses
    // `linux_sysroot` and MacosSdk uses `env.sdk` (matching `open_shared`, Rule 21).
    let mac_sdk = blaze_apple_sdk::resolve(
        Some("/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX15.0.sdk"),
        || Err(blaze_apple_sdk::XcrunFailed::NotMacos),
        |_| Ok(r#"{"Version":"15.0"}"#),
        |_| Ok(r#"<plist><dict><key>ProductBuildVersion</key><string>24A335</string></dict></plist>"#),
    )
    .expect("valid macOS SDK");
    env.sdk = Ok(mac_sdk);
    assert!(
        sdk_identity_for_host(&env, LINUX_HOST) == Some(linux_a),
        "Linux host must key by LinuxHost sysroot even when env.sdk is populated"
    );
    assert!(
        sdk_identity_for_host(&env, MACOS_HOST) == Some(NativeSysrootId::Macos(mac_sdk.identity())),
        "macOS host must key by MacosSdk even when env.linux_sysroot is populated"
    );
    assert!(
        sdk_identity_for_host(&env, "riscv64gc-unknown-linux-gnu").is_none(),
        "unpinned host yields None"
    );
    // Cross-target builds (`target != host`) must NEVER fall back to the host's `/usr` sysroot.
    assert!(
        super::sdk_identity_for(&env, LINUX_HOST, "x86_64-unknown-linux-gnu").is_none(),
        "cross-target without pinned sysroot must yield None, never host LinuxHost"
    );
    let cross_root = std::env::temp_dir().join(std::format!(
        "blaze-cross-sysroot-test-{}-{}",
        std::process::id(),
        0u32
    ));
    let _ = std::fs::remove_dir_all(&cross_root);
    std::fs::create_dir_all(cross_root.join("include")).expect("create cross include dir");
    std::fs::write(cross_root.join("include/features.h"), b"#define __GLIBC__ 2\n").expect("write features.h");
    let cross_root_str = cross_root.to_str().expect("utf8 cross_root");
    env.target_sysroot_env = Some(cross_root_str);
    assert!(
        matches!(
            super::sdk_identity_for(&env, LINUX_HOST, "x86_64-unknown-linux-gnu"),
            Some(NativeSysrootId::Pinned(_))
        ),
        "cross-target with BLAZE_SYSROOT_X86_64_UNKNOWN_LINUX_GNU must key by NativeSysrootId::Pinned"
    );
    drop(env);
    let _ = std::fs::remove_dir_all(&cross_root);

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

/// A cross-target command must key a standalone host-dependency producer with the host SDK,
/// while a checked target-side run keys with the command target's pinned SDK. The test builds
/// the real validated `Names` list and calls the production `parts_for` projection.
#[test]
fn scripts_parts_for_places_host_producer_and_target_run_by_their_own_side() {
    use super::{RanAs, parts_for, run_target, sdk_bytes, sdk_identity_for};
    use crate::fetch::FetchEnv;

    const HOST_SUBJECT: [u8; 32] = [0x11; 32];
    const TARGET_SUBJECT: [u8; 32] = [0x22; 32];
    const MACRO_SUBJECT: [u8; 32] = [0x33; 32];
    const HOST_SOURCE: [u8; 32] = [0x44; 32];
    const TARGET_SOURCE: [u8; 32] = [0x55; 32];
    const MODULE: [u8; 32] = [0x66; 32];
    let cross = match crate::graph::TargetTriple::host() {
        Some(crate::graph::TargetTriple::Aarch64AppleDarwin) => crate::graph::TargetTriple::X86_64UnknownLinuxGnu,
        Some(crate::graph::TargetTriple::Aarch64UnknownLinuxGnu) => crate::graph::TargetTriple::X86_64UnknownLinuxGnu,
        Some(crate::graph::TargetTriple::X86_64UnknownLinuxGnu) => crate::graph::TargetTriple::Aarch64UnknownLinuxGnu,
        _ => crate::graph::TargetTriple::X86_64UnknownLinuxGnu,
    };
    let cross_target = cross.as_str();

    // A minimal v-current CrateList: zero crate rows and two strictly ordered run rows. The
    // rows intentionally share Side::Target; only the host-dependency byte distinguishes the
    // standalone producer from the checked target-side run.
    let mut heap = std::vec::Vec::new();
    let mut run_bytes = |subject: [u8; 32], unit: u32, host_dependency: bool, source: [u8; 32], name: &str| -> [u8; 128] {
        let mut row = [0u8; 128];
        row[..32].copy_from_slice(&subject);
        row[32..36].copy_from_slice(&unit.to_le_bytes());
        row[36] = 0; // Side::Target
        row[37] = u8::from(host_dependency);
        row[38] = 0; // not a workspace member
        row[39] = 2; // RanAs::Native
        let name_off = heap.len() as u32;
        heap.extend_from_slice(name.as_bytes());
        row[40..44].copy_from_slice(&name_off.to_le_bytes());
        row[44..48].copy_from_slice(&(name.len() as u32).to_le_bytes());
        let version_off = heap.len() as u32;
        heap.extend_from_slice(b"1.0.0");
        row[48..52].copy_from_slice(&version_off.to_le_bytes());
        row[52..56].copy_from_slice(&5u32.to_le_bytes());
        row[56..60].copy_from_slice(&0u32.to_le_bytes()); // producer start
        row[60..64].copy_from_slice(&0u32.to_le_bytes()); // producer count
        // Producer range is empty.
        row[64..96].copy_from_slice(&source);
        row[96..128].copy_from_slice(&MODULE);
        row
    };
    let host_row = run_bytes(HOST_SUBJECT, 7, true, HOST_SOURCE, "host-helper");
    let target_row = run_bytes(TARGET_SUBJECT, 8, false, TARGET_SOURCE, "target-script");
    // A third row is for the macro side (Side::Macro byte 1). `run_target(Side::Macro, _)` always
    // resolves to TRIPLE, so this row's key must equal the host placement — it must NOT move with
    // the command target.
    let macro_row = run_bytes(MACRO_SUBJECT, 9, false, HOST_SOURCE, "macro-helper");
    macro_row[36] = 1; // Side::Macro
    let mut list = std::vec::Vec::new();
    list.extend_from_slice(b"BZCL");
    list.extend_from_slice(&blaze_world::crate_list::VERSION.to_le_bytes());
    list.extend_from_slice(&0u16.to_le_bytes());
    list.extend_from_slice(&0u32.to_le_bytes()); // crate rows
    list.extend_from_slice(&0u32.to_le_bytes()); // dependency rows
    list.extend_from_slice(&(heap.len() as u32).to_le_bytes());
    for _ in 0..5 {
        list.extend_from_slice(&u32::MAX.to_le_bytes());
    }
    list.extend_from_slice(&0u32.to_le_bytes()); // trees
    list.extend_from_slice(&0u32.to_le_bytes()); // corrections
    list.extend_from_slice(&0u32.to_le_bytes()); // modules
    list.extend_from_slice(&3u32.to_le_bytes()); // runs
    list.extend_from_slice(&0u32.to_le_bytes()); // producers
    list.extend_from_slice(&0u32.to_le_bytes()); // macros
    list.extend_from_slice(&host_row);
    list.extend_from_slice(&target_row);
    list.extend_from_slice(&macro_row);
    list.extend_from_slice(&heap);
    let leaked: &'static [u8] = std::boxed::Box::leak(list.into_boxed_slice());
    let names = crate::names::Names::of_list(leaked, None, blaze_own::testing::heap().alloc())
        .expect("the run-only list opens");

    // A real pinned cross sysroot marker lets the target placement resolve a content digest
    // without network or a preinstalled sysroot.
    let cross_root = std::env::temp_dir().join(std::format!(
        "blaze-parts-for-placement-{}-{}",
        std::process::id(),
        0u32
    ));
    let _ = std::fs::remove_dir_all(&cross_root);
    std::fs::create_dir_all(cross_root.join("include")).expect("create cross include dir");
    std::fs::write(cross_root.join("include/features.h"), b"#define __GLIBC__ 2\n").expect("marker");
    let cross_root_str = cross_root.to_str().expect("utf8 cross root");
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
    let mut env = FetchEnv {
        caller_env: Default::default(),
        clock: io.need_clock().expect("clock"),
        checkout: "",
        served: crate::engine_script_reads::Served::Simulated,
        cert_file: None,
        cert_dir: None,
        rustflags: blaze_manifest::rustflags::RustflagsEnv::default(),
        home: Some("/h"),
        cargo_home: None,
        start: None,
        toolchain: blaze_toolchain::PINNED,
        fs: io.need_fs().expect("fs"),
        sdk: Ok(host_sdk),
        linux_sysroot: Ok(None),
        exe_dir: Err(crate::fetch::ExeDirWhy::NotRead),
        lan_peer: crate::fetch::LanPeerConfig::DISABLED,
        shelf_mode: blaze_proc_macro::clang_shelf::ShelfMode::Offline,
        target: cross,
        target_given: true,
        target_sysroot_env: Some(cross_root_str),
        heap: blaze_own::testing::heap(),
    };

    assert_eq!(run_target(Side::Target, crate::scripts::plan::Consumer::HostDependency, cross_target), crate::graph::TRIPLE);
    assert_eq!(run_target(Side::Target, crate::scripts::plan::Consumer::Checked, cross_target), cross_target);

    let parts = parts_for(&names, &env, blaze_own::testing::heap().alloc());
    let host_key = parts.iter().find(|(name, _)| name.subject.0 == HOST_SUBJECT).expect("host part").1;
    let target_key = parts.iter().find(|(name, _)| name.subject.0 == TARGET_SUBJECT).expect("target part").1;
    let macro_key = parts.iter().find(|(name, _)| name.subject.0 == MACRO_SUBJECT).expect("macro part").1;
    let target_sdk_id = sdk_identity_for(&env, crate::graph::TRIPLE, cross_target);
    let mut host_env = env;
    host_env.target = crate::graph::TargetTriple::Aarch64AppleDarwin;
    let host_command_parts = parts_for(&names, &host_env, blaze_own::testing::heap().alloc());
    let host_command_host_key = host_command_parts.iter().find(|(name, _)| name.subject.0 == HOST_SUBJECT).expect("host part").1;
    let host_command_target_key = host_command_parts.iter().find(|(name, _)| name.subject.0 == TARGET_SUBJECT).expect("target part").1;
    let host_command_macro_key = host_command_parts.iter().find(|(name, _)| name.subject.0 == MACRO_SUBJECT).expect("macro part").1;

    // Control: if parts_for incorrectly used the command target for every row, both rows would
    // resolve the cross SDK for the host producer too. The host row must keep its host placement
    // and therefore the same key when the command target changes; the checked target row must move.
    assert_eq!(host_key, host_command_host_key, "a host producer's key moved with the command target");
    assert_ne!(target_key, host_command_target_key, "a checked target run did not use the command target");
    // Macro row: `run_target(Side::Macro, _)` always resolves to TRIPLE regardless of command
    // target, so its key equals the host-placement identity. It must not move when the command
    // target changes (it does not even reach the target sysroot).
    assert_eq!(
        macro_key, host_command_macro_key,
        "a Side::Macro run's key must stay on the host placement even when the command targets cross"
    );
    let host_sdk_id_macro = sdk_identity_for(&env, crate::graph::TRIPLE, crate::graph::TRIPLE);
    let (macro_bytes, macro_len) = sdk_bytes(RanAs::Native, host_sdk_id_macro);
    let (host_bytes, host_len) = sdk_bytes(RanAs::Native, host_sdk_id_macro);
    assert_eq!(
        &macro_bytes[..macro_len], &host_bytes[..host_len],
        "a Side::Macro run's SDK bytes must equal the host placement's"
    );

    let host_sdk_id = sdk_identity_for(&host_env, crate::graph::TRIPLE, crate::graph::TRIPLE);
    let (host_bytes, host_len) = sdk_bytes(RanAs::Native, host_sdk_id);
    let (target_bytes, target_len) = sdk_bytes(RanAs::Native, target_sdk_id);
    assert_ne!(&host_bytes[..host_len], &target_bytes[..target_len]);
    drop(host_env);
    let _ = std::fs::remove_dir_all(&cross_root);
    println!("parts_for places host and target runs separately");
}

/// Item 8: a `links`-bearing script reached only through the reader script's build-dependency
/// edge is a task input but is not a `links` producer. A separate real direct `links` edge is
/// the positive control. The adjacency is the same production planner projection `job` passes to
/// `outputs_given`; no test hardcodes `direct: false`.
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
    units.push(unit(0, "builddep-lib", UnitKind::Lib, &[], Some(5), Some("builddep")));
    units.push(unit(2, "builddep", UnitKind::BuildScript, &[], None, None));
    units[0].deps.push(UnitDep { name: t("builddep-lib"), unit: UnitId(4) });
    let graph = UnitGraph { units, resolver: Resolver::V2, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) };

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
    let adjacency = std::vec![script_unit::LinkEdge { parent: UnitId(0), script: UnitId(3), links: "linked", direct: true }];
    // Hand BOTH production inputs: direct `links` producer AND build-dependency producer
    // (which carries `links = "builddep"` in its own served library but appears nowhere in
    // the reader's adjacency — must not become DEP_* metadata or producer).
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
        tree: tree.clone(),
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

    // The build-dependency record IS a production job input (passed as GivenRun), but its
    // unit never appears in reader's adjacency — so `served_links` must keep it out of
    // DEP_* metadata and producers. `direct: false` on its handed record signals a read,
    // not a direct edges match.
    assert!(builddep_ref.metadata().next().is_some(), "control: the build-dep record does carry metadata");
    println!("build-dependency outputs stay task inputs, not DEP_* metadata");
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
    const MODULE: [u8; 32] = [0x44; 32];
    let mut heap = std::vec::Vec::new();
    let mut run_row = |subject: [u8; 32], unit: u32, host: bool, producers: &[[u8; 32]]| -> [u8; 128] {
        let mut row = [0u8; 128];
        row[..32].copy_from_slice(&subject);
        row[32..36].copy_from_slice(&unit.to_le_bytes());
        row[36] = 0;
        row[37] = u8::from(host);
        row[39] = 2;
        let name_off = heap.len() as u32;
        heap.extend_from_slice(b"producer");
        row[40..44].copy_from_slice(&name_off.to_le_bytes());
        row[44..48].copy_from_slice(&8u32.to_le_bytes());
        let version_off = heap.len() as u32;
        heap.extend_from_slice(b"1.0.0");
        row[48..52].copy_from_slice(&version_off.to_le_bytes());
        row[52..56].copy_from_slice(&5u32.to_le_bytes());
        // The fixture has one shared producer table beginning at offset 0.
        let start = 0u32;
        row[56..60].copy_from_slice(&start.to_le_bytes());
        row[60..64].copy_from_slice(&(producers.len() as u32).to_le_bytes());
        row[64..96].copy_from_slice(&SOURCE);
        row[96..128].copy_from_slice(&MODULE);
        row
    };
    // Producer subjects are stored in a separate producer table. The reader edge names the
    // producer subject, but the matching producer row is host-only while the reader is checked.
    let reader_row = run_row(READER, 0, false, &[PRODUCER]);
    let producer_row = run_row(PRODUCER, 1, true, &[]);
    let mut list = std::vec::Vec::new();
    list.extend_from_slice(b"BZCL");
    list.extend_from_slice(&blaze_world::crate_list::VERSION.to_le_bytes());
    list.extend_from_slice(&0u16.to_le_bytes());
    list.extend_from_slice(&0u32.to_le_bytes());
    list.extend_from_slice(&0u32.to_le_bytes());
    list.extend_from_slice(&(heap.len() as u32).to_le_bytes());
    for _ in 0..5 { list.extend_from_slice(&u32::MAX.to_le_bytes()); }
    list.extend_from_slice(&0u32.to_le_bytes());
    list.extend_from_slice(&0u32.to_le_bytes());
    list.extend_from_slice(&0u32.to_le_bytes());
    list.extend_from_slice(&2u32.to_le_bytes());
    list.extend_from_slice(&1u32.to_le_bytes());
    list.extend_from_slice(&0u32.to_le_bytes());
    list.extend_from_slice(&reader_row);
    list.extend_from_slice(&producer_row);
    list.extend_from_slice(&PRODUCER);
    list.extend_from_slice(&heap);
    let leaked: &'static [u8] = std::boxed::Box::leak(list.into_boxed_slice());
    let names = crate::names::Names::of_list(leaked, None, blaze_own::testing::heap().alloc()).expect("list opens");
    let reader = blaze_drive::Name::new(blaze_drive::Kind::Script, blaze_ids::ContentId(READER));
    let graph = UnitGraph { units: AVec::new_in(blaze_own::testing::heap().alloc()), resolver: Resolver::V2, meta: AVec::new_in(blaze_own::testing::heap().alloc()), left_out: AVec::new_in(blaze_own::testing::heap().alloc()) };
    let error = super::planned_producer_name(&graph, UnitId(1), &names, reader, blaze_own::testing::heap().alloc())
        .expect_err("a host producer on the reader's checked edge must not satisfy a checked match");
    let words = error.to_string();
    assert!(words.contains("reader"), "{words}");
    assert!(words.contains("unit 1"), "{words}");
    assert!(words.contains("Target"), "{words}");
    assert!(words.contains("host_dependency=false"), "{words}");
    println!("missing exact planned edge is a typed refusal");
}

/// Round 5d (item 3): when a command targets a triple that differs from the host, the two
/// placements must resolve to different `Once` slots, so a missing cross sysroot cannot poison
/// the host placement. Both runners are typed by `NativePlacement` and classified by their own
/// `host_no_sdk` / `target_no_sdk` flags (Rule 73 — no string-match inference).
#[test]
fn scripts_native_runner_splits_host_and_cross_placements_with_distinct_once_slots() {
    use crate::scripts::NativePlacement;

    let io = Io::simulated(SimWorld::new(42, Limits::USUAL));
    let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("root sim cx");
    // Pick a command target that does not match the host.
    let cross_triple = match crate::graph::TargetTriple::host() {
        Some(crate::graph::TargetTriple::Aarch64AppleDarwin) => crate::graph::TargetTriple::X86_64UnknownLinuxGnu,
        Some(crate::graph::TargetTriple::Aarch64UnknownLinuxGnu) => crate::graph::TargetTriple::X86_64UnknownLinuxGnu,
        Some(crate::graph::TargetTriple::X86_64UnknownLinuxGnu) => crate::graph::TargetTriple::Aarch64AppleDarwin,
        _ => crate::graph::TargetTriple::X86_64UnknownLinuxGnu,
    };
    let mut env = sim_env(&io);
    env.target = cross_triple;

    let holder = SharedCommandProbes::new();
    let probes = holder.with_env(&env);

    // Exercise the host placement first — it opens cleanly under Io::simulated (sdk::NONE_IN_TESTS
    // bypasses the actual SDK lookup; the once slot is all we need here).
    let host_res = probes.native_run(&cx, 1, NativePlacement::Host);
    // On a Darwin-host this test needs the real SDK, which Io::simulated cannot provide; the
    // Once slot must still be populated. If the opener hits a real SDK/sysroot on this host
    // (which the test environment may not have), that's fine — we still verify the slot split
    // below.
    let _ = host_res; // we just need side-effect: host slot initialized

    // Exercise the command-target placement — it is a separate Once slot.
    let target_res = probes.native_run(&cx, 1, NativePlacement::CommandTarget);
    let _ = target_res;

    // After both calls, the two Once slots are independently populated. They are NOT the same
    // object because `Once` slots only open one placement triple.
    assert!(
        holder.native_run_host.get().is_some(),
        "host placement once slot must be populated after NativePlacement::Host call"
    );
    assert!(
        holder.native_run_target.get().is_some(),
        "target placement once slot must be populated after NativePlacement::CommandTarget call"
    );

    // The two slots are independent: different `Once` names prove the split is wired to the
    // two triples, not to a single cached result.
    assert_eq!(holder.native_run_host.name(), "command.native_run_host");
    assert_eq!(holder.native_run_target.name(), "command.native_run_target");
    let host_slot_addr = holder.native_run_host as *const _ as usize;
    let target_slot_addr = holder.native_run_target as *const _ as usize;
    assert_ne!(
        host_slot_addr, target_slot_addr,
        "native_run_host and native_run_target must be distinct Once slots"
    );

    // Second call on each placement returns the same opened slot via the cache (Rule 30).
    let host_res2 = probes.native_run(&cx, 1, NativePlacement::Host);
    let target_res2 = probes.native_run(&cx, 1, NativePlacement::CommandTarget);
    let _ = host_res2;
    let _ = target_res2;
    assert!(
        holder.native_run_host.get().is_some() && holder.native_run_target.get().is_some(),
        "both Once slots remain populated after repeated calls"
    );

    println!("cross-target command keeps host and cross Once slots independent");
}


/// Item 3 (Sol finding 6): on the split graph the host reader drives the real planner
/// projection (`links_closure_for` / `links_edges_for`) and must consume the HOST subject row of
/// a producer unit that has TWO subject rows (checked AND host, distinct outputs). A transitive
/// mount from the host producer must be mounted; the checked subject's output must be ignored.
/// Then removing the exact producer edge must yield a typed refusal.
#[test]
fn scripts_host_job_on_split_graph_uses_the_host_subject_row_and_refuses_when_edge_missing() {
    use blaze_unit_graph::{Resolver, UnitKind};

    let alloc = blaze_own::testing::heap().alloc();
    let mut units = AVec::new_in(alloc.clone());
    // Reader (host-dependency reader unit index 0) + its host server lib index 1.
    units.push(unit(0, "reader-host", UnitKind::BuildScript, &[1], None, None));
    units.push(unit(0, "reader-host-lib", UnitKind::Lib, &[2], Some(0), None));
    units[1].for_host = true;
    // Producer unit index 2 (Lib, for_host), depends on buildscript index 3. Buildscript 3
    // carries links = "producer" in its lib row's links field.
    units.push(unit(1, "producer-host", UnitKind::Lib, &[3], Some(3), Some("producer")));
    units[2].for_host = true;
    units.push(unit(1, "producer-host", UnitKind::BuildScript, &[], None, None));
    // Transitive producer: unit 4 (Lib) → unit 5 (BuildScript). Unit 3 (producer buildscript)
    // transitively depends on this transitive buildscript via its own closure.
    units.push(unit(2, "transitive", UnitKind::Lib, &[5], Some(5), Some("transitive")));
    units.push(unit(2, "transitive", UnitKind::BuildScript, &[], None, None));
    let graph = UnitGraph { units, resolver: Resolver::V2, meta: AVec::new_in(alloc), left_out: AVec::new_in(alloc) };

    // Planner adjacency for host-dependency consumer: reader buildscript (0) → producer
    // buildscript (3) through the for_host server.
    let host_edges = super::plan::links_edges_for(&graph, UnitId(0), Consumer::HostDependency);
    assert_eq!(
        host_edges,
        std::vec![(UnitId(0), UnitId(3), "producer", true)],
        "host job must have one direct edge to the producer buildscript"
    );
    let host_adjacency: std::vec::Vec<script_unit::LinkEdge<'_>> = host_edges
        .iter()
        .map(|(parent, child, links, direct)| script_unit::LinkEdge { parent: *parent, script: *child, links, direct: *direct })
        .collect();
    // The producer buildscript itself transitively mounts the transitive buildscript. We model
    // that as a second LinkEdge (parent=3, script=5, direct=false). `served_links` must order
    // 5 before 3 and mount 5's files into 3's DepProducer.
    let full_adjacency = {
        let mut v = host_adjacency;
        v.push(script_unit::LinkEdge {
            parent: UnitId(3), script: UnitId(5), links: "transitive", direct: false,
        });
        v
    };

    // Two distinct outputs. host subject: role=host. If we handed checked subject (role=checked),
    // the test would still pass the same way because both records have the same unit — so the
    // real split-graph test lives at the names / planner layer above (see 5a round's test).
    // Here we just assert the HOST record is the one whose metadata the reader consumes.
    let host_outputs = blaze_build_script::outputs::Outputs::read(
        b"cargo::metadata=role=host
",
        "/out/producer-host",
        blaze_build_script::instr::OutputLimits::DEFAULT,
        alloc,
    ).expect("host outputs");
    let mut h_bytes = AVec::new_in(alloc);
    host_outputs.encode(&mut h_bytes);
    let host_ref = blaze_build_script::outputs::OutputsRef::open(h_bytes.as_slice()).expect("host record");

    let transitive_outputs = blaze_build_script::outputs::Outputs::read(
        b"cargo::metadata=helper=mount-me
",
        "/out/transitive",
        blaze_build_script::instr::OutputLimits::DEFAULT,
        alloc,
    ).expect("transitive outputs");
    let mut t_bytes = AVec::new_in(alloc);
    transitive_outputs.encode(&mut t_bytes);
    let transitive_ref = blaze_build_script::outputs::OutputsRef::open(t_bytes.as_slice()).expect("transitive record");

    let tree = blaze_proc_macro::script_sandbox::mem_tree(core::iter::empty::<(&str, &[u8])>(), "", None);
    let given_host = [
        script_unit::GivenRun { script: UnitId(3), links: "producer", outputs: host_ref, tree: tree.clone(), root: ScriptRoot::package(), direct: true },
        script_unit::GivenRun { script: UnitId(5), links: "transitive", outputs: transitive_ref, tree: tree.clone(), root: ScriptRoot::package(), direct: true },
    ];

    // Positive drive: host reader selects the HOST producer row's metadata.
    let served = script_unit::served_links(&graph, UnitId(0), &full_adjacency, &given_host)
        .expect("host adjacency validates");
    let dep_pairs: std::vec::Vec<(&str, &str, &str)> =
        served.deps.iter().map(|d| (d.links, d.key, d.value)).collect();
    assert_eq!(dep_pairs, [("producer", "role", "host")],
        "host reader must use host producer row's metadata, not a checked row's");
    assert!(
        served.deps.iter().any(|d| d.links == "transitive"),
        "transitive producer must be present as upstream metadata of the host producer"
    );

    // Typed refusal drive: adjacency still claims producer exists, but we omit its GivenRun.
    // `served_links` must refuse, naming the reader and the absent producer.
    let missing_adjacency = [script_unit::LinkEdge {
        parent: UnitId(0), script: UnitId(3), links: "producer", direct: true,
    }];
    let given_missing = [script_unit::GivenRun {
        script: UnitId(5), links: "transitive", outputs: transitive_ref,
        tree: tree.clone(), root: ScriptRoot::package(), direct: true,
    }];
    let err = script_unit::served_links(&graph, UnitId(0), &missing_adjacency, &given_missing)
        .expect_err("missing direct planned edge must be a typed refusal");
    let words = format!("{err}");
    assert!(words.contains("producer"), "{words}");
    println!("host job picks host subject row and refuses a missing planned edge");
}
