//! Private Windows folders and files for the one-launch sign-in handoff.
//!
//! The session worker opens the handoff with client-core's
//! `windows_private::open_read`, which accepts a file and its folder only when
//! the owner is the current user, SYSTEM or Administrators and every grant is
//! for one of those three. Folders made with plain `std::fs` inherit their
//! parent's ACL, which often also grants Users, Authenticated Users or a domain
//! group, so the worker refused them. Everything here is created with the same
//! protected DACL client-core uses instead.

use std::{
    fs::File,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SetNamedSecurityInfoW, SE_FILE_OBJECT,
        },
        GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, DACL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

struct LocalMemory(*mut core::ffi::c_void);
impl Drop for LocalMemory {
    fn drop(&mut self) {
        // Only pointers allocated by LocalAlloc-documented APIs end up here.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Path contains a NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// The signed-in user's SID, plus its string form for SDDL.
struct CurrentUser {
    // Word-aligned TOKEN_USER buffer; `sid` points into it.
    _storage: Vec<usize>,
    sid: *mut core::ffi::c_void,
    text: String,
}

fn current_user() -> io::Result<CurrentUser> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut bytes = 0;
    unsafe {
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes);
    }
    if bytes < size_of::<TOKEN_USER>() as u32 || bytes > 65536 {
        return Err(io::Error::other("Cannot read the current Windows user"));
    }
    let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let sid = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _memory = LocalMemory(text.cast());
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    Ok(CurrentUser {
        _storage: storage,
        sid,
        text,
    })
}

/// Full access for SYSTEM, Administrators and the current user only, with
/// inheritance from the parent folder switched off (the "P" flag). Identical
/// to client-core's private descriptor.
fn private_descriptor(user: &CurrentUser) -> io::Result<LocalMemory> {
    let sddl: Vec<u16> = format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{})",
        user.text
    )
    .encode_utf16()
    .chain(Some(0))
    .collect();
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(descriptor))
}

/// Replace an existing folder's owner and DACL with the private ones.
fn repair(path: &Path, user: &CurrentUser, descriptor: &LocalMemory) -> io::Result<()> {
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl = null_mut();
    if unsafe { GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide(path)?.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            user.sid,
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

fn create_directory(path: &Path, descriptor: &LocalMemory) -> io::Result<bool> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    if unsafe { CreateDirectoryW(wide(path)?.as_ptr(), &attributes) } == 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::AlreadyExists {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(true)
}

/// Make `dir` a private folder. Its parents are created normally (the worker
/// checks only the folder that holds the file). A folder left by an older
/// Rove has an inherited ACL: it gets the private owner and DACL, or, if that
/// is refused, it is deleted and made again (it only holds one-launch files).
pub fn private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let user = current_user()?;
    let descriptor = private_descriptor(&user)?;
    if create_directory(dir, &descriptor)? {
        return Ok(());
    }
    let kind = std::fs::symlink_metadata(dir)?.file_type();
    if kind.is_symlink() {
        // A link or junction where the folder should be: remove the link only.
        std::fs::remove_dir(dir).or_else(|_| std::fs::remove_file(dir))?;
    } else if !kind.is_dir() {
        std::fs::remove_file(dir)?;
    } else if repair(dir, &user, &descriptor).is_ok() {
        return Ok(());
    } else {
        std::fs::remove_dir_all(dir)?;
    }
    if create_directory(dir, &descriptor)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The folder came back while it was being replaced",
        ))
    }
}

/// Create a new private file that must not exist yet, without following links.
pub fn create_file(path: &Path) -> io::Result<File> {
    let user = current_user()?;
    let descriptor = private_descriptor(&user)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let handle = unsafe {
        CreateFileW(
            wide(path)?.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn scratch(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rove-desktop-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Apply a DACL from SDDL, as an older Rove or a shared parent might leave.
    fn set_dacl(path: &Path, sddl: &str, protected: bool) {
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = null_mut();
        assert_ne!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut descriptor,
                    null_mut(),
                )
            },
            0
        );
        let descriptor = LocalMemory(descriptor);
        let (mut present, mut defaulted, mut dacl) = (0, 0, null_mut());
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted)
            },
            0
        );
        let flags = DACL_SECURITY_INFORMATION
            | if protected {
                PROTECTED_DACL_SECURITY_INFORMATION
            } else {
                0
            };
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide(path).unwrap().as_ptr(),
                SE_FILE_OBJECT,
                flags,
                null_mut(),
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        assert_eq!(status, 0);
    }

    fn handoff(dir: &Path) -> std::path::PathBuf {
        crate::util::private_handoff_dir(dir).unwrap();
        let path = dir.join("test.cookie");
        crate::util::create_private_file(&path, b"synthetic-test-value").unwrap();
        path
    }

    /// The exact check the session worker runs before reading the handoff.
    fn worker_reads(path: &Path) -> String {
        let mut text = String::new();
        rove_client_core::windows_private::open_read(path, 32 * 1024)
            .expect("worker rejected the handoff")
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    #[test]
    fn worker_accepts_a_new_handoff() {
        let root = scratch("new");
        // The parent grants Everyone, like a shared or roaming profile folder.
        set_dacl(
            &root,
            "D:(A;OICI;FA;;;WD)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            true,
        );
        let path = handoff(&root.join("handoff"));
        assert_eq!(worker_reads(&path), "synthetic-test-value");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn worker_rejects_a_plain_std_fs_handoff_under_a_shared_parent() {
        // The bug: folders and files made with std::fs inherit Everyone.
        let root = scratch("plain");
        set_dacl(
            &root,
            "D:(A;OICI;FA;;;WD)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            true,
        );
        let dir = root.join("handoff");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("test.cookie");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"x")
            .unwrap();
        assert!(rove_client_core::windows_private::open_read(&path, 1024).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_old_handoff_folder_with_an_inherited_acl_is_repaired() {
        let root = scratch("old");
        set_dacl(
            &root,
            "D:(A;OICI;FA;;;WD)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            true,
        );
        let dir = root.join("handoff");
        // What Rove 2026.12.04 left behind: a std::fs folder and a stale file.
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("stale.cookie"), b"old").unwrap();
        let path = handoff(&dir);
        assert_eq!(worker_reads(&path), "synthetic-test-value");
        // Running it again on the now-private folder is harmless.
        let second = dir.join("second.cookie");
        crate::util::private_handoff_dir(&dir).unwrap();
        crate::util::create_private_file(&second, b"again").unwrap();
        assert_eq!(worker_reads(&second), "again");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn handoff_files_are_never_overwritten() {
        let root = scratch("exists");
        let path = handoff(&root.join("handoff"));
        assert!(crate::util::create_private_file(&path, b"other").is_err());
        assert_eq!(worker_reads(&path), "synthetic-test-value");
        std::fs::remove_dir_all(root).unwrap();
    }
}
