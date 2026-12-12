//! Deterministic simulation test (DST) proving that `retry_union_commit` applies the same
//! `satisfied_in_commit` filter the initial commit preparation did (fork commit
//! `6f5e7ae381`). A staged replacement pointer's predecessor row is dropped from
//! `self.touches` on the retry path. GC sweeps the predecessor after the writer has
//! adopted the racer's root and recomputed its touches but before it locks the retry flip.
//!
//! Oracle: with `Plant::None` the commit succeeds and the replacement pointer is readable.
//! With `Plant::RetryKeepsSweptPredecessor` (planted bug: skips the filter on the retry path
//! only) the same schedule fails with `StoreError::SweptUnder`. Rule 23, test-the-cause.

use core::time::Duration;

use blaze_core::{
    Driver, Effect,
    sim::{Faults, Sim},
    wait::Deadline,
};
use blaze_ids::ContentId;
use blaze_keyed::{
    kind::{Namespace, ReservedTag, Tag},
    store::StoreError,
};
use blaze_mem::Frame;
use blaze_sim::{Broken, Config, Tape};

use super::{
    Serial,
    core::{Batch, EffectList, INDEX_CHUNK, IndexedRootUnion, Liveness, MERGE_BUFFER, Plain, PlainConfig, Plant, ROOT_LIFE_NS, TAGS, TierPlant, Tiers},
    test_root,
};

const TAG: Tag = Tag(1);

fn dir() -> blaze_core::FileName {
    blaze_core::FileName::new("retry-union").expect("dir")
}

fn reached_cfg(nonce: u64, root: &Frame) -> PlainConfig<&Frame> {
    let mut writes = Vec::new_in(root);
    writes.push(Namespace::LOCAL);
    let mut reads = Vec::new_in(root);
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

fn settle_one(sim: &mut Sim, store: &mut Plain<&Frame>, effects: &mut EffectList) {
    drive_until(sim, store, effects, &[], Until::Ready);
}

enum Until {
    Ready,
    RetryLock { racer_root: crate::Key },
}

/// Leave the retry's lock unsubmitted so the collector can flip without contention.
/// The racer's root in the writer's own manifest distinguishes this lock from the first.
fn drive_until(
    sim: &mut Sim,
    store: &mut Plain<&Frame>,
    effects: &mut EffectList,
    batches: &[&Batch],
    until: Until,
) {
    let mut done = Default::default();
    for _ in 0..20_000 {
        if let Some(why) = store.broken() {
            panic!("retry-union simulation stopped: {why}");
        }
        if let Until::RetryLock { racer_root } = &until
            && store.root_named("tool.0") == Some(*racer_root)
            && effects.iter().any(|effect| matches!(effect, Effect::Lock { .. }))
        {
            assert_eq!(sim.in_flight(), 0, "only the collector may run while the retry is parked");
            return;
        }
        sim.submit(effects);
        if sim.in_flight() == 0 {
            assert!(store.ready(), "retry-union stalled in {}", store.what());
            assert!(matches!(until, Until::Ready), "writer never requested the union retry lock");
            return;
        }
        let deadline = Deadline::after(sim.now(), Duration::from_secs(1));
        sim.poll(&mut done, deadline);
        let wall = sim.wall_ns();
        for completion in done.drain(..) {
            store.complete_with_par(completion, wall, batches, &[], &Serial, effects);
        }
    }
    panic!("retry_union scenario did not settle in 20_000 polls");
}

/// Scenario as described in the module doc comment. Returns `Err` with a message when the
/// run violates the oracle for its plant.
fn scenario(plant: Plant) -> Result<(), String> {
    let root = test_root();
    let mut sim = Sim::new(11, Faults::default());

    // The predecessor and its target have their own unrooted segment so a sweep
    // can remove both without having to rewrite any live index.
    let mut seeder = Plain::planted(reached_cfg(1, &root), &root, Plant::None);
    let mut seeder_effects = EffectList::default();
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

    seeder.release_lease();
    seeder.commit(&[], sim.wall_ns(), &mut seeder_effects).expect("seed commit");
    settle_one(&mut sim, &mut seeder, &mut seeder_effects);
    assert!(matches!(seeder.take_committed(), Some(Ok(_))));

    // A separate flip publishes the base index and its root.
    let mut root_setter = Plain::planted(reached_cfg(2, &root), &root, Plant::None);
    let mut rs_effects = EffectList::default();
    root_setter.open_whole(&mut rs_effects);
    settle_one(&mut sim, &mut root_setter, &mut rs_effects);
    let unrelated_payload = key(9002);
    root_setter.put(unrelated_payload, Namespace::LOCAL, TAG, b"unrelated").expect("put unrelated");
    let base_idx = root_setter.index(&[unrelated_payload]).expect("index for base root");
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
    let mut wr_effects = EffectList::default();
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

    // Racer writer flips the same indexed root before `wr` commits. `wr`'s open-time expected
    // base was `seeder_root`; the racer updates `tool.0` to point at a different index. This
    // forces `wr`'s flip_refresh to see `union_conflict` → `Then::RetryUnion`.
    let mut racer = Plain::planted(reached_cfg(4, &root), &root, Plant::None);
    let mut racer_effects = EffectList::default();
    racer.open_whole(&mut racer_effects);
    settle_one(&mut sim, &mut racer, &mut racer_effects);
    let racer_root = racer.root_named("tool.0").expect("racer sees base");
    assert_eq!(racer_root, seeder_root);
    let racer_key = key(9020);
    racer.put(racer_key, Namespace::LOCAL, TAG, b"racer payload").expect("racer put");
    let racer_idx = racer.index(&[racer_key]).expect("racer index");
    let u_for_racer = [base_idx, racer_idx];
    let raced_root = racer
        .root_through_union(
            "tool.0",
            IndexedRootUnion { indexes: &u_for_racer, added: &[racer_idx], expected_base: Some(racer_root) },
            ROOT_LIFE_NS,
        )
        .expect("racer queues union");
    racer.release_lease();
    racer.commit(&[], sim.wall_ns(), &mut racer_effects).expect("racer commits");
    settle_one(&mut sim, &mut racer, &mut racer_effects);
    assert!(matches!(racer.take_committed(), Some(Ok(_))));
    assert_ne!(raced_root, seeder_root);
    assert_eq!(racer.root_named("tool.0"), Some(raced_root));

    // The writer also queues a union on `tool.0` — expected_base = `seeder_root` (matches
    // what wr opened on) → flip MUST observe the racer's change → union_conflict →
    // RetryUnion path. The retry recomputes `self.touches` from `reused_par`; WITHOUT the
    // satisfied_in_commit filter the swept predecessor pointer key is still in touches →
    // SweptUnder. WITH it, the predecessor is dropped and the retry flips cleanly.
    let mine_key = key(9030);
    wr.put(mine_key, Namespace::LOCAL, TAG, b"mine payload").expect("wr mine put");
    // The new index must name the pointer. Merely writing a batch would give
    // reused_par no reason to look for the predecessor in a committed segment.
    let mine_idx = wr.index(&[mine_key, predecessor_segment_pointer, repl_target, side_payload]).expect("wr mine index");
    let wr_root_now = wr.root_named("tool.0").expect("wr reads tool.0");
    assert_eq!(wr_root_now, seeder_root);
    let u_for_wr = [base_idx, mine_idx];
    wr
        .root_through_union(
            "tool.0",
            IndexedRootUnion { indexes: &u_for_wr, added: &[mine_idx], expected_base: Some(wr_root_now) },
            ROOT_LIFE_NS,
        )
        .expect("wr queues union");

    wr.release_lease();
    let batches = [&batch];
    wr.commit(&batches, sim.wall_ns(), &mut wr_effects).expect("start commit");
    drive_until(&mut sim, &mut wr, &mut wr_effects, &batches, Until::RetryLock { racer_root: raced_root });
    let (old_at, _) = wr.newest_mapped(Namespace::LOCAL, &predecessor_segment_pointer).expect("retry still sees the predecessor");
    let predecessor_segment = wr.mapped_at(old_at).seg().id;

    let mut gc = Plain::planted(reached_cfg(5, &root), &root, Plant::None);
    let mut gc_effects = EffectList::default();
    gc.open_whole(&mut gc_effects);
    settle_one(&mut sim, &mut gc, &mut gc_effects);
    assert_eq!(gc.root_named("tool.0"), Some(raced_root));
    assert!(gc.compact(&mut gc_effects));
    settle_one(&mut sim, &mut gc, &mut gc_effects);
    let sliced = gc.take_sliced().expect("compaction verdict");
    assert!(!sliced.aborted && sliced.dropped >= 2, "the sweep must drop both predecessor records");
    assert!(gc.newest_mapped(Namespace::LOCAL, &predecessor_segment_pointer).is_none(), "predecessor pointer must be swept out");
    assert!(gc.newest_mapped(Namespace::LOCAL, &pred_target).is_none(), "predecessor target must be swept out");

    drive_until(&mut sim, &mut wr, &mut wr_effects, &batches, Until::Ready);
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
            let mut reader_effects = EffectList::default();
            reader.open_whole(&mut reader_effects);
            settle_one(&mut sim, &mut reader, &mut reader_effects);
            let root_key = reader.root_named("tool.0").expect("merged root");
            let merged = reader.get(&root_key).expect("merged index list");
            assert_eq!(merged.bytes.len(), 3 * 32);
            for index in [base_idx, racer_idx, mine_idx] {
                assert!(merged.bytes.chunks_exact(32).any(|bytes| bytes == index.0.0), "lost index {index:?}");
                assert!(reader.get(&index).is_some(), "missing index record {index:?}");
            }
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
                Err(StoreError::SweptUnder { key, segment })
                    if key == predecessor_segment_pointer.0 && segment == predecessor_segment => {}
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

fn open_durable<'a>(sim: &mut Sim, root: &'a Frame, nonce: u64, boot: u64, plant: Plant, tiers: Tiers) -> Plain<&'a Frame> {
    let mut cfg = reached_cfg(nonce, root);
    cfg.durable = true;
    cfg.boot = boot;
    let mut store = Plain::tiered(cfg, root, plant, tiers, MERGE_BUFFER, INDEX_CHUNK);
    let mut effects = EffectList::default();
    store.open_whole(&mut effects);
    settle_one(sim, &mut store, &mut effects);
    store
}

blaze_sim::points! {
    enum SweepPoint {
        Parked,
        CutBeforeRetry,
        CutAfterCommit,
    }
}

#[derive(Debug)]
enum SweepFailure {
    LostPeerRecord,
}

impl core::fmt::Display for SweepFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("a recovered peer index names a record lost to the parked sweep")
    }
}

blaze_sim::plants! {
    enum SweepPlant breaks SweepFailure {
        None,
        Rebase => SweepFailure::LostPeerRecord,
    }
}

/// The collector judges an entire segment dead. A peer then publishes an index
/// reaching that segment. The collector's own union has to adopt the peer's
/// manifest before it can flip, but its parked copy still predates the peer.
fn parked_sweep_preserves_peer_record(tape: &Tape, plant: SweepPlant) -> Result<(), Broken<SweepFailure>> {
    let root = test_root();
    let mut sim = Sim::new(tape.next_u64("parked sweep disk"), Faults::default());
    let tiers = Tiers::capped(128, tape.tiny_cap(2048u64, 4096, "segment cap"), TierPlant::None);
    let before_retry = tape.coin("power cut before retry instead of after the durable union");
    let mut effects = EffectList::default();
    let old = key(9100);
    let bytes = b"unrooted until the peer publishes";
    let mut seed = open_durable(&mut sim, &root, 1, 1, Plant::None, tiers);
    seed.put(old, Namespace::LOCAL, TAG, bytes).expect("seed the unrooted segment");
    seed.release_lease();
    seed.commit(&[], sim.wall_ns(), &mut effects).expect("start seed commit");
    settle_one(&mut sim, &mut seed, &mut effects);
    seed.take_committed().expect("seed verdict").expect("seed committed");

    let bug = match plant {
        SweepPlant::None => Plant::None,
        SweepPlant::Rebase => Plant::PruneAgainstAdoptedManifest,
    };
    let mut collector = open_durable(&mut sim, &root, 2, 1, bug, tiers);
    assert_eq!(collector.root_named("tool.0"), None);
    assert!(collector.fold_slice(&mut effects).expect("plan the unrooted sweep"));
    settle_one(&mut sim, &mut collector, &mut effects);
    assert!(collector.slice_parked());
    tape.reach(SweepPoint::Parked);

    let mut peer = open_durable(&mut sim, &root, 3, 1, Plant::None, tiers);
    assert_eq!(peer.get(&old).expect("peer reads the old row").bytes, bytes);
    let theirs = peer.index(&[old]).expect("peer index");
    let peer_root = peer.root_through("tool.0", &[theirs], ROOT_LIFE_NS).expect("peer publishes the index");
    peer.release_lease();
    peer.commit(&[], sim.wall_ns(), &mut effects).expect("start peer commit");
    settle_one(&mut sim, &mut peer, &mut effects);
    peer.take_committed().expect("peer verdict").expect("peer committed");

    let fresh = key(9101);
    collector.put(fresh, Namespace::LOCAL, TAG, b"new row").expect("new row");
    let ours = collector.index(&[fresh]).expect("collector index");
    let added = [ours];
    collector.root_through_union(
        "tool.0",
        IndexedRootUnion { indexes: &added, added: &added, expected_base: None },
        ROOT_LIFE_NS,
    ).expect("union from the original empty view");
    collector.release_lease();
    collector.commit(&[], sim.wall_ns(), &mut effects).expect("start union commit");
    drive_until(&mut sim, &mut collector, &mut effects, &[], Until::RetryLock { racer_root: peer_root });
    if before_retry {
        sim.crash();
        tape.reach(SweepPoint::CutBeforeRetry);
        let reader = open_durable(&mut sim, &root, 4, 2, Plant::None, tiers);
        assert_eq!(reader.root_named("tool.0"), Some(peer_root));
        assert_eq!(reader.get(&theirs).expect("peer index after crash").bytes, old.0.0.as_slice());
        assert_eq!(reader.get(&old).expect("peer record before retry").bytes, bytes);
        return Ok(());
    }
    settle_one(&mut sim, &mut collector, &mut effects);
    collector.take_committed().expect("union verdict").expect("union committed");
    let sweep = collector.take_sliced().expect("parked sweep verdict");

    sim.crash();
    tape.reach(SweepPoint::CutAfterCommit);
    let reader = open_durable(&mut sim, &root, 4, 2, Plant::None, tiers);
    let union = reader.root_named("tool.0").expect("committed union");
    let indexes = reader.get(&union).expect("union index list");
    assert_eq!(indexes.bytes.len(), 2 * 32);
    for (index, member) in [(ours, fresh), (theirs, old)] {
        assert!(indexes.bytes.chunks_exact(32).any(|chunk| chunk == index.0.0));
        assert_eq!(reader.get(&index).expect("listed index").bytes, member.0.0.as_slice());
    }
    assert_eq!(reader.get(&fresh).expect("collector's record").bytes, b"new row");
    let reused = reader.get(&old);
    assert_eq!(reused.is_some(), sweep.aborted, "only the parked sweep can remove the peer's record");
    match reused {
        Some(record) => {
            assert_eq!(record.bytes, bytes);
            Ok(())
        }
        None => Err(Broken::Oracle(SweepFailure::LostPeerRecord)),
    }
}

#[test]
fn union_retry_does_not_rebase_a_parked_sweep() {
    const REACH: &[blaze_sim::PointId] = &[SweepPoint::Parked.id(), SweepPoint::CutBeforeRetry.id(), SweepPoint::CutAfterCommit.id()];
    blaze_sim::check(Config::cases(16).must_reach_points(REACH), |tape| parked_sweep_preserves_peer_record(tape, SweepPlant::None));
}

#[test]
fn the_oracle_catches_a_sweep_rebased_on_the_peer_manifest() {
    blaze_sim::controls(Config::cases(16), parked_sweep_preserves_peer_record);
}

