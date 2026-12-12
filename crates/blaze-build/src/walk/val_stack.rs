//! The value stack's one push/pop seam (docs: port27/tempo-run/UNWIND.md, 3.5, piece P5): beside
//! each waiting value, `val_tys` keeps what the walk OWNS of it that needs drop ([`Owns`]) and
//! the scopes open at its push ([`Row`]), so a call that may unwind while an operand waits can
//! drop that operand on its cleanup path, and an exit that leaves it (`return`, `?`, `break`,
//! `continue` from a later operand: walk/unwind_ladder.rs `drop_scope`) drops it on its way out.
//!
//! The rule, from the Reference, "Destructors" (temporaries): "Temporaries are also created to
//! hold the result of operands to an expression while the other operands are evaluated. The
//! temporaries are associated to the scope of the expression with that operand. Since the
//! temporaries are moved from once the expression is evaluated, dropping them has no effect
//! unless one of the operands to an expression breaks out of the expression, returns, or panics."
//! Its example: in `(PrintOnDrop("first operand"), PrintOnDrop("second operand"), loop { break; })`
//! "the first two operands are dropped in reverse order", so the waiting operands drop top of the
//! stack first.
//!
//! What is [`Owns::Whole`]`(g)`: an operand the walk holds in a place of its own, by value, whose type `g`
//! needs drop: the caller's copy of an aggregate argument (`Task::ArgCopy`: every argument of a
//! call, method call, closure call or overloaded operator, and an assignment's right side read
//! late). A value moved into a call is popped with the call's arguments before the call is made,
//! so it is never both waiting and passed. What is [`Owns::Nothing`]: a scalar (no type that needs drop is
//! held as one: `Repr` holds those as aggregates), a reference, an unsized place (only ever
//! borrowed), a place of a binding or a static (owned by its binding's scope, which `drop_from`
//! drops), a temporary held by its statement's scope (`hold_temp`: dropped by that scope).
//!
//! An aggregate literal being built ([`Owns::Parts`]): its place waits under each part's
//! expression, and is owned part by part. `S { a: String::new(), b: f() }`: while `f()` runs,
//! `a` is stored and `b` not yet; dropping the whole literal would drop `b`'s uninitialized
//! bytes, dropping nothing would skip `a`'s destructor. So each part stored that needs drop is
//! recorded (`Task::InitAt`: [`Walk::stored_part`]) and a cleanup drops exactly those, the last
//! stored first: the Reference, "Destructors" (temporaries), whose rule is MIR's too: an
//! aggregate's operands are temporaries until the aggregate is made, dropped in reverse order of
//! creation when a later operand panics. Once every part is stored (`Task::LitBuilt`:
//! [`Walk::literal_built`]) the literal is one value, owned whole ([`Owns::Whole`] of its type
//! when that needs drop: its own `Drop` impl runs from then on). Literals nest (a part may be a
//! literal itself), and the inner one is built while the outer waits, so the recorded parts are
//! one LIFO list, `lit_parts`, each literal's from its `from` up to the next literal's.
//!
//! What is refused ([`BuildError::NoCleanup`] when a call that may unwind meets it): an owned
//! waiting value whose type has no layout row, and one not held in memory (drop glue takes its
//! address).

use core::alloc::Allocator;

use blaze_typeck::PTy;

use super::{Repr, V, Walk, malformed};
use crate::BuildError;

/// One row of `Walk::val_tys`, beside its value: what the walk owns of it, and the scopes open
/// when it was pushed (`scope_marks.len()`, `temp_marks.len()`). An exit that leaves the
/// value drops it after every entry of a scope opened since (a `let` of a block in a later
/// operand) and before every entry of a scope open then ([`Walk::exit_steps`]): the operand's
/// temporary scope is the innermost one open at its push.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Row {
    pub(super) owns: Owns,
    depth: usize,
    temp_depth: usize,
}

/// What the walk owns of a value waiting on the stack, in its [`Row`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Owns {
    /// Nothing that needs drop (see the module's list).
    Nothing,
    /// The whole value, of this ground type, which needs drop.
    Whole(PTy),
    /// An aggregate literal being built: its parts stored so far that need drop are
    /// `Walk::lit_parts[from..]`, up to the next literal's `from` above it.
    Parts { from: u32 },
}

/// The refusal for an owned waiting value whose type the walk has no layout row of.
const NOT_GROUNDED: BuildError = BuildError::NoCleanup {
    what: "an owned operand waits on the value stack and its type has no layout row, so an exit or unwind path leaving it cannot drop it exactly",
};

impl<A: Allocator + Copy> Walk<'_, '_, '_, '_, A> {
    /// Pushes `v`; `ty` is `Some(g)` only for a value the walk owns whose ground type `g` needs
    /// drop, else `None`.
    pub(super) fn push_val(&mut self, v: V, ty: Option<PTy>) {
        self.push_owned(v, ty.map_or(Owns::Nothing, Owns::Whole));
    }

    /// Pushes the place of an aggregate literal about to be built: owned part by part
    /// ([`Owns::Parts`]), none stored yet.
    pub(super) fn push_literal(&mut self, at: (blaze_lir::Value, i32)) {
        let from = self.lit_parts.0.len() as u32;
        self.push_owned(V::Place(at.0, at.1), Owns::Parts { from });
    }

    fn push_owned(&mut self, v: V, owns: Owns) {
        with alloc = self.cap_alloc {
            let (depth, temp_depth) = (self.scope_marks.0.len(), self.temp_marks.0.len());
            self.vals.0.push(v);
            self.val_tys.0.push(Row { owns, depth, temp_depth });
        }
        self.note_push();
        debug_assert_eq!(self.vals.0.len(), self.val_tys.0.len(), "the value stack and its types out of step");
    }

    /// Pops the top value and what is owned of it. An empty stack gives `V::None`: the callers
    /// that pop unchecked are the ones that discard what they pop (as they discarded
    /// `Vec::pop`'s `None`); a pop whose value is used goes through `Walk::pop`, which refuses
    /// an empty stack by name first.
    pub(super) fn pop_val(&mut self) -> V {
        let len = self.vals.0.len().saturating_sub(1);
        self.forget_parts(len);
        self.val_tys.0.pop();
        let v = self.vals.0.pop().unwrap_or(V::None);
        self.note_stack(self.vals.0.len(), None);
        debug_assert_eq!(self.vals.0.len(), self.val_tys.0.len(), "the value stack and its types out of step");
        v
    }

    /// Drops the values from `len` on (a call's arguments, taken).
    pub(super) fn truncate_vals(&mut self, len: usize) {
        self.forget_parts(len);
        self.vals.0.truncate(len);
        self.val_tys.0.truncate(len);
        self.note_stack(self.vals.0.len(), None);
        debug_assert_eq!(self.vals.0.len(), self.val_tys.0.len(), "the value stack and its types out of step");
    }

    /// Removes the value at `at` (a callee pointer under its arguments), what is owned of it
    /// with it: a literal's recorded parts leave `lit_parts`, and the literals above it start
    /// that many rows lower.
    pub(super) fn remove_val(&mut self, at: usize) -> V {
        if let Some(&Row { owns: Owns::Parts { from }, .. }) = self.val_tys.0.get(at) {
            let end = self.parts_end(at);
            let len = self.lit_parts.0.len();
            self.lit_parts.0.copy_within(end..len, from as usize);
            let gone = (end - from as usize) as u32;
            self.lit_parts.0.truncate(len - gone as usize);
            for row in self.val_tys.0[at + 1..].iter_mut() {
                if let Owns::Parts { from } = &mut row.owns {
                    *from -= gone;
                }
            }
        }
        self.val_tys.0.remove_shift(at);
        let v = self.vals.0.remove_shift(at);
        self.note_stack(self.vals.0.len(), Some(at));
        debug_assert_eq!(self.vals.0.len(), self.val_tys.0.len(), "the value stack and its types out of step");
        v
    }

    /// The recorded parts of the values from `len` on leave with them: `lit_parts` is cut back
    /// to the lowest of their literals' `from`.
    fn forget_parts(&mut self, len: usize) {
        if len < self.val_tys.0.len() {
            let from = self.parts_from(len);
            self.lit_parts.0.truncate(from);
        }
    }

    /// Where the parts of the literal at stack row `i` end in `lit_parts`: the next literal's
    /// `from` above it, else the list's end.
    fn parts_end(&self, i: usize) -> usize {
        self.parts_from(i + 1)
    }

    /// Where the recorded parts of the literals at stack rows `top..` start in `lit_parts`: the
    /// lowest of their `from`, else the list's end (rows below `top` own all of it).
    fn parts_from(&self, top: usize) -> usize {
        self.val_tys.0
            .get(top..)
            .and_then(|rows| {
                rows.iter().find_map(|row| match row.owns {
                    Owns::Parts { from } => Some(from as usize),
                    _ => None,
                })
            })
            .unwrap_or(self.lit_parts.0.len())
    }

    /// `Task::InitAt` stored a part held as `repr` at `off` into the literal on top: owned by
    /// the literal from now on when its type needs drop.
    pub(super) fn stored_part(&mut self, off: u32, repr: Repr) -> Result<(), BuildError> {
        let Repr::Agg(l) = repr else { return Ok(()) };
        if !self.layouts.0[l as usize].needs_drop {
            return Ok(());
        }
        let Some(Row { owns: Owns::Parts { .. }, .. }) = self.val_tys.0.last() else {
            return Err(malformed("a part stored into a place that is not an aggregate literal being built"));
        };
        let g = self.layouts.0[l as usize].ty;
        with alloc = self.cap_alloc {
            self.lit_parts.0.push((off, g));
        }
        Ok(())
    }

    /// `Task::LitBuilt`: every part of the literal on top (laid out as row `l`) is stored, so
    /// it is one value, owned whole when its type needs drop; its recorded parts go.
    pub(super) fn literal_built(&mut self, l: u32) -> Result<(), BuildError> {
        let Some(&Row { owns: Owns::Parts { from }, .. }) = self.val_tys.0.last() else {
            return Err(malformed("an aggregate literal finished whose place is not on top of the value stack"));
        };
        self.lit_parts.0.truncate(from as usize);
        let layout = &self.layouts.0[l as usize];
        let whole = if layout.needs_drop { Owns::Whole(layout.ty) } else { Owns::Nothing };
        if let Some(top) = self.val_tys.0.last_mut() {
            top.owns = whole;
        }
        Ok(())
    }

    /// The type row of the caller's copy of an argument held as `repr`: its ground type when it
    /// needs drop (the copy is the walk's own until the call takes it), else `None`.
    pub(super) fn owned_arg(&self, repr: Repr) -> Option<PTy> {
        match repr {
            Repr::Agg(l) if self.layouts.0[l as usize].needs_drop => Some(self.layouts.0[l as usize].ty),
            _ => None,
        }
    }

    /// Whether any operand waiting at a value-stack row below `top` must be dropped by an exit
    /// or an unwind that leaves it ([`Walk::row_owes`], every row asked, so each refusal is
    /// made).
    pub(super) fn waiting_owned(&self, top: usize) -> Result<bool, BuildError> {
        let mut any = false;
        for row in (0..top).rev() {
            any |= self.row_owes(row)?;
        }
        Ok(any)
    }

    /// Drops every waiting row below `floor` in top-to-bottom order. This is the coarse
    /// waiting-first partition used only by the shared suffix bridge after the planner has
    /// proved no push-time scope boundary interleaves those rows with the frame's scope chain.
    pub(super) fn drop_waiting_rows(&mut self, floor: usize) -> Result<(), BuildError> {
        for row in (0..floor).rev() {
            self.drop_row(row)?;
        }
        Ok(())
    }

    /// Whether the operand waiting at value-stack row `row` must be dropped by an exit or an
    /// unwind that leaves it: an owned whole value whose type needs drop, or a literal with a
    /// part stored that does. Refuses by name an owned value whose type has no layout row, and
    /// one that is not held in memory (drop glue takes its address).
    pub(super) fn row_owes(&self, row: usize) -> Result<bool, BuildError> {
        let owes = match self.val_tys.0[row].owns {
            Owns::Nothing => false,
            Owns::Whole(g) => {
                let Some(l) = self.find_layout(g) else { return Err(NOT_GROUNDED) };
                self.layouts.0[l as usize].needs_drop
            }
            Owns::Parts { from } => (from as usize) < self.parts_end(row),
        };
        if owes && !matches!(self.vals.0[row], V::Place(..)) {
            return Err(BuildError::NoCleanup {
                what: "an owned operand whose type needs drop waits on the value stack not as a place, so its drop glue has no address to take",
            });
        }
        Ok(owes)
    }

    /// Where the operand waiting at value-stack row `row` sits among the entries of
    /// `scope_pats` (walk/unwind_ladder.rs `exit_steps`): the first entry made in a scope opened
    /// after its push. An exit drops the entries from here on before it, the ones below after.
    pub(super) fn row_start(&self, row: usize) -> usize {
        let Row { depth, temp_depth, .. } = self.val_tys.0[row];
        self.scopes_start(depth, temp_depth)
    }

    /// Drops what the walk owns of the operand waiting at value-stack row `row`, for an exit or
    /// an unwind that leaves it: an owned whole value by its drop glue; of a literal being
    /// built, each part stored that needs drop, the last stored first (the Reference's tuple
    /// example: earlier operands drop in reverse order). [`Walk::row_owes`] has refused every
    /// other form. The row stays on the stack: the code after an exit is the walk's still.
    pub(super) fn drop_row(&mut self, row: usize) -> Result<(), BuildError> {
        match self.val_tys.0[row].owns {
            Owns::Nothing => Ok(()),
            Owns::Whole(g) => {
                let Some(l) = self.find_layout(g) else { return Err(NOT_GROUNDED) };
                if !self.layouts.0[l as usize].needs_drop {
                    return Ok(());
                }
                let V::Place(p, off) = self.vals.0[row] else {
                    return Err(BuildError::NoCleanup { what: "an owned operand whose type needs drop waits on the value stack not as a place" });
                };
                self.drop_at(g, (p, off))
            }
            Owns::Parts { from } => {
                let parts = from as usize..self.parts_end(row);
                if parts.is_empty() {
                    return Ok(());
                }
                let V::Place(p, base) = self.vals.0[row] else {
                    return Err(BuildError::NoCleanup { what: "an aggregate literal being built waits on the value stack not as a place" });
                };
                for k in parts.rev() {
                    let (off, g) = self.lit_parts.0[k];
                    self.drop_at(g, (p, base + off as i32))?;
                }
                Ok(())
            }
        }
    }
}
