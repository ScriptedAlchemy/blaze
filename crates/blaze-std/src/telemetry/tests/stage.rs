//! Static stages use the existing cell and lifetime hooks without taking physical ancestry.

use super::{Brief, Cell, CellOpts, Field, Level, OPENS, SPAN_PATH_ROWS, SPAN_STAGE_ROWS, SpanKey, SpanPath, SpanSite, StageLoss, StagePlant};

static SITES: [SpanSite; 10] = [
    SpanSite { namespace: "test/stage", name: "a" },
    SpanSite { namespace: "test/stage", name: "i" },
    SpanSite { namespace: "test/stage", name: "q" },
    SpanSite { namespace: "test/stage", name: "y" },
    SpanSite { namespace: "test/stage", name: "A" },
    SpanSite { namespace: "test/stage", name: "I" },
    SpanSite { namespace: "test/stage", name: "Q" },
    SpanSite { namespace: "test/stage", name: "Y" },
    SpanSite { namespace: "test/stage", name: "B" },
    SpanSite { namespace: "test/stage", name: "Z" },
];

static EQUAL_SITE: SpanSite = SpanSite { namespace: "test/stage", name: "a" };

fn used(allocations: u64) -> Brief {
    let mut brief = Brief::ZERO;
    brief.v[Field::Allocs as usize] = allocations;
    brief
}

fn saturate_paths(cell: &mut Cell<impl core::alloc::Allocator + Copy>) {
    const NAMES: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];
    for root in ["before", "after"] {
        for first in NAMES {
            for second in NAMES {
                let path = SpanPath::ROOT.child(root).child(first);
                let (slot, _) = cell.span_open(&path, second, 0, Brief::ZERO).expect("sequential open");
                cell.span_close(slot, 7, used(3));
            }
        }
    }
}

/// What the stage oracle saw broken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StageBroken {
    /// A site the reserved stage rows have room for was refused.
    Refused { site: SpanSite },
    /// An admitted site has no row of its own.
    RowLost { site: SpanSite },
    /// A retained site's row is not what was recorded: (closes, wall ns, allocations).
    RowWrong { site: SpanSite, got: (u64, u64, u64), want: (u64, u64, u64) },
    /// A site past the reserved stage rows was admitted.
    Admitted { site: SpanSite },
    /// The loss does not count and name the rejected observations.
    Loss { got: StageLoss },
    /// Stage observations were charged to physical-path overflow: its count.
    Overflow { got: u64 },
    /// A slot was left open, or an observation counted unrecorded.
    Unclosed { open: u64, unrecorded: u64 },
    /// Opening, closing or rejecting stages allocated.
    Allocated { allocations: usize, live_bytes: usize },
}

/// The stages' observations on `cell`, its physical paths already full: what the invariant of
/// [`static_stage_reservation_survives_path_saturation_and_names_its_own_loss`] asks of them.
fn stages_after_saturation(cell: &mut Cell<impl core::alloc::Allocator + Copy>, plant: StagePlant) -> Result<(), StageBroken> {
    let paths_overflowed = cell.parts().0.other().count;
    let bucket = SpanKey::Stage(SITES[0]).id() as usize % SPAN_STAGE_ROWS;
    for site in &SITES[..SPAN_STAGE_ROWS] {
        assert_eq!(SpanKey::Stage(*site).id() as usize % SPAN_STAGE_ROWS, bucket, "these different sites collide in the table");
        for _ in 0..2 {
            let slot = cell.stage_open_planted(site, 10, Brief::ZERO, plant).ok_or(StageBroken::Refused { site: *site })?;
            cell.span_close(slot, 17, used(3));
        }
    }
    for site in &SITES[..SPAN_STAGE_ROWS] {
        if !cell.parts().0.rows().any(|row| row.key.site() == Some(site)) {
            return Err(StageBroken::RowLost { site: *site });
        }
    }
    if cell.stage_loss() != &StageLoss::ZERO {
        return Err(StageBroken::Loss { got: *cell.stage_loss() });
    }
    // Equivalent static descriptors are the same site, even after every row is taken.
    assert!(!core::ptr::eq(&SITES[0], &EQUAL_SITE));
    let slot = cell.stage_open_planted(&EQUAL_SITE, 20, Brief::ZERO, plant).ok_or(StageBroken::Refused { site: EQUAL_SITE })?;
    cell.span_close(slot, 27, used(3));
    for index in [9, 8, 9] {
        if let Some(slot) = cell.stage_open_planted(&SITES[index], 30, Brief::ZERO, plant) {
            cell.span_close(slot, 37, used(3));
            return Err(StageBroken::Admitted { site: SITES[index] });
        }
    }
    let loss = StageLoss { count: 3, first: Some(SITES[8]) };
    if cell.stage_loss() != &loss {
        return Err(StageBroken::Loss { got: *cell.stage_loss() });
    }
    let overflowed = cell.parts().0.other().count;
    if overflowed != paths_overflowed {
        return Err(StageBroken::Overflow { got: overflowed });
    }
    for (index, site) in SITES[..SPAN_STAGE_ROWS].iter().enumerate() {
        let row = cell.parts().0.rows().find(|row| row.key.site() == Some(site)).ok_or(StageBroken::RowLost { site: *site })?;
        let count = if index == 0 { 3 } else { 2 };
        let (got, want) = ((row.count, row.wall_ns, row.sum.get(Field::Allocs)), (count, 7 * count, 3 * count));
        if got != want {
            return Err(StageBroken::RowWrong { site: *site, got, want });
        }
    }
    if (cell.open_spans(), cell.unrecorded()) != (0, 0) {
        return Err(StageBroken::Unclosed { open: cell.open_spans(), unrecorded: cell.unrecorded() });
    }
    Ok(())
}

/// The scenario: a cell's physical paths saturated, then the stages observed, `plant` taken by
/// [`Cell::stage_open`]'s seam. The first invariant it finds broken.
fn reservation_after_path_saturation(plant: StagePlant) -> Result<(), StageBroken> {
    let counting = blaze_own::testing::Counting::new(blaze_own::testing::TestHeap);
    let seen = {
        let mut cell = Cell::new(CellOpts { worker: 0, level: Level::Spans }, &counting).expect("a cell");
        let allocations = counting.allocations();
        let reserved = counting.live_bytes();
        saturate_paths(&mut cell);
        assert_eq!(cell.parts().0.rows().count(), SPAN_PATH_ROWS, "the physical paths are full");
        assert_eq!(cell.parts().0.other().count, 128 - SPAN_PATH_ROWS as u64);
        let seen = stages_after_saturation(&mut cell, plant).and_then(|()| {
            let used = (counting.allocations(), counting.live_bytes());
            if used == (allocations, reserved) {
                Ok(())
            } else {
                Err(StageBroken::Allocated { allocations: used.0.saturating_sub(allocations), live_bytes: used.1 })
            }
        });
        if seen.is_ok() {
            std::println!(
                "stage layout: SpanPath={} SpanKey={} SpanRow={} Open={} Cx={} StageGuard={} Cell={} cell_reserved_bytes={reserved} cell_allocations={allocations}",
                size_of::<SpanPath>(),
                size_of::<SpanKey>(),
                size_of::<super::SpanRow>(),
                size_of::<super::Open>(),
                size_of::<crate::Cx>(),
                size_of::<crate::cx::StageGuard>(),
                core::mem::size_of_val(&cell),
            );
        }
        seen
    };
    counting.check().expect("the fixed cell reservations freed");
    seen
}

/// The invariant: physical-path saturation leaves the static-stage reservation available;
/// admitted sites retain their content identity and repeated observations, while exhausted
/// stage rows count rejected observations separately and name a rejected site; none of it
/// allocates.
#[test]
fn static_stage_reservation_survives_path_saturation_and_names_its_own_loss() {
    assert_eq!(reservation_after_path_saturation(StagePlant::None), Ok(()));
}

/// Controls [`static_stage_reservation_survives_path_saturation_and_names_its_own_loss`]:
/// `stage_open` recording the stage as an ordinary physical span (planted through its seam)
/// loses the site's row once the physical paths are full, and the same oracle says so.
#[test]
fn the_oracle_catches_a_late_stage_recorded_only_as_a_physical_path() {
    assert_eq!(reservation_after_path_saturation(StagePlant::RecordedAsPath), Err(StageBroken::RowLost { site: SITES[0] }));
}

/// A physical span past path saturation is charged to path overflow, never to a stage: a span
/// named like a site, however deep, keeps no row for that site.
#[test]
fn a_physical_span_named_like_a_stage_overflows_with_the_paths() {
    let mut cell = Cell::new(CellOpts { worker: 0, level: Level::Spans }, blaze_own::testing::heap().shared()).expect("a cell");
    saturate_paths(&mut cell);
    let parent = SpanPath::ROOT.child("one").child("two").child("three").child("four");
    let (slot, _) = cell.span_open(&parent, SITES[0].name, 0, Brief::ZERO).expect("an ordinary open slot");
    cell.span_close(slot, 7, used(3));
    assert!(!cell.parts().0.rows().any(|row| row.key.site() == Some(&SITES[0])), "physical nesting alone cannot retain the diagnostic site");
    assert_eq!(cell.parts().0.other().count, 129 - SPAN_PATH_ROWS as u64);
}

#[test]
fn stages_share_open_slots_and_exclude_separately_charged_nested_tasks() {
    let mut cell = Cell::new(CellOpts { worker: 0, level: Level::Spans }, blaze_own::testing::heap().shared()).expect("a cell");
    let (parent_slot, path) = cell.span_open(&SpanPath::ROOT, "physical", 0, used(0)).expect("physical span");
    let stage = cell.stage_open(&SITES[0], 1, used(2)).expect("stage");
    let nested = cell.task_open("nested", &path, 2, used(3));
    cell.task_close(nested, 10, used(10), false);
    cell.span_close(stage, 20, used(15));
    cell.span_close(parent_slot, 21, used(16));
    let spans = cell.parts().0;
    let stage = spans.rows().find(|row| row.key.site() == Some(&SITES[0])).expect("stage row");
    assert_eq!((stage.count, stage.wall_ns, stage.sum.get(Field::Allocs)), (1, 19, 6));
    let physical = spans.rows().find(|row| row.key.path().is_some_and(|p| p.same(&path))).expect("physical row");
    assert_eq!((physical.count, physical.wall_ns, physical.sum.get(Field::Allocs)), (1, 21, 16));
    let mut held = [None; OPENS];
    for slot in &mut held {
        *slot = Some(cell.span_open(&SpanPath::ROOT, "held", 30, Brief::ZERO).expect("shared open slot").0);
    }
    assert!(cell.stage_open(&SITES[1], 30, Brief::ZERO).is_none());
    assert_eq!(cell.stage_loss(), &StageLoss { count: 1, first: Some(SITES[1]) });
    assert_eq!(cell.unrecorded(), 1);
    for slot in held.into_iter().flatten() {
        cell.span_close(slot, 31, Brief::ZERO);
    }
    assert_eq!(cell.open_spans(), 0);
}

#[test]
fn cx_stage_guard_keeps_physical_ancestry_under_an_extra_parent() {
    use crate::{Io, io::{Limits, SimWorld}, mem::TASK_FRAME, workers::{Limits as WorkerLimits, Workers, WorkersOpts, WorkersSetup}};

    let mut opts = WorkersOpts::new(WorkersSetup { limits: WorkerLimits::BARE, seed: None, models: 1 }).expect("worker options");
    opts.telemetry(Level::Spans, blaze_own::testing::heap().shared());
    let io = Io::simulated_on(SimWorld::new(3, Limits::USUAL), Workers::new(opts).expect("workers"));
    let cx = io.cx(core::time::Duration::from_secs(60), TASK_FRAME).expect("root context");
    drop(cx.stage(&SITES[0]));
    let one = cx.span("one");
    let two = one.span("two");
    let three = two.span("three");
    let four = three.span("four");
    let stage = four.stage(&SITES[0]);
    let five = four.span("five");
    let begun = five.task_began("nested");
    five.task_ended(begun, false);
    drop(five);
    drop(stage);
    drop(four);
    drop(three);
    drop(two);
    drop(one);
    cx.on_worker(|worker| {
        let (_, cell) = worker.telemetry().expect("the root's telemetry");
        assert_eq!(cell.open_spans(), 0, "guards and contexts close their own tokens");
        assert_eq!(cell.stage_loss(), &StageLoss::ZERO);
        let stage = cell.parts().0.rows().find(|row| row.key.site() == Some(&SITES[0])).expect("one static site at both depths");
        assert_eq!(stage.count, 2);
        let folded = cell.parts().0.rows().filter_map(|row| row.key.path()).find(|path| path.deeper()).expect("the physical fifth level folds");
        assert_eq!(folded.names(), &["one", "two", "three", "four"]);
        for path in cell.parts().0.rows().filter_map(|row| row.key.path()) {
            assert!(!path.names().contains(&SITES[0].name));
            assert!(!path.names().contains(&SITES[0].namespace));
        }
    });
    assert!(io.trace(|trace| trace.records().iter().all(|row| row.span != SITES[0].name)), "a stage does not become a physical trace root");
}
