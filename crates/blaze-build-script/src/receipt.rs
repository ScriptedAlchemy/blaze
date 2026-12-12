//! Compiler-input receipts for native module identity.
//!
//! This is the sans-IO contract shared by `blaze-build-script` record schema,
//! `blaze-proc-macro` lookup and `blaze-cli`'s command sweep adapter.  A receipt records only
//! typed answers to typed compiler subjects; it never contains raw environment values, host
//! paths, timestamps, worker ids or mutable inode facts.
//!
//! Contract for the other slices:
//!
//! 1. A [`CheckoutFile`] subject is anchor-relative and canonical.  Its answer is
//!    [`Answer::Present`] with the sweep's content digest or [`Answer::Absent`].
//!    [`Answer::Refused`] records only deterministic policy/type answers such as a directory or
//!    link policy.  An operational I/O or unsettled-snapshot failure is a hard
//!    [`ReceiptError`], never a comparable answer.
//! 2. An [`IncludeData`] subject is a data include at an actual item/read cell.  It uses the
//!    same digest answer vocabulary as checkout text, but has its own subject tag so item and
//!    file domains are not conflated.
//! 3. A [`ModuleProbe`] subject names one resolver probe (`x.rs`, `x/mod.rs`, or another
//!    compiler-selected candidate).  A negative probe is [`Answer::Absent`]; a directory or
//!    unsupported physical entry is [`Answer::Refused`].
//! 4. A [`CompileEnv`] subject carries a stable unit identity and variable name.  Its answer is
//!    [`EnvAnswer::Unset`] or [`EnvAnswer::Present`] with an opaque fact.  Empty and
//!    present-empty remain distinct from unset; an unanswerable environment is an
//!    [`ReceiptError::UnknownCompileEnv`], never a recordable answer.
//! 5. A [`DependencySelection`] records the verified selected record for a nested producer or
//!    module dependency.  A [`ProducerOutput`] records the admitted output record id/digest.
//!
//! [`ReceiptSink`] is per worker.  [`SealedReceipt::merge`] combines partitions, deduplicates
//! identical rows and rejects conflicting answers for one subject.  [`encode`] and [`decode`]
//! implement the versioned line format.  [`replay`] checks a sealed receipt against an injected
//! [`CurrentInputs`] answerer and returns the private proof type [`CurrentProof`].

#![blaze::sans_io]

use core::fmt;
use core::fmt::Write as _;

use blaze_own::{AString, Alloc, String, Vec};

use crate::module_record::Digest;

/// Mandatory receipt format and coverage version.
pub const RECEIPT_FORMAT: &str = "blaze native compiler receipt 1";

/// Shipped bound for one sealed module receipt.  A complete pinned-only compile may have zero
/// checkout rows, but every observation still has to fit the same named envelope.
pub const DEFAULT_LIMITS: Limits = Limits {
    rows: 4_096,
    bytes: 4 * 1024 * 1024,
    path_bytes: 512,
    name_bytes: 128,
    unit_bytes: 256,
};

/// Named resource bounds checked while rows are collected, merged and decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub rows: usize,
    pub bytes: usize,
    pub path_bytes: usize,
    pub name_bytes: usize,
    pub unit_bytes: usize,
}

impl Limits {
    pub const fn with_rows(self, rows: usize) -> Self {
        Self { rows, ..self }
    }
}

/// Text that is either a borrowed compiler spelling or decoded storage owned by a receipt.
#[derive(Clone, Debug)]
pub struct Text<'a>(TextKind<'a>);

#[derive(Clone, Debug)]
enum TextKind<'a> {
    Borrowed(&'a str),
    Owned(AString<'a>),
}

impl<'a> Text<'a> {
    pub fn borrowed(text: &'a str) -> Self {
        Self(TextKind::Borrowed(text))
    }
    pub fn owned(text: AString<'a>) -> Self {
        Self(TextKind::Owned(text))
    }
    pub fn as_str(&self) -> &str {
        match &self.0 {
            TextKind::Borrowed(text) => text,
            TextKind::Owned(text) => text.as_str(),
        }
    }
}

impl PartialEq for Text<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for Text<'_> {}
impl PartialOrd for Text<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Text<'_> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

/// A canonical anchor-relative path.  `.` is the anchor root itself; all other forms are
/// non-empty, UTF-8, `/`-separated and contain no absolute, empty, `.` or `..` segment.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RelPath<'a>(Text<'a>);

impl<'a> RelPath<'a> {
    pub const ROOT: RelPath<'static> = RelPath(Text(TextKind::Borrowed(".")));

    pub fn new(text: &'a str, max_bytes: usize) -> Result<Self, ReceiptError<'a>> {
        if !check_path(text, max_bytes) {
            return Err(ReceiptError::NativeReceiptPathRefused { path: Text::borrowed(text) });
        }
        Ok(Self(Text::borrowed(text)))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// A replay error can retain the original spelling independently of the row borrow.
    pub fn text(&self) -> &Text<'a> {
        &self.0
    }

    pub fn owned(text: AString<'a>) -> Result<Self, ReceiptError<'a>> {
        if !check_path(text.as_str(), usize::MAX) {
            return Err(ReceiptError::NativeReceiptPathRefused { path: Text::owned(text) });
        }
        Ok(Self(Text::owned(text)))
    }
}

fn check_path(text: &str, max_bytes: usize) -> bool {
    if text == "." {
        return true;
    }
    if text.is_empty()
        || text.len() > max_bytes
        || text.contains('\\')
        || text.starts_with('/')
        || text.chars().any(char::is_control)
    {
        return false;
    }
    !text.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// Stable identity of the compilation unit an environment observation belongs to.
///
/// The caller supplies a source pin/package locator plus kind/target/feature/cfg/dependency
/// role.  It must never be a crate display name alone or a worker-local unit id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnitKey<'a>(Text<'a>);

impl<'a> UnitKey<'a> {
    pub fn new(text: &'a str, max_bytes: usize) -> Result<Self, ReceiptError<'a>> {
        if !check_unit_key(text, max_bytes) {
            return Err(ReceiptError::InvalidModuleReceipt {
                detail: "invalid stable compile unit",
            });
        }
        Ok(Self(Text::borrowed(text)))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn owned(text: AString<'a>, max_bytes: usize) -> Result<Self, ReceiptError<'a>> {
        if !check_unit_key(text.as_str(), max_bytes) {
            return Err(ReceiptError::InvalidModuleReceipt {
                detail: "invalid stable compile unit",
            });
        }
        Ok(Self(Text::owned(text)))
    }
}

fn check_unit_key(text: &str, max_bytes: usize) -> bool {
    !text.is_empty() && text.len() <= max_bytes && !text.chars().any(char::is_control)
}

/// The exact compiler subject one answer is bound to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subject<'a> {
    /// A direct checkout file read.
    CheckoutFile(RelPath<'a>),
    /// An `include!`/`include_bytes!` data read at an item/read cell.
    IncludeData { cell: Text<'a>, path: RelPath<'a> },
    /// A resolver candidate probe, including both default module candidates.
    ModuleProbe(RelPath<'a>),
    /// A compile-time environment lookup for one stable unit and variable.
    CompileEnv { unit: UnitKey<'a>, name: Text<'a> },
    /// A selected dependency/producer module identity.
    DependencySelection { unit: UnitKey<'a>, role: Text<'a> },
    /// A verified output record produced by a nested build script/producer.
    ProducerOutput { producer: UnitKey<'a> },
}

/// A content/probe answer.  Refused is not absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Present(Digest),
    Absent,
    Refused(Refusal),
}

/// Named reason for a physical/policy refusal.  The string is a stable code, never OS detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Directory,
    LinkPolicy,
    ExternalRoot,
    UnsupportedPath,
}

/// Environment answer without a raw value.  [`EnvAnswer::Present`] carries an opaque fact digest
/// (the existing caller-environment MAC or a deterministic unit/value fact).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvAnswer {
    Unset,
    Present(Digest),
}

/// The fact recorded for a subject.  Content/probe answers and environment answers keep their
/// own type; a record selection/output is always a digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fact {
    Content(Answer),
    Env(EnvAnswer),
    Record(Digest),
}

/// One typed observation.  Rows are canonicalized at seal time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    pub subject: Subject<'a>,
    pub fact: Fact,
}

impl<'a> Row<'a> {
    pub fn checkout_read(path: RelPath<'a>, digest: Digest) -> Self {
        Self { subject: Subject::CheckoutFile(path), fact: Fact::Content(Answer::Present(digest)) }
    }

    pub fn checkout_absent(path: RelPath<'a>) -> Self {
        Self { subject: Subject::CheckoutFile(path), fact: Fact::Content(Answer::Absent) }
    }

    pub fn compile_env(unit: UnitKey<'a>, name: &'a str, answer: EnvAnswer) -> Self {
        Self {
            subject: Subject::CompileEnv { unit, name: Text::borrowed(name) },
            fact: Fact::Env(answer),
        }
    }

    pub fn dependency_selection(unit: UnitKey<'a>, role: &'a str, record: Digest) -> Self {
        Self {
            subject: Subject::DependencySelection { unit, role: Text::borrowed(role) },
            fact: Fact::Record(record),
        }
    }

    pub fn producer_output(producer: UnitKey<'a>, output: Digest) -> Self {
        Self { subject: Subject::ProducerOutput { producer }, fact: Fact::Record(output) }
    }
}

/// Every typed failure this core can return.  Messages name the subject where practical.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceiptError<'a> {
    // Enum variant fields take the enum's visibility; `pub` on them is a syntax error (E0449).
    ConflictingModuleRead { subject: Subject<'a>, first: FactKind, second: FactKind },
    NativeReceiptLimit { kind: LimitKind, limit: usize },
    NativeReceiptPathRefused { path: Text<'a> },
    InvalidModuleReceipt { detail: &'static str },
    UnknownCompileEnv { unit: UnitKey<'a>, name: Text<'a> },
    ObservationFailed { path: Text<'a>, reason: &'static str },
    SnapshotUnsettled { path: Text<'a> },
    MissingProof { detail: &'static str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    Rows,
    Bytes,
    Path,
    Name,
    Unit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactKind {
    Present,
    Absent,
    Refused,
    EnvUnset,
    EnvPresent,
    Record,
}

impl Fact {
    pub fn kind(self) -> FactKind {
        match self {
            Self::Content(answer) => match answer {
                Answer::Present(_) => FactKind::Present,
                Answer::Absent => FactKind::Absent,
                Answer::Refused(_) => FactKind::Refused,
            },
            Self::Env(env) => match env {
                EnvAnswer::Unset => FactKind::EnvUnset,
                EnvAnswer::Present(_) => FactKind::EnvPresent,
            },
            Self::Record(_) => FactKind::Record,
        }
    }
}

impl<'a> fmt::Display for ReceiptError<'a> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConflictingModuleRead { subject, first, second } => {
                out.write_str("conflicting module read for ")?;
                write_subject(out, subject);
                write!(out, ": {first:?} and {second:?}")
            }
            Self::NativeReceiptLimit { kind, limit } => {
                write!(out, "native compiler receipt exceeded {kind:?} limit {limit}")
            }
            Self::NativeReceiptPathRefused { path } => {
                write!(out, "native compiler receipt path refused: {}", path.as_str())
            }
            Self::InvalidModuleReceipt { detail } => {
                write!(out, "invalid native compiler receipt: {detail}")
            }
            Self::UnknownCompileEnv { unit, name } => write!(
                out,
                "unknown compile environment for unit {} name {}",
                unit.as_str(),
                name.as_str()
            ),
            Self::ObservationFailed { path, reason } => {
                write!(out, "compiler input observation failed for {}: {reason}", path.as_str())
            }
            Self::SnapshotUnsettled { path } => {
                write!(out, "compiler input snapshot is unsettled for {}", path.as_str())
            }
            Self::MissingProof { detail } => write!(out, "missing compiler-input proof: {detail}"),
        }
    }
}

impl core::error::Error for ReceiptError<'_> {}

fn write_subject(out: &mut impl fmt::Write, subject: &Subject<'_>) {
    match subject {
        Subject::CheckoutFile(path) => {
            let _ = write!(out, "checkout {}", path.as_str());
        }
        Subject::IncludeData { cell, path } => {
            let _ = write!(out, "include-data {} {}", cell.as_str(), path.as_str());
        }
        Subject::ModuleProbe(path) => {
            let _ = write!(out, "probe {}", path.as_str());
        }
        Subject::CompileEnv { unit, name } => {
            let _ = write!(out, "env {} {}", unit.as_str(), name.as_str());
        }
        Subject::DependencySelection { unit, role } => {
            let _ = write!(out, "dependency {} {}", unit.as_str(), role.as_str());
        }
        Subject::ProducerOutput { producer } => {
            let _ = write!(out, "producer-output {}", producer.as_str());
        }
    }
}

// ---------------------------------------------------------------------------
// Sink and seal
// ---------------------------------------------------------------------------

/// One worker's observation partition.  The sink owns the rows until [`Self::seal`]; workers
/// never merge their own partitions, so a conflict is resolved once by the command core.
#[derive(Debug)]
pub struct ReceiptSink<'a> {
    rows: Vec<Row<'a>, Alloc<'a>>,
    limits: Limits,
    wire_bytes: usize,
}

impl<'a> ReceiptSink<'a> {
    pub fn new(alloc: Alloc<'a>, limits: Limits) -> Self {
        Self { rows: Vec::new_in(alloc), limits, wire_bytes: HEADER_BYTES }
    }

    pub fn with_capacity(alloc: Alloc<'a>, limits: Limits, capacity: usize) -> Self {
        Self {
            rows: Vec::with_capacity_in(capacity.min(limits.rows), alloc),
            limits,
            wire_bytes: HEADER_BYTES,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn rows(&self) -> &[Row<'a>] {
        &self.rows
    }

    /// Records one typed observation and applies the sink-local row/byte bounds.
    pub fn record(&mut self, row: Row<'a>) -> Result<(), ReceiptError<'a>> {
        validate_row(&row, self.limits)?;
        let added = wire_row_len(&row);
        if self.rows.len() >= self.limits.rows {
            return Err(ReceiptError::NativeReceiptLimit {
                kind: LimitKind::Rows,
                limit: self.limits.rows,
            });
        }
        if self.wire_bytes.saturating_add(added) > self.limits.bytes {
            return Err(ReceiptError::NativeReceiptLimit {
                kind: LimitKind::Bytes,
                limit: self.limits.bytes,
            });
        }
        self.wire_bytes += added;
        self.rows.push(row);
        Ok(())
    }

    /// Seals this partition alone.  Multiple workers should use [`SealedReceipt::merge`].
    pub fn seal(self) -> Result<SealedReceipt<'a>, ReceiptError<'a>> {
        SealedReceipt::seal_rows(self.rows, self.limits)
    }
}

/// A canonical, sorted, conflict-free receipt.  Construction is private so callers cannot
/// bypass deduplication and conflict checking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedReceipt<'a> {
    rows: Vec<Row<'a>, Alloc<'a>>,
}

impl<'a> SealedReceipt<'a> {
    pub fn rows(&self) -> &[Row<'a>] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Merges worker partitions, dedups exact rows and rejects conflicting answers.
    pub fn merge(
        parts: &[ReceiptSink<'a>],
        limits: Limits,
        alloc: Alloc<'a>,
    ) -> Result<Self, ReceiptError<'a>> {
        let mut all = Vec::new_in(alloc);
        for part in parts {
            for row in &part.rows {
                validate_row(row, limits)?;
                if all.len() >= limits.rows {
                    return Err(ReceiptError::NativeReceiptLimit {
                        kind: LimitKind::Rows,
                        limit: limits.rows,
                    });
                }
                all.push(row.clone());
            }
        }
        Self::seal_rows(all, limits)
    }

    fn seal_rows(
        mut rows: Vec<Row<'a>, Alloc<'a>>,
        limits: Limits,
    ) -> Result<Self, ReceiptError<'a>> {
        rows.sort_by(|a, b| {
            a.subject.cmp(&b.subject).then_with(|| fact_order(a.fact).cmp(&fact_order(b.fact)))
        });
        rows.dedup();
        // Sorting groups every observation of a subject. After removing exact duplicates,
        // adjacent rows with that subject necessarily disagree, even for two present digests.
        for (first, second) in rows.iter().zip(rows.iter().skip(1)) {
            if first.subject == second.subject {
                return Err(ReceiptError::ConflictingModuleRead {
                    subject: first.subject.clone(),
                    first: first.fact.kind(),
                    second: second.fact.kind(),
                });
            }
        }
        // Each caller validated its rows. A merge can still exceed the total byte limit.
        let bytes = rows.iter().fold(HEADER_BYTES, |sum, row| sum.saturating_add(wire_row_len(row)));
        if bytes > limits.bytes {
            return Err(ReceiptError::NativeReceiptLimit { kind: LimitKind::Bytes, limit: limits.bytes });
        }
        Ok(Self { rows })
    }
}

fn fact_order(fact: Fact) -> u8 {
    match fact {
        Fact::Content(Answer::Present(_)) => 0,
        Fact::Content(Answer::Absent) => 1,
        Fact::Content(Answer::Refused(_)) => 2,
        Fact::Env(EnvAnswer::Unset) => 3,
        Fact::Env(EnvAnswer::Present(_)) => 4,
        Fact::Record(_) => 5,
    }
}

pub(crate) fn validate_row<'a>(row: &Row<'a>, limits: Limits) -> Result<(), ReceiptError<'a>> {
    if !fact_matches_subject(&row.subject, row.fact) {
        return Err(ReceiptError::InvalidModuleReceipt {
            detail: "fact kind does not match subject",
        });
    }
    match &row.subject {
        Subject::CheckoutFile(path) | Subject::ModuleProbe(path) => {
            if !check_path(path.as_str(), limits.path_bytes) {
                return Err(invalid("invalid receipt path"));
            }
        }
        Subject::IncludeData { cell, path } => {
            if !check_path(path.as_str(), limits.path_bytes) {
                return Err(invalid("invalid receipt path"));
            }
            validate_token(cell.as_str(), limits.name_bytes, "item/read cell")?;
        }
        Subject::CompileEnv { unit, name } => {
            UnitKey::new(unit.as_str(), limits.unit_bytes)
                .map_err(|_| invalid("invalid stable compile unit"))?;
            validate_env_name(name.as_str(), limits.name_bytes)?;
        }
        Subject::DependencySelection { unit, role } => {
            UnitKey::new(unit.as_str(), limits.unit_bytes)
                .map_err(|_| invalid("invalid stable compile unit"))?;
            validate_token(role.as_str(), limits.name_bytes, "dependency role")?;
        }
        Subject::ProducerOutput { producer } => {
            UnitKey::new(producer.as_str(), limits.unit_bytes)
                .map_err(|_| invalid("invalid stable compile unit"))?;
        }
    }
    match row.fact {
        Fact::Content(Answer::Present(digest))
        | Fact::Env(EnvAnswer::Present(digest))
        | Fact::Record(digest) => {
            if Digest::parse(digest.text()).is_none() {
                return Err(ReceiptError::InvalidModuleReceipt { detail: "invalid digest" });
            }
        }
        _ => {}
    }
    Ok(())
}

fn fact_matches_subject(subject: &Subject<'_>, fact: Fact) -> bool {
    match subject {
        Subject::CheckoutFile(_) | Subject::ModuleProbe(_) | Subject::IncludeData { .. } => {
            matches!(fact, Fact::Content(_))
        }
        Subject::CompileEnv { .. } => matches!(fact, Fact::Env(_)),
        Subject::DependencySelection { .. } | Subject::ProducerOutput { .. } => {
            matches!(fact, Fact::Record(_))
        }
    }
}

fn validate_token<'a>(text: &str, max: usize, what: &'static str) -> Result<(), ReceiptError<'a>> {
    if text.is_empty()
        || text.len() > max
        || text.chars().any(|c| c.is_control() || c == ' ' || c == '\\')
    {
        return Err(ReceiptError::InvalidModuleReceipt { detail: what });
    }
    Ok(())
}

fn validate_env_name<'a>(name: &str, max: usize) -> Result<(), ReceiptError<'a>> {
    let mut bytes = name.bytes();
    let first = bytes.next();
    let valid = name.len() <= max
        && first.is_some_and(|b| b.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !valid {
        return Err(ReceiptError::InvalidModuleReceipt {
            detail: "invalid compile environment name",
        });
    }
    Ok(())
}

// Maximum canonical header: format, `" rows "`, 20 decimal digits, newline.
const HEADER_BYTES: usize = RECEIPT_FORMAT.len() + " rows ".len() + 20 + 1;

fn wire_row_len(row: &Row<'_>) -> usize {
    let mut n = 1;
    match &row.subject {
        Subject::CheckoutFile(path) => match row.fact {
            Fact::Content(Answer::Present(_)) => {
                n += "checkout-read ".len() + 64 + 1 + escaped_len(path.as_str())
            }
            Fact::Content(Answer::Absent) => {
                n += "checkout-absent ".len() + escaped_len(path.as_str())
            }
            Fact::Content(Answer::Refused(reason)) => {
                n += "checkout-refused ".len()
                    + escaped_len(path.as_str())
                    + 1
                    + refused_word(reason).len()
            }
            _ => n += "checkout-refused ".len() + escaped_len(path.as_str()) + 1,
        },
        Subject::ModuleProbe(path) => {
            n += "module-probe ".len() + escaped_len(path.as_str()) + 1 + fact_wire_len(row.fact)
        }
        Subject::IncludeData { cell, path } => {
            n += "include-data ".len()
                + escaped_len(cell.as_str())
                + 1
                + escaped_len(path.as_str())
                + 1
                + fact_wire_len(row.fact)
        }
        Subject::CompileEnv { unit, name } => {
            n += "compile-env ".len()
                + escaped_len(unit.as_str())
                + 1
                + escaped_len(name.as_str())
                + 1
                + fact_wire_len(row.fact)
        }
        Subject::DependencySelection { unit, role } => {
            n += "dependency-selection ".len()
                + escaped_len(unit.as_str())
                + 1
                + escaped_len(role.as_str())
                + 1
                + 64
        }
        Subject::ProducerOutput { producer } => {
            n += "producer-output ".len() + escaped_len(producer.as_str()) + 1 + 64
        }
    }
    n
}

fn fact_wire_len(fact: Fact) -> usize {
    match fact {
        Fact::Content(Answer::Present(_)) | Fact::Env(EnvAnswer::Present(_)) => {
            "present ".len() + 64
        }
        Fact::Record(_) => "record ".len() + 64,
        Fact::Content(Answer::Absent) => "absent".len(),
        Fact::Env(EnvAnswer::Unset) => "unset".len(),
        Fact::Content(Answer::Refused(reason)) => refused_word(reason).len(),
    }
}

fn escaped_len(text: &str) -> usize {
    text.bytes()
        .map(|b| match b {
            b'\\' | b' ' | b'\n' | b'\r' => 2,
            0..=31 => 4,
            _ => 1,
        })
        .sum()
}

fn write_escaped(out: &mut AString<'_>, text: &str) {
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ' ' => out.push_str("\\s"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn refused_word(reason: Refusal) -> &'static str {
    match reason {
        Refusal::Directory => "directory",
        Refusal::LinkPolicy => "link-policy",
        Refusal::ExternalRoot => "external-root",
        Refusal::UnsupportedPath => "unsupported-path",
    }
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

/// Encodes a sealed receipt as canonical UTF-8 lines.
pub fn encode<'a>(receipt: &SealedReceipt<'_>, alloc: Alloc<'a>) -> AString<'a> {
    let mut out = String::new_in(alloc);
    write_receipt(&mut out, receipt);
    out
}

pub(crate) fn write_receipt(out: &mut AString<'_>, receipt: &SealedReceipt<'_>) {
    let _ = writeln!(out, "{RECEIPT_FORMAT} rows {}", receipt.len());
    for row in receipt.rows() {
        encode_row(out, row);
    }
}

fn encode_row(out: &mut AString<'_>, row: &Row<'_>) {
    match &row.subject {
        Subject::CheckoutFile(path) => match row.fact {
            Fact::Content(Answer::Present(digest)) => {
                let _ = write!(out, "checkout-read {} ", digest.text());
                write_escaped(out, path.as_str());
                let _ = out.write_char('\n');
            }
            Fact::Content(Answer::Absent) => {
                out.push_str("checkout-absent ");
                write_escaped(out, path.as_str());
                let _ = out.write_char('\n');
            }
            Fact::Content(Answer::Refused(reason)) => {
                encode_refused_path(out, "checkout-refused", path.as_str(), reason)
            }
            _ => unreachable!("sealed checkout rows have content facts"),
        },
        Subject::ModuleProbe(path) => {
            out.push_str("module-probe ");
            write_escaped(out, path.as_str());
            out.push(' ');
            encode_fact(out, row.fact);
            let _ = out.write_char('\n');
        }
        Subject::IncludeData { cell, path } => {
            out.push_str("include-data ");
            write_escaped(out, cell.as_str());
            out.push(' ');
            write_escaped(out, path.as_str());
            out.push(' ');
            encode_fact(out, row.fact);
            let _ = out.write_char('\n');
        }
        Subject::CompileEnv { unit, name } => {
            out.push_str("compile-env ");
            write_escaped(out, unit.as_str());
            out.push(' ');
            write_escaped(out, name.as_str());
            out.push(' ');
            encode_env(out, row.fact);
            let _ = out.write_char('\n');
        }
        Subject::DependencySelection { unit, role } => {
            let Fact::Record(digest) = row.fact else {
                unreachable!("sealed dependency rows have record facts");
            };
            out.push_str("dependency-selection ");
            write_escaped(out, unit.as_str());
            out.push(' ');
            write_escaped(out, role.as_str());
            let _ = write!(out, " {}\n", digest.text());
        }
        Subject::ProducerOutput { producer } => {
            let Fact::Record(digest) = row.fact else {
                unreachable!("sealed producer rows have record facts");
            };
            out.push_str("producer-output ");
            write_escaped(out, producer.as_str());
            let _ = write!(out, " {}\n", digest.text());
        }
    }
}

fn encode_refused_path(out: &mut AString<'_>, tag: &str, path: &str, reason: Refusal) {
    out.push_str(tag);
    out.push(' ');
    write_escaped(out, path);
    out.push(' ');
    out.push_str(refused_word(reason));
    out.push('\n');
}

fn encode_fact(out: &mut AString<'_>, fact: Fact) {
    match fact {
        Fact::Content(answer) => match answer {
            Answer::Present(digest) => {
                let _ = write!(out, "present {}", digest.text());
            }
            Answer::Absent => out.push_str("absent"),
            Answer::Refused(reason) => out.push_str(refused_word(reason)),
        },
        Fact::Env(env) => encode_env(out, Fact::Env(env)),
        Fact::Record(digest) => {
            let _ = write!(out, "record {}", digest.text());
        }
    }
}

fn encode_env(out: &mut AString<'_>, fact: Fact) {
    match fact {
        Fact::Env(EnvAnswer::Unset) => out.push_str("unset"),
        Fact::Env(EnvAnswer::Present(digest)) => {
            let _ = write!(out, "present {}", digest.text());
        }
        _ => unreachable!("encode_env is called only for environment facts"),
    }
}

/// Decodes and strictly validates a receipt text.  The returned receipt is canonical and
/// conflict-free; duplicate rows are rejected on the wire even when identical.
pub fn decode<'a>(
    text: &str,
    limits: Limits,
    alloc: Alloc<'a>,
) -> Result<SealedReceipt<'a>, ReceiptError<'a>> {
    if text.len() > limits.bytes {
        return Err(ReceiptError::NativeReceiptLimit { kind: LimitKind::Bytes, limit: limits.bytes });
    }
    let mut lines = text.split('\n');
    let header =
        lines.next().ok_or(ReceiptError::InvalidModuleReceipt { detail: "missing header" })?;
    let count_text = header
        .strip_prefix(RECEIPT_FORMAT)
        .and_then(|rest| rest.strip_prefix(" rows "))
        .ok_or(ReceiptError::InvalidModuleReceipt { detail: "bad header" })?;
    let expected_count: usize = count_text
        .parse()
        .map_err(|_| ReceiptError::InvalidModuleReceipt { detail: "bad row count" })?;
    if expected_count > limits.rows {
        return Err(ReceiptError::NativeReceiptLimit { kind: LimitKind::Rows, limit: limits.rows });
    }
    let mut rows: Vec<Row<'a>, Alloc<'a>> =
        Vec::with_capacity_in(expected_count.min(limits.rows), alloc);
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if rows.len() >= expected_count || rows.len() >= limits.rows {
            return Err(ReceiptError::InvalidModuleReceipt { detail: "more rows than header" });
        }
        let row = parse_row(line, limits, alloc)?;
        validate_row(&row, limits)?;
        rows.push(row);
    }
    if rows.len() != expected_count {
        return Err(ReceiptError::InvalidModuleReceipt { detail: "row count mismatch" });
    }
    let sealed = SealedReceipt::seal_rows(rows, limits)?;
    let canonical = encode(&sealed, alloc);
    if canonical.as_str() != text {
        return Err(ReceiptError::InvalidModuleReceipt { detail: "receipt is not canonical" });
    }
    Ok(sealed)
}

fn parse_row<'a>(
    line: &str,
    limits: Limits,
    alloc: Alloc<'a>,
) -> Result<Row<'a>, ReceiptError<'a>> {
    if line.is_empty() || line.starts_with(' ') || line.ends_with(' ') || line.contains("  ") {
        return Err(invalid("malformed row spacing"));
    }
    let (tag, rest) = line.split_once(' ').ok_or(invalid("missing row tag"))?;
    match tag {
        "checkout-read" => {
            let (digest, path) = rest.split_once(' ').ok_or(invalid("checkout-read fields"))?;
            let digest = Digest::parse(digest).ok_or(invalid("bad digest"))?;
            let path = RelPath::owned(decode_text(path, limits.path_bytes, alloc)?)?;
            Ok(Row {
                subject: Subject::CheckoutFile(path),
                fact: Fact::Content(Answer::Present(digest)),
            })
        }
        "checkout-absent" => {
            let path = RelPath::owned(decode_text(rest, limits.path_bytes, alloc)?)?;
            Ok(Row { subject: Subject::CheckoutFile(path), fact: Fact::Content(Answer::Absent) })
        }
        "checkout-refused" => {
            let (path, reason) = rest.rsplit_once(' ').ok_or(invalid("checkout-refused fields"))?;
            let path = RelPath::owned(decode_text(path, limits.path_bytes, alloc)?)?;
            Ok(Row {
                subject: Subject::CheckoutFile(path),
                fact: Fact::Content(Answer::Refused(parse_refusal(reason)?)),
            })
        }
        "module-probe" => {
            let (path_wire, answer_wire) =
                rest.split_once(' ').ok_or(invalid("module-probe fields"))?;
            let path = RelPath::owned(decode_text(path_wire, limits.path_bytes, alloc)?)?;
            Ok(Row { subject: Subject::ModuleProbe(path), fact: parse_content_fact(answer_wire)? })
        }
        "include-data" => {
            let mut parts = rest.splitn(3, ' ');
            let cell_wire = parts.next().ok_or(invalid("include-data cell"))?;
            let path_wire = parts.next().ok_or(invalid("include-data path"))?;
            let answer_wire = parts.next().ok_or(invalid("include-data answer"))?;
            let cell = Text::owned(decode_text(cell_wire, limits.name_bytes, alloc)?);
            let path = RelPath::owned(decode_text(path_wire, limits.path_bytes, alloc)?)?;
            Ok(Row {
                subject: Subject::IncludeData { cell, path },
                fact: parse_content_fact(answer_wire)?,
            })
        }
        "compile-env" => {
            let mut parts = rest.splitn(3, ' ');
            let unit_wire = parts.next().ok_or(invalid("compile-env unit"))?;
            let name_wire = parts.next().ok_or(invalid("compile-env name"))?;
            let answer_wire = parts.next().ok_or(invalid("compile-env answer"))?;
            let unit = UnitKey::owned(
                decode_text(unit_wire, limits.unit_bytes, alloc)?,
                limits.unit_bytes,
            )?;
            let name = Text::owned(decode_text(name_wire, limits.name_bytes, alloc)?);
            Ok(Row {
                subject: Subject::CompileEnv { unit, name },
                fact: Fact::Env(parse_env_answer(answer_wire)?),
            })
        }
        "dependency-selection" => {
            let mut parts = rest.splitn(3, ' ');
            let unit_wire = parts.next().ok_or(invalid("dependency unit"))?;
            let role_wire = parts.next().ok_or(invalid("dependency role"))?;
            let digest_wire = parts.next().ok_or(invalid("dependency digest"))?;
            let unit = UnitKey::owned(
                decode_text(unit_wire, limits.unit_bytes, alloc)?,
                limits.unit_bytes,
            )?;
            let role = Text::owned(decode_text(role_wire, limits.name_bytes, alloc)?);
            let digest = Digest::parse(digest_wire).ok_or(invalid("bad dependency digest"))?;
            Ok(Row {
                subject: Subject::DependencySelection { unit, role },
                fact: Fact::Record(digest),
            })
        }
        "producer-output" => {
            let (unit_wire, digest_wire) =
                rest.split_once(' ').ok_or(invalid("producer-output fields"))?;
            let unit = UnitKey::owned(
                decode_text(unit_wire, limits.unit_bytes, alloc)?,
                limits.unit_bytes,
            )?;
            let digest = Digest::parse(digest_wire).ok_or(invalid("bad producer digest"))?;
            Ok(Row {
                subject: Subject::ProducerOutput { producer: unit },
                fact: Fact::Record(digest),
            })
        }
        _ => Err(invalid("unknown receipt tag")),
    }
}

fn invalid<'a>(detail: &'static str) -> ReceiptError<'a> {
    ReceiptError::InvalidModuleReceipt { detail }
}

fn decode_text<'a>(
    wire: &str,
    max: usize,
    alloc: Alloc<'a>,
) -> Result<AString<'a>, ReceiptError<'a>> {
    if wire.contains(' ') {
        return Err(invalid("unescaped space in receipt field"));
    }
    let mut out = String::with_capacity_in(wire.len(), alloc);
    let bytes = wire.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b != b'\\' {
            let char_len = utf8_char_len(b);
            let end = i
                .checked_add(char_len)
                .filter(|end| *end <= bytes.len())
                .ok_or(invalid("truncated UTF-8"))?;
            let text =
                core::str::from_utf8(&bytes[i..end]).map_err(|_| invalid("invalid UTF-8"))?;
            out.push_str(text);
            i = end;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            return Err(invalid("dangling escape"));
        }
        match bytes[i] {
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b's' => {
                out.push(' ');
                i += 1;
            }
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            b'x' => {
                if i + 2 >= bytes.len() {
                    return Err(invalid("short hex escape"));
                }
                let high = hex_value(bytes[i + 1])?;
                let low = hex_value(bytes[i + 2])?;
                let value = (high << 4) | low;
                out.push(value as char);
                i += 3;
            }
            _ => return Err(invalid("unknown escape")),
        }
        if out.len() > max {
            return Err(ReceiptError::NativeReceiptLimit { kind: LimitKind::Path, limit: max });
        }
    }
    if out.len() > max {
        return Err(ReceiptError::NativeReceiptLimit { kind: LimitKind::Path, limit: max });
    }
    Ok(out)
}

fn utf8_char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

fn hex_value<'a>(b: u8) -> Result<u8, ReceiptError<'a>> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(invalid("bad hex escape")),
    }
}

fn parse_refusal<'a>(word: &str) -> Result<Refusal, ReceiptError<'a>> {
    Ok(match word {
        "directory" => Refusal::Directory,
        "link-policy" => Refusal::LinkPolicy,
        "external-root" => Refusal::ExternalRoot,
        "unsupported-path" => Refusal::UnsupportedPath,
        "unreadable" | "unsettled-snapshot" => {
            return Err(invalid("operational refusal is not a receipt fact"));
        }
        _ => return Err(invalid("unknown refusal")),
    })
}

fn parse_content_fact<'a>(wire: &str) -> Result<Fact, ReceiptError<'a>> {
    if let Some(digest) = wire.strip_prefix("present ") {
        Ok(Fact::Content(Answer::Present(
            Digest::parse(digest).ok_or(invalid("bad answer digest"))?,
        )))
    } else if wire == "absent" {
        Ok(Fact::Content(Answer::Absent))
    } else {
        Ok(Fact::Content(Answer::Refused(parse_refusal(wire)?)))
    }
}

fn parse_env_answer<'a>(wire: &str) -> Result<EnvAnswer, ReceiptError<'a>> {
    if let Some(digest) = wire.strip_prefix("present ") {
        Ok(EnvAnswer::Present(Digest::parse(digest).ok_or(invalid("bad env digest"))?))
    } else if wire == "unset" {
        Ok(EnvAnswer::Unset)
    } else {
        Err(invalid("bad env answer"))
    }
}

// ---------------------------------------------------------------------------
// Replay and verify-once proof
// ---------------------------------------------------------------------------

/// The current command-input answerer.  The CLI implements this over its settled sweep and
/// environment facts; tests supply an in-memory view.  The core never calls IO itself.
pub trait CurrentInputs {
    /// Answers a content/probe subject from the current settled view.
    fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>>;

    /// Answers an environment subject without exposing the raw value to receipts.
    fn env<'a>(&self, unit: UnitKey<'a>, name: Text<'a>) -> Result<EnvAnswer, ReceiptError<'a>>;

    /// Answers a verified selection/output fact.  Unresolved records are a typed error, not a miss.
    fn record<'a>(&self, subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>>;
}

/// A changed subject with the receipt's expected fact and the current fact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputChanged<'a> {
    pub subject: Subject<'a>,
    pub expected: Fact,
    pub current: Fact,
}

/// The result of checking a receipt against current inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replay<'a> {
    /// Every observed subject agrees with the current command view.
    Holds(CurrentProof),
    /// One or more subjects changed; the first stable subject is named.
    Miss(InputChanged<'a>),
}

/// A verify-once proof that a receipt was replayed against the command view.  Its constructor
/// is private to [`replay`]; later lookup/publication code must take this value rather than
/// checking the same inputs a second time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentProof {
    receipt_digest: Digest,
    rows: usize,
    _private: (),
}

impl CurrentProof {
    pub fn receipt_digest(&self) -> Digest {
        self.receipt_digest
    }

    pub fn rows(&self) -> usize {
        self.rows
    }
}

/// Replays every row in `receipt` against `current`.  The first mismatch is returned as
/// [`Replay::Miss`]; an unanswerable current-input fact is a hard [`ReceiptError`].
pub fn replay<'a>(
    receipt: &SealedReceipt<'a>,
    current: &impl CurrentInputs,
    alloc: Alloc<'a>,
) -> Result<Replay<'a>, ReceiptError<'a>> {
    for row in receipt.rows() {
        let current_fact = match row.fact {
            Fact::Content(_) => Fact::Content(current.content(&row.subject)?),
            Fact::Env(_) => {
                let Subject::CompileEnv { unit, name } = &row.subject else {
                    return Err(ReceiptError::InvalidModuleReceipt {
                        detail: "environment fact on non-env subject",
                    });
                };
                Fact::Env(current.env(unit.clone(), name.clone())?)
            }
            Fact::Record(_) => Fact::Record(current.record(&row.subject)?),
        };
        if current_fact != row.fact {
            return Ok(Replay::Miss(InputChanged {
                subject: row.subject.clone(),
                expected: row.fact,
                current: current_fact,
            }));
        }
    }
    let canonical = encode(receipt, alloc);
    let digest =
        Digest::from_content(blaze_ids::ContentId::of(RECEIPT_ID_DOMAIN, canonical.as_bytes()));
    Ok(Replay::Holds(CurrentProof { receipt_digest: digest, rows: receipt.len(), _private: () }))
}

const RECEIPT_ID_DOMAIN: &str = "blaze native compiler receipt identity 1";

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(byte: u8) -> Digest {
        let mut hex = [b'0'; 64];
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for i in 0..32 {
            let value = if i == 0 { byte } else { 0 };
            hex[i * 2] = HEX[(value >> 4) as usize];
            hex[i * 2 + 1] = HEX[(value & 15) as usize];
        }
        Digest::parse(core::str::from_utf8(&hex).unwrap()).unwrap()
    }

    fn path(text: &str) -> RelPath<'_> {
        RelPath::new(text, DEFAULT_LIMITS.path_bytes).unwrap()
    }

    fn unit(text: &str) -> UnitKey<'_> {
        UnitKey::new(text, DEFAULT_LIMITS.unit_bytes).unwrap()
    }

    #[test]
    fn seal_dedups_identical_rows_and_rejects_conflict() {
        let alloc = blaze_own::testing::heap().alloc();
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        let row = Row::checkout_read(path("src/lib.rs"), digest(1));
        sink.record(row.clone()).unwrap();
        sink.record(row).unwrap();
        let receipt = sink.seal().unwrap();
        assert_eq!(receipt.len(), 1);

        let mut a = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        let mut b = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        a.record(Row::checkout_absent(path("x.rs"))).unwrap();
        b.record(Row::checkout_absent(path("x.rs"))).unwrap();
        let merged = SealedReceipt::merge(&[a, b], DEFAULT_LIMITS, alloc).unwrap();
        assert_eq!(merged.len(), 1);

        let mut conflict = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        conflict.record(Row::checkout_absent(path("x.rs"))).unwrap();
        conflict.record(Row::checkout_read(path("x.rs"), digest(2))).unwrap();
        assert!(matches!(conflict.seal(), Err(ReceiptError::ConflictingModuleRead { .. })));

        let mut changed = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        for byte in [1, 2, 1] {
            changed.record(Row::checkout_read(path("x.rs"), digest(byte))).unwrap();
        }
        assert!(matches!(changed.seal(), Err(ReceiptError::ConflictingModuleRead { .. })));
    }

    #[test]
    fn bounds_overflow_is_named() {
        let alloc = blaze_own::testing::heap().alloc();
        let limits = DEFAULT_LIMITS.with_rows(1);
        let mut sink = ReceiptSink::new(alloc, limits);
        sink.record(Row::checkout_read(path("a.rs"), digest(1))).unwrap();
        let err = sink.record(Row::checkout_read(path("b.rs"), digest(2))).unwrap_err();
        assert!(matches!(
            err,
            ReceiptError::NativeReceiptLimit { kind: LimitKind::Rows, limit: 1 }
        ));

        let byte_limits =
            Limits { rows: 10, bytes: 20, path_bytes: 512, name_bytes: 128, unit_bytes: 256 };
        let mut sink = ReceiptSink::new(alloc, byte_limits);
        let err = sink
            .record(Row::checkout_read(path("abcdefghijklmnopqrstuvwxyz.rs"), digest(1)))
            .unwrap_err();
        assert!(matches!(err, ReceiptError::NativeReceiptLimit { kind: LimitKind::Bytes, .. }));
    }

    #[test]
    fn codec_round_trips_and_rejects_malformed_rows() {
        let alloc = blaze_own::testing::heap().alloc();
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        sink.record(Row::checkout_read(path("src/a b.rs"), digest(1))).unwrap();
        sink.record(Row::checkout_absent(path("missing.rs"))).unwrap();
        sink.record(Row::compile_env(
            unit("pkg:1.0:lib:target"),
            "EMPTY_VAR",
            EnvAnswer::Present(digest(2)),
        ))
        .unwrap();
        sink.record(Row::compile_env(unit("pkg:1.0:lib:target"), "UNSET_VAR", EnvAnswer::Unset))
            .unwrap();
        let receipt = sink.seal().unwrap();
        let text = encode(&receipt, alloc);
        let decoded = decode(text.as_str(), DEFAULT_LIMITS, alloc).unwrap();
        assert_eq!(decoded, receipt);

        for bad in [
            "blaze native compiler receipt 1 rows 0\nunknown-tag x\n",
            "blaze native compiler receipt 1 rows 1\ncheckout-read zzz src/a.rs\n",
            "blaze native compiler receipt 1 rows 1\ncheckout-read aaa /abs.rs\n",
            "blaze native compiler receipt 1 rows 2\ncheckout-absent a.rs\ncheckout-absent a.rs\n",
            "blaze native compiler receipt 1 rows 1\ncompile-env u BAD-NAME unset\n",
            "blaze native compiler receipt 1 rows 1\ncompile-env u VAR unknown\n",
        ] {
            assert!(decode(bad, DEFAULT_LIMITS, alloc).is_err(), "accepted {bad:?}");
        }

        let unknown_env =
            "blaze native compiler receipt 1 rows 1\ncompile-env stable-unit VAR unknown\n";
        let error = decode(unknown_env, DEFAULT_LIMITS, alloc).unwrap_err();
        assert!(matches!(error, ReceiptError::InvalidModuleReceipt { .. }));

        for operational in ["unreadable", "unsettled-snapshot"] {
            let wire =
                format!("blaze native compiler receipt 1 rows 1\nmodule-probe dir {operational}\n");
            assert!(
                matches!(
                    decode(&wire, DEFAULT_LIMITS, alloc).unwrap_err(),
                    ReceiptError::InvalidModuleReceipt { .. }
                ),
                "accepted {operational}"
            );
        }
    }

    struct View<'a> {
        files: &'a [(&'a str, Answer)],
        envs: &'a [(&'a str, EnvAnswer)],
    }

    impl CurrentInputs for View<'_> {
        fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
            let path = match subject {
                Subject::CheckoutFile(p) | Subject::ModuleProbe(p) => p.as_str(),
                Subject::IncludeData { path, .. } => path.as_str(),
                _ => return Ok(Answer::Absent),
            };
            Ok(self
                .files
                .iter()
                .find(|(name, _)| *name == path)
                .map(|(_, answer)| *answer)
                .unwrap_or(Answer::Absent))
        }
        fn env<'a>(
            &self,
            _unit: UnitKey<'a>,
            name: Text<'a>,
        ) -> Result<EnvAnswer, ReceiptError<'a>> {
            Ok(self
                .envs
                .iter()
                .find(|(n, _)| *n == name.as_str())
                .map(|(_, answer)| *answer)
                .unwrap_or(EnvAnswer::Unset))
        }
        fn record<'a>(&self, _subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
            Ok(digest(9))
        }
    }

    struct MissingEnvInputs;

    impl CurrentInputs for MissingEnvInputs {
        fn content<'a>(&self, _subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
            Ok(Answer::Absent)
        }

        fn env<'a>(
            &self,
            unit: UnitKey<'a>,
            name: Text<'a>,
        ) -> Result<EnvAnswer, ReceiptError<'a>> {
            Err(ReceiptError::UnknownCompileEnv { unit, name })
        }

        fn record<'a>(&self, _subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
            Ok(digest(9))
        }
    }

    #[test]
    fn replay_holds_and_reports_miss() {
        let alloc = blaze_own::testing::heap().alloc();
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        sink.record(Row::checkout_read(path("a.rs"), digest(1))).unwrap();
        let receipt = sink.seal().unwrap();
        let original = [("a.rs", Answer::Present(digest(1)))];
        let same = View { files: &original, envs: &[] };
        assert!(matches!(replay(&receipt, &same, alloc).unwrap(), Replay::Holds(_)));
        let updated = [("a.rs", Answer::Present(digest(2)))];
        let changed = View { files: &updated, envs: &[] };
        assert!(matches!(replay(&receipt, &changed, alloc).unwrap(), Replay::Miss(_)));
    }

    #[test]
    fn absent_and_refused_are_distinct_and_empty_env_is_present() {
        let alloc = blaze_own::testing::heap().alloc();
        let empty_env_fact = Digest::from_content(blaze_ids::ContentId::of(
            "blaze receipt test empty env fact 1",
            b"",
        ));
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        sink.record(Row::checkout_absent(path("a.rs"))).unwrap();
        sink.record(Row {
            subject: Subject::ModuleProbe(path("dir")),
            fact: Fact::Content(Answer::Refused(Refusal::Directory)),
        })
        .unwrap();
        sink.record(Row::compile_env(unit("u"), "EMPTY", EnvAnswer::Present(empty_env_fact)))
            .unwrap();
        let receipt = sink.seal().unwrap();
        let envs = [("EMPTY", EnvAnswer::Present(empty_env_fact))];
        let view = View {
            files: &[("a.rs", Answer::Absent), ("dir", Answer::Refused(Refusal::Directory))],
            envs: &envs,
        };
        assert!(matches!(replay(&receipt, &view, alloc).unwrap(), Replay::Holds(_)));

        let empty_unset_view = View { files: &[], envs: &[("EMPTY", EnvAnswer::Unset)] };
        let env_only = {
            let mut s = ReceiptSink::new(alloc, DEFAULT_LIMITS);
            s.record(Row::compile_env(unit("u"), "EMPTY", EnvAnswer::Present(empty_env_fact)))
                .unwrap();
            s.seal().unwrap()
        };
        assert!(matches!(replay(&env_only, &empty_unset_view, alloc).unwrap(), Replay::Miss(_)));
    }

    #[test]
    fn unanswerable_env_is_a_hard_replay_error() {
        let alloc = blaze_own::testing::heap().alloc();
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        sink.record(Row::compile_env(unit("u"), "VAR", EnvAnswer::Unset)).unwrap();
        let receipt = sink.seal().unwrap();

        let error = replay(&receipt, &MissingEnvInputs, alloc).unwrap_err();
        assert!(matches!(error, ReceiptError::UnknownCompileEnv { .. }));
    }

    #[test]
    fn operational_io_error_is_a_hard_replay_error() {
        let alloc = blaze_own::testing::heap().alloc();
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        sink.record(Row::checkout_read(path("a.rs"), digest(1))).unwrap();
        let receipt = sink.seal().unwrap();

        let error = replay(&receipt, &IoErrorInputs, alloc).unwrap_err();
        assert!(matches!(error, ReceiptError::ObservationFailed { .. }));
    }

    #[test]
    fn policy_refusal_round_trips_and_replays_holds() {
        let alloc = blaze_own::testing::heap().alloc();
        let mut sink = ReceiptSink::new(alloc, DEFAULT_LIMITS);
        sink.record(Row {
            subject: Subject::ModuleProbe(path("link.rs")),
            fact: Fact::Content(Answer::Refused(Refusal::LinkPolicy)),
        })
        .unwrap();
        let receipt = sink.seal().unwrap();
        let wire = encode(&receipt, alloc);
        let decoded = decode(wire.as_str(), DEFAULT_LIMITS, alloc).unwrap();
        assert_eq!(decoded, receipt);

        let view = View { files: &[("link.rs", Answer::Refused(Refusal::LinkPolicy))], envs: &[] };
        assert!(matches!(replay(&decoded, &view, alloc).unwrap(), Replay::Holds(_)));
    }

    struct IoErrorInputs;

    impl CurrentInputs for IoErrorInputs {
        fn content<'a>(&self, subject: &Subject<'a>) -> Result<Answer, ReceiptError<'a>> {
            match subject {
                Subject::CheckoutFile(path) | Subject::ModuleProbe(path) => {
                    Err(ReceiptError::ObservationFailed {
                        path: path.text().clone(),
                        reason: "test io failure",
                    })
                }
                _ => Ok(Answer::Absent),
            }
        }

        fn env<'a>(&self, unit: UnitKey<'a>, name: Text<'a>) -> Result<EnvAnswer, ReceiptError<'a>> {
            Err(ReceiptError::UnknownCompileEnv { unit, name })
        }

        fn record<'a>(&self, _subject: &Subject<'a>) -> Result<Digest, ReceiptError<'a>> {
            Ok(digest(9))
        }
    }
}
