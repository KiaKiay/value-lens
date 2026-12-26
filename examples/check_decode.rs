//! Small diagnostic harness for real files:
//! `cargo run --release --offline --example check_decode -- <file>...`
//! It prints the non-blocking outcome that Value Lens would show and exits
//! non-zero if any supplied file produced an error.

use std::path::Path;

use value_lens::io::decode::{decode_file, DecodeOutcome};

fn main() {
    let mut had_error = false;
    for argument in std::env::args_os().skip(1) {
        let path = Path::new(&argument);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("<file>");
        match decode_file(path) {
            DecodeOutcome::Ready(image) => {
                println!("READY {name}: {}x{}", image.width, image.height);
            }
            DecodeOutcome::NeedsExportHint(message) => {
                println!("EXPORT_HINT {name}: {message}");
            }
            DecodeOutcome::Error(message) => {
                had_error = true;
                println!("ERROR {name}: {message}");
            }
        }
    }
    if had_error {
        std::process::exit(1);
    }
}
