use std::io;
use tokio::process::{Child, Command};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{Boundary, identity};

#[cfg(not(any(unix, windows)))]
mod unsupported {
    use super::{Child, Command, io};
    use crate::executor::StopMethod;

    pub(crate) struct Boundary;

    pub(crate) fn identity(_: &std::path::Path) -> io::Result<super::FileIdentity> {
        Err(io::ErrorKind::Unsupported.into())
    }

    impl Boundary {
        pub(crate) fn spawn(_: &mut Command) -> io::Result<(Child, Self)> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub(crate) fn id(&self) -> u32 {
            0
        }

        pub(crate) fn stop_method(_: bool) -> Option<StopMethod> {
            None
        }

        pub(crate) fn force_after_leader_exit(&self) -> io::Result<bool> {
            Ok(false)
        }

        pub(crate) fn signal(&self, _: bool) -> io::Result<bool> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub(crate) fn is_empty(&self) -> io::Result<bool> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}
#[cfg(not(any(unix, windows)))]
pub(crate) use unsupported::{Boundary, identity};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Boundary, identity};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileIdentity {
    volume: u64,
    index: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl FileIdentity {
    pub(crate) fn from_unix_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            volume: metadata.dev(),
            index: metadata.ino(),
        }
    }
}
