//! Causal tests for the profile selected for run/test records without PGO observations.

use blaze_lir::{
    Flags, Op, Ty,
    builder::{Builder, Full, Param, Variadic},
    func::{BlockKind, Conv, FnAttrs},
};
use blaze_own::Alloc;
use blaze_tier::{Arch, Machine, Names, Os, Outside, RoutinePlaces};

use super::{EmitProfile, emit_opt_record_measured, emit_opt_record_with_profile};
use crate::Isa;

const LINUX: Isa = Isa { arch: Arch::Arm64, lse: true, os: crate::Os::Linux };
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

/// `(a + b) * a` with an optional pair of cancelling XORs on the live result.
/// Fast selects both EORs. Opt reassociates their constants and removes the pair.
fn arith(attrs: u32, mask: Option<u64>, alloc: Alloc<'_>) -> blaze_lir::VerifiedFunc<Alloc<'_>> {
    let mut b: Builder<_, Full> = Builder::new_in(64, alloc);
    let sig = b.sig(
        Conv::C,
        Variadic::No,
        &[Param::of(Ty::I64), Param::of(Ty::I64)],
        &[Param::of(Ty::I64)],
    );
    b.set_signature(sig);
    b.set_attrs(FnAttrs(attrs));
    let entry = b.create_block(BlockKind::Normal);
    b.begin(entry);
    let x = b.param(Ty::I64);
    let y = b.param(Ty::I64);
    let sum = b.binary(Op::Add, Flags::NONE, x, y);
    let product = b.binary(Op::Mul, Flags::NONE, sum, x);
    let result = match mask {
        Some(bits) => {
            let key = b.iconst(Ty::I64, u128::from(bits));
            let masked = b.binary(Op::Xor, Flags::NONE, product, key);
            b.binary(Op::Xor, Flags::NONE, masked, key)
        }
        None => product,
    };
    b.ret(&[result]);
    b.finish_verified().expect("arith LIR verifies")
}

const MASK: u64 = 0x00ff_00ff_00ff_00ff;

fn profile_code(func: &blaze_lir::VerifiedFunc<Alloc<'_>>, profile: EmitProfile, alloc: Alloc<'static>) -> Vec<u8> {
    let (record, insts, _) = emit_opt_record_with_profile(
        func.verified(),
        &NoNames,
        &RoutinePlaces::NONE,
        LINUX_ARM64,
        profile,
        &[],
        alloc,
    )
    .expect("the profile emits the function");
    record.code[..usize::try_from(insts).expect("instruction count fits")].to_vec()
}

fn entry_code(func: &blaze_lir::VerifiedFunc<Alloc<'_>>, alloc: Alloc<'static>) -> Vec<u8> {
    let (record, insts, _) =
        emit_opt_record_measured(func.verified(), &NoNames, &RoutinePlaces::NONE, LINUX, &[], alloc)
            .expect("the entry emitter emits the function");
    record.code[..usize::try_from(insts).expect("instruction count fits")].to_vec()
}

#[test]
fn a_run_record_of_a_function_that_may_be_hot_is_optimized() {
    let alloc = blaze_own::testing::heap().alloc();
    let func = arith(0, Some(MASK), alloc);
    let plain = arith(0, None, alloc);
    let opt = profile_code(&func, EmitProfile::Opt, alloc);
    let fast = profile_code(&func, EmitProfile::Fast, alloc);

    assert!(fast.len() > opt.len(), "Fast {} bytes, Opt {} bytes", fast.len(), opt.len());
    assert_eq!(opt, profile_code(&plain, EmitProfile::Opt, alloc), "Opt removes the cancelling pair");
    assert_ne!(fast, profile_code(&plain, EmitProfile::Fast, alloc), "the pair must distinguish Fast");
    assert_eq!(EmitProfile::unprofiled(func.view()), EmitProfile::Opt);
    assert_eq!(entry_code(&func, alloc), opt, "the run record is the Opt profile's code");
}

#[test]
fn a_run_record_of_a_cold_or_noreturn_function_is_fast() {
    let alloc = blaze_own::testing::heap().alloc();
    for attrs in [FnAttrs::COLD, FnAttrs::NORETURN] {
        let func = arith(attrs, Some(MASK), alloc);
        let fast = profile_code(&func, EmitProfile::Fast, alloc);
        assert_ne!(fast, profile_code(&func, EmitProfile::Opt, alloc), "attrs {attrs:#x} must distinguish the profiles");
        assert_eq!(EmitProfile::unprofiled(func.view()), EmitProfile::Fast, "attrs {attrs:#x}");
        assert_eq!(entry_code(&func, alloc), fast, "attrs {attrs:#x} uses Fast code");
    }
}
