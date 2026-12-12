//! Directory selection shared by the toolchain packer and its pin check.
//! The cut skips build and hidden directories at every depth. It packs all
//! files and links inside a selected directory, including dotfiles.

/// Whether to descend into a directory with this basename.
pub fn includes_folder(name: &str) -> bool {
    name != "target" && !name.starts_with('.')
}
