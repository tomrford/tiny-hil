//! tiny-hil drives firmware on a real C2000 target over its debug probe.

pub mod cli;
pub mod config;
pub mod daemon;
pub mod dslite;
pub mod error;
pub mod plan;
pub mod scheduler;
pub mod session;
pub mod signals;
pub mod sim;
pub mod symbols;
