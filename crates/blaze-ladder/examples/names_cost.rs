//! What resolving the toolchain's names costs on each allocator: `names_cost frame|arena`
//! resolves a two-line program's crates over the installed shelf (`$HOME/.blaze/v2/toolchain`)
//! once, `Inputs::resolve` into a blaze-mem `Frame` (as `run.rs` does) or into
//! `blaze_own::testing::TestArena` (heap blocks, as the front2 tests do), and prints the wall
//! time and the bytes the allocator holds after. Run it under `strace -f -c -e
//! trace=madvise,mmap,munmap` and `/usr/bin/time -v` to see what the kernel spent.

use std::time::Instant;

use blaze_ladder::crates::{DirShelf, Inputs, Toolchain, UserCrate};
use blaze_own::testing::{TestArena, TestArenaOpts};

const TEXT: &str = "fn main() {}\nfn pick(x: &u8) -> &u8 { x }\n";

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: names_cost frame|arena");
        std::process::exit(2);
    });
    let home = std::env::var("HOME").expect("HOME is set");
    let shelf = format!("{home}/.blaze/v2/toolchain");
    let tc = Toolchain::open(&mut DirShelf::new(shelf.clone())).unwrap_or_else(|e| panic!("the toolchain at {shelf}: {e}"));
    let edition = edition::PackageEdition::of_manifest("2024").expect("a known edition");
    let files = [("/hello/src/main.rs".to_string(), TEXT.to_string())];
    let user = UserCrate { name: "hello", dir: "/hello/", root: "/hello/src/main.rs", files: &files, edition, panic: blaze_build::Panic::Unwind };
    let inputs = Inputs::new(&user, &tc).unwrap_or_else(|e| panic!("the crates: {e}"));
    let crates = inputs.crates();
    let t0 = Instant::now();
    match mode.as_str() {
        "frame" => {
            let frame = blaze_mem::Frame::new(blaze_mem::tag::Tag::Infer).expect("the frame");
            let erased = blaze_own::Erased::new(&frame);
            let names = inputs.resolve(&crates, erased.bump()).unwrap_or_else(|e| panic!("names: {e}"));
            println!("frame: {} crates in {:?}; used {} committed {}", crates.len(), t0.elapsed(), frame.used(), frame.committed());
            drop(names);
        }
        "arena" => {
            let arena = TestArena::new(TestArenaOpts { chunk: 16 << 10 });
            let erased = blaze_own::Erased::new(&arena);
            let names = inputs.resolve(&crates, erased.bump()).unwrap_or_else(|e| panic!("names: {e}"));
            println!("arena: {} crates in {:?}", crates.len(), t0.elapsed());
            drop(names);
        }
        other => panic!("names_cost: `{other}` is neither frame nor arena"),
    }
    for (kind, calls) in blaze_mem::syscalls::snapshot() {
        if calls.calls > 0 {
            println!("{:<26} calls {:>6} total {:>8} us slowest {:>8} us", kind.name(), calls.calls, calls.ns / 1000, calls.max_ns / 1000);
        }
    }
}
