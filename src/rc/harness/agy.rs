use crate::protocol::{PermissionMode, RuntimeCapability};
use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) const RUNTIME: &str = "antigravity-cli";

pub(super) fn capability() -> RuntimeCapability {
    let version = super::probe_version("agy", &["--version"]);
    RuntimeCapability {
        runtime: RUNTIME.into(),
        available: version.as_deref() == Some("1.5.21"),
        version,
        steer: None,
        interrupt: true,
        approvals: false,
        partial_messages: true,
        resume: true,
        commands: vec![],
        commands_omitted: 0,
        permission_modes: vec![PermissionMode::Default],
        permission_switch: None,
    }
}

pub(super) fn profile() -> crate::Result<tempfile::TempDir> {
    let home = crate::adapter::antigravity_cli::home()?;
    std::fs::create_dir_all(&home)?;
    let mut settings = json!({"toolPermission":"strict", "permissions":{"deny":["read_file(*)","write_file(*)","command(*)","mcp(*)","read_url(*)","execute_url(*)"]}});
    let path = home.join("settings.json");
    if path.try_exists()? {
        let original: Value = serde_json::from_reader(std::fs::File::open(path)?)?;
        for field in ["modelProvider", "model"] {
            if let Some(value) = original[field].as_str() {
                settings[field] = json!(value);
            }
        }
    }
    let dir = tempfile::Builder::new()
        .prefix("agit-rc-")
        .tempdir_in(home)?;
    std::fs::write(
        dir.path().join("settings.json"),
        serde_json::to_vec(&settings)?,
    )?;
    Ok(dir)
}

pub(in crate::rc) fn validate_resume(id: &str, cwd: &Path) -> crate::Result<PathBuf> {
    let source =
        crate::adapter::antigravity_cli::transcript_path(id).context("invalid agy session ID")?;
    if crate::adapter::antigravity_cli::hook_transcript(id, &source, true).is_none() {
        std::fs::symlink_metadata(&source).context("agy transcript is unavailable")?;
        bail!("invalid agy transcript location");
    }
    let recorded = crate::adapter::antigravity_cli::recorded_workspace(id)
        .context("agy has no recorded workspace for this session")?;
    ensure!(
        std::fs::canonicalize(recorded)? == std::fs::canonicalize(cwd)?,
        "agy session belongs to a different workspace"
    );
    Ok(source)
}
