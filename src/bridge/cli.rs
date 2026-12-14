use super::config::{self, Config};
#[cfg(target_os = "macos")]
use crate::platform::FileIdentity;
use crate::{
    app_server::{Compatibility, valid_cli_version},
    executor::ExecutionError,
};
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
};

pub(super) struct CliLaunch {
    pub paths: LaunchPaths,
    pub version: String,
    pub compatibility: Compatibility,
    route: Route,
}

#[derive(PartialEq, Eq)]
pub(super) struct LaunchPaths {
    pub program: PathBuf,
    pub script: Option<PathBuf>,
}

struct Route {
    entry: PathBuf,
    interpreter: Option<PathBuf>,
    protected_paths: Vec<PathBuf>,
}

impl CliLaunch {
    pub fn prepare(config: &Config) -> Result<Self, ()> {
        let approval = config.codex.approval.as_ref().ok_or(())?;
        let schema = config.codex.schema_directory.as_deref().ok_or(())?;
        if !valid_cli_version(&approval.version) {
            return Err(());
        }
        let route = Route {
            entry: config.codex.executable.clone(),
            interpreter: approval.interpreter.clone(),
            protected_paths: config.protected_paths.clone(),
        };
        let paths = route.resolve()?;
        #[cfg(target_os = "macos")]
        {
            use std::io::Read;
            // Using a native program keeps interpreter selection explicit.
            let mut header = [0; 4];
            config::open_regular(&paths.program)
                .and_then(|mut file| file.read_exact(&mut header))
                .map_err(|_| ())?;
            if !matches!(
                header,
                [0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] | [0xca, 0xfe, 0xba, 0xbf]
            ) {
                return Err(());
            }
        }
        let compatibility = Compatibility::inspect_protected(|name| {
            let path = schema.join(name);
            if config::existing(&path).ok().as_ref() != Some(&path) {
                return Err(ExecutionError::MissingCapability);
            }
            config::open_regular(&path).map_err(|_| ExecutionError::MissingCapability)
        })
        .map_err(|_| ())?;
        if !compatibility.new_turn || route.resolve()? != paths {
            return Err(());
        }
        Ok(Self {
            paths,
            version: approval.version.clone(),
            compatibility,
            route,
        })
    }

    pub fn unchanged(&self) -> bool {
        self.route
            .resolve()
            .is_ok_and(|current| current == self.paths)
    }
}

impl Route {
    fn resolve(&self) -> Result<LaunchPaths, ()> {
        let entry = self.resolve_file(&self.entry)?;
        let (program, script) = match &self.interpreter {
            Some(interpreter) => (self.resolve_file(interpreter)?, Some(entry)),
            None => (entry, None),
        };
        config::executable_file(&program).map_err(|_| ())?;
        Ok(LaunchPaths { program, script })
    }

    fn conflicts(&self, path: &Path) -> bool {
        self.protected_paths
            .iter()
            .any(|protected| config::overlaps(protected, path))
    }

    #[cfg(target_os = "macos")]
    fn protected_directory_ids(&self) -> Result<Vec<FileIdentity>, ()> {
        let mut directories = Vec::new();
        for protected in &self.protected_paths {
            // A missing boundary or one reached through a link cannot be checked.
            let path = config::existing(protected).map_err(|_| ())?;
            let metadata = fs::symlink_metadata(path).map_err(|_| ())?;
            if metadata.is_dir() {
                directories.push(FileIdentity::from_unix_metadata(&metadata));
            } else if !metadata.is_file() {
                return Err(());
            }
        }
        Ok(directories)
    }

    fn resolve_file(&self, entry: &Path) -> Result<PathBuf, ()> {
        if self.conflicts(entry) {
            return Err(());
        }
        #[cfg(target_os = "macos")]
        let protected_directories = self.protected_directory_ids()?;
        // Check each hop so a link in a Workspace cannot redirect to a path
        // outside it and pass a check of the final path alone.
        let mut remaining: VecDeque<OsString> = components(entry).collect();
        let mut path = PathBuf::from("/");
        for _ in 0..256 {
            let Some(part) = remaining.pop_front() else {
                return if fs::canonicalize(entry).ok().as_ref() == Some(&path) && path.is_file() {
                    Ok(path)
                } else {
                    Err(())
                };
            };
            if part == ".." {
                path.pop();
                continue;
            }
            path.push(part);
            let metadata = fs::symlink_metadata(&path).map_err(|_| ())?;
            if metadata.is_dir() {
                // Compare the actual directory, including aliases that the
                // filesystem treats as equivalent but strings do not.
                #[cfg(target_os = "macos")]
                if protected_directories.contains(&FileIdentity::from_unix_metadata(&metadata)) {
                    return Err(());
                }
                if self
                    .protected_paths
                    .iter()
                    .any(|protected| config::within(&path, protected))
                {
                    return Err(());
                }
            } else if self.conflicts(&path) {
                return Err(());
            }
            if metadata.is_symlink() {
                let target = fs::read_link(&path).map_err(|_| ())?;
                path.pop();
                if target.is_absolute() {
                    path = PathBuf::from("/");
                }
                remaining = components(&target).chain(remaining).collect();
            } else if !metadata.is_dir() && !remaining.is_empty() {
                return Err(());
            }
        }
        Err(())
    }
}

fn components(path: &Path) -> impl Iterator<Item = OsString> + '_ {
    path.components().filter_map(|part| match part {
        Component::Normal(name) => Some(name.to_owned()),
        Component::ParentDir => Some("..".into()),
        _ => None,
    })
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("bridge-route-{}", uuid::Uuid::new_v4()));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn protected_directory_identity_covers_equivalent_names_only() {
        let root = TestDirectory::new();
        let protected = root.0.join("Café");
        fs::create_dir(&protected).unwrap();
        let route = Route {
            entry: root.0.join("unused"),
            interpreter: None,
            protected_paths: vec![protected.clone()],
        };
        let ids = route.protected_directory_ids().unwrap();
        let identity =
            |path| FileIdentity::from_unix_metadata(&fs::symlink_metadata(path).unwrap());
        assert!(ids.contains(&identity(&protected)));
        assert!(!ids.contains(&identity(&root.0)));
        let alternate = root.0.join("Cafe\u{301}");
        if !alternate.exists() {
            fs::create_dir(&alternate).unwrap();
            assert!(!ids.contains(&identity(&alternate)));
        } else {
            assert!(ids.contains(&identity(&alternate)));
        }
    }

    #[test]
    fn resolves_regular_launch_paths_with_a_shared_ancestor() {
        let root = TestDirectory::new();
        let workspace = root.0.join("workspace");
        let program = root.0.join("program");
        let script = root.0.join("launcher.js");
        fs::create_dir(&workspace).unwrap();
        fs::write(&program, b"").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&script, b"").unwrap();
        let mut route = Route {
            entry: program.clone(),
            interpreter: None,
            protected_paths: vec![workspace.clone()],
        };
        assert_eq!(route.resolve().unwrap().program, program);

        route.entry = script.clone();
        route.interpreter = Some(program.clone());
        let paths = route.resolve().unwrap();
        assert_eq!(paths.program, program);
        assert_eq!(paths.script, Some(script));

        fs::remove_dir(workspace).unwrap();
        assert!(route.resolve().is_err());
    }

    #[test]
    fn first_install_can_resolve_cli_before_database_and_auth_are_created() {
        let root = TestDirectory::new();
        for directory in ["codex-home", "schema", "state", "state/logs", "workspace"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.0.join(directory))
                .unwrap();
        }
        let program = root.0.join("program");
        fs::write(&program, b"").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let config_path = root.0.join("config.toml");
        fs::write(
            &config_path,
            r#"
schema_version = 2

[codex]
executable = "./program"
home = "./codex-home"
schema_directory = "./schema"

[codex.approval]
version = "0.172.0"

[storage]
database = "./state/jobs.db"
log_directory = "./state/logs"

[workspaces.sandbox]
path = "./workspace"
project_id = "sandbox"
"#,
        )
        .unwrap();

        let config = Config::load(&config_path).unwrap();
        let database = config.storage.database;
        let auth = config.codex.home.join("auth.json");
        let route = Route {
            entry: config.codex.executable,
            interpreter: None,
            protected_paths: config.protected_paths,
        };
        assert!(route.protected_paths.contains(&root.0.join("state")));
        assert!(!route.protected_paths.contains(&database));
        assert!(!route.protected_paths.contains(&auth));
        assert_eq!(route.resolve().unwrap().program, program);
        assert!(!database.try_exists().unwrap());
        assert!(!auth.try_exists().unwrap());
    }
}
