//! Drive the same install protocol as the filesystem driver. A competing
//! rename can land on either side of our own, with the same or different image.

use super::{Stage, Winner, install};
use blaze_sim::{Broke, Config, Point, StorageFault, StorageFaultPoint, StorageFaultState, StorageFaultSwarm, Tape, check, control};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plant { None, AcceptConflict, IgnoreSync, Replace }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop { Crash, Io, Conflict }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    image: u8,
    files: u8,
}

struct Disk<'a> {
    tape: &'a Tape,
    plant: Plant,
    fault: Option<StorageFault>,
    // One bit for each fully synced file, then the directory entry fence.
    expected: Record,
    staged: u8,
    sealed: bool,
    discarded: bool,
    visible: Option<Record>,
    durable: Option<Record>,
    rival: Option<Record>,
    race_at: usize,
    crash_at: Option<usize>,
    step: usize,
    stopped: bool,
    failed_sync: bool,
    replaced: bool,
    checked: bool,
}

impl Disk<'_> {
    fn crash(&mut self) -> Stop {
        self.stopped = true;
        self.visible = self.durable;
        self.staged = 0;
        Stop::Crash
    }

    fn step(&mut self) -> Result<(), Stop> {
        if self.stopped { return Err(Stop::Crash); }
        if self.step == self.race_at && self.visible.is_none() {
            self.visible = self.rival;
            if self.tape.coin("rival completed catalog sync") { self.durable = self.visible; }
        }
        if Some(self.step) == self.crash_at {
            return Err(self.crash());
        }
        self.step += 1;
        Ok(())
    }

    fn fail_sync(&mut self) -> Result<(), Stop> {
        self.failed_sync = true;
        if self.plant == Plant::IgnoreSync { Ok(()) } else { Err(Stop::Io) }
    }
}

impl Stage for Disk<'_> {
    type Error = Stop;

    fn write_synced(&mut self, index: usize) -> Result<(), Stop> {
        self.step()?;
        if let Some(fault @ StorageFault::TornTail { artifact_slot, keep_bytes, .. }) = self.fault
            && index == artifact_slot && keep_bytes < 1024
        {
            fault.record_reach(self.tape);
            return self.fail_sync();
        }
        self.staged |= 1 << index;
        Ok(())
    }

    fn sync_stage(&mut self) -> Result<(), Stop> {
        self.step()?;
        if let Some(fault @ StorageFault::ReorderedSync { defer_slot, .. }) = self.fault {
            fault.record_reach(self.tape);
            self.staged &= !(1 << defer_slot);
            return self.fail_sync();
        }
        self.sealed = true;
        Ok(())
    }

    fn install_exclusive(&mut self) -> Result<Winner, Stop> {
        self.step()?;
        if self.visible.is_some() {
            if self.plant != Plant::Replace { return Ok(Winner::Existing); }
            self.replaced = true;
        }
        let files = if self.sealed { self.staged } else { 0 };
        self.visible = Some(Record { image: self.expected.image, files });
        Ok(Winner::Ours)
    }

    fn discard_stage(&mut self) -> Result<(), Stop> {
        self.step()?;
        if let Some(fault @ StorageFault::CrashMidGc { .. }) = self.fault {
            fault.record_reach(self.tape);
            return Err(self.crash());
        }
        self.staged = 0;
        self.discarded = true;
        Ok(())
    }

    fn sync_catalog(&mut self) -> Result<(), Stop> {
        self.step()?;
        if let Some(fault @ StorageFault::StaleManifestRoot { .. }) = self.fault {
            fault.record_reach(self.tape);
            // Losing the new directory entry on restart cannot grant a successful publication.
            return self.fail_sync();
        }
        self.durable = self.visible;
        Ok(())
    }

    fn check_winner(&mut self) -> Result<(), Stop> {
        self.step()?;
        self.checked = true;
        if let Some(fault @ StorageFault::MissingArtifact { artifact_slot }) = self.fault
            && let Some(record) = &mut self.visible
        {
            fault.record_reach(self.tape);
            record.files &= !(1 << artifact_slot);
        }
        if self.visible != Some(self.expected) && self.plant != Plant::AcceptConflict {
            return Err(Stop::Conflict);
        }
        Ok(())
    }
}

fn schedule(tape: &Tape, plant: Plant) -> Result<(), Broke> {
    let count = tape.tiny_cap(2usize, 6, "module files");
    let expected = Record { image: 1, files: (1 << count) - 1 };
    let fault = StorageFaultSwarm::draw(tape).draw_fault(tape, StorageFaultState {
        artifacts: count, unsynced_tail_bytes: 1024, prior_generations: 1, pending_syncs: count, gc_phases: 1,
    });
    let rival = match tape.index(3, "second compiler") {
        0 => None,
        1 => Some(expected),
        _ => Some(Record { image: 2, ..expected }),
    };
    let mut disk = Disk {
        tape, plant, fault, expected, staged: 0, sealed: false, discarded: false,
        visible: None, durable: None, rival, race_at: tape.index(count + 4, "rival exclusive rename"),
        crash_at: tape.one_in(3, "power loss").then(|| tape.index(count + 5, "power loss before operation")),
        step: 0, stopped: false, failed_sync: false, replaced: false, checked: false,
    };
    let result = install(&mut disk, count);
    if disk.replaced {
        return Err(Broke::Oracle("replaced an existing revision".into()));
    }
    if disk.failed_sync && (result.is_ok() || disk.durable.is_some_and(|record| record.files != expected.files)) {
        return Err(Broke::Oracle("ignored a failed sync".into()));
    }
    if result.is_ok() && (!disk.checked || disk.visible != Some(expected)) {
        return Err(Broke::Oracle("accepted a conflicting or incomplete module".into()));
    }
    if !disk.stopped && disk.failed_sync && disk.visible.is_none() && !disk.discarded {
        return Err(Broke::Oracle("left a failed stage behind".into()));
    }
    if !disk.failed_sync && !disk.stopped && disk.visible == Some(expected) && result.is_err() {
        return Err(Broke::Oracle("refused an identical complete winner".into()));
    }
    disk.crash();
    if result.is_ok() && disk.visible != Some(expected) {
        return Err(Broke::Oracle("lost an acknowledged module at restart".into()));
    }
    if disk.visible.is_some_and(|record| record.files != expected.files) {
        return Err(Broke::Oracle("reopened a partial directory".into()));
    }
    Ok(())
}

/// The invariant: a native install never replaces a competing revision or
/// acknowledges a failed sync. Every acknowledged module reopens complete
/// and byte-identical after a restart.
#[test]
fn native_install_survives_competing_writers_failed_syncs_and_restarts() {
    check(Config::cases(2048).must_reach_points(<StorageFaultPoint as Point>::IDS), |tape| schedule(tape, Plant::None));
}

#[test]
fn the_oracle_catches_a_wrong_winner_an_ignored_sync_and_a_replacement() {
    for (plant, message) in [
        (Plant::AcceptConflict, "accepted a conflicting"),
        (Plant::IgnoreSync, "ignored a failed sync"),
        (Plant::Replace, "replaced an existing"),
    ] {
        control(Config::cases(512), Plant::None, plant, message, schedule);
    }
}
