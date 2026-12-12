use super::*;
use crate::backend_plan::{Member, Parameter, Unit, WorkSet, execute::{self, Source}};
use crate::code_records::MemoryStore;
use crate::run::make_one::export_lto::encode_built_lir;
use blaze_own::{SharedAlloc, testing::heap};
use blaze_tier::{Arch, Os};

const MACHINE: Machine = Machine { arch: Arch::Arm64, os: Os::Linux, features: 0 };

fn leaf(literal: u128, op: Op) -> Vec<u8, SharedAlloc<'static>> {
    let alloc = heap().shared();
    let mut b: Builder<SharedAlloc<'static>, Full> = Builder::new_in(64, alloc);
    let sig = b.sig(Conv::C, Variadic::No, &[Param::of(Ty::I64)], &[Param::of(Ty::I64)]);
    b.set_signature(sig);
    let entry = b.create_block(BlockKind::Normal);
    b.begin(entry);
    let x = b.param(Ty::I64);
    let k = b.iconst(Ty::I64, literal);
    let mut y = b.binary(op, Flags::NONE, x, k);
    for _ in 0..6 {
        y = b.binary(Op::Add, Flags::NONE, y, x);
    }
    b.ret(&[y]);
    let body = BuiltLir {
        func: b.finish_checked().expect("valid scalar leaf"),
        funcs: Vec::new_in(alloc), statics: Vec::new_in(alloc), c_statics: Vec::new_in(alloc),
        vtables: Vec::new_in(alloc), vtable_data: Vec::new_in(alloc), tls: Vec::new_in(alloc),
        traps: Vec::new_in(alloc), c_text: Vec::new_in(alloc),
    };
    encode_built_lir(&body, &[], alloc).expect("canonical capture")
}

#[test]
fn only_ordinary_integer_leaves_can_acquire_a_thunk() {
    let alloc = heap().alloc();
    let bytes = leaf(3, Op::Xor);
    let mut body = decode_built_lir_body_in(&bytes, alloc).unwrap();
    body.func.head.attrs = FnAttrs(FnAttrs::NOUNWIND).with_inline(Inline::Never).0;
    assert!(shape(&body, alloc).is_some());
    for special in [
        FnAttrs::NAKED, FnAttrs::COLD, FnAttrs::OPT_NONE, FnAttrs::GPU_CONVERGENT,
        FnAttrs(0).with_inline(Inline::Always).0,
    ] {
        body.func.head.attrs = special;
        assert!(shape(&body, alloc).is_none(), "special function attributes {special:#x}");
    }
    body.func.head.attrs = 0;
    body.func.features.extend_from_slice(b"+lse");
    assert!(shape(&body, alloc).is_none());
    let divides = leaf(3, Op::Udiv);
    let body = decode_built_lir_body_in(&divides, alloc).unwrap();
    assert!(shape(&body, alloc).is_none(), "a divisor cannot become an unchecked parameter");
}

#[test]
fn release_grants_emit_real_folded_and_separate_records_then_reuse_them() {
    let alloc = heap().alloc();
    let settings = ContentId([11; 32]);
    let reads = ContentId([12; 32]);
    let roots = [Symbol([1; 32]), Symbol([2; 32]), Symbol([3; 32])];
    let first = leaf(7, Op::Xor);
    let second = leaf(u128::from(u64::MAX), Op::Xor);
    let other = leaf(7, Op::Add);
    let captures = [
        Captured::read(roots[0], &first, reads, alloc).unwrap(),
        Captured::read(roots[1], &second, reads, alloc).unwrap(),
        Captured::read(roots[2], &other, reads, alloc).unwrap(),
    ];
    let functions = [captures[0].function(settings), captures[1].function(settings), captures[2].function(settings)];
    let work = WorkSet::plan(Unit { product: settings, functions: &functions, statics: &[], roots: &roots }, alloc).unwrap();
    assert_eq!(work.tasks().len(), 2);
    let mut compiler = Compiler::new(&captures, MACHINE, None, alloc).unwrap();
    let mut store = MemoryStore::new_in(alloc);
    let mut roles = Vec::new_in(alloc);
    for (_, task) in work.tasks() {
        let cold = task.compile(&mut compiler, &mut store, alloc).unwrap();
        for row in &cold {
            assert_eq!(row.source, Source::Emitted);
            let bound = execute::read::<()>(&store, row.output, row.recipe).unwrap().unwrap();
            assert_eq!((bound.receipt, bound.content), (row.receipt, row.content));
            assert!(!bound.record.code().is_empty());
            roles.push(row.output.kind);
        }
        let warm = task.compile(&mut compiler, &mut store, alloc).unwrap();
        assert_eq!(warm.len(), cold.len());
        for (hit, original) in warm.iter().zip(&cold) {
            assert_eq!(*hit, execute::Compiled { source: Source::Store, ..*original });
        }
    }
    roles.sort_unstable();
    assert_eq!(roles.as_slice(), &[OutputKind::ReleaseBlob, OutputKind::FoldedBody, OutputKind::Thunk, OutputKind::Thunk]);
}

#[test]
fn mismatched_mask_literal_or_reads_cannot_authorize_a_shared_body() {
    let alloc = heap().alloc();
    let reads = ContentId([8; 32]);
    let a = leaf(3, Op::Xor);
    let b = leaf(5, Op::Add);
    let c = leaf(5, Op::Xor);
    let one = Symbol([1; 32]);
    let two = Symbol([2; 32]);
    let three = Symbol([3; 32]);
    assert!(Captured::read(one, &a[..7], reads, alloc).is_err());
    let captures = [
        Captured::read(one, &a, reads, alloc).unwrap(),
        Captured::read(two, &b, reads, alloc).unwrap(),
        Captured::read(three, &c, reads, alloc).unwrap(),
    ];
    let mut compiler = Compiler::new(&captures, MACHINE, None, alloc).unwrap();
    let first = captures[0].function(reads);
    let other = captures[1].function(reads);
    let mut matching = captures[2].function(reads);
    let k3 = [Constant::Int { bits: 64, value: 3 }];
    let k5 = [Constant::Int { bits: 64, value: 5 }];
    for (second, constants) in [(&other, &k5), (&matching, &k3)] {
        let mut parameters = Vec::new_in(alloc);
        parameters.push(Parameter { constant: 0, argument: 0 });
        let mut members = Vec::new_in(alloc);
        members.push(Member { function: &first, constants: &k3, thunk: first.template });
        members.push(Member { function: second, constants, thunk: second.template });
        let group = Fold { body: CodeKey(reads), parameters, members };
        assert!(matches!(compiler.fold(&group, alloc), Err(Error::Body(_, "inconsistent scalar fold plan"))));
    }
    matching.reads = ContentId([9; 32]);
    assert!(matches!(compiler.release(&matching, &[], alloc), Err(Error::Body(_, "grant does not match the captured body and reads"))));
}
