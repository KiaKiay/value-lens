//! Decoded image buffers, path-safe file reading and the outcome of a decode
//! attempt.
//!
//! Every route in this module is non-blocking: a damaged file, a missing
//! preview, an encrypted PDF page or an unsupported format becomes a plain
//! [`DecodeOutcome`] value that the UI renders as a dismissible banner. No
//! function here opens a system dialog.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use image::ImageFormat;

/// Whether the opt-in preview-only routes for proprietary painting projects
/// (SAI 2, PSD and PSB) are compiled in.
///
/// The Cargo feature `proprietary-preview` is the single source of truth:
/// turning it off removes the routes, their tests, the parsing code and their
/// entries in the drop hint. Keeping the switch here as a `const` also makes
/// the state readable from the UI and from regression tests.
pub const ENABLE_PROPRIETARY_PREVIEW: bool = cfg!(feature = "proprietary-preview");

/// Whether PDF page rendering through Windows.Data.Pdf is available.
pub const PDF_AVAILABLE: bool = cfg!(windows);

/// User-facing list of formats that can be dropped in this build.
pub fn drop_hint() -> &'static str {
    match (PDF_AVAILABLE, ENABLE_PROPRIETARY_PREVIEW) {
        (true, true) => "Drop PNG / JPG / PDF / SAI2 / PSB / PSD",
        (true, false) => "Drop PNG / JPG / PDF",
        (false, true) => "Drop PNG / JPG / SAI2 / PSB / PSD",
        (false, false) => "Drop PNG / JPG",
    }
}

// ---------------------------------------------------------------------------
// Path-safe file access (UTF-8 / wide-character file names)
// ---------------------------------------------------------------------------

/// Encodes a path as a NUL-terminated UTF-16 buffer, the representation used
/// by the Windows wide-character file APIs.
///
/// Windows paths are arbitrary UTF-16 (`OsStr`/`OsString`) sequences, not
/// UTF-8. Converting them through `String`/`to_str()` would replace Chinese or
/// other non-ASCII characters and could make the file unreadable. This helper
/// keeps the native unit (UTF-16) and is the only conversion used by the
/// wide-safe readers below.
pub fn path_to_wide(path: &Path) -> Vec<u16> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// Opens a file without ever converting its path to UTF-8.
///
/// On Windows the path is converted to its lossless UTF-16 representation by
/// [`path_to_wide`] and back into an `OsString`; the resulting path is handed
/// unchanged to the operating system, which accepts Chinese names, spaces and
/// other special characters. On other targets the `Path` is passed through.
pub fn open_file(path: &Path) -> Result<File, String> {
    #[cfg(windows)]
    let opened = {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        let wide = path_to_wide(path);
        let without_terminator = &wide[..wide.len().saturating_sub(1)];
        let native = PathBuf::from(OsString::from_wide(without_terminator));
        File::open(native)
    };
    #[cfg(not(windows))]
    let opened = File::open(path);

    opened.map_err(|error| format!("Could not read the file: {error}"))
}

/// Reads an entire file using the wide-character-safe path handling above.
///
/// This is the single entry point used by the PNG/JPG decoder, the PDF reader
/// and the proprietary-preview readers. Errors are plain strings so callers
/// can surface them as non-blocking [`DecodeOutcome::Error`] banners.
pub fn read_file_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = open_file(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| format!("Could not read the file: {error}"))?;
    Ok(bytes)
}

/// Returns a display name that keeps Chinese and other non-ASCII characters.
///
/// `Path::to_str()` only accepts valid UTF-8, so a non-UTF-8 Unix name would
/// otherwise turn into placeholder squares or the generic word "image". The
/// lossy conversion keeps every valid UTF-8/UTF-16 character and is never used
/// for opening the file.
pub fn display_name_for_path(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "image".to_owned())
}

/// Whether the path names a PDF document (case-insensitive extension).
pub fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

/// A decoded, tightly packed RGBA8 image buffer.
///
/// Pixels are stored row-major, four bytes per pixel (`R, G, B, A`), and a
/// well-formed buffer satisfies `rgba.len() == width * height * 4`. The alpha
/// channel is part of the pixel: PNG pixels keep their original alpha from
/// decode through quantization and shape simplification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaBuffer {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RgbaBuffer {
    /// Number of pixels described by `width` and `height`.
    pub fn pixel_count(&self) -> usize {
        (self.width as usize).saturating_mul(self.height as usize)
    }

    /// Whether `rgba` holds exactly one RGBA quadruple per pixel.
    pub fn is_well_formed(&self) -> bool {
        self.pixel_count().checked_mul(4) == Some(self.rgba.len())
    }
}

/// Identity and page position of a PDF-backed item in the document list.
///
/// This is plain metadata so it is available on every target even when the
/// Windows-only PDF renderer is not compiled. A PDF page is folded into its
/// document identity (`source_id`) and the page index is also carried in
/// [`crate::analysis::simplify::CacheKey::page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfPageRef {
    pub path: PathBuf,
    pub page_index: u32,
    pub page_count: u32,
    pub file_name: String,
}

impl PdfPageRef {
    pub fn display_name(&self) -> String {
        format!(
            "{}  [p.{} / {}]",
            self.file_name,
            self.page_index + 1,
            self.page_count
        )
    }

    /// Zero-based index of the previous page, or `None` on the first page.
    pub fn previous(&self) -> Option<u32> {
        self.page_index.checked_sub(1)
    }

    /// Zero-based index of the next page, or `None` on the last page.
    pub fn next(&self) -> Option<u32> {
        (self.page_index + 1 < self.page_count).then_some(self.page_index + 1)
    }
}

/// Result of trying to decode one document.
///
/// This is deliberately a plain value rather than a `Result`: the UI renders
/// every variant as a non-blocking status, never as a modal dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeOutcome {
    /// The file was decoded into an RGBA8 buffer.
    Ready(RgbaBuffer),
    /// The file was recognised, but it has no usable embedded composite
    /// preview (for example a SAI2/PSD/PSB project). The string is a
    /// user-facing, non-blocking hint suggesting re-exporting the file as PNG
    /// or JPG.
    #[allow(dead_code)] // Produced by the project-preview routes; kept in the shared outcome.
    NeedsExportHint(String),
    /// The file is corrupt, encrypted or of an unsupported format. The string
    /// is a user-facing, non-blocking message.
    Error(String),
}

/// A successfully opened document, produced by [`open_document`].
///
/// The variant tells the UI whether the item is a single image or one page of
/// a paginated PDF. In both cases the pixels are in the same RGBA format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenedDocument {
    /// A directly decoded PNG/JPG or an embedded project preview.
    Image {
        display_name: String,
        image: RgbaBuffer,
    },
    /// One rasterised PDF page. The page has already been rendered; `pdf`
    /// carries the index and page count used by previous/next navigation.
    PdfPage { pdf: PdfPageRef, image: RgbaBuffer },
}

/// Opens any supported path through one routing function.
///
/// * PDF documents always start on **page 1** (`page_index == 0`); later pages
///   are requested with [`open_pdf_page`] through [`PdfPageRef::previous`] /
///   [`PdfPageRef::next`].
/// * PNG/JPG are decoded directly.
/// * SAI2 exposes its lossless merged canvas (or its embedded thumbnail as a
///   fallback); PSD/PSB prefer their full merged composite and fall back to
///   the embedded thumbnail. Layers are never decoded.
/// * Failures never panic and never open a dialog; they come back as
///   [`DecodeOutcome::Error`] or [`DecodeOutcome::NeedsExportHint`] with the
///   display name already included in the message.
pub fn open_document(path: &Path) -> Result<OpenedDocument, DecodeOutcome> {
    let display_name = display_name_for_path(path);
    if is_pdf_path(path) {
        return open_pdf_page(path, &display_name, 0);
    }
    match decode_file(path) {
        DecodeOutcome::Ready(image) => Ok(OpenedDocument::Image {
            display_name,
            image,
        }),
        DecodeOutcome::NeedsExportHint(message) => Err(DecodeOutcome::NeedsExportHint(format!(
            "{display_name}: {message}"
        ))),
        DecodeOutcome::Error(message) => {
            Err(DecodeOutcome::Error(format!("{display_name}: {message}")))
        }
    }
}

/// Opens one specific PDF page, used for both the default first page and the
/// previous/next controls.
///
/// A single encrypted, damaged or timed-out page only ever produces
/// [`DecodeOutcome::Error`] for that page; the caller keeps its document list
/// and close button usable and simply shows the returned message as a banner.
/// Page 1 is `page_index == 0`.
pub fn open_pdf_page(
    path: &Path,
    file_name: &str,
    page_index: u32,
) -> Result<OpenedDocument, DecodeOutcome> {
    #[cfg(windows)]
    {
        match super::pdf::render_file_page(path, page_index) {
            Ok(rendered) => {
                let pdf = PdfPageRef {
                    path: path.to_path_buf(),
                    page_index,
                    page_count: rendered.page_count,
                    file_name: file_name.to_owned(),
                };
                Ok(OpenedDocument::PdfPage {
                    pdf,
                    image: rendered.image,
                })
            }
            Err(message) => Err(DecodeOutcome::Error(format!(
                "{file_name} page {}: {message}",
                page_index + 1
            ))),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, page_index);
        Err(DecodeOutcome::Error(format!(
            "{file_name}: PDF rendering is not available in this build."
        )))
    }
}

/// Decodes a dropped file using the routes supported by this build: direct
/// PNG/JPG and the SAI2/PSD/PSB merged-preview extractors (feature gated).
/// PDF documents are routed by [`open_document`] / [`open_pdf_page`] because
/// they produce a page list rather than a single outcome.
///
/// The extension selects the format, and the bytes are then decoded with that
/// exact format. A malformed file, an I/O failure or any other extension is
/// returned as [`DecodeOutcome::Error`]; this function never opens a dialog
/// and never panics for bad input.
pub fn decode_file(path: &Path) -> DecodeOutcome {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);

    let format = match extension.as_deref() {
        Some("png") => ImageFormat::Png,
        Some("jpg") | Some("jpeg") => ImageFormat::Jpeg,
        #[cfg(feature = "proprietary-preview")]
        Some("sai2") => return super::project_preview::decode_sai2_file(path),
        #[cfg(feature = "proprietary-preview")]
        Some("psd") => return super::project_preview::decode_psd_file(path),
        #[cfg(feature = "proprietary-preview")]
        Some("psb") => return super::project_preview::decode_psb_file(path),
        _ => return DecodeOutcome::Error(format!("Unsupported file type. {}", drop_hint())),
    };

    let bytes = match read_file_bytes(path) {
        Ok(bytes) => bytes,
        Err(message) => return DecodeOutcome::Error(message),
    };

    decode_bytes(&bytes, format)
}

/// Decodes bytes as either PNG or JPEG.
///
/// Other image formats are rejected rather than silently falling through to
/// an unsupported decoder. This keeps the direct-read surface limited to the
/// formats promised by the baseline. PNG is decoded to straight (unpremultiplied)
/// RGBA8 so fully transparent and semi-transparent pixels keep their exact
/// alpha value; no background colour is composited in.
pub fn decode_bytes(bytes: &[u8], format: ImageFormat) -> DecodeOutcome {
    match format {
        ImageFormat::Png => decode_png_or_jpeg(bytes, ImageFormat::Png),
        ImageFormat::Jpeg => decode_png_or_jpeg(bytes, ImageFormat::Jpeg),
        _ => DecodeOutcome::Error(format!("Unsupported file type. {}", drop_hint())),
    }
}

fn decode_png_or_jpeg(bytes: &[u8], format: ImageFormat) -> DecodeOutcome {
    let decoded = match image::load_from_memory_with_format(bytes, format) {
        Ok(decoded) => decoded,
        Err(error) => {
            return DecodeOutcome::Error(format!(
                "The image is corrupt or cannot be decoded: {error}"
            ));
        }
    };

    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return DecodeOutcome::Error("The image has no pixels.".to_owned());
    }

    let buffer = RgbaBuffer {
        width,
        height,
        rgba: rgba.into_raw(),
    };
    if !buffer.is_well_formed() {
        return DecodeOutcome::Error("The decoded image buffer is malformed.".to_owned());
    }
    DecodeOutcome::Ready(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, RgbImage, RgbaImage};
    use std::io::Cursor;

    fn encoded_rgba_png() -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_fn(3, 2, |x, y| {
            image::Rgba([(x * 80) as u8, (y * 100) as u8, 30, 255])
        }));
        let mut cursor = Cursor::new(Vec::new());
        image.write_to(&mut cursor, ImageFormat::Png).unwrap();
        cursor.into_inner()
    }

    fn encoded_rgb_jpeg() -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(4, 3, |x, y| {
            image::Rgb([(x * 40) as u8, (y * 60) as u8, 90])
        }));
        let mut cursor = Cursor::new(Vec::new());
        image.write_to(&mut cursor, ImageFormat::Jpeg).unwrap();
        cursor.into_inner()
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("phase3-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn png_and_jpeg_decode_to_tight_rgba_buffers() {
        for (bytes, expected) in [(encoded_rgba_png(), (3, 2)), (encoded_rgb_jpeg(), (4, 3))] {
            let format = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
                ImageFormat::Png
            } else {
                ImageFormat::Jpeg
            };
            let DecodeOutcome::Ready(buffer) = decode_bytes(&bytes, format) else {
                panic!("a valid {format:?} image must decode");
            };
            assert_eq!((buffer.width, buffer.height), expected);
            assert!(buffer.is_well_formed());
            assert_eq!(
                buffer.rgba.len(),
                expected.0 as usize * expected.1 as usize * 4
            );
            assert!(buffer.rgba.chunks_exact(4).all(|pixel| pixel[3] == 255));
        }
    }

    #[test]
    fn png_keeps_zero_semi_and_opaque_alpha_pixels_untouched() {
        let pixels: [[u8; 4]; 4] = [
            [200, 100, 50, 0],
            [10, 20, 30, 1],
            [40, 50, 60, 128],
            [70, 80, 90, 255],
        ];
        let image = RgbaImage::from_fn(2, 2, |x, y| image::Rgba(pixels[(y * 2 + x) as usize]));
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();

        let DecodeOutcome::Ready(buffer) = decode_bytes(cursor.get_ref(), ImageFormat::Png) else {
            panic!("a valid RGBA PNG must decode");
        };
        assert_eq!((buffer.width, buffer.height), (2, 2));
        assert_eq!(
            buffer.rgba,
            pixels.iter().flatten().copied().collect::<Vec<u8>>(),
            "decode must not force alpha to 255, premultiply or composite a background"
        );
    }

    #[test]
    fn corrupt_png_returns_a_non_blocking_error() {
        let outcome = decode_bytes(b"not a real png", ImageFormat::Png);
        assert!(matches!(outcome, DecodeOutcome::Error(_)));
    }

    #[test]
    fn formats_outside_png_and_jpeg_are_rejected() {
        let outcome = decode_bytes(b"anything", ImageFormat::Gif);
        assert!(matches!(outcome, DecodeOutcome::Error(_)));
    }

    #[test]
    fn decode_file_rejects_an_unsupported_extension() {
        let outcome = decode_file(Path::new("drawing.tiff"));
        assert!(matches!(outcome, DecodeOutcome::Error(_)));
    }

    #[test]
    fn drop_hint_tracks_the_compiled_preview_feature() {
        let hint = drop_hint();
        assert!(hint.contains("PNG / JPG"));
        assert_eq!(
            hint.contains("SAI2 / PSB / PSD"),
            ENABLE_PROPRIETARY_PREVIEW
        );
        assert_eq!(hint.contains("PDF"), PDF_AVAILABLE);
    }

    #[cfg(windows)]
    #[test]
    fn wide_path_conversion_round_trips_chinese_and_special_characters() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let original = OsString::from("参考图 中文 #1 (测试)+🎨.PNG");
        let path = PathBuf::from(&original);
        let wide = path_to_wide(&path);
        assert_eq!(wide.last(), Some(&0), "the buffer must be NUL terminated");
        let round_tripped = OsString::from_wide(&wide[..wide.len() - 1]);
        assert_eq!(round_tripped, original);
    }

    #[test]
    fn decode_file_reads_chinese_and_special_character_paths() {
        let directory = scratch_dir("unicode path 中文 目录");
        let path = directory.join("参考图 ① #全角 (测试)+🎨.PNG");
        std::fs::write(&path, encoded_rgba_png()).unwrap();

        assert_eq!(
            display_name_for_path(&path),
            "参考图 ① #全角 (测试)+🎨.PNG",
            "the display name must keep every Chinese/special character"
        );
        let outcome = decode_file(&path);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&directory);
        let DecodeOutcome::Ready(buffer) = outcome else {
            panic!("a PNG behind a Chinese/special-character path must decode");
        };
        assert_eq!((buffer.width, buffer.height), (3, 2));
        assert!(buffer.is_well_formed());
    }

    #[test]
    fn read_file_bytes_reports_a_missing_file_without_panicking() {
        let directory = scratch_dir("missing");
        let missing = directory.join("不存在的文件.png");
        let error = read_file_bytes(&missing).unwrap_err();
        assert!(error.contains("Could not read the file"));
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn open_document_routes_png_and_prefixes_errors_with_the_display_name() {
        let directory = scratch_dir("open-document");
        let png = directory.join("示例 图.png");
        std::fs::write(&png, encoded_rgba_png()).unwrap();
        let opened = open_document(&png).expect("a PNG through open_document");
        let _ = std::fs::remove_file(&png);
        match opened {
            OpenedDocument::Image {
                display_name,
                image,
            } => {
                assert_eq!(display_name, "示例 图.png");
                assert_eq!((image.width, image.height), (3, 2));
            }
            other => panic!("PNG must open as Image, got {other:?}"),
        }

        let bad = directory.join("损坏的图.png");
        std::fs::write(&bad, b"not a png").unwrap();
        let outcome = open_document(&bad).unwrap_err();
        let _ = std::fs::remove_file(&bad);
        let _ = std::fs::remove_dir(&directory);
        match outcome {
            DecodeOutcome::Error(message) => {
                assert!(message.starts_with("损坏的图.png: "));
            }
            other => panic!("a corrupt PNG must be a non-blocking Error, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn open_pdf_page_reports_a_missing_pdf_as_a_non_blocking_error_for_that_page() {
        let directory = scratch_dir("missing-pdf");
        let missing = directory.join("不存在的文档.pdf");
        let outcome = open_pdf_page(&missing, "不存在的文档.pdf", 2).unwrap_err();
        let _ = std::fs::remove_dir(&directory);
        match outcome {
            DecodeOutcome::Error(message) => {
                assert!(message.starts_with("不存在的文档.pdf page 3: "));
            }
            other => panic!("an unreadable PDF page must be DecodeOutcome::Error, got {other:?}"),
        }
        assert!(is_pdf_path(Path::new("DRAWING.PDF")));
        assert!(!is_pdf_path(Path::new("drawing.png")));
    }
}
