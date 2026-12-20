use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{self, ChildStderr, ChildStdout, Command, Stdio},
};

pub(super) fn open_executable(path: &Path) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    let owner = metadata.uid();
    let mut magic = [0; 4];
    if !metadata.is_file()
        || owner != 0 && owner != unsafe { libc::geteuid() }
        || metadata.mode() & 0o111 == 0
        || metadata.mode() & 0o6022 != 0
        || file.read_exact(&mut magic).is_err()
        || !matches!(
            magic,
            [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] | [0xca, 0xfe, 0xba, 0xbf]
        )
    {
        return Err(crate::files::invalid(
            "Expected a trusted native agy executable",
        ));
    }
    Ok(file)
}

pub(super) struct Child(process::Child);

impl Child {
    pub(super) fn spawn(
        path: &Path,
        args: &[&str],
    ) -> io::Result<(Self, ChildStdout, ChildStderr)> {
        let mut child = Self(
            Command::new(path)
                .args(args)
                .env_clear()
                .envs(super::environment())
                .current_dir(path.parent().expect("absolute executable path"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()?,
        );
        let stdout = child.0.stdout.take().expect("piped stdout");
        let stderr = child.0.stderr.take().expect("piped stderr");
        Ok((child, stdout, stderr))
    }

    pub(super) fn success_if_exited(&self) -> io::Result<Option<bool>> {
        // Observe exit without reaping. The process group ID stays reserved
        // until Drop signals the group and reaps the child.
        let mut event: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                self.0.id(),
                &mut event,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if status != 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok(
            (event.si_pid != 0)
                .then_some(event.si_code == libc::CLD_EXITED && event.si_status == 0),
        )
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        unsafe { libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.0.wait();
    }
}
