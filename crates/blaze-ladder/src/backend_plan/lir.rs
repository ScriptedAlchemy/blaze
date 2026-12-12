//! A native release grant consumes the exact LIR captured by the checked walk.
//! Direct callees retain their public ABI. Each grant is independent of the
//! order in which other workers optimize and emit their bodies.

use super::{Backend, CodeKey, Constant, Fold, Function, Mask, Recipe, Release, Summary, Symbol, emit_lir};
use super::execute::{Emit, Emitted, Output, OutputKind};
use crate::front2::builtins_shim::BoundRef;
use crate::run::make_one::{BuiltCallee, BuiltLir, export_lto::decode_built_lir_body_in};
use blaze_ids::ContentId;
use blaze_lir::{BlockKind, Builder, Flags, Full, Op, Ty};
use blaze_lir::builder::{Param, Variadic};
use blaze_lir::func::{Conv, Ext, FnAttrs, Inline, ParamKind, ParamRec, RefKind, SigId};
use blaze_own::{ABTreeMap, AVec, Alloc, BTreeMap, Vec};
use blaze_tier::Machine;
use core::fmt;

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub enum Error {
    Body(Symbol, &'static str),
    Emit(Symbol, emit_lir::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Body(symbol, why) => write!(out, "native release body {symbol}: {why}"),
            Self::Emit(symbol, why) => write!(out, "emitting native release body {symbol}: {why}"),
        }
    }
}

struct Shape {
    canonical: ContentId,
    value: Constant,
    instructions: u32,
}

/// A single leading integer literal can become the final block parameter
/// without moving any SSA value. Restrict this transform to ordinary scalar
/// leaves. It cannot change the ABI, debug identity or trap site of a caller.
fn shape(body: &BuiltLir<Alloc<'_>>, alloc: Alloc<'_>) -> Option<Shape> {
    let v = body.func.view();
    // A thunk adds a call frame. Keep special calling and optimization contracts
    // on their own bodies, including naked entries and functions with target features.
    let attrs = FnAttrs(v.head.attrs);
    if v.sigs.len() != 1 || v.head.sig != 0 || !v.refs.is_empty() || !v.features.is_empty()
        || !body.traps.is_empty() || !body.vtable_data.is_empty() || v.block_starts.len() != 1
        || attrs.with_inline(Inline::None).0 & !FnAttrs::NOUNWIND != 0 || attrs.inline() == Inline::Always
    {
        return None;
    }
    let sig = v.sig(SigId(0));
    let pos = sig.params.len();
    if sig.conv != Conv::C as u8 || sig.bits != 0 || pos >= 8 || sig.rets.len() != 1
        || v.sigs[0].first != 0 || v.sig_params.len() != pos + 1
        || sig.params.iter().chain(sig.rets).any(|p| {
            p.ext != Ext::None as u8 || p.kind != ParamKind::Value as u8
                || !matches!(Ty(p.ty), Ty::I32 | Ty::I64)
        })
        || v.ops.get(pos).copied() != Some(Op::Iconst as u8)
        || !matches!(Ty(v.tys[pos]), Ty::I32 | Ty::I64)
        // A reference-free block can still read the return address, perform
        // an indirect call or execute inline assembly. Only fold integer leaves.
        || !(pos + 1..v.len()).all(|i| matches!(v.op(i),
            Op::Iconst | Op::IconstWide | Op::Add | Op::Sub | Op::Mul | Op::Neg
            | Op::And | Op::Or | Op::Xor | Op::Not | Op::Shl | Op::Lshr | Op::Ashr
            | Op::Rotl | Op::Rotr | Op::Trunc | Op::Sext | Op::Zext | Op::Freeze | Op::Return
        ))
    {
        return None;
    }
    let mut canonical = v.to_func_in(alloc);
    canonical.data[pos] = 0;
    let bytes = blaze_lir::persist::to_bytes_in(&canonical.view(), alloc);
    let bits = if Ty(v.tys[pos]) == Ty::I32 { 32 } else { 64 };
    Some(Shape {
        canonical: ContentId::of("blaze release scalar leaf 1", &bytes),
        value: Constant::Int { bits, value: u128::from(v.data[pos]) },
        instructions: u32::try_from(v.len()).ok()?,
    })
}

/// The recipe includes the serialized reference tables, traps, declarations,
/// vtable data and LIR, including the literal hidden from the grouping key.
pub struct Captured<'a> {
    symbol: Symbol,
    bytes: &'a [u8],
    digest: ContentId,
    reads: ContentId,
    shape: Option<Shape>,
}

impl<'a> Captured<'a> {
    pub fn read(symbol: Symbol, bytes: &'a [u8], reads: ContentId, alloc: Alloc<'_>) -> Result<Self, Error> {
        let body = decode_built_lir_body_in(bytes, alloc).ok_or(Error::Body(symbol, "invalid captured LIR"))?;
        let digest = ContentId::of("blaze native release captured LIR 1", bytes);
        Ok(Self { symbol, bytes, digest, reads, shape: shape(&body, alloc) })
    }

    pub fn function(&self, settings: ContentId) -> Function<'_> {
        let release = Release {
            recipe: Recipe { prepared: self.digest, settings, built_in: &[] },
            summary: Summary { key: self.digest, bytes: &self.digest.0 },
            decisions: b"blaze opt public ABI 1",
            imports: &[],
        };
        let backend = match &self.shape {
            None => Backend::Release(release),
            Some(shape) => Backend::ReleaseFold {
                release,
                mask: Mask {
                    shape: shape.canonical,
                    constants: core::slice::from_ref(&shape.value),
                    instructions: shape.instructions,
                },
            },
        };
        Function { symbol: self.symbol, template: CodeKey(self.digest), reads: self.reads, references: &[], backend }
    }
}

pub struct Compiler<'a> {
    bodies: ABTreeMap<'a, Symbol, &'a Captured<'a>>,
    machine: Machine,
    routines: Option<BoundRef<'a>>,
}

impl<'a> Compiler<'a> {
    pub fn new(
        captured: &'a [Captured<'a>],
        machine: Machine,
        routines: Option<BoundRef<'a>>,
        alloc: Alloc<'a>,
    ) -> Result<Self, Error> {
        let mut bodies = BTreeMap::new_in(alloc);
        for body in captured {
            if bodies.insert(body.symbol, body).is_some() {
                return Err(Error::Body(body.symbol, "repeated captured symbol"));
            }
        }
        Ok(Self { bodies, machine, routines })
    }

    fn input(&self, function: &Function<'_>) -> Result<&Captured<'a>, Error> {
        let symbol = function.symbol;
        let input = self.bodies.get(&symbol).ok_or(Error::Body(symbol, "missing grant input"))?;
        if function.template.0 != input.digest || function.reads != input.reads {
            return Err(Error::Body(symbol, "grant does not match the captured body and reads"));
        }
        Ok(input)
    }

    fn render<'b>(&self, output: Output, body: &BuiltLir<Alloc<'_>>, alloc: Alloc<'b>) -> Result<Emitted<'b>, Error> {
        let record = emit_lir::emit(body, self.machine, self.routines, |sym| self.bodies.contains_key(&sym), alloc)
            .map_err(|why| Error::Emit(output.symbol, why))?;
        Ok(Emitted { output, record })
    }
}

impl Emit for Compiler<'_> {
    type Error = Error;

    fn standalone<'a>(&mut self, function: &Function<'_>, _: Alloc<'a>) -> Result<Emitted<'a>, Error> {
        Err(Error::Body(function.symbol, "standalone task in a native release plan"))
    }

    fn release<'a>(&mut self, function: &Function<'_>, imports: &[&Function<'_>], alloc: Alloc<'a>) -> Result<Emitted<'a>, Error> {
        let symbol = function.symbol;
        if !imports.is_empty() {
            return Err(Error::Body(symbol, "an independent machine grant cannot import bodies"));
        }
        let body = decode_built_lir_body_in(self.input(function)?.bytes, alloc)
            .ok_or(Error::Body(symbol, "malformed grant input"))?;
        self.render(Output { symbol, kind: OutputKind::ReleaseBlob }, &body, alloc)
    }

    fn fold<'a>(&mut self, group: &Fold<'_>, alloc: Alloc<'a>) -> Result<AVec<'a, Emitted<'a>>, Error> {
        let shared = Symbol(group.body.0.0);
        let bad = || Error::Body(shared, "inconsistent scalar fold plan");
        let [parameter] = group.parameters.as_slice() else { return Err(bad()) };
        if parameter.constant != 0 || parameter.argument != 0 || group.members.len() < 2 {
            return Err(bad());
        }
        // Bind each literal and the complete masked shape before indexing
        // the signature. Callers can also construct a Fold outside WorkSet.
        let first = self.input(group.members[0].function)?;
        let canonical = first.shape.as_ref().ok_or_else(bad)?.canonical;
        for member in &group.members {
            let input = self.input(member.function)?;
            let shape = input.shape.as_ref().ok_or_else(bad)?;
            if shape.canonical != canonical || member.constants != core::slice::from_ref(&shape.value) {
                return Err(bad());
            }
        }
        let mut body = decode_built_lir_body_in(first.bytes, alloc).ok_or_else(bad)?;
        let original = body.func.view().sig(SigId(0));
        let mut params = Vec::new_in(alloc);
        for p in original.params {
            params.push(Param::of(Ty(p.ty)));
        }
        let ret = Param::of(Ty(original.rets[0].ty));
        let pos = params.len();
        let ty = Ty(body.func.tys[pos]);
        body.func.ops[pos] = Op::Param as u8;
        body.func.data[pos] = 0;
        body.func.sigs[0].params += 1;
        let result = body.func.sig_params[pos];
        body.func.sig_params.push(result);
        body.func.sig_params[pos] = ParamRec { ty: ty.0, ..ParamRec::default() };
        params.push(Param::of(ty));
        let mut rows = Vec::with_capacity_in(group.members.len() + 1, alloc);
        rows.push(self.render(Output { symbol: shared, kind: OutputKind::FoldedBody }, &body, alloc)?);
        for member in &group.members {
            let symbol = member.function.symbol;
            let [Constant::Int { bits, value }] = member.constants else { return Err(bad()) };
            let raw = u32::try_from(*value).map_err(|_| bad())?;
            let literal = match (*bits, ty) {
                (32, Ty::I32) => u128::from(raw),
                (64, Ty::I64) => u128::from(i32::from_le_bytes(raw.to_le_bytes()) as u64),
                _ => return Err(bad()),
            };
            let mut b: Builder<Alloc<'a>, Full> = Builder::new_in(64, alloc);
            let sig = b.sig(Conv::C, Variadic::No, &params[..pos], &[ret]);
            b.set_signature(sig);
            b.set_attrs(FnAttrs(body.func.head.attrs));
            let inner = b.sig(Conv::C, Variadic::No, &params, &[ret]);
            let callee = b.reference(RefKind::Func, 0);
            let entry = b.create_block(BlockKind::Normal);
            b.begin(entry);
            let mut args = Vec::with_capacity_in(params.len(), alloc);
            for p in &params[..pos] {
                args.push(b.param(p.ty));
            }
            args.push(b.iconst(ty, literal));
            let result = b.call(Flags::NONE, callee, inner, &args);
            b.ret(&[result]);
            let func = b.finish_checked().map_err(|_| Error::Body(symbol, "invalid folded entry thunk"))?;
            let mut funcs = Vec::new_in(alloc);
            funcs.push(BuiltCallee::Symbol(shared));
            let thunk = BuiltLir {
                func, funcs, statics: Vec::new_in(alloc), c_statics: Vec::new_in(alloc),
                vtables: Vec::new_in(alloc), vtable_data: Vec::new_in(alloc), tls: Vec::new_in(alloc),
                traps: Vec::new_in(alloc), c_text: Vec::new_in(alloc),
            };
            rows.push(self.render(Output { symbol, kind: OutputKind::Thunk }, &thunk, alloc)?);
        }
        Ok(rows)
    }
}
