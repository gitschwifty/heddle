//! Headless JSON-over-stdio adapter.

pub mod adapter;

pub use adapter::run_headless;

#[cfg(unix)]
pub(crate) mod daemon;
