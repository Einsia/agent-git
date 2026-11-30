//! `agit mcp` — the stdio MCP server (hidden subcommand).
//!
//! Exposes search / show / view / status / commit (PRD: "the main entry point for search is MCP,
//! not the terminal" — a stuck agent first searches for "has anyone handled this").
//!
//! The implementation is deliberately plain: a tool call starts an `agit <command>` subprocess
//! and wraps its stdout in the MCP response. Tool semantics and the CLI therefore always agree;
//! there is no duplicate implementation to drift.

use super::CmdResult;
use crate::ExitCode;
use clap::Args as ClapArgs;
use std::io::{BufRead as _, Write as _};

#[derive(ClapArgs)]
pub struct Args {}

pub fn run(_args: Args) -> CmdResult {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(resp) = handle(&req) else { continue };
        let mut out = stdout.lock();
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
    Ok(ExitCode::Ok)
}

fn handle(req: &serde_json::Value) -> Option<String> {
    let id = req.get("id").cloned();
    let method = req.get("method")?.as_str()?;
    match method {
        "initialize" => Some(result(
            id,
            serde_json::json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "agit", "version": env!("CARGO_PKG_VERSION")},
            }),
        )),
        "notifications/initialized" | "ping" => {
            if method == "ping" {
                Some(result(id, serde_json::json!({})))
            } else {
                None
            }
        }
        "tools/list" => Some(result(
            id,
            serde_json::json!({
                "tools": [
                    {"name":"activity","description":"Read a person's submitted user and assistant conversation text by Hub username/account ID or legacy Git author and the time each message was sent. Results are contributions (one per saved commit, oldest first) holding their new messages, each with sent_at; tools and repeated cumulative history are excluded. sent_at is the time the runtime recorded, or the save time when it recorded none; encrypted projections are selected by accepted publication time. Fetch and query locally when cloned, otherwise query the Hub. Follow next_cursor while has_more, even after an empty page. incomplete covers every page so far; reasons counts what could not be read; warnings such as author_not_found do not affect completeness.","inputSchema":{"type":"object","properties":{"repo":{"type":"string"},"author":{"type":"string"},"since":{"type":"string"},"before":{"type":"string"},"session":{"type":"string"},"cursor":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":crate::domain::activity::MAX_LIMIT},"assistant":{"type":"string","enum":["all","last"],"description":"all (default) or last: only the final assistant message before each user message"}},"required":["repo","author","since","before"],"additionalProperties":false}},
                    {"name": "search", "description": "Search readable AgentGit history. Use query for one search, or queries for an ordered batch (up to 16, four in flight). Shared filters: repo (owner/name), owner, author (saved Git author name/email), since (inclusive UTC saved time), before (exclusive UTC saved time), runtime, scopes (prompt/reply/tool/output/edit/summary), tool, path. Queries also accept quoted phrases, -exclude and qualifiers such as turns:>20. Inspect incomplete and unknown before concluding no work exists. Scope identifies the evidence; secondhand means a compact summary. Outcome/confidence are heuristics: open a hit before relying on it. Pagination includes page, per and has_more. scope restricts sessions or agents to mine (personally owned repositories), org (readable repositories in current membership organizations), public, or one owner/repo; every remote search requires login. local=true searches saved local session history without HTTP or native transcript access; it keeps the login precondition and refuses scope, here and unsupported Hub-only filters/types before scanning.", "inputSchema": {"type":"object","properties":{"local":{"type":"boolean"},"query":{"type":"string"},"queries":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":16},"type":{"type":"string","enum":["sessions","agents","prs","people"]},"sort":{"type":"string","enum":["best","recent","turns"]},"limit":{"type":"integer","minimum":1,"maximum":super::search::MAX_LIMIT},"page":{"type":"integer","minimum":1},"scope":{"type":"string","description":"mine, org, public, or owner/repo; sessions and agents only"},"here":{"type":"boolean","description":"Restrict sessions to the current code Git repository exact origin; requires a supporting Hub."},"repo":{"type":"string"},"owner":{"type":"string"},"author":{"type":"string"},"since":{"type":"string"},"before":{"type":"string"},"runtime":{"type":"string"},"scopes":{"type":"array","items":{"type":"string","enum":["prompt","reply","tool","output","edit","summary"]}},"tool":{"type":"string"},"path":{"type":"string"}},"additionalProperties":false}},
                    {"name": "show", "description": "Search first, then read ref#n or ref#n.k. A session ref lists 16 prompt summaries per page.", "inputSchema": {"type":"object","properties":{"ref":{"type":"string"},"page":{"type":"integer","minimum":1}},"additionalProperties":false}},
                    {"name": "view", "description": "Read 32 ordered VIEW event excerpts per page. Advance page until a short page.", "inputSchema": {"type":"object","properties":{"ref":{"type":"string"},"page":{"type":"integer","minimum":1}},"additionalProperties":false}},
                    {"name": "status", "description": "who am I + sync status", "inputSchema": {"type":"object","properties":{}}},
                    {"name": "commit", "description": "Settle a saved session's completed turns. target (owner/repo@branch) selects it; omitted, only this server's AGIT_SESSION selects it. Without either, nothing is settled and the error names the saved target of the runtime session this server's environment names, to pass as target once you have confirmed it is this conversation.", "inputSchema": {"type":"object","properties":{"target":{"type":"string","description":"owner/repo@branch"},"milestone":{"type":"string"}}}},
                    {"name": "rc_status", "description": "Is this machine connected to a hub, and what sessions is the daemon supervising? Use it to find out whether you are being watched remotely.", "inputSchema": {"type":"object","properties":{}}},
                    {"name": "rc_list", "description": "The machines paired to this account (including offline ones)", "inputSchema": {"type":"object","properties":{}}},
                ]
            }),
        )),
        "tools/call" => {
            let name = req.pointer("/params/name")?.as_str()?.to_string();
            let args = req
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_default();
            let started = std::time::Instant::now();
            let out = call_tool(&name, &args);
            crate::telemetry::mcp_finished(&name, !out.is_error, started.elapsed());
            Some(result(
                id,
                serde_json::json!({
                    "content": [{"type": "text", "text": out.text}],
                    "isError": out.is_error,
                }),
            ))
        }
        _ => Some(result(id, serde_json::json!({}))),
    }
}

fn result(id: Option<serde_json::Value>, r: serde_json::Value) -> String {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": r}).to_string()
}

struct ToolOutput {
    text: String,
    is_error: bool,
}

impl ToolOutput {
    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    #[serde(default)]
    local: bool,
    query: Option<String>,
    #[serde(default)]
    queries: Vec<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    sort: Option<String>,
    limit: Option<usize>,
    page: Option<usize>,
    scope: Option<String>,
    #[serde(default)]
    here: bool,
    repo: Option<String>,
    owner: Option<String>,
    author: Option<String>,
    since: Option<String>,
    before: Option<String>,
    runtime: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    tool: Option<String>,
    path: Option<String>,
}

fn search_arguments(args: &serde_json::Value) -> Result<Vec<String>, String> {
    if let Some(scope) = args.get("scope")
        && !scope.is_string()
    {
        return Err(
            "invalid search scope: expected mine, org, public, or an owner/repo string".into(),
        );
    }
    let args: SearchArgs = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
    let mut out = vec!["search".to_owned(), "--mcp".to_owned()];
    if args.local {
        out.push("--local".to_owned());
    }
    if args.here {
        out.push("--here".into());
    }
    for query in args.query.into_iter().chain(args.queries) {
        out.extend(["--query".to_owned(), query]);
    }
    for (flag, value) in [
        ("--type", args.kind),
        ("--sort", args.sort),
        ("--scope", args.scope),
        ("--repo", args.repo),
        ("--owner", args.owner),
        ("--author", args.author),
        ("--since", args.since),
        ("--before", args.before),
        ("--runtime", args.runtime),
        ("--tool", args.tool),
        ("--path", args.path),
        ("--limit", args.limit.map(|n| n.to_string())),
        ("--page", args.page.map(|n| n.to_string())),
    ] {
        if let Some(value) = value {
            out.extend([flag.to_owned(), value]);
        }
    }
    for scope in args.scopes {
        out.extend(["--in".to_owned(), scope]);
    }
    Ok(out)
}

fn activity_arguments(args: &serde_json::Value) -> Result<Vec<String>, String> {
    let mut object = args
        .as_object()
        .cloned()
        .ok_or("activity arguments must be an object")?;
    let repo = object
        .remove("repo")
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or("repo is required")?;
    super::parse_slug(&repo).map_err(|e| e.to_string())?;
    let query: crate::domain::activity::Query =
        serde_json::from_value(object.into()).map_err(|e| e.to_string())?;
    query.selection().map_err(|e| e.to_string())?;
    let mut out = vec![
        "activity".into(),
        format!("--author={}", query.author),
        format!("--since={}", query.since),
        format!("--before={}", query.before),
        format!("--limit={}", query.limit.unwrap_or(50)),
        format!(
            "--assistant={}",
            match query.assistant {
                crate::domain::activity::Assistant::All => "all",
                crate::domain::activity::Assistant::Last => "last",
            }
        ),
    ];
    for (key, value) in [("session", query.session), ("cursor", query.cursor)] {
        if let Some(value) = value {
            out.push(format!("--{key}={value}"));
        }
    }
    out.extend(["--".into(), repo]);
    Ok(out)
}

/// Subprocess stdin must be closed so a CLI prompt cannot consume the MCP request stream.
fn call_tool(name: &str, args: &serde_json::Value) -> ToolOutput {
    let exe = std::env::current_exe().unwrap_or_else(|_| "agit".into());
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--no-color").stdin(std::process::Stdio::null());
    if !matches!(name, "search" | "show") {
        cmd.arg("--json");
    }
    // A tool's stdout is its result payload, independent of human presentation.
    cmd.env("AGIT_PROTOCOL_CHILD", "1").env_remove("AGIT_QUIET");
    if crate::telemetry::MCP_TOOLS.contains(&name) {
        cmd.env("AGIT_MCP_TOOL", name);
    }
    if let Some(parent) = crate::telemetry::parent_invocation_id() {
        cmd.env("AGIT_TELEMETRY_PARENT_ID", parent);
    }
    match name {
        "activity" => match activity_arguments(args) {
            Ok(arguments) => {
                cmd.args(arguments);
            }
            Err(error) => return ToolOutput::error(format!("invalid activity arguments: {error}")),
        },
        "search" => match search_arguments(args) {
            Ok(arguments) => {
                cmd.args(arguments);
            }
            Err(error) => return ToolOutput::error(format!("invalid search arguments: {error}")),
        },
        "show" | "view" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Selection {
                #[serde(rename = "ref")]
                target: Option<String>,
                page: Option<std::num::NonZeroUsize>,
            }
            let selection = match serde_json::from_value::<Selection>(args.clone()) {
                Ok(selection) => selection,
                Err(error) => {
                    return ToolOutput::error(format!("invalid {name} arguments: {error}"));
                }
            };
            cmd.arg(name);
            if let Some(page) = selection.page {
                cmd.arg("--page").arg(page.to_string());
            }
            if let Some(target) = selection.target {
                cmd.arg("--").arg(target);
            }
        }
        "status" => {
            cmd.arg("status");
        }
        "commit" => {
            let target = match commit_target(args) {
                Ok(target) => target,
                Err(error) => return ToolOutput::error(error),
            };
            cmd.arg("commit");
            if let Some(target) = target {
                cmd.arg(target);
            }
            if let Some(m) = args.get("milestone").and_then(|v| v.as_str()) {
                cmd.args(["--milestone", m]);
            }
        }
        "rc_status" => {
            cmd.args(["rc", "status"]);
        }
        "rc_list" => {
            cmd.args(["rc", "list"]);
        }
        other => return ToolOutput::error(format!("unknown tool {other}")),
    }
    match cmd.output() {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            if name == "show" && stdout.len().saturating_add(stderr.len()) > 64 * 1024 {
                return ToolOutput::error(
                    "Selected output exceeds 65536 bytes. Use search or select one event with ref#n.k.",
                );
            }
            if o.status.success() {
                ToolOutput {
                    text: mcp_result(name, &stdout),
                    is_error: false,
                }
            } else if serde_json::from_str::<serde_json::Value>(&stdout).is_ok() {
                ToolOutput::error(stdout.into_owned())
            } else {
                ToolOutput::error(format!(
                    "(exit {})\n{}{}",
                    o.status.code().unwrap_or(-1),
                    stdout,
                    stderr
                ))
            }
        }
        Err(e) => ToolOutput::error(format!("could not run the tool: {e}")),
    }
}

/// The target the caller named. `null` and an empty string are how tool callers leave an optional
/// argument unset, so both mean "not named"; anything else must be a target string that cannot be
/// read as an option.
fn explicit_commit_target(args: &serde_json::Value) -> Result<Option<String>, String> {
    match args.get("target") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(target)) if target.is_empty() => Ok(None),
        Some(serde_json::Value::String(target)) if !target.starts_with('-') => {
            Ok(Some(target.clone()))
        }
        Some(_) => Err("invalid commit target: expected owner/repo@branch".into()),
    }
}

/// The commit tool's target: the explicit argument, else none so that the server's
/// `AGIT_SESSION` selects it.
///
/// The server's environment is fixed when it starts, so after a `/clear`, or in a server shared
/// across conversations, a runtime variable can name an earlier conversation than the caller's.
/// Settling that conversation's target would save, and with automatic push publish, turns the
/// caller never asked about, and no later call can undo it. So a runtime identity never selects
/// the target here: without a target or `AGIT_SESSION` nothing runs, and the error names the
/// saved target of the conversation the environment names for the caller to confirm and pass.
/// When the environment names none with a target, it names the one conversation saved from the
/// server's folder instead, as `agit commit` does, for the caller to confirm in the same way.
fn commit_target(args: &serde_json::Value) -> Result<Option<String>, String> {
    if let Some(target) = explicit_commit_target(args)? {
        return Ok(Some(target));
    }
    if std::env::var_os("AGIT_SESSION").is_some_and(|value| !value.is_empty()) {
        return Ok(None);
    }
    let sessions = super::context::runtime_sessions();
    let folder = || {
        let saved = std::env::current_dir()
            .ok()
            .and_then(|cwd| super::status::folder_saved(&cwd))?;
        if let Some((slug, branch)) = saved.one() {
            return Some(format!(
                ". The one conversation saved from this folder is {slug}@{branch}; if it is this conversation, call commit again with target \"{slug}@{branch}\""
            ));
        }
        let choice = saved.choice()?;
        Some(if saved.here.is_empty() {
            format!(". {choice}")
        } else {
            format!(
                ". {choice}; call commit again with the one that is this conversation as `target`"
            )
        })
    };
    Err(match sessions.as_slice() {
        [] => format!(
            "no session target: pass `target` as owner/repo@branch; this server's environment names no runtime session and carries no AGIT_SESSION{}",
            folder().unwrap_or_default()
        ),
        [one] => match &one.target {
            Some(target) => format!(
                "no session target: nothing was settled. This MCP server's environment names {} session {} (via {}), saved to {target}; the environment is fixed when the server starts and can name an earlier conversation. If {} is this conversation's id, call commit again with target \"{target}\"",
                one.runtime, one.session_id, one.variable, one.session_id
            ),
            None => format!(
                "no session target: nothing was settled. {}{}",
                super::context::runtime_session_note(&sessions).unwrap_or_default(),
                folder().unwrap_or_default()
            ),
        },
        _ => format!(
            "no session target: nothing was settled. {}; pass `target` as owner/repo@branch{}",
            super::context::runtime_session_note(&sessions).unwrap_or_default(),
            folder().unwrap_or_default()
        ),
    })
}

/// The VIEW tool returns its structured value directly; the CLI envelope is transport.
/// Other tools and failed operations retain their own result contracts.
fn mcp_result(name: &str, stdout: &str) -> String {
    if !matches!(name, "view" | "activity") {
        return stdout.to_owned();
    }
    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return stdout.to_owned();
    };
    if envelope.get("ok").and_then(serde_json::Value::as_bool) == Some(true)
        && envelope
            .pointer("/result/format")
            .and_then(serde_json::Value::as_str)
            == Some("json")
        && let Some(value) = envelope.pointer("/result/value")
    {
        return value.to_string();
    }
    stdout.to_owned()
}

#[cfg(test)]
mod workspace_tool_tests {
    use super::mcp_result;

    #[test]
    fn every_tool_and_input_has_a_telemetry_policy() {
        let response = super::handle(&serde_json::json!({"id":1,"method":"tools/list"})).unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(crate::telemetry::schema::validate_mcp_tools(
            &response["result"]["tools"]
        ));
    }

    #[test]
    fn view_tool_unwraps_the_cli_envelope() {
        let envelope =
            r#"{"schema":"cli-output","ok":true,"result":{"format":"json","value":[{"index":1}]}}"#;
        assert_eq!(mcp_result("view", envelope), r#"[{"index":1}]"#);
    }

    #[test]
    fn non_view_tools_and_failures_are_not_unwrapped() {
        let envelope = r#"{"schema":"cli-output","ok":false,"result":{"format":"empty"}}"#;
        assert_eq!(mcp_result("view", envelope), envelope);
        assert_eq!(mcp_result("status", envelope), envelope);
        assert_eq!(mcp_result("view", "plain output\n"), "plain output\n");
    }

    #[test]
    fn activity_arguments_preserve_literals_and_reject_unknown_filters() {
        let mut args = serde_json::json!({"repo":"alice/work", "author":"--counts", "since":"2026-10-01", "before":"2026-10-02", "session":"--help", "limit":1});
        let command = super::activity_arguments(&args).unwrap();
        assert!(command.iter().any(|s| s == "--author=--counts"));
        assert!(command.iter().any(|s| s == "--session=--help"));
        assert!(command.ends_with(&["--".into(), "alice/work".into()]));
        args["message_time"] = true.into();
        assert!(super::activity_arguments(&args).is_err());
        let envelope = r#"{"ok":true,"result":{"format":"json","value":{"messages":[]}}}"#;
        assert_eq!(mcp_result("activity", envelope), r#"{"messages":[]}"#);
    }

    #[test]
    fn search_batch_arguments_are_literal_and_typed() {
        let arguments = super::search_arguments(&serde_json::json!({
            "queries": ["--counts", "cache"], "repo":"alice/demo", "author":"Bob", "since":"2026-09-01", "page":2,
            "scopes":["tool", "output"], "scope":"public", "limit":5,
        }))
        .unwrap();
        assert_eq!(
            &arguments[..6],
            ["search", "--mcp", "--query", "--counts", "--query", "cache"]
        );
        use clap::Parser;
        let command = super::super::Cli::try_parse_from(
            std::iter::once("agit").chain(arguments.iter().map(String::as_str)),
        )
        .unwrap();
        let Some(super::super::Commands::Search(args)) = command.command else {
            panic!("search command expected")
        };
        assert!(!args.counts);
        assert_eq!(args.queries, ["--counts", "cache"]);
        assert_eq!(args.repo.as_deref(), Some("alice/demo"));
        assert_eq!(args.scope, Some(super::super::search::CorpusScope::Public));
        assert!(super::search_arguments(&serde_json::json!({"limit":-1})).is_err());
        assert!(super::search_arguments(&serde_json::json!({"queries":[false]})).is_err());
        assert!(super::search_arguments(&serde_json::json!({"author_typo":"alice"})).is_err());
    }

    #[test]
    fn local_search_is_explicit_and_preserves_literal_query_arguments() {
        use clap::Parser;
        for local in [false, true] {
            let arguments = super::search_arguments(&serde_json::json!({
                "local": local, "query": "--counts", "repo": "alice/demo",
                "scope": "org", "here": true,
            }))
            .unwrap();
            let command = super::super::Cli::try_parse_from(
                std::iter::once("agit").chain(arguments.iter().map(String::as_str)),
            )
            .unwrap();
            let Some(super::super::Commands::Search(args)) = command.command else {
                panic!("search command expected")
            };
            assert_eq!(args.local, local);
            assert_eq!(args.scope, Some(super::super::search::CorpusScope::Org));
            assert!(args.here);
            assert!(!args.counts);
            assert_eq!(args.queries, ["--counts"]);
            assert_eq!(args.repo.as_deref(), Some("alice/demo"));
        }
        assert!(super::search_arguments(&serde_json::json!({"local":"true"})).is_err());
    }

    /// Tool callers leave an optional argument unset by sending `null` or an empty string; both
    /// count as omitted, while a value that parses as an option is refused. An implementation that type-checks `target` as a present string rejects the
    /// unset forms here.
    #[test]
    fn commit_target_treats_null_and_empty_as_unset() {
        use serde_json::json;
        for unset in [json!({}), json!({"target": null}), json!({"target": ""})] {
            assert_eq!(super::explicit_commit_target(&unset), Ok(None), "{unset}");
        }
        assert_eq!(
            super::explicit_commit_target(&json!({"target": "me/demo@work"})),
            Ok(Some("me/demo@work".into()))
        );
        for invalid in [json!({"target": "--help"}), json!({"target": 1})] {
            assert!(
                super::explicit_commit_target(&invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn tool_failures_are_marked_as_errors() {
        let response = super::handle(&serde_json::json!({"id":1, "method":"tools/call",
            "params":{"name":"search", "arguments":{"limit":-1}}}))
        .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["isError"], true);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("invalid search arguments")
        );
    }

    /// MCP exposes only the **read** side of the workspace tools.
    ///
    /// Binding a directory widens this machine's allowlist, and inviting a member hands access
    /// to a real machine to someone else — both must be clicked by a human in the web
    /// interface. Making them tools an agent can call itself turns "a compromised agent" and "a
    /// person with permission" into the same thing.
    #[test]
    fn no_write_side_workspace_tool_is_exposed() {
        let src = include_str!("mcp.rs");
        for forbidden in [
            "\"project_bind\"",
            "\"workspace_create\"",
            "\"member_add\"",
            "\"terminal_open\"",
            "\"rc_revoke\"",
        ] {
            assert!(
                !src.contains(forbidden),
                "{forbidden} is a write-side operation and must not appear in the MCP tool table"
            );
        }
        assert!(src.contains("\"rc_status\"") && src.contains("\"rc_list\""));
    }
}

#[cfg(test)]
mod here_tests {
    #[test]
    fn here_is_a_typed_flag_on_the_shared_query_dispatcher() {
        for here in [true, false] {
            let args = super::search_arguments(&serde_json::json!({"queries":["first","second"], "here":here, "scope":"org", "author":"Alice"})).unwrap();
            assert_eq!(
                args.iter().filter(|arg| arg.as_str() == "--here").count(),
                usize::from(here)
            );
            assert_eq!(
                args.iter().filter(|arg| arg.as_str() == "--query").count(),
                2
            );
            assert!(args.windows(2).any(|pair| pair == ["--scope", "org"]));
            assert!(args.windows(2).any(|pair| pair == ["--author", "Alice"]));
        }
        for here in [
            serde_json::Value::Null,
            serde_json::json!("true"),
            serde_json::json!(1),
        ] {
            assert!(
                super::search_arguments(&serde_json::json!({"query":"first", "here":here}))
                    .is_err()
            );
        }
    }
}
