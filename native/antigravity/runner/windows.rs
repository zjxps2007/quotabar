use crate::{
    files::{invalid, wide, windows::TokenSid},
    windows_process::{Attributes, check, kill_on_close_job, own, pipe},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::windows::io::OwnedHandle,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, Prefix},
    ptr::null,
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::Authorization::SE_FILE_OBJECT,
    Storage::FileSystem::FILE_SHARE_READ,
    System::{JobObjects::TerminateJobObject, Threading::*},
};

pub(super) fn local_path(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

pub(super) fn open_executable(path: &Path) -> io::Result<File> {
    if !local_path(path) {
        return Err(invalid("Expected a local executable"));
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let handle: OwnedHandle = file.into();
    if TokenSid::user()?
        .check_owner(&handle, SE_FILE_OBJECT)
        .is_err()
    {
        TokenSid::owner()?.check_owner(&handle, SE_FILE_OBJECT)?;
    }
    let mut file = File::from(handle);
    let mut magic = [0; 2];
    if !file.metadata()?.is_file() || file.read_exact(&mut magic).is_err() || &magic != b"MZ" {
        return Err(invalid("Expected a native agy.exe"));
    }
    Ok(file)
}

pub(super) struct Child {
    process: OwnedHandle,
    job: OwnedHandle,
}

impl Child {
    pub(super) fn spawn(path: &Path, args: &[&str]) -> io::Result<(Self, File, File)> {
        let (stdin, input) = pipe()?;
        drop(input);
        let (output, stdout) = pipe()?;
        let (errors, stderr) = pipe()?;
        let job = kill_on_close_job()?;
        let children = [
            stdin.as_raw_handle(),
            stdout.as_raw_handle(),
            stderr.as_raw_handle(),
        ];
        let jobs = [job.as_raw_handle()];
        let mut attributes = Attributes::for_job(&children, &jobs)?;
        let mut startup = STARTUPINFOEXW {
            lpAttributeList: attributes.as_mut_ptr(),
            ..Default::default()
        };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = children[0];
        startup.StartupInfo.hStdOutput = children[1];
        startup.StartupInfo.hStdError = children[2];

        let exe = wide(path)?;
        let directory = wide(path.parent().expect("absolute executable path"))?;
        let mut command = vec![u16::from(b'"')];
        command.extend_from_slice(&exe[..exe.len() - 1]);
        command.push(u16::from(b'"'));
        for arg in args {
            if !arg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
                return Err(invalid("Invalid Antigravity command argument"));
            }
            command.push(u16::from(b' '));
            command.extend(arg.encode_utf16());
        }
        command.push(0);

        let mut entries = super::environment();
        entries.sort_by_key(|(key, _)| key.to_ascii_uppercase());
        entries.dedup_by(|(a, _), (b, _)| a.eq_ignore_ascii_case(b));
        let mut environment = Vec::new();
        for (key, value) in entries {
            environment.extend(key.encode_wide());
            environment.push(u16::from(b'='));
            environment.extend(value.encode_wide());
            environment.push(0);
        }
        environment.push(0);
        let mut child = PROCESS_INFORMATION::default();
        unsafe {
            check(CreateProcessW(
                exe.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut child,
            ))?;
        }
        let process = own(child.hProcess)?;
        drop(own(child.hThread)?);
        Ok((
            Self { process, job },
            File::from(output),
            File::from(errors),
        ))
    }

    pub(super) fn success_if_exited(&self) -> io::Result<Option<bool>> {
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                unsafe { check(GetExitCodeProcess(self.process.as_raw_handle(), &mut code))? };
                Ok(Some(code == 0))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
    }
}
