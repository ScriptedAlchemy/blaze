#[cfg_attr(any(), path = "skip_file.rs")]
#[cfg_attr(any(), path = "skip_file.rs")]
mod good;
#[rustfmt::skip]
#[path = "bad.rs"]
mod bad;
mod sibling;
