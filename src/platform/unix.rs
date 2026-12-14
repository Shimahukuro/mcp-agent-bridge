use super::{Child, Command, FileIdentity, io};
use crate::executor::StopMethod;

pub(crate) struct Boundary(libc::pid_t);

impl Boundary {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        let mut child = command.process_group(0).spawn()?;
        let Some(group) = child
            .id()
            .and_then(|pid| libc::pid_t::try_from(pid).ok())
            .filter(|id| *id > 1)
        else {
            let _ = child.start_kill();
            return Err(io::Error::other("invalid process group identifier"));
        };
        Ok((child, Self(group)))
    }

    pub(crate) fn id(&self) -> u32 {
        self.0 as u32
    }

    pub(crate) fn stop_method(force: bool) -> Option<StopMethod> {
        Some(if force {
            StopMethod::Forced
        } else {
            StopMethod::Terminated
        })
    }

    pub(crate) fn force_after_leader_exit(&self) -> io::Result<bool> {
        // A PGID can be reused after its leader and last member are reaped.
        Ok(false)
    }

    pub(crate) fn signal(&self, force: bool) -> io::Result<bool> {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        self.send(signal)
    }

    pub(crate) fn is_empty(&self) -> io::Result<bool> {
        self.send(0).map(|exists| !exists)
    }

    fn send(&self, signal: libc::c_int) -> io::Result<bool> {
        // SAFETY: self.0 is a validated group leader PID from spawn(process_group(0)).
        if unsafe { libc::kill(-self.0, signal) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        }
    }
}

pub(crate) fn identity(path: &std::path::Path) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path)?;
    Ok(FileIdentity {
        volume: metadata.dev(),
        index: metadata.ino(),
    })
}
