//! Directory links that need no special rights: a symlink on Unix, a junction on Windows.

use std::io;
use std::path::Path;

/// Makes `link` point at the directory `target`. A relative `target` is relative to the directory
/// of `link`. Fails when `link` exists.
///
/// Windows stores the absolute target, which must be on a drive (junctions cannot reach a network
/// share).
pub fn create_dir_link(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        create_junction(target, link)
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

/// Removes a link made by [`create_dir_link`]; the target and its contents stay.
pub fn remove_dir_link(link: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        std::fs::remove_dir(link)
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(link)
    }
}

/// Whether `error` says that this user may not create symlinks: Windows allows it only in Developer
/// Mode or with administrator rights. [`create_dir_link`] needs neither.
pub fn is_missing_symlink_right(error: &io::Error) -> bool {
    /// winerror.h: "A required privilege is not held by the client."
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD)
}

#[cfg(windows)]
fn create_junction(target: &Path, link: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let target: Vec<u16> = junction_target(target, link)?
        .as_os_str()
        .encode_wide()
        .collect();
    let buffer = mount_point_buffer(&target)?;
    std::fs::create_dir(link)?;
    let result = set_reparse_point(link, &buffer);
    if result.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    result
}

/// The absolute `X:\...` form of `target`, without a `\\?` prefix or a trailing separator.
#[cfg(windows)]
fn junction_target(target: &Path, link: &Path) -> io::Result<std::path::PathBuf> {
    use std::path::{Component, PathBuf, Prefix};
    let base = link.parent().unwrap_or(Path::new(""));
    let absolute = std::path::absolute(base.join(target))?;
    let mut components = absolute.components();
    let drive = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(drive),
            _ => None,
        },
        _ => None,
    };
    let Some(drive) = drive else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a directory link must point to a local drive: {}",
                absolute.display()
            ),
        ));
    };
    let mut plain = PathBuf::from(format!("{}:\\", char::from(drive)));
    plain.extend(components.filter(|component| matches!(component, Component::Normal(_))));
    Ok(plain)
}

/// A `REPARSE_DATA_BUFFER` for a junction to the absolute path `target` (UTF-16, no NUL).
#[cfg(any(windows, test))]
fn mount_point_buffer(target: &[u16]) -> io::Result<Vec<u8>> {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
    /// Tag, data length and a reserved field; the data length does not count them.
    const HEADER_BYTES: usize = 8;
    /// Offset and length of both names.
    const NAME_FIELDS_BYTES: usize = 8;

    let substitute: Vec<u16> = r"\??\"
        .encode_utf16()
        .chain(target.iter().copied())
        .collect();
    let substitute_bytes = substitute.len() * 2;
    let print_bytes = target.len() * 2;
    // Each name is followed by a NUL that its length leaves out.
    let data_bytes = NAME_FIELDS_BYTES + substitute_bytes + 2 + print_bytes + 2;
    if HEADER_BYTES + data_bytes > MAXIMUM_REPARSE_DATA_BUFFER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the target path of a directory link is too long",
        ));
    }
    let mut buffer = Vec::with_capacity(HEADER_BYTES + data_bytes);
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    // Data length, reserved, substitute offset and length, print offset and length: all below
    // the 16 KiB limit checked above.
    let fields = [
        data_bytes,
        0,
        0,
        substitute_bytes,
        substitute_bytes + 2,
        print_bytes,
    ];
    buffer.extend(
        fields
            .iter()
            .flat_map(|field| (*field as u16).to_le_bytes()),
    );
    for name in [substitute.as_slice(), target] {
        buffer.extend(name.iter().chain(&[0]).flat_map(|unit| unit.to_le_bytes()));
    }
    Ok(buffer)
}

/// Turns the empty directory `link` into the junction described by `buffer`.
#[cfg(windows)]
#[allow(unsafe_code)]
fn set_reparse_point(link: &Path, buffer: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    let directory = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)?;
    let mut returned = 0u32;
    // SAFETY: `directory` is open for the whole call and was opened without FILE_FLAG_OVERLAPPED,
    // so the call is synchronous and a null OVERLAPPED is valid. The input pointer and length come
    // from one live slice of at most 16 KiB, which the kernel only reads. No output buffer is
    // passed, and `returned` is a live, writable u32.
    let ok = unsafe {
        DeviceIoControl(
            directory.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            buffer.as_ptr().cast(),
            buffer.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::mount_point_buffer;

    #[test]
    fn mount_point_buffer_holds_both_names_with_their_offsets() {
        let target: Vec<u16> = r"C:\a".encode_utf16().collect();
        let mut expected = vec![0x03, 0x00, 0x00, 0xA0];
        // Data length 8 + 18 + 10, reserved, then offset and length of "\??\C:\a" and "C:\a".
        for field in [36u16, 0, 0, 16, 18, 8] {
            expected.extend(field.to_le_bytes());
        }
        for unit in "\\??\\C:\\a\0C:\\a\0".encode_utf16() {
            expected.extend(unit.to_le_bytes());
        }
        assert_eq!(mount_point_buffer(&target).unwrap(), expected);
    }

    #[test]
    fn mount_point_buffer_refuses_a_target_above_the_system_limit() {
        // 8 + 8 header bytes, the 4-unit prefix and two NULs leave room for 4089 units twice.
        assert_eq!(
            mount_point_buffer(&[u16::from(b'a'); 4089]).unwrap().len(),
            16 * 1024
        );
        assert!(mount_point_buffer(&[u16::from(b'a'); 4090]).is_err());
    }
}
