//! One short-lived Windows job per authorized helper invocation. The initial
//! thread runs only after assignment, so even the first child belongs to it.
use super::{executable, trim_file_token, ExecSource, LIMIT, TIME_LIMIT};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::OpenOptions,
    io::{self, Read},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0},
    System::{JobObjects::*, Threading::*},
};

pub(super) fn validate(name: &str) -> Result<()> {
    let path = Path::new(name);
    ensure!(
        path.file_name().is_some()
            && !name.contains('"')
            && !name.ends_with([' ', '.', '/', '\\'])
            && path
                .extension()
                .is_none_or(|s| s.eq_ignore_ascii_case("exe")),
        "credential helper must be a Windows executable"
    );
    Ok(())
}

// Quote every argument using the Windows C runtime rules. In particular,
// backslashes immediately before a quote or the closing delimiter double.
fn argument(line: &mut Vec<u16>, value: &OsStr) {
    if !line.is_empty() {
        line.push(32);
    }
    line.push(34);
    let mut slashes = 0;
    for ch in value.encode_wide() {
        if ch == 92 {
            slashes += 1;
            continue;
        }
        let count = if ch == 34 { slashes * 2 + 1 } else { slashes };
        line.extend(std::iter::repeat_n(92, count));
        line.push(ch);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(92, slashes * 2));
    line.push(34);
}

fn environment(source: &ExecSource) -> Vec<u16> {
    let mut vars = BTreeMap::new();
    let overrides = source
        .env
        .iter()
        .map(|entry| (entry.name.clone().into(), entry.value.clone().into()));
    for (key, value) in std::env::vars_os().chain(overrides) {
        let order: Vec<u16> = key
            .to_string_lossy()
            .to_uppercase()
            .encode_utf16()
            .collect();
        vars.insert(order, (key, value));
    }
    let mut block = Vec::new();
    for (key, value) in vars.into_values() {
        block.extend(key.encode_wide());
        block.push(61);
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn new_job() -> io::Result<OwnedHandle> {
    // SAFETY: Unnamed non-inheritable job, owned exactly once. The kernel
    // copies the initialized limits before returning.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        checked(SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ))?;
        Ok(job)
    }
}

fn prepare(
    source: &ExecSource,
    job: &OwnedHandle,
) -> Result<(OwnedHandle, OwnedHandle, io::PipeReader)> {
    let path = std::path::absolute(executable(&source.command)?)?;
    let application: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut line = Vec::new();
    argument(&mut line, path.as_os_str());
    for arg in &source.args {
        argument(&mut line, OsStr::new(arg));
    }
    line.push(0);
    ensure!(
        line.len() <= 32767,
        "credential helper command line too long"
    );
    let env = environment(source);
    let (reader, writer) = io::pipe()?;
    let sink = OpenOptions::new().read(true).write(true).open("NUL")?;
    let handles = [sink.as_raw_handle(), writer.as_raw_handle()];
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of_val(&info) as u32;
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = handles[0];
    info.StartupInfo.hStdError = handles[0];
    info.StartupInfo.hStdOutput = handles[1];
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: The handle list and pointer-aligned backing store live through
    // CreateProcessW. Only this invocation's sink and pipe writer are passed.
    // Both strings are NUL terminated and the environment is double terminated.
    unsafe {
        for handle in handles {
            checked(SetHandleInformation(
                handle,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
        }
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        ensure!(bytes > 0, "missing process attribute size");
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        info.lpAttributeList = storage.as_mut_ptr().cast();
        checked(InitializeProcThreadAttributeList(
            info.lpAttributeList,
            1,
            0,
            &mut bytes,
        ))?;
        let spawned = checked(UpdateProcThreadAttribute(
            info.lpAttributeList,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        ))
        .and_then(|_| {
            checked(CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                env.as_ptr().cast(),
                null(),
                &info.StartupInfo,
                &mut process,
            ))
        });
        DeleteProcThreadAttributeList(info.lpAttributeList);
        spawned?;
        let child = OwnedHandle::from_raw_handle(process.hProcess);
        let thread = OwnedHandle::from_raw_handle(process.hThread);
        if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0 {
            let error = io::Error::last_os_error();
            TerminateProcess(child.as_raw_handle(), 1);
            return Err(error).context("attaching credential helper to its job");
        }
        Ok((child, thread, reader))
    }
}

pub(super) async fn read(source: ExecSource) -> Result<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + TIME_LIMIT;
    tokio::time::timeout_at(deadline, run(source, deadline))
        .await
        .context("credential helper timed out")?
}

async fn run(source: ExecSource, deadline: tokio::time::Instant) -> Result<Vec<u8>> {
    // The async owner closes the job on timeout, cancellation or either
    // worker error. Never wait for pipe EOF before observing the leader:
    // a descendant can inherit stdout even after the leader exits.
    let (job, process, thread, stdout) = tokio::task::spawn_blocking(move || {
        let job = new_job().context("creating credential helper job")?;
        let (process, thread, stdout) =
            prepare(&source, &job).context("starting credential helper")?;
        Ok::<_, anyhow::Error>((job, process, thread, stdout))
    })
    .await
    .context("credential helper startup task stopped")??;
    // A blocking job may return after its async owner has been cancelled.
    // Only the owner may resume the suspended process, before its deadline.
    ensure!(
        tokio::time::Instant::now() < deadline,
        "credential helper timed out"
    );
    // SAFETY: This is the primary thread of our own suspended child, already
    // attached to the job. The thread handle is valid until dropped below.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error()).context("starting credential helper thread");
    }
    drop(thread);
    let output = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let mut data = Vec::new();
        stdout.take(LIMIT as u64 + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() <= LIMIT,
            "credential helper output exceeds 64 KiB"
        );
        Ok(trim_file_token(&data).to_vec())
    });
    let wait = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut code = 0;
        // SAFETY: The process handle is owned by this task and code is writable.
        unsafe {
            ensure!(
                WaitForSingleObject(process.as_raw_handle(), TIME_LIMIT.as_millis() as u32)
                    == WAIT_OBJECT_0,
                "waiting for credential helper"
            );
            checked(GetExitCodeProcess(process.as_raw_handle(), &mut code))?;
        }
        ensure!(
            code == 0,
            "credential helper exited unsuccessfully ({code})"
        );
        Ok(())
    });
    let finish = async move {
        let status = wait.await.context("credential helper wait task stopped")?;
        drop(job);
        status
    };
    let drain = async {
        output
            .await
            .context("credential helper output task stopped")?
    };
    let (data, ()) = tokio::try_join!(drain, finish)?;
    Ok(data)
}
