//! Read-only catalog requests for the desktop's bundled CLI boundary.
use super::Client;
use anyhow::{bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    operation: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    reference: String,
    #[serde(default)]
    session: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    page: usize,
    #[serde(default)]
    cursor: String,
    #[serde(default)]
    from: usize,
}

fn segment(value: &str) -> crate::Result<String> {
    ensure!(
        !value.is_empty()
            && value != "."
            && value != ".."
            && !value.contains(['/', '\\'])
            && !value.chars().any(char::is_control),
        "Invalid catalog path segment"
    );
    Ok(encode(value))
}
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn route(r: &Request) -> crate::Result<String> {
    let page = r.page.clamp(1, 100_000);
    if r.operation == "repositories" {
        let prefix = match r.scope.as_str() {
            "mine" => "api/me/agents",
            "" | "explore" => "api/agents",
            _ => bail!("Unsupported repository scope"),
        };
        return Ok(format!(
            "{prefix}?page={page}&per_page=24&q={}",
            encode(r.query.trim())
        ));
    }
    if r.operation == "search" {
        ensure!(!r.query.trim().is_empty(), "Enter a session search query");
        ensure!(
            matches!(r.scope.as_str(), "" | "explore"),
            "Session search covers all accessible repositories"
        );
        return Ok(format!(
            "api/search/sessions?q={}&page={page}&per=20",
            encode(r.query.trim())
        ));
    }
    let base = format!("api/agents/{}/{}", segment(&r.owner)?, segment(&r.name)?);
    let reference = encode(&r.reference);
    Ok(match r.operation.as_str() {
        "repository" => base,
        "metadata" => format!("{base}/metadata"),
        "refs" => format!("{base}/refs"),
        "sessions" => format!(
            "{base}/sessions?ref={}&page={page}&per=20{}",
            if reference.is_empty() {
                "*"
            } else {
                &reference
            },
            if r.cursor.is_empty() {
                String::new()
            } else {
                format!("&cursor={}", encode(&r.cursor))
            }
        ),
        "transcript" => {
            let from = r.from.clamp(1, 1_000_000);
            ensure!(
                !reference.is_empty() && r.reference != "*",
                "Select a saved reference before reading history"
            );
            format!(
                "{base}/sessions/{}?ref={reference}&from={from}&to={}&detail=inline",
                segment(&r.session)?,
                from + 10
            )
        }
        "files" => format!(
            "{base}/files{}",
            if reference.is_empty() {
                String::new()
            } else {
                format!("?ref={reference}")
            }
        ),
        "file" => {
            let path = r
                .path
                .split('/')
                .map(segment)
                .collect::<crate::Result<Vec<_>>>()?
                .join("/");
            format!(
                "{base}/files/{path}{}",
                if reference.is_empty() {
                    String::new()
                } else {
                    format!("?ref={reference}")
                }
            )
        }
        _ => bail!("Unsupported catalog operation"),
    })
}

/// A fixed set of team-project operations for the desktop's authenticated CLI boundary.
/// The renderer never chooses an HTTP method, path, or bearer credential.
#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum TeamProjectRequest {
    Organizations,
    Projects {
        org_id: String,
    },
    Create {
        org_id: String,
        name: String,
    },
    Invite {
        project_id: String,
        username: String,
    },
    Members {
        project_id: String,
    },
    PreviewInvitation {
        id: String,
        token: String,
    },
    AcceptInvitation {
        id: String,
        token: String,
    },
    Sessions {
        project_id: String,
    },
    SessionAssignment {
        agent_id: String,
        session_id: String,
    },
    AssignSession {
        project_id: String,
        agent_id: String,
        session_id: String,
        #[serde(deserialize_with = "Option::deserialize")]
        expected_project_id: Option<String>,
    },
}

fn invitation_token(token: &str) -> crate::Result<()> {
    ensure!(
        token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid team project invitation"
    );
    Ok(())
}

impl Client {
    pub fn team_project(&self, request: TeamProjectRequest) -> crate::Result<Value> {
        ensure!(
            self.has_token(),
            "Sign in to AgentGit before managing team projects"
        );
        match request {
            TeamProjectRequest::Organizations => self.get("api/orgs"),
            TeamProjectRequest::Projects { org_id } => {
                self.get(&format!("api/team-projects?org_id={}", encode(&org_id)))
            }
            TeamProjectRequest::Create { org_id, name } => {
                let name = name.trim();
                ensure!(
                    !org_id.is_empty() && !name.is_empty() && name.chars().count() <= 64,
                    "Select an organization and enter a project name (up to 64 characters)"
                );
                self.post("api/team-projects", &json!({"org_id":org_id,"name":name}))
            }
            TeamProjectRequest::Invite {
                project_id,
                username,
            } => {
                let username = username.trim();
                ensure!(
                    !username.is_empty() && username.len() <= 256,
                    "Enter an account username to invite"
                );
                self.post(
                    &format!("api/team-projects/{}/invitations", segment(&project_id)?),
                    &json!({"username":username}),
                )
            }
            TeamProjectRequest::Members { project_id } => self.get(&format!(
                "api/team-projects/{}/members",
                segment(&project_id)?
            )),
            TeamProjectRequest::PreviewInvitation { id, token } => {
                invitation_token(&token)?;
                self.post(
                    &format!("api/team-project-invitations/{}/preview", segment(&id)?),
                    &json!({"token":token}),
                )
            }
            TeamProjectRequest::AcceptInvitation { id, token } => {
                invitation_token(&token)?;
                self.post(
                    &format!("api/team-project-invitations/{}/accept", segment(&id)?),
                    &json!({"token":token}),
                )
            }
            TeamProjectRequest::Sessions { project_id } => self.get(&format!(
                "api/team-projects/{}/sessions",
                segment(&project_id)?
            )),
            TeamProjectRequest::SessionAssignment {
                agent_id,
                session_id,
            } => self.get(&format!(
                "api/team-project-sessions/{}/{}",
                segment(&agent_id)?,
                segment(&session_id)?
            )),
            TeamProjectRequest::AssignSession {
                project_id,
                agent_id,
                session_id,
                expected_project_id,
            } => {
                if let Some(previous) = &expected_project_id {
                    segment(previous)?;
                }
                self.put(
                    &format!(
                        "api/team-projects/{}/sessions/{}/{}",
                        segment(&project_id)?,
                        segment(&agent_id)?,
                        segment(&session_id)?,
                    ),
                    &json!({"expected_project_id":expected_project_id}),
                )
            }
        }
    }
}

impl Client {
    pub fn catalog_read(&self, request: Request) -> crate::Result<Value> {
        if request.operation == "status" {
            let mut result = json!({"hub": self.base(), "authenticated": false, "username": null});
            if self.has_token() {
                match self.me() {
                    Ok(me) => {
                        result["authenticated"] = json!(true);
                        result["username"] = json!(me.username);
                    }
                    Err(error) => result["error"] = json!(error.to_string()),
                }
            }
            return Ok(result);
        }
        let value: Value = self.get(&route(&request)?)?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(value: Value) -> Request {
        serde_json::from_value(value).unwrap()
    }
    #[test]
    fn catalog_cannot_route_to_arbitrary_paths() {
        for owner in ["..", "https://evil.test", "a/b", "a\\b", ""] {
            assert!(
                route(&request(
                    json!({"operation":"repository","owner":owner,"name":"repo"})
                ))
                .is_err()
            );
        }
        assert!(
            route(&request(
                json!({"operation":"file","owner":"alice","name":"repo","path":"a/../secret"})
            ))
            .is_err()
        );
        assert!(
            route(&request(
                json!({"operation":"delete","owner":"alice","name":"repo"})
            ))
            .is_err()
        );
    }
    /// The desktop accepts only typed team project operations; an arbitrary route, malformed
    /// invitation, or injected path never reaches the authenticated Hub client.
    #[test]
    fn team_project_requests_reject_arbitrary_paths_and_invitation_tokens() {
        assert!(
            serde_json::from_value::<TeamProjectRequest>(
                json!({"operation":"delete","path":"/api/agents"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<TeamProjectRequest>(
                json!({"operation":"create","org_id":"team","name":"work","path":"/api/agents"})
            )
            .is_err()
        );
        for id in ["..", "a/b", "https://evil.test", ""] {
            assert!(segment(id).is_err());
        }
        for token in ["", "xyz", "a&session=other"] {
            assert!(invitation_token(token).is_err());
        }
        assert!(invitation_token(&"a".repeat(64)).is_ok());
        assert_eq!(encode("team&other"), "team%26other");
        assert!(serde_json::from_value::<TeamProjectRequest>(
            json!({"operation":"assign_session","project_id":"project", "agent_id":"source", "session_id":"session"})
        ).is_err());
        assert!(serde_json::from_value::<TeamProjectRequest>(
            json!({"operation":"session_assignment","agent_id":"source", "session_id":"session", "url":"https://elsewhere.test"})
        ).is_err());
        assert!(
            serde_json::from_value::<TeamProjectRequest>(
                json!({"operation":"assign_session","project_id":"project", "agent_id":"source", "session_id":"session", "expected_project_id":null, "method":"DELETE"})
            )
            .is_err()
        );
    }
    #[test]
    fn refs_queries_and_file_names_cannot_inject_parameters() {
        let path = route(&request(json!({"operation":"transcript","owner":"alice","name":"repo","session":"native id","reference":"feature/a&detail=none","from":3}))).unwrap();
        assert_eq!(
            path,
            "api/agents/alice/repo/sessions/native%20id?ref=feature%2Fa%26detail%3Dnone&from=3&to=13&detail=inline"
        );
        let path = route(&request(
            json!({"operation":"repositories","query":"x&per_page=999","page":0}),
        ))
        .unwrap();
        assert_eq!(path, "api/agents?page=1&per_page=24&q=x%26per_page%3D999");
        let path = route(&request(
            json!({"operation":"sessions","owner":"alice","name":"repo"}),
        ))
        .unwrap();
        assert_eq!(path, "api/agents/alice/repo/sessions?ref=*&page=1&per=20");
    }
}
