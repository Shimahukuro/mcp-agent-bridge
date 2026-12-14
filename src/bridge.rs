mod artifacts;
mod backend;
mod cli;
mod config;
#[doc(hidden)]
pub mod lock_diagnostics;
mod mcp;
mod recovery;
mod service;
mod startup;
mod store;
mod types;

use std::path::Path;

#[derive(Clone, Copy)]
pub enum Mode {
    Managed,
    Mock,
    PrintCodexConfig,
}

pub async fn run(path: &Path, mode: Mode) -> Result<(), String> {
    let config = load_config(path)?;
    if matches!(mode, Mode::PrintCodexConfig) {
        let settings = backend::expected_settings(&config)
            .map_err(|_| "Cannot render managed Codex settings")?;
        let text = toml::to_string_pretty(&settings)
            .map_err(|_| "Cannot render managed Codex settings")?;
        use std::io::Write;
        std::io::stdout()
            .write_all(text.as_bytes())
            .map_err(|_| "Cannot write managed Codex settings")?;
        return Ok(());
    }
    let backend = backend::ExecutionBackend::prepare(&config, matches!(mode, Mode::Mock))
        .map_err(|_| "Managed Codex runtime configuration is invalid")?;
    let resume_enabled = backend.resume_enabled();
    let invalidate_session_enabled = backend.session_invalidation_enabled(&config);
    let name = config.server.name.clone();
    let service = service::Service::start(config, backend)
        .await
        .map_err(startup::StartupError::with_guidance)?;
    mcp::serve(name, resume_enabled, invalidate_session_enabled, service)
        .await
        .map_err(str::to_owned)
}

fn load_config(path: &Path) -> Result<config::Config, String> {
    use config::ConfigError;
    config::Config::load(path).map_err(|error| {
        match error {
            ConfigError::File => "Cannot read bridge configuration",
            ConfigError::Syntax => "Invalid TOML configuration or unknown fields",
            ConfigError::Values => "Unsupported or inconsistent configuration values",
            ConfigError::Paths => "Unsafe or unavailable configuration paths",
            ConfigError::Platform => "Bridge storage protections are unavailable on this platform",
        }
        .to_owned()
    })
}

pub fn confirm_workspace_recovery(path: &Path, mock: bool, job_id: &str) -> Result<(), String> {
    const INELIGIBLE: &str = "No eligible workspace block for this job";
    types::validate_uuid(job_id).map_err(|_| INELIGIBLE)?;
    let config = load_config(path)?;
    let backend = if mock { "mock" } else { "app-server" };
    recovery::confirm(&config, backend, job_id)?
        .then_some(())
        .ok_or_else(|| INELIGIBLE.to_owned())
}
