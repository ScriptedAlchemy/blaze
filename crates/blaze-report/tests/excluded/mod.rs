//! The root manifest's `[workspace]` `exclude` list, which the ratchets over crates/ skip: an
//! excluded directory (harness's own workspace, the macOS apps the fork leaves out) is not built
//! here. `blaze_script::ratchet::Members` is the scripts' reader of the same list; these tests
//! read it themselves to keep blaze-report's dependencies (and the locks) as they are.

use std::{fs, path::Path};

/// Each excluded path from the root (`crates/harness`), as written in `crates/../Cargo.toml`.
pub fn excluded(crates: &Path) -> Vec<String> {
    let manifest = fs::read_to_string(crates.parent().expect("the root").join("Cargo.toml")).expect("the root Cargo.toml");
    let (_, rest) = manifest.split_once("\nexclude = [").expect("the root Cargo.toml has a `[workspace]` `exclude = [` list");
    let (list, _) = rest.split_once("\n]").expect("the `exclude` list ends with `]` on a line of its own");
    list.lines().filter_map(|line| line.trim().strip_prefix('"')?.split('"').next()).map(str::to_owned).collect()
}
