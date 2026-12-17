//! Current-user security for Windows management pipes and private identity directories.
use anyhow::{ensure, Result};
use std::{
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{addr_of_mut, null_mut},
};
use windows_sys::Win32::{
    Foundation::{GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Security::{
        AddAccessAllowedAceEx, GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor,
        SetSecurityDescriptorControl, SetSecurityDescriptorDacl, SetSecurityDescriptorOwner,
        TokenUser, ACL_REVISION, CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE, PSID,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SE_DACL_PROTECTED,
        TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The SID is borrowed from the process token buffer for this callback only.
pub fn with_user_sid<T>(action: impl FnOnce(PSID) -> Result<T>) -> Result<T> {
    #[repr(C)]
    struct TokenBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut token = null_mut();
    let mut data = TokenBuffer {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut bytes = 0;
    // SAFETY: OpenProcessToken transfers one handle on success. The aligned
    // buffer includes space for the SID referenced by TOKEN_USER until action returns.
    unsafe {
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            addr_of_mut!(data).cast(),
            size_of::<TokenBuffer>() as u32,
            &mut bytes,
        ))?;
    }
    action(data.user.User.Sid)
}

pub(super) fn private_dir(path: &Path) -> Result<()> {
    with_private_attributes(
        path,
        CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
        |name, attrs| {
            // SAFETY: The path, descriptor and SID are live for this synchronous call.
            check(unsafe { CreateDirectoryW(name.as_ptr(), attrs) })?;
            Ok(())
        },
    )
}

/// Restrict the staging file from creation, before writing sensitive data.
pub fn private_file(path: &Path) -> io::Result<std::fs::File> {
    with_private_attributes(path, 0, |name, attrs| {
        // SAFETY: CREATE_NEW returns either an owned handle or INVALID_HANDLE_VALUE.
        let file = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_DELETE,
                attrs,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: ownership is transferred exactly once on success.
        Ok(unsafe { std::fs::File::from_raw_handle(file) })
    })
    .map_err(|err| err.downcast::<io::Error>().unwrap_or_else(io::Error::other))
}

fn with_private_attributes<T>(
    path: &Path,
    flags: u32,
    create: impl FnOnce(&[u16], &SECURITY_ATTRIBUTES) -> Result<T>,
) -> Result<T> {
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    ensure!(!name.contains(&0), "invalid output directory");
    name.push(0);
    with_user_sid(|sid| {
        let mut storage = [0u32; 32];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = addr_of_mut!(descriptor).cast();
        // SAFETY: the descriptor references storage and SID only for this callback.
        // Block parent inheritance and grant access only to the current user.
        unsafe {
            check(InitializeAcl(
                acl,
                size_of_val(&storage) as u32,
                ACL_REVISION,
            ))?;
            check(AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                flags,
                GENERIC_ALL,
                sid,
            ))?;
            check(InitializeSecurityDescriptor(sd, 1))?;
            check(SetSecurityDescriptorOwner(sd, sid, 0))?;
            check(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
            check(SetSecurityDescriptorControl(
                sd,
                SE_DACL_PROTECTED,
                SE_DACL_PROTECTED,
            ))?;
            let attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            create(&name, &attrs)
        }
    })
}
