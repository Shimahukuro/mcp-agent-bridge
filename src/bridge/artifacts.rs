use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    time::Duration,
};

use crate::{executor::Cancellation, platform::FileIdentity};
use tokio::time::Instant;

pub(super) const MAX_FILES: usize = 1000;
pub(super) const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
pub(super) const MAX_PATH_BYTES: usize = 1024;
pub(super) const MAX_SNAPSHOT_BYTES: usize = 64 * 1024;
pub(super) const MAX_SNAPSHOT_BYTES_PER_JOB: usize = 2 * 1024 * 1024;
const SCAN_TIME: Duration = Duration::from_secs(10);

#[cfg(test)]
pub(super) type ScanHook = std::sync::Arc<dyn Fn(Cancellation, Instant) + Send + Sync>;

pub(super) struct ScanControl<'a> {
    cancellation: &'a Cancellation,
    deadline: Instant,
    #[cfg(test)]
    before_read: Option<&'a ScanHook>,
}

impl<'a> ScanControl<'a> {
    pub(super) fn new(cancellation: &'a Cancellation, job_deadline: Option<Instant>) -> Self {
        let scan_deadline = Instant::now() + SCAN_TIME;
        Self {
            cancellation,
            deadline: job_deadline.map_or(scan_deadline, |limit| limit.min(scan_deadline)),
            #[cfg(test)]
            before_read: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_hook(mut self, hook: Option<&'a ScanHook>) -> Self {
        self.before_read = hook;
        self
    }

    fn check(&self) -> io::Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn check_before_read(&self) -> io::Result<()> {
        #[cfg(test)]
        if let Some(before_read) = self.before_read {
            before_read(self.cancellation.clone(), self.deadline);
        }
        self.check()
    }
}

#[derive(Debug, Default)]
pub(super) struct Snapshot {
    records: BTreeMap<String, Record>,
    omitted_paths: BTreeSet<String>,
    incomplete_enumeration: bool,
}

impl Snapshot {
    fn partial(&self) -> bool {
        self.incomplete_enumeration || !self.omitted_paths.is_empty()
    }

    fn could_contain(&self, path: &str) -> bool {
        self.incomplete_enumeration
            || self.omitted_paths.contains(path)
            || path
                .match_indices('/')
                .any(|(offset, _)| self.omitted_paths.contains(&path[..offset]))
    }
}

#[derive(Debug)]
pub(super) struct Record {
    pub size: u64,
    pub modified_at: String,
    pub sha256: String,
    pub content: Option<String>,
}

#[derive(Debug)]
pub(super) struct Change {
    pub path: String,
    pub kind: &'static str,
    pub record: Option<Record>,
}

pub(super) fn changes(mut before: Snapshot, mut after: Snapshot) -> (bool, Vec<Change>) {
    let partial = before.partial() || after.partial();
    let mut changes = Vec::new();
    for (path, record) in std::mem::take(&mut after.records) {
        let kind = match before.records.remove(&path) {
            Some(original)
                if (original.size, &original.modified_at, &original.sha256)
                    != (record.size, &record.modified_at, &record.sha256) =>
            {
                "modified"
            }
            None if !before.could_contain(&path) => "added",
            _ => continue,
        };
        changes.push(Change {
            path,
            kind,
            record: Some(record),
        });
    }
    changes.extend(
        before
            .records
            .into_keys()
            .filter(|path| !after.could_contain(path))
            .map(|path| Change {
                path,
                kind: "deleted",
                record: None,
            }),
    );
    changes.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    (partial, changes)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn capture(
    root: &Path,
    expected_identity: FileIdentity,
    paths: &[String],
    control: &ScanControl<'_>,
) -> io::Result<Snapshot> {
    control.check()?;
    unix::capture(root, expected_identity, paths, control)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn capture(
    _: &Path,
    _: FileIdentity,
    _: &[String],
    control: &ScanControl<'_>,
) -> io::Result<Snapshot> {
    control.check()?;
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::{
        FileIdentity, MAX_FILE_BYTES, MAX_FILES, MAX_PATH_BYTES, MAX_SNAPSHOT_BYTES,
        MAX_SNAPSHOT_BYTES_PER_JOB, Record, ScanControl, Snapshot,
    };
    use crate::bridge::types::utc_string;
    use sha2::{Digest, Sha256};
    use std::{
        ffi::{CStr, CString},
        fs::{File, Metadata, OpenOptions},
        io::{self, Read},
        mem::MaybeUninit,
        os::{
            fd::{AsRawFd, FromRawFd, IntoRawFd},
            unix::{
                ffi::OsStrExt,
                fs::{MetadataExt, OpenOptionsExt},
            },
        },
        path::{Component, Path},
        ptr::NonNull,
    };
    use time::UtcDateTime;

    const MAX_ENTRIES: usize = 4096;
    const MAX_DEPTH: usize = 32;
    const MAX_READ_BYTES: u64 = 64 * 1024 * 1024;
    const OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    const DIRECTORY_FLAGS: libc::c_int = OPEN_FLAGS | libc::O_DIRECTORY;

    pub(super) fn capture(
        root: &Path,
        expected_identity: FileIdentity,
        paths: &[String],
        control: &ScanControl<'_>,
    ) -> io::Result<Snapshot> {
        let directory = open_root(root, control)?;
        let metadata = directory.metadata()?;
        if FileIdentity::from_unix_metadata(&metadata) != expected_identity {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut scan = Scan {
            snapshot: Snapshot::default(),
            paths,
            control,
            entries: 0,
            files: 0,
            read_remaining: MAX_READ_BYTES,
            content_remaining: MAX_SNAPSHOT_BYTES_PER_JOB,
            device: metadata.dev(),
            mount: mount(&directory)?,
        };
        scan.directory(&directory, "", 0)?;
        // Reject a replaced or relocated workspace even if the original
        // directory remained accessible through the open descriptor.
        let current = open_root(root, control)?;
        if FileIdentity::from_unix_metadata(&current.metadata()?) != expected_identity
            || mount(&current)? != scan.mount
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        control.check()?;
        Ok(scan.snapshot)
    }

    fn open_root(path: &Path, control: &ScanControl<'_>) -> io::Result<File> {
        control.check()?;
        let mut components = path.components();
        if components.next() != Some(Component::RootDir) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut parent = OpenOptions::new()
            .read(true)
            .custom_flags(DIRECTORY_FLAGS)
            .open("/")?;
        for component in components {
            control.check()?;
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let name = CString::new(name.as_bytes())?;
            parent = open_at(&parent, &name, DIRECTORY_FLAGS)?;
        }
        Ok(parent)
    }

    fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        // SAFETY: the descriptor and C string stay valid through the call.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat transferred ownership of this new descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn stat_at(parent: &File, name: &CStr) -> io::Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstatat initializes the output on success and takes valid
        // inputs for the duration of this call.
        let result = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { stat.assume_init() })
    }

    #[cfg(target_os = "linux")]
    fn mount(file: &File) -> io::Result<u64> {
        let mut stat = MaybeUninit::<libc::statx>::uninit();
        // SAFETY: AT_EMPTY_PATH uses the live descriptor and statx initializes
        // the output structure on success.
        let result = unsafe {
            libc::statx(
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC,
                libc::STATX_MNT_ID,
                stat.as_mut_ptr(),
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let stat = unsafe { stat.assume_init() };
        if stat.stx_mask & libc::STATX_MNT_ID == 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(stat.stx_mnt_id)
    }

    #[cfg(target_os = "macos")]
    fn mount(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.dev())
    }

    // DIR owns a separate descriptor, so enumeration cannot affect the
    // descriptor passed to openat. Drop runs on every early return.
    struct Directory(NonNull<libc::DIR>);

    impl Directory {
        fn open(file: &File) -> io::Result<Self> {
            let descriptor = open_at(file, c".", DIRECTORY_FLAGS)?.into_raw_fd();
            // SAFETY: the descriptor is valid and fdopendir takes it on success.
            let result = unsafe { libc::fdopendir(descriptor) };
            if let Some(directory) = NonNull::new(result) {
                return Ok(Self(directory));
            }
            let error = io::Error::last_os_error();
            // SAFETY: we still own the descriptor on failure.
            drop(unsafe { File::from_raw_fd(descriptor) });
            Err(error)
        }

        fn next(&mut self) -> io::Result<Option<CString>> {
            #[cfg(target_os = "linux")]
            let errno = unsafe { libc::__errno_location() };
            #[cfg(target_os = "macos")]
            let errno = unsafe { libc::__error() };
            // SAFETY: errno belongs to this thread. The entry and its NUL
            // terminated name are valid until the next call or closedir.
            unsafe {
                *errno = 0;
                let entry = libc::readdir(self.0.as_ptr());
                if entry.is_null() {
                    return match *errno {
                        0 => Ok(None),
                        code => Err(io::Error::from_raw_os_error(code)),
                    };
                }
                Ok(Some(CStr::from_ptr((*entry).d_name.as_ptr()).to_owned()))
            }
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            // SAFETY: this is the only owner of the open DIR.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    struct Scan<'a> {
        snapshot: Snapshot,
        paths: &'a [String],
        control: &'a ScanControl<'a>,
        entries: usize,
        files: usize,
        read_remaining: u64,
        content_remaining: usize,
        device: u64,
        mount: u64,
    }

    impl Scan<'_> {
        fn directory(&mut self, parent: &File, prefix: &str, depth: usize) -> io::Result<()> {
            self.control.check()?;
            let before = parent.metadata()?;
            let mut directory = Directory::open(parent)?;
            loop {
                self.control.check()?;
                let Some(name) = directory.next()? else { break };
                self.control.check()?;
                if matches!(name.as_bytes(), b"." | b"..") {
                    continue;
                }
                if self.entries >= MAX_ENTRIES {
                    self.snapshot.incomplete_enumeration = true;
                    break;
                }
                self.entries += 1;
                let Ok(component) = name.to_str() else {
                    self.snapshot.incomplete_enumeration = true;
                    continue;
                };
                if ignored_component(component) {
                    continue;
                }
                let path = if prefix.is_empty() {
                    component.to_owned()
                } else {
                    format!("{prefix}/{component}")
                };
                if path.len() > MAX_PATH_BYTES
                    || component.contains(['\\', ':'])
                    || component.chars().any(unsafe_path_char)
                {
                    self.snapshot.incomplete_enumeration = true;
                    continue;
                }
                if self.entry(parent, depth, &name, &path).is_err() {
                    self.control.check()?;
                    self.snapshot.omitted_paths.insert(path);
                }
            }
            self.control.check()?;
            if !unchanged(&before, &parent.metadata()?) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        }

        fn entry(
            &mut self,
            parent: &File,
            depth: usize,
            name: &CStr,
            path: &str,
        ) -> io::Result<()> {
            let stat = stat_at(parent, name)?;
            match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR if depth < MAX_DEPTH => {
                    let directory = open_at(parent, name, DIRECTORY_FLAGS)?;
                    self.validate_entry(&directory, &stat)?;
                    let outcome = self
                        .directory(&directory, path, depth + 1)
                        .and_then(|()| self.validate_entry(&directory, &stat_at(parent, name)?));
                    if outcome.is_err() {
                        self.snapshot.records.retain(|known, _| {
                            known
                                .strip_prefix(path)
                                .is_none_or(|suffix| !suffix.starts_with('/'))
                        });
                    }
                    outcome?;
                }
                libc::S_IFREG if stat.st_nlink == 1 && self.files < MAX_FILES => {
                    self.files += 1;
                    let record = self.regular(parent, name, &stat, path)?;
                    if self
                        .snapshot
                        .records
                        .insert(path.to_owned(), record)
                        .is_some()
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                _ => return Err(io::ErrorKind::PermissionDenied.into()),
            }
            Ok(())
        }

        fn validate_entry(&self, file: &File, stat: &libc::stat) -> io::Result<Metadata> {
            let metadata = file.metadata()?;
            // Darwin has a signed dev_t and Linux has an unsigned one.
            #[allow(clippy::unnecessary_cast)]
            let device = stat.st_dev as u64;
            if metadata.dev() != self.device
                || metadata.dev() != device
                || metadata.ino() != stat.st_ino
                || mount(file)? != self.mount
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(metadata)
        }

        fn regular(
            &mut self,
            parent: &File,
            name: &CStr,
            stat: &libc::stat,
            path: &str,
        ) -> io::Result<Record> {
            let mut file = open_at(parent, name, OPEN_FLAGS | libc::O_NONBLOCK)?;
            let before = self.validate_entry(&file, stat)?;
            let size = before.len();
            if !before.is_file()
                || before.nlink() != 1
                || size > MAX_FILE_BYTES
                || size > self.read_remaining
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.read_remaining -= size;
            let mut hash = Sha256::new();
            let mut content = (self.paths.iter().any(|allowed| allowed == path)
                && size <= MAX_SNAPSHOT_BYTES as u64
                && size <= self.content_remaining as u64)
                .then(Vec::new);
            let mut buffer = [0; 16 * 1024];
            let mut remaining = size as usize;
            while remaining > 0 {
                self.control.check_before_read()?;
                let length = remaining.min(buffer.len());
                let read = match file.read(&mut buffer[..length]) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                let bytes = &buffer[..read];
                hash.update(bytes);
                if let Some(content) = &mut content {
                    content.extend_from_slice(bytes);
                }
                remaining -= read;
            }
            self.control.check()?;
            let current = stat_at(parent, name)?;
            let after = self.validate_entry(&file, &current)?;
            if current.st_mode & libc::S_IFMT != libc::S_IFREG || !unchanged(&before, &after) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let content = content.and_then(|bytes| String::from_utf8(bytes).ok());
            if let Some(text) = &content {
                self.content_remaining -= text.len();
            }
            let modified_at = UtcDateTime::from(before.modified()?);
            Ok(Record {
                size,
                modified_at: utc_string(modified_at),
                sha256: hash
                    .finalize()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                content,
            })
        }
    }

    fn unchanged(before: &Metadata, after: &Metadata) -> bool {
        before.len() == after.len()
            && before.nlink() == after.nlink()
            && before.mode() == after.mode()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
    }

    fn ignored_component(component: &str) -> bool {
        [".git", ".codex", "auth.json", ".env", ".aws", ".ssh"]
            .iter()
            .any(|reserved| component.eq_ignore_ascii_case(reserved))
            || component.to_ascii_lowercase().starts_with(".env.")
    }

    fn unsafe_path_char(ch: char) -> bool {
        ch.is_control()
            || matches!(
                ch,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::{bridge::artifacts::changes, executor::Cancellation};

        fn snapshot(root: &Path, identity: FileIdentity, paths: &[String]) -> io::Result<Snapshot> {
            capture(
                root,
                identity,
                paths,
                &ScanControl::new(&Cancellation::default(), None),
            )
        }
        use std::{fs, os::unix::fs::symlink, path::PathBuf};

        struct Fixture(PathBuf);

        impl Fixture {
            fn new() -> Self {
                let dir = std::env::temp_dir()
                    .canonicalize()
                    .unwrap()
                    .join(format!("bridge-artifacts-{}", uuid::Uuid::new_v4()));
                fs::create_dir(&dir).unwrap();
                Self(dir)
            }

            fn identity(&self) -> FileIdentity {
                FileIdentity::from_unix_metadata(&fs::metadata(&self.0).unwrap())
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn compares_changes_and_saves_only_allowed_immutable_utf8() {
            let fixture = Fixture::new();
            let root = &fixture.0;
            fs::write(root.join("delete"), "old").unwrap();
            fs::write(root.join("update"), "before").unwrap();
            let before = snapshot(root, fixture.identity(), &[]).unwrap();
            fs::remove_file(root.join("delete")).unwrap();
            fs::write(root.join("update"), "secret").unwrap();
            fs::create_dir(root.join("nested")).unwrap();
            fs::write(root.join("nested/add"), "hello").unwrap();
            fs::write(root.join("non-utf8"), [0xff]).unwrap();
            let after = snapshot(
                root,
                fixture.identity(),
                &["nested/add".into(), "non-utf8".into()],
            )
            .unwrap();
            fs::write(root.join("nested/add"), "replacement").unwrap();
            let (partial, changes) = changes(before, after);
            assert!(!partial);
            assert_eq!(changes.len(), 4);
            assert_eq!(changes[0].kind, "deleted");
            assert!(changes[0].record.is_none());
            assert_eq!(changes[1].path, "nested/add");
            let added = changes[1].record.as_ref().unwrap();
            assert_eq!(added.size, 5);
            assert_eq!(added.content.as_deref(), Some("hello"));
            assert_eq!(
                added.sha256,
                "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
            );
            assert!(changes[2].record.as_ref().unwrap().content.is_none());
            assert_eq!(changes[3].kind, "modified");
            assert!(changes[3].record.as_ref().unwrap().content.is_none());
        }

        #[test]
        fn excludes_links_management_names_and_unbounded_files() {
            let fixture = Fixture::new();
            let external = Fixture::new();
            fs::write(external.0.join("outside"), "fixture").unwrap();
            symlink(&external.0, fixture.0.join("outside-dir")).unwrap();
            fs::hard_link(external.0.join("outside"), fixture.0.join("hardlink")).unwrap();
            fs::create_dir(fixture.0.join(".git")).unwrap();
            fs::write(fixture.0.join(".git/config"), "fixture").unwrap();
            File::create(fixture.0.join("too-big"))
                .unwrap()
                .set_len(MAX_FILE_BYTES + 1)
                .unwrap();
            let snapshot = snapshot(&fixture.0, fixture.identity(), &[]).unwrap();
            assert!(snapshot.partial());
            assert!(snapshot.records.is_empty());
        }

        #[test]
        fn rejects_wrong_workspace_and_does_not_report_absence_from_partial_scan() {
            let first = Fixture::new();
            let second = Fixture::new();
            assert!(snapshot(&first.0, second.identity(), &[]).is_err());
            fs::write(first.0.join("maybe-deleted"), "fixture").unwrap();
            let before = snapshot(&first.0, first.identity(), &[]).unwrap();
            fs::remove_file(first.0.join("maybe-deleted")).unwrap();
            symlink(&second.0, first.0.join("maybe-deleted")).unwrap();
            fs::write(first.0.join("added"), "fixture").unwrap();
            let after = snapshot(&first.0, first.identity(), &[]).unwrap();
            let (partial, changes) = changes(before, after);
            assert!(partial);
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].kind, "added");
            assert_eq!(changes[0].path, "added");
        }
    }
}
