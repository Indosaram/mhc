//! Port of the archive half of pi-eni `core.ts`: the central-directory zip reader used to pull a
//! spell out of a `.skill`/`.zip` container, `readPersonaSource`, and `extractSpellPack`.
//!
//! A hand-rolled reader keeps the dependency surface at `flate2` alone: upstream reads the same two
//! structures (EOCD, then each central-directory record) directly off the buffer.

use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

const MAX_ENTRY_BYTES: usize = 10 * 1024 * 1024;
const EOCD_MAX_SCAN: usize = 22 + 65535;
const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const ZIP_MAGIC: u16 = 0x4b50;

const TEXT_EXTENSIONS: [&str; 3] = [".md", ".markdown", ".txt"];
const PACK_PREFIXES: [&str; 4] = ["spells/", "personas/", "skills/", "./"];

#[derive(Clone, Debug)]
struct ZipEntry {
    name: String,
    method: u16,
    compressed_size: usize,
    uncompressed_size: usize,
    local_offset: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackResult {
    pub written: Vec<String>,
    pub skipped: Vec<String>,
}

fn u16_at(buffer: &[u8], offset: usize) -> Option<u16> {
    let bytes = buffer.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(buffer: &[u8], offset: usize) -> Option<u32> {
    let bytes = buffer.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// A real EOCD lives within the final `22 + 65535` bytes (EOCD plus its comment); scanning the whole
/// buffer would let a stored payload embed a fake signature.
fn find_end_of_central_directory(buffer: &[u8]) -> Option<usize> {
    let last = buffer.len().checked_sub(22)?;
    let floor = buffer.len().saturating_sub(EOCD_MAX_SCAN);
    (floor..=last)
        .rev()
        .find(|offset| u32_at(buffer, *offset) == Some(EOCD_SIGNATURE))
}

fn read_zip_entries(buffer: &[u8]) -> (Vec<ZipEntry>, usize) {
    let Some(eocd) = find_end_of_central_directory(buffer) else {
        return (Vec::new(), 0);
    };
    let Some(count) = u16_at(buffer, eocd + 10) else {
        return (Vec::new(), 0);
    };
    let Some(central_start) = u32_at(buffer, eocd + 16).map(|value| value as usize) else {
        return (Vec::new(), 0);
    };
    let mut entries = Vec::new();
    let mut offset = central_start;
    for _ in 0..count {
        let Some(header) = buffer.get(offset..offset + 46) else {
            break;
        };
        if u32_at(buffer, offset) != Some(CENTRAL_SIGNATURE) {
            break;
        }
        let method = u16_at(buffer, offset + 10).unwrap_or_default();
        let compressed_size = u32_at(buffer, offset + 20).unwrap_or_default() as usize;
        let uncompressed_size = u32_at(buffer, offset + 24).unwrap_or_default() as usize;
        let name_length = u16_at(buffer, offset + 28).unwrap_or_default() as usize;
        let extra_length = u16_at(buffer, offset + 30).unwrap_or_default() as usize;
        let comment_length = u16_at(buffer, offset + 32).unwrap_or_default() as usize;
        let local_offset = u32_at(buffer, offset + 42).unwrap_or_default() as usize;
        let name = match buffer.get(offset + 46..offset + 46 + name_length) {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => break,
        };
        entries.push(ZipEntry {
            name,
            method,
            compressed_size,
            uncompressed_size,
            local_offset,
        });
        let Some(next) = offset
            .checked_add(46 + name_length + extra_length + comment_length)
            .filter(|_| header.len() == 46)
        else {
            break;
        };
        offset = next;
    }
    (entries, central_start)
}

fn inflate_raw(raw: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = flate2::read::DeflateDecoder::new(raw);
    let mut out = Vec::new();
    let mut limited = (&mut decoder).take(MAX_ENTRY_BYTES as u64 + 1);
    limited.read_to_end(&mut out).ok()?;
    (out.len() <= MAX_ENTRY_BYTES).then_some(out)
}

fn read_zip_entry_data(buffer: &[u8], entry: &ZipEntry, central_start: usize) -> Vec<u8> {
    if entry.uncompressed_size > MAX_ENTRY_BYTES || entry.compressed_size > MAX_ENTRY_BYTES {
        return Vec::new();
    }
    let header = entry.local_offset;
    let Some(_) = u32_at(buffer, header) else {
        return Vec::new();
    };
    if u32_at(buffer, header) != Some(LOCAL_SIGNATURE) {
        return Vec::new();
    }
    let name_length = u16_at(buffer, header + 26).unwrap_or_default() as usize;
    let extra_length = u16_at(buffer, header + 28).unwrap_or_default() as usize;
    let start = header + 30 + name_length + extra_length;
    // Entry data must end before the central directory; a lying size header would otherwise swallow
    // adjacent structures as spell text.
    if start
        .checked_add(entry.compressed_size)
        .is_none_or(|end| end > central_start)
    {
        return Vec::new();
    }
    let Some(raw) = buffer.get(start..start + entry.compressed_size) else {
        return Vec::new();
    };
    match entry.method {
        0 => {
            if raw.len() == entry.uncompressed_size {
                raw.to_vec()
            } else {
                Vec::new()
            }
        }
        8 => inflate_raw(raw).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn is_skill_md(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with("skill.md")
}

fn is_markdown(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".md") && !name.ends_with('/')
}

fn read_skill_from_buffer(buffer: &[u8]) -> Option<String> {
    let (entries, central_start) = read_zip_entries(buffer);
    let preferred = entries
        .iter()
        .find(|entry| is_skill_md(&entry.name))
        .or_else(|| entries.iter().find(|entry| is_markdown(&entry.name)))?;
    let data = read_zip_entry_data(buffer, preferred, central_start);
    let text = String::from_utf8_lossy(&data).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

pub fn read_skill_from_zip(zip_path: &Path) -> Option<String> {
    let buffer = fs::read(zip_path).ok()?;
    read_skill_from_buffer(&buffer)
}

fn has_text_extension(path: &Path) -> bool {
    path.extension()
        .map(|extension| {
            let extension = format!(".{}", extension.to_string_lossy().to_lowercase());
            TEXT_EXTENSIONS.contains(&extension.as_str())
        })
        .unwrap_or(false)
}

/// Plain-text spells are always read as text, even when the content starts with "PK" (a title, a
/// Korean sentence, ...). Other files that look like containers are read as archives only, so
/// unreadable bytes never leak into a persona.
pub fn read_persona_source(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let buffer = fs::read(path).ok()?;
    if has_text_extension(path) {
        let text = String::from_utf8_lossy(&buffer).trim().to_owned();
        return (!text.is_empty()).then_some(text);
    }
    if u16_at(&buffer, 0) == Some(ZIP_MAGIC) {
        return read_skill_from_buffer(&buffer);
    }
    let text = String::from_utf8_lossy(&buffer).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn strip_pack_prefix(name: &str) -> String {
    let mut value = name.to_owned();
    loop {
        let before = value.len();
        let lower = value.to_lowercase();
        for prefix in PACK_PREFIXES {
            if lower.starts_with(prefix) {
                value = value[prefix.len()..].to_owned();
                break;
            }
        }
        if value.len() == before {
            return value;
        }
    }
}

fn safe_relative(name: &str) -> Option<String> {
    let normalized = strip_pack_prefix(&name.replace('\\', "/"));
    if normalized.is_empty() {
        return None;
    }
    if normalized.starts_with('/') {
        return None;
    }
    if normalized.split('/').any(|part| part == "..") {
        return None;
    }
    if !normalized.to_lowercase().ends_with(".md") {
        return None;
    }
    if is_skill_md(&normalized) {
        return None;
    }
    Some(normalized)
}

fn contained_join(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut out = root.to_owned();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => out.push(part),
        }
    }
    let mut normalized = PathBuf::new();
    for component in out.components() {
        normalized.push(component);
        if component == Component::RootDir {
            continue;
        }
    }
    normalized.starts_with(root).then_some(normalized)
}

pub fn extract_spell_pack(zip_path: &Path, target_dir: &Path) -> PackResult {
    let mut result = PackResult::default();
    let Ok(buffer) = fs::read(zip_path) else {
        return result;
    };
    let (entries, central_start) = read_zip_entries(&buffer);
    for entry in &entries {
        let Some(relative) = safe_relative(&entry.name) else {
            result.skipped.push(entry.name.clone());
            continue;
        };
        let Some(destination) = contained_join(target_dir, &relative) else {
            result.skipped.push(entry.name.clone());
            continue;
        };
        let data = read_zip_entry_data(&buffer, entry, central_start);
        if data.is_empty() {
            result.skipped.push(entry.name.clone());
            continue;
        }
        if crate::core::write_file_creating_dirs(&destination, &data).is_err() {
            result.skipped.push(entry.name.clone());
            continue;
        }
        result.written.push(relative);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn store_zip(path: &Path, files: &[(&str, &str)]) {
        let mut data = Vec::new();
        let mut central = Vec::new();
        for (name, body) in files {
            let offset = data.len() as u32;
            let bytes = body.as_bytes();
            let name_bytes = name.as_bytes();
            data.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            data.extend_from_slice(&20u16.to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes());
            data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            data.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(name_bytes);
            data.extend_from_slice(bytes);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let central_start = data.len() as u32;
        let central_bytes = central.len() as u32;
        data.extend_from_slice(&central);
        data.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(&(files.len() as u16).to_le_bytes());
        data.extend_from_slice(&(files.len() as u16).to_le_bytes());
        data.extend_from_slice(&central_bytes.to_le_bytes());
        data.extend_from_slice(&central_start.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        fs::write(path, data).expect("zip");
    }

    #[test]
    fn skill_md_wins_over_other_markdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip = dir.path().join("pack.skill");
        store_zip(
            &zip,
            &[("README.md", "readme"), ("nested/SKILL.md", "persona body")],
        );
        assert_eq!(read_skill_from_zip(&zip).as_deref(), Some("persona body"));
    }

    #[test]
    fn text_extension_wins_over_zip_magic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("PK-theTitle.md");
        let mut handle = fs::File::create(&file).expect("file");
        handle.write_all(b"PK title stays text\n").expect("write");
        assert_eq!(
            read_persona_source(&file).as_deref(),
            Some("PK title stays text")
        );
    }

    #[test]
    fn pack_extraction_strips_prefixes_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip = dir.path().join("pack.zip");
        store_zip(
            &zip,
            &[
                ("spells/claude/_default.md", "claude"),
                ("SKILL.md", "manifest"),
                ("../escape.md", "escape"),
                ("notes.txt", "ignored"),
            ],
        );
        let target = dir.path().join("spells");
        let result = extract_spell_pack(&zip, &target);
        assert_eq!(result.written, ["claude/_default.md"]);
        assert_eq!(result.skipped.len(), 3);
        assert_eq!(
            fs::read_to_string(target.join("claude/_default.md")).expect("written"),
            "claude"
        );
    }

    #[test]
    fn truncated_containers_yield_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip = dir.path().join("broken.zip");
        fs::write(&zip, b"PK\x03\x04truncated").expect("file");
        assert!(read_skill_from_zip(&zip).is_none());
        assert_eq!(
            extract_spell_pack(&zip, dir.path()).written,
            Vec::<String>::new()
        );
    }
}
