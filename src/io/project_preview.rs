//! Preview-only readers for painting project files.
//!
//! SAI 2 (`.sai2`), Photoshop (`.psd`) and Photoshop Big (`.psb`) files are
//! never fully imported here. SAI 2 exposes the lossless merged canvas stored
//! in its `intg` chunk (falling back to the `thum` JPEG thumbnail); Photoshop
//! files prefer their merged composite image and fall back to the embedded
//! thumbnail. Layer trees, masks and vector data are not interpreted.
//!
//! The module is compiled only when the `proprietary-preview` feature
//! (`ENABLE_PROPRIETARY_PREVIEW` in `decode.rs`) is enabled, so the whole
//! preview surface can be removed from a PNG/JPG/PDF-only build.
//!
//! Format references used while implementing the readers:
//! * Photoshop File Formats Specification (8BPS merged Image Data section).
//! * Photopea's unofficial SAI2 specification for the 64-byte header and chunk
//!   table: <https://github.com/photopea/SAI2-specification>.
//! * Wunkolo/libsai and mishiki/sai2-parser for the observed SAI2 `dpcm` tile
//!   encoding and `jssf` thumbnail framing. The code below is an independent
//!   Rust implementation with explicit bounds checks.

use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use image::ImageFormat;

use super::decode::{DecodeOutcome, RgbaBuffer};

const EXPORT_HINT: &str = "No usable composite preview was found in this project. Export it as PNG or JPG from your painting app, then drop that file here.";
const MAX_THUMBNAIL_EDGE: u32 = 4096;
const MAX_THUMBNAIL_PIXELS: u64 = 16_000_000;
const MAX_THUMBNAIL_BYTES: usize = 32 * 1024 * 1024;
/// Merged PSD/PSB composites and SAI2 integrated images are decoded at their
/// native resolution up to these limits. Larger canvases are sampled down
/// while decoding, so the preview stays sharp without allocating an
/// unbounded full-canvas buffer.
const MAX_MERGED_EDGE: u32 = 8192;
const MAX_MERGED_PIXELS: u64 = 32_000_000;
/// Bounds a single PackBits row or a SAI2 tile before it is read.
const MAX_COMPRESSED_ROW_BYTES: usize = 64 * 1024 * 1024;
const MAX_SAI2_TILE_BYTES: usize = 16 * 1024 * 1024;

fn hint_with(reason: &str) -> DecodeOutcome {
    DecodeOutcome::NeedsExportHint(format!("{reason} {EXPORT_HINT}"))
}

fn checked_buffer(width: u32, height: u32, rgba: Vec<u8>) -> Option<RgbaBuffer> {
    checked_buffer_with_limits(
        width,
        height,
        rgba,
        MAX_THUMBNAIL_EDGE,
        MAX_THUMBNAIL_PIXELS,
    )
}

fn checked_buffer_with_limits(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    max_edge: u32,
    max_pixels: u64,
) -> Option<RgbaBuffer> {
    if width == 0 || height == 0 || width > max_edge || height > max_edge {
        return None;
    }
    if u64::from(width) * u64::from(height) > max_pixels {
        return None;
    }
    let buffer = RgbaBuffer {
        width,
        height,
        rgba,
    };
    buffer.is_well_formed().then_some(buffer)
}

/// Output geometry for a large merged image. Native pixels are kept whenever
/// the image is within the limits; otherwise an integer-ish subsample is used.
#[derive(Debug, Clone, Copy)]
struct OutputGeometry {
    source_width: u32,
    source_height: u32,
    width: u32,
    height: u32,
}

impl OutputGeometry {
    fn for_image(source_width: u32, source_height: u32) -> Option<Self> {
        let pixels = u64::from(source_width).checked_mul(u64::from(source_height))?;
        if source_width == 0 || source_height == 0 || pixels > u64::from(u32::MAX) * 64 {
            return None;
        }
        let edge_scale = (MAX_MERGED_EDGE as f64 / f64::from(source_width))
            .min(MAX_MERGED_EDGE as f64 / f64::from(source_height));
        let pixel_scale = (MAX_MERGED_PIXELS as f64 / pixels as f64).sqrt();
        let scale = edge_scale.min(pixel_scale).min(1.0);
        let width = ((f64::from(source_width) * scale).floor() as u32)
            .clamp(1, source_width.min(MAX_MERGED_EDGE));
        let height = ((f64::from(source_height) * scale).floor() as u32)
            .clamp(1, source_height.min(MAX_MERGED_EDGE));
        if u64::from(width) * u64::from(height) > MAX_MERGED_PIXELS {
            return None;
        }
        Some(Self {
            source_width,
            source_height,
            width,
            height,
        })
    }

    fn scaled(&self) -> bool {
        (self.width, self.height) != (self.source_width, self.source_height)
    }

    /// Source x-coordinate nearest to an output column centre.
    fn source_x(&self, output_x: u32) -> u32 {
        if !self.scaled() {
            return output_x;
        }
        let numerator = (u64::from(output_x) * 2 + 1) * u64::from(self.source_width);
        ((numerator / (2 * u64::from(self.width))) as u32).min(self.source_width - 1)
    }

    /// Source row feeding an output row (nearest-neighbour by row centre).
    fn source_y(&self, output_y: u32) -> u32 {
        if !self.scaled() {
            return output_y;
        }
        let numerator = (u64::from(output_y) * 2 + 1) * u64::from(self.source_height);
        ((numerator / (2 * u64::from(self.height))) as u32).min(self.source_height - 1)
    }
}

// ---------------------------------------------------------------------------
// Photoshop (PSD) and Photoshop Big (PSB)
// ---------------------------------------------------------------------------

/// The two Photoshop container generations that share the `8BPS` header and
/// the `8BIM` image-resources layout. They differ in the version field
/// (`1` = PSD, `2` = PSB), in the section-length width (4 bytes for PSD,
/// 8 bytes for PSB) and in the RLE row-count width (2 versus 4 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhotoshopFlavor {
    Psd,
    Psb,
}

impl PhotoshopFlavor {
    fn expected_version(self) -> u16 {
        match self {
            Self::Psd => 1,
            Self::Psb => 2,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Psd => "PSD",
            Self::Psb => "PSB",
        }
    }

    fn max_canvas_edge(self) -> u32 {
        match self {
            Self::Psd => 30_000,
            Self::Psb => 300_000,
        }
    }

    fn section_length_size(self) -> u64 {
        match self {
            Self::Psd => 4,
            Self::Psb => 8,
        }
    }

    fn rle_count_size(self) -> u64 {
        match self {
            Self::Psd => 2,
            Self::Psb => 4,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PhotoshopHeader {
    width: u32,
    height: u32,
    channels: u16,
    depth: u16,
    color_mode: u16,
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn read_exact_vec<R: Read>(reader: &mut R, len: usize, what: &str) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0u8; len];
    reader
        .read_exact(&mut bytes)
        .map_err(|error| format!("{what}: {error}"))?;
    Ok(bytes)
}

fn read_be_u16<R: Read>(reader: &mut R, what: &str) -> Result<u16, String> {
    let mut bytes = [0u8; 2];
    reader
        .read_exact(&mut bytes)
        .map_err(|error| format!("{what}: {error}"))?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_be_len<R: Read>(reader: &mut R, size: u64, what: &str) -> Result<u64, String> {
    let mut bytes = [0u8; 8];
    let size = size as usize;
    reader
        .read_exact(&mut bytes[..size])
        .map_err(|error| format!("{what}: {error}"))?;
    let mut value = 0u64;
    for byte in &bytes[..size] {
        value = (value << 8) | u64::from(*byte);
    }
    Ok(value)
}

/// Reads the 8BIM Image Resources section of a PSD or PSB file. Only the IRB
/// area is traversed, so the (often multi-gigabyte) layer section is never
/// loaded.
fn decode_photoshop_reader<R: Read + Seek>(
    reader: &mut R,
    flavor: PhotoshopFlavor,
) -> DecodeOutcome {
    let label = flavor.label();
    let mut header_bytes = [0u8; 26];
    if let Err(error) = reader.read_exact(&mut header_bytes) {
        return DecodeOutcome::Error(format!("Could not read the {label} header: {error}"));
    }
    if &header_bytes[0..4] != b"8BPS" {
        return DecodeOutcome::Error(format!("The {label} file has an invalid signature."));
    }
    let version = u16::from_be_bytes([header_bytes[4], header_bytes[5]]);
    if version != flavor.expected_version() {
        return DecodeOutcome::Error(format!(
            "The file is not a {label} document (8BPS version {version}, expected {}).",
            flavor.expected_version()
        ));
    }
    let header = PhotoshopHeader {
        channels: u16::from_be_bytes([header_bytes[12], header_bytes[13]]),
        height: u32::from_be_bytes([
            header_bytes[14],
            header_bytes[15],
            header_bytes[16],
            header_bytes[17],
        ]),
        width: u32::from_be_bytes([
            header_bytes[18],
            header_bytes[19],
            header_bytes[20],
            header_bytes[21],
        ]),
        depth: u16::from_be_bytes([header_bytes[22], header_bytes[23]]),
        color_mode: u16::from_be_bytes([header_bytes[24], header_bytes[25]]),
    };
    if header.width == 0 || header.height == 0 {
        return DecodeOutcome::Error(format!("The {label} document declares an empty canvas."));
    }
    if header.width > flavor.max_canvas_edge() || header.height > flavor.max_canvas_edge() {
        return DecodeOutcome::Error(format!(
            "The {label} document declares an implausible canvas size."
        ));
    }
    if header.channels == 0 || header.channels > 56 {
        return DecodeOutcome::Error(format!(
            "The {label} document declares an invalid channel count."
        ));
    }

    let color_mode_len = match read_be_len(reader, 4, &format!("{label} colour-mode length")) {
        Ok(length) => length,
        Err(message) => return DecodeOutcome::Error(message),
    };
    if color_mode_len > 768 {
        return DecodeOutcome::Error(format!("The {label} colour-mode section is malformed."));
    }
    let color_mode_data = match read_exact_vec(
        reader,
        color_mode_len as usize,
        &format!("{label} colour-mode section"),
    ) {
        Ok(data) => data,
        Err(message) => return DecodeOutcome::Error(message),
    };

    let resources_len = match read_be_len(reader, 4, &format!("{label} resources length")) {
        Ok(length) => length,
        Err(message) => return DecodeOutcome::Error(message),
    };
    if resources_len > 128 * 1024 * 1024 {
        return DecodeOutcome::Error(format!(
            "The {label} image-resources section is implausibly large."
        ));
    }
    let resources_start = match reader.stream_position() {
        Ok(position) => position,
        Err(error) => {
            return DecodeOutcome::Error(format!(
                "Could not inspect the {label} image resources: {error}"
            ))
        }
    };
    let section_end = match resources_start.checked_add(resources_len) {
        Some(end) => end,
        None => {
            return DecodeOutcome::Error(format!(
                "The {label} image-resources section length overflows."
            ))
        }
    };

    // 1036 is a JFIF thumbnail and is preferred over the older raw-BGR 1033.
    // Neither is allowed to hide a full merged composite later in the file;
    // both are only fallbacks when that composite is absent or unsupported.
    let mut jfif_preview: Option<RgbaBuffer> = None;
    let mut raw_preview: Option<RgbaBuffer> = None;
    let mut rejected_preview: Option<&'static str> = None;

    while reader
        .stream_position()
        .is_ok_and(|position| position + 12 <= section_end)
    {
        let mut prefix = [0u8; 7];
        if let Err(error) = reader.read_exact(&mut prefix) {
            if jfif_preview.is_some() || raw_preview.is_some() {
                break;
            }
            return DecodeOutcome::Error(format!("The {label} resources are truncated: {error}"));
        }
        if &prefix[0..4] != b"8BIM" {
            if jfif_preview.is_some() || raw_preview.is_some() {
                break;
            }
            return DecodeOutcome::Error(format!(
                "A {label} image resource has an invalid signature."
            ));
        }
        let resource_id = u16::from_be_bytes([prefix[4], prefix[5]]);
        let name_len = prefix[6] as u64;
        if name_len >= 256
            || reader
                .stream_position()
                .ok()
                .and_then(|position| position.checked_add(name_len))
                .is_none_or(|position| position > section_end)
        {
            if jfif_preview.is_some() || raw_preview.is_some() {
                break;
            }
            return DecodeOutcome::Error(format!("The {label} resource name is malformed."));
        }
        if let Err(error) = reader.seek(SeekFrom::Current(name_len as i64)) {
            return DecodeOutcome::Error(format!(
                "The {label} resource name is truncated: {error}"
            ));
        }
        // Pascal name including its length byte is padded to an even length.
        if (1 + name_len) % 2 == 1 {
            if let Err(error) = reader.seek(SeekFrom::Current(1)) {
                return DecodeOutcome::Error(format!(
                    "The {label} resource name padding is truncated: {error}"
                ));
            }
        }
        let size = match read_be_len(reader, 4, &format!("{label} resource size")) {
            Ok(size) => size,
            Err(_) if jfif_preview.is_some() || raw_preview.is_some() => break,
            Err(message) => return DecodeOutcome::Error(message),
        };
        let position = reader.stream_position().unwrap_or(u64::MAX);
        if position.saturating_add(size) > section_end {
            if jfif_preview.is_some() || raw_preview.is_some() {
                break;
            }
            return DecodeOutcome::Error(format!(
                "A {label} image resource extends past its section."
            ));
        }

        if matches!(resource_id, 1033 | 1036) {
            if size > MAX_THUMBNAIL_BYTES as u64 {
                rejected_preview = Some("The embedded preview is too large to use.");
                if reader
                    .seek(SeekFrom::Current((size + size % 2) as i64))
                    .is_err()
                {
                    break;
                }
                continue;
            }
            let data = match read_exact_vec(reader, size as usize, &format!("{label} thumbnail")) {
                Ok(data) => data,
                Err(_) if jfif_preview.is_some() || raw_preview.is_some() => break,
                Err(message) => return DecodeOutcome::Error(message),
            };
            match decode_photoshop_thumbnail(&data) {
                Some(image) if resource_id == 1036 => jfif_preview = Some(image),
                Some(image) => raw_preview = Some(image),
                None => rejected_preview = Some("The embedded preview could not be decoded."),
            }
            if size % 2 == 1 && reader.seek(SeekFrom::Current(1)).is_err() {
                break;
            }
        } else {
            let padded = size + size % 2;
            if let Err(error) = reader.seek(SeekFrom::Current(padded as i64)) {
                if jfif_preview.is_some() || raw_preview.is_some() {
                    break;
                }
                return DecodeOutcome::Error(format!(
                    "A {label} image resource is truncated: {error}"
                ));
            }
        }
    }

    let fallback_preview = jfif_preview.or(raw_preview);
    let file_len = match reader.seek(SeekFrom::End(0)) {
        Ok(length) => length,
        Err(_) => 0,
    };
    let mut composite_failure: Option<String> = None;

    // The merged composite follows the layer-and-mask section. Skip that
    // section by its declared length instead of parsing any layer records.
    let layer_mask_offset = reader
        .seek(SeekFrom::Start(section_end))
        .ok()
        .map(|_| section_end);
    if let Some(layer_mask_offset) = layer_mask_offset {
        let length = read_be_len(
            reader,
            flavor.section_length_size(),
            &format!("{label} layer-and-mask length"),
        );
        if let Ok(layer_mask_len) = length {
            if let Some(composite_offset) = layer_mask_offset
                .checked_add(flavor.section_length_size())
                .and_then(|position| position.checked_add(layer_mask_len))
            {
                if composite_offset
                    .checked_add(2)
                    .is_some_and(|end| end <= file_len)
                    && reader.seek(SeekFrom::Start(composite_offset)).is_ok()
                {
                    match read_photoshop_merged_composite(reader, &header, flavor, &color_mode_data)
                    {
                        Ok(image) => return DecodeOutcome::Ready(image),
                        Err(message) => composite_failure = Some(message),
                    }
                }
            }
        }
    }

    if let Some(image) = fallback_preview {
        return DecodeOutcome::Ready(image);
    }
    if let Some(message) = composite_failure {
        return hint_with(&format!(
            "The full merged {label} composite is not usable in this preview ({message})."
        ));
    }
    let _ = rejected_preview;
    DecodeOutcome::NeedsExportHint(format!(
        "This {label} file has no usable merged composite or embedded composite thumbnail. {EXPORT_HINT}"
    ))
}

/// Decodes one 8-bit merged PSD/PSB composite at up to 8192 px on the long
/// edge. The layer section has already been skipped by the caller.
fn read_photoshop_merged_composite<R: Read + Seek>(
    reader: &mut R,
    header: &PhotoshopHeader,
    flavor: PhotoshopFlavor,
    color_mode_data: &[u8],
) -> Result<RgbaBuffer, String> {
    let label = flavor.label();
    let geometry =
        OutputGeometry::for_image(header.width, header.height).ok_or("unsupported canvas size")?;
    let compression = read_be_u16(reader, &format!("{label} composite compression"))?;
    if compression > 1 {
        return Err(format!("unsupported compression {compression}"));
    }

    // These are the merged composite modes used by Photoshop artwork files.
    // Unsupported modes fail cleanly and let the thumbnail fallback handle it.
    let declared_channels = header.channels as usize;
    let (color_channels, mode) = match header.color_mode {
        1 => (1usize, CompositeMode::Gray),
        2 => (1usize, CompositeMode::Indexed),
        3 => (3usize, CompositeMode::Rgb),
        4 => return Err("unsupported colour mode".to_owned()),
        _ => return Err("unsupported colour mode".to_owned()),
    };
    if declared_channels < color_channels {
        return Err("not enough colour channels".to_owned());
    }
    // One extra channel is the merged transparency plane. Any further spot
    // channels are irrelevant to this preview and are not read at all.
    let channels = declared_channels.min(color_channels + 1);
    if header.color_mode == 2 {
        if header.depth != 8 || color_mode_data.len() < 768 {
            return Err("indexed palette is missing".to_owned());
        }
    }

    let bytes_per_sample = match header.depth {
        8 => 1usize,
        16 => 2usize,
        32 => 4usize,
        _ => return Err(format!("unsupported bit depth {}", header.depth)),
    };
    let row_bytes = usize::try_from(header.width)
        .ok()
        .and_then(|width| width.checked_mul(bytes_per_sample))
        .ok_or("row size overflow")?;

    let mut rgba = vec![0u8; geometry.width as usize * geometry.height as usize * 4];
    // Opaque by default; an explicit alpha channel overwrites it below.
    for pixel in rgba.chunks_exact_mut(4) {
        pixel[3] = 255;
    }

    if compression == 1 {
        let row_count = channels
            .checked_mul(header.height as usize)
            .ok_or("RLE row-count overflow")?;
        let count_size = flavor.rle_count_size() as usize;
        let mut row_lengths = Vec::with_capacity(row_count);
        let mut total = 0u64;
        for _ in 0..row_count {
            let mut raw = [0u8; 4];
            reader
                .read_exact(&mut raw[..count_size])
                .map_err(|error| format!("{label} RLE row table is truncated: {error}"))?;
            let length = if count_size == 2 {
                u64::from(u16::from_be_bytes([raw[0], raw[1]]))
            } else {
                u64::from(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
            };
            if length as usize > MAX_COMPRESSED_ROW_BYTES {
                return Err("RLE row is implausibly large".to_owned());
            }
            total = total
                .checked_add(length)
                .ok_or("RLE compressed size overflow")?;
            row_lengths.push(length as usize);
        }
        if total > 512 * 1024 * 1024 {
            return Err("RLE data is implausibly large".to_owned());
        }
        // RLE rows are consumed one at a time in channel-major order. Rows
        // not selected by a subsampled output are still unpacked (to stay in
        // sync with the stream) but are never stored.
        let mut compressed = Vec::new();
        let mut source_row = vec![0u8; row_bytes];
        for channel in 0..channels {
            let mut next_output_y = 0u32;
            for source_y in 0..header.height {
                let index = channel * header.height as usize + source_y as usize;
                let packed_len = *row_lengths.get(index).ok_or("RLE row table is too short")?;
                compressed.resize(packed_len, 0);
                reader
                    .read_exact(&mut compressed)
                    .map_err(|error| format!("{label} RLE data is truncated: {error}"))?;
                decode_packbits_row(&compressed, &mut source_row, label)?;
                while next_output_y < geometry.height
                    && geometry.source_y(next_output_y) == source_y
                {
                    apply_source_row_channel(
                        &source_row,
                        header.width,
                        bytes_per_sample,
                        mode,
                        color_mode_data,
                        channel,
                        &geometry,
                        next_output_y,
                        &mut rgba,
                    )?;
                    next_output_y += 1;
                }
            }
        }
    } else {
        // Raw composite: channel planes are stored one after another. Only one
        // source row is held at a time; downscaled output skips unneeded rows
        // entirely.
        let mut source_row = vec![0u8; row_bytes];
        for channel in 0..channels {
            let mut next_output_y = 0u32;
            for source_y in 0..header.height {
                reader
                    .read_exact(&mut source_row)
                    .map_err(|error| format!("{label} raw composite is truncated: {error}"))?;
                while next_output_y < geometry.height
                    && geometry.source_y(next_output_y) == source_y
                {
                    apply_source_row_channel(
                        &source_row,
                        header.width,
                        bytes_per_sample,
                        mode,
                        color_mode_data,
                        channel,
                        &geometry,
                        next_output_y,
                        &mut rgba,
                    )?;
                    next_output_y += 1;
                }
            }
        }
    }

    checked_buffer_with_limits(
        geometry.width,
        geometry.height,
        rgba,
        MAX_MERGED_EDGE,
        MAX_MERGED_PIXELS,
    )
    .ok_or_else(|| "merged composite exceeds preview limits".to_owned())
}

fn decode_packbits_row(compressed: &[u8], output: &mut [u8], label: &str) -> Result<(), String> {
    let mut input = 0usize;
    let mut written = 0usize;
    while written < output.len() {
        let control = *compressed
            .get(input)
            .ok_or_else(|| format!("{label} PackBits row ended early"))?;
        input += 1;
        match control as i8 {
            count @ 0..=127 => {
                let count = count as usize + 1;
                let literal = compressed
                    .get(input..input + count)
                    .ok_or_else(|| format!("{label} PackBits literal run is truncated"))?;
                if written + count > output.len() {
                    return Err(format!("{label} PackBits literal run exceeds its row"));
                }
                output[written..written + count].copy_from_slice(literal);
                input += count;
                written += count;
            }
            -127..=-1 => {
                let count = (-(control as i8) as usize) + 1;
                let value = *compressed
                    .get(input)
                    .ok_or_else(|| format!("{label} PackBits repeat run is truncated"))?;
                input += 1;
                if written + count > output.len() {
                    return Err(format!("{label} PackBits repeat run exceeds its row"));
                }
                output[written..written + count].fill(value);
                written += count;
            }
            -128 => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompositeMode {
    Gray,
    Indexed,
    Rgb,
}

#[allow(clippy::too_many_arguments)]
fn apply_source_row_channel(
    source_row: &[u8],
    source_width: u32,
    bytes_per_sample: usize,
    mode: CompositeMode,
    color_mode_data: &[u8],
    channel: usize,
    geometry: &OutputGeometry,
    output_y: u32,
    rgba: &mut [u8],
) -> Result<(), String> {
    if geometry.scaled() {
        // Only channels that actually contribute to a pixel are converted.
    }
    for output_x in 0..geometry.width {
        let source_x = geometry.source_x(output_x) as usize;
        let sample = sample_to_u8(
            &source_row[source_x * bytes_per_sample..(source_x + 1) * bytes_per_sample],
            bytes_per_sample,
            !matches!(
                (mode, channel),
                (CompositeMode::Gray | CompositeMode::Indexed, 1) | (CompositeMode::Rgb, 3)
            ),
        );
        let index = (output_y as usize * geometry.width as usize + output_x as usize) * 4;
        let pixel = &mut rgba[index..index + 4];
        match mode {
            CompositeMode::Gray => {
                if channel == 0 {
                    pixel[0] = sample;
                    pixel[1] = sample;
                    pixel[2] = sample;
                } else if channel == 1 {
                    pixel[3] = sample;
                }
            }
            CompositeMode::Indexed => {
                if channel == 0 {
                    let palette = (sample as usize).min(color_mode_data.len() / 3 - 1) * 3;
                    pixel[0] = color_mode_data[palette];
                    pixel[1] = color_mode_data[palette + 1];
                    pixel[2] = color_mode_data[palette + 2];
                } else if channel == 1 {
                    pixel[3] = sample;
                }
            }
            CompositeMode::Rgb => match channel {
                0 => pixel[0] = sample,
                1 => pixel[1] = sample,
                2 => pixel[2] = sample,
                3 => pixel[3] = sample,
                _ => {}
            },
        }
    }
    let _ = source_width;
    Ok(())
}

fn sample_to_u8(sample: &[u8], bytes_per_sample: usize, display_gamma: bool) -> u8 {
    match bytes_per_sample {
        1 => sample[0],
        2 => {
            let value = u16::from_be_bytes([sample[0], sample[1]]);
            ((u32::from(value) * 255 + 32_767) / 65_535) as u8
        }
        4 => {
            let value = f32::from_be_bytes([sample[0], sample[1], sample[2], sample[3]]);
            if value.is_finite() {
                let linear = value.clamp(0.0, 1.0);
                if display_gamma {
                    // 32-bit Photoshop composites store linear-light colour.
                    // Convert colour channels to sRGB for screen display;
                    // alpha remains linear.
                    let srgb = if linear <= 0.003_130_8 {
                        12.92 * linear
                    } else {
                        1.055 * linear.powf(1.0 / 2.4) - 0.055
                    };
                    (srgb * 255.0).round() as u8
                } else {
                    (linear * 255.0).round() as u8
                }
            } else if value.is_sign_positive() {
                255
            } else {
                0
            }
        }
        _ => 0,
    }
}

/// Parses the payload of resource 1036 (JFIF thumbnail) or 1033 (old raw BGR
/// thumbnail). The 28-byte thumbnail header is big-endian.
fn decode_photoshop_thumbnail(data: &[u8]) -> Option<RgbaBuffer> {
    if data.len() < 28 {
        return None;
    }
    let format = be_u32(data, 0)?;
    let width = be_u32(data, 4)?;
    let height = be_u32(data, 8)?;
    let width_bytes = be_u32(data, 12)? as usize;
    let compressed_size = be_u32(data, 24)? as usize;

    match format {
        1 => {
            let payload = data.get(28..)?;
            let jpeg_len = if compressed_size > 0 {
                compressed_size.min(payload.len())
            } else {
                payload.len()
            };
            let jpeg = payload.get(..jpeg_len)?;
            let decoded = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).ok()?;
            let rgba = decoded.to_rgba8();
            let (actual_width, actual_height) = rgba.dimensions();
            if width == 0 || height == 0 {
                return None;
            }
            checked_buffer(actual_width, actual_height, rgba.into_raw())
        }
        0 => {
            let width = usize::try_from(width).ok()?;
            let height = usize::try_from(height).ok()?;
            let pixels = width.checked_mul(height)?;
            if width == 0 || height == 0 || pixels > MAX_THUMBNAIL_PIXELS as usize {
                return None;
            }
            if width_bytes < width.checked_mul(3)? {
                return None;
            }
            let raw = data.get(28..28usize.checked_add(width_bytes.checked_mul(height)?)?)?;
            let mut rgba = vec![0u8; pixels.checked_mul(4)?];
            for y in 0..height {
                for x in 0..width {
                    let src = y * width_bytes + x * 3;
                    let dst = (y * width + x) * 4;
                    rgba[dst] = raw[src + 2];
                    rgba[dst + 1] = raw[src + 1];
                    rgba[dst + 2] = raw[src];
                    rgba[dst + 3] = 255;
                }
            }
            checked_buffer(width as u32, height as u32, rgba)
        }
        _ => None,
    }
}

fn decode_photoshop_file(path: &Path, flavor: PhotoshopFlavor) -> DecodeOutcome {
    let file = match super::decode::open_file(path) {
        Ok(file) => file,
        Err(message) => return DecodeOutcome::Error(message),
    };
    decode_photoshop_reader(&mut BufReader::new(file), flavor)
}

/// Extracts the merged composite preview of a Photoshop `.psb` document.
pub fn decode_psb_file(path: &Path) -> DecodeOutcome {
    decode_photoshop_file(path, PhotoshopFlavor::Psb)
}

/// Extracts the merged composite preview of a Photoshop `.psd` document.
pub fn decode_psd_file(path: &Path) -> DecodeOutcome {
    decode_photoshop_file(path, PhotoshopFlavor::Psd)
}

// ---------------------------------------------------------------------------
// PaintTool SAI 2
// ---------------------------------------------------------------------------

const SAI2_MAGIC: &[u8; 16] = b"SAI-CANVAS-TYPE0";
const SAI2_HEADER_LEN: usize = 64;
const SAI2_CHUNK_LEN: usize = 16;
const SAI2_TILE_SIZE: usize = 256;

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let raw = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([raw[0], raw[1]]))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let raw = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sai2ChunkKind {
    Integrated,
    Thumbnail,
}

#[derive(Debug, Clone, Copy)]
struct Sai2Header {
    flags: u32,
    width: u32,
    height: u32,
    chunk_count: u32,
}

impl Sai2Header {
    /// Observed flag bit: the merged image contains an explicit alpha plane
    /// when the low three bits of header byte 17 are clear.
    fn integrated_has_alpha(self) -> bool {
        (self.flags.to_le_bytes()[1] & 7) == 0
    }
}

#[derive(Debug, Clone, Copy)]
struct Sai2Chunk {
    kind: Sai2ChunkKind,
    offset: u64,
    size: u64,
}

fn parse_sai2_header(bytes: &[u8]) -> Result<Sai2Header, String> {
    if bytes.len() < SAI2_HEADER_LEN {
        return Err("The SAI2 header is truncated.".to_owned());
    }
    if &bytes[..16] != SAI2_MAGIC {
        return Err("The SAI2 file has an invalid signature.".to_owned());
    }
    let header = Sai2Header {
        flags: le_u32(bytes, 16).ok_or("SAI2 flags are missing")?,
        width: le_u32(bytes, 20).ok_or("SAI2 width is missing")?,
        height: le_u32(bytes, 24).ok_or("SAI2 height is missing")?,
        chunk_count: le_u32(bytes, 32).ok_or("SAI2 chunk count is missing")?,
    };
    if header.width == 0 || header.height == 0 {
        return Err("The SAI2 document declares an empty canvas.".to_owned());
    }
    if header.width > 300_000 || header.height > 300_000 {
        return Err("The SAI2 document declares an implausible canvas size.".to_owned());
    }
    if u64::from(header.width) * u64::from(header.height) > u64::from(u32::MAX) * 64 {
        return Err("The SAI2 canvas dimensions overflow.".to_owned());
    }
    Ok(header)
}

fn parse_sai2_chunks<R: Read + Seek>(
    reader: &mut R,
    header: Sai2Header,
    file_len: u64,
) -> Result<Vec<Sai2Chunk>, String> {
    let count = usize::try_from(header.chunk_count).map_err(|_| "SAI2 chunk count is invalid")?;
    let table_bytes = count
        .checked_mul(SAI2_CHUNK_LEN)
        .ok_or("SAI2 table overflow")?;
    let table_end = SAI2_HEADER_LEN
        .checked_add(table_bytes)
        .ok_or("SAI2 table overflow")? as u64;
    if table_end > file_len {
        return Err("The SAI2 chunk table is truncated.".to_owned());
    }
    let mut raw_entries = Vec::with_capacity(count);
    let mut table = vec![0u8; table_bytes];
    reader
        .seek(SeekFrom::Start(SAI2_HEADER_LEN as u64))
        .and_then(|_| reader.read_exact(&mut table))
        .map_err(|error| format!("Could not read the SAI2 chunk table: {error}"))?;
    for index in 0..count {
        let offset = index * SAI2_CHUNK_LEN;
        let offset_u64 = le_u64(&table, offset + 8).ok_or("SAI2 chunk offset is missing")?;
        let tag = table
            .get(offset..offset + 4)
            .ok_or("SAI2 chunk tag is missing")?;
        if offset_u64 < table_end || offset_u64 > file_len {
            return Err("A SAI2 chunk offset lies outside the file.".to_owned());
        }
        if let Some((_, previous)) = raw_entries.last() {
            if offset_u64 < *previous {
                return Err("The SAI2 chunk table is not ordered by offset.".to_owned());
            }
        }
        raw_entries.push((tag.to_vec(), offset_u64));
    }
    let mut chunks = Vec::new();
    for index in 0..count {
        let (tag, offset_u64) = &raw_entries[index];
        let kind = match tag.as_slice() {
            b"intg" => Some(Sai2ChunkKind::Integrated),
            b"thum" => Some(Sai2ChunkKind::Thumbnail),
            _ => None,
        };
        if let Some(kind) = kind {
            let end = raw_entries
                .get(index + 1)
                .map(|(_, next)| *next)
                .unwrap_or(file_len);
            chunks.push(Sai2Chunk {
                kind,
                offset: *offset_u64,
                size: end - *offset_u64,
            });
        }
    }
    Ok(chunks)
}

/// Decodes a PaintTool SAI 2 document from a native `File`.
///
/// The lossless `intg` DPCM merged image is preferred at up to 8192 px along
/// its longer edge; if it is unavailable or malformed, the `thum` JSSF
/// thumbnail is rebuilt into a baseline JPEG and decoded as a fallback.
pub fn decode_sai2_file(path: &Path) -> DecodeOutcome {
    let file = match super::decode::open_file(path) {
        Ok(file) => file,
        Err(message) => return DecodeOutcome::Error(message),
    };
    decode_sai2_reader(&mut BufReader::new(file))
}

fn decode_sai2_reader<R: Read + Seek>(reader: &mut R) -> DecodeOutcome {
    let file_len = match reader.seek(SeekFrom::End(0)) {
        Ok(length) => length,
        Err(error) => {
            return DecodeOutcome::Error(format!("Could not inspect the SAI2 file: {error}"))
        }
    };
    let mut header_bytes = [0u8; SAI2_HEADER_LEN];
    if let Err(error) = reader
        .seek(SeekFrom::Start(0))
        .and_then(|_| reader.read_exact(&mut header_bytes))
    {
        return DecodeOutcome::Error(format!("Could not read the SAI2 header: {error}"));
    }
    let header = match parse_sai2_header(&header_bytes) {
        Ok(header) => header,
        Err(message) => return DecodeOutcome::Error(message),
    };
    let chunks = match parse_sai2_chunks(reader, header, file_len) {
        Ok(chunks) => chunks,
        Err(message) => return DecodeOutcome::Error(message),
    };

    let mut failure: Option<String> = None;
    for chunk in chunks
        .iter()
        .filter(|chunk| chunk.kind == Sai2ChunkKind::Integrated)
    {
        match decode_sai2_integrated(reader, *chunk, header) {
            Ok(image) => return DecodeOutcome::Ready(image),
            Err(error) => {
                failure = Some(format!(
                    "The lossless merged SAI2 image could not be decoded ({error})."
                ));
            }
        }
    }
    for chunk in chunks
        .iter()
        .filter(|chunk| chunk.kind == Sai2ChunkKind::Thumbnail)
    {
        match decode_sai2_thumbnail(reader, *chunk) {
            Ok(image) => return DecodeOutcome::Ready(image),
            Err(_) => {
                failure
                    .get_or_insert_with(|| "The SAI2 thumbnail could not be decoded.".to_owned());
            }
        }
    }
    if let Some(reason) = failure {
        hint_with(&reason)
    } else {
        hint_with("This SAI2 document has no merged image or thumbnail chunk.")
    }
}

fn decode_sai2_integrated<R: Read + Seek>(
    reader: &mut R,
    chunk: Sai2Chunk,
    header: Sai2Header,
) -> Result<RgbaBuffer, String> {
    let geometry = OutputGeometry::for_image(header.width, header.height)
        .ok_or("unsupported SAI2 canvas size")?;
    let width = header.width as usize;
    let height = header.height as usize;
    let tiles_x = width.div_ceil(SAI2_TILE_SIZE);
    let tiles_y = height.div_ceil(SAI2_TILE_SIZE);
    if tiles_x > u8::MAX as usize || tiles_y > u8::MAX as usize {
        return Err("too many SAI2 tiles".to_owned());
    }
    let tile_count = tiles_x
        .checked_mul(tiles_y)
        .ok_or("SAI2 tile count overflow")?;
    let table_end = 4usize
        .checked_add(
            tile_count
                .checked_mul(4)
                .ok_or("SAI2 tile table overflow")?,
        )
        .ok_or("SAI2 tile table overflow")?;
    if chunk.size < table_end as u64 {
        return Err("SAI2 DPCM tile table is truncated".to_owned());
    }
    let chunk_start = chunk.offset;
    reader
        .seek(SeekFrom::Start(chunk_start))
        .map_err(|error| format!("Could not seek to the SAI2 merged image: {error}"))?;
    let mut prefix = [0u8; 4];
    reader
        .read_exact(&mut prefix)
        .map_err(|error| format!("Could not read the SAI2 image tag: {error}"))?;
    if &prefix != b"dpcm" {
        return Err("unsupported SAI2 merged image encoding".to_owned());
    }
    let mut size_bytes = vec![0u8; tile_count * 4];
    reader
        .read_exact(&mut size_bytes)
        .map_err(|error| format!("Could not read SAI2 tile sizes: {error}"))?;
    let mut tile_sizes = Vec::with_capacity(tile_count);
    let mut total_tile_bytes = 0u64;
    for index in 0..tile_count {
        let size = le_u32(&size_bytes, index * 4).ok_or("SAI2 tile size is missing")? as usize;
        if size < 2 || size > MAX_SAI2_TILE_BYTES {
            return Err("SAI2 tile size is outside the supported range".to_owned());
        }
        total_tile_bytes = total_tile_bytes
            .checked_add(size as u64)
            .ok_or("SAI2 tile size overflow")?;
        tile_sizes.push(size);
    }
    let row_markers = (tiles_y as u64)
        .checked_mul(2)
        .ok_or("SAI2 row-marker overflow")?;
    if total_tile_bytes
        .checked_add(row_markers)
        .and_then(|length| length.checked_add(table_end as u64))
        .is_none_or(|needed| needed > chunk.size)
    {
        return Err("SAI2 DPCM tile data is truncated".to_owned());
    }

    let input_channels = if header.integrated_has_alpha() {
        4usize
    } else {
        3usize
    };
    let mut rgba = vec![0u8; geometry.width as usize * geometry.height as usize * 4];
    let mut source_row = vec![[0u8; 4]; SAI2_TILE_SIZE];
    let mut previous_row = vec![[0u8; 4]; SAI2_TILE_SIZE];
    let mut deltas = [0i16; SAI2_TILE_SIZE * 4];
    let mut tile_data = Vec::new();

    for tile_y in 0..tiles_y {
        let tile_height = (height - tile_y * SAI2_TILE_SIZE).min(SAI2_TILE_SIZE);
        for tile_x in 0..tiles_x {
            let tile_size = tile_sizes[tile_y * tiles_x + tile_x];
            tile_data.resize(tile_size, 0);
            reader
                .read_exact(&mut tile_data)
                .map_err(|error| format!("SAI2 tile data is truncated: {error}"))?;
            let marker = le_u16(&tile_data, 0).ok_or("SAI2 tile marker is missing")?;
            // Observed SAI2 files put the tile column in the high byte and
            // varying informational bits in the low byte. Only the column is
            // structural.
            if (marker >> 8) as usize != tile_x {
                return Err("unexpected SAI2 tile marker".to_owned());
            }
            let mut compressed = &tile_data[2..];
            previous_row.fill([0u8; 4]);
            let tile_width = (width - tile_x * SAI2_TILE_SIZE).min(SAI2_TILE_SIZE);
            for row in 0..tile_height {
                let consumed = decode_sai2_delta_row(
                    compressed,
                    &mut deltas[..tile_width * 4],
                    tile_width,
                    input_channels,
                )?;
                compressed = compressed
                    .get(consumed..)
                    .ok_or("SAI2 row consumed beyond its tile")?;
                reconstruct_sai2_row(
                    &deltas[..tile_width * 4],
                    &previous_row[..tile_width],
                    &mut source_row[..tile_width],
                    input_channels,
                );
                let source_y = tile_y * SAI2_TILE_SIZE + row;
                for output_y in 0..geometry.height {
                    if geometry.source_y(output_y) != source_y as u32 {
                        continue;
                    }
                    for output_x in 0..geometry.width {
                        let source_x = geometry.source_x(output_x) as usize;
                        if source_x < tile_x * SAI2_TILE_SIZE
                            || source_x >= tile_x * SAI2_TILE_SIZE + tile_width
                        {
                            continue;
                        }
                        let bgra = source_row[source_x - tile_x * SAI2_TILE_SIZE];
                        let index =
                            (output_y as usize * geometry.width as usize + output_x as usize) * 4;
                        rgba[index] = bgra[2];
                        rgba[index + 1] = bgra[1];
                        rgba[index + 2] = bgra[0];
                        rgba[index + 3] = bgra[3];
                    }
                }
                previous_row[..tile_width].copy_from_slice(&source_row[..tile_width]);
            }
            if !compressed.is_empty() {
                return Err("SAI2 tile has unused compressed bytes".to_owned());
            }
        }
        let mut marker_bytes = [0u8; 2];
        reader
            .read_exact(&mut marker_bytes)
            .map_err(|error| format!("SAI2 tile-row marker is truncated: {error}"))?;
        let marker = u16::from_le_bytes(marker_bytes);
        if (marker >> 8) as usize != tiles_x {
            return Err("unexpected SAI2 tile-row marker".to_owned());
        }
    }

    checked_buffer_with_limits(
        geometry.width,
        geometry.height,
        rgba,
        MAX_MERGED_EDGE,
        MAX_MERGED_PIXELS,
    )
    .ok_or_else(|| "SAI2 merged image exceeds preview limits".to_owned())
}

fn decode_sai2_delta_row(
    compressed: &[u8],
    deltas: &mut [i16],
    pixel_count: usize,
    input_channels: usize,
) -> Result<usize, String> {
    if deltas.len() != pixel_count * 4 || !(3..=4).contains(&input_channels) {
        return Err("invalid SAI2 row geometry".to_owned());
    }
    // Opcode 15 represents a run of zero deltas; clear the caller's reusable
    // row buffer so a previous row can never leak through those runs.
    deltas.fill(0);
    let mut bits = LsbBits::new(compressed);
    for channel in 0..input_channels {
        let mut written = 0usize;
        while written < pixel_count {
            let mut zero_prefix = 0usize;
            while bits.read_bit()? == 0 {
                zero_prefix += 1;
                if zero_prefix > 7 {
                    return Err("SAI2 RLE opcode exceeds 15".to_owned());
                }
            }
            let opcode = zero_prefix * 2 + usize::from(bits.read_bit()?);
            match opcode {
                0 => {
                    deltas[written * 4 + channel] = 0;
                    written += 1;
                }
                1..=14 => {
                    let low = bits.read_bits(opcode)? as u32;
                    let negative = bits.read_bit()? != 0;
                    let magnitude = ((1u32 << opcode) | low) - 1;
                    let magnitude = i16::try_from(magnitude)
                        .map_err(|_| "SAI2 delta exceeds signed 16-bit range")?;
                    deltas[written * 4 + channel] = if negative { -magnitude } else { magnitude };
                    written += 1;
                }
                15 => {
                    let run = bits.read_bits(7)? as usize + 8;
                    if run > pixel_count - written {
                        return Err("SAI2 zero run exceeds its row".to_owned());
                    }
                    written += run;
                }
                _ => return Err("invalid SAI2 RLE opcode".to_owned()),
            }
        }
    }
    Ok(bits.bytes_consumed())
}

fn reconstruct_sai2_row(
    deltas: &[i16],
    previous_row: &[[u8; 4]],
    output: &mut [[u8; 4]],
    input_channels: usize,
) {
    let mut sums = [0u16; 4];
    let mut previous_above = [0u16; 4];
    for (x, pixel) in output.iter_mut().enumerate() {
        for channel in 0..4 {
            let above = u16::from(previous_row[x][channel]);
            // This mirrors the observed 16-bit prediction: add the row above,
            // subtract its left neighbour, saturate at 255, then add the RLE
            // delta. The low byte is the saved 8-bit BGRA sample.
            let predicted = sums[channel]
                .wrapping_add(above)
                .saturating_sub(previous_above[channel])
                .saturating_add(0xFF00)
                .saturating_sub(0xFF00);
            let delta = if channel < input_channels {
                deltas[x * 4 + channel] as u16
            } else {
                0
            };
            sums[channel] = predicted.wrapping_add(delta);
            pixel[channel] = sums[channel].min(255) as u8;
            previous_above[channel] = above;
        }
        if input_channels == 3 {
            pixel[3] = 255;
        }
    }
}

struct LsbBits<'a> {
    input: &'a [u8],
    bit_offset: usize,
}

impl<'a> LsbBits<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            bit_offset: 0,
        }
    }

    fn read_bit(&mut self) -> Result<u8, String> {
        let byte = *self
            .input
            .get(self.bit_offset / 8)
            .ok_or("SAI2 RLE bitstream is truncated")?;
        let bit = (byte >> (self.bit_offset % 8)) & 1;
        self.bit_offset += 1;
        Ok(bit)
    }

    fn read_bits(&mut self, count: usize) -> Result<u16, String> {
        let mut value = 0u16;
        for shift in 0..count {
            value |= u16::from(self.read_bit()?) << shift;
        }
        Ok(value)
    }

    fn bytes_consumed(&self) -> usize {
        self.bit_offset.div_ceil(8)
    }
}

fn decode_sai2_thumbnail<R: Read + Seek>(
    reader: &mut R,
    chunk: Sai2Chunk,
) -> Result<RgbaBuffer, String> {
    // A JSSF blob is an 18-byte header plus a headerless baseline JPEG
    // entropy stream. Refuse oversized blobs before buffering one.
    if chunk.size > 64 * 1024 * 1024 {
        return Err("SAI2 thumbnail blob is too large".to_owned());
    }
    let mut data = vec![0u8; chunk.size as usize];
    reader
        .seek(SeekFrom::Start(chunk.offset))
        .and_then(|_| reader.read_exact(&mut data))
        .map_err(|error| format!("Could not read the SAI2 thumbnail: {error}"))?;
    if data.get(8..12) != Some(b"jssf") {
        return Err("unsupported SAI2 thumbnail encoding".to_owned());
    }
    let jssf_width = le_u16(&data, 12).ok_or("SAI2 thumbnail width is missing")?;
    let jssf_height = le_u16(&data, 14).ok_or("SAI2 thumbnail height is missing")?;
    let jssf_channels = le_u16(&data, 16).ok_or("SAI2 thumbnail channel count is missing")?;
    let jpeg = sai2_jssf_to_jpeg(
        &data[18..],
        u32::from(jssf_width),
        u32::from(jssf_height),
        jssf_channels as usize,
    )?;
    let decoded = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
        .map_err(|error| format!("Could not decode the SAI2 thumbnail: {error}"))?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    checked_buffer(width, height, rgba.into_raw())
        .ok_or_else(|| "The SAI2 thumbnail has invalid or excessive dimensions.".to_owned())
}

/// Standard JPEG Annex-K Huffman tables, emitted for the reconstructed JSSF
/// stream. `jssf_channels` switches the chroma tables on for colour previews.
const JPEG_DC_LUMA: &[u8] = &[
    0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
];
const JPEG_AC_LUMA: &[u8] = &[
    0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D,
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];
const JPEG_DC_CHROMA: &[u8] = &[
    0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
];
const JPEG_AC_CHROMA: &[u8] = &[
    0x00, 0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77,
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

fn jpeg_push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// Rebuilds a standard baseline JPEG around the headerless JSSF entropy data.
/// SAI2 stores one restart interval per 8-pixel MCU row, each row prefixed by
/// its little-endian byte count. Re-emitting those rows with `RSTn` markers
/// lets the normal JPEG decoder handle the image.
fn sai2_jssf_to_jpeg(
    payload: &[u8],
    width: u32,
    height: u32,
    channels: usize,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || width > 65_535 || height > 65_535 {
        return Err("The SAI2 thumbnail has invalid dimensions.".to_owned());
    }
    if !matches!(channels, 1 | 3) {
        return Err("The SAI2 thumbnail has an unsupported channel count.".to_owned());
    }
    let header_len = 64 + if channels > 1 { 64 } else { 0 };
    if payload.len() < header_len {
        return Err("The SAI2 JSSF thumbnail header is truncated.".to_owned());
    }
    let (luma_quant, chroma_quant) = payload.split_at(64);
    let mut out = Vec::with_capacity(payload.len() + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]); // SOI

    // DQT
    jpeg_push_u16(&mut out, 0xFFDB);
    jpeg_push_u16(&mut out, (if channels > 1 { 65u16 } else { 0 }) + 67);
    out.push(0x00);
    out.extend_from_slice(luma_quant);
    if channels > 1 {
        out.push(0x01);
        out.extend_from_slice(&chroma_quant[..64]);
    }

    // DHT
    let huffman_len = 2
        + JPEG_DC_LUMA.len()
        + JPEG_AC_LUMA.len()
        + if channels > 1 {
            JPEG_DC_CHROMA.len() + JPEG_AC_CHROMA.len()
        } else {
            0
        };
    jpeg_push_u16(&mut out, 0xFFC4);
    jpeg_push_u16(&mut out, huffman_len as u16);
    out.push(0x00);
    out.extend_from_slice(JPEG_DC_LUMA);
    out.push(0x10);
    out.extend_from_slice(JPEG_AC_LUMA);
    if channels > 1 {
        out.push(0x01);
        out.extend_from_slice(JPEG_DC_CHROMA);
        out.push(0x11);
        out.extend_from_slice(JPEG_AC_CHROMA);
    }

    // SOF0: each component uses 1x1 sampling; the JSSF stream is not
    // subsampled and keeps the full-size planes for every channel.
    jpeg_push_u16(&mut out, 0xFFC0);
    jpeg_push_u16(&mut out, (8 + channels * 3) as u16);
    out.push(8);
    jpeg_push_u16(&mut out, height as u16);
    jpeg_push_u16(&mut out, width as u16);
    out.push(channels as u8);
    for channel in 0..channels {
        out.push((channel + 1) as u8);
        out.push(0x11);
        out.push(u8::from(channel != 0));
    }

    // DRI: MCU columns per restart interval.
    jpeg_push_u16(&mut out, 0xFFDD);
    jpeg_push_u16(&mut out, 4);
    jpeg_push_u16(&mut out, width.div_ceil(8).min(65_535) as u16);

    // SOS
    jpeg_push_u16(&mut out, 0xFFDA);
    jpeg_push_u16(&mut out, (6 + channels * 2) as u16);
    out.push(channels as u8);
    for channel in 0..channels {
        out.push((channel + 1) as u8);
        out.push(if channel == 0 { 0x00 } else { 0x11 });
    }
    out.extend_from_slice(&[0x00, 0x3F, 0x00]);

    let mut entropy = payload
        .get(header_len..)
        .ok_or("The SAI2 JSSF thumbnail has no entropy data.")?;
    let mcu_rows = (height as usize).div_ceil(8);
    for row in 0..mcu_rows {
        let row_len = entropy
            .get(0..2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]) as usize)
            .ok_or("The SAI2 JSSF row table is truncated.")?;
        entropy = entropy
            .get(2..)
            .ok_or("The SAI2 JSSF row table is truncated.")?;
        let row_data = entropy
            .get(..row_len)
            .ok_or("The SAI2 JSSF entropy row is truncated.")?;
        entropy = &entropy[row_len..];
        out.extend_from_slice(row_data);
        if row + 1 < mcu_rows {
            out.extend_from_slice(&[0xFF, 0xD0 | (row & 7) as u8]);
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn jpeg_rgb(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x * 50) as u8, (y * 60) as u8, 120])
        });
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, ImageFormat::Jpeg)
            .unwrap();
        cursor.into_inner()
    }

    fn ps_thumbnail(jpeg: Option<&[u8]>, raw_bgr: Option<(u32, u32, &[u8])>) -> Vec<u8> {
        let mut resources = Vec::new();
        if let Some(jpeg) = jpeg {
            let mut data = Vec::new();
            data.extend_from_slice(&1u32.to_be_bytes());
            data.extend_from_slice(&2u32.to_be_bytes());
            data.extend_from_slice(&2u32.to_be_bytes());
            data.extend_from_slice(&6u32.to_be_bytes());
            data.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
            data.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
            data.extend_from_slice(&24u16.to_be_bytes());
            data.extend_from_slice(&1u16.to_be_bytes());
            data.extend_from_slice(jpeg);
            resources.extend_from_slice(b"8BIM");
            resources.extend_from_slice(&1036u16.to_be_bytes());
            resources.extend_from_slice(&[0, 0]);
            resources.extend_from_slice(&(data.len() as u32).to_be_bytes());
            resources.extend_from_slice(&data);
            if data.len() % 2 == 1 {
                resources.push(0);
            }
        }
        if let Some((width, height, raw)) = raw_bgr {
            let mut data = Vec::new();
            let width_bytes = width * 3;
            data.extend_from_slice(&0u32.to_be_bytes());
            data.extend_from_slice(&width.to_be_bytes());
            data.extend_from_slice(&height.to_be_bytes());
            data.extend_from_slice(&width_bytes.to_be_bytes());
            data.extend_from_slice(&(width_bytes * height + 2).to_be_bytes());
            data.extend_from_slice(&(width_bytes * height + 2).to_be_bytes());
            data.extend_from_slice(&24u16.to_be_bytes());
            data.extend_from_slice(&1u16.to_be_bytes());
            data.extend_from_slice(raw);
            data.extend_from_slice(&0u16.to_be_bytes());
            resources.extend_from_slice(b"8BIM");
            resources.extend_from_slice(&1033u16.to_be_bytes());
            resources.extend_from_slice(&[0, 0]);
            resources.extend_from_slice(&(data.len() as u32).to_be_bytes());
            resources.extend_from_slice(&data);
        }

        let mut file = Vec::new();
        file.extend_from_slice(b"8BPS");
        file.extend_from_slice(&2u16.to_be_bytes());
        file.extend_from_slice(&[0u8; 6]);
        file.extend_from_slice(&3u16.to_be_bytes());
        file.extend_from_slice(&2u32.to_be_bytes()); // height
        file.extend_from_slice(&3u32.to_be_bytes()); // width
        file.extend_from_slice(&8u16.to_be_bytes());
        file.extend_from_slice(&3u16.to_be_bytes());
        file.extend_from_slice(&0u32.to_be_bytes());
        file.extend_from_slice(&(resources.len() as u32).to_be_bytes());
        file.extend_from_slice(&resources);
        file.extend_from_slice(&0u64.to_be_bytes()); // empty layer-and-mask section
                                                     // No merged image data follows: these tests isolate thumbnail fallback.
        file
    }

    fn psd_from(mut psb: Vec<u8>) -> Vec<u8> {
        psb[4..6].copy_from_slice(&1u16.to_be_bytes());
        psb
    }

    fn psd_with_merged(width: u32, height: u32, depth: u16, merged: &[u8]) -> Vec<u8> {
        let mut file = ps_with_merged(width, height, depth, merged, false);
        let resources_len = be_u32(&file, 30).unwrap() as usize;
        let layer_mask_start = 26 + 4 + 4 + resources_len;
        // PSD uses a 4-byte layer-and-mask length while PSB uses 8 bytes.
        file.drain(layer_mask_start + 4..layer_mask_start + 8);
        file[4..6].copy_from_slice(&1u16.to_be_bytes());
        file
    }

    /// Minimal 8BPS v2 PSD/PSB with a raw merged RGB composite. `row_bytes`
    /// holds the three channel planes concatenated in R, G, B order.
    fn ps_with_merged(
        width: u32,
        height: u32,
        depth: u16,
        merged: &[u8],
        with_thumbnail: bool,
    ) -> Vec<u8> {
        let mut file = Vec::new();
        file.extend_from_slice(b"8BPS");
        file.extend_from_slice(&2u16.to_be_bytes());
        file.extend_from_slice(&[0u8; 6]);
        file.extend_from_slice(&3u16.to_be_bytes());
        file.extend_from_slice(&height.to_be_bytes());
        file.extend_from_slice(&width.to_be_bytes());
        file.extend_from_slice(&depth.to_be_bytes());
        file.extend_from_slice(&3u16.to_be_bytes());
        file.extend_from_slice(&0u32.to_be_bytes());
        // resource block
        let mut resources = Vec::new();
        if with_thumbnail {
            let data = ps_thumbnail(Some(&jpeg_rgb(8, 8)), None);
            let res_len = be_u32(&data, 30).unwrap() as usize;
            let res_start = 34;
            resources.extend_from_slice(&data[res_start..res_start + res_len]);
        }
        file.extend_from_slice(&(resources.len() as u32).to_be_bytes());
        file.extend_from_slice(&resources);
        file.extend_from_slice(&0u64.to_be_bytes()); // layer-and-mask section
        file.extend_from_slice(&0u16.to_be_bytes()); // raw merged composite
        file.extend_from_slice(merged);
        file
    }

    fn sai2_header(width: u32, height: u32, flags: u32, chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut file = vec![0u8; 64 + chunks.len() * 16];
        file[..16].copy_from_slice(SAI2_MAGIC);
        file[16..20].copy_from_slice(&flags.to_le_bytes());
        file[20..24].copy_from_slice(&width.to_le_bytes());
        file[24..28].copy_from_slice(&height.to_le_bytes());
        file[32..36].copy_from_slice(&(chunks.len() as u32).to_le_bytes());
        file[60..64].copy_from_slice(b"norm");
        let mut offset = file.len() as u64;
        for (index, (tag, body)) in chunks.iter().enumerate() {
            let entry = 64 + index * 16;
            file[entry..entry + 4].copy_from_slice(*tag);
            file[entry + 8..entry + 16].copy_from_slice(&offset.to_le_bytes());
            offset += body.len() as u64;
        }
        for (_, body) in chunks {
            file.extend_from_slice(body);
        }
        file
    }

    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        bit_offset: usize,
    }

    impl BitWriter {
        fn bits(&mut self, value: u32, count: usize) {
            for shift in 0..count {
                if self.bit_offset / 8 == self.bytes.len() {
                    self.bytes.push(0);
                }
                self.bytes[self.bit_offset / 8] |=
                    (((value >> shift) & 1) as u8) << (self.bit_offset % 8);
                self.bit_offset += 1;
            }
        }

        fn zero(&mut self) {
            // opcode 0 = no leading zeroes, terminator 1, parity bit 0.
            self.bits(0b01, 2);
        }

        fn value(&mut self, value: i16) {
            if value == 0 {
                self.zero();
                return;
            }
            let magnitude = u32::from(value.unsigned_abs());
            let opcode = (magnitude + 1).ilog2() as usize;
            // opcode prefix = zero_prefix zeroes, then 1, then opcode parity.
            self.bits(0, opcode / 2);
            self.bits(1, 1);
            self.bits((opcode & 1) as u32, 1);
            self.bits(magnitude + 1 - (1 << opcode), opcode);
            self.bits(u32::from(value.is_negative()), 1);
        }
    }

    /// Builds a one-tile SAI2 dpcm body for a uniform BGRA colour. Each row
    /// has its exact byte-aligned RLE stream followed by the tile/row markers.
    fn sai2_uniform_dpcm(width: u32, height: u32, flags: u32, bgra: [u8; 4]) -> Vec<u8> {
        let channels = if flags.to_le_bytes()[1] & 7 == 0 {
            4
        } else {
            3
        };
        let mut tile = Vec::new();
        tile.extend_from_slice(&0u16.to_le_bytes()); // tile column 0
        for row_index in 0..height {
            let mut row = BitWriter::default();
            for channel in 0..channels {
                for x in 0..width {
                    let delta = if row_index == 0 && x == 0 {
                        i16::from(bgra[channel])
                    } else {
                        0
                    };
                    row.value(delta);
                }
            }
            tile.extend_from_slice(&row.bytes);
        }
        let mut body = b"dpcm".to_vec();
        body.extend_from_slice(&(tile.len() as u32).to_le_bytes());
        body.extend_from_slice(&tile);
        body.extend_from_slice(&0x0100u16.to_le_bytes()); // one tile column
        body
    }

    #[test]
    fn psb_prefers_the_full_merged_composite_over_its_small_thumbnail() {
        let merged = [
            255, 0, 0, 0, // 2x2 RGB, R plane
            0, 255, 0, 0, // G plane
            0, 0, 255, 255, // B plane
        ];
        let file = ps_with_merged(2, 2, 8, &merged, true);
        let DecodeOutcome::Ready(image) =
            decode_photoshop_reader(&mut Cursor::new(file), PhotoshopFlavor::Psb)
        else {
            panic!("a PSB with a merged composite must decode at full resolution");
        };
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(&image.rgba[..8], &[255, 0, 0, 255, 0, 255, 0, 255]);
        assert_eq!(&image.rgba[8..], &[0, 0, 255, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn psb_reads_raw_rle_and_sixteen_bit_merged_composites() {
        // 3x1 RGB RLE rows: PackBits literal of three bytes per channel.
        let raw = [10, 20, 30, 40, 50, 60, 70, 80, 90];
        // Rebuild from scratch so the compression marker sits before RLE.
        let mut rle = ps_with_merged(3, 1, 8, &[], false);
        rle.truncate(rle.len() - 2);
        rle.extend_from_slice(&1u16.to_be_bytes());
        for _ in 0..3 {
            rle.extend_from_slice(&4u32.to_be_bytes()); // PSB row count is u32
        }
        for row in raw.chunks_exact(3) {
            rle.extend_from_slice(&[2, row[0], row[1], row[2]]);
        }
        let DecodeOutcome::Ready(image) =
            decode_photoshop_reader(&mut Cursor::new(rle), PhotoshopFlavor::Psb)
        else {
            panic!("a RLE PSB composite must decode");
        };
        assert_eq!((image.width, image.height), (3, 1));
        assert_eq!(
            &image.rgba,
            &[10, 40, 70, 255, 20, 50, 80, 255, 30, 60, 90, 255]
        );

        // 2x1 16-bit RGB raw: samples are scaled to 8 bits.
        let mut sixteen = Vec::new();
        for value in [0u16, 0x8000, 0xFFFF, 0x4000, 0x8000, 0xC000] {
            sixteen.extend_from_slice(&value.to_be_bytes());
        }
        let file = ps_with_merged(2, 1, 16, &sixteen, false);
        let DecodeOutcome::Ready(image) =
            decode_photoshop_reader(&mut Cursor::new(file), PhotoshopFlavor::Psb)
        else {
            panic!("a 16-bit PSB merged composite must decode");
        };
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(&image.rgba[..4], &[0, 255, 128, 255]);
        assert_eq!(&image.rgba[4..8], &[128, 64, 191, 255]);
    }

    #[test]
    fn psb_thumbnail_fallbacks_missing_hints_and_flavor_checks_still_work() {
        let jpeg = jpeg_rgb(32, 24);
        let file = ps_thumbnail(Some(&jpeg), None);
        let DecodeOutcome::Ready(image) =
            decode_photoshop_reader(&mut Cursor::new(file), PhotoshopFlavor::Psb)
        else {
            panic!("a PSB with resource 1036 must provide its fallback preview");
        };
        assert_eq!((image.width, image.height), (32, 24));

        let raw = ps_thumbnail(None, Some((2, 1, &[10, 20, 30, 40, 50, 60])));
        let DecodeOutcome::Ready(image) =
            decode_photoshop_reader(&mut Cursor::new(raw), PhotoshopFlavor::Psb)
        else {
            panic!("resource 1033 is a valid fallback preview");
        };
        assert_eq!(&image.rgba[..8], &[30, 20, 10, 255, 60, 50, 40, 255]);

        let no_thumbnail = ps_thumbnail(None, None);
        assert!(matches!(
            decode_photoshop_reader(&mut Cursor::new(no_thumbnail), PhotoshopFlavor::Psb),
            DecodeOutcome::NeedsExportHint(_)
        ));
        let psb_as_psd = ps_thumbnail(Some(&jpeg_rgb(8, 8)), None);
        assert!(matches!(
            decode_photoshop_reader(&mut Cursor::new(psb_as_psd), PhotoshopFlavor::Psd),
            DecodeOutcome::Error(_)
        ));
        assert!(matches!(
            decode_photoshop_reader(
                &mut Cursor::new(b"not a psb".to_vec()),
                PhotoshopFlavor::Psb
            ),
            DecodeOutcome::Error(_)
        ));
    }

    #[test]
    fn psd_reads_merged_and_legacy_thumbnail_paths_and_the_file_route_is_unicode_safe() {
        let merged = [1, 2, 3, 4, 5, 6];
        let raw = psd_with_merged(2, 1, 8, &merged);
        let DecodeOutcome::Ready(image) =
            decode_photoshop_reader(&mut Cursor::new(raw), PhotoshopFlavor::Psd)
        else {
            panic!("a PSD merged composite must decode");
        };
        assert_eq!(&image.rgba, &[1, 3, 5, 255, 2, 4, 6, 255]);

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("value-lens-psd-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("参考图 (测试) #1.psd");
        std::fs::write(&path, psd_from(ps_thumbnail(Some(&jpeg_rgb(16, 12)), None))).unwrap();
        let outcome = decode_psd_file(&path);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&directory);
        let DecodeOutcome::Ready(image) = outcome else {
            panic!("a PSD behind a Chinese path must expose its embedded preview");
        };
        assert_eq!((image.width, image.height), (16, 12));
    }

    #[test]
    fn sai2_decodes_opaque_and_transparent_dpcm_canvases_tile_markers_and_oversize_fallback() {
        let body = sai2_uniform_dpcm(4, 2, 0x0100, [10, 20, 30, 0]);
        let file = sai2_header(4, 2, 0x0100, &[(b"intg", &body)]);
        let outcome = decode_sai2_reader(&mut Cursor::new(file));
        let DecodeOutcome::Ready(image) = outcome else {
            panic!("a valid SAI2 opaque dpcm image must decode: {outcome:?}");
        };
        assert_eq!((image.width, image.height), (4, 2));
        assert_eq!(&image.rgba[..4], &[30, 20, 10, 255]);
        assert_eq!(&image.rgba[12..16], &[30, 20, 10, 255]);

        let body = sai2_uniform_dpcm(3, 2, 0x2000, [1, 2, 3, 4]);
        let file = sai2_header(3, 2, 0x2000, &[(b"intg", &body)]);
        let outcome = decode_sai2_reader(&mut Cursor::new(file));
        let DecodeOutcome::Ready(image) = outcome else {
            panic!("a valid SAI2 transparent dpcm image must decode: {outcome:?}");
        };
        assert_eq!(&image.rgba[..4], &[3, 2, 1, 4]);
        assert_eq!(&image.rgba[20..24], &[3, 2, 1, 4]);
    }

    #[test]
    fn damaged_or_truncated_project_files_never_panic() {
        let psb = ps_thumbnail(Some(&jpeg_rgb(8, 8)), None);
        for cut in [0, 4, 26, psb.len() / 2, psb.len() - 1] {
            let sample = psb[..cut.min(psb.len())].to_vec();
            assert!(matches!(
                decode_photoshop_reader(&mut Cursor::new(sample), PhotoshopFlavor::Psb),
                DecodeOutcome::Error(_)
                    | DecodeOutcome::NeedsExportHint(_)
                    | DecodeOutcome::Ready(_)
            ));
        }
        let psd = psd_from(ps_thumbnail(Some(&jpeg_rgb(8, 8)), None));
        for cut in [0, 4, 26, psd.len() / 2, psd.len() - 1] {
            let sample = psd[..cut.min(psd.len())].to_vec();
            assert!(matches!(
                decode_photoshop_reader(&mut Cursor::new(sample), PhotoshopFlavor::Psd),
                DecodeOutcome::Error(_)
                    | DecodeOutcome::NeedsExportHint(_)
                    | DecodeOutcome::Ready(_)
            ));
        }
        let body = sai2_uniform_dpcm(4, 2, 0x0100, [10, 20, 30, 0]);
        let sai2 = sai2_header(4, 2, 0x0100, &[(b"intg", &body)]);
        for cut in [0, 4, 15, 63, 64, 80, 90, sai2.len() - 1] {
            let sample = sai2[..cut.min(sai2.len())].to_vec();
            assert!(matches!(
                decode_sai2_reader(&mut Cursor::new(sample)),
                DecodeOutcome::Error(_)
                    | DecodeOutcome::NeedsExportHint(_)
                    | DecodeOutcome::Ready(_)
            ));
        }
    }
}
