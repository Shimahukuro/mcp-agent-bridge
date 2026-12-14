use super::lock_diagnostics::{LockOpenError, LockProtectionFailure, lock_io_guidance};
use std::{fmt, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    ManagerThread,
    ExecutorRuntime,
    ManagerRuntime,
    StorageLock,
    DatabaseOpen,
    DatabaseSchema,
    DatabaseMigration,
    JobRecovery,
    StartupNotification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Detail {
    Rejected(&'static str),
    Io(io::ErrorKind, Option<i32>),
    Sqlite { primary: i32, extended: i32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StartupError {
    pub(super) stage: Stage,
    pub(super) detail: Detail,
    lock_protection: Option<LockProtectionFailure>,
}

impl Stage {
    pub(super) fn rejected(self, reason: &'static str) -> StartupError {
        StartupError {
            stage: self,
            detail: Detail::Rejected(reason),
            lock_protection: None,
        }
    }

    pub(super) fn io(self, error: io::Error) -> StartupError {
        StartupError {
            stage: self,
            detail: Detail::Io(error.kind(), error.raw_os_error()),
            lock_protection: None,
        }
    }

    pub(super) fn lock_open(self, error: LockOpenError) -> StartupError {
        StartupError {
            lock_protection: error.protection,
            ..self.io(error.io)
        }
    }

    pub(super) fn sqlite(self, error: rusqlite::Error) -> StartupError {
        let code = match &error {
            rusqlite::Error::SqlInputError { error, .. } => Some(error),
            _ => error.sqlite_error(),
        };
        if let Some(code) = code {
            let extended = code.extended_code.get();
            return StartupError {
                stage: self,
                detail: Detail::Sqlite {
                    primary: extended & 0xff,
                    extended,
                },
                lock_protection: None,
            };
        }
        self.rejected("sqlite_operation_failed")
    }
}

impl StartupError {
    pub(super) fn with_guidance(self) -> String {
        let guidance = match (self.stage, self.detail) {
            (Stage::StorageLock, Detail::Rejected("lock_contended")) => {
                "Wait for the Bridge or maintenance operation using the same DB to stop before retrying."
            }
            (Stage::StorageLock, Detail::Io(kind, _)) => {
                lock_io_guidance(kind, self.lock_protection)
            }
            _ => return self.to_string(),
        };
        format!("{self}\nLock guidance: {guidance}")
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stage = match self.stage {
            Stage::ManagerThread => "manager_thread",
            Stage::ExecutorRuntime => "executor_runtime",
            Stage::ManagerRuntime => "manager_runtime",
            Stage::StorageLock => "storage_lock",
            Stage::DatabaseOpen => "database_open",
            Stage::DatabaseSchema => "database_schema",
            Stage::DatabaseMigration => "database_migration",
            Stage::JobRecovery => "job_recovery",
            Stage::StartupNotification => "startup_notification",
        };
        write!(out, "Bridge startup failed [stage={stage}")?;
        match self.detail {
            Detail::Rejected(reason) => write!(out, " reason={reason}")?,
            Detail::Io(kind, errno) => {
                write!(out, " io_kind={kind:?}")?;
                if let Some(errno) = errno {
                    write!(out, " os_code={errno}")?;
                }
            }
            Detail::Sqlite { primary, extended } => {
                write!(out, " sqlite_primary={primary} sqlite_extended={extended}")?;
            }
        }
        write!(out, "]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_guidance_preserves_error_kind_and_os_code() {
        let error = Stage::StorageLock.lock_open(LockOpenError {
            io: io::Error::from_raw_os_error(22),
            protection: Some(LockProtectionFailure::ReadCloseFlags),
        });
        let message = error.with_guidance();
        let (summary, guidance) = message.split_once('\n').unwrap();
        assert_eq!(summary, error.to_string());
        assert!(summary.ends_with(" os_code=22]"));
        assert!(guidance.contains("F_GETFD"));

        let error = Stage::StorageLock.lock_open(LockOpenError {
            io: io::Error::from(io::ErrorKind::Unsupported),
            protection: Some(LockProtectionFailure::MissingCloseFlags),
        });
        let message = error.with_guidance();
        assert!(
            message.starts_with("Bridge startup failed [stage=storage_lock io_kind=Unsupported]\n")
        );
        assert!(message.contains("missing required close-on-exec or close-on-fork flags"));
    }
}
