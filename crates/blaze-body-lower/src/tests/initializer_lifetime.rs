use super::*;
use blaze_body_eval::{Bodied, BodyWorld, DropGlue};
use blaze_consteval as ce;
use blaze_typeck::{Adt, Fetch, List, PTy, PortableTys};

/// This static has one kept body, scalar elements, and no callees or dependencies.
struct StaticBody<'a>(Bodied<'a>);

impl ce::LayoutFacts for StaticBody<'_> {
    fn adt(&self, _: ItemKey) -> Option<Adt<'_>> { None }
    fn repr(&self, item: ItemKey) -> Result<ce::ReprAttrs, ce::Missing> { Err(ce::Missing { item }) }
    fn discriminant(&self, item: ItemKey, _: u32) -> Result<Option<i128>, ce::Missing> { Err(ce::Missing { item }) }
    fn valid_range(&self, item: ItemKey) -> Result<ce::ValidRange, ce::Missing> { Err(ce::Missing { item }) }
}

impl ce::ConstWorld for StaticBody<'_> {
    fn body(&self, _: ItemKey) -> Fetch<Option<ce::Typed<'_>>> { Ok(None) }
    fn fn_kind(&self, _: ItemKey) -> ce::FnKind { ce::FnKind::NotConst }
    fn code_id(&self, item: ItemKey) -> blaze_ids::ContentId {
        assert_eq!(item, self.0.item);
        blaze_ids::ContentId::of("initializer lifetime test", b"S")
    }
    fn is_static(&self, item: ItemKey) -> bool { item == self.0.item }
    fn record(&self, _: ce::RecordKey) -> Fetch<&ce::ConstRecord<Alloc<'_>>> { Err(blaze_typeck::Missing) }
    fn explicit_discriminant(&self, _: ItemKey, _: u32) -> Option<ItemKey> { None }
}

impl BodyWorld for StaticBody<'_> {
    fn verified(&self, item: ItemKey) -> Fetch<Option<Bodied<'_>>> { Ok((item == self.0.item).then_some(self.0)) }
    fn is_mut_static(&self, item: ItemKey) -> bool { item == self.0.item }
    fn drop_glue(&self, _: PTy, _: &mut PortableTys<'_>, _: Alloc<'_>) -> Result<DropGlue, ce::Refusal<'static>> {
        Ok(DropGlue::Nothing)
    }
}

/// `static mut S: [&mut u8; 1] = { &mut 3u8; [&mut 8u8] };`
#[test]
fn initializer_extends_only_the_returned_borrow() {
    use blaze_body::{Local, LocalKind, Role, Stmt, StmtKind};

    let mut fx = Fx::new();
    let byte = fx.u8();
    let reference = fx.r(Mutbl::Mut, byte);
    let result = fx.array(reference, 1);
    let owner = fx.func_from("S", 0, &[], result, []);
    fx.finish();

    let mut b = Bb::new();
    let suffix = Some(blaze_typeck::IntSuffix::Uint(blaze_typeck::UintTy::U8));
    let discarded = b.int_valued(suffix, 3);
    let borrow = b.borrow(Mutbl::Mut, discarded);
    let statement = b.semi(borrow);
    let returned = b.int_valued(suffix, 8);
    let borrow = b.borrow(Mutbl::Mut, returned);
    let array = b.array(&[borrow]);
    let root = b.block(&[statement], Some(array));
    let ck = checked(&fx, &b, owner, root);
    let facts = RichFacts { constant_initializer: true, int_pats: &[], enum_key: None, union_key: None };
    let bytes = crate::keep(&b.view(owner, root), &ck, &facts, heap()).expect("keep static initializer");
    let kept = blaze_body::kept::open(&bytes, heap()).expect("open static initializer");
    let body = kept.verified();
    let temporary = |expr| {
        (0..body.locals()).map(Local).find(|&l| body.local(l).kind == LocalKind::Temp(expr, Role::Value)).expect("borrowed temporary")
    };
    let row = |kind| (0..body.stmts()).find(|&s| body.stmt(Stmt(s)).kind == kind).expect("storage boundary");
    assert!(row(StmtKind::StorageDead(temporary(discarded))) < row(StmtKind::StorageLive(temporary(returned))));
    let world = StaticBody(Bodied { item: owner, body, types: kept.tys() });
    let mut layouts = ce::Layouts::new_in(heap());
    let mut ground = PortableTys::new_in(heap());
    let answer = blaze_body_eval::eval_body(&world, &mut layouts, &mut ground, owner, List::EMPTY, ce::Limits::DEFAULT, heap())
        .expect("the returned reference outlives the initializer");
    let ce::Answer::Done(record) = answer else { panic!("the initializer has no dependencies") };
    let [reloc] = &record.allocs[0].relocs[..] else { panic!("the array holds one reference") };
    let ce::DataTarget::Local(target) = reloc.target else { panic!("the reference targets storage owned by S") };
    assert_eq!(reloc.offset, 0);
    let pointee = &record.allocs[usize::try_from(target).unwrap()];
    assert_eq!(pointee.bytes.as_slice(), &[8]);
    assert!(pointee.mutable, "the &mut pointee is writable");
}
