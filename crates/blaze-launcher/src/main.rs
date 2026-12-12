//! blaze's launcher: the process a program runs in under `blaze run` and `blaze test`
//! (docs/plan/design/launcher.md, section 2).

// comptime.rs: blaze-comptime-sys's `Limits { page, .. }` (its tunables defaulted, rule 83).
#![feature(default_field_values)]

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
))]
mod comptime;

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
))]
mod unix;

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
))]
fn main() {
    unix::main();
}

#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
)))]
fn main() {
    use std::io::Write as _;
    let _ = writeln!(
        std::io::stderr(),
        "error: blaze-launcher slot-based JIT execution is not yet supported on this target \
         (Windows experimental v0.2) — please track & report issues at \
         https://github.com/indexable-inc/blaze/issues/1389 or https://discord.gg/KWnzdyJpZ3"
    );
    std::process::exit(127);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Patches the embedded slot as `blaze test` patches a stub: `magic`, the patched tag, the
    /// payload's length and the payload.
    fn patch(magic: &[u8; 16], payload: &[u8]) {
        let mut head = [0u8; STUB_SLOT_HEADER];
        head[..16].copy_from_slice(magic);
        head[16..32].copy_from_slice(STUB_SLOT_PATCHED);
        head[32..].copy_from_slice(&u32::try_from(payload.len()).expect("a small payload").to_le_bytes());
        let slot = EMBEDDED_STUB_SLOT.0.get().cast::<u8>();
        // SAFETY: the slot is `STUB_SLOT_SIZE` bytes in an `UnsafeCell`, and this is the one test
        // that writes or reads it, on one thread, so nothing races the write.
        unsafe {
            core::ptr::copy_nonoverlapping(head.as_ptr(), slot, head.len());
            core::ptr::copy_nonoverlapping(payload.as_ptr(), slot.add(head.len()), payload.len());
        }
    }

    /// A stub patched under the previous magic (`BLAZE_STUB_SLOT1`) is no patched stub: its slot is
    /// ignored and the sidecar is read instead (the error names the sidecar), never its payload.
    /// CONTROL: the same patch under the current magic is read as the embedded config.
    #[test]
    fn previous_stub_slot_magic_is_ignored() {
        let exe = Path::new("/nonexistent/blaze-stub");
        patch(STUB_SLOT_MAGIC, b"mode=run\n");
        assert!(has_patched_stub_slot(), "CONTROL: the current magic is a patched stub");
        let said = sidecar(exe).err().expect("the payload has no socket");
        assert!(said.contains("has no `socket`"), "CONTROL: the current magic's payload is read: {said}");
        patch(b"BLAZE_STUB_SLOT1", b"mode=run\n");
        assert!(!has_patched_stub_slot(), "the previous magic is no patched stub");
        let said = sidecar(exe).err().expect("no sidecar beside the exe");
        assert!(said.contains("sidecar") && said.contains("does not read"), "the previous magic's slot is ignored for the sidecar: {said}");
    }
}
