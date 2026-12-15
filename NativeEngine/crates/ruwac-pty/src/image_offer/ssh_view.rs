//! An attached TUI holds its registration for the lifetime of the view.
use super::{Lock, Process, provider_directory};
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::PathBuf,
};

const ENABLE_ENV: &str = "RUWAC_SSH_IMAGE_VIEW";

pub fn managed() -> bool {
    std::env::var_os(ENABLE_ENV).as_deref() == Some("1".as_ref())
}

pub struct Binding {
    _lock: Lock,
}

fn path(tag: &str, create: bool) -> io::Result<PathBuf> {
    if tag.len() != 64 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other(
            "Invalid SSH clipboard connection identity",
        ));
    }
    Ok(provider_directory(create)?.join(format!("ssh-{tag}.view")))
}

impl Binding {
    /// A concurrent attach on the same connection cannot replace this view.
    pub fn hold(tag: &str) -> io::Result<Self> {
        let owner = Process::current()?;
        let mut lock = Lock::acquire(path(tag, true)?)?;
        lock.file.set_len(0)?;
        writeln!(lock.file, "{} {}", owner.pid, owner.start)?;
        Ok(Self { _lock: lock })
    }
}

/// Require a live registration and the original process start time. An
/// abandoned file left by a killed client cannot authorize a handoff.
pub fn lookup(tag: &str) -> io::Result<Process> {
    let file = Lock::open(&path(tag, false)?, false)?;
    let fd = file.as_raw_fd();
    if unsafe { libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return Err(io::Error::other("Original SSH clipboard view detached"));
    }
    let failure = io::Error::last_os_error();
    if failure.kind() != io::ErrorKind::WouldBlock {
        return Err(failure);
    }
    let mut identity = String::new();
    (&file).take(64).read_to_string(&mut identity)?;
    let rejected = || io::Error::other("Original SSH clipboard view changed");
    let (pid, start) = identity.trim_end().split_once(' ').ok_or_else(rejected)?;
    let process = Process {
        pid: pid.parse().map_err(|_| rejected())?,
        start: start.parse().map_err(|_| rejected())?,
    };
    if process.live() {
        Ok(process)
    } else {
        Err(rejected())
    }
}
