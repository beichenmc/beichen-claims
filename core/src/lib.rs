#![forbid(unsafe_code)]
//! `claims-core` — Pure-Rust core for the BeichenMC Claims WASM plugin.
//!
//! Provides O(1) spatial chunk indexing, playtime-accrued claim blocks,
//! two-corner & chunk claiming, subdivisions, claim extension, hierarchical
//! trust levels, per-claim flags, and border point generation.

pub mod config;
pub mod model;
pub mod store;
