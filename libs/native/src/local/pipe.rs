use crate::windows::with_user_sid;
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    io,
    mem::{size_of, size_of_val},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr::{addr_of_mut, null_mut},
    time::Duration,
};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_PIPE_BUSY, ERROR_SUCCESS, GENERIC_ALL,
    },
    Security::{
        AddAccessAllowedAce,
        Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
        EqualSid, InitializeAcl, InitializeSecurityDescriptor, SetSecurityDescriptorDacl,
        SetSecurityDescriptorOwner, ACL_REVISION, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
        SECURITY_DESCRIPTOR,
    },
    System::Threading::CreateMutexW,
};

fn validate(path: &Path) -> Result<()> {
    let path = path.to_str().context("invalid admin pipe path")?;
    let name = path
        .strip_prefix(r"\\.\pipe\")
        .context("expected a local admin pipe")?;
    ensure!(
        !matches!(name, "" | "." | "..")
            && !name.contains(['\\', '/', ':', '\0'])
            && path.encode_utf16().count() <= 256,
        "invalid local admin pipe name"
    );
    Ok(())
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Wine may accept a second first_pipe_instance. Hold the name for the entire
// listener lifetime, including the interval between two client requests.
pub(super) fn claim(path: &Path) -> Result<OwnedHandle> {
    validate(path)?;
    let key = Sha256::digest(path.to_string_lossy().to_uppercase().as_bytes());
    let name: Vec<u16> = format!("Global\\rfrps-admin-{key:x}\0")
        .encode_utf16()
        .collect();
    // SAFETY: name is NUL terminated. A successful call returns one owned handle.
    let (handle, status) = unsafe {
        let raw = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        (OwnedHandle::from_raw_handle(raw), GetLastError())
    };
    if status == ERROR_ALREADY_EXISTS {
        return Err(super::InstanceInUse.into());
    }
    Ok(handle)
}

pub(super) fn create(path: &Path, first: bool) -> Result<NamedPipeServer> {
    with_user_sid(|sid| {
        // DWORD-aligned storage for the ACL header and one maximum-size allow ACE.
        let mut storage = [0u32; 32];
        let acl = storage.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd = addr_of_mut!(descriptor).cast();
        // SAFETY: The ACL, SID, descriptor and attributes stay live for the
        // synchronous CreateNamedPipeW call. No handle inheritance is enabled.
        unsafe {
            check(InitializeAcl(
                acl,
                size_of_val(&storage) as u32,
                ACL_REVISION,
            ))?;
            check(AddAccessAllowedAce(acl, ACL_REVISION, GENERIC_ALL, sid))?;
            check(InitializeSecurityDescriptor(sd, 1))?;
            check(SetSecurityDescriptorOwner(sd, sid, 0))?;
            check(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
            let mut attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            Ok(ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(path, addr_of_mut!(attrs).cast())?)
        }
    })
}

fn verify_owner(pipe: &NamedPipeClient) -> Result<()> {
    with_user_sid(|sid| {
        let mut owner = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: Query the connected handle. The returned owner SID is valid
        // only while the security descriptor allocated by GetSecurityInfo lives.
        let same_user = unsafe {
            let error = GetSecurityInfo(
                pipe.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            );
            if error != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(error as i32).into());
            }
            let matches = !owner.is_null() && EqualSid(owner, sid) != 0;
            LocalFree(descriptor);
            matches
        };
        ensure!(same_user, "admin pipe owner differs from the current user");
        Ok(())
    })
}

pub(super) async fn connect(path: &Path) -> Result<NamedPipeClient> {
    validate(path)?;
    loop {
        match ClientOptions::new().open(path) {
            Ok(pipe) => {
                verify_owner(&pipe)?;
                return Ok(pipe);
            }
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}
