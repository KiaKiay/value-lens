//! Embeds the Windows application resources without requiring `rc.exe`.
//!
//! The project is built with the portable `rust-lld` + xwin SDK setup and has
//! no Resource Compiler available.  Windows still needs a real PE resource
//! tree for the designed application icon and for the `asInvoker` manifest
//! that keeps the process out of the UAC elevation path.  This build script
//! assembles that tree (RT_ICON, RT_GROUP_ICON, RT_VERSION, RT_MANIFEST) and
//! writes a tiny COFF object whose `.rsrc` section is handed to the linker.
//! It uses only the Rust standard library and is a no-op off Windows.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

const LANGUAGE_EN_US: u32 = 0x0409;
const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;
const RT_MANIFEST: u32 = 24;
const ICON_SIZES: [u16; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/value-lens.exe.manifest");
    println!("cargo:rerun-if-changed=assets/value-lens-256.png");
    for size in ICON_SIZES {
        println!("cargo:rerun-if-changed=assets/value-lens-{size}.png");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest = include_str!("assets/value-lens.exe.manifest");
    let manifest_bytes = manifest
        .strip_prefix('\u{feff}')
        .unwrap_or(manifest)
        .as_bytes()
        .to_vec();

    let mut resources = Vec::new();
    let mut group_members = Vec::new();
    for (index, &size) in ICON_SIZES.iter().enumerate() {
        let bytes = fs::read(format!("assets/value-lens-{size}.png"))
            .unwrap_or_else(|error| panic!("cannot read icon asset {size}px: {error}"));
        let icon_id = index as u16 + 1;
        group_members.push((size, icon_id, bytes.len() as u32));
        resources.push(Resource {
            ty: RT_ICON,
            id: u32::from(icon_id),
            lang: LANGUAGE_EN_US,
            data: bytes,
        });
    }
    resources.push(Resource {
        ty: RT_GROUP_ICON,
        id: 1,
        lang: LANGUAGE_EN_US,
        data: group_icon(&group_members),
    });
    resources.push(Resource {
        ty: RT_VERSION,
        id: 1,
        lang: LANGUAGE_EN_US,
        data: version_info(),
    });
    resources.push(Resource {
        ty: RT_MANIFEST,
        id: 1,
        lang: LANGUAGE_EN_US,
        data: manifest_bytes,
    });

    let (rsrc, relocation_offsets) = resource_section(&resources);
    let object = coff_object_with_rsrc(&rsrc, &relocation_offsets);
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let object_path = out_dir.join("value-lens-resources.obj");
    fs::write(&object_path, object).expect("write resource object");
    // rustc passes every link-arg verbatim to rust-lld; the object is folded
    // into the final PE and its .rsrc section becomes the resource directory.
    println!("cargo:rustc-link-arg={}", object_path.display());
}

struct Resource {
    ty: u32,
    id: u32,
    lang: u32,
    data: Vec<u8>,
}

/// Builds a complete IMAGE_RESOURCE_DIRECTORY tree followed by its data.
///
/// Returns the section bytes and the offsets of the `OffsetToData` fields
/// that the linker must relocate from section-relative offsets to RVAs.
fn resource_section(resources: &[Resource]) -> (Vec<u8>, Vec<u32>) {
    let mut tree: BTreeMap<u32, BTreeMap<u32, BTreeMap<u32, usize>>> = BTreeMap::new();
    for (index, resource) in resources.iter().enumerate() {
        tree.entry(resource.ty)
            .or_default()
            .entry(resource.id)
            .or_default()
            .insert(resource.lang, index);
    }

    let mut buffer = Vec::new();
    buffer.resize(16 + tree.len() * 8, 0);
    write_directory_header(&mut buffer[0..16], tree.len() as u16);
    let mut data_entries = Vec::new();

    for (type_index, (ty, ids)) in tree.iter().enumerate() {
        let type_dir = buffer.len();
        buffer.resize(type_dir + 16 + ids.len() * 8, 0);
        write_directory_header(&mut buffer[type_dir..type_dir + 16], ids.len() as u16);
        write_directory_entry(
            &mut buffer,
            16 + type_index * 8,
            *ty,
            0x8000_0000 | type_dir as u32,
        );

        for (id_index, (id, languages)) in ids.iter().enumerate() {
            let id_dir = buffer.len();
            buffer.resize(id_dir + 16 + languages.len() * 8, 0);
            write_directory_header(&mut buffer[id_dir..id_dir + 16], languages.len() as u16);
            write_directory_entry(
                &mut buffer,
                type_dir + 16 + id_index * 8,
                *id,
                0x8000_0000 | id_dir as u32,
            );

            for (lang_index, (lang, resource_index)) in languages.iter().enumerate() {
                let data_entry = buffer.len();
                buffer.resize(data_entry + 16, 0);
                write_directory_entry(
                    &mut buffer,
                    id_dir + 16 + lang_index * 8,
                    *lang,
                    data_entry as u32,
                );
                data_entries.push((data_entry, *resource_index));
            }
        }
    }

    let mut relocation_offsets = Vec::with_capacity(data_entries.len());
    for (data_entry, resource_index) in data_entries {
        while buffer.len() % 4 != 0 {
            buffer.push(0);
        }
        let data_offset = buffer.len() as u32;
        let data = &resources[resource_index].data;
        buffer.extend_from_slice(data);
        buffer[data_entry..data_entry + 4].copy_from_slice(&data_offset.to_le_bytes());
        buffer[data_entry + 4..data_entry + 8].copy_from_slice(&(data.len() as u32).to_le_bytes());
        // CodePage and Reserved stay zero.
        relocation_offsets.push(data_entry as u32);
    }
    while buffer.len() % 4 != 0 {
        buffer.push(0);
    }
    (buffer, relocation_offsets)
}

fn write_directory_header(destination: &mut [u8], id_entries: u16) {
    // Characteristics, TimeDateStamp, MajorVersion, MinorVersion, Named = 0.
    destination[12..14].copy_from_slice(&0u16.to_le_bytes());
    destination[14..16].copy_from_slice(&id_entries.to_le_bytes());
}

fn write_directory_entry(buffer: &mut [u8], offset: usize, id: u32, target: u32) {
    buffer[offset..offset + 4].copy_from_slice(&id.to_le_bytes());
    buffer[offset + 4..offset + 8].copy_from_slice(&target.to_le_bytes());
}

/// GRPICONDIR + one GRPICONDIRENTRY per RT_ICON image.
fn group_icon(members: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut data = Vec::with_capacity(6 + members.len() * 14);
    data.extend_from_slice(&0u16.to_le_bytes()); // reserved
    data.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    data.extend_from_slice(&(members.len() as u16).to_le_bytes());
    for &(size, id, byte_count) in members {
        let dimension = if size >= 256 { 0 } else { size as u8 };
        data.push(dimension); // width
        data.push(dimension); // height
        data.push(0); // colour count
        data.push(0); // reserved
        data.extend_from_slice(&1u16.to_le_bytes()); // planes
        data.extend_from_slice(&32u16.to_le_bytes()); // bit count
        data.extend_from_slice(&byte_count.to_le_bytes());
        data.extend_from_slice(&id.to_le_bytes());
    }
    data
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn align4(buffer: &mut Vec<u8>) {
    while buffer.len() % 4 != 0 {
        buffer.push(0);
    }
}

/// A version-resource block with a six-byte header and UTF-16 key.
fn version_block(key: &str) -> Vec<u8> {
    let mut block = vec![0u8; 6];
    block.extend_from_slice(&utf16(key));
    align4(&mut block);
    block
}

fn finish_version_block(mut block: Vec<u8>, value_length: u16, value_type: u16) -> Vec<u8> {
    align4(&mut block);
    let length = block.len() as u16;
    block[0..2].copy_from_slice(&length.to_le_bytes());
    block[2..4].copy_from_slice(&value_length.to_le_bytes());
    block[4..6].copy_from_slice(&value_type.to_le_bytes());
    block
}

/// Builds a `VS_VERSION_INFO` block with StringFileInfo and VarFileInfo.
fn version_info() -> Vec<u8> {
    let mut version = version_block("VS_VERSION_INFO");

    let mut fixed = Vec::with_capacity(52);
    fixed.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes());
    fixed.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    for _ in 0..2 {
        fixed.extend_from_slice(&0x0001_0006u32.to_le_bytes()); // 1.6.0.0
        fixed.extend_from_slice(&0u32.to_le_bytes());
    }
    fixed.extend_from_slice(&0x3Fu32.to_le_bytes()); // file flags mask
    fixed.extend_from_slice(&0u32.to_le_bytes()); // file flags
    fixed.extend_from_slice(&0x0004_0004u32.to_le_bytes()); // VOS_NT_WINDOWS32
    fixed.extend_from_slice(&1u32.to_le_bytes()); // VFT_APP
    fixed.extend_from_slice(&[0u8; 12]); // subtype, date MS, date LS
    debug_assert_eq!(fixed.len(), 52);
    version.extend_from_slice(&fixed);
    align4(&mut version);

    let strings = [
        ("CompanyName", "Value Lens"),
        ("FileDescription", "Value Lens"),
        ("FileVersion", "1.6.0.0"),
        ("InternalName", "ValueLens"),
        ("OriginalFilename", "ValueLens.exe"),
        ("ProductName", "Value Lens"),
        ("ProductVersion", "1.6.0.0"),
    ];
    let mut string_table = version_block("040904B0");
    for (name, value) in strings {
        let value_utf16 = utf16(value);
        let mut entry = version_block(name);
        entry.extend_from_slice(&value_utf16);
        // For a String structure wValueLength is measured in UTF-16 words.
        let entry = finish_version_block(entry, (value_utf16.len() / 2) as u16, 1);
        string_table.extend_from_slice(&entry);
    }
    let string_table = finish_version_block(string_table, 0, 1);

    let mut string_file_info = version_block("StringFileInfo");
    string_file_info.extend_from_slice(&string_table);
    let string_file_info = finish_version_block(string_file_info, 0, 1);
    version.extend_from_slice(&string_file_info);

    let mut translation = version_block("Translation");
    translation.extend_from_slice(&0x0409u16.to_le_bytes());
    translation.extend_from_slice(&0x04B0u16.to_le_bytes());
    let translation = finish_version_block(translation, 4, 0);

    let mut var_file_info = version_block("VarFileInfo");
    var_file_info.extend_from_slice(&translation);
    let var_file_info = finish_version_block(var_file_info, 0, 1);
    version.extend_from_slice(&var_file_info);

    finish_version_block(version, 52, 0)
}

/// Minimal AMD64 COFF object with one `.rsrc` section.  The resource data
/// entries carry `IMAGE_REL_AMD64_ADDR32NB` relocations against the section
/// symbol, which is how the final RVAs of the icon/manifest blobs are filled
/// in by rust-lld.
fn coff_object_with_rsrc(section: &[u8], relocation_offsets: &[u32]) -> Vec<u8> {
    let mut object = Vec::new();
    object.extend_from_slice(&0x8664u16.to_le_bytes()); // IMAGE_FILE_MACHINE_AMD64
    object.extend_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    object.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    object.extend_from_slice(&0u32.to_le_bytes()); // PointerToSymbolTable, patched below
    object.extend_from_slice(&0u32.to_le_bytes()); // NumberOfSymbols
    object.extend_from_slice(&0u16.to_le_bytes()); // SizeOfOptionalHeader
    object.extend_from_slice(&0u16.to_le_bytes()); // Characteristics
    debug_assert_eq!(object.len(), 20);

    let mut name = [0u8; 8];
    name[..5].copy_from_slice(b".rsrc");
    object.extend_from_slice(&name);
    object.extend_from_slice(&0u32.to_le_bytes()); // VirtualSize
    object.extend_from_slice(&0u32.to_le_bytes()); // VirtualAddress
    object.extend_from_slice(&(section.len() as u32).to_le_bytes()); // SizeOfRawData
    let raw_pointer_offset = object.len();
    object.extend_from_slice(&0u32.to_le_bytes()); // PointerToRawData, patched below
    let relocation_pointer_offset = object.len();
    object.extend_from_slice(&0u32.to_le_bytes()); // PointerToRelocations, patched below
    object.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    object.extend_from_slice(&(relocation_offsets.len() as u16).to_le_bytes());
    object.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    object.extend_from_slice(&0x4000_0040u32.to_le_bytes()); // INITIALIZED_DATA | MEM_READ
    debug_assert_eq!(object.len(), 60);

    let raw_pointer = object.len() as u32;
    object[raw_pointer_offset..raw_pointer_offset + 4].copy_from_slice(&raw_pointer.to_le_bytes());
    object.extend_from_slice(section);
    while object.len() % 4 != 0 {
        object.push(0);
    }
    let relocation_pointer = object.len() as u32;
    object[relocation_pointer_offset..relocation_pointer_offset + 4]
        .copy_from_slice(&relocation_pointer.to_le_bytes());
    for &virtual_address in relocation_offsets {
        object.extend_from_slice(&virtual_address.to_le_bytes());
        object.extend_from_slice(&0u32.to_le_bytes()); // symbol index: section symbol
        object.extend_from_slice(&0x0003u16.to_le_bytes()); // IMAGE_REL_AMD64_ADDR32NB
    }
    while object.len() % 4 != 0 {
        object.push(0);
    }

    let symbol_table = object.len() as u32;
    object[8..12].copy_from_slice(&symbol_table.to_le_bytes());
    object[12..16].copy_from_slice(&2u32.to_le_bytes()); // section symbol + aux record

    // IMAGE_SYMBOL for the .rsrc section symbol.
    let mut symbol_name = [0u8; 8];
    symbol_name[..5].copy_from_slice(b".rsrc");
    object.extend_from_slice(&symbol_name);
    object.extend_from_slice(&0u32.to_le_bytes()); // Value
    object.extend_from_slice(&1i16.to_le_bytes()); // SectionNumber (1-based)
    object.extend_from_slice(&0u16.to_le_bytes()); // Type
    object.push(3); // IMAGE_SYM_CLASS_STATIC
    object.push(1); // NumberOfAuxSymbols

    // IMAGE_AUX_SYMBOL section definition (18 bytes).
    object.extend_from_slice(&(section.len() as u32).to_le_bytes()); // Length
    object.extend_from_slice(&(relocation_offsets.len() as u16).to_le_bytes());
    object.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    object.extend_from_slice(&0u32.to_le_bytes()); // CheckSum
    object.extend_from_slice(&0i16.to_le_bytes()); // Number
    object.push(0); // Selection
    object.push(0); // bReserved
    object.extend_from_slice(&0i16.to_le_bytes()); // HighNumber
    debug_assert_eq!(object.len() as u32, symbol_table + 36);

    object.extend_from_slice(&0u32.to_le_bytes()); // empty COFF string table
    object
}
