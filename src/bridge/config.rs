use crate::{
    executor::{ExecutionScope, MAX_PROMPT_BYTES},
    platform::{self, FileIdentity},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Component, Path, PathBuf},
};

pub(super) const MAX_SESSION_IDLE_DAYS: u32 = 36_500;
pub const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_CHILD_OUTPUT: usize = crate::process::MAX_OUTPUT;

#[derive(Clone, Copy, Debug)]
pub enum ConfigError {
    File,
    Syntax,
    Values,
    Paths,
    Platform,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    schema_version: u32,
    #[serde(default)]
    pub server: Server,
    pub codex: Codex,
    #[serde(default)]
    pub jobs: Jobs,
    #[serde(default)]
    pub sessions: Sessions,
    pub storage: Storage,
    pub workspaces: BTreeMap<String, Workspace>,
    #[serde(default)]
    security: Security,
    #[serde(skip)]
    pub(super) protected_paths: Vec<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sessions {
    pub idle_days: Option<u32>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub name: String,
    transport: String,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            name: "mcp-agent-bridge".into(),
            transport: "stdio".into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Codex {
    pub executable: PathBuf,
    pub home: PathBuf,
    pub schema_directory: Option<PathBuf>,
    pub approval: Option<CliApproval>,
    #[serde(default)]
    default_profile: Profile,
    #[serde(default)]
    allow_api_key_auth: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CliApproval {
    pub version: String,
    pub interpreter: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    #[default]
    ReadOnly,
    WorkspaceWrite,
}

impl Profile {
    pub(super) fn parse(profile: &str) -> Option<Self> {
        match profile {
            "read-only" => Some(Self::ReadOnly),
            "workspace-write" => Some(Self::WorkspaceWrite),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Jobs {
    pub max_concurrent: u32,
    pub max_queued: usize,
    pub default_timeout_seconds: u64,
    pub max_timeout_seconds: u64,
    pub queue_timeout_seconds: u64,
    pub cancel_grace_seconds: u64,
    pub max_prompt_bytes: usize,
    pub max_log_bytes_per_job: usize,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            max_concurrent: 1,
            max_queued: 16,
            default_timeout_seconds: 600,
            max_timeout_seconds: 3600,
            queue_timeout_seconds: 600,
            cancel_grace_seconds: 5,
            max_prompt_bytes: MAX_PROMPT_BYTES,
            max_log_bytes_per_job: MAX_CHILD_OUTPUT,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub database: PathBuf,
    pub log_directory: PathBuf,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    #[serde(default = "default_warning")]
    pub warn_capacity_percent: u64,
    #[serde(default)]
    auto_delete: bool,
    retention_days: Option<u32>,
    #[serde(default = "enabled")]
    pub retain_prompt: bool,
    #[serde(default = "enabled")]
    pub retain_result: bool,
    #[serde(default = "enabled")]
    pub retain_stdout: bool,
    #[serde(default = "enabled")]
    pub retain_stderr: bool,
    #[serde(default = "enabled")]
    pub retain_jsonl: bool,
}

fn default_max_bytes() -> u64 {
    1024 * 1024 * 1024
}
fn default_warning() -> u64 {
    80
}
fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub path: PathBuf,
    pub project_id: Option<String>,
    #[serde(default = "enabled")]
    pub allow_read: bool,
    #[serde(default)]
    pub allow_write: bool,
    #[serde(default)]
    pub allow_model_submission: bool,
    #[serde(default)]
    pub allow_agent_network: bool,
    #[serde(default)]
    pub release: Release,
    #[serde(skip)]
    identity: Option<FileIdentity>,
}

impl Workspace {
    pub fn identity(&self) -> FileIdentity {
        self.identity.expect("validated workspace")
    }

    pub fn readable(&self) -> bool {
        self.allow_read && workspace_identity(&self.path).ok() == self.identity
    }

    pub fn scope(&self, id: &str, profile: Profile) -> Result<ExecutionScope, ()> {
        if !self.readable() || (profile == Profile::WorkspaceWrite && !self.allow_write) {
            return Err(());
        }
        let scope = ExecutionScope {
            workspace: self.path.clone(),
            permission_profile: profile_id(id, profile),
            allow_read: self.allow_read,
            allow_write: profile == Profile::WorkspaceWrite,
            allow_agent_network: self.allow_agent_network,
            allow_model_submission: self.allow_model_submission,
            configuration_generation: 0,
            authentication_generation: 0,
        };
        scope.validate().map_err(|_| ())?;
        Ok(scope)
    }
}

pub fn profile_id(id: &str, profile: Profile) -> String {
    format!("bridge-{id}-{}", profile.as_str())
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Release {
    pub result_text: bool,
    pub artifact_metadata: bool,
    pub artifact_content: bool,
    #[serde(skip_serializing)]
    pub(super) artifact_content_paths: Vec<String>,
    pub logs: Logs,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Logs {
    #[default]
    Disabled,
    Summary,
    Redacted,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Security {
    allow_full_access: bool,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        if !cfg!(unix) {
            return Err(ConfigError::Platform);
        }
        let file = absolute(
            &std::env::current_dir().map_err(|_| ConfigError::File)?,
            path,
        )?;
        let file = existing(&file)?;
        protected_file(&file)?;
        let source = read_limited(&file, MAX_CONFIG_BYTES)?;
        let mut config: Self = toml::from_str(&source).map_err(|_| ConfigError::Syntax)?;
        config.validate_values()?;
        config.resolve_paths(&file)?;
        Ok(config)
    }

    fn validate_values(&self) -> Result<(), ConfigError> {
        let jobs = &self.jobs;
        let storage = &self.storage;
        if !matches!(self.schema_version, 1 | 2)
            || !valid_id(&self.server.name)
            || self.server.name.contains('_')
            || self.server.transport != "stdio"
            || self.codex.default_profile != Profile::ReadOnly
            || self.codex.allow_api_key_auth
            || self.security.allow_full_access
            || jobs.max_concurrent != 1
            || !(1..=128).contains(&jobs.max_queued)
            || !(1..=3600).contains(&jobs.max_timeout_seconds)
            || !(1..=jobs.max_timeout_seconds).contains(&jobs.default_timeout_seconds)
            || !(1..=3600).contains(&jobs.queue_timeout_seconds)
            || !(1..=30).contains(&jobs.cancel_grace_seconds)
            || !(1..=MAX_PROMPT_BYTES).contains(&jobs.max_prompt_bytes)
            || !(4096..=MAX_CHILD_OUTPUT).contains(&jobs.max_log_bytes_per_job)
            || !(64 * 1024 * 1024..=1024_u64.pow(4)).contains(&storage.max_bytes)
            || !(50..=95).contains(&storage.warn_capacity_percent)
            || self.sessions.idle_days.is_some_and(|days| {
                self.schema_version != 2 || !(1..=MAX_SESSION_IDLE_DAYS).contains(&days)
            })
            || storage.auto_delete
            || storage.retention_days.is_some()
            || self.workspaces.is_empty()
        {
            return Err(ConfigError::Values);
        }
        for (id, workspace) in &self.workspaces {
            let release = &workspace.release;
            let project_valid = match self.schema_version {
                1 => workspace.project_id.is_none(),
                _ => workspace.project_id.as_deref().is_some_and(valid_id),
            };
            if !valid_id(id)
                || !project_valid
                || (!workspace.allow_read
                    && (workspace.allow_write
                        || workspace.allow_model_submission
                        || workspace.allow_agent_network
                        || release.result_text
                        || release.artifact_metadata
                        || release.artifact_content
                        || release.logs != Logs::Disabled))
                || (release.result_text && !storage.retain_result)
                || (release.artifact_content
                    && (!release.artifact_metadata || release.artifact_content_paths.is_empty()))
                || (!release.artifact_content && !release.artifact_content_paths.is_empty())
                || !valid_artifact_paths(&release.artifact_content_paths)
                || (release.logs == Logs::Redacted
                    && !(storage.retain_stdout || storage.retain_stderr))
            {
                return Err(ConfigError::Values);
            }
        }
        Ok(())
    }

    fn resolve_paths(&mut self, file: &Path) -> Result<(), ConfigError> {
        let base = file.parent().ok_or(ConfigError::Paths)?;
        self.codex.executable = absolute(base, &self.codex.executable)?;
        if let Some(interpreter) = self
            .codex
            .approval
            .as_mut()
            .and_then(|approval| approval.interpreter.as_mut())
        {
            *interpreter = absolute(base, interpreter)?;
        }
        if self.codex.approval.is_none() {
            self.codex.executable =
                fs::canonicalize(&self.codex.executable).map_err(|_| ConfigError::Paths)?;
            executable_file(&self.codex.executable)?;
        }
        self.codex.home = existing(&absolute(base, &self.codex.home)?)?;
        private_dir(&self.codex.home)?;
        if let Some(schema) = &mut self.codex.schema_directory {
            *schema = existing(&absolute(base, schema)?)?;
            private_dir(schema)?;
        }
        self.storage.log_directory = existing(&absolute(base, &self.storage.log_directory)?)?;
        private_dir(&self.storage.log_directory)?;
        let database = absolute(base, &self.storage.database)?;
        let parent = existing(database.parent().ok_or(ConfigError::Paths)?)?;
        private_dir(&parent)?;
        let filename = database
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(ConfigError::Paths)?;
        if !(filename.ends_with(".db") || filename.ends_with(".sqlite"))
            || !filename
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err(ConfigError::Paths);
        }
        self.storage.database = parent.join(filename);

        let mut protected = vec![
            file,
            self.codex.executable.as_path(),
            &self.codex.home,
            parent.as_path(),
            &self.storage.log_directory,
        ];
        protected.extend(self.codex.schema_directory.as_deref());
        // A log directory may live beneath the database parent, in a sibling
        // of the database. All other management roles must be disjoint.
        let mut disjoint = vec![file, self.codex.executable.as_path(), &self.codex.home];
        disjoint.extend(self.codex.schema_directory.as_deref());
        disjoint.extend([parent.as_path()]);
        for (index, path) in disjoint.iter().enumerate() {
            if disjoint[..index].iter().any(|other| overlaps(path, other)) {
                return Err(ConfigError::Paths);
            }
            if index + 1 != disjoint.len() && overlaps(path, &self.storage.log_directory) {
                return Err(ConfigError::Paths);
            }
        }
        if parent.starts_with(&self.storage.log_directory) {
            return Err(ConfigError::Paths);
        }

        let mut roots: Vec<(PathBuf, FileIdentity)> = Vec::new();
        for workspace in self.workspaces.values_mut() {
            workspace.path = existing(&absolute(base, &workspace.path)?)?;
            let identity = workspace_identity(&workspace.path)?;
            if protected.iter().any(|path| overlaps(path, &workspace.path))
                || roots
                    .iter()
                    .any(|(path, known)| *known == identity || overlaps(path, &workspace.path))
            {
                return Err(ConfigError::Paths);
            }
            workspace.identity = Some(identity);
            roots.push((workspace.path.clone(), identity));
        }
        self.protected_paths = protected
            .into_iter()
            .filter(|path| *path != self.codex.executable)
            .map(Path::to_owned)
            .chain(roots.into_iter().map(|(path, _)| path))
            .collect();
        Ok(())
    }
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

fn valid_artifact_paths(paths: &[String]) -> bool {
    paths.len() <= 64
        && paths.iter().enumerate().all(|(index, path)| {
            !path.is_empty()
                && path.len() <= 1024
                && !path.contains(['\\', ':', '\0'])
                && !paths[..index]
                    .iter()
                    .any(|other| other.eq_ignore_ascii_case(path))
                && path.split('/').all(|part| {
                    let name = part
                        .split('.')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_uppercase();
                    !part.is_empty()
                        && !part.ends_with(['.', ' '])
                        && !part.chars().any(char::is_control)
                        && !matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                        && !["COM", "LPT"].iter().any(|prefix| {
                            name.strip_prefix(prefix).is_some_and(|suffix| {
                                matches!(
                                    suffix,
                                    "1" | "2"
                                        | "3"
                                        | "4"
                                        | "5"
                                        | "6"
                                        | "7"
                                        | "8"
                                        | "9"
                                        | "¹"
                                        | "²"
                                        | "³"
                                )
                            })
                        })
                })
        })
}

pub fn overlaps(a: &Path, b: &Path) -> bool {
    within(a, b) || within(b, a)
}

pub(super) fn within(path: &Path, parent: &Path) -> bool {
    // macOS volumes can be case insensitive. Reject ambiguity even on a
    // case-sensitive volume instead of granting two names for one boundary.
    path.starts_with(parent)
        || (cfg!(target_os = "macos")
            && PathBuf::from(path.to_string_lossy().to_lowercase())
                .starts_with(parent.to_string_lossy().to_lowercase()))
}

fn absolute(base: &Path, path: &Path) -> Result<PathBuf, ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(ConfigError::Paths);
    }
    let joined = base.join(path);
    let mut clean = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                // Never collapse a symlink/.. into a different path.
                existing(&clean)?;
                if !clean.pop() {
                    return Err(ConfigError::Paths);
                }
            }
            Component::CurDir => {}
            _ => clean.push(component),
        }
    }
    if !clean.is_absolute() || clean.to_str().is_none() {
        return Err(ConfigError::Paths);
    }
    Ok(clean)
}

pub fn existing(path: &Path) -> Result<PathBuf, ConfigError> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        if fs::symlink_metadata(&prefix)
            .map_err(|_| ConfigError::Paths)?
            .is_symlink()
        {
            return Err(ConfigError::Paths);
        }
    }
    fs::canonicalize(path).map_err(|_| ConfigError::Paths)
}

pub(super) fn workspace_identity(path: &Path) -> Result<FileIdentity, ConfigError> {
    if existing(path)? != path || !path.is_dir() {
        return Err(ConfigError::Paths);
    }
    safe_ancestors(path)?;
    platform::identity(path).map_err(|_| ConfigError::Paths)
}

pub(super) fn executable_file(path: &Path) -> Result<(), ConfigError> {
    let metadata = fs::metadata(path).map_err(|_| ConfigError::Paths)?;
    if !metadata.is_file() {
        return Err(ConfigError::Paths);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(ConfigError::Paths);
        }
    }
    Ok(())
}

pub(super) fn open_regular(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

pub fn read_limited(path: &Path, maximum: u64) -> Result<String, ConfigError> {
    let mut text = String::new();
    open_regular(path)
        .map_err(|_| ConfigError::File)?
        .take(maximum + 1)
        .read_to_string(&mut text)
        .map_err(|_| ConfigError::File)?;
    if text.len() as u64 > maximum {
        return Err(ConfigError::File);
    }
    Ok(text)
}

pub fn private_dir(path: &Path) -> Result<(), ConfigError> {
    safe_ancestors(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| ConfigError::Paths)?;
    if !metadata.is_dir() || !private_owner(&metadata, 0o700) || has_acl_grant(path) {
        return Err(ConfigError::Paths);
    }
    Ok(())
}

pub fn private_file(path: &Path) -> Result<(), ConfigError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| ConfigError::Paths)?;
    if !metadata.is_file()
        || !private_owner(&metadata, 0o600)
        || !single_link(&metadata)
        || has_acl_grant(path)
    {
        return Err(ConfigError::Paths);
    }
    Ok(())
}

fn protected_file(path: &Path) -> Result<(), ConfigError> {
    safe_ancestors(path.parent().ok_or(ConfigError::Paths)?)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| ConfigError::Paths)?;
    if !metadata.is_file()
        || !trusted_metadata(&metadata)
        || !single_link(&metadata)
        || has_acl_grant(path)
    {
        return Err(ConfigError::Paths);
    }
    Ok(())
}

fn safe_ancestors(path: &Path) -> Result<(), ConfigError> {
    for dir in path.ancestors() {
        let metadata = fs::symlink_metadata(dir).map_err(|_| ConfigError::Paths)?;
        if !metadata.is_dir() || !trusted_directory(&metadata) || has_acl_grant(dir) {
            return Err(ConfigError::Paths);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn private_owner(metadata: &fs::Metadata, allowed: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & (0o7777 & !allowed) == 0
}

#[cfg(unix)]
fn single_link(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink() == 1
}

#[cfg(unix)]
fn trusted_metadata(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (metadata.uid() == 0 || metadata.uid() == unsafe { libc::geteuid() })
        && metadata.mode() & 0o7022 == 0
}

#[cfg(unix)]
fn trusted_directory(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    trusted_metadata(metadata) || metadata.uid() == 0 && metadata.mode() & 0o1000 != 0
}

#[cfg(not(unix))]
fn private_owner(_: &fs::Metadata, _: u32) -> bool {
    false
}
#[cfg(not(unix))]
fn single_link(_: &fs::Metadata) -> bool {
    false
}
#[cfg(not(unix))]
fn trusted_metadata(_: &fs::Metadata) -> bool {
    false
}
#[cfg(not(unix))]
fn trusted_directory(_: &fs::Metadata) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn has_acl_grant(path: &Path) -> bool {
    use std::{
        ffi::{CString, c_char, c_int, c_void},
        os::unix::ffi::OsStrExt,
        ptr,
    };

    const EXTENDED: c_int = 0x100;
    const DENY: c_int = 2;
    const FIRST: c_int = 0;
    const NEXT: c_int = -1;
    unsafe extern "C" {
        fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // Darwin returns an owned ACL or NULL. Each entry is borrowed until the
    // ACL is freed. Only deny entries can coexist with the POSIX mode check.
    unsafe {
        let acl = acl_get_link_np(path.as_ptr(), EXTENDED);
        if acl.is_null() {
            return !matches!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ENOENT | libc::ENOATTR | libc::EOPNOTSUPP)
            );
        }
        let mut index = FIRST;
        let mut entry = ptr::null_mut();
        let grants = loop {
            if acl_get_entry(acl, index, &mut entry) != 0 {
                break std::io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL);
            }
            let mut tag = 0;
            if acl_get_tag_type(entry, &mut tag) != 0 || tag != DENY {
                break true;
            }
            index = NEXT;
        };
        acl_free(acl);
        grants
    }
}

#[cfg(not(target_os = "macos"))]
fn has_acl_grant(_: &Path) -> bool {
    // On Linux, the POSIX group mode includes the ACL mask.
    false
}
