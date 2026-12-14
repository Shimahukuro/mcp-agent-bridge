use super::{
    cli::CliLaunch,
    config::{self, Config, Profile, Workspace},
    types::ApiError,
};
use crate::{
    app_server::{AppServerExecutor, ManagedLaunch, ManagedTurn, Runtime},
    executor::{
        Backend, Cancellation, ExecutionError, ExecutionReport, ExecutionRequest, ExecutionScope,
        Executor, MockExecutor,
    },
    platform::{self, FileIdentity},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub enum ExecutionBackend {
    Mock(MockExecutor),
    #[cfg(test)]
    Controlled(tokio::sync::mpsc::UnboundedSender<ControlledRun>),
    #[cfg(all(test, unix))]
    ManagedFixture(Box<AppServerExecutor>, Option<ManagedBindings>),
    Managed(Box<Managed>),
    Disabled,
}

#[cfg(test)]
pub(super) struct ControlledRun {
    pub request: ExecutionRequest,
    pub cancellation: Cancellation,
    pub finish: tokio::sync::oneshot::Sender<ExecutionReport>,
}

impl ExecutionBackend {
    pub fn prepare(config: &Config, mock: bool) -> Result<Self, ()> {
        if mock {
            return Ok(Self::Mock(MockExecutor {
                latency: Duration::from_millis(1250),
                output: Ok("Synthetic mock result.".into()),
            }));
        }
        if config.codex.schema_directory.is_none() {
            return Ok(Self::Disabled);
        }
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Ok(Self::Disabled);
        }
        Managed::new(config).map(|backend| Self::Managed(Box::new(backend)))
    }

    pub fn kind(&self) -> Backend {
        match self {
            Self::Mock(_) => Backend::Mock,
            #[cfg(test)]
            Self::Controlled(_) => Backend::Mock,
            _ => Backend::AppServer,
        }
    }

    pub fn name(&self) -> &'static str {
        match self.kind() {
            Backend::Mock => "mock",
            Backend::AppServer => "app-server",
        }
    }

    pub fn check_managed_available(&self) -> Result<(), ApiError> {
        let executor = match self {
            Self::Managed(managed) => &managed.executor,
            #[cfg(all(test, unix))]
            Self::ManagedFixture(executor, _) => executor,
            _ => return Ok(()),
        };
        executor
            .managed_available()
            .map_err(|_| ApiError::IsolationUnavailable)
    }

    pub(super) fn cli_revoked(&self) -> bool {
        matches!(self, Self::Managed(managed) if managed.policy.revoked.load(Ordering::Acquire))
    }

    pub fn check(&self, workspace: &Workspace) -> Result<(), ApiError> {
        if self.kind() != Backend::Mock && !workspace.allow_model_submission {
            return Err(ApiError::ModelSubmissionDisabled);
        }
        if workspace.allow_agent_network {
            return Err(ApiError::IsolationUnavailable);
        }
        self.check_managed_available()?;
        match self {
            Self::Mock(_) => Ok(()),
            #[cfg(test)]
            Self::Controlled(_) => Ok(()),
            #[cfg(all(test, unix))]
            Self::ManagedFixture(..) => Ok(()),
            Self::Managed(managed) => managed.policy.validate(&workspace.path),
            Self::Disabled => Err(ApiError::CapabilityUnavailable),
        }
    }

    pub(super) fn managed_bindings(&self) -> Option<&ManagedBindings> {
        match self {
            Self::Managed(managed) => Some(&managed.bindings),
            #[cfg(all(test, unix))]
            Self::ManagedFixture(_, bindings) => bindings.as_ref(),
            _ => None,
        }
    }

    pub(super) fn resume_enabled(&self) -> bool {
        self.kind() == Backend::Mock || self.managed_resume_version().is_some()
    }

    pub(super) fn session_invalidation_enabled(&self, config: &Config) -> bool {
        self.managed_resume_version().is_some()
            && config
                .workspaces
                .values()
                .any(|workspace| workspace.project_id.is_some())
    }

    pub(super) fn managed_resume_version(&self) -> Option<&str> {
        match self {
            Self::Managed(managed) => managed.executor.managed_resume_version(),
            #[cfg(all(test, unix))]
            Self::ManagedFixture(executor, Some(_)) => executor.managed_resume_version(),
            _ => None,
        }
    }

    pub async fn execute(
        &self,
        request: ExecutionRequest,
        cancellation: Cancellation,
        managed_turn: Option<ManagedTurn>,
    ) -> ExecutionReport {
        match self {
            Self::Mock(mock) => mock.execute(request, cancellation).await,
            #[cfg(test)]
            Self::Controlled(started) => {
                let (finish, result) = tokio::sync::oneshot::channel();
                started
                    .send(ControlledRun {
                        request,
                        cancellation,
                        finish,
                    })
                    .expect("test receives execution");
                result.await.expect("test releases execution")
            }
            Self::Managed(managed) => {
                managed
                    .executor
                    .execute_turn(request, cancellation, managed_turn)
                    .await
            }
            #[cfg(all(test, unix))]
            Self::ManagedFixture(executor, _) => {
                executor
                    .execute_turn(request, cancellation, managed_turn)
                    .await
            }
            Self::Disabled => ExecutionReport::failed(
                Backend::AppServer,
                crate::executor::ExecutionError::LiveUnavailable,
            ),
        }
    }

    pub fn checks(&self) -> (bool, [Value; 3]) {
        let mock = self.kind() == Backend::Mock;
        let state = if mock { "disabled" } else { "unavailable" };
        (
            mock,
            [
                json!({"id":"cli", "state":state}),
                json!({"id":"authentication", "state":state}),
                json!({"id":"isolation", "state":state}),
            ],
        )
    }
}

pub struct Managed {
    executor: AppServerExecutor,
    policy: Arc<ManagedPolicy>,
    bindings: ManagedBindings,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ManagedBindings {
    pub codex_home: PathBuf,
    pub codex_home_identity: FileIdentity,
    pub program: PathBuf,
    pub launcher: Option<PathBuf>,
    pub settings_sha256: [u8; 32],
}

struct ManagedPolicy {
    cli: CliLaunch,
    revoked: Arc<AtomicBool>,
    codex_home: PathBuf,
    expected: toml::Value,
    directories: [(PathBuf, FileIdentity); 3],
    settings_identity: FileIdentity,
    scopes: Vec<(ExecutionScope, FileIdentity)>,
}

impl Managed {
    fn new(config: &Config) -> Result<Self, ()> {
        let cli = CliLaunch::prepare(config)?;
        let codex_home = config.codex.home.clone();
        let home = codex_home.join("host-home");
        let temp = codex_home.join("tmp");
        for dir in [&home, &temp] {
            config::private_dir(dir).map_err(|_| ())?;
        }
        let expected = expected_settings(config)?;
        config_file_matches(&codex_home, &expected)?;
        let identify = |path: &Path| platform::identity(path).map_err(|_| ());
        let directories = [
            (codex_home.clone(), identify(&codex_home)?),
            (home.clone(), identify(&home)?),
            (temp.clone(), identify(&temp)?),
        ];
        let bindings = ManagedBindings {
            codex_home: codex_home.clone(),
            codex_home_identity: directories[0].1,
            program: cli.paths.program.clone(),
            launcher: cli.paths.script.clone(),
            settings_sha256: Sha256::digest(toml::to_string(&expected).map_err(|_| ())?).into(),
        };
        let mut scopes = Vec::new();
        for (id, workspace) in &config.workspaces {
            for profile in [Profile::ReadOnly, Profile::WorkspaceWrite] {
                if let Ok(scope) = workspace.scope(id, profile) {
                    scopes.push((scope, workspace.identity()));
                }
            }
        }
        let revoked = Arc::new(AtomicBool::new(false));
        let launch = ManagedLaunch {
            script: cli.paths.script.clone(),
            version: cli.version.clone(),
            revoked: Arc::clone(&revoked),
        };
        let executable = cli.paths.program.clone();
        let compatibility = cli.compatibility;
        let policy = Arc::new(ManagedPolicy {
            cli,
            revoked,
            settings_identity: identify(&codex_home.join("config.toml"))?,
            codex_home: codex_home.clone(),
            expected,
            directories,
            scopes,
        });
        let guard = Arc::clone(&policy);
        let executor = AppServerExecutor::for_managed_stdio(
            Runtime {
                executable,
                home,
                codex_home,
                temp,
                path: vec!["/usr/bin".into(), "/bin".into()],
                stop_grace: Duration::from_secs(config.jobs.cancel_grace_seconds),
            },
            compatibility,
            launch,
            config.jobs.max_log_bytes_per_job,
            Arc::new(move |scope| guard.validate_scope(scope)),
        )
        .map_err(|_| ())?;
        Ok(Self {
            executor,
            policy,
            bindings,
        })
    }
}

impl ManagedPolicy {
    fn validate_scope(&self, scope: &ExecutionScope) -> Result<(), ExecutionError> {
        if !scope.allow_model_submission || scope.allow_agent_network {
            return Err(ExecutionError::PermissionMismatch);
        }
        let identity = config::workspace_identity(&scope.workspace)
            .map_err(|_| ExecutionError::InvalidScope)?;
        if !self
            .scopes
            .iter()
            .any(|(approved, known)| approved == scope && *known == identity)
        {
            return Err(ExecutionError::InvalidScope);
        }
        self.validate(&scope.workspace)
            .map_err(|error| match error {
                ApiError::AuthUnavailable => ExecutionError::AuthenticationUnavailable,
                _ if self.revoked.load(Ordering::Acquire) => {
                    ExecutionError::ManagedIsolationUnavailable
                }
                _ => ExecutionError::PermissionMismatch,
            })
    }

    fn validate(&self, workspace: &Path) -> Result<(), ApiError> {
        let denied = ApiError::IsolationUnavailable;
        if self.revoked.load(Ordering::Acquire) || !self.cli.unchanged() {
            self.revoked.store(true, Ordering::Release);
            return Err(denied);
        }
        for (path, identity) in &self.directories {
            config::private_dir(path).map_err(|_| denied)?;
            if platform::identity(path).ok() != Some(*identity) {
                return Err(denied);
            }
        }
        if platform::identity(&self.codex_home.join("config.toml")).ok()
            != Some(self.settings_identity)
        {
            return Err(denied);
        }
        config_file_matches(&self.codex_home, &self.expected).map_err(|_| denied)?;
        reject_entries(
            workspace,
            &[
                ".codex",
                "AGENTS.md",
                "AGENTS.override.md",
                "mcp.json",
                "config.local.toml",
            ],
        )?;
        reject_entries(
            &self.codex_home,
            &[
                "AGENTS.md",
                "AGENTS.override.md",
                "rules",
                "hooks.json",
                "mcp.json",
                "config.local.toml",
            ],
        )?;
        verify_empty_skills(&self.codex_home.join("skills"))?;
        reject_entries(&self.codex_home.join("host-home"), &[".codex"])?;
        reject_entries(Path::new("/etc"), &["codex"])?;
        config::private_file(&self.codex_home.join("auth.json"))
            .map_err(|_| ApiError::AuthUnavailable)
    }
}

fn reject_entries(parent: &Path, entries: &[&str]) -> Result<(), ApiError> {
    for entry in entries {
        match fs::symlink_metadata(parent.join(entry)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(ApiError::IsolationUnavailable),
        }
    }
    Ok(())
}

fn verify_empty_skills(path: &Path) -> Result<(), ApiError> {
    let denied = ApiError::IsolationUnavailable;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(metadata) if metadata.is_dir() => {
            if fs::read_dir(path).map_err(|_| denied)?.next().is_none() {
                Ok(())
            } else {
                Err(denied)
            }
        }
        _ => Err(denied),
    }
}

fn config_file_matches(home: &Path, expected: &toml::Value) -> Result<(), ()> {
    config::private_dir(home).map_err(|_| ())?;
    let path = home.join("config.toml");
    config::private_file(&path).map_err(|_| ())?;
    let source = config::read_limited(&path, config::MAX_CONFIG_BYTES).map_err(|_| ())?;
    let current: toml::Value = toml::from_str(&source).map_err(|_| ())?;
    if current != *expected {
        return Err(());
    }
    Ok(())
}

const SETTINGS: &str = r#"
approval_policy = "never"
forced_login_method = "chatgpt"
cli_auth_credentials_store = "file"
model_provider = "openai"
web_search = "disabled"
project_doc_max_bytes = 0
project_root_markers = []
allow_login_shell = false

[analytics]
enabled = false

[feedback]
enabled = false

[skills.bundled]
enabled = false

[features]
apps = false
hooks = false
plugins = false
remote_plugin = false
multi_agent = false
multi_agent_v2 = false
skill_mcp_dependency_install = false
skill_search = false
skip_host_skill_discovery = true
shell_snapshot = false
"#;

pub fn expected_settings(config: &Config) -> Result<toml::Value, ()> {
    use toml::{Table, Value};
    let mut settings: Table = toml::from_str(SETTINGS).map_err(|_| ())?;
    if config
        .codex
        .approval
        .as_ref()
        .is_some_and(|approval| approval.version == "0.172.0")
    {
        // This release can select multi-agent from the model even with both
        // feature flags disabled. Require the explicit setting as well.
        settings.insert(
            "agents".into(),
            Value::Table(Table::from_iter([(
                "enabled".into(),
                Value::Boolean(false),
            )])),
        );
    }
    let mut profiles = Table::new();
    let mut projects = Table::new();
    for (id, workspace) in &config.workspaces {
        if !workspace.allow_read {
            continue;
        }
        let workspace_path = workspace.path.to_str().ok_or(())?.to_owned();
        if matches!(workspace_path.as_str(), "/private/tmp" | "/private/var/tmp") {
            return Err(());
        }
        projects.insert(
            workspace_path.clone(),
            Value::Table(Table::from_iter([(
                "trust_level".into(),
                Value::String("untrusted".into()),
            )])),
        );
        for (profile, access) in [
            (Profile::ReadOnly, "read"),
            (Profile::WorkspaceWrite, "write"),
        ] {
            if profile == Profile::WorkspaceWrite && !workspace.allow_write {
                continue;
            }
            let filesystem = [
                (":root".to_owned(), Value::String("deny".into())),
                (":minimal".to_owned(), Value::String("read".into())),
                // CLI 0.159.2 adds these scratch roots to :minimal process
                // profiles. Explicit deny rules constrain the implicit grant.
                ("/private/tmp".to_owned(), Value::String("deny".into())),
                ("/private/var/tmp".to_owned(), Value::String("deny".into())),
                (
                    config.codex.home.to_str().ok_or(())?.to_owned(),
                    Value::String("deny".into()),
                ),
                (workspace_path.clone(), Value::String(access.into())),
            ];
            profiles.insert(
                config::profile_id(id, profile),
                Value::Table(Table::from_iter([
                    (
                        "filesystem".into(),
                        Value::Table(Table::from_iter(filesystem)),
                    ),
                    (
                        "network".into(),
                        Value::Table(Table::from_iter([(
                            "enabled".into(),
                            Value::Boolean(false),
                        )])),
                    ),
                ])),
            );
        }
    }
    // Only used when there is a workspace that can be admitted to execution.
    if let Some((id, _)) = config.workspaces.iter().find(|(_, ws)| ws.allow_read) {
        settings.insert(
            "default_permissions".into(),
            Value::String(config::profile_id(id, Profile::ReadOnly)),
        );
    }
    settings.insert("projects".into(), Value::Table(projects));
    settings.insert("permissions".into(), Value::Table(profiles));
    Ok(Value::Table(settings))
}
