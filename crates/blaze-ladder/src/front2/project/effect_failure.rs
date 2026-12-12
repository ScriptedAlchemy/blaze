//! Keep the reason a callee was unavailable until the solver picks a witness.

use core::fmt::{self, Write as _};
use blaze_body::Span;
use blaze_effects::{Cause, EFFECT_BITS, EffectSet, Step, Summary, Unseen, Witness};
use blaze_hash::cap::Map;
use blaze_own::{AString, Alloc};
use blaze_typeck::{DiagCode, Range};
use super::{BodyError, CheckFail, EffectInst, EffectLowerError, Why};

pub(super) enum EffectBodyFailure {
    NoTarget,
    Source(BodyError),
    Spelling(Why),
    Check(CheckFail),
    Diagnostic(DiagCode, Range),
    Closure(u32),
    Ir(EffectLowerError),
    Verify(blaze_body::VerifyError),
}

impl EffectBodyFailure {
    /// All effects remain possible. The span belongs to the callee in the chain.
    pub(super) fn summary<'a>(&self, alloc: Alloc<'a>) -> Summary<'a, EffectInst> {
        let at = match self {
            Self::Diagnostic(_, range) => Span { lo: range.start, hi: range.end },
            Self::Ir(EffectLowerError::Lower(err)) => Span { lo: err.range.start, hi: err.range.end },
            _ => Span::default(),
        };
        let witness = Witness { at, cause: Cause::Unseen(Unseen::NoBody) };
        Summary {
            row: EffectSet::HOST_ALL,
            witness: [Some(witness); EFFECT_BITS],
            via: blaze_own::Vec::new_in(alloc),
            hops: blaze_own::Vec::new_in(alloc),
        }
    }
}

impl fmt::Display for EffectBodyFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTarget => f.write_str("no lowering target for callee owner"),
            Self::Source(err) => write!(f, "source lowering failed ({err})"),
            Self::Spelling(err) => write!(f, "name lookup failed ({err:?})"),
            Self::Check(err) => write!(f, "type checking failed ({err})"),
            Self::Diagnostic(code, at) => write!(f, "type error {code:?} at {}..{}", at.start, at.end),
            Self::Closure(ord) => write!(f, "closure ordinal {ord} out of range"),
            Self::Ir(EffectLowerError::TypeTable(err)) => write!(f, "unreadable type table ({err})"),
            Self::Ir(EffectLowerError::Frame(err)) => write!(f, "effect scratch frame unavailable ({err:?})"),
            Self::Ir(EffectLowerError::Lower(err)) => write!(
                f, "effect lowering refused {:?} at {:?} ({}..{})", err.construct, err.at, err.range.start, err.range.end
            ),
            Self::Verify(err) => write!(f, "effect IR verification failed ({err:?})"),
        }
    }
}

pub(super) fn describe(failures: &Map<EffectInst, EffectBodyFailure>, chain: &[Step<EffectInst>], message: &mut AString<'_>) {
    if let Some(last) = chain.last()
        && matches!(last.witness.cause, Cause::Unseen(Unseen::NoBody))
        && let Some(reason) = failures.get(&last.body.unspecialized())
    {
        let _ = write!(message, " ({reason})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blaze_body_lower::{At, Construct, LowerError};
    use blaze_typeck::{ExprId, ItemKey, List};
    use crate::guarded::Covariant;

    #[test]
    fn only_the_missing_callee_in_the_chain_explains_the_violation() {
        let alloc = blaze_own::testing::heap().alloc();
        let inst = EffectInst::item_with_args(ItemKey(17), Some(List { start: 1, len: 2 }));
        let failure = EffectBodyFailure::Ir(EffectLowerError::Lower(LowerError {
            at: At::Expr(ExprId(3)),
            construct: Construct::OverloadedDeref,
            range: Range { start: 7, end: 15 },
        }));
        let summary = failure.summary(alloc);
        assert_eq!(summary.row, EffectSet::HOST_ALL);
        let witness = summary.witness[0].expect("unavailable body has a witness for each effect");
        assert_eq!(witness.at, Span { lo: 7, hi: 15 });
        let mut failures = Covariant::new(Map::new(), alloc);
        with alloc = alloc { failures.insert(inst.unspecialized(), failure); }
        let mut message = AString::new_in(alloc);
        describe(&failures, &[Step { body: EffectInst::item(ItemKey(18)), witness }], &mut message);
        let foreign = Witness { at: witness.at, cause: Cause::Unseen(Unseen::Foreign) };
        describe(&failures, &[Step { body: inst, witness: foreign }], &mut message);
        assert!(message.is_empty());
        describe(&failures, &[Step { body: inst, witness }], &mut message);
        let message = message.as_str();
        assert!(message.contains("OverloadedDeref") && message.contains("7..15"), "{message}");
    }
}
