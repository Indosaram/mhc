//! Files only their owner can open: Unix mode 0600, on Windows a protected DACL with one allow ACE
//! for the current user SID. Shared by the RPC socket secrets here and in maho-rpc, and by the
//! credential store in maho-core.

#[cfg(windows)]
pub use windows_acl::{dacl_summary, restrict_to_owner};

use std::fs::File;
use std::io;
use std::path::Path;

/// The volume flag of a file system that stores permissions.
#[cfg(any(windows, test))]
const FILE_PERSISTENT_ACLS: u32 = 0x8;

/// Whether the volume says that it keeps no permissions (FAT, exFAT, some network drives).
#[cfg(any(windows, test))]
fn lacks_permissions(volume_flags: &io::Result<u32>) -> bool {
    matches!(volume_flags, Ok(flags) if flags & FILE_PERSISTENT_ACLS == 0)
}

/// A refused permission change is accepted only on a volume that has none to change. The error code
/// alone proves nothing.
#[cfg(any(windows, test))]
fn accept_unprotected(volume_flags: &io::Result<u32>, refused: io::Error) -> io::Result<()> {
    if lacks_permissions(volume_flags) {
        Ok(())
    } else {
        Err(refused)
    }
}

/// Creates `path`, which must not exist, so that no other user can open it at any moment.
#[cfg(not(windows))]
pub fn create_owner_only_file(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Creates `path`, which must not exist, so that no other user can open it at any moment. On a
/// drive without permissions the file is created with a warning.
#[cfg(windows)]
pub fn create_owner_only_file(path: &Path) -> io::Result<File> {
    let file = windows_acl::create_new(path)?;
    if lacks_permissions(&windows_acl::volume_flags(path)) {
        warn_unprotected(path);
    }
    Ok(file)
}

#[cfg(windows)]
fn warn_unprotected(path: &Path) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let folder = path.parent().unwrap_or(path);
    WARNED.call_once(|| {
        eprintln!(
            "Credentials in {} are readable by other users: this drive has no file permissions.",
            folder.display()
        );
    });
}

/// Moves `staged` to `path` unless that exists already (`AlreadyExists`).
#[cfg(not(windows))]
pub(crate) fn publish_new(staged: &Path, path: &Path) -> io::Result<()> {
    std::fs::hard_link(staged, path)?;
    // Published; a staged name that cannot be removed is only a second name of the same file.
    let _ = std::fs::remove_file(staged);
    Ok(())
}

#[cfg(windows)]
pub(crate) use windows_acl::publish_new;

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_acl {
    // SAFETY (module-wide): every `unsafe` block is one Win32 call (or a read of its out-parameters)
    // whose pointers come from live local buffers that outlive the call.

    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, AddAccessAllowedAce,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetLengthSid,
        GetTokenInformation, INHERITED_ACE, InitializeAcl, InitializeSecurityDescriptor,
        PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, GetVolumeInformationW,
        GetVolumePathNameW, MoveFileExW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const ACL_REVISION: u32 = 2;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const GENERIC_WRITE: u32 = 0x4000_0000;

    /// The current user's SID, kept inside the TOKEN_USER buffer that owns it.
    struct UserSid {
        buffer: Vec<u64>,
    }

    impl UserSid {
        fn current() -> io::Result<Self> {
            let mut token: HANDLE = null_mut();
            // SAFETY: GetCurrentProcess is a pseudo-handle; `token` is a valid out-pointer.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(last_error("OpenProcessToken"));
            }
            let result = Self::from_token(token);
            // SAFETY: `token` was opened above and is closed exactly once.
            unsafe { CloseHandle(token) };
            result
        }

        fn from_token(token: HANDLE) -> io::Result<Self> {
            let mut length = 0u32;
            // SAFETY: a null buffer with length 0 asks only for the required size.
            unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut length) };
            if length == 0 {
                return Err(last_error("GetTokenInformation(size)"));
            }
            let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
            // SAFETY: `buffer` holds at least `length` bytes and is 8-byte aligned.
            let ok = unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    buffer.as_mut_ptr().cast::<c_void>(),
                    length,
                    &mut length,
                )
            };
            if ok == 0 {
                return Err(last_error("GetTokenInformation"));
            }
            Ok(Self { buffer })
        }

        fn sid(&self) -> *mut c_void {
            // SAFETY: the buffer was filled with a TOKEN_USER by GetTokenInformation.
            unsafe { (*self.buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    /// An ACL with one full-control allow ACE for the user, plus a protected descriptor holding it.
    struct OwnerDescriptor {
        _sid: UserSid,
        acl: Vec<u32>,
        descriptor: Vec<u64>,
    }

    impl OwnerDescriptor {
        fn new() -> io::Result<Self> {
            let sid = UserSid::current()?;
            let mut acl = vec![0u32; 64];
            let mut descriptor = vec![0u64; 8];
            let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
            let descriptor_ptr = descriptor.as_mut_ptr().cast::<c_void>();
            // SAFETY: `acl` (256 bytes) fits one ACE for any SID (max 68 bytes); `descriptor`
            // (64 bytes) exceeds SECURITY_DESCRIPTOR_MIN_LENGTH; `sid` is valid for the whole block.
            let ok = unsafe {
                GetLengthSid(sid.sid()) as usize <= 68
                    && InitializeAcl(acl_ptr, 256, ACL_REVISION) != 0
                    && AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, sid.sid()) != 0
                    && InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION)
                        != 0
                    && SetSecurityDescriptorDacl(descriptor_ptr, 1, acl_ptr, 0) != 0
                    && SetSecurityDescriptorControl(
                        descriptor_ptr,
                        SE_DACL_PROTECTED,
                        SE_DACL_PROTECTED,
                    ) != 0
            };
            if !ok {
                return Err(last_error("building the owner-only security descriptor"));
            }
            Ok(Self {
                _sid: sid,
                acl,
                descriptor,
            })
        }
    }

    fn last_error(call: &str) -> io::Error {
        failed(call, io::Error::last_os_error())
    }

    fn failed(call: &str, error: io::Error) -> io::Error {
        io::Error::new(error.kind(), format!("{call} failed: {error}"))
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Creates `path` (must not exist) with the owner-only descriptor applied at creation; no byte
    /// lands in a file with a wider ACL.
    pub(super) fn create_new(path: &Path) -> io::Result<File> {
        let owner = OwnerDescriptor::new()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: owner.descriptor.as_ptr().cast_mut().cast::<c_void>(),
            bInheritHandle: 0,
        };
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; `attributes` and its descriptor outlive the call.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW"));
        }
        // SAFETY: `handle` is a freshly created, valid, exclusively owned file handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// Replaces the DACL of `path` with the protected owner-only one. On a drive without permissions
    /// the file stays as it is, with a warning.
    pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
        let owner = OwnerDescriptor::new()?;
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; the ACL buffer is a valid initialized ACL.
        let status = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                owner.acl.as_ptr().cast::<ACL>(),
                null(),
            )
        };
        if status != 0 {
            let refused = failed(
                "SetNamedSecurityInfoW",
                io::Error::from_raw_os_error(status as i32),
            );
            super::accept_unprotected(&volume_flags(path), refused)?;
            super::warn_unprotected(path);
        }
        Ok(())
    }

    /// The file system flags of the volume that holds `path`.
    pub(super) fn volume_flags(path: &Path) -> io::Result<u32> {
        let name = wide(path);
        // The mount point is a prefix of the full path; 261 covers a relative or short `path`.
        let mut root = vec![0u16; name.len().max(261) + 1];
        // SAFETY: `name` is NUL-terminated and `root` is a buffer of the given length.
        if unsafe { GetVolumePathNameW(name.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return Err(last_error("GetVolumePathNameW"));
        }
        let mut flags = 0u32;
        // SAFETY: `root` was filled with a NUL-terminated path; every output but `flags` is absent.
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        };
        if ok == 0 {
            return Err(last_error("GetVolumeInformationW"));
        }
        Ok(flags)
    }

    /// Moves `staged` to `path` unless that exists already (`AlreadyExists`).
    pub(crate) fn publish_new(staged: &Path, path: &Path) -> io::Result<()> {
        let (from, to) = (wide(staged), wide(path));
        // SAFETY: both names are NUL-terminated. Without MOVEFILE_REPLACE_EXISTING an existing
        // target makes the call fail.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// `(ace_count, first_ace_is_only_for_this_file_and_the_current_user)` of the file's DACL, for
    /// tests of the files this module protects.
    #[doc(hidden)]
    pub fn dacl_summary(path: &Path) -> (u32, bool) {
        let user = UserSid::current().expect("current user sid");
        let name = wide(path);
        let mut acl: *mut ACL = null_mut();
        let mut descriptor: *mut c_void = null_mut();
        // SAFETY: out-pointers are valid locals; `descriptor` is freed below after the last use of `acl`.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0, "GetNamedSecurityInfoW");
        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `acl` is a valid ACL returned above; `info` is the matching out-structure.
        let ok = unsafe {
            GetAclInformation(
                acl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast::<c_void>(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        assert_ne!(ok, 0, "GetAclInformation");
        let mut first_is_user = false;
        if info.AceCount > 0 {
            let mut ace: *mut c_void = null_mut();
            // SAFETY: index 0 < AceCount; `ace` points into `acl`, and SidStart begins the ACE's SID.
            unsafe {
                assert_ne!(GetAce(acl, 0, &mut ace), 0, "GetAce");
                let sid = std::ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart);
                let inherited =
                    u32::from((*ace.cast::<ACCESS_ALLOWED_ACE>()).Header.AceFlags) & INHERITED_ACE;
                first_is_user = inherited == 0 && EqualSid(sid.cast::<c_void>(), user.sid()) != 0;
            }
        }
        // SAFETY: `descriptor` was allocated by GetNamedSecurityInfoW and is freed once.
        unsafe { LocalFree(descriptor) };
        (info.AceCount, first_is_user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_permission_change_is_accepted_only_without_volume_permissions() {
        let refused = || io::Error::from(io::ErrorKind::PermissionDenied);
        // FAT32 reports 0x6: case-preserving names and Unicode, no permissions.
        accept_unprotected(&Ok(0x6), refused()).expect("no permissions to change");
        for flags in [
            Ok(0x6 | FILE_PERSISTENT_ACLS),
            Err(io::Error::from(io::ErrorKind::NotFound)),
        ] {
            assert_eq!(
                accept_unprotected(&flags, refused())
                    .expect_err("refused")
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn publishing_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("secret");
        for (name, expected) in [
            ("first", Ok(())),
            ("second", Err(io::ErrorKind::AlreadyExists)),
        ] {
            let staged = dir.path().join(name);
            std::fs::write(&staged, name).expect("write");
            let published = publish_new(&staged, &path).map_err(|error| error.kind());
            assert_eq!(published, expected);
            assert_eq!(std::fs::read_to_string(&path).expect("read"), "first");
        }
        assert!(!dir.path().join("first").exists());
    }
}
