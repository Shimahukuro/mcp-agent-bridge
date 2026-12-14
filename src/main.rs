use mcp_agent_bridge::{
    app_server::{AppServerExecutor, Compatibility, Runtime},
    bridge::{self, Mode, lock_diagnostics},
    executor::{ExecutionError, ExecutionScope},
};
use std::{ffi::OsString, path::PathBuf, process::ExitCode, time::Duration};

const USAGE: &str = "Usage: mcp-agent-bridge [--mock | --print-codex-config] --config <path>
       mcp-agent-bridge confirm-recovery [--mock] --config <path> --confirmed-job <uuid>
       mcp-agent-bridge probe <codex-executable> <schema-dir> <workspace> <home> <codex-home> <temp> <profile>";

fn main() -> ExitCode {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        report_startup_error("Cannot start bridge runtime");
        return ExitCode::FAILURE;
    };
    let result = runtime.block_on(dispatch());
    // Tokio stdio uses blocking reads. A client that leaves stdin open must
    // not keep the process alive after the job supervisor has shut down.
    runtime.shutdown_timeout(Duration::from_millis(100));
    lock_diagnostics::flush();
    result
}

async fn dispatch() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some((path, mode)) = server_arguments(&arguments) {
        return match bridge::run(&path, mode).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                report_startup_error(&error);
                ExitCode::FAILURE
            }
        };
    }
    if let Some((path, mock, job_id)) = recovery_arguments(&arguments) {
        return match bridge::confirm_workspace_recovery(&path, mock, job_id) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                report_startup_error(&error);
                ExitCode::FAILURE
            }
        };
    }
    match arguments.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        [subcommand, arguments @ ..] if subcommand == "probe" && arguments.len() == 7 => {
            match probe(arguments).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("App Server probe failed: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn report_startup_error(error: &str) {
    let message =
        format!("{error}\nThis error is on stderr. See the operations manual, section 7.1.\n");
    eprint!("{message}");
}

fn recovery_arguments(arguments: &[OsString]) -> Option<(PathBuf, bool, &str)> {
    let [command, rest @ ..] = arguments else {
        return None;
    };
    if command != "confirm-recovery" {
        return None;
    }
    let (mock, rest) = match rest {
        [flag, rest @ ..] if flag == "--mock" => (true, rest),
        _ => (false, rest),
    };
    let [config, path, confirmation, job_id] = rest else {
        return None;
    };
    if (config != "--config" && config != "-c")
        || path.is_empty()
        || confirmation != "--confirmed-job"
    {
        return None;
    }
    Some((path.into(), mock, job_id.to_str()?))
}

fn server_arguments(arguments: &[OsString]) -> Option<(PathBuf, Mode)> {
    fn mode(value: &OsString) -> Option<Mode> {
        match value.to_str()? {
            "--mock" => Some(Mode::Mock),
            "--print-codex-config" => Some(Mode::PrintCodexConfig),
            _ => None,
        }
    }
    let (mode, flag, path) = match arguments {
        [flag, path] => (Mode::Managed, flag, path),
        [first, second, third] => match mode(first) {
            Some(mode) => (mode, second, third),
            None => (mode(third)?, first, second),
        },
        _ => return None,
    };
    if (flag == "--config" || flag == "-c") && !path.is_empty() {
        Some((path.into(), mode))
    } else {
        None
    }
}

async fn probe(arguments: &[OsString]) -> Result<(), ExecutionError> {
    let [
        executable,
        schema,
        workspace,
        home,
        codex_home,
        temp,
        profile,
    ] = arguments
    else {
        return Err(ExecutionError::InvalidScope);
    };
    let compatibility = Compatibility::inspect(&PathBuf::from(schema))?;
    eprintln!("Schema capabilities: {compatibility:?}");
    let executor = AppServerExecutor::new(
        Runtime {
            executable: executable.into(),
            home: home.into(),
            codex_home: codex_home.into(),
            temp: temp.into(),
            path: if cfg!(unix) {
                vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]
            } else {
                Vec::new()
            },
            stop_grace: Duration::from_secs(2),
        },
        compatibility,
    )?;
    let report = executor
        .probe(
            ExecutionScope {
                workspace: workspace.into(),
                permission_profile: profile
                    .to_str()
                    .ok_or(ExecutionError::InvalidScope)?
                    .to_owned(),
                allow_read: true,
                allow_write: false,
                allow_agent_network: false,
                allow_model_submission: false,
                configuration_generation: 0,
                authentication_generation: 0,
            },
            Duration::from_secs(15),
        )
        .await;
    eprintln!("Probe: {report:?}");
    report.error.map_or(Ok(()), Err)
}
