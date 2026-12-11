//! Archive extraction for downloaded program releases: a whole `.tar.gz` or `.zip` unpacked into a
//! directory with every entry kept inside it, or the bytes of one named zip entry.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

/// Unpacks `bytes` into `destination`. Entries that would land outside it, and links that point
/// outside it, fail the extraction; links are not created and `__MACOSX/` entries are ignored.
///
/// # Errors
/// A malformed archive, an escaping entry or a filesystem error.
pub fn extract(bytes: &[u8], kind: ArchiveKind, destination: &Path) -> Result<(), String> {
    match kind {
        ArchiveKind::TarGz => extract_tar_gz(bytes, destination),
        ArchiveKind::Zip => extract_zip(bytes, destination),
    }
}

/// The contents of the first zip entry whose file name (any directory) equals one of `names`,
/// tried in order. Zip64 archives and compression methods other than stored and deflate are
/// refused.
///
/// # Errors
/// A malformed or unsupported archive, or no matching entry.
pub fn zip_entry(bytes: &[u8], names: &[String]) -> Result<Vec<u8>, String> {
    if zip64_end_locator(bytes) {
        return Err("Zip64 archives are not supported".to_owned());
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("not a zip archive: {error}"))?;
    let mut index = None;
    for name in names {
        for position in 0..archive.len() {
            let entry = archive
                .by_index(position)
                .map_err(|error| error.to_string())?;
            let entry_name = entry.name().map_err(|error| error.to_string())?;
            let base = entry_name.rsplit(['/', '\\']).next().unwrap_or_default();
            if !entry.is_dir() && base == name.as_str() {
                index = Some(position);
                break;
            }
        }
        if index.is_some() {
            break;
        }
    }
    let Some(index) = index else {
        return Err(format!("the archive has no {} entry", names.join(" or ")));
    };
    let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
    if !matches!(
        entry.compression(),
        zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
    ) {
        return Err(format!(
            "unsupported compression method {:?}",
            entry.compression()
        ));
    }
    let mut contents = Vec::new();
    entry
        .read_to_end(&mut contents)
        .map_err(|error| format!("cannot read the program entry: {error}"))?;
    Ok(contents)
}

fn zip64_end_locator(bytes: &[u8]) -> bool {
    const END: &[u8; 4] = b"PK\x05\x06";
    const ZIP64_LOCATOR: &[u8; 4] = b"PK\x06\x07";
    let search_from = bytes.len().saturating_sub(22 + 0xFFFF);
    let Some(end) = bytes[search_from..]
        .windows(4)
        .rposition(|window| window == END)
        .map(|offset| search_from + offset)
    else {
        return false;
    };
    end >= 20 && &bytes[end - 20..end - 16] == ZIP64_LOCATOR
}

/// A relative path made only of normal components, or an error naming it.
fn contained(path: &Path) -> Result<Option<PathBuf>, String> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "archive entry {} escapes the destination",
                    path.display()
                ));
            }
        }
    }
    if clean.starts_with("__MACOSX") || clean.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(clean))
}

/// A link target must stay inside the destination when resolved from the link's directory.
fn check_link(entry: &Path, target: &Path) -> Result<(), String> {
    let escapes = || {
        format!(
            "archive link {} points outside the destination",
            entry.display()
        )
    };
    if target.is_absolute() {
        return Err(escapes());
    }
    let mut depth = entry.components().count().saturating_sub(1) as isize;
    for component in target.components() {
        match component {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            _ => return Err(escapes()),
        }
        if depth < 0 {
            return Err(escapes());
        }
    }
    Ok(())
}

fn write_file(destination: &Path, relative: &Path, reader: &mut dyn Read) -> Result<(), String> {
    let path = destination.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
    std::io::copy(reader, &mut file).map_err(|error| error.to_string())?;
    Ok(())
}

fn extract_tar_gz(bytes: &[u8], destination: &Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for entry in archive.entries().map_err(|error| error.to_string())? {
        let mut entry = entry.map_err(|error| error.to_string())?;
        let raw = entry
            .path()
            .map_err(|error| error.to_string())?
            .into_owned();
        let Some(relative) = contained(&raw)? else {
            continue;
        };
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            if let Some(target) = entry.link_name().map_err(|error| error.to_string())? {
                check_link(&relative, &target)?;
            }
            continue;
        }
        if kind.is_dir() {
            std::fs::create_dir_all(destination.join(&relative))
                .map_err(|error| error.to_string())?;
        } else if kind.is_file() {
            write_file(destination, &relative, &mut entry)?;
        }
    }
    Ok(())
}

fn extract_zip(bytes: &[u8], destination: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| format!("not a zip archive: {error}"))?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        let name = entry
            .name()
            .map_err(|error| error.to_string())?
            .replace('\\', "/");
        let Some(relative) = contained(Path::new(&name))? else {
            continue;
        };
        if entry.is_symlink() {
            let mut target = String::new();
            entry
                .read_to_string(&mut target)
                .map_err(|error| error.to_string())?;
            check_link(&relative, Path::new(&target))?;
            continue;
        }
        if entry.is_dir() {
            std::fs::create_dir_all(destination.join(&relative))
                .map_err(|error| error.to_string())?;
        } else {
            write_file(destination, &relative, &mut entry)?;
        }
    }
    Ok(())
}
