//! The one span table: physical paths and explicit static stage sites share its fixed
//! reservation and accounting. Physical rows are inclusive: a parent's sums hold its children.
//!
//! A path deeper than [`SPAN_DEPTH`] folds into its ancestor's `deeper` row; paths past
//! [`SPAN_PATH_ROWS`] enter `other`. The separate [`SPAN_STAGE_ROWS`] reservation within
//! [`SPAN_ROWS`] keeps named stages independent of path saturation. Rejected stage observations
//! are counted in [`StageLoss`], with a deterministic representative site. Hash collisions
//! are resolved by content equality, never by pointer identity.

use core::{alloc::Allocator, cmp::Ordering};

use blaze_int::Int;
use blaze_hash::fnv::{FNV64_OFFSET, Fnv1a64};
use blaze_own::Vec;

use super::{Brief, TelemetryError};

/// The most names a physical path keeps.
pub const SPAN_DEPTH: usize = 4;

/// The total rows a worker reserves, only from `Spans`.
pub const SPAN_ROWS: usize = 128;

/// Static stage sites reserved within [`SPAN_ROWS`], independent of physical paths.
pub const SPAN_STAGE_ROWS: usize = 8;

/// Physical paths reserved within [`SPAN_ROWS`].
pub const SPAN_PATH_ROWS: usize = SPAN_ROWS - SPAN_STAGE_ROWS;

/// A static diagnostic stage, identified by the contents of its namespace and name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SpanSite {
    pub namespace: &'static str,
    pub name: &'static str,
}

impl SpanSite {
    fn id(&self) -> u64 {
        Fnv1a64::new().bytes(b"span/stage\0").str(self.namespace).byte(0xff).str(self.name).get()
    }
}

/// A physical execution path or a static stage; a stage never changes task ancestry.
#[derive(Clone, Copy, Debug)]
pub enum SpanKey {
    Path(SpanPath),
    Stage(SpanSite),
}

impl SpanKey {
    /// Domain-separated table identity. Sampler identities remain [`SpanPath::id`].
    pub fn id(&self) -> u64 {
        match self {
            SpanKey::Path(path) => Fnv1a64::new().bytes(b"span/path\0").u64_le(path.id()).get(),
            SpanKey::Stage(site) => site.id(),
        }
    }

    pub fn same(&self, other: &SpanKey) -> bool {
        match (self, other) {
            (SpanKey::Path(a), SpanKey::Path(b)) => a.same(b),
            (SpanKey::Stage(a), SpanKey::Stage(b)) => a == b,
            _ => false,
        }
    }

    /// Physical paths first, then stage sites by namespace and name.
    pub fn order(&self, other: &SpanKey) -> Ordering {
        match (self, other) {
            (SpanKey::Path(a), SpanKey::Path(b)) => a.order(b),
            (SpanKey::Stage(a), SpanKey::Stage(b)) => a.cmp(b),
            (SpanKey::Path(_), SpanKey::Stage(_)) => Ordering::Less,
            (SpanKey::Stage(_), SpanKey::Path(_)) => Ordering::Greater,
        }
    }

    pub fn path(&self) -> Option<&SpanPath> {
        match self {
            SpanKey::Path(path) => Some(path),
            SpanKey::Stage(_) => None,
        }
    }

    pub fn site(&self) -> Option<&SpanSite> {
        match self {
            SpanKey::Path(_) => None,
            SpanKey::Stage(site) => Some(site),
        }
    }
}

/// Rejected stage observations and the least rejected site by namespace/name contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageLoss {
    pub count: u64,
    pub first: Option<SpanSite>,
}

impl StageLoss {
    pub const ZERO: StageLoss = StageLoss { count: 0, first: None };

    pub fn take(&mut self, site: SpanSite, count: u64) {
        if count == 0 {
            return;
        }
        self.count = self.count.saturating_add(count);
        self.first = Some(self.first.map_or(site, |first| first.min(site)));
    }

    pub fn join(&mut self, other: &StageLoss) {
        self.count = self.count.saturating_add(other.count);
        if let Some(site) = other.first {
            self.first = Some(self.first.map_or(site, |first| first.min(site)));
        }
    }
}

/// A span's name path from the run's root.
#[derive(Clone, Copy, Debug)]
pub struct SpanPath {
    names: [&'static str; SPAN_DEPTH],
    depth: u8,
    deeper: bool,
    hash: u64,
}

impl SpanPath {
    /// The run's root: no name.
    pub const ROOT: SpanPath = SpanPath { names: [""; SPAN_DEPTH], depth: 0, deeper: false, hash: FNV64_OFFSET };

    /// The path of a span `name` opened under `self`.
    #[inline]
    pub fn child(&self, name: &'static str) -> SpanPath {
        let mut path = *self;
        if usize::from(self.depth) < SPAN_DEPTH {
            path.names[usize::from(self.depth)] = name;
            path.depth += 1;
            path.hash = Fnv1a64::from_state(self.hash).str(name).byte(0xff).get();
        } else if !self.deeper {
            path.deeper = true;
            path.hash = Fnv1a64::from_state(self.hash).byte(0xfe).get();
        }
        path
    }

    pub fn names(&self) -> &[&'static str] {
        &self.names[..usize::from(self.depth)]
    }

    /// Whether spans deeper than [`SPAN_DEPTH`] were folded into this path.
    pub fn deeper(&self) -> bool {
        self.deeper
    }

    pub fn depth(&self) -> usize {
        usize::from(self.depth)
    }

    /// The physical sampler identity: its hash (equal paths, equal ids).
    pub fn id(&self) -> u64 {
        self.hash
    }

    /// The top-level name, `""` for the root.
    pub fn top(&self) -> &'static str {
        self.names[0]
    }

    /// The order rows are printed and encoded in: by names, then shallower first.
    pub fn order(&self, other: &SpanPath) -> Ordering {
        self.names().cmp(other.names()).then(self.deeper.cmp(&other.deeper))
    }

    /// `f` on this path and each of its ancestors but the root, deepest first: the rows a use
    /// under this path is charged to (rows are inclusive).
    pub fn each_up(&self, mut f: impl FnMut(&SpanPath)) {
        if self.depth == 0 {
            return;
        }
        f(self);
        let mut up = [SpanPath::ROOT; SPAN_DEPTH];
        let mut path = SpanPath::ROOT;
        for (at, name) in self.names().iter().enumerate() {
            path = path.child(name);
            up[at] = path;
        }
        // The path itself is `up[depth - 1]` unless it is marked `deeper`: then that is its
        // first ancestor.
        let own = usize::from(self.depth) - usize::from(!self.deeper);
        for ancestor in up[..own].iter().rev() {
            f(ancestor);
        }
    }

    pub fn same(&self, other: &SpanPath) -> bool {
        self.hash == other.hash && self.depth == other.depth && self.deeper == other.deeper && self.names() == other.names()
    }
}

/// An open span: what its close hands back, held by the context that opened it.
#[derive(Clone, Copy, Debug)]
pub struct Open {
    pub(super) worker: u32,
    pub(super) key: SpanKey,
    pub(super) wall_ns: u64,
    pub(super) at: Brief,
}

impl Open {
    pub fn key(&self) -> &SpanKey {
        &self.key
    }
}

/// One physical path's or static stage's row.
#[derive(Clone, Copy, Debug)]
pub struct SpanRow {
    pub key: SpanKey,
    pub count: u64,
    pub wall_ns: u64,
    pub wall_most: u64,
    pub sum: Brief,
    pub most: Brief,
}

impl SpanRow {
    pub const fn empty(key: SpanKey) -> SpanRow {
        SpanRow { key, count: 0, wall_ns: 0, wall_most: 0, sum: Brief::ZERO, most: Brief::ZERO }
    }

    #[inline]
    pub fn take(&mut self, wall_ns: u64, used: &Brief) {
        self.count += 1;
        self.wall_ns = self.wall_ns.wrapping_add(wall_ns);
        if wall_ns > self.wall_most {
            self.wall_most = wall_ns;
        }
        self.sum.plus(used);
        self.most.most(used);
    }

    pub fn join(&mut self, other: &SpanRow) {
        self.count = self.count.wrapping_add(other.count);
        self.wall_ns = self.wall_ns.wrapping_add(other.wall_ns);
        if other.wall_most > self.wall_most {
            self.wall_most = other.wall_most;
        }
        self.sum.plus(&other.sum);
        self.most.most(&other.most);
    }
}

/// A worker's table.
pub struct Spans<A: Allocator + Copy> {
    /// [`SPAN_ROWS`] slots (none below `Spans`).
    rows: Vec<Option<SpanRow>, A>,
    other: SpanRow,
    stage_loss: StageLoss,
}

impl<A: Allocator + Copy> Spans<A> {
    pub(super) fn new(keeps: bool, alloc: A) -> Result<Spans<A>, TelemetryError> {
        let slots = if keeps { SPAN_ROWS } else { 0 };
        let mut rows = Vec::try_with_capacity_in(slots, alloc)
            .map_err(|_| TelemetryError::Reserve { what: "the span table", bytes: slots * size_of::<Option<SpanRow>>() })?;
        for _ in 0..slots {
            rows.push(None);
        }
        Ok(Spans { rows, other: SpanRow::empty(SpanKey::Path(SpanPath::ROOT)), stage_loss: StageLoss::ZERO })
    }

    /// Admit a stage before opening its token. A full stage reservation names the lost site.
    pub(super) fn admit_stage(&mut self, site: SpanSite) -> bool {
        self.row_of(&SpanKey::Stage(site), |_| {})
    }

    /// A stage could not acquire a shared open slot.
    pub(super) fn lose_stage(&mut self, site: SpanSite) {
        self.stage_loss.take(site, 1);
    }

    /// A span of `key` closed: one more close, its wall time and what it used.
    #[inline]
    pub(super) fn close(&mut self, key: &SpanKey, wall_ns: u64, used: Brief) {
        self.row_of(key, |row| row.take(wall_ns, &used));
    }

    /// A task that ran under `path` on this worker, not inside its opener's stretch (the
    /// module doc of [`super`], "Spans across tasks"): what it used, added to the row's sum
    /// with no close and no wall time.
    #[inline]
    pub(super) fn charge(&mut self, path: &SpanPath, used: Brief) {
        self.row_of(&SpanKey::Path(*path), |row| row.sum.plus(&used));
    }

    /// `f` on `key`'s row, made if new; false on path overflow or named stage loss.
    #[inline]
    fn row_of(&mut self, key: &SpanKey, f: impl FnOnce(&mut SpanRow)) -> bool {
        if self.rows.is_empty() {
            return false;
        }
        let (offset, slots) = match key {
            SpanKey::Path(_) => (0, SPAN_PATH_ROWS),
            SpanKey::Stage(_) => (SPAN_PATH_ROWS, SPAN_STAGE_ROWS),
        };
        let mut at = key.id().truncate_to::<usize>() % slots;
        for _ in 0..slots {
            match &mut self.rows[offset + at] {
                Some(row) if row.key.same(key) => {
                    f(row);
                    return true;
                }
                Some(_) => at = (at + 1) % slots,
                None => {
                    let mut row = SpanRow::empty(*key);
                    f(&mut row);
                    self.rows[offset + at] = Some(row);
                    return true;
                }
            }
        }
        match key {
            SpanKey::Path(_) => f(&mut self.other),
            SpanKey::Stage(site) => self.stage_loss.take(*site, 1),
        }
        false
    }

    /// The rows held, in slot order.
    pub fn rows(&self) -> impl Iterator<Item = &SpanRow> {
        self.rows.iter().filter_map(Option::as_ref)
    }

    /// The paths met past the table's rows.
    pub fn other(&self) -> &SpanRow {
        &self.other
    }

    pub fn stage_loss(&self) -> &StageLoss {
        &self.stage_loss
    }
}
