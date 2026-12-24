use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt, path::Path, ptr};

use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
        SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

const SDDL_REVISION_1: u32 = 1;

/// Replaces inherited access on a sensitive per-user directory with a DACL
/// that admits the current user, the owner, local administrators, and SYSTEM.
/// Child files and directories inherit the same restriction.
pub fn protect_private_directory(path: &Path) -> io::Result<()> {
    let path = wide(path.as_os_str());
    // OW is the Windows Owner Rights SID. CO ensures children created under
    // another effective owner still receive an owner-specific inheritable ACE.
    // Files from an elevated run belong to Administrators, so the user needs
    // an own entry to read them again without elevation.
    let user = current_user_sid()?;
    let sddl = wide(OsStr::new(&format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)(A;OICIIO;FA;;;CO)(A;OICI;FA;;;{user})"
    )));
    let mut descriptor = ptr::null_mut();
    // SAFETY: both strings are NUL terminated and `descriptor` is released by
    // LocalFree on every path after a successful conversion.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was allocated by the conversion API and remains
    // live for the SetFileSecurityW call.
    let applied = unsafe {
        SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
    };
    let error = (applied == 0).then(|| {
        // Capture the code before LocalFree can disturb thread-local state.
        io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    });
    // SAFETY: ownership of the descriptor is returned to the Windows local
    // allocator exactly once.
    unsafe {
        LocalFree(descriptor as _);
    }
    error.map_or(Ok(()), Err)
}

fn current_user_sid() -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the pseudo handle needs no release; `token` is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = token_user_sid(token);
    // SAFETY: the token was opened above and is closed once.
    unsafe {
        CloseHandle(token);
    }
    sid
}

fn token_user_sid(token: HANDLE) -> io::Result<String> {
    let mut needed = 0;
    // SAFETY: the null-buffer probe is the documented sizing call.
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    // u64 elements keep the buffer aligned for TOKEN_USER.
    let mut user = vec![0_u64; (needed as usize).div_ceil(size_of::<u64>())];
    let mut text = ptr::null_mut();
    // SAFETY: the buffer has the requested size and keeps the SID that
    // TOKEN_USER points to alive during the conversion.
    unsafe {
        if GetTokenInformation(
            token,
            TokenUser,
            user.as_mut_ptr().cast(),
            needed,
            &mut needed,
        ) == 0
            || ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text)
                == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: a successful conversion returns a NUL-terminated string that is
    // released once.
    unsafe {
        let length = (0..).take_while(|&index| *text.add(index) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(sid)
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, ptr};

    use tempfile::tempdir;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW,
            DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorControl,
            SE_DACL_PROTECTED,
        },
    };

    use super::{SDDL_REVISION_1, current_user_sid, protect_private_directory, wide};

    fn dacl(path: &Path) -> Vec<u8> {
        let path = wide(path.as_os_str());
        let mut needed = 0;
        // SAFETY: the null-buffer probe is the documented sizing call.
        unsafe {
            GetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        assert!(needed > 0);
        let mut descriptor = vec![0_u8; needed as usize];
        // SAFETY: the descriptor buffer has the exact size requested above.
        assert_ne!(
            unsafe {
                GetFileSecurityW(
                    path.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    descriptor.as_mut_ptr().cast(),
                    needed,
                    &mut needed,
                )
            },
            0
        );
        descriptor
    }

    fn dacl_text(path: &Path) -> String {
        let mut descriptor = dacl(path);
        let mut text = ptr::null_mut();
        // SAFETY: the descriptor came from Win32; the returned string is
        // NUL-terminated and released once.
        unsafe {
            assert_ne!(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor.as_mut_ptr().cast(),
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    ptr::null_mut(),
                ),
                0
            );
            let length = (0..).take_while(|&index| *text.add(index) != 0).count();
            let sddl = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            sddl
        }
    }

    #[test]
    fn the_current_user_keeps_access_that_does_not_depend_on_ownership() {
        let directory = tempdir().unwrap();
        protect_private_directory(directory.path()).unwrap();
        let nested = directory.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("probe"), b"private").unwrap();

        let sid = current_user_sid().unwrap();
        // SDDL names the built-in administrator account by its alias.
        let user = if sid.ends_with("-500") { "LA" } else { &sid };
        for path in [directory.path(), &nested, &nested.join("probe")] {
            let dacl = dacl_text(path);
            assert!(dacl.contains(&format!(";FA;;;{user})")), "{dacl}");
        }
    }

    #[test]
    fn directory_dacl_is_protected_and_owner_can_create_children() {
        let directory = tempdir().unwrap();
        protect_private_directory(directory.path()).unwrap();
        fs::write(directory.path().join("probe"), b"private").unwrap();

        let mut descriptor = dacl(directory.path());
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: the buffer contains a security descriptor returned by Win32.
        assert_ne!(
            unsafe {
                GetSecurityDescriptorControl(
                    descriptor.as_mut_ptr().cast(),
                    &mut control,
                    &mut revision,
                )
            },
            0
        );
        assert_ne!(control & SE_DACL_PROTECTED, 0);
    }
}
