//! What the host's memory offers, as one plain value: the process's huge-page choice
//! (`BLAZE_HUGE_PAGES`) and the three Linux settings blaze-mem used to read itself (the
//! overcommit mode, the transparent huge page setting and the 2 MiB hugetlb pool's size).
//!
//! blaze-mem sits below the effect layer, so it reads none of them: blaze-core reads them once
//! at boot (the variable from the environment it is given, the files through its `Dir`), parses
//! the TEXT with the functions here, and passes the [`HostMemory`] in
//! ([`huge::chosen_in`](crate::huge::chosen_in) at the program's start; every later
//! [`Region::reserve_huge`](crate::Region::reserve_huge) takes the choice made then). Until
//! every caller does, the old entry points ([`huge::chosen`](crate::huge::chosen)) read them
//! themselves and call the new ones.
//!
//! No `std` here: plain values and text parsers only.

/// Which pages a region that asks for huge pages is made of, as the process chose it
/// (`BLAZE_HUGE_PAGES`; huge.rs's table says what each costs).
///
/// The decision (2026-12-01): unset is the safe default and explicit `transparent` is the
/// operator's ask, two variants so neither is read as the other. Unset takes transparent huge
/// pages only where no fault compacts memory for one ([`HostMemory::transparent_offered`]),
/// base pages elsewhere, because under the kernel's default defrag a fragmented host spent 12 s
/// of a 24 s names resolve compacting. Explicit `transparent` advises huge pages wherever Linux
/// makes them, even where every fault compacts (the operator pays that knowingly), and is an
/// error where it makes none: never base pages in its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HugeChoice {
    /// Unset or empty: transparent huge pages where the host makes them without a fault
    /// compacting ([`HostMemory::transparent_offered`]), else base pages.
    Default,
    /// `transparent`: transparent huge pages wherever the host makes them
    /// ([`HostMemory::transparent_enabled`]), whatever its defrag setting; an error elsewhere.
    Transparent,
    /// `reserved`: Linux's hugetlb pool, which must have pages.
    Reserved,
    /// `off`: base pages only, to measure what huge pages save.
    Never,
}

impl HugeChoice {
    /// The choice when the variable is not set.
    pub const UNSET: HugeChoice = HugeChoice::Default;

    /// The choice the variable's `value` names, or `None` when it names none (the caller's
    /// error names the variable and the value).
    pub fn from_setting(value: &str) -> Option<HugeChoice> {
        match value {
            "" => Some(HugeChoice::Default),
            "transparent" => Some(HugeChoice::Transparent),
            "reserved" => Some(HugeChoice::Reserved),
            "off" => Some(HugeChoice::Never),
            _ => None,
        }
    }
}

/// Linux's `vm.overcommit_memory` (`/proc/sys/vm/overcommit_memory`): only to word the error
/// of a refused reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Overcommit {
    /// `0`: the kernel's heuristic; `MAP_NORESERVE` is honored.
    Heuristic,
    /// `1`: every reservation passes.
    Always,
    /// `2`: every writable reservation is charged whole to the commit limit.
    Strict,
    /// Not read: not Linux, or the file could not be read or parsed.
    Unread,
}

impl Overcommit {
    /// The mode the file's `text` holds; `None` for any other text.
    pub fn parse(text: &str) -> Option<Overcommit> {
        match text.trim() {
            "0" => Some(Overcommit::Heuristic),
            "1" => Some(Overcommit::Always),
            "2" => Some(Overcommit::Strict),
            _ => None,
        }
    }

    /// The mode as an error's text says it.
    pub fn shown(self) -> &'static str {
        match self {
            Overcommit::Heuristic => "0",
            Overcommit::Always => "1",
            Overcommit::Strict => "2",
            Overcommit::Unread => "unread",
        }
    }
}

/// Linux's transparent huge page setting (`/sys/kernel/mm/transparent_hugepage/enabled`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThpSetting {
    /// `[always]`.
    Always,
    /// `[madvise]`: huge pages where a region is advised `MADV_HUGEPAGE`, as ours are.
    Madvise,
    /// `[never]`.
    Never,
    /// No setting: not Linux, a kernel without transparent huge pages, or a file not read.
    Missing,
}

impl ThpSetting {
    /// The setting the file's `text` marks with brackets (`always [madvise] never`); `None`
    /// when it marks none of the three.
    pub fn parse(text: &str) -> Option<ThpSetting> {
        if text.contains("[never]") {
            Some(ThpSetting::Never)
        } else if text.contains("[madvise]") {
            Some(ThpSetting::Madvise)
        } else if text.contains("[always]") {
            Some(ThpSetting::Always)
        } else {
            None
        }
    }

    /// Whether Linux makes transparent huge pages for a region advised `MADV_HUGEPAGE`.
    pub fn offers(self) -> bool {
        matches!(self, ThpSetting::Always | ThpSetting::Madvise)
    }
}

/// Linux's transparent huge page defrag setting (`/sys/kernel/mm/transparent_hugepage/defrag`):
/// what a fault that wants a huge page does when no free 2 MiB block is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThpDefrag {
    /// `[always]`: every such fault reclaims and compacts memory itself, then takes base pages.
    Always,
    /// `[defer+madvise]`: a fault in a region advised `MADV_HUGEPAGE` compacts itself, others
    /// wake the kernel's threads.
    DeferMadvise,
    /// `[madvise]` (the kernel's default): a fault in an advised region compacts itself.
    Madvise,
    /// `[defer]`: no fault waits; the kernel's threads compact and khugepaged collapses later.
    Defer,
    /// `[never]`: no fault waits and nothing compacts for it.
    Never,
    /// No setting: not Linux, a kernel without transparent huge pages, or a file not read.
    Missing,
}

impl ThpDefrag {
    /// The setting the file's `text` marks with brackets (`always defer defer+madvise
    /// [madvise] never`); `None` when it marks none of the five.
    pub fn parse(text: &str) -> Option<ThpDefrag> {
        [
            ("[always]", ThpDefrag::Always),
            ("[defer+madvise]", ThpDefrag::DeferMadvise),
            ("[madvise]", ThpDefrag::Madvise),
            ("[defer]", ThpDefrag::Defer),
            ("[never]", ThpDefrag::Never),
        ]
        .into_iter()
        .find_map(|(marked, setting)| text.contains(marked).then_some(setting))
    }

    /// Whether a first touch (or `MADV_POPULATE_WRITE`) of a region advised `MADV_HUGEPAGE`
    /// never waits on the kernel compacting memory for a huge page. Under the others it does:
    /// on a host up for weeks (2026-12-01, 96 cores, 23 days up, order-9 blocks: 28 free)
    /// resolving the toolchain's names in a frame made 2 281 direct compactions, 2 279 of them
    /// failed, and its 267 populates took 12 s of a 24 s run, against 0.6 s on base pages.
    pub fn never_compacts_in_fault(self) -> bool {
        matches!(self, ThpDefrag::Defer | ThpDefrag::Never)
    }
}

/// The pages the 2 MiB hugetlb pool holds, from the text of
/// `/sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages`; `None` for other text.
pub fn parse_pool(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok()
}

/// The host's memory facts, read once at boot and passed down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostMemory {
    /// The process's huge-page choice (`BLAZE_HUGE_PAGES`).
    pub huge_pages: HugeChoice,
    /// `vm.overcommit_memory`, for the error of a refused reservation.
    pub overcommit: Overcommit,
    /// The transparent huge page setting.
    pub thp: ThpSetting,
    /// The transparent huge page defrag setting.
    pub defrag: ThpDefrag,
    /// The 2 MiB hugetlb pool's size in pages; `None` when there is none to read.
    pub huge_pool_2m: Option<u64>,
}

impl HostMemory {
    /// Whether this host makes transparent huge pages for an advised region without a commit
    /// or a first touch waiting on compaction: Linux only, the setting on, and defrag `defer`
    /// or `never`. Under the kernel's default (`madvise`) a fragmented host turns every 2 MiB
    /// committed into a compaction that mostly fails ([`ThpDefrag::never_compacts_in_fault`]).
    pub fn transparent_offered(&self) -> bool {
        self.transparent_enabled() && self.defrag.never_compacts_in_fault()
    }

    /// Whether this host makes transparent huge pages for an advised region at all, whatever a
    /// fault waits for them: Linux only, the setting `always` or `madvise`.
    pub fn transparent_enabled(&self) -> bool {
        cfg!(target_os = "linux") && self.thp.offers()
    }
}

#[cfg(test)]
mod tests {
    use super::{HostMemory, HugeChoice, Overcommit, ThpDefrag, ThpSetting};
    use crate::huge::{Pages, pages_for};

    /// The default choice is transparent huge pages only where no fault waits on compaction:
    /// under every defrag setting that makes an advised fault compact (the kernel's default
    /// `madvise` among them) it is base pages, and under `defer` and `never` huge pages (so a
    /// decision that ignored defrag fails one way or the other). Prints "test
    /// host::tests::transparent_only_where_no_fault_compacts ... ok".
    #[test]
    fn transparent_only_where_no_fault_compacts() {
        let huge = if cfg!(target_os = "linux") { Pages::Transparent } else { Pages::Base };
        for (text, defrag, pages) in [
            ("[always] defer defer+madvise madvise never", ThpDefrag::Always, Pages::Base),
            ("always defer [defer+madvise] madvise never", ThpDefrag::DeferMadvise, Pages::Base),
            ("always defer defer+madvise [madvise] never", ThpDefrag::Madvise, Pages::Base),
            ("always [defer] defer+madvise madvise never", ThpDefrag::Defer, huge),
            ("always defer defer+madvise madvise [never]", ThpDefrag::Never, huge),
        ] {
            assert_eq!(ThpDefrag::parse(text), Some(defrag), "{text}");
            let host = HostMemory {
                huge_pages: HugeChoice::UNSET,
                overcommit: Overcommit::Heuristic,
                thp: ThpSetting::Madvise,
                defrag,
                huge_pool_2m: None,
            };
            assert_eq!(pages_for(&host).expect("the default"), pages, "{host:?}");
        }
        assert_eq!(ThpDefrag::parse("always defer madvise never"), None);
    }

    /// Unset and explicit `transparent` are two choices: on the kernel's default defrag
    /// (`madvise`, every fault compacts) unset is base pages and `transparent` is huge pages
    /// on Linux, the operator's ask honored; where the host makes no transparent huge pages
    /// (`never`, or not Linux) unset is base pages and `transparent` is an error naming the
    /// variable, never base pages in its place. Prints "test
    /// host::tests::explicit_transparent_is_huge_pages_or_an_error ... ok".
    #[test]
    fn explicit_transparent_is_huge_pages_or_an_error() {
        assert_eq!(HugeChoice::from_setting(""), Some(HugeChoice::Default));
        assert_eq!(HugeChoice::from_setting("transparent"), Some(HugeChoice::Transparent));
        assert_eq!(HugeChoice::UNSET, HugeChoice::Default);
        let host = |huge_pages, thp| HostMemory {
            huge_pages,
            overcommit: Overcommit::Heuristic,
            thp,
            defrag: ThpDefrag::Madvise,
            huge_pool_2m: None,
        };
        let compacting = host(HugeChoice::Default, ThpSetting::Madvise);
        assert_eq!(pages_for(&compacting).expect("the default"), Pages::Base, "{compacting:?}");
        let asked = host(HugeChoice::Transparent, ThpSetting::Madvise);
        match cfg!(target_os = "linux") {
            true => assert_eq!(pages_for(&asked).expect("asked for"), Pages::Transparent, "{asked:?}"),
            false => assert!(pages_for(&asked).is_err(), "{asked:?}: no transparent huge pages here"),
        }
        let off = host(HugeChoice::Default, ThpSetting::Never);
        assert_eq!(pages_for(&off).expect("the default"), Pages::Base, "{off:?}");
        let refused = host(HugeChoice::Transparent, ThpSetting::Never);
        let error = pages_for(&refused).expect_err("an explicit ask the host cannot serve");
        assert!(error.to_string().contains("BLAZE_HUGE_PAGES=transparent"), "{error}");
    }

    /// `BLAZE_HUGE_PAGES=off` is base pages whatever the host offers (huge.rs's table: `off`
    /// -> [`Pages::Base`], "base pages, to measure what huge pages save"), as the old
    /// `huge::choose(Some("off"))` answered: the decision from a given [`HostMemory`] says no
    /// huge pages for [`HugeChoice::Never`] on every setting and pool, and still says huge
    /// pages are possible for the default where Linux offers them (so a decision that ignored
    /// the choice fails). Prints "test host::tests::never_is_base_pages ... ok".
    #[test]
    fn never_is_base_pages() {
        let settings = [ThpSetting::Always, ThpSetting::Madvise, ThpSetting::Never, ThpSetting::Missing];
        for thp in settings {
            for huge_pool_2m in [None, Some(0), Some(4096)] {
                let host = HostMemory {
                    huge_pages: HugeChoice::Never,
                    overcommit: Overcommit::Heuristic,
                    thp,
                    defrag: ThpDefrag::Defer,
                    huge_pool_2m,
                };
                let pages = pages_for(&host).expect("`off` is honored on every host");
                assert_eq!(pages, Pages::Base, "{host:?}");
                assert!(!pages.is_huge(), "{host:?}");
            }
        }
        let offered = HostMemory {
            huge_pages: HugeChoice::UNSET,
            overcommit: Overcommit::Heuristic,
            thp: ThpSetting::Madvise,
            defrag: ThpDefrag::Defer,
            huge_pool_2m: None,
        };
        let expected = if cfg!(target_os = "linux") { Pages::Transparent } else { Pages::Base };
        assert_eq!(pages_for(&offered).expect("the default"), expected);
        assert_eq!(HugeChoice::from_setting("off"), Some(HugeChoice::Never));
        assert_eq!(HugeChoice::from_setting("always"), None);
    }
}
