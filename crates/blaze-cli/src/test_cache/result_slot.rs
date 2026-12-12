//! A test result's storage key, shared with the command-level store inspection.

use blaze_cas::Key;
use blaze_ids::Hasher;
use blaze_run::plan::Address;
use blaze_run::result::Slot;

const RESULT_SLOT_DOMAIN: &str = "blaze test result slot 1";

/// Identical across worktrees and remote caches. Passes and failures have separate slots.
pub(crate) fn result_slot_key(address: Address, slot: Slot) -> Key {
    let mut h = Hasher::new(RESULT_SLOT_DOMAIN);
    h.update(&address.0);
    h.update(&[match slot {
        Slot::Pass => 0,
        Slot::Failure => 1,
    }]);
    Key(h.finish())
}
