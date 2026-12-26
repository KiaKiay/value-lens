//! Diagnostic helper: `dump_rgba <input> <output.rgba>`.
//! Writes the decoded tightly packed RGBA pixels exactly as the preview uses
//! them. This is used to cross-check project decoders against reference tools.

use std::path::Path;

use value_lens::io::decode::{decode_file, DecodeOutcome};

fn main() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() != 2 {
        eprintln!("usage: dump_rgba <input> <output.rgba>");
        std::process::exit(2);
    }
    match decode_file(Path::new(&arguments[0])) {
        DecodeOutcome::Ready(image) => {
            std::fs::write(Path::new(&arguments[1]), &image.rgba).expect("write RGBA output");
            eprintln!("READY {}x{}", image.width, image.height);
        }
        other => {
            eprintln!("Decode failed: {other:?}");
            std::process::exit(1);
        }
    }
}
