//! A `let`'s written type holds its binding: `let PAT: TYPE = EXPR;` declares the pattern's
//! type TYPE (the Reference, "let statements"), so a lifetime TYPE names is the binding's
//! (rustc: MIR `AscribeUserType` on the annotation; `fn g<'a>(short: &u8) { let _x: &'a u8 =
//! short; }` is E0621). The record is blaze-lower's ([`blaze_typeck::LetRegions`]): the
//! written type's region slots that name `'static` or a lifetime of the owner, by slot.
//!
//! THE WALK: the written type (`Stmt::Let::ty`, the body's own table) beside the binding's
//! (the check's table), node by node in the region walk's order (blaze-typeck regions.rs
//! `slots`: a node's own slots, then its children's). Where both are one node of one shape,
//! the written node's own slots are the binding's positions there. A written `_` names
//! nothing and stands for the binding's whole subtree. Any other difference (a written
//! projection the check normalized) is passed over when the written part names no lifetime,
//! and refused by name ([`Form::LetWrittenUnaligned`]) when it does: never a binding held to
//! less than it says.
//!
//! THE TIE: a simple binding by value (`let x: T`) is the written type itself: each of its
//! named positions is its written region, both ways. Any other pattern (`let (a, b): T`,
//! `let _: T`, `let Some(x): T = .. else`) holds the value it binds: the value's type is a
//! subtype of the written one, each position by its variance.

use blaze_borrow::Variance;
use blaze_flow::Place;
use blaze_own::Vec;
use blaze_typeck::regions::{Region, region_arity};
use blaze_typeck::{ExprId, PNode, PTy, PTys, PatId};
use core::alloc::Allocator;

use crate::one_call::FactsArity;
use crate::{Facts, Form, Lower, MOST_POSITIONS, Refusal, TyD};

/// The type children of `node` whose slots follow its own, in the region walk's order
/// (blaze-typeck regions.rs `kids`); `false` for a body's own type (no written one is).
fn kids_of<A: Allocator>(tys: PTys<'_>, node: PNode, out: &mut Vec<PTy, A>, at: crate::Range) -> Result<bool, Refusal> {
    let malformed = |_| Refusal { form: Form::Malformed, range: at };
    out.clear();
    match node {
        PNode::Tuple(l)
        | PNode::Record(_, l)
        | PNode::Union(l)
        | PNode::Adt(_, l)
        | PNode::FnDef(_, l)
        | PNode::FnPtr(l, _)
        | PNode::Opaque(_, l)
        | PNode::Alias { args: l, .. }
        | PNode::Dynamic(l)
        | PNode::ExTrait(_, l) => out.extend_from_slice(tys.list(l).map_err(malformed)?),
        PNode::Ref(_, c) | PNode::OutRef(c) | PNode::Ptr(_, c) | PNode::Slice(c) | PNode::Array(c, _) | PNode::Pat(c, _) => out.push(c),
        PNode::ExProj { args, term, .. } => {
            out.extend_from_slice(tys.list(args).map_err(malformed)?);
            out.push(term);
        }
        PNode::Infer | PNode::Closure { .. } | PNode::Future(..) | PNode::Coroutine { .. } => return Ok(false),
        PNode::Bool
        | PNode::Char
        | PNode::Int(_)
        | PNode::Uint(_)
        | PNode::Float(_)
        | PNode::Str
        | PNode::Never
        | PNode::Param(_)
        | PNode::Error
        | PNode::ConstValue { .. }
        | PNode::ConstParam(_)
        | PNode::ExAuto(_)
        | PNode::Foreign(_) => {}
    }
    Ok(true)
}

/// Whether two nodes are one node of one shape: their kind, the item they name and (by the
/// children's count, checked by the caller) their arity.
fn same_shape(a: PNode, b: PNode) -> bool {
    if core::mem::discriminant(&a) != core::mem::discriminant(&b) {
        return false;
    }
    match (a, b) {
        (PNode::Adt(x, _), PNode::Adt(y, _)) | (PNode::FnDef(x, _), PNode::FnDef(y, _)) | (PNode::Opaque(x, _), PNode::Opaque(y, _)) => x == y,
        (PNode::ExTrait(x, _), PNode::ExTrait(y, _)) => x == y,
        (PNode::Alias { trait_: t1, name: n1, .. }, PNode::Alias { trait_: t2, name: n2, .. })
        | (PNode::ExProj { trait_: t1, name: n1, .. }, PNode::ExProj { trait_: t2, name: n2, .. }) => t1 == t2 && n1 == n2,
        _ => true,
    }
}

impl<F: Facts, A: Allocator + Copy, R: crate::one_call::CallRule> Lower<'_, '_, F, A, R> {
    /// Ties `place` (of type `ty`) to the lifetimes the `let` of pattern `pat` writes in its
    /// type `written` (the module doc): `equal`, the binding's own place, each named position
    /// its written region both ways; else the value it binds, below the written type by each
    /// position's variance. Nothing when the `let`'s type names no lifetime.
    pub(crate) fn ascribe_let(&mut self, pat: PatId, written: PTy, place: Place, ty: TyD, equal: bool, e: ExprId) -> Result<(), Refusal> {
        let Some((slots, ties)) = self.body.let_ties(pat) else { return Ok(()) };
        // The witness lowering relates nothing; the one rule's grain holds every slot.
        if !R::RELATES {
            return Ok(());
        }
        if !<R::Grain as crate::grain::Grain>::SLOTS {
            return self.refuse(Form::LetWrittenUnaligned, e);
        }
        let pi = self.info(place);
        let n = self.npos_d(ty, e)?;
        if !pi.exact || pi.len != n {
            return self.refuse(Form::LetWrittenUnaligned, e);
        }
        let facts: &F = self.facts;
        let arity = FactsArity { facts };
        let wt = self.body.types;
        let tied = |slot: u32| ties.binary_search_by_key(&slot, |&(s, _)| s).ok().and_then(|i| ties.get(i)).map(|&(_, r)| r);
        // `(position, region)` for each named slot met.
        let mut at: Vec<(u32, Region), A> = Vec::new_in(self.alloc);
        let mut stack: Vec<(PTy, PTy), A> = Vec::new_in(self.alloc);
        let (mut wslot, mut pos) = (0u32, 0u32);
        // A value read through a reference the body type does not hold as a node (`wrap`): its
        // one position is the written reference's.
        if ty.wrap.is_some() {
            let Ok(PNode::Ref(_, inner)) = wt.node(written) else { return self.refuse(Form::LetWrittenUnaligned, e) };
            if let Some(r) = tied(0) {
                at.push((0, r));
            }
            (wslot, pos) = (1, 1);
            stack.push((inner, ty.ty));
        } else {
            stack.push((written, ty.ty));
        }
        let (mut wk, mut bk): (Vec<PTy, A>, Vec<PTy, A>) = (Vec::new_in(self.alloc), Vec::new_in(self.alloc));
        let mut steps = 0u32;
        while let Some((w, b)) = stack.pop() {
            steps += 1;
            if steps > MOST_POSITIONS {
                return self.refuse(Form::Bound, e);
            }
            let Ok(nw) = wt.node(w) else { return self.refuse(Form::Malformed, e) };
            if matches!(nw, PNode::Infer) {
                pos += self.npos(b, e)?;
                continue;
            }
            let nb = self.node(b, e)?;
            if same_shape(nw, nb) && kids_of(wt, nw, &mut wk, crate::range_of(self.body, e))? && kids_of(self.tys, nb, &mut bk, crate::range_of(self.body, e))? && wk.len() == bk.len() {
                let Ok(own) = region_arity(b, nb, &arity) else { return self.refuse(Form::LetWrittenUnaligned, e) };
                for k in 0..own {
                    if let Some(r) = tied(wslot + k) {
                        at.push((pos + k, r));
                    }
                }
                wslot += own;
                pos += own;
                for (&x, &y) in wk.iter().zip(bk.iter()).rev() {
                    stack.push((x, y));
                }
                continue;
            }
            // Different parts: passed over when the written one names nothing.
            let span = self.written_slots(wt, w, &arity, e)?;
            if ties.iter().any(|&(s, _)| s >= wslot && s < wslot + span) {
                return self.refuse(Form::LetWrittenUnaligned, e);
            }
            wslot += span;
            pos += self.npos(b, e)?;
        }
        if wslot != slots || pos != n {
            return self.refuse(Form::LetWrittenUnaligned, e);
        }
        let mut vars: Vec<Variance, A> = Vec::new_in(self.alloc);
        if !equal {
            self.variances_for(ty, n, &mut vars, e)?;
        }
        let body = self.body;
        let malformed = || Refusal { form: Form::Malformed, range: crate::range_of(body, e) };
        for &(p, r) in at.iter() {
            let slot = pi.start.checked_add(p).ok_or_else(malformed)?;
            let k = usize::try_from(slot).map_err(|_| malformed())?;
            let v = if equal {
                Variance::In
            } else {
                let p = usize::try_from(p).map_err(|_| malformed())?;
                vars.get(p).copied().ok_or_else(malformed)?
            };
            let there = self.universal(r);
            // The binding's position IS the written region from here on, as a parameter's is
            // its signature's (`signature`): what is assigned to it later (`let y: &'a u8; y =
            // short;`) meets `'a` there, wherever the binding is live or not.
            let here = if equal {
                core::mem::replace(self.origs.get_mut(k).ok_or_else(malformed)?, there)
            } else {
                self.origs.get(k).copied().ok_or_else(malformed)?
            };
            self.relate_one(here, there, v);
        }
        Ok(())
    }

    /// Whether `pat` is a simple binding by value (`x`, `mut x`): its type is the `let`'s
    /// written type itself (the module doc's THE TIE).
    pub(crate) fn binds_whole(&self, pat: PatId) -> bool {
        matches!(self.body.pats.get(pat.ix()), Some(blaze_typeck::Pat::Bind { ann: blaze_typeck::BindAnn { by_ref: None, .. }, sub: None, .. }))
    }

    /// The region slots of the written type `w` (the body's table), a `_` none.
    fn written_slots(&self, wt: PTys<'_>, w: PTy, arity: &FactsArity<'_, F>, e: ExprId) -> Result<u32, Refusal> {
        let mut stack: Vec<PTy, A> = Vec::new_in(self.alloc);
        let mut kids: Vec<PTy, A> = Vec::new_in(self.alloc);
        stack.push(w);
        let (mut n, mut steps) = (0u32, 0u32);
        while let Some(t) = stack.pop() {
            steps += 1;
            if steps > MOST_POSITIONS {
                return self.refuse(Form::Bound, e);
            }
            let Ok(node) = wt.node(t) else { return self.refuse(Form::Malformed, e) };
            if matches!(node, PNode::Infer) {
                continue;
            }
            let Ok(own) = region_arity(t, node, arity) else { return self.refuse(Form::LetWrittenUnaligned, e) };
            n += own;
            if !kids_of(wt, node, &mut kids, crate::range_of(self.body, e))? {
                return self.refuse(Form::LetWrittenUnaligned, e);
            }
            stack.extend_from_slice(&kids);
        }
        Ok(n)
    }
}
