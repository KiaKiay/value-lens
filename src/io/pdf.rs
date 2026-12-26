//! PDF page rasterisation through the Windows 10/11 built-in
//! `Windows.Data.Pdf` API.
//!
//! No PDF engine or DLL is bundled. Each page is rendered to an in-memory PNG
//! on a worker thread. A rendering timeout, an encrypted document or a damaged
//! page is reported as an ordinary error string; nothing here can block the
//! window with a system dialog.

use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

use super::decode::{decode_bytes, DecodeOutcome, RgbaBuffer};

/// The built-in renderer is allowed this long for one page before the caller
/// receives a timeout error. The worker keeps owning its COM objects and is
/// abandoned rather than blocking the UI thread.
pub const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RENDER_EDGE: u32 = 2048;
const MAX_RENDERED_BYTES: usize = 128 * 1024 * 1024;
const MAX_PDF_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug)]
pub struct RenderedPdfPage {
    pub image: RgbaBuffer,
    pub page_count: u32,
}

/// Renders one page on a short-lived MTA worker and waits at most
/// [`PDF_RENDER_TIMEOUT`] on the caller's thread.
pub fn render_file_page(path: &Path, page_index: u32) -> Result<RenderedPdfPage, String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker_path = path.to_path_buf();
    thread::Builder::new()
        .name("value-lens-pdf-page".to_owned())
        .spawn(move || {
            let result = render_on_worker(&worker_path, page_index);
            let _ = sender.send(result);
        })
        .map_err(|error| format!("Could not start the PDF renderer: {error}"))?;

    match receiver.recv_timeout(PDF_RENDER_TIMEOUT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "Rendering this PDF page took longer than {:.0} seconds. The rest of the document list is still available.",
            PDF_RENDER_TIMEOUT.as_secs_f32()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("The PDF renderer stopped unexpectedly for this page.".to_owned())
        }
    }
}

fn render_on_worker(path: &Path, page_index: u32) -> Result<RenderedPdfPage, String> {
    // SAFETY: this is a dedicated OS thread; the WinRT apartment is
    // initialised before any activation and uninitialised after all COM
    // references have been dropped below.
    let initialised = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
    let result = render_page(path, page_index);
    if initialised {
        // SAFETY: balances the successful RoInitialize on this same thread,
        // after render_page has released its WinRT objects.
        unsafe { RoUninitialize() };
    }
    result
}

fn render_page(path: &Path, page_index: u32) -> Result<RenderedPdfPage, String> {
    // Reading the bytes ourselves avoids StorageFile's package/broker
    // restrictions for unpackaged desktop apps, and also works for paths that
    // Windows' file picker would not have brokered in advance.
    let pdf_bytes = super::decode::read_file_bytes(path).map_err(|message| {
        format!(
            "Could not read the PDF file (it may have been moved or be inaccessible): {message}"
        )
    })?;
    if pdf_bytes.is_empty() || pdf_bytes.len() > MAX_PDF_BYTES {
        return Err("The PDF file is empty or too large to load safely.".to_owned());
    }
    let input_stream = InMemoryRandomAccessStream::new()
        .map_err(|error| format!("Could not allocate a PDF input stream: {error}"))?;
    let input_buffer = CryptographicBuffer::CreateFromByteArray(&pdf_bytes)
        .map_err(|error| format!("Could not prepare the PDF input buffer: {error}"))?;
    let written = input_stream
        .WriteAsync(&input_buffer)
        .and_then(|operation| operation.get())
        .map_err(|error| format!("Could not copy the PDF into memory: {error}"))?;
    if written as usize != pdf_bytes.len() {
        return Err("Could not copy the complete PDF into memory.".to_owned());
    }
    input_stream
        .Seek(0)
        .map_err(|error| format!("Could not rewind the PDF input stream: {error}"))?;
    let document = PdfDocument::LoadFromStreamAsync(&input_stream)
        .and_then(|operation| operation.get())
        .map_err(|error| {
            format!("Could not open the PDF (it may be encrypted or damaged): {error}")
        })?;
    let page_count = document
        .PageCount()
        .map_err(|error| format!("Could not count the PDF pages: {error}"))?;
    if page_count == 0 {
        return Err("The PDF contains no pages.".to_owned());
    }
    if page_index >= page_count {
        return Err(format!(
            "PDF page {} does not exist (the document has {page_count} pages).",
            page_index + 1
        ));
    }
    let page = document
        .GetPage(page_index)
        .map_err(|error| format!("Could not open PDF page {}: {error}", page_index + 1))?;
    let size = page
        .Size()
        .map_err(|error| format!("Could not measure PDF page {}: {error}", page_index + 1))?;
    if !(size.Width.is_finite() && size.Height.is_finite())
        || size.Width <= 0.0
        || size.Height <= 0.0
    {
        return Err(format!(
            "PDF page {} has invalid dimensions.",
            page_index + 1
        ));
    }

    // Render at up to 2048 px on the longest edge for zooming, while keeping
    // the shared analysis buffer capped at 1024 separately.
    let longest = size.Width.max(size.Height);
    let scale = (MAX_RENDER_EDGE as f32 / longest).max(1.0);
    let destination_width = (size.Width * scale).round().clamp(1.0, 8192.0) as u32;
    let destination_height = (size.Height * scale).round().clamp(1.0, 8192.0) as u32;
    if u64::from(destination_width) * u64::from(destination_height) > 32_000_000 {
        return Err(format!(
            "PDF page {} is too large to render safely.",
            page_index + 1
        ));
    }
    let options = PdfPageRenderOptions::new()
        .map_err(|error| format!("Could not configure PDF rendering: {error}"))?;
    options
        .SetDestinationWidth(destination_width)
        .map_err(|error| format!("Could not size PDF page {}: {error}", page_index + 1))?;
    options
        .SetDestinationHeight(destination_height)
        .map_err(|error| format!("Could not size PDF page {}: {error}", page_index + 1))?;

    let stream = InMemoryRandomAccessStream::new()
        .map_err(|error| format!("Could not allocate the PDF render buffer: {error}"))?;
    page.RenderWithOptionsToStreamAsync(&stream, &options)
        .and_then(|operation| operation.get())
        .map_err(|error| format!("Could not render PDF page {}: {error}", page_index + 1))?;
    let byte_len = stream
        .Size()
        .map_err(|error| format!("Could not read the rendered PDF page size: {error}"))?;
    if byte_len == 0 || byte_len as usize > MAX_RENDERED_BYTES {
        return Err(format!(
            "PDF page {} produced an empty or excessively large image.",
            page_index + 1
        ));
    }
    stream
        .Seek(0)
        .map_err(|error| format!("Could not rewind the rendered PDF page: {error}"))?;
    let input = stream
        .GetInputStreamAt(0)
        .map_err(|error| format!("Could not read the rendered PDF page: {error}"))?;
    let reader = DataReader::CreateDataReader(&input)
        .map_err(|error| format!("Could not read the rendered PDF page: {error}"))?;
    reader
        .LoadAsync(byte_len as u32)
        .and_then(|operation| operation.get())
        .map_err(|error| format!("Could not load the rendered PDF page: {error}"))?;
    let mut bytes = vec![0u8; byte_len as usize];
    reader
        .ReadBytes(&mut bytes)
        .map_err(|error| format!("Could not copy the rendered PDF page: {error}"))?;

    // The default PdfPage encoder is PNG. decode_bytes keeps all validation in
    // the same place as ordinary PNG drops and never opens a dialog.
    match decode_bytes(&bytes, image::ImageFormat::Png) {
        DecodeOutcome::Ready(image) => Ok(RenderedPdfPage { image, page_count }),
        DecodeOutcome::Error(message) => Err(format!(
            "PDF page {} rendered to an image that could not be decoded: {message}",
            page_index + 1
        )),
        DecodeOutcome::NeedsExportHint(message) => Err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Builds a tiny, standards-conforming two-page PDF with empty page
    /// content. Windows.Data.Pdf can rasterise it without any external tool.
    fn tiny_two_page_pdf() -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 180] /Contents 5 0 R >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] /Contents 6 0 R >>".to_owned(),
            "<< /Length 0 >>\nstream\n\nendstream".to_owned(),
            "<< /Length 0 >>\nstream\n\nendstream".to_owned(),
        ];
        let mut pdf = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets = vec![0usize];
        for (index, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets.iter().skip(1) {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    fn temp_pdf(name: &str, bytes: &[u8]) -> PathBuf {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!(
            "value-lens-{name}-{}-{}.pdf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn windows_pdf_renders_the_requested_page_and_reports_the_page_count() {
        let path = temp_pdf("two-pages", &tiny_two_page_pdf());
        let first = render_file_page(&path, 0);
        let second = render_file_page(&path, 1);
        let _ = fs::remove_file(&path);
        let first = first.expect("the first empty page should rasterise");
        let second = second.expect("the second empty page should rasterise");
        assert_eq!(first.page_count, 2);
        assert_eq!(second.page_count, 2);
        assert!(first.image.width > 0 && first.image.height > 0);
        assert_ne!(
            (first.image.width, first.image.height),
            (second.image.width, second.image.height),
            "the two pages have deliberately different aspect ratios"
        );
        assert!(first.image.is_well_formed());
        assert!(second.image.is_well_formed());
    }

    #[test]
    fn an_encrypted_or_damaged_pdf_returns_a_plain_error() {
        let path = temp_pdf("damaged", b"%PDF-1.7\nnot really a pdf\n");
        let outcome = render_file_page(&path, 0);
        let _ = fs::remove_file(&path);
        assert!(outcome.is_err());
        assert!(render_file_page(Path::new("missing-value-lens.pdf"), 0).is_err());
    }

    #[test]
    fn the_decode_route_defaults_to_page_one_and_navigates_previous_next_pages() {
        use super::super::decode::{open_document, open_pdf_page, DecodeOutcome, OpenedDocument};

        let path = temp_pdf("route-two-pages", &tiny_two_page_pdf());
        let opened = open_document(&path).expect("a valid PDF must open on page 1");
        let OpenedDocument::PdfPage { pdf, image } = opened else {
            panic!("a .pdf path must route to a PDF page");
        };
        assert_eq!(pdf.page_index, 0, "PDFs always load page 1 first");
        assert_eq!(pdf.page_count, 2);
        assert_eq!(pdf.previous(), None);
        assert_eq!(pdf.next(), Some(1));
        assert!(image.is_well_formed());

        let next = open_pdf_page(&path, &pdf.file_name, 1).expect("page 2 must render");
        let OpenedDocument::PdfPage { pdf: page_two, .. } = next else {
            panic!("page navigation must stay on the PDF route");
        };
        assert_eq!(page_two.page_index, 1);
        assert_eq!(page_two.previous(), Some(0));
        assert_eq!(page_two.next(), None);

        // Requesting one impossible page is an ordinary per-page error and
        // must not take down the route or panic.
        let out_of_range = open_pdf_page(&path, "route-two-pages.pdf", 9).unwrap_err();
        assert!(matches!(out_of_range, DecodeOutcome::Error(_)));
        let _ = fs::remove_file(&path);
    }
}
