#[cfg_attr(any(), path = "bad.rs")]
#[cfg_attr(any(), path = "bad.rs")]
#[cfg_attr(any(), path = "alternate.rs")]
mod bad;
#[path = "bad.rs"]
mod again;
mod sibling;
