//! Public hook/report contracts for retained stages and explicit loss at each bound.

use super::*;
use crate::telemetry::{CellOpts, OPENS};
use blaze_data::Value;
use std::{format, vec::Vec as StdVec};

static REQUIRED: [SpanSite; 2] = [
    SpanSite { namespace: "publisher called heads", name: "ensure called function head" },
    SpanSite { namespace: "publisher called heads", name: "reconstruct function symbols and attributes" },
];

fn used() -> Brief {
    let mut result = Brief::ZERO;
    result.v[Field::Allocs as usize] = 3;
    result.v[Field::HeapBytes as usize] = 24;
    result
}

fn record_stage<A: Allocator + Copy>(cell: &mut Cell<A>, site: &'static SpanSite) {
    let slot = cell.stage_open(site, 0, Brief::ZERO).expect("an admitted semantic stage");
    cell.span_close(slot, 7, used());
}

fn encoded<A: Allocator + Copy>(report: &Report<A>, alloc: A) -> Vec<u8, A> {
    let mut bytes = Vec::new_in(alloc);
    report.encode_into(&mut bytes).expect("a finished report encodes");
    bytes
}

fn decoded<A: Allocator + Copy>(bytes: &[u8], alloc: A) -> Value<A> {
    blaze_cbor::read_in(bytes, blaze_cbor::Limits::SHIPPED, alloc).expect("the complete report is valid CBOR")
}

#[test]
fn exhausted_open_slots_are_exported_and_refuse_stage_qualification() {
    let alloc = blaze_own::testing::heap().shared();
    let mut cell = Cell::new(CellOpts { worker: 0, level: Level::Spans }, alloc).expect("a worker cell");
    let mut slots = [None; OPENS];
    for slot in &mut slots {
        *slot = Some(cell.span_open(&SpanPath::ROOT, "held", 0, Brief::ZERO).expect("one of the 64 slots").0);
    }
    assert!(cell.stage_open(&REQUIRED[0], 0, Brief::ZERO).is_none(), "the 65th concurrent open is refused");
    for slot in slots.into_iter().flatten() {
        cell.span_close(slot, 7, used());
    }
    for site in &REQUIRED {
        record_stage(&mut cell, site);
    }
    cell.stop(7);
    let mut report = Report::new(ReportOpts { level: Level::Spans, most_workers: 1 }, alloc).expect("a report");
    report.merge(&Tally::ZERO, &cell).expect("the worker merges once");
    report.finish(Exit::Returned).expect("a finished report");
    assert_eq!(report.open_spans(), 0);
    assert_eq!(report.unrecorded(), 1);
    assert!(REQUIRED.iter().all(|site| report.stage(*site).is_some_and(|row| row.count == 1)));
    assert!(!report.stages_complete(&REQUIRED), "present stages do not erase an earlier refused hook");
    let shown = format!("{report}");
    assert!(shown.contains("telemetry loss: unrecorded=1 "));
    assert!(shown.contains("stage publisher called heads/ensure called function head: 1×"));
    let bytes = encoded(&report, alloc);
    let value = decoded(&bytes, alloc);
    let fields = value.as_list().expect("a report array");
    assert_eq!(fields.len(), 18);
    assert_eq!(fields[0].as_u64(), Some(2), "classified rows and loss have a new encoding version");
    let loss = fields[17].as_list().expect("explicit report loss");
    assert_eq!(loss.len(), 5);
    assert_eq!(loss[0].as_u64(), Some(1), "the stored form must retain the refused hook too");
    let rows = fields[10].as_list().expect("classified rows");
    assert_eq!(rows.iter().filter(|row| row.as_list().unwrap()[0].as_list().unwrap()[0].as_u64() == Some(1)).count(), 2);
}

#[test]
fn stages_survive_worker_and_final_physical_saturation_in_either_merge_order() {
    const NAMES: [&str; 16] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p"];
    let alloc = blaze_own::testing::heap().shared();
    let mut cells = StdVec::new();
    for (worker, name) in ["worker-a", "worker-b", "worker-c"].into_iter().enumerate() {
        let mut cell = Cell::new(CellOpts { worker: u32::try_from(worker).unwrap(), level: Level::Spans }, alloc).expect("a worker cell");
        for &first in &NAMES[..8] {
            for second in NAMES {
                let parent = SpanPath::ROOT.child(name).child(first);
                let (slot, _) = cell.span_open(&parent, second, 0, Brief::ZERO).expect("one sequential physical span");
                cell.span_close(slot, 7, used());
            }
        }
        // The ordinary table is already full. Semantic sites retain their own reservation.
        for site in &REQUIRED {
            record_stage(&mut cell, site);
        }
        cell.stop(7);
        cells.push(cell);
    }
    let mut outputs = StdVec::new();
    for order in [[0, 1, 2], [2, 1, 0]] {
        let mut report = Report::new(ReportOpts { level: Level::Spans, most_workers: 3 }, alloc).expect("a report");
        for at in order {
            report.merge(&Tally::ZERO, &cells[at]).expect("each worker merges once");
        }
        report.finish(Exit::Returned).expect("a finished report");
        assert_eq!(report.spans().iter().filter(|row| row.key.path().is_some()).count(), 248);
        assert_eq!(report.spans().len(), 250, "two stages keep their reservation after physical trimming");
        assert_eq!(report.worker_path_overflow().count, 24, "eight physical paths overflowed on each worker");
        assert_eq!(report.final_path_trim().count, 112, "360 retained worker paths compete for 248 report slots");
        assert_eq!(report.other_span().count, 136);
        assert_eq!(report.worker_stage_loss().count, 0);
        assert_eq!(report.final_stage_loss().count, 0);
        assert!(report.stages_complete(&REQUIRED));
        for site in REQUIRED {
            let row = report.stage(site).expect("the required stage survived both ordinary caps");
            assert_eq!((row.count, row.wall_ns, row.sum.get(Field::Allocs), row.sum.get(Field::HeapBytes)), (3, 21, 9, 72));
        }
        let shown = format!("{report}");
        assert!(shown.contains("worker-path-overflow=true final-path-trim=true worker-stage-rejected=0 final-stage-rejected=0"));
        let bytes = encoded(&report, alloc);
        let value = decoded(&bytes, alloc);
        let fields = value.as_list().unwrap();
        let loss = fields[17].as_list().unwrap();
        assert_eq!(loss[1].as_list().unwrap()[1].as_u64(), Some(24));
        assert_eq!(loss[2].as_list().unwrap()[1].as_u64(), Some(112));
        outputs.push(bytes);
    }
    assert_eq!(outputs[0].as_slice(), outputs[1].as_slice(), "worker arrival order cannot change retained rows or loss");
}

#[test]
fn stage_capacity_losses_name_the_worker_and_final_causes_by_string_content() {
    const fn site(name: &'static str) -> SpanSite {
        SpanSite { namespace: "diag", name }
    }
    static FIRST: [SpanSite; 8] = [site("0shared"), site("a"), site("b"), site("c"), site("d"), site("e"), site("f"), site("g")];
    static SECOND: [SpanSite; 8] = [site("0shared"), site("h"), site("i"), site("j"), site("k"), site("l"), site("m"), site("n")];
    static REFUSED: [SpanSite; 2] = [
        SpanSite { namespace: "rejected", name: "z" },
        SpanSite { namespace: "rejected", name: "a" },
    ];
    assert!(!core::ptr::eq(&FIRST[0], &SECOND[0]), "equal stage descriptors have distinct static storage");
    let alloc = blaze_own::testing::heap().shared();
    let mut cells = StdVec::new();
    for (worker, sites) in [(0, &FIRST), (1, &SECOND)] {
        let mut cell = Cell::new(CellOpts { worker, level: Level::Spans }, alloc).expect("a worker cell");
        for site in sites {
            record_stage(&mut cell, site);
        }
        let refused = &REFUSED[usize::try_from(worker).unwrap()];
        for _ in 0..(if worker == 0 { 2 } else { 1 }) {
            assert!(cell.stage_open(refused, 0, Brief::ZERO).is_none(), "a ninth distinct stage must be explicitly refused");
        }
        cell.stop(7);
        cells.push(cell);
    }
    let shared = SpanSite { namespace: "diag", name: "0shared" };
    let mut outputs = StdVec::new();
    for order in [[0, 1], [1, 0]] {
        let mut report = Report::new(ReportOpts { level: Level::Spans, most_workers: 2 }, alloc).expect("a report");
        for at in order {
            report.merge(&Tally::ZERO, &cells[at]).expect("each worker merges once");
        }
        report.finish(Exit::Returned).expect("a finished report");
        assert_eq!(report.spans().len(), 8);
        assert_eq!(report.stage(shared).expect("equal content is one stage").count, 2);
        assert_eq!(report.worker_stage_loss().count, 3);
        assert_eq!(report.worker_stage_loss().first, Some(SpanSite { namespace: "rejected", name: "a" }));
        assert_eq!(report.final_stage_loss().count, 7);
        assert_eq!(report.final_stage_loss().first, Some(SpanSite { namespace: "diag", name: "h" }));
        assert_eq!(report.other_span().count, 0, "stage loss cannot be folded into physical overflow");
        assert!(!report.stages_complete(&[shared]), "a retained required stage does not hide other rejected observations");
        let shown = format!("{report}");
        assert!(shown.contains("stage rejected at worker: rejected/a (3 observations)"));
        assert!(shown.contains("stage rejected at final report: diag/h (7 observations)"));
        let bytes = encoded(&report, alloc);
        let value = decoded(&bytes, alloc);
        let fields = value.as_list().unwrap();
        let loss = fields[17].as_list().unwrap();
        let worker_loss = loss[3].as_list().unwrap();
        let final_loss = loss[4].as_list().unwrap();
        assert_eq!(worker_loss[0].as_u64(), Some(3));
        assert_eq!(worker_loss[1].as_list().unwrap()[0].as_str(), Some("rejected"));
        assert_eq!(worker_loss[1].as_list().unwrap()[1].as_str(), Some("a"));
        assert_eq!(final_loss[0].as_u64(), Some(7));
        assert_eq!(final_loss[1].as_list().unwrap()[0].as_str(), Some("diag"));
        assert_eq!(final_loss[1].as_list().unwrap()[1].as_str(), Some("h"));
        outputs.push(bytes);
    }
    assert_eq!(outputs[0].as_slice(), outputs[1].as_slice());
}
