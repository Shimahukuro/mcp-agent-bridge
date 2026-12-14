mod config;
mod paths;

use config::{Config, Route, read_toml};
use mcp_agent_bridge::app_server::Compatibility;
use mcp_agent_bridge::bridge::lock_diagnostics::{self, LockGuard, LockOperation, LockTarget};
use paths::*;
use std::{
    error::Error,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};
use toml::Value;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const INSTALL_MARKER: &str = ".bridge-setup";
const SCHEMA_MARKER: &str = ".bridge-schema";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let result = match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let message = format!(
                "setup: {error}\nsetup: {}のエラーは標準エラーに出ています。運用マニュアル第7.1節を参照してください。\n",
                setup_step(&args)
            );
            eprint!("{message}");
            ExitCode::FAILURE
        }
    };
    lock_diagnostics::flush();
    result
}

fn setup_step(args: &[String]) -> &'static str {
    match args.first().map(String::as_str) {
        Some("destination" | "layout" | "publish") => "配置先・配置",
        Some("context" | "toml-string") => "設定・パスの確認",
        Some("route" | "configured-route") => "Codex CLI の起動経路確認",
        Some("schema") => "App Server スキーマの確認",
        Some("settings") => "専用設定の確認・生成",
        Some("auth") => "専用認証の確認・操作",
        _ => "導入支援",
    }
}

fn dispatch(args: &[String]) -> Result<()> {
    let argv: Vec<_> = args.iter().map(String::as_str).collect();
    match argv.as_slice() {
        ["destination", input] => {
            let path = absolute(&std::env::current_dir()?, input)?;
            if path == Path::new("/") {
                return Err("導入先には新しいディレクトリを指定してください。".into());
            }
            safe_dir(
                path.parent()
                    .ok_or("導入先の親ディレクトリがありません。")?,
            )?;
            println!("{}", path.display());
        }
        ["layout", kind @ ("managed" | "mock"), input] => validate_layout(kind, Path::new(input))?,
        ["publish", source, target] => {
            let source = Path::new(source);
            let target = Path::new(target);
            private_dir(source)?;
            safe_dir(
                target
                    .parent()
                    .ok_or("配置先の親ディレクトリがありません。")?,
            )?;
            publish(source, target)?;
        }
        ["context", path] => {
            let config = Config::load(path)?;
            preflight(&config)?;
            fields(&[
                text(&config.path)?,
                text(&config.root)?,
                text(&config.home)?,
                text(&config.schema)?,
                &config.executable,
                &config.interpreter,
                &config.version,
            ])?;
        }
        ["route", path, executable, interpreter, fallback] => {
            let config = Config::load(path)?;
            route_fields(&config.route(executable, interpreter, fallback)?)?;
        }
        ["configured-route", path] => {
            route_fields(&Config::load(path)?.configured_route()?)?;
        }
        ["toml-string", input] => println!("{}", Value::String((*input).into())),
        [
            "schema",
            directory,
            mode @ ("check" | "record"),
            version,
            identity,
        ] => {
            let directory = Path::new(directory);
            validate_schema(directory)?;
            let marker = directory.join(SCHEMA_MARKER);
            let contents = format!("{version}\n{identity}\n");
            if *mode == "record" {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(marker)?
                    .write_all(contents.as_bytes())?;
            } else {
                owner_file(&marker, Some(0o600))?;
                if fs::read_to_string(marker)? != contents {
                    return Err("既存のスキーマが現在の CLI の起動経路・版と一致しません。".into());
                }
            }
        }
        ["settings", path, mode @ ("check" | "create" | "update")] => {
            settings(&Config::load(path)?, mode)?
        }
        [
            "auth",
            path,
            mode @ ("status" | "login" | "repair-permissions"),
        ] => auth(&Config::load(path)?, mode)?,
        _ => return Err(
            "内部コマンドの引数を確認してください。scripts/setup.sh --help を参照してください。"
                .into(),
        ),
    }
    Ok(())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or_else(|| "パスに UTF-8 の文字列を指定してください。".into())
}

fn optional_path(path: Option<&Path>) -> Result<&str> {
    path.map(text).transpose().map(|value| value.unwrap_or(""))
}

fn route_fields(route: &Route) -> Result<()> {
    fields(&[
        text(&route.program)?,
        optional_path(route.script.as_deref())?,
        text(&route.entry)?,
        optional_path(route.interpreter.as_deref())?,
        &route.identity()?,
    ])
}

fn fields(values: &[&str]) -> Result<()> {
    // A NUL delimiter preserves spaces without making values shell syntax.
    let mut output = io::stdout().lock();
    for value in values {
        if value.contains('\0') {
            return Err("設定値に NUL が含まれています。".into());
        }
        write!(output, "{value}\0")?;
    }
    Ok(())
}

fn installation_marker(kind: &str, dir: &Path) -> Result<()> {
    let marker = dir.join(INSTALL_MARKER);
    owner_file(&marker, Some(0o600)).map_err(|_| {
        format!(
            "配置完了を確認できません。既存の場所を保持しました: {}",
            dir.display()
        )
    })?;
    // This v1 marker must match the bytes written by setup.sh.
    if fs::read_to_string(&marker)? != format!("mcp-agent-bridge setup v1 {kind}\n") {
        return Err(format!("既存の導入先の種類が一致しません: {}", dir.display()).into());
    }
    Ok(())
}

fn validate_layout(kind: &str, dir: &Path) -> Result<()> {
    private_dir(dir)?;
    installation_marker(kind, dir)?;
    for name in [
        "bin",
        "private",
        "private/codex-home",
        "private/data",
        "private/data/logs",
        "workspaces",
        "workspaces/sandbox",
    ] {
        private_dir(&dir.join(name))?;
    }
    let config = dir.join("config.toml");
    owner_file(&config, Some(0o600))?;
    read_toml(&config)?;
    owner_file(&dir.join("bin/mcp-agent-bridge"), Some(0o700))?;
    if kind == "managed" {
        private_dir(&dir.join("private/codex-home/host-home"))?;
        private_dir(&dir.join("private/codex-home/tmp"))?;
    } else {
        private_dir(&dir.join("workspaces/audit"))?;
    }
    Ok(())
}

fn validate_schema(root: &Path) -> Result<()> {
    private_dir(root)?;
    let mut pending = vec![root.to_owned()];
    let mut count = 0;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            count += 1;
            if count > 8192 {
                return Err("スキーマのファイル数が多すぎます。".into());
            }
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                safe_dir(&path)?;
                pending.push(path);
            } else {
                owner_file(&path, None)?;
            }
        }
    }
    match Compatibility::inspect(root) {
        Ok(compatibility) if compatibility.new_turn => Ok(()),
        _ => Err("App Server の新規実行に必要な機械可読スキーマを確認できません。".into()),
    }
}

fn render(config: &Config, input: &Path) -> Result<Vec<u8>> {
    let bin = config.root.join("bin/mcp-agent-bridge");
    private_dir(&config.root.join("bin"))?;
    owner_file(&bin, Some(0o700))?;
    let output = Command::new(bin)
        .env_clear()
        .arg("--print-codex-config")
        .arg("--config")
        .arg(input)
        .output()?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err(
            "Bridge が専用設定を生成できませんでした。設定の値・パスを確認してください。".into(),
        );
    }
    Ok(output.stdout)
}

fn preflight(config: &Config) -> Result<()> {
    if present(&config.schema)? {
        render(config, &config.path)?;
        return Ok(());
    }
    // Bridge requires the schema directory to exist even in print mode.
    // Preserve the source's relative paths and validate all other fields
    // with the parser that Bridge uses at startup.
    let mut table = read_toml(&config.path)?;
    let codex = table
        .get_mut("codex")
        .and_then(Value::as_table_mut)
        .ok_or("codex テーブルが見つかりません。")?;
    codex.insert("schema_directory".into(), Value::String("./bin".into()));
    let draft = Draft::write(
        &config.root,
        "preflight",
        toml::to_string(&table)?.as_bytes(),
    )?;
    render(config, &draft.0)?;
    Ok(())
}

struct Draft(PathBuf);

impl Draft {
    fn write(dir: &Path, label: &str, bytes: &[u8]) -> Result<Self> {
        let path = dir.join(format!(
            ".{label}.{}.{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let draft = Self(path);
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(draft)
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn dedicated_locks(config: &Config, kind: LockOperation) -> Result<(LockGuard, LockGuard)> {
    let mut name = OsString::from(config.database.as_os_str());
    name.push(".lock");
    // Match Bridge's DB sidecar and take it first. The second lock also
    // serializes setup commands sharing a Codex home across different DBs.
    let operation = kind.begin();
    let db = lock(Path::new(&name), &operation, LockTarget::Database)?;
    let home = lock(
        &config.home.join(".bridge-auth.lock"),
        &operation,
        LockTarget::Authentication,
    )?;
    Ok((db, home))
}

fn saved_settings(config: &Config) -> Result<Option<Vec<u8>>> {
    let path = config.home.join("config.toml");
    if present(&path)? {
        owner_file(&path, Some(0o600))?;
        return Ok(Some(fs::read(&path)?));
    }
    Ok(None)
}

fn require_current_settings(existing: Option<&[u8]>, rendered: &[u8]) -> Result<()> {
    if existing != Some(rendered) {
        return Err(
            "保存済みの専用設定がありません。または現在の Bridge 設定と一致しません。".into(),
        );
    }
    Ok(())
}

fn settings(config: &Config, mode: &str) -> Result<()> {
    let path = config.home.join("config.toml");
    let rendered = render(config, &config.path)?;
    validate_schema(&config.schema)?;
    config.configured_route()?;
    let _locks = (mode != "check")
        .then(|| {
            let kind = if mode == "update" {
                LockOperation::UpdateConfig
            } else {
                LockOperation::GenerateConfig
            };
            dedicated_locks(config, kind)
        })
        .transpose()?;
    let existing = saved_settings(config)?;
    if mode == "check" {
        require_current_settings(existing.as_deref(), &rendered)?;
    }
    if existing.as_deref() == Some(rendered.as_slice()) {
        println!("専用 Codex 設定を確認しました: {}", path.display());
        return Ok(());
    }
    if existing.is_some() && mode != "update" {
        return Err("既存の専用設定を保持しました。更新する場合は Bridge を停止し、--update を指定してください。".into());
    }

    let draft = Draft::write(&config.home, "config.toml", &rendered)?;
    if existing.is_some() {
        if saved_settings(config)? != existing {
            return Err("生成中に既存の設定が変更されました。更新を中止します。".into());
        }
        fs::rename(&draft.0, &path)?;
    } else {
        publish(&draft.0, &path)?;
    }
    println!("専用 Codex 設定を保存しました: {}", path.display());
    Ok(())
}

fn auth(config: &Config, mode: &str) -> Result<()> {
    let rendered = render(config, &config.path)?;
    validate_schema(&config.schema)?;
    let route = config.configured_route()?;
    let operation = match mode {
        "login" => LockOperation::AuthLogin,
        "repair-permissions" => LockOperation::AuthRepairPermissions,
        _ => LockOperation::AuthStatus,
    };
    let _locks = dedicated_locks(config, operation)?;
    require_current_settings(saved_settings(config)?.as_deref(), &rendered)?;
    let command = || {
        let mut cmd = Command::new(&route.program);
        if let Some(script) = &route.script {
            cmd.arg(script);
        }
        cmd.env_clear()
            .env("HOME", config.home.join("host-home"))
            .env("CODEX_HOME", &config.home)
            .env("TMPDIR", config.home.join("tmp"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&config.root);
        cmd
    };
    let output = command().arg("--version").output()?;
    if !output.status.success()
        || std::str::from_utf8(&output.stdout)?
            .trim()
            .strip_prefix("codex-cli ")
            != Some(config.version.as_str())
    {
        return Err(
            "Codex CLI の実測版が設定と一致しません。check-codex で確認してください。".into(),
        );
    }

    let auth_file = config.home.join("auth.json");
    if mode == "login" {
        if present(&auth_file)? {
            return Err(
                "専用認証ファイルがすでにあります。auth --status で確認してください。".into(),
            );
        }
        println!("ブラウザで Bridge 専用の ChatGPT ログインを完了してください。");
        if !command()
            .arg("login")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
        {
            return Err(
                "ログインが完了しませんでした。再開時は auth --status で状態を確認してください。"
                    .into(),
            );
        }
    }
    if !present(&auth_file)? {
        return Err(
            "専用の auth.json がありません。初回は auth --login を実行してください。".into(),
        );
    }
    if mode != "status" {
        // Change permissions on this regular file descriptor, not on a link.
        let file = open_owner(&auth_file)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    owner_file(&auth_file, Some(0o600))?;
    if fs::metadata(&auth_file)?.len() == 0 {
        return Err("専用の auth.json が空です。既存ファイルを確認してください。".into());
    }
    let output = command().args(["login", "status"]).output()?;
    // Codex CLI 0.172.0 writes the mode to stderr. Never forward the raw output.
    let chatgpt = [&output.stderr, &output.stdout].into_iter().any(|bytes| {
        String::from_utf8_lossy(bytes)
            .lines()
            .any(|line| line.trim() == "Logged in using ChatGPT")
    });
    if !output.status.success() || !chatgpt {
        return Err("専用環境で ChatGPT のログイン済み状態を確認できませんでした。認証ファイルは保持されています。".into());
    }
    println!("専用環境の ChatGPT 認証と auth.json の権限 (0600) を確認しました。");
    Ok(())
}
