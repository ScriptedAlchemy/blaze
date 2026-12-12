//! Deterministic simulation test (DST) proving that `retry_union_commit` applies the same
//! `satisfied_in_commit` filter the initial commit preparation did (fork commit
//! `6f5e7ae381`). A staged replacement pointer's predecessor row is dropped from
//! `self.touches` on the retry path, so a concurrent GC sweep of the predecessor between
//! the first preparation and the retry flip no longer puts a `SweptUnder` on the retry.
//!
//! Oracle: with `Plant::None` the commit succeeds and the replacement pointer is readable.
//! With `Plant::RetryKeepsSweptPredecessor` (planted bug: skips the filter on the retry path
//! only) the same schedule fails with `StoreError::SweptUnder`. Rule 23, test-the-cause.

use std::time::Duration;

use blaze_core::{Completion, Effect,
    sim::{Faults, Sim},
    wait::Deadline,
};
use blaze_ids::ContentId;
use blaze_keyed::{
    kind::{Namespace, ReservedTag, Tag},
    store::StoreError,
};
use blaze_mem::Frame;

use super::{
    core::{Batch, IndexedRootUnion, Liveness, Plain, PlainConfig, Plant, ROOT_LIFE_NS, TAGS},
    test_root,
};

const TAG: Tag = Tag(1);

fn dir() -> blaze_core::FileName {
    blaze_core::FileName::new("retry-union").expect("dir")
}

fn reached_cfg(nonce: u64, root: &Frame) -> PlainConfig<&Frame> {
    let mut writes = blaze_own::Vec::new_in(root);
    writes.push(Namespace::LOCAL);
    let mut reads = blaze_own::Vec::new_in(root);
    reads.push(Namespace::LOCAL);
    PlainConfig {
        dir: dir(),
        tags: nonce * TAGS,
        cap_bytes: u64::MAX,
        boot: 1,
        nonce: 1000 + nonce,
        durable: false,
        machine: PlainConfig::empty_machine(root),
        writes,
        reads,
        liveness: Liveness::Reached,
        lock_step: crate::plain::LockStep::Backoff,
    }
}

fn key(n: u32) -> crate::Key {
    crate::Key(ContentId::of("plain retry-union key", &n.to_le_bytes()))
}

/// Drain every effect of `store` through `sim` via `Plain::complete` until nothing is in
/// flight (matching the pattern in tests.rs's `settle` but driving a single store).
fn settle_one<A: blaze_core::Allocator + Clone + Send + Sync>(
    sim: &mut Sim,
    store: &mut Plain<A>,
    effects: &mut core::vec::Vec<Effect>,
) {
    let mut done: core::vec::Vec<Completion> = core::vec![];
    for _ in 0..20_000 {
        sim.submit(effects);
        if sim.in_flight() == 0 {
            return;
        }
        sim.poll(&mut done, Deadline::after(sim.now(), Duration::from_secs(1)));
        let wall = sim.wall_ns();
        for completion in done.drain(..) {
            store.complete(completion, wall, effects);
        }
    }
    panic!("retry_union scenario did not settle in 20_000 polls");
}

/// Scenario as described in the module doc comment. Returns `Err` with a message when the
/// run violates the oracle for its plant.
fn scenario(plant: Plant) -> Result<(), String> {
    let root = test_root();
    let mut sim = Sim::new(11, Faults::default());

    // Seed.0: seeder writes a predecessor pointer row (pred_target + pointer), plus an
    // unrelated record to build the initial indexed root `tool.0`.
    let mut seeder = Plain::planted(reached_cfg(1, &root), &root, Plant::None);
    let mut seeder_effects = core::vec![];
    seeder.open_whole(&mut seeder_effects);
    settle_one(&mut sim, &mut seeder, &mut seeder_effects);

    let pred_target = key(9000);
    let pred_bytes = b"pred target payload";
    seeder.put(pred_target, Namespace::LOCAL, TAG, pred_bytes).expect("put pred target");
    let predecessor_segment_pointer = key(9001);
    let ptr_tag = ReservedTag::Pointer.tag();
    seeder
        .put(predecessor_segment_pointer, Namespace::LOCAL, ptr_tag, &pred_target.0.0)
        .expect("put predecessor pointer");
    let unrelated_payload = key(9002);
    seeder.put(unrelated_payload, Namespace::LOCAL, TAG, b"unrelated").expect("put unrelated");
    let base_idx = seeder.index(&[unrelated_payload]).expect("index for base root");

    seeder.release_lease();
    seeder.commit(&[], sim.wall_ns(), &mut seeder_effects).expect("seed commit");
    settle_one(&mut sim, &mut seeder, &mut seeder_effects);
    assert!(matches!(seeder.take_committed(), Some(Ok(_))));

    // Seed.1: second flip writes the indexed root `tool.0` over `base_idx`.
    let mut root_setter = Plain::planted(reached_cfg(2, &root), &root, Plant::None);
    let mut rs_effects = core::vec![];
    root_setter.open_whole(&mut rs_effects);
    settle_one(&mut sim, &mut root_setter, &mut rs_effects);
    root_setter
        .root_through("tool.0", &[base_idx], ROOT_LIFE_NS)
        .expect("set initial indexed root");
    root_setter.release_lease();
    root_setter.commit(&[], sim.wall_ns(), &mut rs_effects).expect("root set commit");
    settle_one(&mut sim, &mut root_setter, &mut rs_effects);
    assert!(matches!(root_setter.take_committed(), Some(Ok(_))));
    let seeder_root = root_setter.root_named("tool.0").expect("see root");

    // Open the main writer NOW — BEFORE the predecessor is swept. Its open-time manifest view
    // includes the predecessor pointer's segment, so `reused_par` sees that row as touched.
    let mut wr = Plain::planted(reached_cfg(3, &root), &root, plant);
    let mut wr_effects = core::vec![];
    wr.open_whole(&mut wr_effects);
    settle_one(&mut sim, &mut wr, &mut wr_effects);
    assert!(
        wr.newest_mapped(Namespace::LOCAL, &predecessor_segment_pointer).is_some(),
        "wr must open mapping of predecessor pointer"
    );

    // Writer stages (this is what note_written_pointers collects into satisfied_in_commit on
    // the first flip):
    let repl_target = key(9010);
    let repl_bytes = b"replacement target payload";
    wr.put(repl_target, Namespace::LOCAL, TAG, repl_bytes).expect("put repl target");
    let side_payload = key(9011);
    wr.put(side_payload, Namespace::LOCAL, TAG, b"side payload").expect("put side");
    let mut batch = Batch::new(Namespace::LOCAL);
    batch.put(predecessor_segment_pointer, ptr_tag, &repl_target.0.0).expect("stage replacement pointer");

    // GC slice sweeps the predecessor segment between `wr`'s open and the commit flip. The
    // seeder that put that segment is long done with no lease, so compaction replaces it.
    // The predecessor pointer row is now absent from every live segment.
    let mut gc = Plain::planted(reached_cfg(5, &root), &root, Plant::None);
    let mut gc_effects = core::vec![];
    gc.open_whole(&mut gc_effects);
    settle_one(&mut sim, &mut gc, &mut gc_effects);
    assert!(gc.compact(&mut gc_effects));
    settle_one(&mut sim, &mut gc, &mut gc_effects);
    let sliced = gc.take_sliced().expect("compaction verdict");
    assert!(
        sliced.records > 0 || sliced.bytes_in > 0,
        "compaction must have swept something"
    );
    assert!(
        wr.newest_mapped(Namespace::LOCAL, &predecessor_segment_pointer).is_none(),
        "predecessor pointer must be swept out"
    );
    assert!(
        wr.newest_mapped(Namespace::LOCAL, &pred_target).is_none(),
        "predecessor target must be swept out"
    );

    // Racer writer flips the same indexed root before `wr` commits. `wr`'s open-time expected
    // base was `seeder_root`; the racer updates `tool.0` to point at a different index. This
    // forces `wr`'s flip_refresh to see `union_conflict` → `Then::RetryUnion`.
    let mut racer = Plain::planted(reached_cfg(4, &root), &root, Plant::None);
    let mut racer_effects = core::vec![];
    racer.open_whole(&mut racer_effects);
    settle_one(&mut sim, &mut racer, &mut racer_effects);
    let racer_root = racer.root_named("tool.0").expect("racer sees base");
    assert_eq!(racer_root, seeder_root);
    let racer_key = key(9020);
    racer.put(racer_key, Namespace::LOCAL, TAG, b"racer payload").expect("racer put");
    let racer_idx = racer.index(&[racer_key]).expect("racer index");
    let u_for_racer = [base_idx, racer_idx];
    racer
        .root_through_union(
            "tool.0",
            IndexedRootUnion { indexes: &u_for_racer, added: &[racer_idx], expected_base: racer_root },
            ROOT_LIFE_NS,
        )
        .expect("racer queues union");
    racer.release_lease();
    racer.commit(&[], sim.wall_ns(), &mut racer_effects).expect("racer commits");
    settle_one(&mut sim, &mut racer, &mut racer_effects);
    assert!(matches!(racer.take_committed(), Some(Ok(_))));

    // The writer also queues a union on `tool.0` — expected_base = `seeder_root` (matches
    // what wr opened on) → flip MUST observe the racer's change → union_conflict →
    // RetryUnion path. The retry recomputes `self.touches` from `reused_par`; WITHOUT the
    // satisfied_in_commit filter the swept predecessor pointer key is still in touches →
    // SweptUnder. WITH it, the predecessor is dropped and the retry flips cleanly.
    let mine_key = key(9030);
    wr.put(mine_key, Namespace::LOCAL, TAG, b"mine payload").expect("wr mine put");
    let mine_idx = wr.index(&[mine_key]).expect("wr mine index");
    let wr_root_now = wr.root_named("tool.0").expect("wr reads tool.0");
    let u_for_wr = [base_idx, mine_idx];
    wr
        .root_through_union(
            "tool.0",
            IndexedRootUnion { indexes: &u_for_wr, added: &[mine_idx], expected_base: wr_root_now },
            ROOT_LIFE_NS,
        )
        .expect("wr queues union");

    wr.release_lease();
    wr.commit(&[&batch], sim.wall_ns(), &mut wr_effects).expect("start commit");
    settle_one(&mut sim, &mut wr, &mut wr_effects);
    if !wr.ready() {
        return Err("commit did not settle".to_string());
    }
    let verdict = wr.take_committed().expect("commit must leave a verdict");

    match plant {
        Plant::None => {
            match verdict {
                Ok(_) => {}
                Err(why) => {
                    return Err(format!(
                        "Plant::None: commit must succeed but failed with {why:?} \
                        — satisfied_in_commit filter is broken on the retry path"
                    ))
                }
            }
            // Read the replacement back.
            let mut reader = Plain::planted(reached_cfg(6, &root), &root, Plant::None);
            let mut reader_effects = core::vec![];
            reader.open_whole(&mut reader_effects);
            settle_one(&mut sim, &mut reader, &mut reader_effects);
            let (at, entry) = reader
                .newest_mapped(Namespace::LOCAL, &predecessor_segment_pointer)
                .expect("reader must see replacement pointer");
            if entry.tag != ptr_tag {
                return Err(format!("reader saw pointer with tag {:?}", entry.tag));
            }
            if reader.mapped_at(at).payload(&entry) != repl_target.0.0 {
                return Err("replacement pointer does not point at repl_target".to_string());
            }
            let record = reader
                .get(&repl_target)
                .expect("reader must see replacement target");
            if record.bytes != repl_bytes {
                return Err("replacement target has wrong bytes".to_string());
            }
        }
        Plant::RetryKeepsSweptPredecessor => {
            match verdict {
                Err(StoreError::SweptUnder { key, .. })
                    if key == pred_target.0 || key == predecessor_segment_pointer.0 => {}
                Err(StoreError::SweptUnder { key, segment }) => {
                    return Err(format!(
                        "planted bug caught SweptUnder but on unexpected key {key:?} seg {segment}"
                    ))
                }
                Err(other) => {
                    return Err(format!(
                        "planted bug should reproduce SweptUnder, got {other:?}"
                    ))
                }
                Ok(_) => {
                    return Err(
                        "planted bug RetryKeepsSweptPredecessor must make commit fail \
                        SweptUnder, but it succeeded — filter on retry path cannot be what \
                        makes it pass"
                            .to_string()
                    )
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

/// `6f5e7ae381` restoration: a staged replacement pointer survives concurrent sweep of its
/// predecessor even when the commit is forced down the `Then::RetryUnion` path.
///
/// Deterministic tape: `Sim::new(11)`, one seeder, one GC slice, one racer union writer, one
/// main writer with staged pointer + union queue, one reader after commit.
///
/// Oracle (Plant::None): the commit succeeds, the replacement pointer reads back pointing at
/// `repl_target`, and no `SweptUnder` is raised for the predecessor.
///
/// Planted-bug control (Plant::RetryKeepsSweptPredecessor): skipping the
/// `satisfied_in_commit` filter on the retry path re-adds the swept predecessor row to
/// `self.touches`, which the retry flip treats as still_missing → `SweptUnder`. Rule 23.
#[test]
fn retry_union_commit_filters_staged_pointer_predecessors_from_touches() {
    if let Err(why) = scenario(Plant::None) {
        panic!("{why}");
    }
}

/// `test-the-cause` control: planting `RetryKeepsSweptPredecessor` MUST flip the scenario
/// from pass to fail with `StoreError::SweptUnder` on a predecessor key. If it succeeds or
/// fails with some other error, the filter on the retry path is not what made the normal
/// run pass.
#[test]
fn the_oracle_catches_retry_keeping_swept_predecessor() {
    scenario(Plant::RetryKeepsSweptPredecessor).expect("the plant must reproduce SweptUnder");
}

