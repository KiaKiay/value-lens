//! Application layer: window bootstrap, viewport interaction and overlay UI.
//!
//! The `eframe` window lives in this module tree and is intentionally thin:
//! decoding and analysis belong to `crate::io` and `crate::analysis`.

pub mod overlay;
pub mod window;
