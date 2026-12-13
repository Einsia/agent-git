//! The Antigravity IDE & Antigravity 2.0 adapter. **Import-only**.
//!
//! Antigravity IDE (`~/.gemini/antigravity-ide/`) and Antigravity 2.0 (`~/.gemini/antigravity/`)
//! share the same step-based JSONL transcript projection and global `~/.gemini/config/` hook,
//! skill, and MCP surface, but have no portable CLI resume installer. Declaring
//! [`Capability::ImportOnly`] keeps `agit resume` from launching an unrelated `agy` process.

use super::antigravity;
use super::{
    Adapter, Capability, Installed, RecordClass, Session, SessionRef, ToolDetails, native_snapshot,
};
use crate::Result;
use anyhow::{Context, bail, ensure};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct AntigravityIde;

/// App data directories owned by non-CLI Antigravity surfaces: standalone IDE and Antigravity 2.0.
pub(crate) fn roots() -> Result<Vec<PathBuf>> {
    let home = crate::infra::config::user_home().context("the user home is not set")?;
    Ok(vec![
        home.join(".gemini/antigravity-ide"),
        home.join(".gemini/antigravity"),
    ])
}

/// Whether either non-CLI Antigravity app data directory exists on this machine.
/// Presence checks test these roots directly rather than `~/.gemini/config`, which is shared with
/// Antigravity CLI and would otherwise misreport IDE presence when only `agy` is installed.
#[cfg(feature = "cli")]
pub(crate) fn any_root_exists() -> bool {
    roots().is_ok_and(|dirs| {
        dirs.iter()
            .any(|dir| dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()))
    })
}

pub(crate) fn path_root_and_id(path: &Path) -> Option<(PathBuf, &str)> {
    for root in roots().ok()? {
        if let Some(id) = antigravity::path_id_in(&root, path) {
            return Some((root, id));
        }
    }
    None
}

#[cfg(any(feature = "cli", feature = "rc"))]
pub(crate) fn path_id(path: &Path) -> Option<&str> {
    path_root_and_id(path).map(|(_, id)| id)
}

#[cfg(any(feature = "cli", feature = "rc"))]
pub(crate) fn hook_transcript(id: &str, reported: &Path, stop: bool) -> Option<PathBuf> {
    let mut matched = None;
    for root in roots().ok()? {
        if let Some(path) = antigravity::hook_transcript_in(&root, id, reported, stop) {
            if matched.is_some() {
                return None;
            }
            matched = Some(path);
        }
    }
    matched
}

pub(crate) fn recorded_workspace_at(root: &Path, id: &str) -> Option<String> {
    antigravity::recorded_workspace_in(root, id)
}

#[cfg(feature = "cli")]
pub(crate) fn workspace_lookup_at(root: &Path, id: &str) -> antigravity::WorkspaceLookup {
    antigravity::workspace_lookup_in(root, id)
}

/// Resolve a native transcript file without opening any SQLite index.
/// If both IDE and Antigravity 2.0 roots hold a transcript for the same UUID, fail closed with
/// `Ambiguous` rather than guessing which surface owns it.
pub(crate) fn lookup_file_without_database(
    id: &str,
    limits: native_snapshot::Limits,
) -> native_snapshot::Result<native_snapshot::Source> {
    native_snapshot::validate_id(id, limits)?;
    if !antigravity::canonical_id(id) {
        return Err(native_snapshot::Unavailable::NotFound);
    }
    let roots = roots().map_err(|_| native_snapshot::Unavailable::Read)?;
    let mut found: Option<PathBuf> = None;
    for root in roots {
        if let Some(path) = antigravity::transcript_path_in(&root, id)
            .filter(|p| antigravity::checked_file_in(&root, p))
        {
            if found.is_some() {
                return Err(native_snapshot::Unavailable::Ambiguous);
            }
            found = Some(path);
        }
    }
    let path = found.ok_or(native_snapshot::Unavailable::NotFound)?;
    native_snapshot::source_at("antigravity-ide", id, path)
}

impl Adapter for AntigravityIde {
    fn id(&self) -> &'static str {
        "antigravity-ide"
    }

    fn cli(&self) -> &'static str {
        "antigravity"
    }

    fn capability(&self) -> Capability {
        Capability::ImportOnly
    }

    fn format(&self) -> &'static str {
        "antigravity-cli"
    }

    fn requires_turn_end(&self) -> bool {
        true
    }

    fn sessions_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        let repo = repo.canonicalize()?;
        Ok(self
            .all_sessions()?
            .into_iter()
            .filter(|session| {
                session
                    .cwd
                    .as_ref()
                    .and_then(|cwd| Path::new(cwd).canonicalize().ok())
                    .as_ref()
                    == Some(&repo)
            })
            .collect())
    }

    fn all_sessions(&self) -> Result<Vec<SessionRef>> {
        let mut sessions = Vec::new();
        let mut seen = HashSet::new();
        for root in roots()? {
            if !root.is_dir() {
                continue;
            }
            for session in antigravity::list_sessions_in(&root, self.id(), true)? {
                if seen.insert(session.id.clone()) {
                    sessions.push(session);
                }
            }
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.mtime));
        Ok(sessions)
    }

    fn resolve(&self, id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        self.lookup_native_readonly(id, native_snapshot::Limits::default())
            .ok()
            .map(|source| source.path)
    }

    fn lookup_native_readonly(
        &self,
        id: &str,
        limits: native_snapshot::Limits,
    ) -> native_snapshot::Result<native_snapshot::Source> {
        lookup_file_without_database(id, limits)
    }

    fn snapshot_native_readonly(
        &self,
        source: &native_snapshot::Source,
        limits: native_snapshot::Limits,
    ) -> native_snapshot::Result<native_snapshot::Snapshot> {
        if *source != self.lookup_native_readonly(&source.session_id, limits)? {
            return Err(native_snapshot::Unavailable::Read);
        }
        let snapshot = native_snapshot::read_file(source, limits)?;
        let text = std::str::from_utf8(&snapshot.bytes)
            .map_err(|_| native_snapshot::Unavailable::Incomplete)?;
        if !text.ends_with('\n') || text.is_empty() {
            return Err(native_snapshot::Unavailable::Incomplete);
        }
        antigravity::parse_steps(text, self.id())
            .map_err(|_| native_snapshot::Unavailable::Incomplete)?;
        Ok(snapshot)
    }

    fn read_native_bytes_at(&self, id: &str, path: &Path) -> Result<Vec<u8>> {
        let limits = native_snapshot::Limits::default();
        let source = self.lookup_native_readonly(id, limits)?;
        ensure!(source.path == path, "selected capture path does not match");
        Ok(self.snapshot_native_readonly(&source, limits)?.bytes)
    }

    fn record_class(&self, record: &serde_json::Value) -> RecordClass {
        if antigravity::native_step(record) {
            RecordClass::Content
        } else {
            RecordClass::Unknown
        }
    }

    fn parse(&self, text: &str) -> Result<Session> {
        antigravity::parse_steps(text, self.id())
    }

    fn tool_details(&self, _raw: &str, session: &Session, _include_output: bool) -> ToolDetails {
        antigravity::tool_details(session)
    }

    fn parse_for_replay(&self, text: &str) -> Result<Session> {
        Ok(antigravity::parse_for_replay(
            self.parse(text)?,
            "Antigravity IDE",
        ))
    }

    fn parse_observed_at(&self, path: &Path, text: &str) -> Result<Session> {
        let mut session = self.parse(text)?;
        if let Some((root, id)) = path_root_and_id(path) {
            session.id = id.to_owned();
            session.cwd = recorded_workspace_at(&root, id);
        }
        Ok(session)
    }

    fn render(&self, _session: &Session, _id: &str, _cwd: &Path) -> Result<String> {
        bail!("Antigravity IDE sessions are import-only")
    }

    fn mint_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn install(&self, _content: &str, _id: &str, _cwd: &Path) -> Result<Installed> {
        bail!("Antigravity IDE sessions are import-only")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::publication_records;

    /// Antigravity IDE and Antigravity 2.0 transcripts are discovered across both roots even
    /// without a summary database, reject ambiguous duplicate IDs and symlink escapes, stay
    /// import-only, and sanitize user metadata for publication. A wrong implementation that only
    /// scans one root, guesses when both roots hold the same UUID, or advertises resume fails here.
    #[test]
    fn ide_adapter_discovers_both_roots_rejects_ambiguous_ids_and_stays_import_only() {
        const CHILD: &str = "AGIT_ANTIGRAVITY_IDE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            const IDE_ID: &str = "11111111-1111-4111-8111-111111111111";
            const APP_ID: &str = "22222222-2222-4222-8222-222222222222";
            const DUP_ID: &str = "33333333-3333-4333-8333-333333333333";
            let adapter = AntigravityIde;
            assert_eq!(adapter.capability(), Capability::ImportOnly);
            assert_eq!(adapter.format(), "antigravity-cli");
            assert!(adapter.start_command(Path::new("/tmp")).is_none());
            assert!(
                adapter
                    .resume_command(IDE_ID, Path::new("/tmp"), None, None)
                    .is_none()
            );
            assert!(adapter.install("", IDE_ID, Path::new("/tmp")).is_err());

            let found = adapter.all_sessions().unwrap();
            let ide_ref = found
                .iter()
                .find(|s| s.id == IDE_ID)
                .expect("ide root session");
            let app_ref = found
                .iter()
                .find(|s| s.id == APP_ID)
                .expect("app root session");
            assert_eq!(ide_ref.gist.as_deref(), Some("Check IDE transcript"));
            assert_eq!(app_ref.gist.as_deref(), Some("Check App transcript"));

            let limits = native_snapshot::Limits::default();
            let ide_src = adapter.lookup_native_readonly(IDE_ID, limits).unwrap();
            let snap = adapter.snapshot_native_readonly(&ide_src, limits).unwrap();
            assert!(!snap.bytes.is_empty());

            let dup_err = adapter.lookup_native_readonly(DUP_ID, limits).unwrap_err();
            assert_eq!(dup_err, native_snapshot::Unavailable::Ambiguous);

            let raw: serde_json::Value = serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-12-11T08:42:20Z",
                "content": "<USER_REQUEST>\nHello IDE\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nsecret\n</ADDITIONAL_METADATA>"
            });
            let published = publication_records::published("antigravity-ide", &raw)
                .expect("antigravity-ide user step publishes");
            assert_eq!(
                published["content"].as_str(),
                Some("<USER_REQUEST>\nHello IDE\n</USER_REQUEST>")
            );
            return;
        }

        let home = tempfile::tempdir().unwrap();
        let write_tx = |root: &str, id: &str, prompt: &str| {
            let path = home
                .path()
                .join(root)
                .join("brain")
                .join(id)
                .join(".system_generated/logs/transcript.jsonl");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let step0 = serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-12-11T08:42:20Z",
                "content": format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>")
            });
            let step1 = serde_json::json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-11T08:42:25Z",
                "content": "Done"
            });
            std::fs::write(&path, format!("{step0}\n{step1}\n")).unwrap();
        };
        write_tx(
            ".gemini/antigravity-ide",
            "11111111-1111-4111-8111-111111111111",
            "Check IDE transcript",
        );
        write_tx(
            ".gemini/antigravity",
            "22222222-2222-4222-8222-222222222222",
            "Check App transcript",
        );
        write_tx(
            ".gemini/antigravity-ide",
            "33333333-3333-4333-8333-333333333333",
            "Duplicate IDE",
        );
        write_tx(
            ".gemini/antigravity",
            "33333333-3333-4333-8333-333333333333",
            "Duplicate App",
        );

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "adapter::antigravity_ide::tests::ide_adapter_discovers_both_roots_rejects_ambiguous_ids_and_stays_import_only",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
