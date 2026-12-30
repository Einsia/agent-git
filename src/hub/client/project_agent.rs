use super::Client;
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Method {
    Get,
    Post,
    Put,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    method: Method,
    path: String,
    #[serde(default)]
    query: serde_json::Map<String, Value>,
    body: Option<Value>,
}

fn allowed(path: &str) -> bool {
    // Accept literal unreserved segments only: a proxy may decode escapes before routing.
    path.strip_prefix("/api/project-agent/")
        .is_some_and(|tail| {
            tail.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            })
        })
}

impl Client {
    pub(crate) fn project_agent(&self, input: &str) -> Result<Value> {
        let Request {
            method,
            path,
            query,
            body,
        } = serde_json::from_str(input)?;
        ensure!(allowed(&path), "Invalid project-agent path");
        ensure!(self.has_token(), "Sign in with agit login first");
        let mut url = url::Url::parse(&self.url(&path))?;
        for (key, value) in query {
            let text = match value {
                Value::String(s) => s,
                Value::Number(_) | Value::Bool(_) => value.to_string(),
                _ => bail!("Expected a scalar query parameter"),
            };
            url.query_pairs_mut().append_pair(&key, &text);
        }
        let mut response = self.send_with_refresh(&path, |token| {
            let auth = format!("Bearer {}", token.unwrap_or_default());
            let req = match method {
                Method::Get if body.is_none() => {
                    return self
                        .agent
                        .get(url.as_str())
                        .config()
                        .max_redirects(0)
                        .build()
                        .header("Authorization", auth)
                        .call();
                }
                Method::Get => self.agent.get(url.as_str()).force_send_body(),
                Method::Delete => self.agent.delete(url.as_str()).force_send_body(),
                Method::Post => self.agent.post(url.as_str()),
                Method::Put => self.agent.put(url.as_str()),
            }
            .config()
            .max_redirects(0)
            .build()
            .header("Authorization", auth);
            match &body {
                Some(json) => req.send_json(json),
                None => req.send_empty(),
            }
        })?;
        let status = response.status();
        let text = response
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_string()
            .map_err(|err| anyhow::anyhow!("HTTP {status}: {err}"))?;
        if !status.is_success() {
            let json = serde_json::from_str::<Value>(&text).unwrap_or_default();
            let detail = json["error"].as_str().unwrap_or(&text);
            bail!("HTTP {status}: {detail}");
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&text)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_literal_project_agent_routes_are_allowed() {
        assert!(allowed("/api/project-agent/projects/p-1/memory"));
        for path in [
            "https://other/api/project-agent/x",
            "//other/api/project-agent/x",
            "/api/project-agent-other/x",
            "/api/auth/login",
        ] {
            assert!(!allowed(path));
        }
        for suffix in [
            "../auth",
            "x/./y",
            "%2e%2e/auth",
            "x%252f..",
            "x\\..",
            "x?y",
            "x#y",
            "x\n..",
        ] {
            assert!(!allowed(&format!("/api/project-agent/{suffix}")));
        }
    }

    #[test]
    fn authenticated_project_agent_preserves_hub_refusals() {
        let (base, hub) = super::super::tests::fake_hub(1, |request| {
            assert!(request.starts_with("PUT /api/project-agent/projects/p/memory?q=a%26b "));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer session")
            );
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap(),
                serde_json::json!({"text":"note"})
            );
            (409, r#"{"error":"stale revision"}"#.into())
        });
        let err = Client::for_hub_with_token(&base, "session").project_agent(
            r#"{"method":"PUT","path":"/api/project-agent/projects/p/memory","query":{"q":"a&b"},"body":{"text":"note"}}"#
        ).unwrap_err();
        hub.join().unwrap();
        assert_eq!(err.to_string(), "HTTP 409 Conflict: stale revision");
    }
}
