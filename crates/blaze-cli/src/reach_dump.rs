//! `blaze export --reach-dump <file>`: every reachability walk the export runs appends its rows
//! to `<file>` as JSON lines, one per row, so two exports of one program can be compared row by
//! row (harness/distv2.py: solo against each distributed worker, and a cold release build against
//! the warm one after it). Asked only by the option (rule 75); without it nothing is written or
//! computed.
//!
//! A row: `walk` (which walk: `solo`, `placement`, `grant`, `tail`, `release`), `row` (its index
//! in that walk), `kind` (`instance`, `static`, `thread_local`), `tabled` (the item, 16 bytes),
//! `symbol` (32 bytes), `name` (the instance name's bytes), `declarer` (the row that first reached
//! it, -1 for a root), `how` (`waiting`, `making`, `found`, `made`, `unkeyed`), `recipe` (the
//! instance key today's inputs give, body_ids.rs `Scratch::key_for`; null when it has none),
//! `content` (the content key of the entry the row stands on; null when it has none) and `shown`
//! (the item for a person, front2 item_shown.rs; null when the walk's maker made no program).
//! One recipe under two contents across two files is two values under one key (rule 21).

use blaze_ladder::body_ids::{BodyIds, How, RowKind, Scratch, Stepped, Walk};
use blaze_ladder::code_records::Builder;
use blaze_ladder::run::make_one::RecordsProgram;
use blaze_own::{AString, Alloc};
use blaze_text::Writes;

/// The file `--reach-dump` names; each [`ReachDump::walk`] appends one walk's rows to it.
#[derive(Clone, Copy)]
pub(crate) struct ReachDump<'p> {
    path: &'p str,
}

/// The dump could not be appended: its file and the system's answer (rule 19).
pub(crate) struct ReachDumpError {
    path: AString<'static>,
    why: blaze_dist_local::sys::IoError,
}

impl ReachDumpError {
    pub(crate) fn into_text(self, alloc: Alloc<'static>) -> AString<'static> {
        let errno = self.why.errno();
        blaze_text::text_in(alloc, |out| {
            out.str("--reach-dump: cannot append to ").str(self.path.as_str())
                .str(": ").str(errno.what()).str(" (").str(errno.name()).byte(b')')
        })
    }
}

impl<'p> ReachDump<'p> {
    pub(crate) fn new(path: &'p str) -> ReachDump<'p> {
        ReachDump { path }
    }

    /// Appends every row of `walk` under the label `label`. `program`: the maker's program, which
    /// names each row's item; `ids` and `builder`: what recomputes each row's recipe.
    pub(crate) fn walk(
        &self,
        label: &str,
        walk: &Walk<'_>,
        ids: &dyn BodyIds,
        builder: &Builder,
        program: Option<&RecordsProgram<'_>>,
        alloc: Alloc<'static>,
    ) -> Result<(), ReachDumpError> {
        let mut out = AString::new_in(alloc);
        let mut scratch = Scratch::new_in(alloc);
        for row in 0..walk.len() {
            let kind = match walk.kind(row) {
                RowKind::Instance => "instance",
                RowKind::Static => "static",
                RowKind::ThreadLocal => "thread_local",
            };
            let (how, content) = match walk.how(row) {
                How::Waiting => ("waiting", None),
                How::Making => ("making", None),
                How::Done(Stepped::Found(key)) => ("found", Some(key)),
                How::Done(Stepped::Made(key)) => ("made", Some(key)),
                How::Done(Stepped::Unkeyed(_)) => ("unkeyed", None),
            };
            out.str("{\"walk\":\"");
            blaze_text::escape::json(label, &mut out);
            out.str("\",\"row\":").int(row).str(",\"kind\":\"").str(kind)
                .str("\",\"tabled\":\"").hex_bytes(&walk.tabled(row).0.to_be_bytes())
                .str("\",\"symbol\":\"").hex_bytes(&walk.symbol(row).0)
                .str("\",\"name\":\"").hex_bytes(walk.name(row)).str("\",\"declarer\":");
            match walk.declarer(row) {
                Some(at) => out.int(at),
                None => out.str("-1"),
            };
            out.str(",\"how\":\"").str(how).str("\",");
            match scratch.key_for(walk, row, ids, builder) {
                Some(recipe) => out.str("\"recipe\":\"").hex_bytes(&recipe.0.0).str("\","),
                None => out.str("\"recipe\":null,"),
            };
            match content {
                Some(key) => out.str("\"content\":\"").hex_bytes(&key.0.0).str("\","),
                None => out.str("\"content\":null,"),
            };
            match program {
                Some(program) => {
                    let shown = program.item_shown(walk.tabled(row)).boxed();
                    out.push_str("\"shown\":\"");
                    blaze_text::escape::json(&shown, &mut out);
                    out.push_str("\"}\n");
                }
                None => out.push_str("\"shown\":null}\n"),
            }
        }
        blaze_dist_local::sys::append_file(self.path, out.as_bytes())
            .map_err(|why| ReachDumpError { path: AString::from_str_in(self.path, alloc), why })
    }
}

#[cfg(test)]
mod tests {
    use blaze_emit::{Isa, Os};
    use blaze_ids::Hasher;
    use blaze_ids::producer::{CodeBuilder, Producers};
    use blaze_ladder::body_ids::{BodyId, BodyIds, Read, Walk};
    use blaze_ladder::code_records::{Builder, Settings, TierName};
    use blaze_ladder::run::make_one::MOST_WALKED;
    use blaze_ladder::run::{OverflowChecks, Panic, RunError};
    use blaze_ladder::symbols::encode_instance;
    use blaze_typeck::{ItemKey, List, PortableTys};

    use super::ReachDump;

    const READS: [Read; 1] = [Read { fact: [3; 32], digest: [4; 32] }];

    struct EveryItem;

    impl BodyIds for EveryItem {
        fn body_check(&self, item: ItemKey) -> Option<BodyId<'_>> {
            Some(BodyId { key: Hasher::new("reach dump test body").part(&item.0.to_le_bytes()[..]).finish(), reads: &READS })
        }

        fn today(&self, fact: &[u8; 32]) -> Option<[u8; 32]> {
            (*fact == READS[0].fact).then_some(READS[0].digest)
        }

        fn crate_fact(&self, _item: ItemKey) -> Option<Read> {
            Some(Read { fact: [8; 32], digest: [9; 32] })
        }
    }

    fn builder() -> Builder {
        Builder {
            isa: Isa { arch: blaze_emit::Arch::Arm64, os: Os::Linux, lse: true },
            tier: TierName::Reference,
            settings: Settings::baseline(OverflowChecks::Off, Panic::Unwind),
            toolchain: blaze_toolchain::PINNED,
            producer: Producers::for_tests(b"reach dump").get::<CodeBuilder>(),
            edition: edition::PackageEdition::of_manifest("2021").expect("2021 edition"),
        }
    }

    /// Each walk appends one JSON line per row, after what the file held (the harness reads the
    /// fields distv2/evidence.py `reach_diff` compares); a root is declared by no row.
    #[test]
    fn each_walk_appends_its_rows_as_json_lines() {
        let alloc = blaze_own::testing::heap().alloc();
        let dir = blaze_core::temp::TempDir::for_test("blaze-reach-dump-");
        let path = dir.join("reach.jsonl");
        let path = path.to_str().expect("a UTF-8 reach dump path");
        let dump = ReachDump::new(path);
        let ground = PortableTys::new_in(alloc);
        let b = builder();
        for (label, item) in [("solo", ItemKey(0x11 << 64 | 1)), ("tail", ItemKey(0x11 << 64 | 2))] {
            let mut name = blaze_own::Vec::new_in(alloc);
            encode_instance(item, List::EMPTY, ground.view(), alloc, &mut name).expect("an instance name");
            let mut walk = Walk::new_in(alloc);
            walk.root::<RunError>((item, &name), MOST_WALKED).expect("a root");
            if let Err(error) = dump.walk(label, &walk, &EveryItem, &b, None, alloc) {
                panic!("{}", error.into_text(alloc));
            }
        }
        let bytes = blaze_dist_local::sys::read_file(path, alloc).unwrap_or_else(|error| panic!("read {path}: {error}"));
        let text = core::str::from_utf8(&bytes).expect("the reach dump is UTF-8");
        let mut lines = text.lines();
        let solo = lines.next().expect("a line for the solo walk");
        let tail = lines.next().expect("a line for the tail walk");
        assert!(lines.next().is_none(), "one line per row of each walk: {text}");
        assert!(solo.starts_with("{\"walk\":\"solo\",\"row\":0,\"kind\":\"instance\",\"tabled\":\"0000000000000011"), "{solo}");
        assert!(tail.starts_with("{\"walk\":\"tail\""), "{tail}");
        for line in [solo, tail] {
            assert!(
                line.contains("\"declarer\":-1,\"how\":\"waiting\",\"recipe\":\"") && line.ends_with("\"content\":null,\"shown\":null}"),
                "{line}"
            );
        }
    }
}
