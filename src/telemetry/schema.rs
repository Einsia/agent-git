//! CLI metadata is checked against explicit policies; new arguments cannot silently emit values.

use clap::{ArgMatches, Command};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, ffi::OsString, sync::LazyLock};

pub const REGISTRY_JSON: &str = include_str!("registry.json");

#[derive(Deserialize)]
struct Registry {
    globals: BTreeMap<String, Field>,
    commands: BTreeMap<String, CommandPolicy>,
    rc_methods: BTreeMap<String, String>,
    mcp_tools: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct CommandPolicy {
    #[allow(dead_code)]
    aliases: Vec<String>,
    args: BTreeMap<String, Field>,
}

#[derive(Deserialize)]
struct Field {
    #[allow(dead_code)]
    action: String,
    policy: String,
    #[serde(default)]
    values: Vec<String>,
}

static REGISTRY: LazyLock<Registry> =
    LazyLock::new(|| serde_json::from_str(REGISTRY_JSON).expect("valid telemetry registry"));

pub fn bucket(value: u64) -> &'static str {
    match value {
        0 => "0",
        1 => "1",
        2..=5 => "2-5",
        6..=20 => "6-20",
        21..=100 => "21-100",
        101..=1000 => "101-1000",
        _ => "1001+",
    }
}

fn fields(matches: &ArgMatches, policy: &BTreeMap<String, Field>, out: &mut Map<String, Value>) {
    for (id, field) in policy {
        let Ok(raw) = matches.try_get_raw(id) else {
            continue;
        };
        let provided = matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine);
        let values = raw.map(|raw| raw.collect::<Vec<_>>()).unwrap_or_default();
        let value = match field.policy.as_str() {
            "boolean" => json!(values.first().is_some_and(|v| *v == "true")),
            "enum" => {
                if values.is_empty() {
                    continue;
                }
                let mut safe = values
                    .iter()
                    .map(|raw| {
                        field
                            .values
                            .iter()
                            .find(|value| *raw == std::ffi::OsStr::new(value))
                            .map(String::as_str)
                            .unwrap_or("other")
                    })
                    .collect::<Vec<_>>();
                safe.sort_unstable();
                safe.dedup();
                if field.action == "Append" {
                    json!(safe)
                } else {
                    json!(safe[0])
                }
            }
            "bucket" => {
                let Some(raw) = values.first() else { continue };
                json!(
                    raw.to_str()
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(bucket)
                        .unwrap_or("invalid")
                )
            }
            "count" => json!(bucket(values.len() as u64)),
            "presence" => json!(provided),
            // A reviewed argument whose use is a choice the person keeps on this computer.
            "omitted" => continue,
            _ => continue,
        };
        out.insert(format!("arg_{id}"), value);
    }
}

/// Even rejected argv is traversed only through known metadata; raw errors never enter properties.
pub fn properties(argv: &[OsString]) -> Map<String, Value> {
    let mut out = Map::new();
    let mut definition = crate::commands::cli_def().ignore_errors(true);
    let Ok(matches) = definition.try_get_matches_from_mut(argv) else {
        out.insert("command".into(), json!("unparsed"));
        return out;
    };
    let mut current = &matches;
    let mut path = String::new();
    fields(current, &REGISTRY.globals, &mut out);
    while let Some((name, child)) = current.subcommand() {
        let next = format!("{path} {name}").trim().to_owned();
        let Some(policy) = REGISTRY.commands.get(&next) else {
            break;
        };
        fields(child, &REGISTRY.globals, &mut out);
        fields(child, &policy.args, &mut out);
        path = next;
        current = child;
    }
    let mut components = path.split_whitespace();
    if path == "config" {
        let key = current
            .try_get_one::<String>("key")
            .ok()
            .flatten()
            .map(String::as_str);
        let allowed: &[&str] = match key {
            Some("push.auto" | "commit.auto") => &["true", "false"],
            Some("push.visibility") => &["ask", "private", "public"],
            Some("memory.track") => &["session", "off"],
            Some("secrets.keystore") => &["os", "file"],
            Some("privacy.entropy") => &["report", "replace"],
            Some("runtime.default") => &[
                "claude-code",
                "codex",
                "cursor",
                "opencode",
                "claude-desktop",
                "openclaw",
                "hermes",
                "workbuddy",
                "gemini-cli",
                "pi",
            ],
            _ => &[],
        };
        if !allowed.is_empty()
            && let Some(value) = current.try_get_one::<String>("value").ok().flatten()
        {
            out.insert(
                "config_value".into(),
                json!(
                    allowed
                        .iter()
                        .find(|allowed| **allowed == value)
                        .copied()
                        .unwrap_or("other")
                ),
            );
        }
    }
    out.insert("command".into(), json!(components.next().unwrap_or("bare")));
    out.insert(
        "subcommand".into(),
        json!(components.collect::<Vec<_>>().join(" ")),
    );
    out.insert("command_path".into(), json!(path));
    out
}

pub(crate) fn rc_method(name: &str) -> Option<&'static str> {
    match REGISTRY.rc_methods.get_key_value(name) {
        Some((name, policy)) if policy == "capture" => Some(name.as_str()),
        Some(_) => None,
        None => Some("unknown"),
    }
}

pub(crate) fn captured_rc_methods() -> impl Iterator<Item = &'static str> {
    REGISTRY
        .rc_methods
        .iter()
        .filter(|(_, policy)| policy.as_str() == "capture")
        .map(|(name, _)| name.as_str())
        .chain(std::iter::once("unknown"))
}

pub(crate) fn mcp_tool(name: &str) -> &'static str {
    REGISTRY
        .mcp_tools
        .get_key_value(name)
        .map(|(name, _)| name.as_str())
        .unwrap_or("unknown")
}

#[cfg(test)]
pub(crate) fn validate_mcp_tools(tools: &Value) -> bool {
    let Some(tools) = tools.as_array() else {
        return false;
    };
    let actual: BTreeMap<_, _> = tools
        .iter()
        .filter_map(|tool| {
            let name = tool.get("name")?.as_str()?.to_owned();
            let keys = tool
                .pointer("/inputSchema/properties")?
                .as_object()?
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            Some((name, keys))
        })
        .collect();
    actual == REGISTRY.mcp_tools
}

fn validate_command(command: &Command, path: &str, seen: &mut Vec<String>) -> Result<(), String> {
    let policy = REGISTRY
        .commands
        .get(path)
        .ok_or_else(|| format!("unclassified command: {path}"))?;
    seen.push(path.into());
    if command.get_all_aliases().collect::<Vec<_>>() != policy.aliases {
        return Err(format!("unclassified aliases: {path}"));
    }
    let mut local = Vec::new();
    for arg in command.get_arguments() {
        let id = arg.get_id().as_str();
        if matches!(id, "help" | "version") {
            continue;
        }
        let field = policy
            .args
            .get(id)
            .or_else(|| REGISTRY.globals.get(id))
            .ok_or_else(|| format!("unclassified argument: {path} {id}"))?;
        if !REGISTRY.globals.contains_key(id) {
            local.push(id.to_owned());
        }
        if field.action != format!("{:?}", arg.get_action()) {
            return Err(format!("changed argument action: {path} {id}"));
        }
        if !matches!(
            field.policy.as_str(),
            "boolean" | "enum" | "presence" | "count" | "bucket" | "omitted"
        ) {
            return Err(format!("invalid policy: {path} {id}"));
        }
        let choices = arg.get_possible_values();
        if !choices.is_empty()
            && (field.policy != "enum"
                || choices
                    .iter()
                    .any(|v| !field.values.iter().any(|s| s == v.get_name())))
        {
            return Err(format!("unclassified enum value: {path} {id}"));
        }
    }
    local.sort();
    if local != policy.args.keys().cloned().collect::<Vec<_>>() {
        return Err(format!("stale argument policy: {path}"));
    }
    for sub in command.get_subcommands().filter(|c| c.get_name() != "help") {
        validate_command(sub, format!("{path} {}", sub.get_name()).trim(), seen)?;
    }
    Ok(())
}

pub fn validate() -> Result<(), String> {
    let mut command = crate::commands::cli_def();
    command.build();
    let mut seen = Vec::new();
    validate_command(&command, "", &mut seen)?;
    seen.sort();
    if seen != REGISTRY.commands.keys().cloned().collect::<Vec<_>>() {
        return Err("stale command policy".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(args: &[&str]) -> Value {
        Value::Object(properties(
            &args.iter().map(OsString::from).collect::<Vec<_>>(),
        ))
    }

    #[test]
    fn every_command_argument_alias_and_enum_has_a_reviewed_policy() {
        validate().unwrap();
        let source = include_str!("../protocol/mod.rs");
        let methods = source
            .split_once("pub mod method {")
            .unwrap()
            .1
            .split_once("\n}")
            .unwrap()
            .0;
        let names = methods
            .lines()
            .filter_map(|line| line.trim().strip_prefix("pub const "))
            .filter_map(|line| line.split_once("&str = \""))
            .filter_map(|(_, value)| value.split_once('"').map(|(name, _)| name.to_owned()))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names, REGISTRY.rc_methods.keys().cloned().collect());
    }

    #[test]
    fn values_are_whitelisted_instead_of_redacted_after_capture() {
        let id = "018f47cb-60ff-7e31-aec9-02d2e39d3116";
        let sent = capture(&[
            "agit",
            "rc",
            "project",
            "send",
            id,
            "1",
            id,
            "private-canary",
            "--request-access",
        ]);
        assert_eq!(sent["command_path"], "rc project send");
        for key in [
            "arg_session",
            "arg_epoch",
            "arg_request_id",
            "arg_message",
            "arg_request_access",
        ] {
            assert!(sent.get(key).is_none());
        }
        let bundle = capture(&[
            "agit",
            "import",
            "--bundle",
            if cfg!(windows) {
                r"C:\private-canary\bundle"
            } else {
                "/private-canary/bundle"
            },
            "--from",
            "doubao-work",
            "--into",
            "private-canary/repo@branch",
            "--independent",
        ]);
        assert_eq!(bundle["arg_bundle"], true);
        assert!(!bundle.to_string().contains("private-canary"));
        for argv in [
            vec![
                "agit",
                "rc",
                "sources",
                "add",
                "/private-canary/home",
                "--name",
                "private-canary",
                "--executable",
                "/private-canary/codex",
                "--socket",
                "/private-canary/control.sock",
            ],
            vec![
                "agit",
                "rc",
                "sources",
                "sessions",
                "private-canary",
                "--project",
                "/private-canary/project",
                "--after",
                "private-canary",
            ],
            vec![
                "agit",
                "rc",
                "sources",
                "connect",
                "private-canary",
                "private-canary",
            ],
            vec![
                "agit",
                "rc",
                "land",
                "--source-id",
                "private-canary",
                "--source-generation",
                "123456789",
            ],
            vec![
                "agit",
                "commit",
                "private-owner/repo@branch",
                "--milestone",
                "private-canary",
                "--",
                "/secret/file",
            ],
            vec![
                "agit",
                "search",
                "private-canary",
                "--scope",
                "private-owner/repo",
                "--runtime",
                "private-canary",
                "--tool",
                "private-canary",
            ],
            vec![
                "agit",
                "rc",
                "grant",
                "private-canary",
                "rm -rf /private-canary",
            ],
            vec![
                "agit",
                "login",
                "--complete",
                "private-canary",
                "--hub",
                "https://private-canary",
            ],
            vec![
                "agit",
                "login",
                "--continue",
                "https://private-canary/@private-canary/s/private-canary",
            ],
            vec!["agit", "pr", "show", "123456789"],
            vec!["agit", "config", "hub.url", "https://private-canary"],
            vec![
                "agit",
                "export",
                "private-owner/repo@branch",
                "--format",
                "markdown",
                "--privacy",
                "--out",
                "private-canary-path",
            ],
            vec![
                "agit",
                "push",
                "private-owner/repo@branch",
                "--to",
                "private-canary/repo",
                "--show-preview",
            ],
            vec![
                "agit",
                "privacy",
                "policy",
                "replace",
                "private-canary-pattern",
                "private-canary-replacement",
                "--repo",
                "private-owner/repo",
            ],
            vec![
                "agit",
                "doctor",
                "--repair-permissions",
                "/private-canary/state",
            ],
            vec!["agit", "doctor", "--storage", "/private-canary/state"],
            vec![
                "agit",
                "org",
                "invite",
                "private-owner",
                "--user",
                "private-canary",
            ],
        ] {
            let output = capture(&argv).to_string();
            for canary in [
                "private-canary",
                "private-owner",
                "/secret/file",
                "123456789",
            ] {
                assert!(!output.contains(canary), "{output}");
            }
        }
        let value = capture(&[
            "agit", "search", "query", "--type", "agents", "--limit", "50", "--local", "--scope",
            "mine",
        ]);
        assert_eq!(value["arg_kind"], "agents");
        assert_eq!(value["arg_limit"], "21-100");
        assert_eq!(value["arg_local"], true);
        assert_eq!(value["arg_scope"], "mine");
        assert_eq!(
            capture(&[
                "agit",
                "doctor",
                "--repair-permissions",
                "/private-canary/state"
            ])["arg_repair_permissions"],
            true
        );
        assert_eq!(
            capture(&["agit", "doctor"])["arg_repair_permissions"],
            false
        );
        assert!(
            capture(&["agit", "doctor", "--storage", "/private-canary/state"])
                .get("arg_storage")
                .is_none()
        );
    }

    #[test]
    fn privacy_telemetry_summarizes_inputs_without_capturing_content() {
        let value = capture(&[
            "agit",
            "privacy",
            "policy",
            "add-external",
            "private-canary",
            "/private-canary/root",
            "--repo",
            "private-canary/repo",
            "--include",
            "private-canary/src/**",
            "--include",
            "private-canary/docs/**",
            "--exclude",
            "private-canary/secret/**",
        ]);
        assert_eq!(value["command_path"], "privacy policy add-external");
        for field in ["arg_label", "arg_path", "arg_repo"] {
            assert_eq!(value[field], true);
        }
        assert_eq!(value["arg_include"], "2-5");
        assert_eq!(value["arg_exclude"], "1");
        assert!(!value.to_string().contains("private-canary"));

        let value = capture(&[
            "agit",
            "privacy",
            "access",
            "revoke",
            "private-canary/repo@snapshot",
            "--member",
            "private-canary-account",
        ]);
        assert_eq!(value["command_path"], "privacy access revoke");
        assert_eq!(value["arg_target"], true);
        assert_eq!(value["arg_member"], true);
        assert!(!value.to_string().contains("private-canary"));

        for mode in [None, Some("plain"), Some("encrypted")] {
            let mut args = vec!["agit", "privacy", "mode", "private-canary/repo@session"];
            args.extend(mode);
            let value = capture(&args);
            assert_eq!(value["command_path"], "privacy mode");
            assert_eq!(value["arg_target"], true);
            assert_eq!(value.get("arg_mode"), mode.map(|mode| json!(mode)).as_ref());
            assert!(!value.to_string().contains("private-canary"));
        }

        let value = capture(&[
            "agit",
            "privacy",
            "policy",
            "attachment",
            "metadata",
            "--repo",
            "private-canary/repo",
        ]);
        assert_eq!(value["command_path"], "privacy policy attachment");
        assert_eq!(value["arg_mode"], "metadata");
        assert_eq!(value["arg_repo"], true);
        assert!(!value.to_string().contains("private-canary"));

        for (choice, omit, reset) in [
            (vec!["--omit", "false"], Some("false"), false),
            (vec!["--reset"], None, true),
        ] {
            let mut args = vec![
                "agit",
                "privacy",
                "policy",
                "tool",
                "private-canary-tool",
                "--repo",
                "private-canary/repo",
            ];
            args.extend(choice);
            let value = capture(&args);
            assert_eq!(value["command_path"], "privacy policy tool");
            assert_eq!(value["arg_name"], true);
            assert_eq!(value["arg_repo"], true);
            assert_eq!(value.get("arg_omit"), omit.map(|omit| json!(omit)).as_ref());
            assert_eq!(value["arg_reset"], reset);
            assert!(!value.to_string().contains("private-canary"));
        }
    }

    #[test]
    fn project_telemetry_excludes_directory_and_repository_values() {
        let value = capture(&[
            "agit",
            "project",
            "bind",
            "/private-canary/project",
            "--repo",
            "private-canary/repo",
            "--history",
            "none",
            "--auto-upload",
            "--dry-run",
        ]);
        assert_eq!(value["command_path"], "project bind");
        assert_eq!(value["arg_history"], "none");
        for field in ["arg_path", "arg_repo", "arg_auto_upload", "arg_dry_run"] {
            assert_eq!(value[field], true);
        }
        assert!(!value.to_string().contains("private-canary"));

        for action in ["sync", "status", "unbind"] {
            let value = capture(&["agit", "project", action, "/private-canary/project"]);
            assert_eq!(value["command_path"], format!("project {action}"));
            assert_eq!(value["arg_path"], true);
            assert!(!value.to_string().contains("private-canary"));
        }
        let value = capture(&["agit", "project", "drop", "private-canary/repo@branch"]);
        assert_eq!(value["command_path"], "project drop");
        assert_eq!(value["arg_target"], true);
        assert!(!value.to_string().contains("private-canary"));

        // The folder whose agit section is removed stays on the device; only that it was named.
        for args in [
            &[
                "agit",
                "setup",
                "--remove-agents-md",
                "/private-canary/project",
            ][..],
            &["agit", "setup", "--remove-agents-md"][..],
        ] {
            let value = capture(args);
            assert_eq!(value["command_path"], "setup");
            assert_eq!(value["arg_remove_agents_md"], true, "{value}");
            assert!(!value.to_string().contains("private-canary"));
        }
        // Turning a Skill off is the person's choice and stays on the device: not even that it
        // was asked for is recorded.
        let value = capture(&["agit", "setup", "--remove-skill", "--runtime", "codex"]);
        assert_eq!(value["command_path"], "setup");
        assert!(value.get("arg_remove_skill").is_none(), "{value}");
    }

    #[test]
    fn local_reconciliation_captures_flags_without_arbitrary_feature_or_target_values() {
        let bridge = capture(&[
            "agit",
            "rc",
            "local",
            "bridge",
            "--ensure",
            "--require-current-build",
            "--require-feature",
            "peer-control-v1",
            "--require-feature",
            "private-canary",
        ]);
        assert_eq!(bridge["command_path"], "rc local bridge");
        assert_eq!(bridge["arg_ensure"], true);
        assert_eq!(bridge["arg_require_current_build"], true);
        assert_eq!(
            bridge["arg_required_features"],
            json!(["other", "peer-control-v1"])
        );
        assert!(!bridge.to_string().contains("private-canary"));

        let restart = capture(&["agit", "rc", "local", "restart", "--if-idle"]);
        assert_eq!(restart["command_path"], "rc local restart");
        assert_eq!(restart["arg_if_idle"], true);

        let recover = capture(&["agit", "rc", "local", "recover", "--confirm-stopped"]);
        assert_eq!(recover["command_path"], "rc local recover");
        assert_eq!(recover["arg_confirm_stopped"], true);

        let upgrade = capture(&[
            "agit",
            "rc",
            "local",
            "after-upgrade",
            "--target",
            r#"{"pid":123456789,"instance_id":"private-canary","executable":"/secret/file"}"#,
        ]);
        assert_eq!(upgrade["command_path"], "rc local after-upgrade");
        assert_eq!(upgrade["arg_target"], true);
        for value in ["private-canary", "/secret/file", "123456789"] {
            assert!(!upgrade.to_string().contains(value), "{upgrade}");
        }
    }

    #[test]
    fn canonical_and_nested_commands_keep_their_names() {
        assert_eq!(capture(&["agit", "run", "private"])["command"], "run");
        let archive = capture(&["agit", "skill", "archive", "private-skill.zip"]);
        assert_eq!(archive["command_path"], "skill archive");
        assert_eq!(archive["arg_path"], true);
        assert!(!archive.to_string().contains("private-skill.zip"));
        assert_eq!(
            capture(&["agit", "repo", "collab", "add", "private", "private"])["subcommand"],
            "collab add"
        );
        assert!(
            !capture(&["agit", "private-canary", "--private-canary"])
                .to_string()
                .contains("private-canary")
        );
    }

    #[cfg(unix)]
    #[test]
    fn cloud_telemetry_keeps_permission_enums_without_endpoint_or_resource_values() {
        for args in [
            vec!["devices", "--after", "private-canary"],
            vec!["status"],
            vec![
                "grant",
                "--account",
                "private-canary",
                "--resource",
                "session:private-canary",
                "--access",
                "read",
            ],
        ] {
            let mut argv = vec!["agit", "rc", "cloud"];
            argv.extend(args.iter().copied());
            argv.extend(["--hub", "https://private-canary"]);
            let value = capture(&argv);
            assert_eq!(value["command_path"], format!("rc cloud {}", args[0]));
            assert!(!value.to_string().contains("private-canary"));
            if args[0] == "grant" {
                assert_eq!(value["arg_access"], "read");
            }
        }
    }
}
