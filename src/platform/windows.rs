use super::{Child, Command, FileIdentity, io};
use crate::executor::StopMethod;
use std::{
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, GetProcessIdOfThread, OpenThread, ResumeThread,
            THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
        },
    },
};

pub(crate) struct Boundary {
    job: OwnedHandle,
    leader: u32,
}

impl Boundary {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        // SAFETY: null arguments create an unnamed, non-inheritable job.
        let job = owned(unsafe { CreateJobObjectW(null_mut(), null_mut()) })?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits has the layout and length of the selected Win32 information class.
        checked(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;

        let mut child = command
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        match attach_and_resume(&child, &job) {
            Ok(leader) => Ok((child, Self { job, leader })),
            Err(error) => {
                let _ = child.start_kill();
                Err(error)
            }
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.leader
    }

    pub(crate) fn stop_method(force: bool) -> Option<StopMethod> {
        force.then_some(StopMethod::Forced)
    }

    pub(crate) fn signal(&self, _force: bool) -> io::Result<bool> {
        // SAFETY: the handle remains owned by this boundary during the operation.
        checked(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) }).map(|()| true)
    }

    pub(crate) fn is_empty(&self) -> io::Result<bool> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: accounting is writable storage of the size required by the information class.
        checked(unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut accounting).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                null_mut(),
            )
        })?;
        Ok(accounting.ActiveProcesses == 0)
    }

    pub(crate) fn force_after_leader_exit(&self) -> io::Result<bool> {
        if self.is_empty()? {
            return Ok(false);
        }
        self.signal(true)?;
        Ok(true)
    }
}

fn attach_and_resume(child: &Child, job: &OwnedHandle) -> io::Result<u32> {
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("missing suspended child identifier"))?;
    let handle = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("missing suspended process handle"))?;
    // SAFETY: both handles remain owned by the caller. The process is still suspended.
    checked(unsafe { AssignProcessToJobObject(job.as_raw_handle(), handle) })?;
    let tid = primary_thread(pid)?;
    // SAFETY: OpenThread returns a new handle for the system-wide thread identifier.
    let thread = owned(unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
            0,
            tid,
        )
    })?;
    // SAFETY: the thread handle is live and has query permissions.
    if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } != pid {
        return Err(io::Error::other(
            "primary thread no longer belongs to suspended child",
        ));
    }
    // SAFETY: the verified thread is inside the managed job and the handle allows resumption.
    match unsafe { ResumeThread(thread.as_raw_handle()) } {
        1 => Ok(pid),
        u32::MAX => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other("unexpected primary thread suspend count")),
    }
}

fn primary_thread(pid: u32) -> io::Result<u32> {
    // SAFETY: TH32CS_SNAPTHREAD ignores the process argument and returns a new snapshot.
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..THREADENTRY32::default()
    };
    // SAFETY: entry is writable and dwSize is set to its layout size.
    checked(unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) })?;
    let mut thread_id = None;
    loop {
        if entry.th32OwnerProcessID == pid && thread_id.replace(entry.th32ThreadID).is_some() {
            return Err(io::Error::other("suspended child has more than one thread"));
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: entry remains writable and the snapshot is valid until it is dropped.
        if unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(error);
        }
    }
    thread_id.ok_or_else(|| io::Error::other("suspended child has no primary thread"))
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: callers transfer a newly returned, uniquely owned Win32 handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn checked(value: i32) -> io::Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn identity(path: &std::path::Path) -> io::Result<FileIdentity> {
    use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns a valid handle and info is writable storage for the API.
    checked(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    Ok(FileIdentity {
        volume: info.dwVolumeSerialNumber.into(),
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}
