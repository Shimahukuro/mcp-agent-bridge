use crate::Result;
use mcp_agent_bridge::bridge::lock_diagnostics::{
    LockError, LockGuard, LockProtectionFailure, LockTarget, Operation, lock_io_guidance,
};
use std::{
    ffi::{CString, c_int, c_void},
    fs::{File, Metadata, OpenOptions, TryLockError},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    ptr,
};

pub fn absolute(base: &Path, value: &str) -> Result<PathBuf> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err("パスが空か、制御文字を含んでいます。".into());
    }
    let joined = base.join(value);
    if joined.components().any(|part| part == Component::ParentDir) {
        return Err(format!("パスを .. を含まない実パスで指定してください: {value}").into());
    }
    Ok(joined.components().collect())
}

pub fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("パスを確認できません: {} ({error})", path.display()).into()),
    }
}

pub fn safe_dir(path: &Path) -> Result<Metadata> {
    let ancestors: Vec<_> = path.ancestors().collect();
    for ancestor in ancestors.into_iter().rev() {
        let metadata = ancestor.symlink_metadata().map_err(|error| {
            format!(
                "ディレクトリを確認できません: {} ({error})",
                ancestor.display()
            )
        })?;
        let root_sticky = metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
        let trusted =
            (metadata.uid() == 0 || metadata.uid() == uid()) && metadata.mode() & 0o7022 == 0;
        if !metadata.is_dir() || !(trusted || root_sticky) || has_acl_grant(ancestor)? {
            return Err(
                format!("リンクまたは安全でないディレクトリ: {}", ancestor.display()).into(),
            );
        }
    }
    Ok(path.symlink_metadata()?)
}

pub fn private_dir(path: &Path) -> Result<()> {
    let metadata = safe_dir(path)?;
    if metadata.uid() != uid() || metadata.mode() & 0o7777 != 0o700 {
        return Err(format!(
            "所有者だけが使える 0700 のディレクトリが必要です: {}",
            path.display()
        )
        .into());
    }
    Ok(())
}

pub fn owner_file(path: &Path, mode: Option<u32>) -> Result<()> {
    let metadata = path
        .symlink_metadata()
        .map_err(|error| format!("ファイルを確認できません: {} ({error})", path.display()))?;
    if !metadata.is_file()
        || metadata.uid() != uid()
        || metadata.nlink() != 1
        || metadata.mode() & 0o7022 != 0
        || mode.is_some_and(|mode| metadata.mode() & 0o7777 != mode)
        || has_acl_grant(path)?
    {
        return Err(format!(
            "リンク、所有者、または権限を確認してください: {}",
            path.display()
        )
        .into());
    }
    Ok(())
}

pub fn open_owner(path: &Path) -> Result<File> {
    owner_file(path, None)?;
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?)
}

pub fn lock(path: &Path, operation: &Operation, kind: LockTarget) -> Result<LockGuard> {
    let (stage, owner) = match kind {
        LockTarget::Database => ("storage_lock", "同じ DB を使う Bridge または保守・導入支援"),
        LockTarget::Authentication => ("authentication_lock", "同じ専用ホームを使う導入支援"),
    };
    operation
        .acquire(path, kind, || -> Result<File> {
            if present(path)? {
                owner_file(path, Some(0o600))?;
            }
            let file = kind.open_file(path, true).map_err(|error| {
                lock_io_notice(&error.io, error.protection)
            })?;
            owner_file(path, Some(0o600))?;
            Ok(file)
        })
        .map_err(|error| match error {
            LockError::Open(error) => {
                format!("ロックの準備に失敗しました [stage={stage}]: {error}").into()
            }
            LockError::Acquire(TryLockError::WouldBlock) => format!(
                "ロックを取得できません [stage={stage} reason=lock_contended]: {}。{owner}が終了してからやり直してください。",
                path.display()
            )
            .into(),
            LockError::Acquire(TryLockError::Error(error)) => format!(
                "ロックを取得できません [stage={stage}]: {}",
                lock_io_notice(&error, None)
            )
            .into(),
        })
}

fn lock_io_notice(error: &io::Error, protection: Option<LockProtectionFailure>) -> String {
    let kind = error.kind();
    let os_code = error
        .raw_os_error()
        .map_or_else(String::new, |code| format!(" os_code={code}"));
    format!(
        "[io_kind={kind:?}{os_code}]: {error}\nLock guidance: {}",
        lock_io_guidance(kind, protection)
    )
}

pub fn uid() -> u32 {
    // geteuid has no pointer arguments and does not change process state.
    unsafe { libc::geteuid() }
}

pub fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn existing_identity(path: &Path) -> Result<Option<(u64, u64)>> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(identity(&metadata))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("パスを確認できません: {} ({error})", path.display()).into()),
    }
}

fn contains<'a>(root: &Path, candidates: impl Iterator<Item = &'a Path>) -> Result<bool> {
    let Some(root) = existing_identity(root)? else {
        return Ok(false);
    };
    for candidate in candidates {
        if existing_identity(candidate)? == Some(root) {
            return Ok(true);
        }
    }
    Ok(false)
}

// The leaf may not exist yet (e.g. a new schema or DB), while its
// existing ancestors still identify the volume's actual directories.
pub fn strict_child(path: &Path, root: &Path) -> Result<bool> {
    contains(root, path.ancestors().skip(1))
}

pub fn within(path: &Path, root: &Path) -> Result<bool> {
    contains(root, path.ancestors())
}

pub fn overlaps(left: &Path, right: &Path) -> Result<bool> {
    Ok(within(left, right)? || within(right, left)?)
}

pub fn publish(source: &Path, target: &Path) -> Result<()> {
    let from = CString::new(source.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    // RENAME_EXCL publishes without replacing a file, link, or empty directory.
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result != 0 {
        return Err(format!(
            "既存のパスを保持して配置を中止しました: {} ({})",
            target.display(),
            io::Error::last_os_error()
        )
        .into());
    }
    Ok(())
}

fn has_acl_grant(path: &Path) -> Result<bool> {
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ACL_EXTENDED_DENY: c_int = 2;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    unsafe extern "C" {
        fn acl_get_link_np(path: *const libc::c_char, kind: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    let path = CString::new(path.as_os_str().as_bytes())?;
    // Darwin owns the ACL until acl_free; its entries are borrowed.
    unsafe {
        let acl = acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENOENT | libc::ENOATTR | libc::EOPNOTSUPP) => Ok(false),
                _ => Err(error.into()),
            };
        }
        let mut index = ACL_FIRST_ENTRY;
        let mut entry = ptr::null_mut();
        let result = loop {
            if acl_get_entry(acl, index, &mut entry) != 0 {
                let error = io::Error::last_os_error();
                break if error.raw_os_error() == Some(libc::EINVAL) {
                    Ok(false)
                } else {
                    Err(error.into())
                };
            }
            let mut tag = 0;
            if acl_get_tag_type(entry, &mut tag) != 0 || tag != ACL_EXTENDED_DENY {
                break Ok(true);
            }
            index = ACL_NEXT_ENTRY;
        };
        acl_free(acl);
        result
    }
}
