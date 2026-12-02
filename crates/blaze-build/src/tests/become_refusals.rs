//! `become` (RFC 3407) built by the walk (walk/tail_call.rs): a call it can make a real tail
//! call of emits `tail_call`; any other is refused by name as `BuildError::Become`, never built
//! as a call and a return (which keeps the caller's frame across the call).

use blaze_typeck::{DiagCode, Node};

use super::*;

/// Checks and builds `body` of `MAIN`: the check's findings (code and node), then the build's
/// own answer (its error, not its text).
fn checked_and_built(w: &TestWorld, b: &BodyBuf, root: ExprId) -> (std::vec::Vec<(DiagCode, Option<Node>)>, Result<Built<Global>, BuildError>) {
    let heap = blaze_own::testing::heap().alloc();
    let view = b.view(MAIN, root);
    let mut cx = InferCtx::new_in(heap);
    let checked = match blaze_typeck::check(&view, w, &mut cx, &Needs::new_in(heap), heap) {
        Ok(Outcome::Done(c)) => c,
        other => panic!("the check did not finish: {:?}", other.err()),
    };
    let diags = checked.diags.iter().map(|d| (d.code, d.node)).collect();
    let sig = w.sig(MAIN).expect("a signature for main");
    let mut ground = PortableTys::new_in(heap);
    let mut subst = Subst { args: &[], ground: &mut ground, scratch: heap };
    (diags, crate::build(&view, &checked, &sig, &mut subst, &TestAdts { world: w, body: b }, Global))
}

/// Checks `body` of `MAIN`, which must check clean, and builds it.
fn built_or_refused(w: &TestWorld, b: &BodyBuf, root: ExprId) -> Result<Built<Global>, BuildError> {
    let (diags, built) = checked_and_built(w, b, root);
    assert!(diags.is_empty(), "the fixture checks clean: {diags:?}");
    built
}

/// `fn f(x: i32) -> i32;` `fn main(x: i32) -> i32 { become f(41) }`: one register argument and
/// the caller's own return, so the walk emits a real tail call. The caller takes the callee's
/// `i32` because a `become` needs the two signatures one (rustc: "mismatched signatures";
/// blaze-typeck `BecomeSignature`).
#[test]
fn an_eligible_become_is_a_tail_call() {
    let mut w = TestWorld::new();
    w.func(1, "main", &[I32], I32);
    w.func(7, "f", &[I32], I32);
    let mut b = BodyBuf::new();
    let x = b.bind("x");
    b.params.push(x);
    let arg = b.int(41, None);
    let call = b.call("f", &[arg]);
    let root = b.e(Expr::Become { value: call });
    let built = built_or_refused(&w, &b, root).unwrap_or_else(|e| panic!("{e}"));
    let text = blaze_lir::print(built.func.view());
    assert!(text.contains("tail_call "), "become f(41) must be a real tail call:\n{text}");
}

/// `fn main() -> i32 { become 41 }`: no call, so no tail call. Type checking refuses it
/// (`DiagCode::BecomeNotACall` at the operand, as rustc's "`become` requires a function call"),
/// and a body with a finding is never built (`BuildError::Diagnostics`): the walk never sees
/// it. Restoring `Expr::Become { value } => self.expr_return(f, e, Some(value))` in
/// blaze-typeck's rules/mod.rs leaves no finding, and this fails.
#[test]
fn a_become_of_no_call_is_refused_by_shape() {
    let mut w = TestWorld::new();
    w.func(1, "main", &[], I32);
    let mut b = BodyBuf::new();
    let value = b.int(41, None);
    let root = b.e(Expr::Become { value });
    let (diags, built) = checked_and_built(&w, &b, root);
    assert_eq!(diags, std::vec![(DiagCode::BecomeNotACall, Some(Node::Expr(value)))], "type checking refuses the `become` of no call at its operand");
    match built {
        Err(BuildError::Diagnostics { count: 1 }) => {}
        Err(other) => panic!("refused, but not for the check's finding: {other}"),
        Ok(built) => panic!("built a `become` of no call:\n{}", blaze_lir::print(built.func.view())),
    }
}

/// `fn main(_: i32 x N) -> i32 { become fN(1, .., N) }` with `fN(i32 x N) -> i32`, built by the
/// walk: the caller takes the callee's parameters, as a `become` needs.
fn become_with_int_args<const N: usize>() -> Built<Global> {
    let mut w = TestWorld::new();
    w.func(1, "main", &[I32; N], I32);
    w.func(9, "f", &[I32; N], I32);
    let mut b = BodyBuf::new();
    for i in 0..N {
        let p = b.bind(&format!("p{i}"));
        b.params.push(p);
    }
    let mut args = [ExprId(0); N];
    for (a, v) in args.iter_mut().zip(1u128..) {
        *a = b.int(v, None);
    }
    let call = b.call("f", &args);
    let root = b.e(Expr::Become { value: call });
    let built = built_or_refused(&w, &b, root).unwrap_or_else(|e| panic!("become f(1..={N}) is built: {e}"));
    let text = blaze_lir::print(built.func.view());
    assert!(text.contains("tail_call "), "become f(1..={N}) must be a real tail call:\n{text}");
    built
}

/// The aarch64 baseline emitter's answer for `built` (AAPCS64: eight `x` argument registers).
fn emit_aarch64(built: &Built<Global>) -> Result<(), blaze_emit::EmitError> {
    let mut vias = std::vec::Vec::new_in(Global);
    vias.resize(built.refs.len(), blaze_emit::Via::Address);
    let mut code = blaze_emit::Code::new_in(Global);
    let isa = blaze_emit::Isa { lse: true, os: blaze_emit::Os::Linux };
    blaze_emit::emit(built.func.verified(), &vias, isa, &mut code)
}

/// The x86-64 tier's answer for `built` (System V: six general argument registers). It is
/// given no names, so a function it accepts is refused only at its callee's name.
fn emit_x86_64(built: &Built<Global>) -> Result<(), blaze_tier::TierError> {
    use blaze_tier::Tier;
    struct NoNames;
    impl blaze_emit::Names for NoNames {
        fn name(&self, _of: blaze_emit::Outside) -> Option<blaze_emit::Named<'_>> {
            None
        }
        fn routines(&self) -> blaze_emit::RoutinePlaces {
            blaze_emit::RoutinePlaces::NONE
        }
    }
    let machine = blaze_emit::Machine { arch: blaze_tier::Arch::X86_64, os: blaze_tier::Os::Linux, features: 0 };
    let alloc = blaze_own::testing::heap().alloc();
    blaze_emit::Sota::fast().emit(built.func.verified(), &NoNames, machine, alloc).map(|_| ())
}

/// The same `become` with seven integer arguments, built once on whatever host runs the test,
/// is one target-neutral `tail_call` (no `cfg!(target_arch)` of the host decides it), and each
/// target's emitter answers with its own argument registers: aarch64 (eight) emits it, x86-64
/// (six) refuses it as stacked, and a six-argument control passes x86-64's register check
/// (refused only at the callee it has no name for). Nine arguments are past aarch64's eight.
/// Restoring the host-chosen `gpr > max_gpr` refusal in `emit_tail_call` makes the seven-
/// argument build fail on an x86-64 host and the nine-argument one fail on every host.
#[test]
fn a_become_takes_each_targets_own_register_limit() {
    let seven = become_with_int_args::<7>();
    if let Err(e) = emit_aarch64(&seven) {
        panic!("aarch64 passes seven integer arguments in registers, but refused: {e}");
    }
    match emit_x86_64(&seven) {
        Err(blaze_tier::TierError::Refused { what, .. }) => assert!(what.contains("stacked x86-64 params"), "x86-64 refused seven arguments, but not as stacked: {what}"),
        other => panic!("x86-64 passes six integer arguments in registers, but answered {other:?} for seven"),
    }
    let six = become_with_int_args::<6>();
    match emit_x86_64(&six) {
        Err(blaze_tier::TierError::NoName { .. }) => {}
        other => panic!("x86-64 takes six integer arguments in registers (refused only at the unnamed callee), but answered {other:?}"),
    }
    let nine = become_with_int_args::<9>();
    match emit_aarch64(&nine) {
        Err(blaze_emit::EmitError::Unsupported { why, .. }) => assert_eq!(why, "a stacked tail-call argument"),
        other => panic!("aarch64 passes eight integer arguments in registers, but answered {other:?} for nine"),
    }
}
