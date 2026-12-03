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
        steer: Some(crate::protocol::Delivery::Immediate),
        interrupt: true,
        approvals: true,
        partial_messages: true,
        resume: true,
        commands: vec![],
        commands_omitted: 0,
        permission_modes: vec![PermissionMode::Default, PermissionMode::Plan],
        permission_switch: Some(crate::protocol::PermissionApply::Immediate),
    }
}

pub(super) fn profile() -> crate::Result<tempfile::TempDir> {
    let home = crate::adapter::antigravity_cli::home()?;
    std::fs::create_dir_all(&home)?;
    let mut settings = json!({"toolPermission":"strict", "agentMode":""});
    let path = home.join("settings.json");
    if path.try_exists()? {
        let original: Value = serde_json::from_reader(std::fs::File::open(path)?)?;
        if let Some(permissions) = original.get("permissions") {
            ensure!(permissions.is_object(), "invalid agy permission rules");
            for field in ["deny", "ask"] {
                if let Some(rules) = permissions.get(field) {
                    settings["permissions"][field] = rules.clone();
                }
            }
        }
        if let Some(sandbox) = original.get("enableTerminalSandbox") {
            settings["enableTerminalSandbox"] = sandbox.clone();
        }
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
