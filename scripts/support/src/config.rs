use crate::{Result, paths::*};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};
use toml::{Table, Value};

pub struct Config {
    pub path: PathBuf,
    pub root: PathBuf,
    pub home: PathBuf,
    pub schema: PathBuf,
    pub database: PathBuf,
    pub executable: String,
    pub interpreter: String,
    pub version: String,
    workspaces: Vec<PathBuf>,
}

fn table<'a>(value: &'a Table, key: &str) -> Result<&'a Table> {
    value
        .get(key)
        .and_then(Value::as_table)
        .ok_or_else(|| format!("設定テーブルが見つかりません: {key}").into())
}

fn string<'a>(value: &'a Table, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("設定に文字列を指定してください: {key}").into())
}

pub fn read_toml(path: &Path) -> Result<Table> {
    const MAX_BYTES: u64 = 256 * 1024;
    let mut text = String::new();
    open_owner(path)?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err("設定ファイルが大きすぎます。".into());
    }
    toml::from_str(&text).map_err(|_| "TOML の構文を確認してください。".into())
}

impl Config {
    pub fn configured_route(&self) -> Result<Route> {
        // Match the managed launcher's version syntax before touching disk.
        if self.version.len() > 64
            || !self.version.bytes().any(|byte| byte.is_ascii_digit())
            || !self
                .version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte))
        {
            return Err("codex.approval.version に実測した CLI の版を指定してください。".into());
        }
        let route = self.route(&self.executable, &self.interpreter, "")?;
        if route.entry != absolute(&self.root, &self.executable)?
            || (match &route.interpreter {
                Some(path) => *path != absolute(&self.root, &self.interpreter)?,
                None => !self.interpreter.is_empty(),
            })
        {
            return Err("CLI の保存済みパスが実際の表記と一致しません。check-codex の結果で更新してください。".into());
        }
        Ok(route)
    }

    pub fn load(input: &str) -> Result<Self> {
        let path = absolute(&std::env::current_dir()?, input)?;
        let root = path
            .parent()
            .ok_or("設定ファイルの親ディレクトリが見つかりません。")?;
        private_dir(root)?;
        crate::installation_marker("managed", root)?;
        let settings = read_toml(&path)?;
        let codex = table(&settings, "codex")?;
        let approval = table(codex, "approval")?;
        let storage = table(&settings, "storage")?;

        let home = absolute(root, string(codex, "home")?)?;
        let schema = absolute(root, string(codex, "schema_directory")?)?;
        let database = absolute(root, string(storage, "database")?)?;
        let logs = absolute(root, string(storage, "log_directory")?)?;
        let db_parent = database
            .parent()
            .ok_or("DB の保存ディレクトリを指定してください。")?;
        let private = root.join("private");
        private_dir(&private)?;
        for dir in [&home, &schema, db_parent, &logs] {
            if !strict_child(dir, &private)? {
                return Err(format!(
                    "管理パスは導入先の private/ 内に指定してください: {}",
                    dir.display()
                )
                .into());
            }
        }
        if overlaps(&home, &schema)?
            || overlaps(db_parent, &home)?
            || overlaps(db_parent, &schema)?
            || overlaps(&logs, &home)?
            || overlaps(&logs, &schema)?
            || overlaps(&logs, &database)?
            || within(db_parent, &logs)?
        {
            return Err("専用ホーム、スキーマ、DB、ログの保存先を分けてください。".into());
        }
        let db_name = database
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if !(db_name.ends_with(".db") || db_name.ends_with(".sqlite"))
            || !db_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return Err("DB のファイル名を確認してください。".into());
        }
        for dir in [
            &home,
            &home.join("host-home"),
            &home.join("tmp"),
            db_parent,
            &logs,
        ] {
            private_dir(dir)?;
        }
        private_dir(schema.parent().ok_or("スキーマ保存先の親がありません。")?)?;
        if present(&schema)? {
            private_dir(&schema)?;
        }
        if present(&database)? {
            owner_file(&database, Some(0o600))?;
        }

        let mut workspaces: Vec<PathBuf> = Vec::new();
        for workspace in table(&settings, "workspaces")?.values() {
            let workspace = workspace
                .as_table()
                .ok_or("Workspace の設定を確認してください。")?;
            let dir = absolute(root, string(workspace, "path")?)?;
            safe_dir(&dir)?;
            for protected in [&private, &path, &root.join("bin")]
                .into_iter()
                .chain(&workspaces)
            {
                if overlaps(&dir, protected)? {
                    return Err(format!(
                        "Workspace と管理領域または別の Workspace が重なっています: {}",
                        dir.display()
                    )
                    .into());
                }
            }
            workspaces.push(dir);
        }
        if workspaces.is_empty() {
            return Err("Workspace を設定してください。".into());
        }
        let interpreter = match approval.get("interpreter") {
            Some(value) => value
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or("interpreter に Node.js のパスを指定するか、項目を省略してください。")?,
            None => "",
        };
        let version = string(approval, "version")?;
        let executable = string(codex, "executable")?;
        absolute(root, executable)?;
        if !interpreter.is_empty() {
            absolute(root, interpreter)?;
        }
        Ok(Self {
            root: root.to_owned(),
            path,
            home,
            schema,
            database,
            executable: executable.to_owned(),
            interpreter: interpreter.to_owned(),
            version: version.to_owned(),
            workspaces,
        })
    }

    pub fn route(&self, cli: &str, node: &str, fallback_node: &str) -> Result<Route> {
        // Keep configuration overlays out of the same dedicated environment
        // used by Bridge, including during the initial version check.
        for path in [
            PathBuf::from("/etc/codex"),
            self.root.join(".codex"),
            self.home.join("host-home/.codex"),
            self.home.join("config.local.toml"),
        ] {
            if present(&path)? {
                return Err(format!(
                    "専用環境に追加の Codex 設定が見つかりました: {}",
                    path.display()
                )
                .into());
            }
        }
        let (entry, resolved) = self.resolve_launch_file(cli)?;
        let mut head = [0; 256];
        let count = File::open(&resolved)?.read(&mut head)?;
        let head = &head[..count];
        if mach_o(head) {
            if !node.is_empty() {
                return Err("ネイティブ版では Node.js の指定を外してください。".into());
            }
            executable_file(&resolved)?;
            return Ok(Route {
                entry,
                program: resolved,
                script: None,
                interpreter: None,
            });
        }
        let shebang = head.split(|&byte| byte == b'\n').next().unwrap_or_default();
        let node_shebang = shebang
            .strip_prefix(b"#!")
            .and_then(|line| std::str::from_utf8(line).ok())
            .is_some_and(|line| {
                let cmd: Vec<_> = line.split_whitespace().collect();
                matches!(
                    cmd.as_slice(),
                    ["/usr/bin/env", "node"] | ["/usr/bin/env", "-S", "node"]
                ) || (cmd.len() == 1 && cmd[0].starts_with('/') && cmd[0].ends_with("/node"))
            });
        let js_extension = resolved
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext, "js" | "mjs" | "cjs"));
        // A shell wrapper with a .js name is still a shell wrapper.
        if !node_shebang
            && (head.starts_with(b"#!") || !js_extension || std::str::from_utf8(head).is_err())
        {
            return Err("Codex CLI の起動形式を判定できません。Mach-O の実行ファイルか Node.js 用 JavaScript ランチャーを --codex で指定してください。".into());
        }
        let node = if node.is_empty() { fallback_node } else { node };
        if node.is_empty() {
            return Err(
                "Node.js が見つかりません。--node に実行ファイルのパスを指定してください。".into(),
            );
        }
        let (interpreter, program) = self.resolve_launch_file(node)?;
        executable_file(&program)?;
        let mut magic = [0; 4];
        File::open(&program)?.read_exact(&mut magic)?;
        if !mach_o(&magic) {
            return Err("Node.js に Mach-O の実行ファイルを指定してください。".into());
        }
        Ok(Route {
            entry,
            program,
            script: Some(resolved),
            interpreter: Some(interpreter),
        })
    }

    fn resolve_launch_file(&self, input: &str) -> Result<(PathBuf, PathBuf)> {
        let entry = absolute(&self.root, input)?;
        let resolved = self.route_path(&entry)?;
        let canonical = fs::canonicalize(&resolved)?;
        // Bridge compares its resolved path to the canonical spelling. Keep
        // a valid symlink spelling; suggest the real path if they differ.
        let entry = if resolved == canonical {
            entry
        } else {
            canonical.clone()
        };
        Ok((entry, canonical))
    }

    fn route_path(&self, path: &Path) -> Result<PathBuf> {
        // Check each link hop, including intermediate paths that are no
        // longer visible after canonicalization.
        fn components(path: &Path) -> VecDeque<std::ffi::OsString> {
            path.components()
                .filter_map(|part| match part {
                    Component::Normal(part) => Some(part.to_owned()),
                    Component::ParentDir => Some("..".into()),
                    _ => None,
                })
                .collect()
        }
        let mut remaining = components(path);
        let mut current = PathBuf::from("/");
        let protected = std::iter::once(&self.root)
            .chain(&self.workspaces)
            .map(|path| safe_dir(path).map(|metadata| identity(&metadata)))
            .collect::<Result<Vec<_>>>()?;
        for _ in 0..256 {
            let Some(next) = remaining.pop_front() else {
                if current.is_file() {
                    return Ok(current);
                }
                break;
            };
            if next == ".." {
                current.pop();
                continue;
            }
            current.push(next);
            let metadata = current.symlink_metadata().map_err(|error| {
                format!("起動経路を確認できません: {} ({error})", current.display())
            })?;
            if protected.contains(&identity(&metadata)) {
                return Err(format!(
                    "CLI の起動経路が導入先または Workspace に含まれています: {}",
                    current.display()
                )
                .into());
            }
            if metadata.is_symlink() {
                let target = fs::read_link(&current)?;
                current.pop();
                if target.is_absolute() {
                    current = "/".into();
                }
                let mut target = components(&target);
                target.append(&mut remaining);
                remaining = target;
            } else if !metadata.is_dir() && !remaining.is_empty() {
                break;
            }
        }
        Err(format!("CLI の実ファイルに解決できません: {}", path.display()).into())
    }
}

pub struct Route {
    pub entry: PathBuf,
    pub program: PathBuf,
    pub script: Option<PathBuf>,
    pub interpreter: Option<PathBuf>,
}

impl Route {
    pub fn identity(&self) -> Result<String> {
        let mut identity = String::new();
        for path in std::iter::once(&self.program).chain(&self.script) {
            let file = fs::metadata(path)?;
            identity.push_str(&format!(
                "{}:{}:{}:{}:{};",
                file.dev(),
                file.ino(),
                file.len(),
                file.mtime(),
                file.mtime_nsec()
            ));
        }
        Ok(identity)
    }
}

fn mach_o(bytes: &[u8]) -> bool {
    matches!(
        bytes.get(..4),
        Some([0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe] | [0xca, 0xfe, 0xba, 0xbf])
    )
}

fn executable_file(path: &Path) -> Result<()> {
    if fs::metadata(path)?.mode() & 0o111 == 0 {
        return Err(format!("実行できるファイルを指定してください: {}", path.display()).into());
    }
    Ok(())
}
