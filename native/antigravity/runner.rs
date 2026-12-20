use super::{Error, QuotaWindow, parse};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{Child, open_executable};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::{Child, open_executable};

const TIMEOUT: Duration = Duration::from_secs(15);
const STDOUT_LIMIT: usize = 1024 * 1024;
const STDERR_LIMIT: usize = 64 * 1024;
static QUERY: Mutex<()> = Mutex::new(());

fn executable(path: &Path) -> Result<(PathBuf, File), Error> {
    if !path.is_absolute() {
        return Err(Error::Executable);
    }
    #[cfg(windows)]
    if !windows::local_path(path)
        || !path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("agy.exe"))
    {
        return Err(Error::Executable);
    }
    #[cfg(target_os = "macos")]
    if path.file_name() != Some(std::ffi::OsStr::new("agy")) {
        return Err(Error::Executable);
    }
    let resolved = fs::canonicalize(path).map_err(|_| Error::Executable)?;
    let in_temp = |directory: PathBuf| {
        fs::canonicalize(directory).is_ok_and(|temp| resolved.starts_with(temp))
    };
    if in_temp(std::env::temp_dir()) || ["/tmp", "/var/tmp"].iter().any(|p| resolved.starts_with(p))
    {
        return Err(Error::Executable);
    }
    let file = open_executable(&resolved).map_err(|_| Error::Executable)?;
    Ok((resolved, file))
}

pub fn approved_path(path: &Path) -> Result<PathBuf, Error> {
    // Installers may update the agy symlink. Validate its target on every run.
    executable(path).map(|_| path.to_owned())
}

pub(super) fn environment() -> Vec<(OsString, OsString)> {
    [
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "SYSTEMROOT",
        "WINDIR",
        "TMP",
        "TEMP",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "GEMINI_HOME",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ]
    .into_iter()
    .filter_map(|key| std::env::var_os(key).map(|value| (key.into(), value)))
    .chain(std::iter::once((
        "AGY_CLI_DISABLE_AUTO_UPDATE".into(),
        "1".into(),
    )))
    .collect()
}

fn supported_version(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    text.split_whitespace().any(|word| {
        let version = word.trim_start_matches('v');
        let version = version
            .split_once(['-', '+'])
            .map_or(version, |(prefix, _)| prefix);
        let mut parts = version.split('.');
        let major = parts.next().and_then(|n| n.parse::<u32>().ok());
        let minor = parts.next().and_then(|n| n.parse::<u32>().ok());
        let patch = parts.next().and_then(|n| n.parse::<u32>().ok());
        match (major, minor, patch, parts.next()) {
            (Some(major), Some(minor), Some(patch), None) => (major, minor, patch) >= (1, 5, 22),
            _ => false,
        }
    })
}

#[cfg(test)]
#[test]
fn requires_the_first_cli_version_with_usage_subcommand() {
    assert!(!supported_version(b"1.5.21\r\n"));
    assert!(!supported_version(b"unsupported command"));
    assert!(supported_version(b"1.5.22\n"));
    assert!(supported_version(b"Antigravity CLI v1.6.0\n"));
}

fn bounded(reader: impl Read, limit: usize) -> Result<Zeroizing<Vec<u8>>, Error> {
    let mut bytes = Zeroizing::new(Vec::new());
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Command)?;
    if bytes.len() > limit {
        return Err(Error::OutputLimit);
    }
    Ok(bytes)
}

fn check_deadline(cancel: &AtomicBool, deadline: Instant) -> Result<(), Error> {
    if cancel.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Error::Timeout);
    }
    Ok(())
}

fn run(
    executable: &Path,
    arguments: &[&str],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    check_deadline(cancel, deadline)?;
    let (child, stdout, stderr) = Child::spawn(executable, arguments).map_err(|_| Error::Launch)?;
    let (send, received) = mpsc::channel();
    let output_sender = send.clone();
    thread::spawn(move || {
        let _ = output_sender.send((true, bounded(stdout, STDOUT_LIMIT)));
    });
    thread::spawn(move || {
        let _ = send.send((false, bounded(stderr, STDERR_LIMIT)));
    });
    let mut output = None;
    let mut stderr_done = false;
    loop {
        check_deadline(cancel, deadline)?;
        let wait =
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now()));
        match received.recv_timeout(wait) {
            Ok((true, bytes)) => output = Some(bytes?),
            Ok((false, bytes)) => {
                bytes?;
                stderr_done = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(wait),
        }
        // Return only after both streams passed their bounds and the process exited.
        if output.is_some()
            && stderr_done
            && let Some(success) = child.success_if_exited().map_err(|_| Error::Command)?
        {
            return if success {
                Ok(output.unwrap())
            } else {
                Err(Error::Command)
            };
        }
    }
}

pub fn fetch(path: &Path, cancel: &AtomicBool) -> Result<Vec<QuotaWindow>, Error> {
    let deadline = Instant::now() + TIMEOUT;
    let _query = loop {
        check_deadline(cancel, deadline)?;
        match QUERY.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(Error::Command),
        }
    };
    // Keep the validated executable open through version detection and quota retrieval.
    let (path, _file) = executable(path)?;
    let version = run(&path, &["--version"], deadline, cancel)?;
    if !supported_version(&version) {
        return Err(Error::Version);
    }
    let bytes = run(&path, &["usage", "--json"], deadline, cancel)?;
    parse(&bytes)
}
