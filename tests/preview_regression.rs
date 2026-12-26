#![cfg(feature = "proprietary-preview")]

//! Non-blocking regression samples for the degraded project-preview routes.
//!
//! The SAI2 fixture is a valid 64-byte document header with no chunks. The
//! PSD fixture has a valid 8BPS v1 header and an empty image-resources
//! section; the PSB fixture is the same with a v2 header.
//! Together with damaged copies of every supported extension they exercise
//! the 100% non-blocking error/hint contract and, because the process exits
//! normally, the zero-crash regression gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use value_lens::io::decode::{decode_file, DecodeOutcome, ENABLE_PROPRIETARY_PREVIEW};

static SAMPLE_ID: AtomicUsize = AtomicUsize::new(0);

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("preview-regression")
}

fn write_sample(name: &str, bytes: &[u8]) -> PathBuf {
    let directory = fixture_dir();
    fs::create_dir_all(&directory).unwrap();
    let unique = SAMPLE_ID.fetch_add(1, Ordering::Relaxed);
    let path = directory.join(format!("{}-{}-{name}", std::process::id(), unique));
    fs::write(&path, bytes).unwrap();
    path
}

fn assert_non_blocking(path: &Path, expect_hint: bool) {
    // catch_unwind makes a panic in one decoder an explicit test failure even
    // when running with a test harness that would normally report it anyway.
    let outcome = std::panic::catch_unwind(|| decode_file(path))
        .unwrap_or_else(|_| panic!("decoder panicked for {}", path.display()));
    match outcome {
        DecodeOutcome::NeedsExportHint(message) => {
            assert!(expect_hint, "unexpected export hint for {}", path.display());
            assert!(
                message.contains("PNG or JPG"),
                "the hint must tell the painter how to recover: {message}"
            );
        }
        DecodeOutcome::Error(message) => {
            assert!(
                !expect_hint,
                "missing preview must not be an error: {message}"
            );
            assert!(!message.is_empty());
        }
        DecodeOutcome::Ready(_) => panic!(
            "a damaged/missing-preview sample decoded: {}",
            path.display()
        ),
    }
}

#[test]
fn missing_preview_sai2_psb_and_psd_always_show_an_export_hint() {
    assert!(
        ENABLE_PROPRIETARY_PREVIEW,
        "this regression gate needs the preview feature"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures");
    for name in [
        "missing_preview.sai2",
        "missing_preview.psb",
        "missing_preview.psd",
    ] {
        assert_non_blocking(&root.join(name), true);
    }
}

#[test]
fn real_sai2_fixtures_decode_their_lossless_integrated_images() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures");
    let DecodeOutcome::Ready(small) = decode_file(&root.join("sai2_small_rgba.sai2")) else {
        panic!("the 200x150 SAI2 reference fixture must decode");
    };
    assert_eq!((small.width, small.height), (200, 150));
    assert_eq!(&small.rgba[..8], &[0, 0, 0, 255, 1, 0, 3, 255]);
    assert_eq!(
        &small.rgba[small.rgba.len() - 8..],
        &[91, 42, 82, 255, 92, 42, 85, 255]
    );

    let DecodeOutcome::Ready(tiled) = decode_file(&root.join("sai2_multi_tile_rgb.sai2")) else {
        panic!("the 600x300 multi-tile SAI2 reference fixture must decode");
    };
    assert_eq!((tiled.width, tiled.height), (600, 300));
    assert_eq!(&tiled.rgba[..8], &[0, 128, 10, 255, 0, 128, 10, 255]);
    assert_eq!(
        &tiled.rgba[tiled.rgba.len() - 8..],
        &[255, 128, 200, 255, 255, 128, 200, 255]
    );
}

#[test]
fn damaged_files_of_every_route_return_errors_and_never_crash() {
    let valid_png_png_header_only = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0];
    let samples: [(&str, &[u8]); 10] = [
        ("truncated.png", &valid_png_png_header_only),
        ("not-a-jpeg.jpg", b"not really a JPEG"),
        ("corrupt.psb", b"8BPS\x00\x02not enough data"),
        ("wrong-version.psb", b"8BPS\x00\x01\x00\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x04\x00\x08\x00\x03\x00\x00\x00\x00\x00\x00\x00\x00"),
        ("corrupt.psd", b"8BPS\x00\x01not enough data"),
        ("wrong-version.psd", b"8BPS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x04\x00\x08\x00\x03\x00\x00\x00\x00\x00\x00\x00\x00"),
        ("corrupt.sai2", b"not a SAI2 document"),
        ("removed-sai1-route.sai", b"SAI 1 is no longer a supported input format"),
        ("empty.psb", b""),
        ("unsupported.tiff", b"II*\x00not supported"),
    ];
    for (name, bytes) in samples {
        let path = write_sample(name, bytes);
        assert_non_blocking(&path, false);
        let _ = fs::remove_file(path);
    }
}
