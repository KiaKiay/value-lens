//! Value Lens core library.
//!
//! Analysis and decode live here so the `eframe` binary and headless
//! `cargo test` runs share exactly the same code. The windowed application
//! itself is the binary target (`src/main.rs`), which owns `AppState`.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod analysis;
pub mod io;
