//! A crate's deferred C requests run before the program's image is made (design A, c.md D174;
//! `run` and `test` only: `check` never reaches here, so a check after a run runs nothing).
//!
//! A build script runs with its C compiles DEFERRED (spawn_route.rs `Route::Deferred`): each
//! `cc`/`ar` it spawned is answered "exit 0" and kept in its record (`OutputsRef::c_requests`),
//! with the `OUT_DIR` state it saw. The record is the same for `check`, `run` and `test`, so the
//! mode joins no script key. The link takes no deferred record (blaze-ladder natives.rs
//! `DeferredC`). [`built_for`] turns one into the record the link takes: the script's outputs
//! with the requests run, their archives stored files of the home's file area.
//!
//! 1. ONE GET: the BUILT record's key (blaze-build-script c_tasks_built.rs `built_key`) is the
//!    script's out, the toolchain (the shelf's digest, the SDK's identity, the target), the
//!    package's pinned files (its fetch pack or its checked checkout snapshot)
//!    and the archives the crate asks for. A hit is the outputs the
//!    link takes, read in place: nothing is laid, planned or compiled.
//! 2. On a miss, the package is laid from those files (`<work>/pkg/<digest>`, made once and
//!    renamed into place) and blaze-proc-macro native_c_tasks.rs `run_tasks` plans, looks up,
//!    compiles in parallel (one worker per command worker, each compile under the Seatbelt
//!    grant of a native C task with its own deadline), records and archives. Its assumptions
//!    are discharged there too. Then the built record is put.
//!
//! The ScriptIn the image takes is the built one: its out is the built record's key, so the
//! image's key (engine_native.rs `image_key`) moves with every input above, and a deferred
//! record never reaches the link.
//!
//! A checkout package is captured from the command's open checkout when its C requests need it.
//! Its files must agree with the check's overlapping file reads. A miss lays the exact captured
//! bytes named by the digest, and the compiler reads that immutable directory. The check's
//! layout does not read this snapshot, and objects keep their own source and header keys.
//!
//! The capture uses the same package exclusions and content digest as the check's leaf table; a
//! miss lays those exact captured bytes under `<work>/pkg/<hex>`.
//!
//! Not yet, each refused by name ([`CTaskWhy`]):
//! - a toolchain crate with deferred C requests (`Place::Toolchain`).
//!
//! A `links` dependency's trees a request names (c_tasks.rs `dep_roots`: librocksdb-sys reads
//! lz4-sys's and zstd-sys's) are laid read-only beside the package: a producer's `OUT_DIR` as its
//! own C step left it (its process tree's headers included; its C runs first, [`Producers`]),
//! by the content of its files (`<work>/dep/<digest>`, [`dep_out`]), its served tree
//! (`/deps/<links>`) from its pinned files; each joins the built key by its digest.
//!
//! Process-tree requests (tikv-jemalloc-sys's `sh configure`, `make`) run as one task before
//! the compiles (native_c_tasks.rs `ShelfTree`, blaze-build-script c_tasks_tree.rs): the host
//! tools the table grants the crate and the OS build join the built key
//! (`tree_tools_digest`).
//!
//! FLOOR (rule 67): a hit costs one hash of the key's inputs and one get; the floor of a miss
//! is clang's own time on the misses spread over the workers, plus laying the package once.

use core::fmt::{self, Display};
use core::sync::atomic::{AtomicU64, Ordering};

use blaze_build_script::c_tasks::{self, CStore, CompilerKind, GuestRoots, StoreFailed, Toolchain};
use blaze_build_script::c_tasks_built::{self, Pinned, Report};
use blaze_build_script::dep_paths::DEPS_ROOT;
use blaze_build_script::outputs::OutputsRef;
use blaze_drive::Key;
use blaze_ids::{ContentId, Hasher};
use blaze_own::{AString, AVec, Alloc, BTreeMap, String, Vec};
use blaze_proc_macro::clang_shelf::{
    EnsureClangShelfOpts, ShelfMode, TlsCertPlaces, ensure_clang_shelf, resolve_shelf_paths,
};
use blaze_proc_macro::native_c::Laid;
use blaze_proc_macro::native_c_tasks::{self, COMPILE_DEADLINE, CTasksSetting};
use blaze_proc_macro::native_setting::{
    LinuxLinkInputs, OwnedNativeSetting, command_native_setting_for_linux_pinned,
    command_native_setting_with_link,
};
use blaze_text::{PutDisplay as _, Writes as _};
use blaze_text::Code;
use blaze_world::crate_list::CrateList;
use bstd::cx::Cx;
use bstd::mem::Frame;

use crate::CliError;
use crate::body_types::{PackDirs, PackHome, open_row};
use crate::engine_native::ScriptIn;
use crate::run_ids::{CrateTable, Place};
use crate::store::Store;

/// The native work folder's command name (`<home>/<native work>/c-tasks`): task folders, laid
/// packages and laid `OUT_DIR` states.
const WORK: &str = "c-tasks";

/// Per-process sequence number so concurrent snapshot staging directories never collide.
static SNAPSHOT_PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// Derives the pinned clang shelf's **verified installed tree identity v2** for arms that only
/// have the archive identity (`archive_compiler`) in hand (PinnedCross, PinnedDarwin).
///
/// Strategy, because the shelf's pinned v1 digest only covers the Linux shelf today
/// (`pins/clang.json.shelf_trees.aarch64-unknown-linux-gnu`):
/// - On a Linux host with a pinned sysroot for `host`, we verify the shelf by v1 pin first, then
///   derive v2 from the confirmed on-disk tree (strongest integrity, matches Pinned arm).
/// - On any other host (macOS for PinnedDarwin, or Linux with no pinned sysroot row), `ensure_clang_shelf`
///   has already unpacked the shelf from a SHA-256-verified archive (archive_compiler is that
///   SHA-256); we derive v2 directly from that on-disk tree as its post-unpack identity. A
///   second caller unpacking a different archive to the same folder name under a different
///   archive hash produces a different v2 here because the bytes differ. The archive_compiler
///   still folds into the key as an extra layer (item 7's "changed install" cannot reuse
///   records).
fn verify_shelf_v2_on_demand<'a>(
    home: &str,
    host: &'a str,
    alloc: Alloc<'a>,
) -> Result<[u8; 32], blaze_proc_macro::native_setting::NativeSettingError<'a>> {
    let shelf_path = blaze_proc_macro::native_setting::resolve_shelf_path(home, host, alloc)?;
    if let Ok(roots) = blaze_proc_macro::native_setting::verify_linux_pinned_roots(home, host, alloc) {
        return Ok(roots.shelf_v2());
    }
    // Fallback (on macOS Apple host or Linux host without a pinned sysroot row): derive v2 from
    // the archive-verified on-disk shelf directly.
    let v2 = blaze_proc_macro::native_setting::tree_digest_v2_of(&shelf_path, alloc)
        .map_err(|error| blaze_proc_macro::native_setting::NativeSettingError::PinnedTree {
            path: blaze_own::String::from_str_in(&shelf_path, alloc),
            error,
        })?;
    Ok(v2)
}

/// The exact compiler identity folded into every pinned C-task key: the archive digest and the
/// complete installed-tree v2 digest. Keeping this composition in one tested function proves
/// the three pinned arms key the same two inputs rather than duplicating a hash order.
pub(crate) fn pinned_compiler_identity(archive_compiler: [u8; 32], installed_tree_v2: [u8; 32]) -> [u8; 32] {
    let mut compiler = Hasher::new("blaze-cli pinned native compiler tree 2");
    compiler.update(&archive_compiler);
    compiler.update(&installed_tree_v2);
    compiler.finish().0
}

/// The guest spellings of the folders no request names: the SDK (a wasm script is given no
/// `SDKROOT`) and the shelf. They show only in the prefix maps, so in no output of two
/// checkouts differently (rule 25).
const GUEST_SDK: &str = "/sdk";
const GUEST_SDK_EXTRA: &str = "/sdk-headers";
const GUEST_SDK_LIB: &str = "/sdk-lib";
const GUEST_SDK_RPATH: &str = "/sdk-rpath";
const GUEST_SHELF: &str = "/toolchain/clang";
/// The folder every crate's guest `OUT_DIR` is under (blaze-build-script env.rs).
const GUEST_BUILDS: &str = "/target/debug/build";

/// Why a crate's deferred C requests gave no built record: each names the crate (rule 19).
#[derive(Debug)]
pub(crate) enum CTaskWhy<'w> {
    /// Its `Script` payload is no outputs record.
    Outputs,
    /// Its files can change (`why`): no pinned key, and no pack to lay.
    NotPinned { why: &'static str },
    /// The C toolchain could not be set up (the shelf, the SDK, the work folder, the file
    /// area): the words name the folder.
    Setup { words: &'w str },
    /// Its pack could not be opened, or laid as its package's folder.
    Lay { words: &'w str },
    /// The tasks failed: a compile, an assumption, a refusal (native_c_tasks.rs `TasksError`).
    Tasks { words: &'w str },
    /// The built outputs could not be made or put.
    Built { words: &'w str },
}

impl fmt::Display for CTaskWhy<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CTaskWhy::Outputs => write!(f, "its build script's record is no outputs record"),
            CTaskWhy::NotPinned { why } => write!(f, "its deferred C requests are not run yet: {why} (native_runner_c.rs)"),
            CTaskWhy::Setup { words } => write!(f, "the C toolchain could not be set up: {words}"),
            CTaskWhy::Lay { words } => write!(f, "its package could not be laid for its compiles: {words}"),
            CTaskWhy::Tasks { words } => write!(f, "{words}"),
            CTaskWhy::Built { words } => write!(f, "its built record: {words}"),
        }
    }
}

/// One crate's report line (`blaze: C of <package>: ...`): the request count per crate, and
/// what ran.
pub(crate) struct Said<'a> {
    pub(crate) package: &'a str,
    pub(crate) report: &'a Report,
}

impl fmt::Display for Said<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Said { package, report } = self;
        if report.built_hit {
            return write!(f, "blaze: C of {package}: {} requests, found built (one get)", report.requests);
        }
        write!(
            f,
            "blaze: C of {package}: {} requests, {} objects ({} found, {} compiled), {} assumptions, {} archives ({} made, {} bytes), {} ms",
            report.requests,
            report.planned,
            report.found,
            report.compiled,
            report.assumed,
            report.archives,
            report.archives_made,
            report.archive_bytes,
            report.ms
        )
    }
}

/// Deferred Linux host sysroot resolver (backed by `LazySdk`'s `OnceCell`), invoked only when a
/// crate actually has deferred C requests so pure-Rust `run`/`test`/`export` never probes host
/// compiler wrappers.
pub(crate) type LinuxSysrootResolver<'e> = &'e (dyn Fn() -> Result<Option<crate::sdk::LinuxHostSysroot<'e>>, crate::sdk::LinuxSysrootError<'e>> + 'e);

/// Target C library sysroot for [`CTasks`]: the pinned Linux profile by default, an Apple SDK,
/// or an explicitly selected Linux host profile resolved only on first C-task demand.
/// Target C library sysroot for [`CTasks`]: native macOS Apple SDK, pinned Darwin cross-sysroot,
/// lazy Linux host sysroot resolver, or a pinned non-Darwin cross-sysroot.
#[derive(Clone, Copy)]
pub(crate) enum TargetSdk<'e> {
    Pinned,
    Macos(blaze_apple_sdk::Sdk<'e>),
    PinnedDarwin(blaze_apple_sdk::Sdk<'e>),
    LinuxHost(LinuxSysrootResolver<'e>),
    PinnedCross { env_override: Option<&'e str> },
}

/// Target sysroot identity bytes hashed into `Toolchain::sdk` and `Setup::sdk_digest`.
#[derive(Clone, Copy)]
enum SdkKey {
    Pinned([u8; 32]),
    Macos([u8; blaze_apple_sdk::SdkId::KEY_LEN]),
    LinuxHost([u8; 32]),
}

impl SdkKey {
    fn as_bytes(&self) -> &[u8] {
        match self {
            SdkKey::Pinned(bytes) => bytes,
            SdkKey::Macos(bytes) => bytes,
            SdkKey::LinuxHost(bytes) => bytes,
        }
    }
}

/// Retained Linux host sysroot resolution inputs + initial 32-byte content digest so deferred C
/// compilation and process-tree execution revalidate that the live host sysroot did not mutate
/// before committing any records under the keyed `Setup::sdk_digest` (Rule 21, Rule 25).
struct LinuxSysrootPin {
    dir: AString<'static>,
    lib_dir: Option<AString<'static>>,
    dynamic_linker: Option<AString<'static>>,
    rpaths: AVec<'static, AString<'static>>,
    expected_digest: [u8; 32],
}

impl LinuxSysrootPin {
    fn verify_unchanged<'a>(
        &self,
        host: &str,
        alloc: Alloc<'a>,
    ) -> Result<(), blaze_proc_macro::native_setting::NativeSettingError<'a>> {
        let rpaths = with alloc = alloc {
            let mut rpaths = crate::guarded::Scratch::with_capacity(self.rpaths.len());
            rpaths.extend_from_iter(self.rpaths.iter().map(|rpath| rpath.as_str()));
            rpaths
        };
        let link = LinuxLinkInputs {
            lib_dir: self.lib_dir.as_deref(),
            dynamic_linker: self.dynamic_linker.as_deref(),
            rpaths: rpaths.as_slice(),
        };
        blaze_proc_macro::native_setting::verify_linux_sysroot_unchanged(
            self.dir.as_str(),
            link,
            host,
            self.expected_digest,
            alloc,
        )
    }
}

/// The C toolchain of one command's image, set up at the first crate that has requests.
struct Setup {
    setting: OwnedNativeSetting<'static>,
    /// `<shelf>/bin/clang`, canonical (`clang-23`).
    clang: AString<'static>,
    /// The home's file area, canonical (scripts.rs `file_area`).
    area: AString<'static>,
    /// The archive identity and, on Linux, its verified installed tree.
    compiler: [u8; 32],
    sysroot: blaze_build_script::toolchain::Sysroot,
    sdk_key: SdkKey,
    sdk_digest: [u8; 32],
    linux_pin: Option<LinuxSysrootPin>,
    fs_root: bstd::fs::Dir<bstd::fs::ReadWrite>,
}

/// What [`built_for`] reads beyond one crate: handed by engine_native.rs `image_for`, for the
/// whole image. The tasks' results and the setup are held on `heap` (the command's, handed in:
/// compile results cross worker threads there, native_c_tasks.rs `CTasksSetting::heap`).
pub(crate) struct CTasks<'e, 'f> {
    home: Option<&'e str>,
    target: crate::graph::TargetTriple,
    sdk: TargetSdk<'e>,
    fs: &'f bstd::fs::Fs,
    checkout: CheckedCheckout<'e>,
    /// One source identity for a checkout package across this image's requests.
    checkout_digests: BTreeMap<AString<'static>, ContentId, Alloc<'static>>,
    workers: u32,
    heap: &'static blaze_own::Heap,
    shelf_mode: ShelfMode,
    tls: TlsCertPlaces<'e>,
    setup: Option<Setup>,
    dirs: PackDirs,
}

pub(crate) struct CheckedCheckout<'e> {
    pub(crate) root: &'e bstd::fs::Dir<bstd::fs::ReadWrite>,
    /// `None` for a pinned answer whose leaf table is no longer stored (engine_check.rs
    /// `Standing::leaves`): a checkout package's C requests are then refused, never run unchecked.
    pub(crate) leaves: Option<&'e crate::sweep::Leaves<'e>>,
}

impl<'e, 'f> CTasks<'e, 'f> {
    #[expect(clippy::too_many_arguments, reason = "command-edge capability bundle for deferred C/asm tasks")]
    pub(crate) fn new(
        home: Option<&'e str>,
        target: crate::graph::TargetTriple,
        sdk: TargetSdk<'e>,
        fs: &'f bstd::fs::Fs,
        workers: u32,
        heap: &'static blaze_own::Heap,
        shelf_mode: ShelfMode,
        tls: TlsCertPlaces<'e>,
        checkout: CheckedCheckout<'e>,
    ) -> CTasks<'e, 'f> {
        CTasks {
            home,
            target,
            sdk,
            fs,
            checkout,
            checkout_digests: BTreeMap::new_in(heap.alloc()),
            workers,
            heap,
            shelf_mode,
            tls,
            setup: None,
            dirs: PackDirs::default(),
        }
    }

    /// The toolchain, set up once.
    fn setup<'w>(&mut self, cx: &Cx, scratch: &'w Frame) -> Result<&Setup, CTaskWhy<'w>> {
        if self.setup.is_none() {
            self.setup = Some(set_up(cx, self.fs, self.home, self.target, self.sdk, self.shelf_mode, self.tls, self.heap, scratch)?);
        }
        Ok(self.setup.as_ref().expect("native_runner_c: set up just above"))
    }
}

/// Why native_runner_c.rs drops an error on purpose ([`bstd::error::ignored`]).
#[derive(Clone, Copy)]
enum Ignore {
    /// An error whose words the returned refusal holds.
    SaidInWords,
    /// The store's error whose words the built record's refusal holds.
    BuiltInWords,
    /// A later store failure of one C run, met after the first was kept.
    AfterFirstStore,
}

impl bstd::error::Why for Ignore {
    fn id(self) -> &'static str {
        match self {
            Ignore::SaidInWords => "said-in-words: the C tasks' refusal (`CTaskWhy::Tasks`) is returned holding this error's words, and the store's failure with them when there was one: `TasksError` borrows the run's inputs, which end here, so words are the form that outlives it",
            Ignore::BuiltInWords => "built-in-words: the built record's refusal (`CTaskWhy::Built`) is returned holding the store's error's words: every `CTaskWhy` is words by design, said by package as engine_native.rs `NativeError::CTasks`",
            Ignore::AfterFirstStore => "after-first-store: the C run's first store failure is kept (`OnCStore::failed`) and returned with the run's refusal; a later one comes after the run already fails",
        }
    }
}

fn kept<'s>(scratch: &'s Frame, words: fmt::Arguments<'_>) -> &'s str {
    crate::work::held_str(bstd::mem::format_in!(scratch, "{words}").as_str(), scratch)
}

fn kept_display<'s>(scratch: &'s Frame, prefix: Option<&str>, value: &impl Display) -> &'s str {
    let text = blaze_text::text_in(scratch, |out| {
        if let Some(p) = prefix {
            out.push_str(p);
            out.push_str(": ");
        }
        blaze_text::PutDisplay::put_display(out, value)
    });
    crate::work::held_str(text.as_str(), scratch)
}

fn kept_parts<'s>(scratch: &'s Frame, parts: &[&str]) -> &'s str {
    let text = blaze_text::text_in(scratch, |out| {
        for part in parts {
            out.push_str(part);
        }
        out
    });
    crate::work::held_str(text.as_str(), scratch)
}

#[expect(clippy::too_many_arguments, reason = "one-time C task toolchain and capability setup")]
fn set_up<'w>(
    cx: &Cx,
    fs: &bstd::fs::Fs,
    home: Option<&str>,
    target: crate::graph::TargetTriple,
    sdk: TargetSdk<'_>,
    shelf_mode: ShelfMode,
    tls: TlsCertPlaces<'_>,
    heap: &'static blaze_own::Heap,
    scratch: &'w Frame,
) -> Result<Setup, CTaskWhy<'w>> {
    let alloc: Alloc<'static> = heap.alloc();
    let Some(home) = home else {
        return Err(CTaskWhy::Setup { words: "HOME is not set, and the shelf and the work folder are beneath it" });
    };
    ensure_clang_shelf(
        EnsureClangShelfOpts { home, host: crate::graph::TRIPLE, mode: shelf_mode, tls, heap },
        None,
    )
    .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
    let archive_compiler = blaze_hex::decode_lower_array::<32>(
        resolve_shelf_paths(home, crate::graph::TRIPLE)
            .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?
            .digest
            .as_bytes(),
    )
    .map_err(|_| CTaskWhy::Setup {
        words: kept_parts(scratch, &["the pinned clang shelf is not named by its archive digest"]),
    })?;
    let (setting, sdk_key, linux_pin, compiler) = match sdk {
        TargetSdk::Pinned => {
            let (setting, roots) = command_native_setting_for_linux_pinned(home, WORK, crate::graph::TRIPLE, alloc)
                .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            let archive = blaze_hex::decode_lower_array::<32>(
                setting.shelf.as_str().rsplit('/').next().unwrap_or("").as_bytes(),
            )
            .map_err(|_| CTaskWhy::Setup {
                words: kept_parts(scratch, &["the shelf ", setting.shelf.as_str(), " is not named by its archive digest"]),
            })?;
            // The archive name identifies the downloaded input; `roots.shelf_v2()` is the
            // complete installed compiler tree identity v2 (resources, loader/runtime, negative
            // reads, root, and mode bits). Fold both so replacing an unpacked shelf without
            // changing its archive name cannot reuse C records (review D1 item 7).
            let compiler = pinned_compiler_identity(archive, roots.shelf_v2());
            (setting, SdkKey::Pinned(roots.sysroot()), None, compiler)
        }
        TargetSdk::Macos(apple_sdk) => {
            let setting = command_native_setting_with_link(
                home,
                apple_sdk.folder(),
                LinuxLinkInputs::default(),
                WORK,
                crate::graph::TRIPLE,
                alloc,
            )
            .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            (setting, SdkKey::Macos(apple_sdk.identity().key()), None, archive_compiler)
        }
        TargetSdk::PinnedDarwin(apple_sdk) => {
            let id_key = apple_sdk.identity().key();
            let sha256 = blaze_sha256::digest(&id_key);
            let verified = blaze_build_script::toolchain::verify_pinned_sysroot(
                target.as_str(),
                apple_sdk.folder(),
                blaze_build_script::toolchain::PinnedSysrootSource::EnvVar,
                sha256,
                |_| Some(sha256),
            )
            .map_err(|err| CTaskWhy::Setup { words: crate::work::held_str(err.format_message(alloc).as_str(), scratch) })?;
            let setting = blaze_proc_macro::native_setting::command_native_setting_for_pinned(
                home,
                &verified,
                WORK,
                crate::graph::TRIPLE,
                alloc,
            )
            .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            // PinnedDarwin also runs the pinned clang shelf. Fold verified installed tree v2
            // into its compiler key so a changed install cannot reuse old C records under the
            // same archive name (review D1 item 7).
            let shelf_verified_v2 = verify_shelf_v2_on_demand(home, crate::graph::TRIPLE, alloc)
                .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            let compiler = pinned_compiler_identity(archive_compiler, shelf_verified_v2);
            (setting, SdkKey::Macos(id_key), None, compiler)
        }
        TargetSdk::LinuxHost(resolve) => {
            let (sdk_folder, link) = match resolve().map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })? {
                Some(sysroot) => (
                    sysroot.dir,
                    LinuxLinkInputs {
                        lib_dir: sysroot.lib_dir,
                        dynamic_linker: sysroot.dynamic_linker,
                        rpaths: sysroot.rpaths,
                    },
                ),
                None => (blaze_build_script::toolchain::LINUX_HOST_SYSROOT_DIR, LinuxLinkInputs::default()),
            };
            let setting = command_native_setting_with_link(home, sdk_folder, link, WORK, crate::graph::TRIPLE, alloc)
                .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            let bytes = blaze_hex::decode_lower_array::<32>(setting.sdk_version.as_str().as_bytes())
                .map_err(|_| CTaskWhy::Setup {
                    words: kept_parts(scratch, &["Linux host sysroot digest is malformed: ", setting.sdk_version.as_str()]),
                })?;
            let mut pin_rpaths: AVec<'static, AString<'static>> = Vec::with_capacity_in(link.rpaths.len(), alloc);
            for rpath in link.rpaths {
                pin_rpaths.push(String::from_str_in(rpath, alloc));
            }
            let pin = LinuxSysrootPin {
                dir: String::from_str_in(sdk_folder, alloc),
                lib_dir: link.lib_dir.map(|s| String::from_str_in(s, alloc)),
                dynamic_linker: link.dynamic_linker.map(|s| String::from_str_in(s, alloc)),
                rpaths: pin_rpaths,
                expected_digest: bytes,
            };
            (setting, SdkKey::LinuxHost(bytes), Some(pin), archive_compiler)
        }
        TargetSdk::PinnedCross { env_override } => {
            if env_override.is_none_or(|v| v.trim_end_matches('/').is_empty())
                && blaze_proc_macro::clang_shelf::resolve_cross_sysroot_paths(home, target.as_str()).is_ok()
            {
                blaze_proc_macro::clang_shelf::ensure_cross_sysroot(
                    blaze_proc_macro::clang_shelf::EnsureCrossSysrootOpts {
                        home,
                        target: target.as_str(),
                        mode: shelf_mode,
                        tls,
                        heap,
                    },
                    None,
                )
                .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            }
            let (path, sha256, source) = blaze_proc_macro::native_setting::resolve_verified_pinned_sysroot(
                target.as_str(),
                env_override,
                Some(home),
                alloc,
            )
            .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            let verified = blaze_build_script::toolchain::verify_pinned_sysroot(
                target.as_str(),
                path.as_str(),
                source,
                sha256,
                |_| Some(sha256),
            )
            .map_err(|err| CTaskWhy::Setup { words: crate::work::held_str(err.format_message(alloc).as_str(), scratch) })?;
            let setting = blaze_proc_macro::native_setting::command_native_setting_for_pinned(
                home,
                &verified,
                WORK,
                crate::graph::TRIPLE,
                alloc,
            )
            .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            // PinnedCross still runs a pinned clang shelf (it differs from Pinned only in its
            // target sysroot, not in its compiler). Fold the verified installed compiler-tree
            // identity v2 into its compiler key so a changed install cannot reuse old C records
            // under the same archive name (review D1 item 7).
            let shelf_verified_v2 = verify_shelf_v2_on_demand(home, crate::graph::TRIPLE, alloc)
                .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, None, &e) })?;
            let compiler = pinned_compiler_identity(archive_compiler, shelf_verified_v2);
            (setting, SdkKey::Pinned(sha256), None, compiler)
        }
    };
    let mut clang = String::from_str_in(setting.shelf.as_str(), alloc);
    clang.push_str("/bin/clang");
    let real = std::fs::canonicalize(clang.as_str())
        .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, Some(clang.as_str()), &e) })?;
    let real = real.to_str().ok_or_else(|| CTaskWhy::Setup {
        words: kept_parts(scratch, &[clang.as_str(), ": its real path is not UTF-8"]),
    })?;
    let clang = String::from_str_in(real, alloc);
    let mut area = String::from_str_in(home, alloc);
    area.push('/');
    area.push_str(crate::scripts::STORE_UNDER_HOME);
    area.push('/');
    area.push_str(blaze_build_script::outputs::FILE_AREA);
    std::fs::create_dir_all(area.as_str())
        .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, Some(area.as_str()), &e) })?;
    let real = std::fs::canonicalize(area.as_str())
        .map_err(|e| CTaskWhy::Setup { words: kept_display(scratch, Some(area.as_str()), &e) })?;
    let real = real.to_str().ok_or_else(|| CTaskWhy::Setup {
        words: kept_parts(scratch, &[area.as_str(), ": its real path is not UTF-8"]),
    })?;
    let area = String::from_str_in(real, alloc);
    let mut digest = Hasher::new("blaze-cli c tasks sdk root 1");
    digest.update(sdk_key.as_bytes());
    let sysroot = setting.sysroot;
    let fs_root = blaze_proc_macro::record::open_fs_root(cx, fs, setting.work.as_str()).map_err(|e| {
        let text = blaze_text::text_in(scratch, |out| {
            use blaze_text::{PutDisplay as _, Writes as _};
            out.str("opening reusable C task filesystem root: ").put_display(&e)
        });
        CTaskWhy::Setup { words: crate::work::held_str(text.as_str(), scratch) }
    })?;
    Ok(Setup { setting, clang, area, compiler, sysroot, sdk_key, sdk_digest: digest.finish().0, linux_pin, fs_root })
}

/// The command's store as c_tasks' [`CStore`]; the first refusal is kept to be named.
/// When `pending` is `Some` (Linux host sysroot runs), every `put` is buffered in memory and
/// flushed to `store` ONLY AFTER post-run sysroot revalidation succeeds (Codex #4730283373), so a
/// mid-run host sysroot mutation can never persist intermediate object, path-set, or archive
/// records under the earlier SDK key (Rule 21, Rule 25).
struct OnCStore<'x, 'm, 'a> {
    store: &'x mut dyn Store<'m>,
    cx: &'x Cx,
    failed: Option<CliError>,
    pending: Option<(Alloc<'a>, AVec<'a, (ContentId, AVec<'a, u8>)>)>,
}

impl<'x, 'm, 'a> OnCStore<'x, 'm, 'a> {
    fn new(store: &'x mut dyn Store<'m>, cx: &'x Cx, buffered: bool, alloc: Alloc<'a>) -> Self {
        let pending = buffered.then(|| (alloc, Vec::new_in(alloc)));
        Self { store, cx, failed: None, pending }
    }

    /// Commits any buffered intermediate C records to `store` after post-run sysroot revalidation.
    fn flush(self) -> Result<&'x mut dyn Store<'m>, CliError> {
        let OnCStore { store, cx, failed, pending } = self;
        if let Some(store_err) = failed {
            bstd::error::ignored(store_err, Ignore::AfterFirstStore);
        }
        if let Some((_, entries)) = pending {
            for (key, bytes) in entries.iter() {
                store.put(cx, Key(*key), bytes.as_slice())?;
            }
        }
        Ok(store)
    }

    /// Drops buffered C records without flushing and explicitly records any stashed store error.
    fn discard(self) {
        if let Some(store_err) = self.failed {
            bstd::error::ignored(store_err, Ignore::AfterFirstStore);
        }
    }

    /// Keeps `error` as the run's store failure ([`OnCStore::failed`]): the first one kept, a
    /// later one ignored by name ([`Ignore::AfterFirstStore`]), never written over the first.
    fn keep_failed(&mut self, error: CliError) {
        match self.failed {
            None => self.failed = Some(error),
            Some(_) => bstd::error::ignored(error, Ignore::AfterFirstStore),
        }
    }
}

impl CStore for OnCStore<'_, '_, '_> {
    fn get(&mut self, key: ContentId, into: &mut AVec<'_, u8>) -> Result<bool, StoreFailed> {
        into.clear();
        if let Some((_, entries)) = &self.pending
            && let Some((_, bytes)) = entries.iter().rev().find(|(k, _)| *k == key)
        {
            into.extend_from_slice(bytes.as_slice());
            return Ok(true);
        }
        match self.store.get(self.cx, Key(key)) {
            Ok(Some(held)) => {
                into.extend_from_slice(held.bytes);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) => {
                self.keep_failed(error);
                Err(StoreFailed)
            }
        }
    }

    fn put(&mut self, key: ContentId, bytes: &[u8]) -> Result<(), StoreFailed> {
        if let Some((alloc, entries)) = &mut self.pending {
            let mut copy: AVec<'_, u8> = Vec::with_capacity_in(bytes.len(), *alloc);
            copy.extend_from_slice(bytes);
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                *existing = copy;
            } else {
                entries.push((key, copy));
            }
            return Ok(());
        }
        self.store.put(self.cx, Key(key), bytes).map_err(|error| {
            self.keep_failed(error);
            StoreFailed
        })
    }
}

/// `script` of crate `r` (`package`) as the image takes it: unchanged when its record holds no
/// deferred request, else the built record's (module doc), found by its key or made now.
/// `Some(report)`: what its requests came to, for the command's line.
///
/// The archives asked for are the script's own link lines' (c_tasks.rs `script_demand`). A
/// crate's `#[link(kind = "static")]` declarations are not added yet: their kind is not named
/// outside blaze-ladder (front2 links.rs `LinkKind` is crate-private); an archive only a
/// declaration asks for is refused by the link by name (natives.rs `StaticNotFound`).
#[expect(clippy::too_many_arguments, reason = "each is one input of the crate's built record, named at the call")]
pub(crate) fn built_for<'s, 'm: 's>(
    cx: &Cx,
    c: &mut CTasks<'_, '_>,
    store: &mut dyn Store<'m>,
    list: &CrateList<'_>,
    r: usize,
    package: &'s str,
    script: ScriptIn<'m>,
    producers: &Producers<'_>,
    scratch: &'s Frame,
) -> Result<(ScriptIn<'s>, Option<Report>), CTaskWhy<'s>> {
    let cx = cx.span("native: a crate's deferred C requests");
    let Some((ran, record)) = crate::scripts::payload_parts(script.payload) else { return Err(CTaskWhy::Outputs) };
    let outputs = OutputsRef::open(record).map_err(|_| CTaskWhy::Outputs)?;
    let requests = outputs.c_requests().count() as u32;
    if requests == 0 {
        return Ok((script, None));
    }
    let package_source = PackageSource::read(&cx, list, r, c, scratch)?;
    let alloc = c.heap.alloc();
    let demand = c_tasks::script_demand(&outputs, alloc);
    let mut demand_text: AVec<'_, &str> = Vec::with_capacity_in(demand.len(), alloc);
    demand_text.extend(demand.iter().map(|d| d.as_str()));
    let (compiler, sdk_key, sysroot) = {
        let setup = c.setup(&cx, scratch)?;
        (setup.compiler, setup.sdk_key, setup.sysroot)
    };
    let toolchain = Toolchain { kind: CompilerKind::ShelfClang, compiler, sdk: sdk_key.as_bytes(), target: c.target.as_str() };
    // A crate with process-tree requests (`sh configure`, `make`): the host tools the table
    // grants it and the OS build, read and keyed once (native_c_tasks.rs `tree_tools`); their
    // digest is in the built key, so a changed tool is another built record (rule 21).
    let has_tree = outputs.c_requests().any(|text| c_tasks::is_tree(text.split('\0').next().unwrap_or("")));
    if has_tree && matches!(sysroot, blaze_build_script::toolchain::Sysroot::Pinned { .. }) {
        return Err(CTaskWhy::NotPinned { why: "Linux shell/make process trees have no pinned host-tool runtime. The pinned toolchain supports deferred C compile and archive requests" });
    }
    let erased_scratch = blaze_own::Erased::new(scratch);
    let trees = match has_tree {
        false => None,
        true => {
            let shelf = c.setup(&cx, scratch)?.setting.shelf.as_str();
            // The table's `needed_by` names PACKAGES (`tikv-jemalloc-sys`), as the script
            // runner's grant does (native_unit.rs): never the crate's name (`tikv_jemalloc_sys`,
            // which `package` is here, for messages), which matched no row (the first real run:
            // "`sh` is not a host tool the table grants this package", with `sh` in the table).
            let tools = native_c_tasks::tree_tools(list.package(r), crate::graph::TRIPLE, shelf, erased_scratch.bump())
                .map_err(|words| CTaskWhy::Setup { words: kept(scratch, format_args!("the C of {package}: its process tree's host tools: {}", words.as_str())) })?;
            Some(tools)
        }
    };
    let tree_digest = trees.as_ref().map(native_c_tasks::tree_tools_digest);
    let guest_package = bstd::mem::format_in!(scratch, "{}", list.env_facts(r).seen);
    let roots = GuestRoots { package: guest_package.as_str(), out: outputs.out_dir(), builds: GUEST_BUILDS, deps: DEPS_ROOT, sysroot: GUEST_SDK };
    // Each `links` dependency's tree the requests name (librocksdb-sys: zstd-sys's `OUT_DIR`,
    // `/deps/zstd`), found and keyed before anything is laid: a hit lays nothing.
    let named = c_tasks::dep_roots(&outputs, &roots, alloc);
    let mut graph_links: Option<AVec<'_, (AString<'_>, AString<'_>, AString<'_>)>> = None;
    let mut deps: AVec<'_, DepTree<'_, 's>> = Vec::with_capacity_in(named.len(), alloc);
    for guest in named.iter().copied() {
        deps.push(dep_tree(&cx, list, producers, guest, &mut graph_links, c, alloc, scratch)?);
    }
    let mut dep_keys: AVec<'_, (&str, [u8; 32])> = Vec::with_capacity_in(deps.len(), alloc);
    dep_keys.extend(deps.iter().map(|dep| (dep.guest, dep.digest)));
    dep_keys.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let key = c_tasks_built::built_key(script.out, &toolchain, package_source.pin(), &demand_text, &dep_keys, tree_digest);

    // One get: the built record, read in place.
    let held = store.get(&cx, Key(key)).map_err(|e| {
        let words = kept(scratch, format_args!("the store: {e}"));
        bstd::error::ignored(e, Ignore::BuiltInWords);
        CTaskWhy::Built { words }
    })?;
    if let Some(held) = held {
        let Some(payload) = c_tasks_built::open_built(held.bytes) else {
            return Err(CTaskWhy::Built { words: kept(scratch, format_args!("the record at {key:?} is no built record (c_tasks_built.rs `BUILT_MAGIC`)")) });
        };
        if built_stored_files_present(c.home, payload, alloc) {
            let report = Report { requests, built_hit: true, ..Report::default() };
            return Ok((ScriptIn { name: script.name, out: key, payload }, Some(report)));
        }
    }

    // A miss: the package laid, the tasks run, the built record put.
    let (package_dir, package_digest) = lay_package(&cx, c, list, r, &package_source, scratch)?;
    let mut sources: AVec<'_, Laid<'_>> = Vec::with_capacity_in(1 + deps.len(), alloc);
    sources.push(Laid { guest: roots.package, host: package_dir, digest: package_digest, name: "the package" });
    // Each read-only: granted read, never written (native_c.rs `Laid`).
    for dep in deps.iter() {
        let (host, name) = match &dep.source {
            DepSource::Out { script } => (lay_dep_out(c, *script, dep.digest, scratch)?, "a `links` dependency's OUT_DIR"),
            DepSource::Tree { r: producer, package } => {
                let (host, digest) = lay_package(&cx, c, list, *producer, package, scratch)?;
                if digest != dep.digest {
                    return Err(CTaskWhy::Lay { words: kept(scratch, format_args!("{}: its package laid under another digest than it was keyed by", dep.guest)) });
                }
                (host, "a `links` dependency's package")
            }
        };
        sources.push(Laid { guest: dep.guest, host, digest: dep.digest, name });
    }
    let setup = c.setup.as_ref().expect("native_runner_c: set up above");
    let setup_shelf = setup.setting.shelf.as_str();
    let sdk_name = match setup.sysroot {
        blaze_build_script::toolchain::Sysroot::MacosSdk => "the macOS SDK",
        blaze_build_script::toolchain::Sysroot::LinuxHost => "the Linux host sysroot",
        blaze_build_script::toolchain::Sysroot::Pinned { .. } => "the pinned sysroot",
    };
    let sdk_extra = setup.setting.sdk_extra.as_ref().map(|host| Laid {
        guest: GUEST_SDK_EXTRA,
        host: host.as_str(),
        digest: setup.sdk_digest,
        name: "the Linux host kernel headers",
    });
    let sdk_lib = setup.setting.sdk_lib.as_ref().map(|host| Laid {
        guest: GUEST_SDK_LIB,
        host: host.as_str(),
        digest: setup.sdk_digest,
        name: "the Linux host libc libraries",
    });
    let sdk_gcc_lib = setup.setting.sdk_gcc_lib.as_ref().map(|host| Laid {
        guest: "/sdk-gcc",
        host: host.as_str(),
        digest: setup.sdk_digest,
        name: "the Linux host GCC C++ runtime",
    });
    let sdk_rpaths = with alloc = alloc {
        let mut paths = crate::guarded::Scratch::with_capacity(setup.setting.sdk_rpaths.len());
        paths.extend_from_iter(setup.setting.sdk_rpaths.iter().map(|host| Laid {
            guest: GUEST_SDK_RPATH,
            host: host.as_str(),
            digest: setup.sdk_digest,
            name: "a Linux host libc rpath root",
        }));
        paths
    };
    let sdk_extra_reads = with alloc = alloc {
        let mut reads = crate::guarded::Scratch::with_capacity(setup.setting.sdk_extra_reads.len());
        reads.extend_from_iter(setup.setting.sdk_extra_reads.iter().map(|path| path.as_str()));
        reads
    };
    let setting = CTasksSetting {
        clang: setup.clang.as_str(),
        shelf: Laid { guest: GUEST_SHELF, host: setup_shelf, digest: setup.compiler, name: "the pinned clang's shelf" },
        sdk: Laid { guest: GUEST_SDK, host: setup.setting.sdk.as_str(), digest: setup.sdk_digest, name: sdk_name },
        sdk_extra,
        sdk_lib,
        sdk_gcc_lib,
        sdk_dynamic_linker: setup.setting.sdk_dynamic_linker.as_deref(),
        sdk_rpaths: sdk_rpaths.as_slice(),
        sdk_extra_reads: sdk_extra_reads.as_slice(),
        sysroot: setup.sysroot,
        target: c.target.as_str(),
        work: setup.setting.work.as_str(),
        area: setup.area.as_str(),
        workers: c.workers,
        deadline: COMPILE_DEADLINE,
        heap: c.heap,
        fs_root: &setup.fs_root,
    };
    if let Some(pin) = setup.linux_pin.as_ref()
        && let Err(why) = pin.verify_unchanged(crate::graph::TRIPLE, alloc)
    {
        let text = blaze_text::text_in(scratch, |out| {
            out.put_display(&why)
        });
        return Err(CTaskWhy::Built { words: crate::work::held_str(text.as_str(), scratch) });
    }
    let mut on = OnCStore::new(store, &cx, setup.linux_pin.is_some(), alloc);
    let trees = trees.unwrap_or(native_c_tasks::TreeTools { tools: &[], keys: &[], os_build: "" });
    let ran_tasks = native_c_tasks::run_tasks(&setting, package, &outputs, &sources, roots, demand_text.as_slice(), &toolchain, &trees, &mut on, alloc);
    let run = match ran_tasks {
        Ok(run) => run,
        Err(error) => {
            let OnCStore { failed, .. } = on;
            let words = match failed {
                Some(store_err) => {
                    let words = kept(scratch, format_args!("{error}: {store_err}"));
                    bstd::error::ignored(store_err, Ignore::SaidInWords);
                    words
                }
                None => kept(scratch, format_args!("{error}")),
            };
            bstd::error::ignored(error, Ignore::SaidInWords);
            return Err(CTaskWhy::Tasks { words });
        }
    };
    // Revalidate the live Linux host sysroot after deferred C/process-tree execution and BEFORE
    // flushing buffered intermediate C records or committing the built record so mid-run sysroot
    // edits cannot persist stale bytes under the earlier key (Codex #4730283373, Rule 21, Rule 25).
    if let Some(pin) = setup.linux_pin.as_ref()
        && let Err(why) = pin.verify_unchanged(crate::graph::TRIPLE, alloc)
    {
        on.discard();
        let text = blaze_text::text_in(scratch, |out| {
            out.put_display(&why)
        });
        return Err(CTaskWhy::Built { words: crate::work::held_str(text.as_str(), scratch) });
    }
    let store = on.flush().map_err(|e| {
        let text = blaze_text::text_in(scratch, |out| {
            out.str("the store: ").put_display(&e)
        });
        let words = crate::work::held_str(text.as_str(), scratch);
        bstd::error::ignored(e, Ignore::BuiltInWords);
        CTaskWhy::Built { words }
    })?;
    let built = c_tasks::built(&outputs, &run.made, &run.tree, alloc).map_err(|e| CTaskWhy::Built { words: kept(scratch, format_args!("its archives as stored files: {e:?}")) })?;
    // The built record: the magic, then a `Script` payload (how it ran, the outputs).
    let mut body: AVec<'_, u8> = Vec::new_in(alloc);
    body.push(ran as u8);
    let mut encoded = Vec::new_in(alloc);
    built.encode(&mut encoded);
    body.extend_from_slice(&encoded);
    let mut bytes = Vec::new_in(alloc);
    c_tasks_built::encode_built(&body, &mut bytes);
    store.put(&cx, Key(key), &bytes).map_err(|e| {
        let words = kept(scratch, format_args!("the store: {e}"));
        bstd::error::ignored(e, Ignore::BuiltInWords);
        CTaskWhy::Built { words }
    })?;
    let payload: &'s [u8] = scratch.alloc_slice_copy(&body);
    Ok((ScriptIn { name: script.name, out: key, payload }, Some(run.report)))
}

/// Whether every stored file referenced by a cached built-C `payload` still exists in
/// `<home>/.blaze/build-script/files/<sha256>` with its recorded length.
/// Auxiliary GC (`gc.rs`) evicts `v2/build-script/files` independently of the KV store, so a
/// built record whose archive or process-tree blob was evicted must be treated as a cache miss.
fn built_stored_files_present(home: Option<&str>, payload: &[u8], alloc: Alloc<'_>) -> bool {
    let Some((_, record)) = crate::scripts::payload_parts(payload) else {
        return false;
    };
    let Ok(outputs) = OutputsRef::open(record) else {
        return false;
    };
    let mut stored = outputs.stored();
    let Some(first) = stored.next() else {
        return true;
    };
    let Some(home) = home else {
        return false;
    };
    let mut area_folder = String::new_in(alloc);
    area_folder.push_str(home);
    area_folder.push('/');
    area_folder.push_str(crate::scripts::STORE_UNDER_HOME);
    area_folder.push('/');
    area_folder.push_str(blaze_build_script::outputs::FILE_AREA);
    let area = blaze_proc_macro::native_c::FileArea { folder: area_folder.as_str() };
    use blaze_build_script::c_tasks::{Area as _, FileRef};
    core::iter::once(first)
        .chain(stored)
        .all(|file| area.verify(FileRef { sha256: *file.sha256, len: file.len }).is_some())
}

/// What the image holds for its readers' `links` trees (engine_native.rs `image_for`): every
/// crate's script record as its script ran (`scripts`), the record each crate's C step has
/// already given (`done`: the built record when its C ran, else the run's own), and the unit
/// graph record (graph_payload.rs `Sections::graph`), whose units name each package's `links`; it
/// is decoded only when a reader names `/deps/<links>`.
///
/// THE ORDER: `image_for` runs the C step over its closure REVERSED (native_image.rs `closure`
/// is a post-order of the crate list's dependency edges, reversed), so each crate's C runs after
/// every crate it depends on; a `links` producer whose `DEP_<LINKS>_*` a reader's script read is
/// one of the reader's direct dependencies (the cargo book, "links": the metadata goes to the
/// dependents' scripts), so it is in `done` when its reader asks. One that is not is refused by
/// name ([`DepOut::NotYet`]), never laid from its deferred record. A crate whose C step fails
/// fails the image (engine_native.rs `prepare_crates`, `NativeError::CTasks`), so no reader runs
/// after it.
pub(crate) struct Producers<'p> {
    pub(crate) scripts: &'p [(usize, ScriptIn<'p>)],
    pub(crate) done: &'p [(usize, ScriptIn<'p>)],
    pub(crate) graph: &'p [u8],
}

/// One `links` dependency's tree a reader's requests name: its guest spelling, what names it
/// in the built key, and where its files come from.
struct DepTree<'d, 's> {
    guest: &'s str,
    digest: [u8; 32],
    source: DepSource<'d>,
}

enum DepSource<'d> {
    /// A producer's `OUT_DIR` (`<builds>/<name>-<config>/out`) as its C step left it: its built
    /// record's files (what its process tree made: configure's and make's headers among them).
    Out { script: ScriptIn<'d> },
    /// The tree a producer was served (`/deps/<links>`): crate `r`'s package, by its files.
    Tree { r: usize, package: PackageSource },
}

/// Why no producer's `OUT_DIR` is found for a reader's spelling ([`dep_out`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DepOut {
    /// No build script the program links ran with that `OUT_DIR`.
    NoProducer,
    /// Crate `r`'s script ran with it, and its C step has not run yet: the order broke
    /// ([`Producers`]), and its deferred record lacks what its C makes.
    NotYet { r: usize },
    /// The producer's record does not open as a script's outputs.
    Record { r: usize },
}

/// The producer of the `OUT_DIR` spelled `guest` as its C step left it, and the digest that names
/// it in a reader's built key: the record's `crate_digest` (its `OUT_DIR`, cfgs, env and files,
/// each stored file by its SHA-256), the CONTENT of what the reader is laid, not the producer's
/// key. So a producer whose C reran to equal files keeps its readers' built records, and one
/// whose files moved (a header its `configure` wrote) moves them (rule 21). Sans IO: the records
/// are read in place.
pub(crate) fn dep_out<'p>(producers: &Producers<'p>, guest: &str) -> Result<(ScriptIn<'p>, [u8; 32]), DepOut> {
    let out_dir_of = |script: &ScriptIn<'p>| crate::scripts::payload_parts(script.payload).and_then(|(_, record)| OutputsRef::open(record).ok());
    let Some(&(r, _)) = producers.scripts.iter().find(|(_, script)| out_dir_of(script).is_some_and(|opened| opened.out_dir() == guest)) else {
        return Err(DepOut::NoProducer);
    };
    let Some(&(_, built)) = producers.done.iter().find(|(at, _)| *at == r) else { return Err(DepOut::NotYet { r }) };
    let opened = out_dir_of(&built).ok_or(DepOut::Record { r })?;
    Ok((built, opened.crate_digest().0))
}

/// The producer of `guest` (c_tasks.rs `dep_roots`), keyed: an `OUT_DIR` by the script record
/// whose `OUT_DIR` it is (one per package and config), a `/deps/<links>` tree by the package
/// whose `links` it is (one per graph, the cargo book's "links"). None, or a producer whose
/// sources have no snapshot, is refused naming the spelling (rule 3).
#[expect(clippy::too_many_arguments, reason = "each is one input for locating and keying a links dep tree")]
fn dep_tree<'d, 's, 'a>(
    cx: &Cx,
    list: &CrateList<'_>,
    producers: &Producers<'d>,
    guest: &'s str,
    graph_links: &mut Option<AVec<'a, (AString<'a>, AString<'a>, AString<'a>)>>,
    c: &mut CTasks<'_, '_>,
    alloc: Alloc<'a>,
    scratch: &'s Frame,
) -> Result<DepTree<'d, 's>, CTaskWhy<'s>> {
    let lay = |what: fmt::Arguments<'_>| CTaskWhy::Lay { words: kept(scratch, what) };
    let Some(links) = guest.strip_prefix(DEPS_ROOT).and_then(|rest| rest.strip_prefix('/')) else {
        return match dep_out(producers, guest) {
            Ok((script, digest)) => Ok(DepTree { guest, digest, source: DepSource::Out { script } }),
            Err(DepOut::NoProducer) => Err(lay(format_args!("a request names `{guest}`, the OUT_DIR of no build script this program links"))),
            Err(DepOut::NotYet { r }) => Err(lay(format_args!(
                "a request names `{guest}`, the OUT_DIR of `{}`, whose C step has not run before its reader's (engine_native.rs `image_for` runs dependencies first)",
                list.name(r)
            ))),
            Err(DepOut::Record { r }) => Err(lay(format_args!("a request names `{guest}`, and the record `{}` left does not open as a script's outputs", list.name(r)))),
        };
    };
    if graph_links.is_none() {
        let decoded = blaze_unit_graph::record::decode(producers.graph, alloc).map_err(|why| lay(format_args!("the unit graph, for `{guest}`: {why:?}")))?;
        let mut rows: AVec<'a, (AString<'a>, AString<'a>, AString<'a>)> = Vec::new_in(alloc);
        for unit in decoded.graph.units.iter() {
            if let Some(of) = unit.links.as_ref() {
                rows.push((String::from_str_in(of.as_str(), alloc), String::from_str_in(unit.name.as_str(), alloc), String::from_str_in(unit.version.as_str(), alloc)));
            }
        }
        *graph_links = Some(rows);
    }
    let rows = graph_links.as_ref().map_or(&[][..], |rows| rows.as_slice());
    let Some((_, name, version)) = rows.iter().find(|(of, _, _)| of.as_str() == links) else {
        return Err(lay(format_args!("a request names `{guest}`, and no package of the graph has `links = \"{links}\"`")));
    };
    let Some(at) = (0..list.len()).find(|&at| list.package(at) == name.as_str() && list.version(at) == version.as_str()) else {
        return Err(lay(format_args!("a request names {}, but the crate list lacks {} {}", Code(guest), name.as_str(), version.as_str())));
    };
    let package = PackageSource::read(cx, list, at, c, scratch)?;
    Ok(DepTree { guest, digest: package.digest(list, at).0, source: DepSource::Tree { r: at, package } })
}

/// A producer's `OUT_DIR` laid read-only from the record its C step left ([`dep_out`]:
/// `<work>/dep/<its content digest>`, made once:
/// written beside and renamed into place), its real path.
fn lay_dep_out<'s>(c: &CTasks<'_, '_>, script: ScriptIn<'_>, key: [u8; 32], scratch: &'s Frame) -> Result<&'s str, CTaskWhy<'s>> {
    let lay = |what: fmt::Arguments<'_>| CTaskWhy::Lay { words: kept(scratch, what) };
    let hex = crate::fetch::key_hex(&ContentId(key));
    let hex = core::str::from_utf8(&hex).map_err(|_| lay(format_args!("a digest's hex is not text")))?;
    let setup = c.setup.as_ref().expect("native_runner_c: set up before a dependency is laid");
    let folder = bstd::mem::format_in!(scratch, "{}/dep/{hex}", setup.setting.work.as_str());
    let folder: &'s str = crate::work::held_str(folder.as_str(), scratch);
    if !std::fs::metadata(folder).is_ok_and(|m| m.is_dir()) {
        let (opened, area) = crate::native_image::script_outputs(script.payload, c.home).map_err(|why| lay(format_args!("a `links` dependency's record: {why:?}")))?;
        let opened = opened.with_area(&area);
        let part = bstd::mem::format_in!(scratch, "{folder}.part-{}-{}", std::process::id(), SNAPSHOT_PART_SEQ.fetch_add(1, Ordering::Relaxed));
        match std::fs::remove_dir_all(part.as_str()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(lay(format_args!("{}: {error}", part.as_str()))),
        }
        std::fs::create_dir_all(part.as_str()).map_err(|e| lay(format_args!("{}: {e}", part.as_str())))?;
        for (name, file) in opened.all_files() {
            validate_rel_path(name).map_err(|why| lay(format_args!("a `links` dependency's record names `{name}`, which is not a path under OUT_DIR: {why}")))?;
            let bytes = opened.bytes_of(file).map_err(|e| lay(format_args!("{}/{name}: {e}", opened.out_dir())))?;
            let path = bstd::mem::format_in!(scratch, "{}/{name}", part.as_str());
            if let Some((parent, _)) = path.as_str().rsplit_once('/') {
                std::fs::create_dir_all(parent).map_err(|e| lay(format_args!("{parent}: {e}")))?;
            }
            std::fs::write(path.as_str(), bytes).map_err(|e| lay(format_args!("{}: {e}", path.as_str())))?;
        }
        match std::fs::rename(part.as_str(), folder) {
            Ok(()) => {}
            Err(_) if std::fs::metadata(folder).is_ok_and(|m| m.is_dir()) => {
                std::fs::remove_dir_all(part.as_str()).map_err(|e| lay(format_args!("{}: {e}", part.as_str())))?;
            }
            Err(error) => return Err(lay(format_args!("{folder}: {error}"))),
        }
    }
    let real = std::fs::canonicalize(folder).map_err(|e| lay(format_args!("{folder}: {e}")))?;
    let real = real.to_str().ok_or_else(|| lay(format_args!("{folder}: its real path is not UTF-8")))?;
    Ok(crate::work::held_str(real, scratch))
}

enum PackageSource {
    Fetched(Pinned),
    Checkout(crate::macro_files::NativePackage<'static>),
}

impl PackageSource {
    fn read<'s>(cx: &Cx, list: &CrateList<'_>, r: usize, c: &mut CTasks<'_, '_>, scratch: &'s Frame) -> Result<Self, CTaskWhy<'s>> {
        match <CrateList<'_> as CrateTable<'_>>::place(list, r) {
            Place::Fetched { source, files } => Ok(Self::Fetched(Pinned { source: source.0, files })),
            Place::Checkout | Place::CheckoutDep => {
                let shown = list.shown_from(r);
                let lay = |what: fmt::Arguments<'_>| CTaskWhy::Lay { words: kept(scratch, what) };
                let dir = checkout_rel_dir(shown).map_err(|why| lay(format_args!("invalid checkout package folder {}: {why}", Code(shown))))?;
                let alloc = c.heap.alloc();
                let package = crate::macro_files::native_package(cx, c.checkout.root, dir, scratch, alloc)
                    .map_err(|error| {
                        let why = lay(format_args!("checkout package {}: {error}", Code(shown)));
                        bstd::error::ignored(error, Ignore::SaidInWords);
                        why
                    })?;
                let Some(leaves) = c.checkout.leaves else {
                    return Err(lay(format_args!(
                        "checkout package {} cannot be compared with its checked source tree: no stored answer pointer names the pinned answer any more (export it again)",
                        Code(shown)
                    )));
                };
                if checkout_digest(leaves, dir).is_some_and(|expected| expected != package.digest) {
                    return Err(lay(format_args!("checkout package {} no longer matches its checked source tree", Code(shown))));
                }
                if let Err(PackageReadMismatch(path)) = check_package_reads(&package, dir, leaves, scratch) {
                    return Err(lay(format_args!("checkout package {} changed after the check at {}", Code(shown), Code(path))));
                }
                match c.checkout_digests.get(dir) {
                    Some(&expected) if expected != package.digest => return Err(lay(format_args!("checkout package {} changed between this image's C requests", Code(shown)))),
                    Some(_) => {}
                    None => {
                        c.checkout_digests.insert(AString::from_str_in(dir, alloc), package.digest);
                    }
                }
                Ok(Self::Checkout(package))
            }
            Place::Toolchain => Err(CTaskWhy::NotPinned { why: "a toolchain crate with C requests" }),
            Place::Unplaced { why } => Err(CTaskWhy::NotPinned { why }),
        }
    }

    fn pin(&self) -> Pinned {
        match self {
            Self::Fetched(pin) => *pin,
            Self::Checkout(package) => checkout_pin(package.digest),
        }
    }

    fn digest(&self, list: &CrateList<'_>, r: usize) -> ContentId {
        match self {
            Self::Fetched(pin) => package_digest(list, r, pin.files),
            Self::Checkout(_) => ContentId(self.pin().source),
        }
    }
}

fn checkout_pin(files: ContentId) -> Pinned {
    Pinned { source: ContentId::of("blaze-cli native C checkout package 1", &files.0).0, files: files.0 }
}

#[derive(Debug, PartialEq, Eq)]
struct PackageReadMismatch<'a>(&'a str);

/// Compare the files both stages consumed. The copied package excludes the same paths as a
/// package digest, so a checked file under an excluded subtree has no bytes in this snapshot.
fn check_package_reads<'l>(package: &crate::macro_files::NativePackage<'_>, dir: &str, leaves: &crate::sweep::Leaves<'l>, scratch: &Frame) -> Result<(), PackageReadMismatch<'l>> {
    use crate::sweep::{AT_MOD_RS, BOTH, FILE_DOMAIN, LeafKind, MODULE};
    use crate::engine_script_reads::{DENIED, NONE, NOT_A_FILE};
    use blaze_proc_macro::script_sandbox::{file_answer, stat_answer};

    let relative = |path: &'l str| {
        if dir.is_empty() {
            (!path.starts_with('/')).then_some(path)
        } else {
            path.strip_prefix(dir).and_then(|rest| rest.strip_prefix('/'))
        }
    };
    for at in 0..leaves.len() {
        let path = leaves.path(at);
        let Some(rel) = relative(path) else { continue };
        if package.excluded(rel) {
            continue;
        }
        let leaf = leaves.row(at);
        let file = package.file(rel);
        let matches_bytes = |bytes: Option<&[u8]>| match bytes {
            Some(bytes) => !leaf.absent() && ContentId::of(FILE_DOMAIN, bytes) == leaf.id,
            None => leaf.absent(),
        };
        let matches = match leaf.kind {
            LeafKind::Slot if leaf.flags & MODULE != 0 => {
                let alternate = crate::sweep::mod_rs_of(rel, scratch);
                let alternate = core::str::from_utf8(alternate.as_slice()).map_err(|_| PackageReadMismatch(path))?;
                if package.excluded(alternate) {
                    continue;
                }
                let via_dir = package.file(alternate);
                if leaf.flags & BOTH != 0 {
                    file.is_some() && via_dir.is_some()
                } else if leaf.flags & AT_MOD_RS != 0 {
                    file.is_none() && matches_bytes(via_dir)
                } else {
                    via_dir.is_none() && matches_bytes(file)
                }
            }
            LeafKind::Slot | LeafKind::Manifest | LeafKind::MacroFile | LeafKind::NativeInput => matches_bytes(file),
            LeafKind::ScriptFile => match file {
                Some(bytes) => file_answer(bytes) == leaf.id,
                None => matches!(leaf.id, NONE | NOT_A_FILE | DENIED),
            },
            LeafKind::ScriptStat if file.is_some() => file.is_some_and(|bytes| stat_answer(false, bytes.len() as u64) == leaf.id),
            _ => true,
        };
        if !matches {
            return Err(PackageReadMismatch(path));
        }
    }
    Ok(())
}

/// The committed leaf table is sorted by (kind, checkout-relative path).
fn checkout_digest(leaves: &crate::sweep::Leaves<'_>, dir: &str) -> Option<ContentId> {
    let mut range = 0..leaves.len();
    while !range.is_empty() {
        let at = range.start + (range.end - range.start) / 2;
        let row = leaves.row(at);
        match (row.kind, leaves.path(at)).cmp(&(crate::sweep::LeafKind::MacroFiles, dir)) {
            core::cmp::Ordering::Less => range.start = at + 1,
            core::cmp::Ordering::Greater => range.end = at,
            core::cmp::Ordering::Equal => return (!row.absent()).then_some(row.id),
        }
    }
    None
}

/// What names crate `r`'s laid package: the pack's files and the package's folder in it.
fn package_digest(list: &CrateList<'_>, r: usize, files: [u8; 32]) -> ContentId {
    let shown = list.shown_from(r);
    let dir = shown.strip_prefix('/').and_then(|rest| rest.split_once('/')).map_or("", |(_, dir)| dir.trim_end_matches('/'));
    let mut digest = Hasher::new("blaze-cli c tasks laid package 1");
    digest.update(&files).update(&(dir.len() as u64).to_le_bytes()).update(dir.as_bytes());
    digest.finish()
}

/// Crate `r`'s immutable package under the work folder, published by rename after writing the
/// fetched files or the verified checkout bytes.
fn lay_package<'s>(cx: &Cx, c: &mut CTasks<'_, '_>, list: &CrateList<'_>, r: usize, package: &PackageSource, scratch: &'s Frame) -> Result<(&'s str, [u8; 32]), CTaskWhy<'s>> {
    let lay = |what: fmt::Arguments<'_>| CTaskWhy::Lay { words: kept(scratch, what) };
    let shown = list.shown_from(r);
    let dir = shown.strip_prefix('/').and_then(|rest| rest.split_once('/')).map_or("", |(_, dir)| dir.trim_end_matches('/'));
    let digest = package.digest(list, r);
    let setup = c.setup.as_ref().expect("native_runner_c: set up before a package is laid");
    let work = crate::work::held_str(setup.setting.work.as_str(), scratch);
    let folder = lay_snapshot(work, digest, scratch, |snapshot| {
        match package {
            PackageSource::Fetched(pin) => {
                let root = list.root(r);
                let k: usize = root.strip_prefix('/').and_then(|rest| rest.split('/').next()).and_then(|k| k.parse().ok()).ok_or_else(|| lay(format_args!("its root `{root}` names no tree")))?;
                let row = list.tree(k).ok_or_else(|| lay(format_args!("the crate list names no tree {k}")))?;
                let from = PackHome { home: c.home, fs: c.fs, heap: c.heap };
                let view = open_row(cx, from, row, k, &mut c.dirs, scratch).map_err(|words| lay(format_args!("{words}")))?;
                if view.tree().0 != pin.files {
                    return Err(lay(format_args!("its pack holds other files than its crate list row names")));
                }
                let prefix = (!dir.is_empty()).then_some(dir);
                for entry in view.entries() {
                    let rest = match prefix {
                        None => entry.path,
                        Some(dir) => match entry.path.strip_prefix(dir).and_then(|path| path.strip_prefix('/')) {
                            Some(rest) => rest,
                            None => continue,
                        },
                    };
                    let bytes = entry.read_in(scratch).map_err(|e| lay(format_args!("{}: {}", entry.path, blaze_text::Shown(&e))))?;
                    snapshot.write(rest, bytes.as_slice())?;
                }
            }
            PackageSource::Checkout(package) => snapshot.checkout(package)?,
        }
        Ok(())
    })?;
    Ok((folder, digest.0))
}

/// Only captured bytes or verified pack bytes enter a staging directory.
struct SnapshotWriter<'s> {
    part: &'s str,
    scratch: &'s Frame,
    files: usize,
}

impl<'s> SnapshotWriter<'s> {
    fn checkout(&mut self, package: &crate::macro_files::NativePackage<'_>) -> Result<(), CTaskWhy<'s>> {
        for (path, bytes) in &package.files {
            self.write(path, bytes)?;
        }
        Ok(())
    }

    fn write(&mut self, name: &str, bytes: &[u8]) -> Result<(), CTaskWhy<'s>> {
        let lay = |what: fmt::Arguments<'_>| CTaskWhy::Lay { words: kept(self.scratch, what) };
        validate_rel_path(name).map_err(|why| lay(format_args!("its package names {}, which is not a path in a folder: {why}", Code(name))))?;
        let path = bstd::mem::format_in!(self.scratch, "{}/{name}", self.part);
        if let Some((parent, _)) = path.as_str().rsplit_once('/') {
            std::fs::create_dir_all(parent).map_err(|e| lay(format_args!("{parent}: {e}")))?;
        }
        std::fs::write(path.as_str(), bytes).map_err(|e| lay(format_args!("{}: {e}", path.as_str())))?;
        self.files += 1;
        Ok(())
    }
}

/// One publisher for fetched and captured packages, with disjoint staging directories and
/// cleanup on failure. An already published digest is immutable and never rereads the source.
fn lay_snapshot<'s>(
    work: &str,
    digest: ContentId,
    scratch: &'s Frame,
    populate: impl FnOnce(&mut SnapshotWriter<'s>) -> Result<(), CTaskWhy<'s>>,
) -> Result<&'s str, CTaskWhy<'s>> {
    let lay = |what: fmt::Arguments<'_>| CTaskWhy::Lay { words: kept(scratch, what) };
    let hex = crate::fetch::key_hex(&digest);
    let hex = core::str::from_utf8(&hex).map_err(|_| lay(format_args!("a digest's hex is not text")))?;
    let folder = bstd::mem::format_in!(scratch, "{work}/pkg/{hex}");
    if !std::fs::metadata(folder.as_str()).is_ok_and(|m| m.is_dir()) {
        let part = bstd::mem::format_in!(scratch, "{}.part-{}-{}", folder.as_str(), std::process::id(), SNAPSHOT_PART_SEQ.fetch_add(1, Ordering::Relaxed));
        let part = crate::work::held_str(part.as_str(), scratch);
        match std::fs::remove_dir_all(part) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(lay(format_args!("{part}: {error}"))),
        }
        std::fs::create_dir_all(part).map_err(|e| lay(format_args!("{part}: {e}")))?;
        let mut snapshot = SnapshotWriter { part, scratch, files: 0 };
        let result = populate(&mut snapshot).and_then(|()| {
            if snapshot.files == 0 {
                return Err(lay(format_args!("its package holds no files")));
            }
            match std::fs::rename(part, folder.as_str()) {
                Ok(()) => Ok(()),
                Err(_) if std::fs::metadata(folder.as_str()).is_ok_and(|m| m.is_dir()) => {
                    std::fs::remove_dir_all(part).map_err(|e| lay(format_args!("{part}: {e}")))
                }
                Err(error) => Err(lay(format_args!("{}: {error}", folder.as_str()))),
            }
        });
        if let Err(error) = result {
            match std::fs::remove_dir_all(part) {
                Ok(()) => {}
                Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => {}
                Err(cleanup) => return Err(lay(format_args!("{error}; removing incomplete snapshot {part}: {cleanup}"))),
            }
            return Err(error);
        }
    }
    let real = std::fs::canonicalize(folder.as_str()).map_err(|e| lay(format_args!("{}: {e}", folder.as_str())))?;
    let real = real.to_str().ok_or_else(|| lay(format_args!("{}: its real path is not UTF-8", folder.as_str())))?;
    Ok(crate::work::held_str(real, scratch))
}


/// Validates a non-empty `/`-separated relative path with no traversal, backslashes, or NULs.
fn validate_rel_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("empty relative path");
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err("relative path must not start or end with `/`");
    }
    if path.contains('\\') {
        return Err("relative path must not contain `\\`");
    }
    if path.contains('\0') {
        return Err("relative path must not contain NUL");
    }
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err("relative path contains an invalid component (`.`, `..`, or empty)");
        }
    }
    Ok(())
}

/// Extracts the validated checkout-relative package directory from a tree-0 `shown_from` spelling
/// (`"/0/"` or `"/0"` -> `""`, `"/0/vendor/dep/"` -> `"vendor/dep"`).
fn checkout_rel_dir(shown_from: &str) -> Result<&str, &'static str> {
    let rest = shown_from.strip_prefix("/0").ok_or("its shown_from does not start with `/0`")?;
    let rel = match rest {
        "" => "",
        _ => {
            let after = rest.strip_prefix('/').ok_or("its shown_from does not name tree 0 (`/0/...`)")?;
            after.strip_suffix('/').unwrap_or(after)
        }
    };
    if !rel.is_empty() {
        validate_rel_path(rel)?;
    }
    Ok(rel)
}


#[cfg(test)]
mod dep_out_tests {
    //! A reader's `OUT_DIR` producer as [`dep_out`] finds it: the record its C step left, by the
    //! content of its files. Records are real outputs records (blaze-build-script `Outputs`).

    use blaze_build_script::outputs::{FileLimits, Outputs};
    use blaze_drive::{Kind, Name};

    use super::*;

    const OUT: &str = "/target/debug/build/zstd-sys-1/out";

    #[test]
    fn checkout_built_records_use_the_selected_packages_committed_files() {
        use crate::sweep::{ABSENT, LeafKind, Leaves, Rows};

        let frame = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("the leaf table's frame");
        let mut rows = Rows::new_in(&frame);
        let root = ContentId([1; 32]);
        let member = ContentId([2; 32]);
        let path_dep = ContentId([3; 32]);
        rows.push(LeafKind::MacroFiles, 0, "sys", None, member);
        rows.push(LeafKind::MacroFile, 0, "sys", None, root);
        rows.push(LeafKind::MacroFiles, 0, "", None, root);
        rows.push(LeafKind::MacroFiles, 0, "deps/sys", None, path_dep);
        rows.push(LeafKind::MacroFiles, ABSENT, "removed", None, root);
        let bytes = Leaves::bytes_in(&rows, &frame).unwrap();
        let (leaves, _) = Leaves::of(&bytes).unwrap();
        assert_eq!(checkout_digest(&leaves, ""), Some(root));
        assert_eq!(checkout_digest(&leaves, "sys"), Some(member));
        assert_eq!(checkout_digest(&leaves, "deps/sys"), Some(path_dep));
        assert_eq!(checkout_digest(&leaves, "removed"), None);
        assert_eq!(checkout_digest(&leaves, "deps"), None);

        let tools = Toolchain { kind: CompilerKind::ShelfClang, compiler: [4; 32], sdk: b"sdk", target: "aarch64-apple-darwin" };
        let built = |files| c_tasks_built::built_key(root, &tools, checkout_pin(files), &["smoketwo"], &[], None);
        assert_ne!(built(member), built(path_dep), "an unchanged deferred script cannot reuse an archive made from different C inputs");
    }

    #[test]
    fn two_installed_compiler_trees_under_one_archive_name_move_each_pinned_c_key() {
        let alloc = blaze_own::testing::heap().alloc();
        let first = blaze_core::temp::TempDir::for_test("blaze-c-key-tree-a-");
        let second = blaze_core::temp::TempDir::for_test("blaze-c-key-tree-b-");
        for root in [first.path(), second.path()] {
            std::fs::create_dir_all(root.join("bin")).expect("compiler bin");
            std::fs::create_dir_all(root.join("lib/clang/23/include")).expect("resource headers");
            std::fs::write(root.join("lib/clang/23/include/stdbool.h"), b"#define bool _Bool\n").expect("header");
        }
        std::fs::write(first.path().join("bin/clang"), b"#!/bin/sh\necho clang-a").expect("clang a");
        std::fs::write(second.path().join("bin/clang"), b"#!/bin/sh\necho clang-b").expect("clang b");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for root in [first.path(), second.path()] {
                std::fs::set_permissions(root.join("bin/clang"), std::fs::Permissions::from_mode(0o755)).expect("clang exec");
            }
        }
        let tree_a = blaze_proc_macro::native_setting::tree_digest_v2_of(
            first.path().to_str().expect("UTF-8 first tree"),
            alloc,
        )
        .expect("first installed tree v2");
        let tree_b = blaze_proc_macro::native_setting::tree_digest_v2_of(
            second.path().to_str().expect("UTF-8 second tree"),
            alloc,
        )
        .expect("second installed tree v2");
        assert_ne!(tree_a, tree_b, "different installed compiler bytes must have different v2 identities");

        // The archive name is identical: both trees pretend to be the same downloaded archive.
        let archive = [0x42; 32];
        let compiler_a = pinned_compiler_identity(archive, tree_a);
        let compiler_b = pinned_compiler_identity(archive, tree_b);
        assert_ne!(compiler_a, compiler_b, "the compiler identity must move with the installed tree");

        let script_out = ContentId([7; 32]);
        let package = checkout_pin(ContentId([9; 32]));
        let demand = ["compile"];
        let make_toolchain = |compiler: [u8; 32], sdk: &'static [u8], target: &'static str| Toolchain {
            kind: CompilerKind::ShelfClang,
            compiler,
            sdk,
            target,
        };
        // Each pinned arm uses the same `pinned_compiler_identity` composition, but its SDK and
        // target spelling are part of `Toolchain`. Compare A/B within each arm so a shared
        // archive name cannot mask the installed-tree difference.
        let arms = [
            (b"pinned-linux-sysroot" as &'static [u8], "aarch64-unknown-linux-gnu"),
            (b"pinned-cross-sysroot", "x86_64-unknown-linux-gnu"),
            (b"pinned-darwin-sdk", "aarch64-apple-darwin"),
        ];
        for (sdk, target) in arms {
            let key_a = c_tasks_built::built_key(
                script_out,
                &make_toolchain(compiler_a, sdk, target),
                package,
                &demand,
                &[],
                None,
            );
            let key_b = c_tasks_built::built_key(
                script_out,
                &make_toolchain(compiler_b, sdk, target),
                package,
                &demand,
                &[],
                None,
            );
            assert_ne!(key_a, key_b, "{target} C-task key must move when the installed compiler tree changes");
        }
    }

    #[test]
    fn a_checkout_c_edit_moves_the_archive_key_while_checked_reads_must_still_match() {
        use bstd::fs::{Content, Durable};
        use bstd::io::{Io, Limits, SimWorld};
        use bstd::path::Path;
        use crate::sweep::{FILE_DOMAIN, LeafKind, Leaves, NativeFact, Rows, Stamp};

        let io = Io::simulated(SimWorld::new(80, Limits::USUAL));
        let cx = io.cx(bstd::test::BUDGET, bstd::mem::TASK_FRAME).expect("a root context");
        let root = io.need_fs().expect("files").open_dir(&cx, &Path::new("data").expect("a path")).expect("the checkout");
        let frame = cx.frame();
        let alloc = blaze_own::testing::heap().alloc();
        let rust = b"pub fn marker() {}\n";
        let header = b"#define SEEN 1\n";
        let before = b"int value(void) { return 1; }\n";
        let after = b"int value(void) { return 2; }\n";
        let write = |path: &str, bytes: &[u8]| root.publish(&cx, &Path::new(path).expect("a path"), Content::bytes(bytes), Durable::No).expect("write a package file");
        write("pkg/src/lib.rs", rust);
        write("pkg/watched.h", header);
        write("pkg/value.c", before);
        write("pkg/included.h", header);
        write("pkg/target/ignored", b"not a package input");
        let mut rows = Rows::new_in(frame);
        rows.push(LeafKind::Slot, 0, "pkg/src/lib.rs", None, ContentId::of(FILE_DOMAIN, rust));
        rows.push(LeafKind::ScriptFile, 0, "pkg/watched.h", None, blaze_proc_macro::script_sandbox::file_answer(header));
        // No ScriptFile or package digest may stand in for the compiler's own reads.
        let stamp = Stamp { len: header.len() as u64, mtime_ns: 1, ctime_ns: 1, ino: 1, dev: 1 };
        NativeFact::File { stamp, id: ContentId::of(FILE_DOMAIN, header) }.push("pkg/included.h", &mut rows);
        NativeFact::Absent.push("pkg/optional.rs", &mut rows);
        let bytes = Leaves::bytes_in(&rows, frame).unwrap();
        let (leaves, _) = Leaves::of(&bytes).unwrap();

        let capture = || crate::macro_files::native_package(&cx, &root, "pkg", frame, alloc).expect("capture the checkout package");
        let tools = Toolchain { kind: CompilerKind::ShelfClang, compiler: [4; 32], sdk: b"sdk", target: "aarch64-apple-darwin" };
        let key = |digest| c_tasks_built::built_key(ContentId([1; 32]), &tools, checkout_pin(digest), &["fixture"], &[], None);
        let original = capture();
        assert_eq!(check_package_reads(&original, "pkg", &leaves, frame), Ok(()));
        assert_eq!(original.file("target/ignored"), None);
        write("pkg/value.c", after);
        let edited = capture();
        assert_eq!(check_package_reads(&edited, "pkg", &leaves, frame), Ok(()));
        assert_eq!(original.file("value.c"), Some(&before[..]));
        assert_eq!(edited.file("value.c"), Some(&after[..]));
        assert_ne!(key(original.digest), key(edited.digest));
        assert_eq!(key(edited.digest), key(capture().digest));

        write("pkg/included.h", b"#define SEEN 2\n");
        assert_eq!(check_package_reads(&capture(), "pkg", &leaves, frame), Err(PackageReadMismatch("pkg/included.h")));
        write("pkg/included.h", header);
        assert_eq!(check_package_reads(&capture(), "pkg", &leaves, frame), Ok(()));
        write("pkg/watched.h", b"#define SEEN 2\n");
        assert_eq!(check_package_reads(&capture(), "pkg", &leaves, frame), Err(PackageReadMismatch("pkg/watched.h")));
        write("pkg/watched.h", header);
        assert_eq!(check_package_reads(&capture(), "pkg", &leaves, frame), Ok(()));
        write("pkg/optional.rs", b"");
        assert_eq!(check_package_reads(&capture(), "pkg", &leaves, frame), Err(PackageReadMismatch("pkg/optional.rs")));
    }

    /// A `Script` payload (scripts.rs `payload_parts`) of a run with `OUT_DIR` [`OUT`] holding
    /// `files`.
    fn payload(files: &[(&str, &[u8])]) -> &'static [u8] {
        let frame = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("the outputs' frame");
        let erased = blaze_own::Erased::new(&frame);
        let alloc = erased.handle();
        let mut outputs = Outputs::new_in(OUT, alloc);
        for (name, bytes) in files {
            outputs.add_file(name, bytes, FileLimits::DEFAULT, alloc).expect("a small file");
        }
        let mut record = AVec::new_in(alloc);
        outputs.encode(&mut record);
        let mut bytes = std::vec![crate::scripts::RanAs::Native as u8];
        bytes.extend_from_slice(&record);
        std::boxed::Box::leak(bytes.into_boxed_slice())
    }

    fn script(n: u8, payload: &'static [u8]) -> ScriptIn<'static> {
        ScriptIn { name: Name::new(Kind::Script, ContentId([n; 32])), out: ContentId([n; 32]), payload }
    }

    /// The producer's C step ran first: the reader is laid what it left (the generated header
    /// `zstd_config.h` its tree made, which the deferred record lacks), named by those files'
    /// content. Twice built to equal files under two keys: one digest (the reader's built record
    /// stays). A header changed: another digest. Control (the order removed): the producer's C
    /// not yet run is refused naming it, never laid from its deferred record; no producer at all
    /// is refused too.
    #[test]
    fn a_reader_is_laid_its_producers_out_dir_after_the_producers_c_ran() {
        let deferred = script(1, payload(&[("include/zstd.h", b"zstd")]));
        let built = script(2, payload(&[("include/zstd.h", b"zstd"), ("include/zstd_config.h", b"#define ZSTD_MT 1")]));
        let scripts = [(4usize, deferred)];
        let done = [(4usize, built)];
        let producers = Producers { scripts: &scripts, done: &done, graph: &[] };
        let (laid, digest) = dep_out(&producers, OUT).expect("the producer is found");
        assert_eq!(laid.out, built.out, "the reader is not laid the record the producer's C step left");
        let opened = OutputsRef::open(crate::scripts::payload_parts(laid.payload).expect("a run").1).expect("outputs");
        assert!(opened.all_files().any(|(name, _)| name == "include/zstd_config.h"), "the tree's header is not laid");

        let again = [(4usize, script(3, payload(&[("include/zstd.h", b"zstd"), ("include/zstd_config.h", b"#define ZSTD_MT 1")])))];
        let equal = dep_out(&Producers { scripts: &scripts, done: &again, graph: &[] }, OUT).expect("found").1;
        assert_eq!(equal, digest, "a producer rebuilt to equal files moved its reader's key");
        let moved = [(4usize, script(5, payload(&[("include/zstd.h", b"zstd"), ("include/zstd_config.h", b"#define ZSTD_MT 0")])))];
        let other = dep_out(&Producers { scripts: &scripts, done: &moved, graph: &[] }, OUT).expect("found").1;
        assert_ne!(other, digest, "a changed generated header did not move its reader's key");

        let early = Producers { scripts: &scripts, done: &[], graph: &[] };
        assert_eq!(dep_out(&early, OUT).map(|(_, d)| d), Err(DepOut::NotYet { r: 4 }), "a producer whose C has not run was laid");
        assert_eq!(dep_out(&producers, "/target/debug/build/lz4-sys-9/out").map(|(_, d)| d), Err(DepOut::NoProducer));
    }

    #[test]
    fn linux_sysroot_resolution_is_deferred_until_c_task_setup() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static FIXTURE_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

        let calls = AtomicUsize::new(0);
        let resolver = || -> Result<Option<crate::sdk::LinuxHostSysroot<'_>>, crate::sdk::LinuxSysrootError<'_>> {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(crate::sdk::LinuxSysrootError::ReadFile {
                path: "/nix/store/bad-wrapper/nix-support/libc-cflags",
                why: "invalid UTF-8",
            })
        };

        let io = bstd::io::Io::simulated(bstd::io::SimWorld::new(17, bstd::io::Limits::USUAL));
        let fs = io.need_fs().expect("simulated fs");
        let cx = io.cx(core::time::Duration::from_secs(30), bstd::mem::TASK_FRAME).expect("simulated cx");
        let root = fs.root();
        // The setup checks the pinned shelf before invoking the lazy Linux-host resolver.
        // Create the deterministic offline shelf fixture named by pins/clang.json so the test
        // reaches the resolver rather than failing at the prerequisite shelf check.
        let shelf_home = std::env::temp_dir().join(std::format!(
            "blaze-c-linux-resolver-fixture-{}-{}",
            std::process::id(),
            FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let shelf_paths = blaze_proc_macro::clang_shelf::resolve_shelf_paths(
            shelf_home.to_str().expect("UTF-8 fixture home"),
            crate::graph::TRIPLE,
        )
        .expect("host clang pin");
        std::fs::create_dir_all(&shelf_paths.dir).expect("create fixture shelf");
        for member in blaze_build_script::toolchain::shelf_members_for(
            blaze_proc_macro::native_setting::host_sysroot(crate::graph::TRIPLE).expect("host sysroot pin"),
        ) {
            let path = std::path::Path::new(&shelf_paths.dir).join(member);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("shelf member parent");
            }
            std::fs::write(path, b"fixture").expect("shelf member");
        }
        let scratch = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("scratch frame");
        let rows = crate::sweep::Rows::new_in(&scratch);
        let bytes = crate::sweep::Leaves::bytes_in(&rows, &scratch).expect("empty leaf table");
        let (leaves, _) = crate::sweep::Leaves::of(&bytes).expect("checked leaves");
        let mut tasks = CTasks::new(
            Some(shelf_home.to_str().expect("UTF-8 fixture home")),
            crate::graph::TargetTriple::host().unwrap_or(crate::graph::TargetTriple::Aarch64UnknownLinuxGnu),
            TargetSdk::LinuxHost(&resolver),
            &fs,
            1,
            blaze_own::testing::heap(),
            ShelfMode::Offline,
            TlsCertPlaces::default(),
            CheckedCheckout { root: &root, leaves: Some(&leaves) },
        );
        // Pure-Rust commands construct `CTasks` without invoking the Linux sysroot resolver.
        assert_eq!(calls.load(Ordering::SeqCst), 0, "constructing CTasks must not resolve Linux sysroot");

        // Once a crate with deferred C requests triggers setup, the resolver runs and propagates
        // the exact Nix wrapper error through `CTaskWhy::Setup`.
        let scratch = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("scratch frame");
        let why = tasks.setup(&cx, &scratch).err().expect("failing Linux sysroot resolver must fail C setup");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "setup must invoke Linux sysroot resolver once");
        let msg = std::format!("{why}");
        assert!(msg.contains("/nix/store/bad-wrapper/nix-support/libc-cflags"), "missing path in setup error: {msg}");
        assert!(msg.contains("invalid UTF-8"), "missing detail in setup error: {msg}");
        let _ = std::fs::remove_dir_all(&shelf_home);
    }
}

#[cfg(test)]
mod checkout_tests {
    use std::path::{Path, PathBuf};

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(std::format!("blaze-c-checkout-{tag}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            self.0.as_path()
        }

        fn path_str(&self) -> &str {
            self.0.to_str().expect("temp dir path is UTF-8")
        }

        fn assert_no_parts(&self) {
            for entry in std::fs::read_dir(self.path().join("pkg")).expect("package directory") {
                let name = entry.expect("entry").file_name();
                assert!(!name.to_str().expect("UTF-8 name").contains(".part-"), "incomplete staging directory remained: {name:?}");
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn snapshot_lays_the_captured_bytes_after_the_checkout_changes() {
        use bstd::fs::{Content, Durable};

        let io = bstd::io::Io::simulated(bstd::io::SimWorld::new(94, bstd::io::Limits::USUAL));
        let cx = io.cx(bstd::test::BUDGET, 4 << 20).expect("context");
        let root = io.need_fs().expect("files").open_dir(&cx, &bstd::path::Path::new("ws").expect("path")).expect("checkout");
        let write = |path: &str, bytes: &[u8]| root.publish(&cx, &bstd::path::Path::new(path).expect("path"), Content::bytes(bytes), Durable::No).expect("file");
        write("pkg/src/helpers.c", b"int helper(void) { return 7; }");
        write("pkg/target/ignored.o", b"not a package input");
        let captured = crate::macro_files::native_package(&cx, &root, "pkg", cx.frame(), blaze_own::testing::heap().alloc()).expect("captured package");
        let key = ContentId(checkout_pin(captured.digest).source);
        // Mutation happens before either work directory is laid. Both must use captured bytes.
        write("pkg/src/helpers.c", b"int helper(void) { return 999; }");
        let work = TempDir::new("captured");
        let fresh = TempDir::new("captured-fresh");
        let scratch = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("scratch");
        let lay = |work: &TempDir| lay_snapshot(work.path_str(), key, &scratch, |snapshot| snapshot.checkout(&captured)).expect("snapshot");
        let first = lay(&work);
        let second = lay(&fresh);
        for folder in [first, second] {
            assert_eq!(std::fs::read(Path::new(folder).join("src/helpers.c")).expect("laid file"), b"int helper(void) { return 7; }");
            assert!(!Path::new(folder).join("target").exists());
        }
        let again = lay_snapshot(work.path_str(), key, &scratch, |_| panic!("an existing snapshot must not reread inputs")).expect("reuse");
        assert_eq!(first, again);
        work.assert_no_parts();
        fresh.assert_no_parts();
    }

    #[test]
    fn an_excluded_only_checkout_cannot_publish_an_empty_package() {
        let io = bstd::io::Io::simulated(bstd::io::SimWorld::new(95, bstd::io::Limits::USUAL));
        let cx = io.cx(bstd::test::BUDGET, 4 << 20).expect("context");
        let root = io.need_fs().expect("files").open_dir(&cx, &bstd::path::Path::new("ws").expect("path")).expect("checkout");
        let path = bstd::path::Path::new("pkg/target/generated.o").expect("path");
        root.publish(&cx, &path, bstd::fs::Content::bytes(b"generated"), bstd::fs::Durable::No).expect("file");
        let package = crate::macro_files::native_package(&cx, &root, "pkg", cx.frame(), blaze_own::testing::heap().alloc()).expect("capture");
        assert!(package.files.is_empty());
        let work = TempDir::new("empty");
        let key = ContentId(checkout_pin(package.digest).source);
        let result = lay_snapshot(work.path_str(), key, cx.frame(), |snapshot| snapshot.checkout(&package));
        assert!(matches!(result, Err(CTaskWhy::Lay { words: "its package holds no files" })));
        work.assert_no_parts();
        assert_eq!(std::fs::read_dir(work.path().join("pkg")).expect("pkg").count(), 0);
    }

    #[test]
    fn overlapping_snapshot_publishers_have_disjoint_staging_and_publish_only_whole_trees() {
        let work = TempDir::new("publishers");
        let scratch = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("scratch");
        let key = ContentId([7; 32]);
        let hex = crate::fetch::key_hex(&key);
        let target = work.path().join("pkg").join(core::str::from_utf8(&hex).expect("hex"));
        let laid = lay_snapshot(work.path_str(), key, &scratch, |outer| {
            outer.write("a.c", b"first")?;
            assert!(!target.exists(), "a partial package became visible");
            let inner = lay_snapshot(work.path_str(), key, &scratch, |inner| {
                inner.write("a.c", b"first")?;
                inner.write("b.h", b"second")
            })?;
            assert_eq!(std::fs::read(Path::new(inner).join("b.h")).expect("complete inner publish"), b"second");
            // The inner publisher must not remove or reuse the outer publisher's staging.
            assert_eq!(std::fs::read(Path::new(outer.part).join("a.c")).expect("outer stage"), b"first");
            outer.write("b.h", b"second")
        }).expect("both publishers converge");
        assert_eq!(std::fs::read(Path::new(laid).join("a.c")).expect("first file"), b"first");
        assert_eq!(std::fs::read(Path::new(laid).join("b.h")).expect("second file"), b"second");
        work.assert_no_parts();
    }

    #[test]
    fn a_failed_snapshot_is_never_published_and_removes_its_stage() {
        let work = TempDir::new("failure");
        let scratch = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("scratch");
        let error = lay_snapshot(work.path_str(), ContentId([8; 32]), &scratch, |snapshot| {
            snapshot.write("ok.c", b"partial")?;
            snapshot.write("../escape.c", b"must not escape")
        }).expect_err("invalid source path fails publication");
        assert!(std::format!("{error}").contains("not a path in a folder"));
        assert!(!work.path().join("escape.c").exists());
        work.assert_no_parts();
        assert_eq!(std::fs::read_dir(work.path().join("pkg")).expect("pkg").count(), 0);
    }

    #[test]
    fn checkout_paths_refuse_traversal_and_invalid_spellings() {
        assert_eq!(checkout_rel_dir("/0"), Ok(""));
        assert_eq!(checkout_rel_dir("/0/"), Ok(""));
        assert_eq!(checkout_rel_dir("/0/vendor/dep/"), Ok("vendor/dep"));
        assert_eq!(checkout_rel_dir("/0/crates/foo"), Ok("crates/foo"));
        for bad in ["/1/foo/", "/01/foo/", "/0/../escape/", "/0/a/../b/", "/0/./foo/", "/0/a//b/", "/0/a\\b/", "/0/a\0b/", "0/foo/"] {
            assert!(checkout_rel_dir(bad).is_err(), "checkout path accepted: {bad:?}");
        }
        for bad in ["", "/abs", "trail/", ".", "..", "a/./b", "a/../b", "a//b", "a\\b", "a\0b"] {
            assert!(validate_rel_path(bad).is_err(), "relative path accepted: {bad:?}");
        }
    }

    #[test]
    fn c_tasks_set_up_offline_refuses_naming_warm_toolchain_and_exact_shelf_path() {
        let home = TempDir::new("c-tasks-offline");
        let io = bstd::io::Io::simulated(bstd::io::SimWorld::new(19, bstd::io::Limits::USUAL));
        let fs = io.need_fs().expect("simulated fs");
        let cx = io.cx(core::time::Duration::from_secs(30), bstd::mem::TASK_FRAME).expect("simulated cx");
        let scratch = Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("scratch frame");
        let expected = blaze_proc_macro::clang_shelf::resolve_shelf_paths(home.path_str(), crate::graph::TRIPLE)
            .expect("host has a clang pin");
        let resolver = || Ok(None);
        let sdk = TargetSdk::LinuxHost(&resolver);
        let err = match set_up(
            &cx,
            &fs,
            Some(home.path_str()),
            crate::graph::TargetTriple::host().unwrap_or(crate::graph::TargetTriple::Aarch64UnknownLinuxGnu),
            sdk,
            ShelfMode::Offline,
            TlsCertPlaces::default(),
            blaze_own::testing::heap(),
            &scratch,
        ) {
            Ok(_) => panic!("missing shelf under --offline must fail, never fall back to host clang"),
            Err(err) => err,
        };
        let msg = std::format!("{err}");
        assert!(msg.contains("--offline"), "must mention --offline: {msg}");
        assert!(msg.contains("blaze warm-toolchain"), "must name `blaze warm-toolchain`: {msg}");
        assert!(msg.contains(&expected.dir), "must name exact shelf dir `{}`: {msg}", expected.dir);
    }

    /// Codex #4730283373: when `OnCStore` runs buffered (for a pinned Linux host sysroot),
    /// intermediate object/pathset/archive writes stay in memory (visible to `get` within the run)
    /// and are NEVER written to the underlying `Store` if post-run sysroot validation fails and
    /// `flush()` is skipped. Control: calling `flush()` persists every buffered record.
    #[test]
    fn on_c_store_buffers_puts_until_flush_and_drops_on_sysroot_mutation() {
        use bstd::io::{Io, Limits, SimWorld};

        struct SpyStore {
            puts: std::vec::Vec<(Key, std::vec::Vec<u8>)>,
        }
        impl<'m> Store<'m> for SpyStore {
            fn get(&mut self, _: &Cx, _: Key) -> Result<Option<crate::store::Held<'m>>, CliError> {
                Ok(None)
            }
            fn get_into(&mut self, _: &Cx, _: Key, _: &mut bstd::mem::Bytes<'_>) -> Result<bool, CliError> {
                Ok(false)
            }
            fn put(&mut self, _: &Cx, key: Key, bytes: &[u8]) -> Result<(), CliError> {
                self.puts.push((key, bytes.to_vec()));
                Ok(())
            }
            fn put_parts(&mut self, _: &Cx, _: Key, _: &[&[u8]]) -> Result<(), CliError> {
                Ok(())
            }
            fn put_record(&mut self, _: &Cx, _: Key, _: blaze_keyed::kind::Tag, _: &[&[u8]], _: &[u8]) -> Result<blaze_keyed::store::Put, CliError> {
                unreachable!("unused in SpyStore")
            }
            fn index_beside(&mut self, _: &Cx, _: Key, _: &[Key]) -> Result<(), CliError> {
                Ok(())
            }
            fn map_all(&mut self, _: &Cx) -> Result<(), CliError> {
                Ok(())
            }
            fn after_answer(&mut self, _: &Cx, _: &mut blaze_drive::profile::Profile) -> Result<(), CliError> {
                Ok(())
            }
            fn public_crates(&mut self, _: &[ContentId]) {}
            fn toolchain_crates(&mut self, _: &[ContentId]) {}
            fn keep_with_toolchain(&mut self, _: Key) -> Result<(), CliError> {
                Ok(())
            }
            fn kept(&self) -> crate::store::StoreKept {
                crate::store::StoreKept::default()
            }
        }

        let io = Io::simulated(SimWorld::new(11, Limits::USUAL));
        let cx = io.cx(core::time::Duration::from_secs(5), bstd::mem::TASK_FRAME).expect("sim cx");
        let alloc = blaze_own::testing::heap().alloc();
        let k1 = ContentId([0xaa; 32]);
        let k2 = ContentId([0xbb; 32]);

        // 1. Mid-run sysroot mutation drops buffered `OnCStore` without calling `flush()`:
        //    ZERO intermediate records reach the backing `Store`.
        let mut spy = SpyStore { puts: std::vec::Vec::new() };
        {
            let mut on = OnCStore::new(&mut spy, &cx, true, alloc);
            on.put(k1, b"obj-v1").expect("buffered put k1");
            on.put(k2, b"archive-v1").expect("buffered put k2");
            let mut got = Vec::new_in(alloc);
            assert!(on.get(k1, &mut got).expect("buffered get k1"), "buffered put must be readable during run");
            assert_eq!(got.as_slice(), b"obj-v1");
            // Drop without flushing (simulates `pin.verify_unchanged` refusing commit).
        }
        assert!(spy.puts.is_empty(), "aborted buffered OnCStore must write 0 records to backing store");

        // 2. Control: when sysroot validation succeeds and `flush()` runs, all buffered records commit.
        {
            let mut on = OnCStore::new(&mut spy, &cx, true, alloc);
            on.put(k1, b"obj-v1").expect("buffered put k1");
            on.put(k1, b"obj-v2").expect("overwrite buffered k1");
            on.put(k2, b"archive-v1").expect("buffered put k2");
            if let Err(err) = on.flush() {
                panic!("flush failed: {err}");
            }
        }
        assert_eq!(spy.puts.len(), 2);
        assert_eq!(spy.puts[0], (Key(k1), b"obj-v2".to_vec()));
        assert_eq!(spy.puts[1], (Key(k2), b"archive-v1".to_vec()));
    }
}
