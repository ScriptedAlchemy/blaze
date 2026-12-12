//! Consolidated rung, `front_equal`, and toolchain-store integration tests for `blaze-ladder`.

#[path = "../rungs/mod.rs"]
mod rungs;
#[path = "../toolchain_store/mod.rs"]
mod toolchain_store;

mod code_records;
mod fixture_cost;
mod front2_head_records;
mod front2_project_records;
mod front2_rungs;
mod front_equal;
mod front_equal_rules;
mod hosted;
mod ladder_front2;
mod make_order;
mod toolchain_store_reuse;

#[test]
fn blaze_test_child() {
    if let Some(rung) = std::env::var_os(front2_rungs::ONE) {
        front2_rungs::child(rung.to_str().expect("rung name"));
    } else {
        fixture_cost::fixture_cost_child();
    }
}
