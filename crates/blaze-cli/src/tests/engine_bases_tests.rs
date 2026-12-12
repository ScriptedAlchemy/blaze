//! The home's bases (engine_answer.rs `BASES_ROOT`, thoughts2 1.5), their sans-IO parts: the
//! workspace's identity from a lock, the record's form, and the list a run of saves leaves.
//!
//! THE INVARIANT: after any run of saves by checkouts of a few workspaces, a workspace with at
//! most [`BASES_PER_WORKSPACE`] layouts among at most [`BASES_MOST`] (workspace, layout) pairs
//! in all starts from the pointer its own last save kept (by its lock first), whatever the
//! other workspaces saved after it; the record holds at most the caps, newest first, each
//! (workspace, layout) once, and reads back equal. THE ORACLE is the run's history, a plain
//! list with no cap. PLANTED, CAUGHT: [`Keep::OnePointer`], the single home-wide pointer as
//! before 2026-11-21 (each save replaces the one entry), which a second workspace's save
//! breaks.

use std::format;
use std::vec::Vec as StdVec;

use blaze_sim::{Broke, Config, Tape, check, control};
use blaze_cas::plain::Settings;
use blaze_drive::{Kind, Tool};
use blaze_engine::{Cause, Gen, Phase, Row, Stage};
use bstd::io::{Io, Limits, SimWorld};
use bstd::mem::TASK_FRAME;
use bstd::test::BUDGET;

use super::*;

fn test_frame() -> Frame {
    Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("a test frame")
}

fn id(byte: u8) -> ContentId {
    ContentId([byte; 32])
}

/// How a run of saves keeps its bases: the list (the default), or the control.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Keep {
    List,
    OnePointer,
}

/// One save of the history: a checkout of `workspace` (0..4) at `layout` (0..6) with `lock`
/// (0..3, 0 for none read) kept `pointer`.
#[derive(Clone, Copy, Debug)]
struct Save {
    workspace: u8,
    layout: u8,
    lock: u8,
    pointer: u8,
}

fn base_of(save: Save) -> Base {
    let lock = match save.lock {
        0 => NO_LOCK,
        n => id(0x40 + save.workspace * 8 + n),
    };
    // The root manifest moves with the layout: one root manifest a (workspace, layout).
    let root = id(0xC0 + save.workspace * 8 + save.layout);
    Base { workspace: id(0x10 + save.workspace), lock, layout: id(0x80 + save.workspace * 8 + save.layout), root, pointer: Key(id(save.pointer)), qualifiers: RootQualifiers::default(), seq: 0 }
}

fn saves(tape: &Tape) -> StdVec<Save> {
    let mut out = StdVec::new();
    let count = tape.below(48, "saves in the run");
    for n in 0..count {
        out.push(Save {
            workspace: u8::try_from(tape.below(4, "a save's workspace")).expect("below 4"),
            layout: u8::try_from(tape.below(6, "a save's layout")).expect("below 6"),
            lock: u8::try_from(tape.below(3, "a save's lock")).expect("below 3"),
            pointer: u8::try_from(n + 1).expect("under 256 saves"),
        });
    }
    out
}

fn run(tape: &Tape, keep: Keep) -> Result<(), Broke> {
    let frame = test_frame();
    let history = saves(tape);
    let mut bases: StdVec<Base> = StdVec::new();
    for save in history.iter() {
        let next = match keep {
            Keep::List => with_base(&bases, base_of(*save), &frame),
            Keep::OnePointer => {
                let mut one = blaze_own::Vec::new_in(&frame);
                one.push(Base { seq: bases.first().map_or(0, |it| it.seq + 1), ..base_of(*save) });
                one
            }
        };
        let bytes = encode_bases(&next, &frame);
        let read = decode_bases(&bytes, &frame).ok_or_else(|| Broke::Oracle(format!("the record does not read back ({keep:?})")))?;
        if read.as_slice() != next.as_slice() {
            return Err(Broke::Oracle(format!("the record reads back other entries ({keep:?})")));
        }
        bases = next.iter().copied().collect();
    }
    // The caps, the order, each (workspace, layout) once.
    if bases.len() > BASES_MOST || !bases.windows(2).all(|pair| pair[0].seq > pair[1].seq) {
        return Err(Broke::Oracle(format!("past the caps or out of order: {} entries ({keep:?})", bases.len())));
    }
    for (at, base) in bases.iter().enumerate() {
        let of_workspace = bases.iter().filter(|it| it.workspace == base.workspace).count();
        let twice = bases[..at].iter().any(|it| it.workspace == base.workspace && it.layout == base.layout);
        if of_workspace > BASES_PER_WORKSPACE || twice {
            return Err(Broke::Oracle(format!("a workspace past its cap, or a layout twice ({keep:?})")));
        }
    }
    // The oracle: each workspace within the caps starts from its own last save's pointer.
    let mut pairs: StdVec<(u8, u8)> = history.iter().map(|it| (it.workspace, it.layout)).collect();
    pairs.sort_unstable();
    pairs.dedup();
    for workspace in 0..4u8 {
        let Some(last) = history.iter().rev().find(|it| it.workspace == workspace) else { continue };
        let layouts = pairs.iter().filter(|it| it.0 == workspace).count();
        if layouts > BASES_PER_WORKSPACE || pairs.len() > BASES_MOST {
            continue;
        }
        let want = base_of(*last);
        let got = pick_base(&bases, Workspace { id: want.workspace }, want.lock);
        if got.map(|it| it.pointer) != Some(want.pointer) {
            return Err(Broke::Oracle(format!("workspace {workspace} starts from {got:?}, not its last save's pointer {:?} ({keep:?})", want.pointer)));
        }
        // With no lock on disk, its root manifest finds the same answer (`pick_by_root`).
        if pick_by_root(&bases, want.root).map(|it| it.pointer) != Some(want.pointer) {
            return Err(Broke::Oracle(format!("workspace {workspace}'s root manifest starts it from another answer ({keep:?})")));
        }
        // With no read, its rows find it by its layout (the module's "KNOWN WITH NO READ").
        if workspace_of_rows(&bases, None, want.layout, want.lock) != Some(Workspace { id: want.workspace }) {
            return Err(Broke::Oracle(format!("workspace {workspace}'s layout does not name it ({keep:?})")));
        }
    }
    Ok(())
}

#[test]
fn each_workspace_starts_from_its_own_last_answer() {
    check(Config::cases(512), |tape| run(tape, Keep::List));
}

#[test]
fn control_one_pointer_for_the_home() {
    control(Config::cases(512), Keep::List, Keep::OnePointer, "starts from", run);
}

const SHARED_CHECKOUTS: [&str; 4] = ["dst_a", "dst_b", "dst_c", "dst_d"];

struct SharedStore {
    io: Io,
    cx: bstd::Cx,
    frame: &'static Frame,
    heap: &'static blaze_own::Heap,
}

impl SharedStore {
    fn new(seed: u64) -> Self {
        let io = Io::simulated(SimWorld::new(seed, Limits::USUAL));
        let cx = io.cx(BUDGET, TASK_FRAME).expect("cx");
        let frame: &'static Frame = std::boxed::Box::leak(std::boxed::Box::new(
            Frame::with_reserve(1 << 20, bstd::mem::Tag::Other).expect("frame"),
        ));
        Self { io, cx, frame, heap: blaze_own::testing::heap() }
    }
}

fn shared_fixture_paths(store: &SharedStore) -> (
    bstd::fs::Fs,
    crate::store::Home,
    blaze_own::SharedAlloc<'static>,
    &'static Frame,
) {
    let fs = store.io.need_fs().expect("fs");
    let home = crate::store::Home::of(
        &store.cx,
        &fs,
        Some(crate::store::HomeRoot::UserHome("/h")),
    )
    .expect("home");
    (fs, home, store.heap.shared(), store.frame)
}

fn shared_rows<'f>(frame: &'f Frame, manifest: &[u8], lock: &[u8]) -> Rows<'f> {
    let mut rows = Rows::new_in(frame);
    rows.workspace = Workspace::of_lock(lock, frame);
    let arena = frame.arena();
    let manifest_path = u32::try_from(rows.names.push(&arena, "Cargo.toml")).expect("path");
    let lock_path = u32::try_from(rows.names.push(&arena, "Cargo.lock")).expect("path");
    rows.rows.push(crate::sweep::Leaf {
        kind: crate::sweep::LeafKind::Manifest,
        flags: 0,
        path: manifest_path,
        stamp: None,
        id: ContentId::of(crate::sweep::FILE_DOMAIN, manifest),
    });
    rows.rows.push(crate::sweep::Leaf {
        kind: crate::sweep::LeafKind::Manifest,
        flags: 0,
        path: lock_path,
        stamp: None,
        id: ContentId::of(crate::sweep::FILE_DOMAIN, lock),
    });
    rows
}

fn shared_kept(alloc: SharedAlloc<'static>, tools: &Tools) -> Kept<'static> {
    let mut cold = Kept::new_in(alloc);
    cold.answer.serial = Gen(1);
    let file = Name::new(Kind::FileItems, ContentId::of("dst file", b"lib.rs"));
    let task = Name::new(Kind::BodyCheck, ContentId::of("dst body", b"f"));
    let src = ContentId::of("dst src", b"v1");
    cold.answer.by_file.entry(file).or_insert_with(|| blaze_own::Vec::new_in(alloc)).push(task);
    cold.answer.rows.insert(task, Row {
        key: tools.key(task, &src),
        phase: Phase::new(Stage::Bodies, 0),
        file,
        source: src,
        out: blaze_drive::key::content_key(b"dst payload").0,
        serial: Gen(1),
        defines: blaze_own::Vec::new_in(alloc),
        reads: blaze_own::Vec::new_in(alloc),
        by_cell: blaze_own::Vec::new_in(alloc),
        findings: 0,
        inline: false,
        failed: false,
    });
    cold.causes.insert(task, (Gen(1), Cause::New));
    cold
}

/// Real-store rule 43 DST. The model is intentionally just live checkout root references; the
/// assertions call production save/adopt/clean/open, so deleting the reference scan fails it.
fn run_shared_store(tape: &Tape, plant: BasePlant) -> Result<(), Broke> {
    BASE_PLANT.set(plant);
    let store = SharedStore::new(tape.below(1000, "store seed") + 1);
    let (fs, home, alloc, frame) = shared_fixture_paths(&store);
    let clock = store.io.need_clock().expect("clock");
    let err = store.io.need_err().expect("err");
    let heap_alloc = store.heap.alloc();
    let lent = home
        .open_store(&Settings::default(), crate::store::Facts { boot: Some(1), nonce: 831 }, heap_alloc)
        .expect("store");
    let erased = blaze_own::Erased::new(frame);
    let mut command = CommandStore::new(&store.cx, &lent, false, 0, None, clock.clone(), &err, erased.handle())
        .expect("command store");
    let tools = Tools([Tool(ContentId([11; 32])); blaze_drive::key::KINDS]);
    let toolchain = blaze_toolchain::ToolchainId([4; 32]);
    let manifest = b"[package]\nname = \"dst\"\nversion = \"0.1.0\"\n";
    let lock = b"version = 4\n\n[[package]]\nname = \"dst\"\nversion = \"0.1.0\"\n";
    for name in SHARED_CHECKOUTS {
        let dir = fs.open_dir(&store.cx, &bstd::path::Path::new(name).expect("path")).expect("dir");
        dir.publish(&store.cx, &bstd::path::Path::new("Cargo.toml").expect("p"), bstd::fs::Content::bytes(manifest), bstd::fs::Durable::No).expect("manifest");
        dir.publish(&store.cx, &bstd::path::Path::new("Cargo.lock").expect("p"), bstd::fs::Content::bytes(lock), bstd::fs::Durable::No).expect("lock");
    }
    let payload = blaze_drive::key::content_key(b"dst payload");
    command.put(&store.cx, payload, b"dst payload").expect("payload");
    let lines = crate::engine_lines::Lines::new_in(alloc).record();
    let qualifiers = RootQualifiers::default();
    let rows = shared_rows(frame, manifest, lock);
    let mut held: [StdVec<Key>; 4] = std::array::from_fn(|_| StdVec::new());
    let mut published: Option<Key> = None;

    let events = 12 + tape.below(8, "extra shared events");
    for step in 0..events {
        // The fixed causal prefix (publish 0, adopt 1, clean 1, open 2), then tape-chosen steps.
        let op: u64 = if step < 4 { step } else { tape.below(4, "publish/adopt/clean/open") };
        let who = if step < 4 {
            [0usize, 1, 1, 2][usize::try_from(step).expect("prefix step")]
        } else {
            usize::try_from(tape.below(4, "checkout")).expect("bounds")
        };
        let name = SHARED_CHECKOUTS[who];
        match op {
            0 => {
                let journal = crate::journal_sweep::take(&store.cx, &fs, &fs.open_dir(&store.cx, &bstd::path::Path::new(name).unwrap()).unwrap(), home.dir(), &clock, crate::journal_sweep::Stored::NONE, frame).expect("journal");
                let kept = shared_kept(alloc, &tools);
                let saved = save_edit(
                    &store.cx, &mut command, &lent, root_name(name, frame).as_str(), toolchain,
                    crate::graph::TargetTriple::host().unwrap_or(crate::graph::TargetTriple::Aarch64AppleDarwin),
                    &tools, &kept, (Printed { names: true, bodies_whole: true, replayable: true, lints_skipped: false }, NO_CALLER_GRANT),
                    (lines.0, &lines.1), None, &rows, &journal, alloc, frame, &[],
                    (None, core::num::NonZeroU32::MIN),
                    SaveBase::KeepWith { aux: BaseAux::default(), qualifiers },
                ).expect("publish");
                lent.commit().expect("commit publish");
                published = Some(saved.pointer_key);
                if !held[who].contains(&saved.pointer_key) { held[who].push(saved.pointer_key); }
            }
            1 => {
                let Some(pointer_key) = published else { continue };
                let dir = fs.open_dir(&store.cx, &bstd::path::Path::new(name).unwrap()).expect("dir");
                let loaded = open_base_for_tools(&store.cx, &mut command, &lent, &dir, &tools, qualifiers, None, true, alloc, frame)
                    .expect("open for adopt");
                let Some(loaded) = loaded else { continue };
                let journal = crate::journal_sweep::take(&store.cx, &fs, &dir, home.dir(), &clock, crate::journal_sweep::Stored::NONE, frame).expect("journal");
                let adopted = adopt_certified(&store.cx, &mut command, &lent, root_name(name, frame).as_str(), &loaded.pointer, &loaded.root, loaded.aux, &rows, &journal, alloc, frame).expect("adopt");
                lent.commit().expect("commit adopt");
                if let Some(new_key) = adopted {
                    if !held[who].contains(&new_key) { held[who].push(new_key); }
                }
                if !held[who].contains(&pointer_key) { held[who].push(pointer_key); }
            }
            2 => {
                unroot_checkout(&lent, name, frame).expect("clean");
                lent.commit().expect("commit clean");
                held[who].clear();
            }
            _ => {
                let dir = fs.open_dir(&store.cx, &bstd::path::Path::new(name).unwrap()).expect("dir");
                let opened = open_base_for_tools(&store.cx, &mut command, &lent, &dir, &tools, qualifiers, None, true, alloc, frame)
                    .expect("open");
                let live = held.iter().any(|refs| published.is_some_and(|p| refs.contains(&p)));
                if live && opened.is_none() {
                    return Err(Broke::Oracle("shared pointer survives adoption and cleaning but open_base_for_tools returned None".into()));
                }
                if !live && opened.is_some() {
                    return Err(Broke::Oracle("cleaned-only pointer remained openable".into()));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn real_store_shared_cleanup_keeps_base_while_another_checkout_holds_pointer() {
    check(Config::cases(64), |tape| run_shared_store(tape, BasePlant::None));
}

#[test]
fn control_real_store_pointer_only_cleanup_is_caught() {
    control(
        Config::cases(64),
        BasePlant::None,
        BasePlant::PointerOnlyRemoval,
        "shared pointer survives adoption and cleaning",
        run_shared_store,
    );
}


/// The pick: the newest of the workspace and lock, else the workspace's newest, never another
/// workspace's, and none for a workspace with no entry.
#[test]
fn the_pick_is_by_lock_then_workspace() {
    let frame = test_frame();
    let a = Workspace { id: id(1) };
    let entry = |workspace: u8, lock: ContentId, pointer: u8| Base { workspace: id(workspace), lock, layout: id(pointer), root: id(0x60 + pointer), pointer: Key(id(pointer)), qualifiers: RootQualifiers::default(), seq: 0 };
    let mut bases = blaze_own::Vec::new_in(&frame);
    for base in [entry(1, id(7), 10), entry(1, id(8), 11), entry(2, id(7), 12)] {
        bases = with_base(&bases, base, &frame);
    }
    assert_eq!(pick_base(&bases, a, id(7)).map(|it| it.pointer), Some(Key(id(10))), "its lock's, though older");
    assert_eq!(pick_base(&bases, a, id(9)).map(|it| it.pointer), Some(Key(id(11))), "no entry of its lock: its newest");
    assert_eq!(pick_base(&bases, a, NO_LOCK).map(|it| it.pointer), Some(Key(id(11))), "no lock read: its newest, never a zero-lock match");
    assert_eq!(pick_base(&bases, Workspace { id: id(3) }, id(7)), None, "another workspace's lock is never picked");
    assert_eq!(pick_by_root(&bases, id(0x60 + 10)).map(|it| it.pointer), Some(Key(id(10))), "no lock on disk: the entry of its root manifest");
    assert_eq!(pick_by_root(&bases, id(0x60 + 99)), None, "a root manifest no entry has: none");
    assert_eq!(pick_by_root(&bases, NO_ROOT), None, "no root manifest: never a zero-root match");
}

#[test]
fn qualifier_distinct_saves_survive_in_one_workspace_layout() {
    let frame = test_frame();
    let make = |features: u8, target: u8, pointer: u8| Base {
        workspace: id(1),
        lock: id(2),
        layout: id(3),
        root: id(7),
        pointer: Key(id(pointer)),
        qualifiers: RootQualifiers { features: id(features), target: id(target) },
        seq: 0,
    };

    let default_host = make(0x10, 0x20, 10);
    let no_default_host = make(0x11, 0x20, 11);
    let default_cross = make(0x10, 0x21, 12);

    let mut bases = blaze_own::Vec::new_in(&frame);
    for base in [default_host, no_default_host, default_cross] {
        bases = with_base(&bases, base, &frame);
    }

    assert_eq!(bases.len(), 3, "qualifier-only changes must not replace the same workspace/layout slot");
    assert!(bases.iter().any(|it| it.pointer == Key(id(10))));
    assert!(bases.iter().any(|it| it.pointer == Key(id(11))));
    assert!(bases.iter().any(|it| it.pointer == Key(id(12))));

    let round_trip = decode_bases(&encode_bases(&bases, &frame), &frame).expect("BEB3 round trip");
    assert_eq!(round_trip.as_slice(), bases.as_slice());
}

/// The identity: path packages' names only, in any order, any version; a fetched package
/// changes nothing; two repositories of different members differ; a lock of no path package
/// has none; the members' own lock (graph.rs `members_lock`'s form) equals the real lock's.
#[test]
fn a_workspace_is_its_path_packages_names() {
    let frame = test_frame();
    let lock = |text: &str| workspace_of_lock(text.as_bytes(), &frame);
    let real = "version = 4\n\n[[package]]\nname = \"core\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"00\"\n\n[[package]]\nname = \"cli\"\nversion = \"0.2.0\"\ndependencies = [\n \"core\",\n \"serde\",\n]\n";
    let members = "version = 4\n\n[[package]]\nname = \"cli\"\nversion = \"0.0.0\"\ndependencies = [\n \"core\",\n]\n\n[[package]]\nname = \"core\"\nversion = \"0.0.0\"\n";
    let other = "version = 4\n\n[[package]]\nname = \"reth\"\nversion = \"0.1.0\"\n";
    let fetched_only = "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    assert!(lock(real).is_some(), "a lock with path packages has a workspace");
    assert_eq!(lock(real), lock(members), "the members' own lock and the real one name one workspace");
    assert_ne!(lock(real), lock(other), "two repositories of different members differ");
    assert_eq!(lock(fetched_only), None, "a lock of no path package has none");
    assert_eq!(lock(""), None, "an empty lock has none");
    let bumped = real.replace("0.2.0", "0.3.0");
    assert_eq!(lock(real), lock(&bumped), "a version bump keeps the workspace");
}

/// A record of another form is refused, never half read: another magic, a count that is not
/// the bytes', or entries out of order.
#[test]
fn a_record_of_another_form_is_refused() {
    let frame = test_frame();
    let one = [
        // The first entry carries non-default witnesses so the round trip covers both fields.
        Base { workspace: id(1), lock: id(2), layout: id(3), root: id(7), pointer: Key(id(4)), qualifiers: RootQualifiers { features: id(9), target: id(10) }, seq: 1 },
        Base { workspace: id(1), lock: id(2), layout: id(5), root: id(8), pointer: Key(id(6)), qualifiers: RootQualifiers::default(), seq: 0 },
    ];
    let bytes = encode_bases(&one, &frame);
    assert_eq!(decode_bases(&bytes, &frame).map(|it| StdVec::from(it.as_slice())), Some(StdVec::from(one)));
    let mut other = StdVec::from(bytes.as_slice());
    other[3] = b'9';
    assert!(decode_bases(&other, &frame).is_none(), "another magic");
    assert!(decode_bases(&bytes[..bytes.len() - 1], &frame).is_none(), "a count that is not the bytes'");
    let swapped = [one[1], one[0]];
    assert!(decode_bases(&encode_bases(&swapped, &frame), &frame).is_none(), "entries out of order");
}

#[test]
fn candidate_bases_orders_by_lock_then_workspace_then_root_without_duplicates() {
    let frame = test_frame();
    let entry = |ws: u8, lock: ContentId, layout: u8, root: u8, ptr: u8| Base {
        workspace: id(ws),
        lock,
        layout: id(layout),
        root: id(root),
        pointer: Key(id(ptr)),
        qualifiers: RootQualifiers::default(),
        seq: 0,
    };
    let mut bases = blaze_own::Vec::new_in(&frame);
    // Oldest -> newest: ws1/lockA (ptr 10), ws1/lockB (ptr 11), ws1/lockA newer layout (ptr 12), ws2/lockA (ptr 13).
    for base in [
        entry(1, id(0xA1), 1, 0x61, 10),
        entry(1, id(0xB1), 2, 0x62, 11),
        entry(1, id(0xA1), 3, 0x63, 12),
        entry(2, id(0xA1), 4, 0x64, 13),
    ] {
        bases = with_base(&bases, base, &frame);
    }
    let got = candidate_bases(&bases, Some(Workspace { id: id(1) }), id(0xA1), id(0x64), &frame);
    let ptrs: StdVec<Key> = got.iter().map(|it| it.pointer).collect();
    // Same workspace + same lock newest-first (12, 10), then same workspace other lock (11); never ws2 (13).
    assert_eq!(ptrs, std::vec![Key(id(12)), Key(id(10)), Key(id(11))]);

    // When workspace has no match, falls back to matching root manifest id (never NO_ROOT).
    let by_root = candidate_bases(&bases, Some(Workspace { id: id(9) }), id(0xA1), id(0x64), &frame);
    let root_ptrs: StdVec<Key> = by_root.iter().map(|it| it.pointer).collect();
    assert_eq!(root_ptrs, std::vec![Key(id(13))]);
    assert!(candidate_bases(&bases, None, NO_LOCK, NO_ROOT, &frame).is_empty());
}
