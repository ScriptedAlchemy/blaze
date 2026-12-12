//! The Rust-record ELF shared-object writer, read back by an independent byte parser here (the
//! host test is macOS's; the loader proof is Linux arm64's). The checks quote the System V gABI
//! (`Elf64_Ehdr`, `Elf64_Phdr`, `Elf64_Shdr`, `Elf64_Sym`, `Elf64_Rela`, `Elf64_Dyn`, SysV hash),
//! glibc's `<elf.h>` program/dynamic tags, and the AArch64 ABI relocation numbers.

use super::{alloc, cstr, u16_at, u32_at, u64_at};
use blaze_code::record::{Space, Symbol, Target};
use blaze_export::{
    Data, DataPlace, DataWord, Entry, Panic, Platform, RecordFunction, RecordsProgramIn, Tier,
    TlsRuntime, export_records_dylib,
};
use blaze_own::{AVec, Vec};
use blaze_tier::record::{BasicDeclares, Emitted, declare, encode, read, seal};

const RET: u32 = 0xd65f_03c0;
const MOV_W0_42: u32 = 0x5280_0540;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PT_GNU_EH_FRAME: u32 = 0x6474_E550;
const PT_GNU_STACK: u32 = 0x6474_E551;
const PT_GNU_RELRO: u32 = 0x6474_E552;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

const DT_NEEDED: u64 = 1;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_INIT: u64 = 12;
const DT_SONAME: u64 = 14;
const DT_INIT_ARRAY: u64 = 25;
const DT_INIT_ARRAYSZ: u64 = 27;
const DT_FLAGS: u64 = 30;
const DT_RELACOUNT: u64 = 0x6FFF_FFF9;
const DT_FLAGS_1: u64 = 0x6FFF_FFFB;
const DF_BIND_NOW: u64 = 0x8;
const DF_STATIC_TLS: u64 = 0x10;
const DF_1_NOW: u64 = 0x1;
const DF_1_PIE: u64 = 0x0800_0000;

const R_AARCH64_GLOB_DAT: u64 = 1025;
const R_AARCH64_RELATIVE: u64 = 1027;
const R_AARCH64_TLS_TPREL64: u64 = 1030;

const SHT_PROGBITS: u32 = 1;
const SHF_ALLOC: u64 = 2;
const SHF_EXECINSTR: u64 = 4;

#[derive(Clone, Copy)]
struct Phdr {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

fn phdrs(file: &[u8]) -> AVec<'static, Phdr> {
    let phoff = u64_at(file, 32) as usize;
    let phnum = u16_at(file, 56) as usize;
    let mut out: AVec<'static, Phdr> = Vec::new_in(alloc());
    for k in 0..phnum {
        let at = phoff + 56 * k;
        out.push(Phdr {
            kind: u32_at(file, at),
            flags: u32_at(file, at + 4),
            offset: u64_at(file, at + 8),
            vaddr: u64_at(file, at + 16),
            filesz: u64_at(file, at + 32),
            memsz: u64_at(file, at + 40),
            align: u64_at(file, at + 48),
        });
    }
    out
}

fn file_at(phdrs: &[Phdr], vaddr: u64) -> usize {
    let p = phdrs
        .iter()
        .find(|p| p.kind == PT_LOAD && vaddr >= p.vaddr && vaddr < p.vaddr + p.filesz)
        .unwrap_or_else(|| panic!("virtual address {vaddr:#x} is in no load's file bytes"));
    (p.offset + vaddr - p.vaddr) as usize
}

fn dynamic(file: &[u8], phdrs: &[Phdr]) -> AVec<'static, (u64, u64)> {
    let p = phdrs.iter().find(|p| p.kind == PT_DYNAMIC).expect("PT_DYNAMIC");
    let mut out: AVec<'static, (u64, u64)> = Vec::new_in(alloc());
    for k in 0..p.filesz / 16 {
        let at = p.offset as usize + 16 * k as usize;
        let tag = u64_at(file, at);
        let value = u64_at(file, at + 8);
        out.push((tag, value));
    }
    out
}

fn tag<'a>(dynamic: &'a [(u64, u64)], tag: u64) -> Option<&'a (u64, u64)> {
    dynamic.iter().find(|&&(t, _)| t == tag)
}

#[derive(Clone, Copy)]
struct Shdr {
    name: u32,
    kind: u32,
    flags: u64,
    addr: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    align: u64,
    entsize: u64,
}

fn sections(file: &[u8]) -> (AVec<'static, Shdr>, usize) {
    let shoff = u64_at(file, 40) as usize;
    let shnum = u16_at(file, 60) as usize;
    let shstrndx = u16_at(file, 62) as usize;
    let mut out: AVec<'static, Shdr> = Vec::new_in(alloc());
    for k in 0..shnum {
        let at = shoff + 64 * k;
        out.push(Shdr {
            name: u32_at(file, at),
            kind: u32_at(file, at + 4),
            flags: u64_at(file, at + 8),
            addr: u64_at(file, at + 16),
            offset: u64_at(file, at + 24),
            size: u64_at(file, at + 32),
            link: u32_at(file, at + 40),
            info: u32_at(file, at + 44),
            align: u64_at(file, at + 48),
            entsize: u64_at(file, at + 56),
        });
    }
    (out, shstrndx)
}

fn elf_hash(name: &[u8]) -> u32 {
    let mut h = 0u32;
    for &c in name {
        h = (h << 4).wrapping_add(u32::from(c));
        let g = h & 0xF000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

struct Fixture {
    file: AVec<'static, u8>,
    id: [u8; 16],
    text_at: u64,
    init_at: u64,
    malloc_at: u64,
    desc_at: u64,
    data_word_at: u64,
    mod_init_at: u64,
}

fn record(code: &[u32]) -> AVec<'static, u8> {
    let mut emitted = Emitted::new_in(alloc());
    for word in code {
        emitted.code.extend_from_slice(&word.to_le_bytes());
    }
    declare(&mut emitted, &BasicDeclares).expect("fixture declarations");
    let mut bytes = Vec::new_in(alloc());
    encode(&seal(emitted).expect("fixture seal"), &mut bytes);
    bytes
}

fn section(file: &[u8], name: &[u8]) -> Shdr {
    let (rows, names) = sections(file);
    let start = rows[names].offset as usize;
    *rows.iter().find(|s| cstr(file, start + s.name as usize) == name).expect("fixture section")
}

/// Locate code independently of the export table and relocations. The ordering
/// pass may move either function without changing what the loader should see.
fn instruction(file: &[u8], text: Shdr, word: u32) -> u64 {
    let start = text.offset as usize;
    let code = &file[start..start + text.size as usize];
    let mut matches = code.chunks_exact(4).enumerate().filter(|(_, insn)| *insn == word.to_le_bytes());
    let (index, _) = matches.next().expect("fixture instruction");
    assert!(matches.next().is_none(), "ambiguous fixture instruction");
    text.addr + index as u64 * 4
}

fn fixture(tls: bool) -> Fixture {
    library(tls, false)
}

/// Exercise the real record-to-DSO path. Two words name a local function and
/// malloc. The synthesized TLS descriptor follows those writable words.
fn library(tls: bool, bootstrap: bool) -> Fixture {
    let a = alloc();
    let answer = Symbol::of_name("answer");
    let ender = Symbol::of_name("ender");
    let malloc = Symbol::of_name("malloc");
    let answer_bytes = record(&[MOV_W0_42, RET]);
    let ender_bytes = record(&[RET]);
    let functions = [
        RecordFunction { symbol: answer, record: read(&answer_bytes).unwrap(), tier: Tier::Fast },
        RecordFunction { symbol: ender, record: read(&ender_bytes).unwrap(), tier: Tier::Fast },
    ];
    let words = [
        DataWord { at: 0, target: Some(Target { space: Space::Func, symbol: answer }), addend: 0 },
        DataWord { at: 8, target: Some(Target { space: Space::Outside, symbol: malloc }), addend: 0 },
    ];
    let datum = Symbol::of_name("fixture_words");
    let data = [Data {
        target: Target { space: Space::Static, symbol: datum },
        place: DataPlace::Writable,
        align: 8,
        bytes: &[0; 16],
        words: &words,
        outside: &[(malloc, "malloc")],
    }];
    let program = RecordsProgramIn {
        name: "fixture",
        functions: &functions,
        data: &data,
        entry: Entry::Cdylib,
        panic: Panic::Abort,
        personality: None,
        tls: tls.then_some(TlsRuntime { descriptor: Symbol::of_name("descriptor"), ender }),
        profile: None,
        natives: None,
        exports: &[],
        inits: &[],
        bootstrap_init: bootstrap.then_some(ender),
        symbol_names: &[],
        producer: Some("fixture producer"),
    };
    let mut file = Vec::new_in(a);
    let exports = [("exported_len", answer), ("fixture_words", datum)];
    let report = export_records_dylib(&program, Platform::LinuxArm64, &exports, "libfixture.so", &mut file, a)
        .expect("the shared object writes");
    assert_eq!(report.imports, 1 + u32::from(tls));
    assert_eq!(report.made, u32::from(tls));
    assert_eq!(blaze_export::read_producer(&file), Some("fixture producer"));
    let text = section(&file, b".text");
    let text_at = instruction(&file, text, MOV_W0_42);
    assert_eq!(u32_at(&file, file_at(&phdrs(&file), text_at) + 4), RET);
    // orr x1, x1, #ROOT_OWN at instruction 14 in the real ARM64 initializer.
    let init_at = if tls { instruction(&file, text, 0xB241_0021) - 56 } else { 0 };
    let got_at = section(&file, b".data.rel.ro").addr;
    let malloc_at = got_at + 8 * u64::from(tls && Symbol::of_name("pthread_key_create") < malloc);
    let mod_init_at = got_at + 8 * u64::from(report.imports);
    let data_word_at = section(&file, b".data").addr;
    let desc_at = data_word_at + 16;
    Fixture { file, id: report.identity, text_at, init_at, malloc_at, desc_at, data_word_at, mod_init_at }
}

fn hash_lookup(file: &[u8], phdrs: &[Phdr], dynamic: &[(u64, u64)], name: &[u8]) -> usize {
    let hash_at = file_at(phdrs, tag(dynamic, DT_HASH).expect("DT_HASH").1);
    let nbucket = u32_at(file, hash_at) as usize;
    let nchain = u32_at(file, hash_at + 4) as usize;
    let buckets = hash_at + 8;
    let chains = buckets + 4 * nbucket;
    let mut row = u32_at(file, buckets + 4 * (elf_hash(name) as usize % nbucket)) as usize;
    let strtab = file_at(phdrs, tag(dynamic, DT_STRTAB).expect("DT_STRTAB").1);
    let symtab = file_at(phdrs, tag(dynamic, DT_SYMTAB).expect("DT_SYMTAB").1);
    for _ in 0..nchain {
        assert_ne!(row, 0, "{name:?} is absent from the SysV hash chain");
        assert!(row < nchain, "SysV hash row {row} past nchain {nchain}");
        let name_at = u32_at(file, symtab + 24 * row) as usize;
        if cstr(file, strtab + name_at) == name {
            return row;
        }
        row = u32_at(file, chains + 4 * row) as usize;
    }
    panic!("SysV hash chain does not terminate or find {name:?}");
}

#[test]
fn rust_record_library_exports_symbols_and_relocates_tls() {
    let f = fixture(true);
    let file = &f.file[..];
    assert_eq!(&file[..4], b"\x7fELF");
    assert_eq!(u16_at(file, 16), 3, "ET_DYN");
    assert_eq!(u16_at(file, 18), 183, "EM_AARCH64");
    assert_eq!(u64_at(file, 24), 0, "a library has no entry");
    assert_ne!(u64_at(file, 40), 0, "defined dynamic symbols need section headers");
    assert_eq!(u16_at(file, 60), 12, "null, nine allocated sections, provenance and names");
    assert_eq!(u16_at(file, 62), 11, ".shstrtab is section 11");

    let ph = phdrs(file);
    assert!(!ph.iter().any(|p| p.kind == PT_INTERP), "a dlopened library has no interpreter");
    assert!(ph.iter().any(|p| p.kind == PT_GNU_EH_FRAME), ".eh_frame_hdr is exposed to the unwinder");
    assert!(ph.iter().any(|p| p.kind == PT_GNU_RELRO), "the dynamic/GOT head is RELRO");
    let stack = ph.iter().find(|p| p.kind == PT_GNU_STACK).expect("PT_GNU_STACK");
    assert_eq!(stack.flags & PF_X, 0, "the stack is non-executable");
    assert_eq!(stack.flags & (PF_R | PF_W), PF_R | PF_W);
    let tls = ph.iter().find(|p| p.kind == PT_TLS).expect("PT_TLS for Rust ROOT");
    assert_eq!((tls.filesz, tls.memsz, tls.align), (0, 8, 16), "one zeroed 8-byte static-TLS root");
    assert_eq!(tls.offset % tls.align, tls.vaddr % tls.align, "PT_TLS offset/address congruence");

    let dyn_entries = dynamic(file, &ph);
    let flags = tag(&dyn_entries, DT_FLAGS).expect("DT_FLAGS").1;
    assert_eq!(flags & DF_BIND_NOW, DF_BIND_NOW, "eager binding for RELRO");
    assert_eq!(flags & DF_STATIC_TLS, DF_STATIC_TLS, "TPREL TLS is static TLS");
    let flags1 = tag(&dyn_entries, DT_FLAGS_1).expect("DT_FLAGS_1").1;
    assert_eq!(flags1 & DF_1_NOW, DF_1_NOW);
    assert_eq!(flags1 & DF_1_PIE, 0, "a shared object is not a PIE executable");
    assert!(tag(&dyn_entries, DT_NEEDED).is_some(), "libc is needed");
    assert_eq!(tag(&dyn_entries, DT_INIT).expect("DT_INIT").1, f.init_at, "Rust TLS init runs before constructors");
    assert!(tag(&dyn_entries, DT_INIT_ARRAY).is_none(), "no native image means no constructor array");
    let strtab = file_at(&ph, tag(&dyn_entries, DT_STRTAB).expect("DT_STRTAB").1);
    let soname_at = tag(&dyn_entries, DT_SONAME).expect("DT_SONAME").1 as usize;
    assert_eq!(cstr(file, strtab + soname_at), b"libfixture.so");

    let (sections, shstrndx) = sections(file);
    let shstr = sections[shstrndx];
    let mut text_index = None;
    for (k, s) in sections.iter().enumerate() {
        let name = cstr(file, shstr.offset as usize + s.name as usize);
        if name == b".text" {
            text_index = Some(k);
            assert_eq!(s.kind, SHT_PROGBITS);
            assert_eq!(s.flags & (SHF_ALLOC | SHF_EXECINSTR), SHF_ALLOC | SHF_EXECINSTR, ".text is allocated executable");
            assert_eq!(s.offset as usize, file_at(&ph, s.addr));
            assert!(s.addr <= f.text_at && f.text_at + 8 <= s.addr + s.size);
            assert!(s.addr <= f.init_at && f.init_at + 72 <= s.addr + s.size);
            assert!(s.size >= 8 + 4 + 72, "answer, ender and synthesized initializer");
            assert_eq!(s.align, 16);
        } else if name == b".dynsym" {
            assert_eq!(k, 3, "the writer's fixed section order");
            assert_eq!(s.link, 4, ".dynsym links .dynstr");
            assert_eq!(s.info, 1, "every fixture dynsym is global from row 1");
            assert_eq!((s.align, s.entsize), (8, 24));
        } else if name == b".dynstr" {
            assert_eq!(k, 4, "the writer's fixed section order");
            assert_eq!(s.align, 1);
        } else if name == b".dynamic" {
            assert_eq!(s.link, 4, ".dynamic links .dynstr");
            assert_eq!((s.align, s.entsize), (8, 16));
        } else if name == b".hash" {
            assert_eq!(s.link, 3, ".hash links .dynsym");
            assert_eq!((s.align, s.entsize), (4, 4));
        } else if name == b".rela.dyn" {
            assert_eq!(s.link, 3, ".rela.dyn links .dynsym");
            assert_eq!((s.align, s.entsize), (8, 24));
        }
    }
    let text_index = text_index.expect(".text section");
    let row = hash_lookup(file, &ph, &dyn_entries, b"exported_len");
    let symtab = file_at(&ph, tag(&dyn_entries, DT_SYMTAB).expect("DT_SYMTAB").1);
    let sym = symtab + 24 * row;
    let export_name_at = u32_at(file, sym) as usize;
    assert_eq!(cstr(file, strtab + export_name_at), b"exported_len");
    assert_eq!(file[sym + 4] >> 4, 1, "STB_GLOBAL");
    assert_eq!(file[sym + 4] & 0xF, 2, "STT_FUNC");
    assert_eq!(u16_at(file, sym + 6) as usize, text_index, "the export is defined in .text");
    assert_eq!(u64_at(file, sym + 8), f.text_at, "the export value is its image offset");
    assert_eq!(u64_at(file, sym + 16), 8, "the export size is the function length");
    let data_row = hash_lookup(file, &ph, &dyn_entries, b"fixture_words");
    let data_sym = symtab + 24 * data_row;
    assert_eq!(file[data_sym + 4], 0x11, "STB_GLOBAL | STT_OBJECT");
    let data_section = sections[u16_at(file, data_sym + 6) as usize];
    assert_eq!(cstr(file, shstr.offset as usize + data_section.name as usize), b".data");
    assert_eq!(u64_at(file, data_sym + 8), f.data_word_at);

    let rela_at = file_at(&ph, tag(&dyn_entries, DT_RELA).expect("DT_RELA").1);
    let rela_len = tag(&dyn_entries, DT_RELASZ).expect("DT_RELASZ").1 as usize;
    let relacount = tag(&dyn_entries, DT_RELACOUNT).expect("DT_RELACOUNT").1 as usize;
    let mut saw_got = false;
    let mut saw_init = false;
    let mut saw_data = false;
    let mut saw_root = false;
    for k in 0..rela_len / 24 {
        let at = rela_at + 24 * k;
        let r_offset = u64_at(file, at);
        let r_info = u64_at(file, at + 8);
        let r_addend = u64_at(file, at + 16);
        let kind = r_info & 0xFFFF_FFFF;
        if k < relacount {
            assert_eq!(kind, R_AARCH64_RELATIVE, "the first DT_RELACOUNT relocations are relative");
        } else {
            assert_ne!(kind, R_AARCH64_RELATIVE, "relative relocations do not follow symbolic ones");
        }
        if r_offset == f.malloc_at {
            saw_got = true;
            assert_eq!(kind, R_AARCH64_GLOB_DAT, "the GOT word binds through GLOB_DAT");
            let import = symtab + 24 * (r_info >> 32) as usize;
            assert_eq!(cstr(file, strtab + u32_at(file, import) as usize), b"malloc");
        }
        if r_offset == f.mod_init_at {
            saw_init = true;
            assert_eq!((kind, r_addend), (R_AARCH64_RELATIVE, f.init_at));
        }
        if r_offset == f.data_word_at {
            saw_data = true;
            assert_eq!((kind, r_addend), (R_AARCH64_RELATIVE, f.text_at));
        }
        if r_offset == f.desc_at + 8 {
            saw_root = true;
            assert_eq!(r_info, R_AARCH64_TLS_TPREL64, "local TPREL relocation, symbol 0");
            assert_eq!(r_addend, 0, "ROOT is at offset 0 of the Rust-only TLS template");
        }
    }
    assert!(saw_got && saw_init && saw_data && saw_root, "GOT, init, data and TLS relocations all present");
    let root_file = file_at(&ph, f.desc_at + 8);
    assert_eq!(&file[root_file..root_file + 8], &[0; 8], "RELA leaves the relocated root cell zero");

    let again = fixture(true);
    assert_eq!(f.file, again.file, "shared-object bytes are deterministic");
    assert_eq!(f.id, again.id, "the content build id is deterministic");
}

#[test]
fn tls_init_is_skipped_only_in_the_remaining_constructor_array() {
    for tls in [false, true] {
        let f = library(tls, true);
        let ph = phdrs(&f.file);
        let entries = dynamic(&f.file, &ph);
        assert_eq!(tag(&entries, DT_INIT).map(|&(_, at)| at), tls.then_some(f.init_at));
        let array = tag(&entries, DT_INIT_ARRAY).expect("bootstrap constructor array").1;
        assert_eq!(array, f.mod_init_at + 8 * u64::from(tls));
        assert_eq!(tag(&entries, DT_INIT_ARRAYSZ).expect("DT_INIT_ARRAYSZ").1, 8);
        let rela = file_at(&ph, tag(&entries, DT_RELA).unwrap().1);
        let count = tag(&entries, DT_RELACOUNT).unwrap().1 as usize;
        let slot = (0..count).map(|i| rela + i * 24).find(|&at| u64_at(&f.file, at) == array)
            .expect("bootstrap pointer relocation");
        let target = u64_at(&f.file, slot + 16);
        assert_ne!(target, f.init_at);
        assert_eq!(u32_at(&f.file, file_at(&ph, target)), RET);
    }
}

#[test]
fn data_only_library_defines_objects_in_their_own_sections_without_an_entry() {
    let a = alloc();
    let constant = Symbol::of_name("constant");
    let zero = Symbol::of_name("zero");
    let data = [
        Data {
            target: Target { space: Space::Static, symbol: constant },
            place: DataPlace::ReadOnly,
            bytes: &[0x45; 8],
            align: 8,
            words: &[],
            outside: &[],
        },
        Data {
            target: Target { space: Space::Static, symbol: zero },
            place: DataPlace::Zeroed { len: 64 },
            bytes: &[],
            align: 16,
            words: &[],
            outside: &[],
        },
    ];
    let program = RecordsProgramIn {
        name: "data_only",
        functions: &[],
        data: &data,
        entry: Entry::Cdylib,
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
    let exports = [("constant", constant), ("zero", zero)];
    for platform in [Platform::LinuxArm64, Platform::LinuxX86_64] {
        let mut file = Vec::new_in(a);
        let report = export_records_dylib(&program, platform, &exports, "libdata.so", &mut file, a).unwrap();
        assert_eq!((report.functions, report.made), (0, 0));
        assert_eq!(u64_at(&file, 24), 0);
        assert_eq!(section(&file, b".text").size, 0);
        let ph = phdrs(&file);
        let entries = dynamic(&file, &ph);
        let symtab = file_at(&ph, tag(&entries, DT_SYMTAB).unwrap().1);
        let (rows, names) = sections(&file);
        for (name, expected) in [("constant", ".data.rel.ro"), ("zero", ".bss")] {
            let sym = symtab + 24 * hash_lookup(&file, &ph, &entries, name.as_bytes());
            let row = rows[u16_at(&file, sym + 6) as usize];
            let value = u64_at(&file, sym + 8);
            assert_eq!(cstr(&file, rows[names].offset as usize + row.name as usize), expected.as_bytes());
            assert_eq!(file[sym + 4], 0x11);
            assert!(row.addr <= value && value < row.addr + row.size);
            if name == "zero" {
                assert_eq!(row.kind, 8, "SHT_NOBITS");
                assert_eq!(value % 16, 0);
            } else {
                let offset = file_at(&ph, value);
                assert_eq!(&file[offset..offset + 8], &[0x45; 8]);
            }
        }
    }
}

#[test]
fn rust_record_library_without_tls_has_no_tls_or_initializer_entries() {
    let f = fixture(false);
    let file = &f.file[..];
    let ph = phdrs(file);
    assert!(!ph.iter().any(|p| p.kind == PT_TLS));
    let dyn_entries = dynamic(file, &ph);
    assert!(tag(&dyn_entries, DT_INIT).is_none());
    assert_eq!(tag(&dyn_entries, DT_FLAGS).expect("DT_FLAGS").1 & DF_STATIC_TLS, 0);
    assert_eq!(tag(&dyn_entries, DT_FLAGS_1).expect("DT_FLAGS_1").1 & DF_1_PIE, 0);
    let row = hash_lookup(file, &ph, &dyn_entries, b"exported_len");
    let symtab = file_at(&ph, tag(&dyn_entries, DT_SYMTAB).expect("DT_SYMTAB").1);
    assert_eq!(u64_at(file, symtab + 24 * row + 8), f.text_at);
}
