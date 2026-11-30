pub mod api;
mod diagnostics;
mod engine;
mod frb_generated;
mod sources;
mod startup_error;
mod stats;

#[doc(hidden)]
pub use stats::{ingest::sync_benchmark, query_profile::query_profile};
#[doc(hidden)]
pub mod cli;
