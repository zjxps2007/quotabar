use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::fd::AsRawFd,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{self, ChildStderr, ChildStdout, Command, Stdio},
};

fn trusted_mode(uid: u32, mode: u32, user: u32) -> bool {
    (uid == 0 || uid == user) && mode & 0o022 == 0
}

// Darwin <sys/acl.h>. Allow deny entries and read/search grants only.
// DELETE on a child can authorize removal even without parent write access.
fn safe_entry(tag: u32, rights: u64) -> bool {
    const ALLOW: u32 = 1;
    const DENY: u32 = 2;
    // Read data, execute, read attributes, read extended attributes, read security.
    const READ_ONLY: u64 = (1 << 1) | (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11);
    tag == DENY || (tag == ALLOW && rights & !READ_ONLY == 0)
}

fn check_access(file: &File, metadata: &std::fs::Metadata) -> io::Result<()> {
    use libc::{c_int, c_void};
    unsafe extern "C" {
        fn acl_get_fd(fd: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut u32) -> c_int;
        fn acl_get_permset_mask_np(entry: *mut c_void, rights: *mut u64) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }
    let denied = || crate::files::invalid("Untrusted agy path permissions");
    if !trusted_mode(metadata.uid(), metadata.mode(), unsafe { libc::geteuid() }) {
        return Err(denied());
    }
    // The descriptor remains open. Entries borrow the ACL until acl_free.
    let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(()) // No extended ACL.
        } else {
            Err(error)
        };
    }
    let mut index = 0; // ACL_FIRST_ENTRY
    let result = loop {
        let mut entry = std::ptr::null_mut();
        if unsafe { acl_get_entry(acl, index, &mut entry) } != 0 {
            let error = io::Error::last_os_error();
            // Darwin reports EINVAL at the end of a valid ACL.
            break if error.raw_os_error() == Some(libc::EINVAL) {
                Ok(())
            } else {
                Err(error)
            };
        }
        let mut tag = 0;
        let mut rights = 0;
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0
            || unsafe { acl_get_permset_mask_np(entry, &mut rights) } != 0
            || !safe_entry(tag, rights)
        {
            break Err(denied());
        }
        index = -1; // ACL_NEXT_ENTRY
    };
    unsafe { acl_free(acl) };
    result
}

pub(super) fn open_executable(path: &Path) -> io::Result<File> {
    // Both commands reopen the canonical path. Establish trust from the
    // root down before looking up each child, including the executable.
    let parent = path
        .parent()
        .ok_or_else(|| crate::files::invalid("Missing agy parent"))?;
    let ancestors: Vec<_> = parent.ancestors().collect();
    for directory in ancestors.into_iter().rev() {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory)?;
        check_access(&dir, &dir.metadata()?)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    check_access(&file, &metadata)?;
    let mut magic = [0; 4];
    if !metadata.is_file()
        || metadata.mode() & 0o111 == 0
        || metadata.mode() & 0o6000 != 0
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_trust_at_every_level() {
        assert!(trusted_mode(0, 0o755, 501));
        assert!(trusted_mode(501, 0o700, 501));
        assert!(!trusted_mode(502, 0o755, 501));
        assert!(!trusted_mode(501, 0o775, 501));
        assert!(!trusted_mode(0, 0o757, 501));
    }

    #[test]
    fn rejects_acl_grants_that_allow_replacement() {
        assert!(safe_entry(2, 1 << 4)); // deny delete
        assert!(safe_entry(1, (1 << 1) | (1 << 3)));
        for bit in [2, 4, 5, 6, 8, 10, 12, 13] {
            assert!(!safe_entry(1, (1 << 1) | (1 << bit)));
        }
    }

    #[test]
    fn accepts_system_binary_and_rejects_shared_ancestor() {
        let binary = std::fs::canonicalize("/bin/ls").unwrap();
        open_executable(&binary).unwrap();
        let error = open_executable(Path::new("/private/tmp/missing/agy")).unwrap_err();
        assert_eq!(error.to_string(), "Untrusted agy path permissions");
    }
}
