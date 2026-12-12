//! Run separately scheduled instruction relocations on their target, through the current
//! `bzcode13`/`bzcode14` export path, and execute the exported image.
#![cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "linux")))]

mod host;

use blaze_code::record::{OWN_CODE, OWN_RELRO, Space, Symbol, Target};
use blaze_export::{
    Entry, Panic, Platform, RecordFunction, RecordsProgramIn, Tier, export_records,
};
use blaze_own::{AVec, Vec};
use blaze_tier::record::{
    BasicDeclares, Emitted, Reloc, RelocKind, declare, encode, read, seal,
};

fn seal_record(mut record: Emitted<'static>, alloc: blaze_own::Alloc<'static>) -> AVec<'static, u8> {
    record.relocs.sort_by_key(|reloc| (reloc.in_relro, reloc.at));
    declare(&mut record, &BasicDeclares).expect("test record declares its targets");
    let mut bytes = Vec::new_in(alloc);
    encode(&seal(record).expect("test record seals"), &mut bytes);
    bytes
}

#[test]
fn native_exports_call_an_indirect_veneer_and_read_a_scaled_constant() {
    let alloc = blaze_own::testing::heap().alloc();
    let symbols = ["main", "callee"].map(Symbol::of_name);

    let main_bytes = {
        let mut main = Emitted::new_in(alloc);
        for instruction in [
            0xa9bf_7bfdu32, // stp x29, x30, [sp, #-16]!
            0x9100_03fd,    // mov x29, sp
            0x9400_0000,    // bl veneer
            0x9000_0008,    // adrp x8, pool
            0x1100_0400,    // add w0, w0, #1
            0xb940_0109,    // ldr w9, [x8, pool@pageoff]
            0x0b09_0000,    // add w0, w0, w9
            0xa8c1_7bfd,    // ldp x29, x30, [sp], #16
            0xd65f_03c0,    // ret
            0x9000_0010,    // veneer: adrp x16, callee@gotpage
            0xd503_201f,    // nop
            0xf940_0210,    // ldr x16, [x16, callee@gotpageoff]
            0xd61f_0200,    // br x16 (preserve the link from main)
        ] {
            main.code.extend_from_slice(&instruction.to_le_bytes());
        }
        main.relro_align = 6;
        main.relro.resize(20, 0);
        main.relro.extend_from_slice(&24u32.to_le_bytes());
        let callee = main.target(Target { space: Space::Func, symbol: symbols[1] });
        main.relocs.extend_from_slice(&[
            Reloc { at: 8, in_relro: false, kind: RelocKind::Branch26, target: OWN_CODE, addend: 36 },
            Reloc { at: 12, in_relro: false, kind: RelocKind::Page21, target: OWN_RELRO, addend: 20 },
            Reloc {
                at: 20,
                in_relro: false,
                kind: RelocKind::PageOff12 { scale: 2 },
                target: OWN_RELRO,
                addend: 20,
            },
            Reloc { at: 36, in_relro: false, kind: RelocKind::ImportPage21, target: callee, addend: 0 },
            Reloc { at: 44, in_relro: false, kind: RelocKind::ImportLo12, target: callee, addend: 0 },
        ]);
        seal_record(main, alloc)
    };

    let callee_bytes = {
        let mut callee = Emitted::new_in(alloc);
        for instruction in [
            0x1400_0000u32, // b placeholder, patched to offset 8
            0xd420_0000,    // brk (skipped by the branch)
            0x5280_0220,    // mov w0, #17
            0xd65f_03c0,    // ret
        ] {
            callee.code.extend_from_slice(&instruction.to_le_bytes());
        }
        callee.relocs.push(Reloc {
            at: 0,
            in_relro: false,
            kind: RelocKind::Branch26,
            target: OWN_CODE,
            addend: 8,
        });
        seal_record(callee, alloc)
    };

    let main_view = read(&main_bytes).unwrap();
    let callee_view = read(&callee_bytes).unwrap();
    let functions = [
        RecordFunction { symbol: symbols[0], record: main_view, tier: Tier::Fast },
        RecordFunction { symbol: symbols[1], record: callee_view, tier: Tier::Fast },
    ];
    let platform = if cfg!(target_os = "macos") {
        Platform::MacosArm64
    } else {
        Platform::LinuxArm64
    };
    let entry = Entry::CMain { main: symbols[0] };
    let program = RecordsProgramIn {
        name: "arm64-fixups",
        functions: &functions,
        data: &[],
        entry,
        panic: Panic::Abort,
        personality: None,
        tls: None,
        profile: None,
        natives: None,
        exports: &[],
        inits: &[],
        bootstrap_init: None,
        symbol_names: &[],
        producer: None,
    };
    let mut file = Vec::new_in(alloc);
    export_records(&program, platform, &mut file, alloc).unwrap();
    assert_eq!(
        host::run("arm64-object-fixups", &file, |path| std::process::Command::new(path)).code(),
        Some(42),
    );
}
