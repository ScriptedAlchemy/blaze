//! Emit one independently captured LIR body as an optimized AArch64 release record.
//!
//! The body's reference tables are fully resolved before verification. Soft-float routines are
//! appended only when the body's LIR contains an f16/f128 type, and a missing bound table is a
//! hard refusal rather than an unverified empty routine table.

use blaze_emit::OptRecordAbiOpts;
use blaze_lir::verify;
use blaze_own::Vec;
use blaze_tier::Arch;
use blaze_typeck::ItemKey;
use core::fmt;

use crate::code_records::{
    CodeRecordError, ForeignStatic, InstanceNames, emit_code_record_for_machine_with_abi,
};
use crate::front2::builtins_shim::Routines;
use crate::run::make_one::func_needs_soft_float;

#[derive(Debug)]
pub enum Error {
    UnsupportedMachine(Arch),
    TooManyFunctionReferences,
    MissingCallee(u32),
    MissingForeignStatic(ItemKey),
    MissingSoftFloatRoutines,
    UnreachedRoutine(blaze_code::record::Symbol),
    Verify(blaze_lir::VerifyError),
    CodeRecord(CodeRecordError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedMachine(arch) => {
                write!(f, "emit_lir requires AArch64; got {arch:?}")
            }
            Self::TooManyFunctionReferences => {
                write!(f, "the captured body has more than u32::MAX function references")
            }
            Self::MissingCallee(place) => {
                write!(f, "captured function reference place {place} has no resolvable callee")
            }
            Self::MissingForeignStatic(item) => {
                write!(
                    f,
                    "captured foreign static item {:#034x} has no C name in c_text",
                    item.0
                )
            }
            Self::MissingSoftFloatRoutines => write!(
                f,
                "the captured body requires soft-float routines but none were bound"
            ),
            Self::UnreachedRoutine(symbol) => write!(f, "soft-float routine {symbol} is outside the checked release walk"),
            Self::Verify(why) => write!(f, "captured LIR failed verification: {why}"),
            Self::CodeRecord(why) => write!(f, "AArch64 release code-record emission failed: {why}"),
        }
    }
}

impl core::error::Error for Error {}

/// Verify and emit one captured body with the optimized hot AArch64 ABI.
///
/// The returned vector is the sealed machine record only. The caller owns all
/// target walking, declarations, caching and publication.
pub(super) fn emit<'a>(
    body: &crate::run::make_one::BuiltLir<blaze_own::Alloc<'_>>,
    machine: blaze_tier::Machine,
    routines: Option<crate::front2::builtins_shim::BoundRef<'_>>,
    reached: impl Fn(blaze_code::record::Symbol) -> bool,
    alloc: blaze_own::Alloc<'a>,
) -> Result<blaze_own::AVec<'a, u8>, Error> {
    if machine.arch != Arch::Arm64 {
        return Err(Error::UnsupportedMachine(machine.arch));
    }

    let view = body.func.view();
    let needs_soft_float = func_needs_soft_float(&view);

    // BoundRef binds only the SoftFloat routines actually present (currently 25 possible), so
    // reserve that full table in addition to the body's own references.
    let mut funcs = Vec::with_capacity_in(
        body.funcs.len().saturating_add(blaze_lir::legalize::SoftFloat::ALL.len()),
        alloc,
    );
    let function_ref_count =
        u32::try_from(body.funcs.len()).map_err(|_| Error::TooManyFunctionReferences)?;
    for place in 0..function_ref_count {
        let callee = body.callee_at(place).ok_or(Error::MissingCallee(place))?;
        funcs.push(callee);
    }

    let mut c_statics = Vec::with_capacity_in(body.c_statics.len(), alloc);
    for foreign in body.c_statics.iter() {
        let (name, weak) = body
            .foreign_static(foreign.item)
            .ok_or(Error::MissingForeignStatic(foreign.item))?;
        c_statics.push(ForeignStatic { item: foreign.item, name, weak });
    }

    let routines = if needs_soft_float {
        let bound = routines.ok_or(Error::MissingSoftFloatRoutines)?;
        bound.bind_in(&mut funcs).map_err(Error::CodeRecord)?
    } else {
        Routines::NONE
    };

    let verified = verify(view).map_err(Error::Verify)?;
    let names = InstanceNames {
        funcs: funcs.as_slice(),
        statics: body.statics.as_slice(),
        c_statics: c_statics.as_slice(),
        vtables: body.vtables.as_slice(),
        tls: body.tls.as_slice(),
    };

    let abi_opts = OptRecordAbiOpts {
        machine,
        is_hot: true,
        scratch_order: None,
        preserve_all_cold: false,
        callee_clobbers: &[],
        internal_fast: false,
        internal_fast_callees: &[],
    };

    let (record, extra_declared, _clobbers) = emit_code_record_for_machine_with_abi(
        verified,
        &names,
        routines,
        body.traps.as_slice(),
        abi_opts,
        alloc,
    )
    .map_err(Error::CodeRecord)?;
    for declaration in extra_declared {
        let symbol = crate::symbols::fn_symbol_of_name(declaration.name);
        if !reached(symbol) {
            return Err(Error::UnreachedRoutine(symbol));
        }
    }
    Ok(record)
}
