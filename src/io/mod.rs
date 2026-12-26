//! Input/output: turning files into RGBA buffers.
//!
//! Decoding never opens a modal dialog. Every attempt ends as a
//! [`decode::DecodeOutcome`] that the UI can show as a non-blocking banner.

pub mod decode;
#[cfg(windows)]
pub mod file_dialog;
#[cfg(windows)]
pub mod pdf;
#[cfg(feature = "proprietary-preview")]
pub mod project_preview;
