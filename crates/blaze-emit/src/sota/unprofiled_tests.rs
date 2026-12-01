//! The profile `blaze run` / `test`'s records are emitted at ([`emit_sota_record_measured`]):
//! [`EmitProfile::Sota`] for a function that may be hot, [`EmitProfile::Fast`] only for a
//! `#[cold]` or never-returning one ([`EmitProfile::unprofiled`]). No run tiers a record up, so
//! its first code is the code the program runs: a Fast record keeps every value in its stack
//! cell, which made AArch64 Linux CI's blaze-dist `sim/jobs_*` tests 1.75x slower.

use blaze_lir::{
    Flags, Op, Ty, VerifiedFunc,
    builder::{Builder, Full, Param, Variadic},
    func::{BlockKind, Conv, FnAttrs},
};
use blaze_own::{AVec, Alloc};
use blaze_tier::{Arch, Machine, Names, Os, Outside, RoutinePlaces};

use super::{EmitProfile, emit_sota_record_measured, emit_sota_record_with_profile};
use crate::Isa;

const LINUX: Isa = Isa { lse: true, os: crate::Os::Linux };
const LINUX_ARM64: Machine = Machine { arch: Arch::Arm64, os: Os::Linux, features: Machine::LSE };

struct NoNames;
impl Names for NoNames {
    fn name(&self, _of: Outside) -> Option<blaze_tier::Named<'_>> {
        None
    }

    fn routines(&self) -> RoutinePlaces {
        RoutinePlaces::NONE
    }
}

/// `fn(a: i64, b: i64) -> i64 { (a + b) * a }` with the function attributes `attrs`.
fn arith(attrs: u32, alloc: Alloc<'_>) -> VerifiedFunc<Alloc<'_>> {
    let mut b: Builder<_, Full> = Builder::new_in(64, alloc);
    let sig = b.sig(Conv::C, Variadic::No, &[Param::of(Ty::I64), Param::of(Ty::I64)], &[Param::of(Ty::I64)]);
    b.set_signature(sig);
    b.set_attrs(FnAttrs(attrs));
    let entry = b.create_block(BlockKind::Normal);
    b.begin(entry);
    let x = b.param(Ty::I64);
    let y = b.param(Ty::I64);
    let sum = b.binary(Op::Add, Flags::NONE, x, y);
    let product = b.binary(Op::Mul, Flags::NONE, sum, x);
    b.ret(&[product]);
    b.finish_verified().expect("arith LIR verifies")
}

/// The instruction bytes of `func` at `profile`.
fn at_profile(func: &VerifiedFunc<Alloc<'_>>, profile: EmitProfile, alloc: Alloc<'static>) -> AVec<'static, u8> {
    let (record, insts, _) =
        emit_sota_record_with_profile(func.verified(), &NoNames, &RoutinePlaces::NONE, LINUX_ARM64, profile, &[], alloc)
            .expect("the profile emits the function");
    let mut code = AVec::new_in(alloc);
    code.extend_from_slice(&record.code[..insts as usize]);
    code
}

/// The instruction bytes the run's entry emitter makes of `func`.
fn entry_code(func: &VerifiedFunc<Alloc<'_>>, alloc: Alloc<'static>) -> AVec<'static, u8> {
    let (record, insts, _) = emit_sota_record_measured(func.verified(), &NoNames, &RoutinePlaces::NONE, LINUX, &[], alloc)
        .expect("the entry emitter emits the function");
    let mut code = AVec::new_in(alloc);
    code.extend_from_slice(&record.code[..insts as usize]);
    code
}

#[test]
fn a_run_record_of_a_function_that_may_be_hot_is_optimized() {
    let alloc = blaze_own::testing::heap().alloc();
    let func = arith(0, alloc);
    let sota = at_profile(&func, EmitProfile::Sota, alloc);
    let fast = at_profile(&func, EmitProfile::Fast, alloc);
    // The control: the two profiles differ on this function, Fast's code the longer (its
    // values pass through stack cells), so the equality below says which profile ran.
    assert!(fast.len() > sota.len(), "Fast {} bytes, Sota {} bytes", fast.len(), sota.len());
    assert_eq!(EmitProfile::unprofiled(func.view()), EmitProfile::Sota);
    assert_eq!(entry_code(&func, alloc), sota, "the run's record is the Sota profile's code");
}

#[test]
fn a_run_record_of_a_cold_or_noreturn_function_is_fast() {
    let alloc = blaze_own::testing::heap().alloc();
    for attrs in [FnAttrs::COLD, FnAttrs::NORETURN] {
        let func = arith(attrs, alloc);
        let fast = at_profile(&func, EmitProfile::Fast, alloc);
        assert_eq!(EmitProfile::unprofiled(func.view()), EmitProfile::Fast, "attrs {attrs:#x}");
        assert_eq!(entry_code(&func, alloc), fast, "attrs {attrs:#x}: the run's record is the Fast profile's code");
    }
}
