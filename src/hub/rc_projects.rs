//! Project membership and device directory bindings have separate identities.

use super::Client;
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(clap::Subcommand)]
pub(crate) enum Action {
    /// List your memberships, projects and organizations.
    List,
    /// Create a project in an organization from the catalog.
    Create {
        org_id: Uuid,
        name: String,
        request_id: Uuid,
    },
    /// Invite an organization member at the reviewed project version.
    Invite {
        project: Uuid,
        username: String,
        expected_version: i64,
    },
    /// Preview an invitation without consuming it.
    Invitation { invitation: Uuid },
    /// Join the project named in a reviewed invitation.
    Accept { invitation: Uuid },
    /// Show a project's members and version.
    Show { project: Uuid },
    /// List visible sessions and the permissions you have for each.
    Sessions { project: Uuid },
    /// Resolve a session known to the device workspace.
    Locate {
        workspace_id: String,
        native_id: String,
    },
    /// Bind an archive destination to an existing direct session.
    BindArchive {
        session: Uuid,
        project: Uuid,
        epoch: i64,
        agent_id: String,
    },
    /// Retry a failed publication after checking the current project version.
    RetryPublication {
        session: Uuid,
        project: Uuid,
        epoch: i64,
        expected_version: i64,
    },
    /// Read published conversation history at a stable checkpoint.
    History {
        session: String,
        #[arg(long, requires = "checkpoint")]
        before: Option<u64>,
        #[arg(long, requires = "before")]
        checkpoint: Option<String>,
    },
    /// Read your pending approvals and submitted requests.
    Inbox,
    /// Resolve an existing repository archive to its project identity.
    Resolve {
        agent_id: String,
        session_id: String,
    },
    /// Reserve a new start. Reuse the same request UUID when retrying.
    Reserve {
        membership: Uuid,
        request_id: Uuid,
        #[arg(long)]
        agent_id: Option<String>,
        /// Cloud launches only. Omit for direct and SSH launches.
        #[arg(long)]
        workspace_id: Option<String>,
        /// Allow project members and the project agent to read the archive.
        #[arg(long, required = true)]
        share_with_project: bool,
    },
    /// Confirm a successful launch with its actual logical session ID.
    Confirm {
        start_id: Uuid,
        session_id: String,
        #[arg(long)]
        agent_id: Option<String>,
    },
    /// Assign an unassigned archive to a project.
    Import {
        project: Uuid,
        agent_id: String,
        session_id: String,
        #[arg(long)]
        expected_version: i64,
        #[arg(long, required = true)]
        acknowledge_topic_invalidation: bool,
        #[arg(long)]
        share_with_project: bool,
    },
    /// Move a registered session after checking both project versions.
    Move {
        session: Uuid,
        project: Uuid,
        #[arg(long)]
        epoch: i64,
        #[arg(long)]
        expected_version: i64,
        #[arg(long, requires = "expected_source_version")]
        expected_project_id: Option<Uuid>,
        #[arg(long, requires = "expected_project_id")]
        expected_source_version: Option<i64>,
        #[arg(long, required = true)]
        acknowledge_topic_invalidation: bool,
        #[arg(long)]
        share_with_project: bool,
    },
    /// Request permission with the first message, or send with existing permission.
    Send {
        session: Uuid,
        epoch: i64,
        request_id: Uuid,
        message: String,
        #[arg(long)]
        request_access: bool,
    },
    /// Read command state changes after the last cursor.
    Events {
        session: Uuid,
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
    /// Read the result of a previous input.
    Receipt { command: Uuid },
    /// Cancel queued input or request a fenced interrupt.
    Stop { command: Uuid },
}

impl Client {
    fn resolve_rc(&self, fields: [(&str, String); 2]) -> Result<Value> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        self.get(&format!("api/rc/v1/sessions/resolve?{query}"))
    }

    pub(crate) fn rc_project(&self, action: Action) -> Result<Value> {
        const BASE: &str = "api/rc/v1";
        match action {
            Action::List => self.get(&format!("{BASE}/projects")),
            Action::Create {
                org_id,
                name,
                request_id,
            } => self.post(
                &format!("{BASE}/projects"),
                &json!({"org_id": org_id, "name": name, "request_id": request_id}),
            ),
            Action::Invite {
                project,
                username,
                expected_version,
            } => self.post(
                &format!("{BASE}/projects/{project}/invitations"),
                &json!({"username": username, "expected_version": expected_version}),
            ),
            Action::Invitation { invitation } => {
                self.get(&format!("{BASE}/invitations/{invitation}"))
            }
            Action::Accept { invitation } => self.post(
                &format!("{BASE}/invitations/{invitation}/accept"),
                &json!({}),
            ),
            Action::Show { project } => self.get(&format!("{BASE}/projects/{project}")),
            Action::Sessions { project } => {
                self.get(&format!("{BASE}/projects/{project}/sessions"))
            }
            Action::Inbox => self.get(&format!("{BASE}/inbox")),
            Action::Locate {
                workspace_id,
                native_id,
            } => self.resolve_rc([("workspace_id", workspace_id), ("native_id", native_id)]),
            Action::Resolve {
                agent_id,
                session_id,
            } => self.resolve_rc([("agent_id", agent_id), ("session_id", session_id)]),
            Action::BindArchive {
                session,
                project,
                epoch,
                agent_id,
            } => self.put(
                &format!("{BASE}/sessions/{session}/archive-repository"),
                &json!({
                    "project_id": project,
                    "epoch": epoch,
                    "agent_id": agent_id,
                }),
            ),
            Action::RetryPublication {
                session,
                project,
                epoch,
                expected_version,
            } => self.post(
                &format!("{BASE}/sessions/{session}/publication/retry"),
                &json!({
                    "project_id": project,
                    "epoch": epoch,
                    "expected_version": expected_version,
                }),
            ),
            Action::History {
                session,
                before,
                checkpoint,
            } => {
                let id = session.strip_prefix("snapshot-").unwrap_or(&session);
                ensure!(
                    Uuid::try_parse(id).is_ok_and(|value| value.to_string() == id),
                    "Invalid session or snapshot ID"
                );
                let mut path = format!("{BASE}/sessions/{session}/history");
                if let (Some(before), Some(commit)) = (before, checkpoint) {
                    let checkpoint = super::client::urlencode(&commit);
                    path.push_str(&format!("?before={before}&checkpoint={checkpoint}"));
                }
                self.get(&path)
            }
            Action::Reserve {
                membership,
                request_id,
                agent_id,
                workspace_id,
                share_with_project,
            } => self.post(
                &format!("{BASE}/session-starts"),
                &json!({
                    "request_id": request_id,
                    "rc_membership_id": membership,
                    "agent_id": agent_id,
                    "workspace_id": workspace_id,
                    "share_with_project": share_with_project,
                }),
            ),
            Action::Confirm {
                start_id,
                session_id,
                agent_id,
            } => self.put(
                &format!("{BASE}/session-starts/{start_id}"),
                &json!({
                    "session_id": session_id,
                    "agent_id": agent_id,
                }),
            ),
            Action::Import {
                project,
                agent_id,
                session_id,
                expected_version,
                acknowledge_topic_invalidation,
                share_with_project,
            } => self.post(
                &format!("{BASE}/projects/{project}/sessions/import"),
                &json!({
                    "agent_id": agent_id,
                    "session_id": session_id,
                    "expected_version": expected_version,
                    "acknowledge_topic_invalidation": acknowledge_topic_invalidation,
                    "share_with_project": share_with_project,
                }),
            ),
            Action::Move {
                session,
                project,
                epoch,
                expected_version,
                expected_project_id,
                expected_source_version,
                acknowledge_topic_invalidation,
                share_with_project,
            } => self.put(
                &format!("{BASE}/sessions/{session}/project-policy"),
                &json!({
                    "project_id": project,
                    "epoch": epoch,
                    "expected_version": expected_version,
                    "expected_project_id": expected_project_id,
                    "expected_source_version": expected_source_version,
                    "acknowledge_topic_invalidation": acknowledge_topic_invalidation,
                    "share_with_project": share_with_project,
                }),
            ),
            Action::Send {
                session,
                epoch,
                request_id,
                message,
                request_access,
            } => {
                ensure!(
                    !message.trim().is_empty() && message.len() <= 3500,
                    "Enter a message up to 3500 UTF-8 bytes."
                );
                let path = if request_access {
                    "requests"
                } else {
                    "commands"
                };
                self.post(
                    &format!("{BASE}/sessions/{session}/{path}"),
                    &json!({
                        "request_id": request_id,
                        "epoch": epoch,
                        "message": message,
                    }),
                )
            }
            Action::Events { session, after } => {
                self.get(&format!("{BASE}/sessions/{session}/events?after={after}"))
            }
            Action::Receipt { command } => self.get(&format!("{BASE}/commands/{command}")),
            Action::Stop { command } => {
                self.post(&format!("{BASE}/commands/{command}/stop"), &json!({}))
            }
        }
    }
}
