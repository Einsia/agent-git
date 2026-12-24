//! Which native records a published session carries.
//!
//! Publication carries the conversation only: the words the person typed or pasted, the agent's
//! replies and reasoning, and tool calls with their results. Everything a runtime records about
//! itself or puts into the model's context on its own is left out, whatever its type is called,
//! and so is any record this module does not know. A record is judged by where it came from, not
//! by the role it is filed under: a runtime that writes context in the user's role marks it, and
//! where no runtime marker tells the person's words apart, that runtime's user messages are left
//! out until one does.
//!
//! [`Classifier::published`] is the one definition: the record as it is published, or `None`. A
//! kept record can lose the blocks the runtime injected into it. [`Classifier::class`] is derived
//! from it, so the CLI that omits a record and the Hub that refuses or hides it apply the same
//! rule. A session's records are judged in their LOG order, by one classifier: an OpenCode part
//! takes its role from the message header before it. [`record_kind`] reads what a record
//! contributes to that judgement once, and [`Classifier::class_of`] folds the kinds in order;
//! [`Classifier::class`] is that fold over one record.
//!
//! Local history and resume keep the complete native transcript; only publication applies this.

use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// What a native record is, for publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordClass {
    /// The conversation itself, published as it is.
    Conversation,
    /// Context or bookkeeping the runtime recorded or injected; never published.
    RuntimeContext,
    /// A copy of what was sent to the model; never published.
    RequestSnapshot,
}

impl RecordClass {
    /// The name a refusal or a report shows.
    pub fn label(self) -> &'static str {
        match self {
            RecordClass::Conversation => "conversation record",
            RecordClass::RuntimeContext => "runtime context record",
            RecordClass::RequestSnapshot => "request snapshot",
        }
    }
}

/// The registered runtimes this module knows. A source not listed here publishes nothing.
pub const RUNTIMES: &[&str] = &[
    "claude-code",
    "claude-desktop",
    "codex",
    "cursor",
    "opencode",
    "hermes",
    "openclaw",
    "workbuddy",
    "trae",
    "trae-cn",
    "gemini-cli",
    "antigravity-cli",
    "antigravity-ide",
    "pi",
    "doubao-work",
];

/// The runtimes whose user messages are published with only the request inside their
/// `<user_query>` wrapper; a user message without one is left out.
pub const USER_QUERY_ONLY: &[&str] = &["cursor", "workbuddy"];

/// Judges one session's records in their LOG order.
#[derive(Debug, Default)]
pub struct Classifier {
    /// OpenCode message ids and their roles, from the message headers seen so far.
    opencode_roles: HashMap<String, String>,
    /// The same for the ordered judgement of kinds: each message id's hash, and its role.
    message_roles: HashMap<u64, Host>,
    /// Whether the Hermes session header seen last says the owner's own console.
    hermes_local: bool,
}

/// The role of the OpenCode message a part belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Host {
    Assistant,
    User,
    /// Any other role, or a message whose header was not seen.
    Other,
}

impl Host {
    fn of(role: Option<&str>) -> Self {
        match role {
            Some("assistant") => Host::Assistant,
            Some("user") => Host::User,
            _ => Host::Other,
        }
    }
}

/// What one record contributes to the ordered judgement of a session, read from the record
/// alone. It holds no text and no id, only hashes of ids, flags and classes, so a reader can keep
/// one per record and judge a session's LOG again without reading its records again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordKind(Kind);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A class that does not depend on the records around it.
    Fixed(RecordClass),
    /// An OpenCode message header: its id's hash, its role, and its own class.
    OpencodeHeader {
        message: Option<u64>,
        host: Host,
        class: RecordClass,
    },
    /// A Hermes session header: whether the session is the owner's own console.
    HermesSession { local: bool, class: RecordClass },
    /// A Hermes row: its class in a session from the owner's own console, and in any other.
    HermesRow {
        local: RecordClass,
        otherwise: RecordClass,
    },
    /// An OpenCode part: its message id's hash, and its class under an assistant message, under
    /// a user message and under any other.
    OpencodePart {
        message: Option<u64>,
        under_assistant: RecordClass,
        under_user: RecordClass,
        otherwise: RecordClass,
    },
}

/// The kind of `content`, a native record of runtime `source`.
pub fn record_kind(source: &str, content: &Value) -> RecordKind {
    let fixed = |source: &str| {
        RecordKind(Kind::Fixed(class_from(
            Classifier::default().published(source, content),
            content,
        )))
    };
    if source == "hermes"
        && let Some(record) = content
            .as_object()
            .filter(|record| !is_agit_marker(record) && recovered_evidence(record).is_none())
    {
        return RecordKind(match hermes_local_session(record) {
            Some(local) => Kind::HermesSession {
                local,
                class: class_from(None, content),
            },
            None => Kind::HermesRow {
                local: class_from(hermes(record, true), content),
                otherwise: class_from(hermes(record, false), content),
            },
        });
    }
    let Some(record) = content
        .as_object()
        .filter(|record| source == "opencode" && !is_agit_marker(record))
        .filter(|record| recovered_evidence(record).is_none())
    else {
        return fixed(source);
    };
    let message = |key: &str| record.get(key).and_then(Value::as_str).map(id_hash);
    match record.get("kind").and_then(Value::as_str) {
        Some("message") => match record["data"]["role"].as_str() {
            Some(role) => RecordKind(Kind::OpencodeHeader {
                message: message("id"),
                host: Host::of(Some(role)),
                class: class_from(opencode_header(record), content),
            }),
            None => fixed(source),
        },
        Some("part") => RecordKind(Kind::OpencodePart {
            message: message("message_id"),
            under_assistant: class_from(opencode_part(record, Host::Assistant), content),
            under_user: class_from(opencode_part(record, Host::User), content),
            otherwise: class_from(opencode_part(record, Host::Other), content),
        }),
        _ => fixed(source),
    }
}

/// A 64-bit hash of an id: the first 8 bytes of its SHA-256.
fn id_hash(id: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(id.as_bytes());
    u64::from_be_bytes(
        digest[..8]
            .try_into()
            .expect("a SHA-256 digest has 8 bytes"),
    )
}

/// The class of a record that publication keeps as `published`.
fn class_from(published: Option<Value>, content: &Value) -> RecordClass {
    match published {
        Some(kept) if kept == *content => RecordClass::Conversation,
        _ if is_request_snapshot(content) => RecordClass::RequestSnapshot,
        _ => RecordClass::RuntimeContext,
    }
}

impl Classifier {
    /// How `content`, the next native record of runtime `source`, is classified. Only a record
    /// that [`Classifier::published`] keeps unchanged is [`RecordClass::Conversation`]; a record
    /// that would lose injected blocks is not, so the Hub refuses what the CLI would have trimmed.
    pub fn class(&mut self, source: &str, content: &Value) -> RecordClass {
        self.class_of(record_kind(source, content))
    }

    /// [`Classifier::class`] of the next record, from its [`RecordKind`].
    pub fn class_of(&mut self, kind: RecordKind) -> RecordClass {
        match kind.0 {
            Kind::Fixed(class) => class,
            Kind::HermesSession { local, class } => {
                self.hermes_local = local;
                class
            }
            Kind::HermesRow { local, otherwise } => {
                if self.hermes_local {
                    local
                } else {
                    otherwise
                }
            }
            Kind::OpencodeHeader {
                message,
                host,
                class,
            } => {
                if let Some(message) = message {
                    self.message_roles.insert(message, host);
                }
                class
            }
            Kind::OpencodePart {
                message,
                under_assistant,
                under_user,
                otherwise,
            } => match message
                .and_then(|message| self.message_roles.get(&message))
                .copied()
                .unwrap_or(Host::Other)
            {
                Host::Assistant => under_assistant,
                Host::User => under_user,
                Host::Other => otherwise,
            },
        }
    }

    /// The next record as it is published, or `None` when it is left out.
    pub fn published(&mut self, source: &str, content: &Value) -> Option<Value> {
        let record = content.as_object()?;
        if is_agit_marker(record) {
            return Some(content.clone());
        }
        if let Some(quote) = recovered_evidence(record) {
            return quote.then(|| content.clone());
        }
        match source {
            "claude-code" | "claude-desktop" => claude(content, record),
            "cursor" => cursor(record),
            "codex" => codex(record),
            "opencode" => self.opencode(record),
            "hermes" => {
                if let Some(local) = hermes_local_session(record) {
                    self.hermes_local = local;
                    return None;
                }
                hermes(record, self.hermes_local)
            }
            "openclaw" => openclaw(record),
            "trae" | "trae-cn" => crate::adapter::trae::published(content),
            "workbuddy" => workbuddy(record),
            "gemini-cli" => gemini(record),
            "antigravity-cli" | "antigravity-ide" => agy(content),
            "pi" => pi(record),
            "doubao-work" => crate::adapter::doubao_work::published_record(content),
            _ => None,
        }
    }
}

/// [`Classifier::class`] for a record judged on its own, outside its session's order.
pub fn record_class(source: &str, content: &Value) -> RecordClass {
    Classifier::default().class(source, content)
}

/// [`Classifier::published`] for a record judged on its own, outside its session's order.
pub fn published(source: &str, content: &Value) -> Option<Value> {
    Classifier::default().published(source, content)
}

/// A LOG's records in order, each as it is published or `None`, given as its runtime, the source
/// session it came from and its content. Claude-shaped records chain by `parentUuid`; a kept
/// record whose parent is left out is linked to its nearest kept ancestor, so the published
/// conversation still reads as one chain.
pub fn published_sequence<'a>(
    records: impl IntoIterator<Item = (&'a str, &'a str, &'a Value)>,
) -> Vec<Option<Value>> {
    let mut sequence = PublishedSequence::default();
    records
        .into_iter()
        .map(|(source, session, content)| sequence.next(source, session, content))
        .collect()
}

/// [`published_sequence`] one record at a time. A record's result depends only on the records
/// before it, through the classifier's maps and the left-out records' nearest kept ancestors, so
/// a sequence fed a LOG's records and then the records appended to it gives each record what
/// one pass over the longer LOG gives it.
#[derive(Debug, Default)]
pub struct PublishedSequence {
    classifier: Classifier,
    /// Each left-out record's uuid, and the parent its kept children are linked to instead.
    dropped: HashMap<String, Value>,
    /// Each source session's Gemini CLI conversation as a copy of what is published replays it,
    /// with the messages publication left out still in their places, and the ids of the messages
    /// it published. A LOG interleaves the records of its source sessions, and a rewind in one
    /// names a message of its own conversation; judged against another's order, it drops that
    /// other session's messages from its own.
    gemini: HashMap<String, GeminiOrder>,
}

#[derive(Default)]
struct GeminiOrder {
    replay: crate::adapter::gemini_cli::Replay,
    published: HashSet<String>,
}

impl std::fmt::Debug for GeminiOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiOrder")
            .field("published", &self.published.len())
            .finish_non_exhaustive()
    }
}

impl GeminiOrder {
    /// A Gemini CLI record as published, given `kept`, what its rule publishes on its own. A rewind
    /// to a message publication left out names the first published message from it on instead,
    /// so a copy drops what Gemini drops: a copy holds no such id, and Gemini empties a
    /// conversation that does not hold the message it rewinds to. A rewind that drops only
    /// messages never published is left out.
    fn next(&mut self, content: &Value, kept: Option<Value>) -> Option<Value> {
        if let (Some(target), Some(kept)) =
            (content.get("$rewindTo").and_then(Value::as_str), &kept)
        {
            let published = match self
                .replay
                .first_from(target, |id| self.published.contains(id))
            {
                Some(Some(first)) => Some(serde_json::json!({"$rewindTo": first})),
                Some(None) => None,
                None => Some(kept.clone()),
            };
            // The rewind as written drops the left-out messages too; among the published ones it
            // drops what the published rewind drops.
            self.replay.apply(content);
            return published;
        }
        if content.get("$patch").is_some() {
            // Replayed as published: a copy never sees what publication left out of a patch.
            if let Some(kept) = &kept {
                self.replay.apply(kept);
            }
        } else if let Some(id) = content.get("id").and_then(Value::as_str) {
            self.replay.apply(content);
            if kept.is_some() {
                self.published.insert(id.to_owned());
            }
        }
        kept
    }
}

impl PublishedSequence {
    /// The next record, of the source session `session`, as it is published, or `None` when it is
    /// left out.
    pub fn next(&mut self, source: &str, session: &str, content: &Value) -> Option<Value> {
        let kept = self.classifier.published(source, content);
        if source == "gemini-cli" {
            return self
                .gemini
                .entry(session.to_owned())
                .or_default()
                .next(content, kept);
        }
        let ancestor = |field: &str, dropped: &HashMap<String, Value>| {
            content
                .get(field)
                .and_then(Value::as_str)
                .and_then(|parent| dropped.get(parent))
                .cloned()
        };
        // Pi's entries form a tree by `id` and `parentId`, the way Claude's chain by `uuid` and
        // `parentUuid`.
        let (own, links): (&str, &[&str]) = if source == "pi" {
            ("id", &["parentId"])
        } else {
            ("uuid", &["parentUuid", "logicalParentUuid"])
        };
        match kept {
            None => {
                if let Some(uuid) = content.get(own).and_then(Value::as_str) {
                    let parent = ancestor(links[0], &self.dropped)
                        .or_else(|| content.get(links[0]).cloned())
                        .unwrap_or(Value::Null);
                    self.dropped.insert(uuid.to_owned(), parent);
                }
                None
            }
            Some(mut kept) => {
                for &field in links {
                    if let Some(parent) = ancestor(field, &self.dropped) {
                        kept[field] = parent;
                    }
                }
                Some(kept)
            }
        }
    }
}

/// For a quote of an earlier record that resume made from an encrypted session's original, whether
/// it may be published: only when the record it quotes is a conversation record published as it
/// is, judged under the runtime the quote names. A quote whose record cannot be read is not.
/// `None` when `record` is no such quote.
fn recovered_evidence(record: &Map<String, Value>) -> Option<bool> {
    use crate::domain::transcript::recovery::{EVIDENCE_FIELD, EVIDENCE_PREFIX, GENERATED_ORIGIN};
    let content = record.get("message").map(|message| &message["content"]);
    let text = content.and_then(|content| {
        content.as_str().or_else(|| {
            content
                .as_array()
                .filter(|blocks| blocks.len() == 1)
                .and_then(|blocks| blocks[0]["text"].as_str())
        })
    });
    let quoted = text.and_then(|text| text.strip_prefix(EVIDENCE_PREFIX));
    if record.get("agit").and_then(Value::as_str) != Some(GENERATED_ORIGIN)
        && !record.contains_key(EVIDENCE_FIELD)
        && quoted.is_none()
    {
        return None;
    }
    let quote: Option<Value> = quoted.and_then(|quoted| serde_json::from_str(quoted).ok());
    Some(quote.is_some_and(|quote| {
        quote["runtime"].as_str().is_some_and(|runtime| {
            quote.get("record").is_some_and(|original| {
                record_class(runtime, original) == RecordClass::Conversation
            })
        })
    }))
}

fn is_request_snapshot(content: &Value) -> bool {
    content["type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with("api-request") || kind == "prompt_snapshot")
}

/// agit's own merge, cherry-pick and revert markers, with or without the source they name, and its
/// merge summary. They carry no runtime context; a merge summary's text goes through the detector
/// like any other.
fn is_agit_marker(record: &Map<String, Value>) -> bool {
    let kind = record.get("type").and_then(Value::as_str);
    if kind == Some("system") {
        // Older markers may name no source; they carry no other field either.
        let sourced = record.len() == 3 && record.get("source").is_some_and(Value::is_string);
        return (sourced || record.len() == 2)
            && matches!(
                record.get("subtype").and_then(Value::as_str),
                Some(
                    "agit:__merge_start__"
                        | "agit:__merge_end__"
                        | "agit:__cherry_pick_start__"
                        | "agit:__cherry_pick_end__"
                        | "agit:__revert__"
                )
            );
    }
    kind == Some("user")
        && record.len() == 3
        && record.get("agit").and_then(Value::as_str) == Some("merge_summary")
        && record.get("message").is_some_and(|message| {
            message
                .as_object()
                .is_some_and(|message| message.len() == 2)
                && message["role"] == "user"
                && message["content"].is_string()
        })
}

// ---- Claude Code (and Claude Desktop's Code tab, which writes the same records) -----------

/// Claude Code: `user` and `assistant` records only. A user record the runtime generated
/// (`isMeta`, a system prompt source) is left out; a kept one loses its injected blocks.
fn claude(content: &Value, record: &Map<String, Value>) -> Option<Value> {
    let runtime_generated = record.get("isMeta") == Some(&Value::Bool(true))
        || crate::adapter::claude_code::has_system_prompt_source(content);
    match record.get("type").and_then(Value::as_str)? {
        "assistant" if !runtime_generated => Some(content.clone()),
        "user" if !runtime_generated => {
            let content = record.get("message")?.get("content")?;
            let kept = typed_content(content)?;
            let mut record = record.clone();
            record["message"]["content"] = kept;
            Some(Value::Object(record))
        }
        "queue-operation" => absorbed_follow_up(record),
        _ => None,
    }
}

/// Words the person typed while a tool ran, which Claude Code absorbs into the turn: no user
/// record repeats them. Only that removal of a queued prompt is kept, with its text through
/// [`typed_text`], since the runtime's own notices pass through the same queue; enqueued copies,
/// other removals, other modes and records with fields nobody knows are left out.
fn absorbed_follow_up(record: &Map<String, Value>) -> Option<Value> {
    // Claude Code names the queued command and its delivery by opaque ids. They are known
    // fields, so a removal that carries them is still the person's words, but they say nothing
    // a reader needs and are not published.
    const FIELDS: &[&str] = &[
        "type",
        "operation",
        "reason",
        "content",
        "mode",
        "timestamp",
        "sessionId",
        "uuid",
        "parentUuid",
        "commandUuid",
        "deliveryId",
    ];
    // A queued shell command or notification says so in its mode; a field nobody knows could
    // carry anything.
    if record.get("operation").and_then(Value::as_str) != Some("remove")
        || record.get("reason").and_then(Value::as_str) != Some("absorbed_mid_turn")
        || record
            .get("mode")
            .is_some_and(|mode| mode.as_str() != Some("prompt"))
        || record.keys().any(|key| !FIELDS.contains(&key.as_str()))
    {
        return None;
    }
    let words = typed_text(record.get("content")?.as_str()?)?;
    let mut kept = Map::new();
    for key in [
        "type",
        "operation",
        "reason",
        "mode",
        "timestamp",
        "sessionId",
        "uuid",
        "parentUuid",
    ] {
        if let Some(value) = record.get(key) {
            kept.insert(key.into(), value.clone());
        }
    }
    kept.insert("content".into(), Value::String(words));
    Some(Value::Object(kept))
}

/// The parts of a Claude-shaped user `content` the person typed or pasted, and tool results.
fn typed_content(content: &Value) -> Option<Value> {
    if let Some(text) = content.as_str() {
        return typed_text(text).map(Value::String);
    }
    let mut kept = Vec::new();
    for block in content.as_array()? {
        match block["type"].as_str() {
            Some("tool_result") => kept.push(tool_result(block)),
            Some("image") => kept.push(block.clone()),
            Some("text") => {
                if let Some(text) = block["text"].as_str().and_then(typed_text) {
                    let mut block = block.clone();
                    block["text"] = Value::String(text);
                    kept.push(block);
                }
            }
            _ => {}
        }
    }
    (!kept.is_empty()).then_some(Value::Array(kept))
}

/// A tool result without the elements the runtime appended to it. The output itself stays,
/// empty when nothing else was there, so the call keeps its result. Of a result made of parts,
/// text parts (`text`, and Codex's `input_text` and `output_text`) and images stay; any other
/// part, such as one nesting further parts or an `input_image` that can name a local file, is
/// left out.
fn tool_result(block: &Value) -> Value {
    let mut block = block.clone();
    if let Some(content) = block.get_mut("content") {
        *content = tool_output(content, true);
    }
    block
}

/// Tool output follows one rule for Claude and Codex: its text, and the text parts of an array,
/// without injected elements; only Claude-shaped results retain images. Any other output, a
/// structured result or a scalar, is kept as it is; protection masks its credential fields and
/// keeps its references.
fn tool_output(output: &Value, keep_images: bool) -> Value {
    match output {
        Value::String(text) => Value::String(without_injected(text)),
        Value::Array(parts) => {
            let parts = parts
                .iter()
                .filter_map(|part| match part["text"].as_str() {
                    Some(text)
                        if matches!(
                            part["type"].as_str(),
                            Some("text" | "input_text" | "output_text")
                        ) =>
                    {
                        let text = without_injected(text);
                        (!text.trim().is_empty()).then(|| {
                            let mut part = part.clone();
                            part["text"] = Value::String(text);
                            part
                        })
                    }
                    _ if keep_images && part["type"] == "image" => Some(part.clone()),
                    _ => None,
                })
                .collect();
            Value::Array(parts)
        }
        other => other.clone(),
    }
}

/// Tags a runtime wraps around context it supplies on its own. A block runs to its closing tag,
/// or to the end of the text when it has none.
const INJECTED_ELEMENTS: &[&str] = &[
    "system-reminder",
    "in-app-browser-context",
    "user_instructions",
    "environment_context",
    "user-prompt-submit-hook",
    "session-start-hook",
];

/// Openings of a text the runtime wrote in the user's role: a command's output, a hook's, a
/// notification, an interruption notice.
const INJECTED_OPENINGS: &[&str] = &[
    "<task-notification>",
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<local-command-caveat>",
    "<user-prompt-submit-hook>",
    "<session-start-hook>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
    "<bash-notification>",
    "<teammate-message",
    "[Your previous response had no visible output",
    "[Request interrupted by user",
    "A session-scoped Stop hook is now active",
    "Caveat: The messages below were generated by the user while ",
    "Your tool call was malformed and could not be parsed",
    "Unknown slash command:",
];

/// `text` without the elements a runtime injected into it, or `None` when nothing the person
/// wrote remains. The same rule decides what the Hub shows as typed text.
pub fn typed_text(text: &str) -> Option<String> {
    let kept = without_injected(text);
    let trimmed = kept.trim();
    if trimmed.is_empty()
        || INJECTED_OPENINGS
            .iter()
            .any(|open| trimmed.starts_with(open))
    {
        return None;
    }
    Some(if kept.len() == text.len() {
        text.to_owned()
    } else {
        trimmed.to_owned()
    })
}

/// `text` without the injected elements in it, unchanged when none opens in it.
///
/// Each element runs from its opening tag to its first closing tag. The text is unambiguous when
/// no element's body holds a tag of any runtime element and what is left holds none either: then
/// everything outside the elements is kept, whether the runtime put them before the words, after
/// them or on both sides. Otherwise (a body quotes a tag, a stray tag is left, or an element is
/// never closed) only the text before the first element is kept, which is nothing when the text
/// opens with one.
///
/// Accepted residual: injected text that quotes a closing tag and then an opening tag of its
/// element (`<r>X </r> Y <r> Z </r>`, with `Y` injected) reads exactly as a reminder on each side
/// of the person's words, so `Y` is kept. No observed runtime shape quotes those tags.
fn without_injected(text: &str) -> String {
    let first = |text: &str| {
        INJECTED_ELEMENTS
            .iter()
            .filter_map(|tag| opening(text, tag).map(|at| (at, *tag)))
            .min_by_key(|(at, _)| *at)
    };
    let Some((first_at, _)) = first(text) else {
        return text.to_owned();
    };
    let mut rest = text;
    let mut kept = String::new();
    let mut ambiguous = false;
    while let Some((at, tag)) = first(rest) {
        kept.push_str(&rest[..at]);
        let element = &rest[at..];
        let close = format!("</{tag}>");
        let body = element
            .find('>')
            .and_then(|open_end| Some((open_end + 1, element.find(&close)?)))
            .filter(|(body_start, close_at)| body_start <= close_at);
        let Some((body_start, close_at)) = body else {
            ambiguous = true;
            break;
        };
        if holds_element_tag(&element[body_start..close_at]) {
            ambiguous = true;
            break;
        }
        rest = &element[close_at + close.len()..];
    }
    if !ambiguous {
        kept.push_str(rest);
        ambiguous = holds_element_tag(&kept);
    }
    if ambiguous {
        return text[..first_at].trim().to_owned();
    }
    kept.trim().to_owned()
}

/// Whether `text` holds an opening or closing tag of any runtime element.
fn holds_element_tag(text: &str) -> bool {
    INJECTED_ELEMENTS
        .iter()
        .any(|tag| opening(text, tag).is_some() || text.contains(&format!("</{tag}>")))
}

/// Where the first `<tag` element of `text` opens: one followed by `>`, whitespace or the end, so
/// a longer name that only begins the same way does not count.
fn opening(text: &str, tag: &str) -> Option<usize> {
    let open = format!("<{tag}");
    text.match_indices(&open).map(|(at, _)| at).find(|at| {
        text[at + open.len()..]
            .chars()
            .next()
            .is_none_or(|next| next == '>' || next.is_whitespace())
    })
}

// ---- Cursor and WorkBuddy -----------------------------------------------------------------

/// A Cursor or WorkBuddy user `content` with its tool results and the request inside its one
/// `<user_query>` block, or `None`. Text in any other shape (no block, two, or nested or
/// unbalanced tags) withholds the whole record. These runtimes put the context they supply
/// (`<user_info>`, rules, timestamps) around that block in the same message, so everything
/// outside it is left out. `text_blocks` are the block types the runtime's adapter reads as text:
/// a block of a type left off it is neither counted nor kept, so a request in it is never shown.
fn user_query_content(content: &Value, text_blocks: &[&str]) -> Option<Value> {
    const OPEN: &str = "<user_query>";
    const CLOSE: &str = "</user_query>";
    let texts: Vec<&str> = match content {
        Value::String(text) => vec![text.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| {
                block["type"]
                    .as_str()
                    .is_some_and(|kind| text_blocks.contains(&kind))
            })
            .filter_map(|block| block["text"].as_str())
            .filter(|text| !text.trim().is_empty())
            .collect(),
        _ => return None,
    };
    let request = if texts.is_empty() {
        None
    } else {
        let count = |tag: &str| {
            texts
                .iter()
                .map(|text| text.matches(tag).count())
                .sum::<usize>()
        };
        if count("<user_query") != 1 || count("</user_query") != 1 {
            return None;
        }
        let text = texts.iter().find(|text| text.contains(OPEN))?;
        let start = text.find(OPEN)? + OPEN.len();
        let end = text.find(CLOSE).filter(|end| *end >= start)?;
        let request = typed_text(&text[start..end])?;
        // The runtime's own wake-up notices use the same wrapper.
        if crate::adapter::cursor::is_synthetic_user_text(&request) {
            return None;
        }
        Some(format!("{OPEN}\n{}\n{CLOSE}", request.trim()))
    };
    let Value::Array(blocks) = content else {
        return request.map(Value::String);
    };
    let mut kept = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("tool_result") => kept.push(tool_result(block)),
            Some(kind)
                if text_blocks.contains(&kind)
                    && block["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(OPEN)) =>
            {
                let mut block = block.clone();
                block["text"] = Value::String(request.clone()?);
                kept.push(block);
            }
            _ => {}
        }
    }
    (!kept.is_empty()).then_some(Value::Array(kept))
}

/// Cursor: assistant records, and user records with their request only.
fn cursor(record: &Map<String, Value>) -> Option<Value> {
    let role = match record.get("type").and_then(Value::as_str) {
        None => record.get("role").and_then(Value::as_str),
        Some("assistant") => Some("assistant"),
        Some(_) => None,
    };
    if record.get("isMeta") == Some(&Value::Bool(true)) {
        return None;
    }
    match role? {
        "assistant" => Some(Value::Object(record.clone())),
        "user" => {
            let kept = user_query_content(
                record.get("message")?.get("content")?,
                crate::adapter::cursor::TEXT_BLOCKS,
            )?;
            let mut record = Value::Object(record.clone());
            record["message"]["content"] = kept;
            Some(record)
        }
        _ => None,
    }
}

// ---- Codex ----------------------------------------------------------------------------------

/// Codex: assistant messages, reasoning, tool calls and their output, and the conversation's own
/// events. A local shell call goes out without the environment it was given and the account it
/// ran as. Developer and system messages, `session_meta` (base instructions), `turn_context`,
/// `world_state` and usage records are left out. A user-role message is kept only when its
/// provenance marks it as the person's input: Codex files AGENTS.md and the environment context
/// in the user's role too.
fn codex(record: &Map<String, Value>) -> Option<Value> {
    let payload = record.get("payload")?.as_object()?;
    let kind = payload.get("type").and_then(Value::as_str);
    let kept = match record.get("type").and_then(Value::as_str)? {
        "response_item" => match kind? {
            "message" => match payload.get("role").and_then(Value::as_str)? {
                "assistant" => true,
                "user" => return codex_user_message(record, payload),
                _ => false,
            },
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => {
                let mut record = Value::Object(record.clone());
                record["payload"]["output"] = tool_output(payload.get("output")?, false);
                return Some(record);
            }
            "local_shell_call" => {
                // The call is the command, where it ran and how long it may take; the environment
                // it was given and the account it ran as can hold values of the person's own.
                let mut record = Value::Object(record.clone());
                if let Some(action) = record["payload"]["action"].as_object_mut() {
                    action.remove("env");
                    action.remove("user");
                }
                return Some(record);
            }
            "reasoning" | "function_call" | "custom_tool_call" => true,
            _ => false,
        },
        "event_msg" if kind == Some("user_message") => {
            // The person's submission, unless an older Codex filed its instructions or the
            // environment under this event with another kind.
            if payload
                .get("kind")
                .is_some_and(|kind| kind.as_str() != Some("plain"))
            {
                return None;
            }
            let message = typed_text(payload.get("message")?.as_str()?)?;
            let mut record = Value::Object(record.clone());
            record["payload"]["message"] = Value::String(message);
            return Some(record);
        }
        "event_msg" if kind == Some("token_count") => return codex_usage(record, payload),
        "turn_context" => return codex_model(record, payload),
        "event_msg" => matches!(
            kind?,
            "agent_message"
                | "agent_reasoning"
                | "task_complete"
                | "turn_aborted"
                | "patch_apply_end"
        ),
        "compacted" => {
            // The summary only: `replacement_history` replays the injected context.
            let message = payload
                .get("message")
                .filter(|message| message.is_string())?;
            let mut summary = record.clone();
            summary.insert("payload".into(), serde_json::json!({ "message": message }));
            return Some(Value::Object(summary));
        }
        _ => false,
    };
    kept.then(|| Value::Object(record.clone()))
}

/// A turn's token counts as numbers only. The account's rate limits, and anything else the event
/// carries, are left out; an event with no counts publishes nothing.
fn codex_usage(record: &Map<String, Value>, payload: &Map<String, Value>) -> Option<Value> {
    const COUNTS: &[&str] = &[
        "input_tokens",
        "cached_input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
        "total_tokens",
    ];
    let info = payload.get("info")?.as_object()?;
    let numbers = |usage: &Value, keys: &[&str]| -> Map<String, Value> {
        keys.iter()
            .filter_map(|key| {
                let value = usage.get(*key).filter(|value| value.is_u64())?;
                Some(((*key).to_owned(), value.clone()))
            })
            .collect()
    };
    let mut counted = Map::new();
    for key in ["total_token_usage", "last_token_usage"] {
        let usage = info.get(key).map(|usage| numbers(usage, COUNTS));
        if let Some(usage) = usage.filter(|usage| !usage.is_empty()) {
            counted.insert(key.into(), Value::Object(usage));
        }
    }
    counted.extend(numbers(
        &Value::Object(info.clone()),
        &["model_context_window"],
    ));
    if counted.is_empty() {
        return None;
    }
    Some(codex_stub(
        record,
        "event_msg",
        serde_json::json!({"type": "token_count", "info": counted}),
    ))
}

/// The model a turn ran on, and nothing else from its context: no working directory,
/// instructions, approval or sandbox policy. A value that is not a short model id publishes
/// nothing.
fn codex_model(record: &Map<String, Value>, payload: &Map<String, Value>) -> Option<Value> {
    let model = payload.get("model")?.as_str().filter(|model| {
        // A model the person serves from disk would name its path, a home directory included.
        !model.is_empty()
            && model.len() <= 100
            && !model.starts_with(['/', '~', '.'])
            && !model.contains("..")
            && !model.contains('\\')
            // A drive letter's path (C:/...) or a URL.
            && !model.contains(":/")
            && model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
    })?;
    Some(codex_stub(
        record,
        "turn_context",
        serde_json::json!({ "model": model }),
    ))
}

/// A Codex record of `kind` holding only `payload`, and the record's own time for ordering.
fn codex_stub(record: &Map<String, Value>, kind: &str, payload: Value) -> Value {
    let mut stub = Map::new();
    if let Some(timestamp) = record.get("timestamp").filter(|time| time.is_string()) {
        stub.insert("timestamp".into(), timestamp.clone());
    }
    stub.insert("type".into(), Value::String(kind.into()));
    stub.insert("payload".into(), payload);
    Value::Object(stub)
}

/// Provenance is positional. Wrappers, injected context and unknown kinds cannot vouch for
/// their own content, but do not invalidate a neighbouring item with explicit user provenance.
fn codex_user_message(record: &Map<String, Value>, payload: &Map<String, Value>) -> Option<Value> {
    const META: &str = "internal_chat_message_metadata_passthrough";
    let metadata = payload.get(META)?.as_object()?;
    let kinds = metadata.get("content_item_kinds")?.as_array()?;
    let items = payload.get("content")?.as_array()?;
    let user = |kind: &Value| kind.as_str().is_some_and(|s| s.starts_with("user."));
    if kinds.len() != items.len() || !kinds.iter().any(user) {
        return None;
    }
    let mut kept = Value::Object(record.clone());
    let mut content = Vec::new();
    let mut marks = Vec::new();
    let mut details = Vec::new();
    let per_item = metadata
        .get("content_item_metadata")
        .and_then(Value::as_array)
        .filter(|array| array.len() == items.len());
    for (i, kind) in kinds.iter().enumerate() {
        if !user(kind) {
            continue;
        }
        let item = &mut kept["payload"]["content"][i];
        if kind == "user.image" && !codex_inline_image(item) {
            content.push(serde_json::json!({"type":"input_text","text":"[image omitted]"}));
            marks.push(Value::from("user.text"));
        } else {
            content.push(item.take());
            marks.push(kind.clone());
        }
        if let Some(array) = per_item {
            details.push(array[i].clone());
        }
    }
    kept["payload"]["content"] = Value::Array(content);
    let meta = kept["payload"][META].as_object_mut()?;
    meta.insert("content_item_kinds".into(), Value::Array(marks));
    if per_item.is_some() {
        meta.insert("content_item_metadata".into(), Value::Array(details));
    } else {
        meta.remove("content_item_metadata");
    }
    Some(kept)
}

fn codex_inline_image(item: &Value) -> bool {
    item["type"] == "input_image"
        && item["image_url"]
            .as_str()
            .and_then(|url| url.strip_prefix("data:")?.split_once(";base64,"))
            .is_some_and(|(mime, data)| {
                matches!(
                    mime,
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) && crate::domain::privacy::detector::verified_media(mime, data)
                    && crate::domain::privacy::detector::media::valid_image(data)
            })
}

// ---- OpenCode -------------------------------------------------------------------------------

impl Classifier {
    /// OpenCode: message headers (role and mode only), the assistant's text, reasoning, tool and
    /// compaction parts, and the text parts of the person's message that OpenCode leaves
    /// unmarked. OpenCode 1.19.4 marks each text part it adds to the person's turn `synthetic`.
    /// Accepted residual: a text part a plugin adds without a mark or any other field reads as
    /// typed and is published.
    fn opencode(&mut self, record: &Map<String, Value>) -> Option<Value> {
        match record.get("kind").and_then(Value::as_str)? {
            "message" => {
                let role = record.get("data")?.get("role")?.as_str()?;
                if let Some(id) = record.get("id").and_then(Value::as_str) {
                    self.opencode_roles.insert(id.to_owned(), role.to_owned());
                }
                opencode_header(record)
            }
            "part" => {
                let host = Host::of(
                    record
                        .get("message_id")
                        .and_then(Value::as_str)
                        .and_then(|id| self.opencode_roles.get(id))
                        .map(String::as_str),
                );
                opencode_part(record, host)
            }
            // The other storage shape: one row per message, its parts inside. Assistant rows
            // keep their timing and their text, reasoning and tool items; a compaction keeps its
            // summary. A user row holds what the person sent, and OpenCode writes what it adds as
            // rows of other types: it keeps its timing and its text through `typed_text`, never
            // its attached files or UI metadata. Unknown fields still require provenance review.
            "session_message" => {
                let data = record.get("data")?.as_object()?;
                let mut kept_data = Map::new();
                match record.get("type").and_then(Value::as_str)? {
                    "assistant" => {
                        if let Some(time) = data.get("time") {
                            kept_data.insert("time".into(), time.clone());
                        }
                        let items: Vec<Value> = data
                            .get("content")?
                            .as_array()?
                            .iter()
                            .filter(|item| {
                                matches!(item["type"].as_str(), Some("text" | "reasoning" | "tool"))
                            })
                            .map(opencode_tool_attachments)
                            .collect();
                        kept_data.insert("content".into(), Value::Array(items));
                    }
                    "compaction" => {
                        kept_data.insert("summary".into(), data.get("summary")?.clone());
                    }
                    "user" => {
                        const FIELDS: &[&str] =
                            &["time", "text", "files", "metadata", "agents", "skills"];
                        if data.keys().any(|key| !FIELDS.contains(&key.as_str())) {
                            return None;
                        }
                        if data.get("metadata").is_some_and(|value| !value.is_object())
                            || ["agents", "skills"]
                                .iter()
                                .any(|key| data.get(*key).is_some_and(|value| !value.is_array()))
                        {
                            return None;
                        }
                        if let Some(time) = data.get("time") {
                            kept_data.insert("time".into(), time.clone());
                        }
                        let text = typed_text(data.get("text")?.as_str()?)?;
                        kept_data.insert("text".into(), Value::String(text));
                    }
                    _ => return None,
                }
                let mut kept = Map::new();
                for key in ["id", "kind", "session_id", "type", "seq", "time_created"] {
                    if let Some(value) = record.get(key) {
                        kept.insert(key.into(), value.clone());
                    }
                }
                kept.insert("data".into(), Value::Object(kept_data));
                Some(Value::Object(kept))
            }
            _ => None,
        }
    }
}

/// An OpenCode message header as it is published: its role and mode only.
fn opencode_header(record: &Map<String, Value>) -> Option<Value> {
    let data = record.get("data")?.as_object()?;
    data.get("role")?.as_str()?;
    let mut header = Map::new();
    for key in ["role", "mode"] {
        if let Some(value) = data.get(key) {
            header.insert(key.into(), value.clone());
        }
    }
    let mut kept = Map::new();
    for key in ["id", "kind", "session_id", "time_created"] {
        if let Some(value) = record.get(key) {
            kept.insert(key.into(), value.clone());
        }
    }
    kept.insert("data".into(), Value::Object(header));
    Some(Value::Object(kept))
}

/// An OpenCode part as it is published under a message of role `host`. The assistant's text and
/// every message's reasoning, tool and compaction parts are kept. Of the person's message only a
/// text part OpenCode leaves unmarked is kept, as [`opencode_typed_part`] reduces it: OpenCode
/// writes what it adds to the person's turn as text parts marked `synthetic`, and its attached
/// files are never published.
fn opencode_part(record: &Map<String, Value>, host: Host) -> Option<Value> {
    let data = record.get("data")?;
    match (host, data["type"].as_str()?) {
        (Host::Assistant, "text") => {
            (data["synthetic"] != true).then(|| Value::Object(record.clone()))
        }
        (_, "tool") => {
            let mut kept = record.clone();
            kept.insert("data".into(), opencode_tool_attachments(data));
            Some(Value::Object(kept))
        }
        (_, "reasoning" | "compaction") => Some(Value::Object(record.clone())),
        (Host::User, "text") => opencode_typed_part(record),
        _ => None,
    }
}

/// Encoded non-visual files bypass text scanning, so publication keeps only a notice. Native
/// snapshots retain their bytes for restoration. Tool results can carry files in either layout.
fn opencode_tool_attachments(value: &Value) -> Value {
    let mut kept = value.clone();
    if kept["type"] != "tool" {
        return kept;
    }
    for field in ["content", "attachments"] {
        let Some(items) = kept
            .get_mut("state")
            .and_then(|state| state.get_mut(field))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for item in items {
            if (field == "attachments" || item["type"] == "file") && !opencode_visual_file(item) {
                *item = serde_json::json!({"type":"text","text":"[Attachment omitted: unsupported file type]"});
            }
        }
    }
    kept
}

fn opencode_visual_file(file: &Value) -> bool {
    let Some(mime) = file["mime"].as_str() else {
        return false;
    };
    let visual = |mime: &str| mime.starts_with("image/") || mime == "application/pdf";
    if !visual(mime) {
        return false;
    }
    // A data URL's declaration must agree with the file label; either can carry the real type.
    ["uri", "url"].iter().all(|field| {
        file[*field]
            .as_str()
            .and_then(|url| url.strip_prefix("data:"))
            .is_none_or(|data| {
                data.split_once(',').is_some_and(|(header, _)| {
                    let declared = header.split(';').next().unwrap_or_default();
                    declared == mime && visual(declared)
                })
            })
    })
}

/// A text part of the person's message with its text through [`typed_text`], or `None` when the
/// part carries any field beyond its text, type, time and ids (a `synthetic` or `ignored` mark of
/// either value among them) or no typed words remain.
fn opencode_typed_part(record: &Map<String, Value>) -> Option<Value> {
    const DATA: &[&str] = &["type", "text", "time", "id", "messageID", "sessionID"];
    let data = record.get("data")?.as_object()?;
    if data.keys().any(|key| !DATA.contains(&key.as_str())) {
        return None;
    }
    let text = typed_text(data.get("text")?.as_str()?)?;
    let mut data = data.clone();
    data.insert("text".into(), Value::String(text));
    let mut kept = Map::new();
    for key in ["id", "kind", "session_id", "message_id", "time_created"] {
        if let Some(value) = record.get(key) {
            kept.insert(key.into(), value.clone());
        }
    }
    kept.insert("data".into(), Value::Object(data));
    Some(Value::Object(kept))
}

// ---- Hermes, OpenClaw, WorkBuddy ------------------------------------------------------------

/// Hermes: active assistant and tool messages, and the person's own messages where the session
/// is the owner's own console (`local`, as the session's header records it).
fn hermes(record: &Map<String, Value>, local: bool) -> Option<Value> {
    let data = record.get("data")?;
    if record.get("type").and_then(Value::as_str) != Some("hermes_message") || data["active"] == 0 {
        return None;
    }
    match data["role"].as_str()? {
        "assistant" | "tool" => Some(Value::Object(record.clone())),
        "user" => hermes_typed(data, local),
        _ => None,
    }
}

/// Whether a Hermes session header says the session is the owner's own console. Hermes records
/// where each session came from (`local` for its console; a platform's name for a gateway such as
/// Telegram or Discord, whose user rows can be other people's).
fn hermes_local_session(record: &Map<String, Value>) -> Option<bool> {
    (record.get("type").and_then(Value::as_str) == Some("hermes_session")).then(|| {
        record
            .get("data")
            .is_some_and(|data| data["source"] == "local")
    })
}

/// A Hermes user row holds what the person typed when the gateway took it in as their message: it
/// carries the platform's message id and nothing of what Hermes adds itself, except one thing.
/// When the person mentions a file (`@file:`), Hermes appends the file's text to the same row
/// after [`HERMES_ATTACHED`], so only the text before it is theirs. That is cut off only when
/// everything after the marker is file blocks of the one shape Hermes v0.22.5 writes; any other
/// attachment, or text the cut can't account for, withholds the whole row. Hermes writes its
/// compaction summary as a user row with `_compressed_summary` set and no platform id. A column
/// this rule doesn't know, or one it knows Hermes sets for its own additions, withholds the row
/// too. Only a session from the owner's own console publishes these rows; on any other platform
/// they can be other people's messages. What publishes is the row's time, order and typed text,
/// marked `session_source: local` in place of the platform's id.
const HERMES_ATTACHED: &str = "\n\n--- Attached Context ---\n\n";

/// The fields of a Hermes user row as it publishes.
const HERMES_PUBLISHED: &[&str] = &[
    "session_id",
    "role",
    "timestamp",
    "active",
    "display_order",
    "message_uid",
    "_compressed_summary",
    "session_source",
    "content",
];

fn hermes_typed(data: &Value, local: bool) -> Option<Value> {
    // Published once already: its own mark says where it came from.
    let republished = data["session_source"] == "local"
        && data
            .as_object()?
            .keys()
            .all(|key| HERMES_PUBLISHED.contains(&key.as_str()));
    // The columns of Hermes v0.22.5's messages table; any other one set withholds the row.
    const KNOWN: &[&str] = &[
        "id",
        "session_id",
        "role",
        "content",
        "effect_disposition",
        "timestamp",
        "token_count",
        "finish_reason",
        "platform_message_id",
        "observed",
        "_compressed_summary",
        "active",
        "compacted",
        "display_metadata",
        "display_identity",
        "display_order",
        "message_uid",
    ];
    const UNSET: &[&str] = &[
        "tool_call_id",
        "tool_calls",
        "tool_name",
        "reasoning",
        "reasoning_content",
        "reasoning_details",
        "codex_reasoning_items",
        "codex_message_items",
        "api_content",
        "display_kind",
        "absorbed_message_uids",
        "tool_call_uids",
        "tool_call_uid",
    ];
    let taken_in = local
        && data["platform_message_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty());
    let typed = data["_compressed_summary"] == 0
        && (taken_in || republished)
        && UNSET
            .iter()
            .all(|key| data.get(*key).is_none_or(Value::is_null))
        && data.as_object()?.iter().all(|(key, value)| {
            KNOWN.contains(&key.as_str())
                || UNSET.contains(&key.as_str())
                || (republished && key == "session_source")
                || value.is_null()
        });
    if !typed {
        return None;
    }
    let content = data["content"].as_str()?;
    let typed = match content.split_once(HERMES_ATTACHED) {
        None => content,
        Some((typed, attached)) => {
            hermes_file_blocks(attached)?;
            typed
        }
    };
    let text = typed_text(typed)?;
    let mut kept = Map::new();
    for key in HERMES_PUBLISHED {
        if let Some(value) = data.get(*key) {
            kept.insert((*key).into(), value.clone());
        }
    }
    // Where it came from stays with it, so publishing it again keeps it.
    kept.insert("session_source".into(), Value::String("local".into()));
    kept.insert("content".into(), Value::String(text));
    Some(serde_json::json!({"type":"hermes_message","data":kept}))
}

/// `Some` when `attached` is nothing but file blocks as Hermes v0.22.5 writes them after
/// [`HERMES_ATTACHED`]: a `📄 @file:<name> (<n> tokens)` line, then the file's text in one fence.
fn hermes_file_blocks(attached: &str) -> Option<()> {
    let mut rest = attached;
    loop {
        rest = rest.trim_start_matches('\n');
        if rest.is_empty() {
            return Some(());
        }
        let block = rest.strip_prefix("📄 @file:")?;
        let (header, body) = block.split_once('\n')?;
        if !header.ends_with(" tokens)") || header.contains("```") {
            return None;
        }
        let body = body.strip_prefix("```")?;
        let (_language, text) = body.split_once('\n')?;
        let end = text.find("\n```")?;
        rest = &text[end + 4..];
        if !(rest.is_empty() || rest.starts_with('\n')) {
            return None;
        }
    }
}

/// OpenClaw: assistant messages, tool results, and the person's own messages.
fn openclaw(record: &Map<String, Value>) -> Option<Value> {
    if record.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    match record.get("message")?["role"].as_str()? {
        "assistant" | "toolResult" => Some(Value::Object(record.clone())),
        "user" => openclaw_typed(record),
        _ => None,
    }
}

/// An OpenClaw user message holds what the person typed when it is the owner's own message as
/// OpenClaw took it in: a string, marked as the owner's, keyed as a user message, and nothing
/// else. OpenClaw keeps the context it supplies in events of their own and its compaction summary
/// in a `compaction` event. Any other field or shape withholds it; what publishes is the message
/// with its text through `typed_text`.
fn openclaw_typed(record: &Map<String, Value>) -> Option<Value> {
    const FIELDS: &[&str] = &[
        "role",
        "content",
        "timestamp",
        "__openclaw",
        "idempotencyKey",
    ];
    let message = record.get("message")?.as_object()?;
    let typed = message.keys().all(|key| FIELDS.contains(&key.as_str()))
        && message.get("__openclaw") == Some(&serde_json::json!({"senderIsOwner": true}))
        && message
            .get("idempotencyKey")
            .and_then(Value::as_str)
            .is_some_and(|key| key.ends_with(":user"));
    if !typed {
        return None;
    }
    let text = typed_text(message.get("content")?.as_str()?)?;
    let mut kept = Map::new();
    for key in ["type", "id", "parentId", "timestamp"] {
        if let Some(value) = record.get(key) {
            kept.insert(key.into(), value.clone());
        }
    }
    let mut published = message.clone();
    published.insert("content".into(), Value::String(text));
    kept.insert("message".into(), Value::Object(published));
    Some(Value::Object(kept))
}

/// WorkBuddy: assistant messages, reasoning, tool calls and their results, and user messages
/// with their request only.
fn workbuddy(record: &Map<String, Value>) -> Option<Value> {
    let kept = match record.get("type").and_then(Value::as_str)? {
        "message" => match record.get("role").and_then(Value::as_str)? {
            "assistant" => true,
            "user" => {
                let kept = user_query_content(
                    record.get("content")?,
                    crate::adapter::workbuddy::TEXT_BLOCKS,
                )?;
                let mut record = Value::Object(record.clone());
                record["content"] = kept;
                return Some(record);
            }
            _ => false,
        },
        "reasoning" | "function_call" | "function_call_result" => true,
        _ => false,
    };
    kept.then(|| Value::Object(record.clone()))
}

// ---- Pi -----------------------------------------------------------------------------------

/// Where Pi starts a skill it expanded into a prompt.
const PI_SKILL_START: &str = "<skill name=\"";
const PI_SKILL_END: &str = "\n</skill>";
/// Where Pi starts a file named on its command line, inlined into the first prompt.
const PI_FILE_START: &str = "<file name=\"";
const PI_FILE_END: &str = "</file>";

/// Pi: the person's prompts as they typed them, the assistant's replies, reasoning and tool calls,
/// and tool results without what only Pi's interface shows (`details`, `nestedCalls`). The session
/// header, the system prompt, a command the person ran with `!`, what extensions add, compaction
/// and branch summaries, edits of earlier context, and bookkeeping (model, thinking level, usage,
/// labels, names) are left out.
fn pi(record: &Map<String, Value>) -> Option<Value> {
    if record.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = record.get("message")?.as_object()?;
    match message.get("role")?.as_str()? {
        "assistant" => Some(Value::Object(record.clone())),
        "toolResult" => {
            let mut kept = record.clone();
            let message = kept.get_mut("message")?.as_object_mut()?;
            message.remove("details");
            message.remove("nestedCalls");
            Some(Value::Object(kept))
        }
        "user" => {
            let content = pi_prompt(message.get("content")?)?;
            let mut kept = record.clone();
            kept.get_mut("message")?["content"] = content;
            Some(Value::Object(kept))
        }
        _ => None,
    }
}

/// A Pi prompt's `content` as the person typed it. Pi stores what it sent, so a skill the person
/// invoked is stored expanded, `<skill …>` with the skill's file, followed by the words typed after
/// it; only those words are kept. Files named on the command line are inlined ahead of the words,
/// each as a `<file …>` block, and are replaced by one notice; images that came with them are left
/// out too, while an image pasted into a prompt without files is kept. Pi expands only into a
/// prompt's first text part, so a marker anywhere else, or a block that does not close where Pi
/// closes it, can't be told apart from the words, and the whole prompt becomes a notice. `None`
/// when nothing typed is left. A prompt published this way is published unchanged when judged
/// again.
fn pi_prompt(content: &Value) -> Option<Value> {
    use crate::domain::privacy::omission::Omission;
    let whole = || Some(serde_json::json!([{"type":"text","text": Omission::NativeRecord.text()}]));
    let notice = serde_json::json!({"type":"text","text": Omission::File.text()});
    let parts = match content {
        Value::String(text) if !pi_holds_marker(text) => {
            return (!text.trim().is_empty()).then(|| content.clone());
        }
        Value::String(text) => vec![serde_json::json!({"type":"text","text": text})],
        Value::Array(parts) => parts.clone(),
        _ => return whole(),
    };
    let first = parts.iter().position(|part| part["type"] == "text");
    let mut files = false;
    let mut kept = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        match part["type"].as_str() {
            Some("text") => {
                let Some(text) = part["text"].as_str() else {
                    return whole();
                };
                let words = if !pi_holds_marker(text) {
                    text
                } else if Some(index) == first {
                    let Some((inlined, words)) = pi_typed_words(text) else {
                        return whole();
                    };
                    if inlined {
                        files = true;
                        kept.push(notice.clone());
                    }
                    words
                } else {
                    return whole();
                };
                if !words.trim().is_empty() {
                    let mut part = part.clone();
                    part["text"] = Value::String(words.to_owned());
                    kept.push(part);
                }
            }
            Some("image") => kept.push(part.clone()),
            _ => return whole(),
        }
    }
    if files {
        kept.retain(|part| part["type"] != "image");
    }
    kept.iter()
        .any(|part| *part != notice)
        .then_some(Value::Array(kept))
}

/// The words typed in a Pi prompt's first text part, and whether files were inlined ahead of
/// them. `None` when a marker is not where Pi puts it: a skill block that is the whole part or is
/// followed by a blank line and the words, file blocks that each open the rest of the part and close
/// before the next, and no marker left among the words.
fn pi_typed_words(text: &str) -> Option<(bool, &str)> {
    if let Some(rest) = text.strip_prefix(PI_SKILL_START) {
        let end = rest.find(PI_SKILL_END)?;
        let after = &rest[end + PI_SKILL_END.len()..];
        if rest[..end].contains(PI_SKILL_START) || rest[..end].contains("</skill>") {
            return None;
        }
        let words = match after {
            "" => "",
            _ => after.strip_prefix("\n\n")?,
        };
        return (!pi_holds_marker(words)).then_some((false, words));
    }
    let mut rest = text;
    let mut inlined = false;
    while let Some(block) = rest.strip_prefix(PI_FILE_START) {
        let end = block.find(PI_FILE_END)?;
        if block[..end].contains(PI_FILE_START) {
            return None;
        }
        rest = &block[end + PI_FILE_END.len()..];
        rest = rest.strip_prefix('\n').unwrap_or(rest);
        inlined = true;
    }
    (inlined && !pi_holds_marker(rest)).then_some((true, rest))
}

fn pi_holds_marker(text: &str) -> bool {
    [PI_SKILL_START, PI_FILE_START, "</skill>", PI_FILE_END]
        .iter()
        .any(|marker| text.contains(marker))
}

// ---- Gemini CLI ---------------------------------------------------------------------------

/// Where Gemini CLI starts the referenced files it appends to a prompt's words.
pub(crate) const GEMINI_REFERENCES_START: &str = "--- Content from referenced files ---";
/// Where that block ends.
pub(crate) const GEMINI_REFERENCES_END: &str = "--- End of content ---";
/// The note Gemini CLI puts between a prompt's words and its referenced files when the person
/// picked agents with `@`.
const GEMINI_SYSTEM_NOTE: &str = "<system_note>";

/// Gemini CLI: the person's prompts and Gemini's replies, with their reasoning, tool calls and
/// results. A prompt is published as the person typed it: its `displayContent` when it has one,
/// never the `content` that was expanded from it. Without one, the referenced files Gemini appended
/// to the words are cut out and marked; a prompt whose block can't be cut cleanly is replaced
/// whole by a notice. Bookkeeping (session metadata, `$set`), notices (`info`, `warning`,
/// `error`), usage and display fields are left out. A rewind keeps only the message it rewinds to,
/// and a `$patch` only the tool results it brings and the messages it removes and orders, so a
/// copy replays to the conversation Gemini resumes; an id that is not a Gemini message id leaves
/// the rewind out, and the patch with its results alone, since such a field could carry words.
///
/// Only fields present are kept, and a kept record judged again is unchanged, so a record the CLI
/// published, or the part of one a later snapshot added, passes the Hub's judgement as it is.
fn agy(step: &Value) -> Option<Value> {
    if !crate::adapter::antigravity_cli::native_step(step) || step["status"] != "DONE" {
        return None;
    }
    let mut kept = serde_json::json!({"type":step["type"], "source":step["source"], "status":"DONE", "step_index":step["step_index"]});
    if let Some(stamp) = step["created_at"].as_str() {
        kept["created_at"] = Value::from(stamp);
    }
    match (step["source"].as_str()?, step["type"].as_str()?) {
        ("USER_EXPLICIT", "USER_INPUT") => {
            let text = crate::adapter::antigravity_cli::user_request(step["content"].as_str()?)?;
            kept["content"] = Value::from(format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>"));
        }
        ("MODEL", "GENERIC") => kept["content"] = Value::from(step["content"].as_str()?),
        ("MODEL", "PLANNER_RESPONSE") => {
            if let Some(body) = step["content"].as_str() {
                kept["content"] = Value::from(body);
            }
            if let Some(calls) = step["tool_calls"].as_array() {
                kept["tool_calls"] = Value::Array(calls.iter().filter_map(|call| Some(serde_json::json!({"name":call["name"].as_str()?, "args":call.get("args")?}))).collect());
            }
            if kept.get("content").is_none() && kept.get("tool_calls").is_none() {
                return None;
            }
        }
        _ => return None,
    }
    Some(kept)
}

fn gemini(record: &Map<String, Value>) -> Option<Value> {
    if let Some(target) = record.get("$rewindTo") {
        return gemini_id(target).then(|| serde_json::json!({"$rewindTo": target}));
    }
    if let Some(patch) = record.get("$patch") {
        return gemini_patch(patch);
    }
    let id = record.get("id")?.as_str()?;
    let mut kept = Map::new();
    kept.insert("id".into(), Value::String(id.to_owned()));
    if let Some(timestamp) = record.get("timestamp") {
        kept.insert("timestamp".into(), timestamp.clone());
    }
    match record.get("type").and_then(Value::as_str)? {
        "user" => {
            // Context Gemini adds as a prompt of its own (the session's environment, a hook's
            // output) is the runtime's, not the person's, whatever its `displayContent` says.
            if record.get("content").is_some_and(gemini_context) {
                return None;
            }
            let content = match record
                .get("displayContent")
                .filter(|value| !value.is_null())
            {
                Some(display) if gemini_holds_context(display) => Some(
                    serde_json::json!([{"text": crate::domain::privacy::omission::Omission::NativeRecord.text()}]),
                ),
                Some(display) => Some(gemini_parts(display)),
                None => record.get("content").map(gemini_prompt),
            };
            kept.insert("type".into(), Value::String("user".into()));
            // A copy of a prompt published before carries no content of its own.
            if let Some(content) = content {
                kept.insert("content".into(), content);
            }
        }
        "gemini" => {
            kept.insert("type".into(), Value::String("gemini".into()));
            if let Some(content) = record.get("content") {
                kept.insert("content".into(), gemini_parts(content));
            }
            if let Some(thoughts) = record.get("thoughts").and_then(Value::as_array) {
                let thoughts = thoughts
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|thought| keep_fields(thought, &["subject", "description", "timestamp"]))
                    .collect();
                kept.insert("thoughts".into(), Value::Array(thoughts));
            }
            if let Some(calls) = record.get("toolCalls").and_then(Value::as_array) {
                let calls = calls
                    .iter()
                    .filter_map(Value::as_object)
                    .map(gemini_call)
                    .collect();
                kept.insert("toolCalls".into(), Value::Array(calls));
            }
        }
        _ => return None,
    }
    Some(Value::Object(kept))
}

/// A tool call as published: its id, name, arguments, status, time and result, without the
/// fields Gemini keeps for its own display.
fn gemini_call(call: &Map<String, Value>) -> Value {
    let mut kept = keep_fields(call, &["id", "name", "args", "status", "timestamp"]);
    if let Some(result) = call.get("result")
        && let Some(object) = kept.as_object_mut()
    {
        object.insert("result".into(), gemini_parts(result));
    }
    kept
}

/// Whether `value` has the shape of a Gemini message id, as Gemini mints them.
fn gemini_id(value: &Value) -> bool {
    value.as_str().is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

/// A `$patch` as published: the tool results its updates bring, by message and call id, and the
/// messages it removes and orders, and nothing else; `None` when it brings none of them.
fn gemini_patch(patch: &Value) -> Option<Value> {
    // A patch whose results were all published before is kept with none.
    if *patch == serde_json::json!({"updates": []}) {
        return Some(serde_json::json!({"$patch": patch}));
    }
    let lists: Vec<(&str, &Value)> = ["removeIds", "orderIds"]
        .into_iter()
        .filter_map(|key| patch.get(key).map(|ids| (key, ids)))
        .collect();
    let lists_clean = lists
        .iter()
        .all(|(_, ids)| ids.as_array().is_some_and(|ids| ids.iter().all(gemini_id)));
    let updates: Vec<&Value> = std::iter::once(patch)
        .filter(|patch| patch.get("id").is_some())
        .chain(patch["updates"].as_array().into_iter().flatten())
        .collect();
    let mut kept = Vec::new();
    for update in updates {
        let Some(id) = update["id"].as_str() else {
            continue;
        };
        let results: Vec<Value> = update["toolCalls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|call| call["id"].is_string() && !call["result"].is_null())
            .map(|call| serde_json::json!({"id": call["id"], "result": gemini_parts(&call["result"])}))
            .collect();
        if !results.is_empty() {
            kept.push(serde_json::json!({"id": id, "toolCalls": results}));
        }
    }
    let mut published = Map::new();
    published.insert("updates".into(), Value::Array(kept));
    if lists_clean {
        for (key, ids) in lists {
            published.insert(key.into(), ids.clone());
        }
    }
    (published.len() > 1 || published["updates"] != serde_json::json!([]))
        .then(|| serde_json::json!({"$patch": published}))
}

fn keep_fields(object: &Map<String, Value>, fields: &[&str]) -> Value {
    Value::Object(
        object
            .iter()
            .filter(|(key, _)| fields.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

/// Gemini content parts with inline or uploaded data replaced by a notice; text, calls and
/// responses as they are.
fn gemini_parts(value: &Value) -> Value {
    match value {
        Value::Array(parts) => Value::Array(parts.iter().map(gemini_parts).collect()),
        Value::Object(part) if part.contains_key("inlineData") || part.contains_key("fileData") => {
            serde_json::json!({"text": crate::domain::privacy::omission::Omission::Attachment.text()})
        }
        other => other.clone(),
    }
}

/// Where Gemini CLI starts the context it records as a prompt of its own: the session's
/// environment (date, system, directories, memory files) and a hook's output.
const GEMINI_CONTEXT_TAGS: [(&str, &str); 2] = [
    ("<session_context>", "</session_context>"),
    ("<hook_context>", "</hook_context>"),
];

/// The text of Gemini content parts, joined, without thought parts.
fn gemini_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().map(gemini_text).collect(),
        Value::Object(part) if part.get("thought") != Some(&Value::Bool(true)) => part
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

/// Whether a prompt's content is context Gemini recorded as a prompt: it opens with a context
/// tag, as Gemini's own reader tells such a record from the person's words.
fn gemini_context(content: &Value) -> bool {
    let text = gemini_text(content);
    let text = text.trim();
    GEMINI_CONTEXT_TAGS
        .iter()
        .any(|(open, _)| text.starts_with(open))
}

/// Whether `value` holds a context tag anywhere.
fn gemini_holds_context(value: &Value) -> bool {
    let text = value.to_string();
    GEMINI_CONTEXT_TAGS
        .iter()
        .any(|(open, close)| text.contains(open) || text.contains(close))
}

/// A prompt's `content` without what Gemini appended to the person's words: the words, then a
/// notice where each appended block was. A hook's output is a last part opening and closing with
/// the hook tags; the referenced files follow [`gemini_prompt_words`]. A context tag anywhere else,
/// or a hook block not closed as its own last part, can't be told apart from the words, so the
/// whole prompt becomes a notice.
fn gemini_prompt(content: &Value) -> Value {
    use crate::domain::privacy::omission::Omission;
    let whole = || serde_json::json!([{"text": Omission::NativeRecord.text()}]);
    let (open, close) = GEMINI_CONTEXT_TAGS[1];
    let hook_part = |text: &str| {
        let text = text.trim();
        text.starts_with(open)
            && text.ends_with(close)
            && text.matches(open).count() == 1
            && text.matches(close).count() == 1
    };
    // A hook's output Gemini appended after the words, as a part of its own, is cut first.
    let (words, hook) = match content {
        Value::Array(parts)
            if parts
                .last()
                .and_then(|part| part.as_str().or_else(|| part["text"].as_str()))
                .is_some_and(hook_part) =>
        {
            (Value::Array(parts[..parts.len() - 1].to_vec()), true)
        }
        Value::String(text) => match text.find(open) {
            Some(at) if hook_part(&text[at..]) => (Value::String(text[..at].to_owned()), true),
            _ => (content.clone(), false),
        },
        _ => (content.clone(), false),
    };
    // Context anywhere else can't be told apart from the words.
    if gemini_holds_context(&words) {
        return whole();
    }
    let mut published = gemini_prompt_words(&words);
    if hook
        && published != whole()
        && let Some(parts) = published.as_array_mut()
    {
        parts.push(serde_json::json!({"text": Omission::MessageContent.text()}));
    }
    published
}

/// [`gemini_prompt`] for a prompt without hook output: the words, then a notice where the
/// referenced files were. That block starts at a part (or a line of a string prompt) that opens
/// with the agent note or the referenced files' start marker, and ends with the referenced files'
/// end marker (or the agent note's close, when no files follow it), with nothing after. A start
/// marker among the words, a second one inside the block, or a block that doesn't end that way
/// can't be told apart from the words, so the whole prompt becomes a notice.
fn gemini_prompt_words(content: &Value) -> Value {
    use crate::domain::privacy::omission::Omission;
    const NOTE_END: &str = "</system_note>";
    let opens =
        |text: &str, marker: &str| text.trim_start_matches(['\n', '\r']).starts_with(marker);
    let starts_block =
        |text: &str| opens(text, GEMINI_REFERENCES_START) || opens(text, GEMINI_SYSTEM_NOTE);
    let ends_block = |block: &str| {
        let block = block.trim_end();
        if block.contains(GEMINI_REFERENCES_START) {
            block.ends_with(GEMINI_REFERENCES_END)
                && block.matches(GEMINI_REFERENCES_START).count() == 1
        } else {
            block.ends_with(NOTE_END)
        }
    };
    let with_notice = |mut words: Vec<Value>| {
        words.push(serde_json::json!({"text": Omission::File.text()}));
        Value::Array(words)
    };
    let whole = || serde_json::json!([{"text": Omission::NativeRecord.text()}]);
    match content {
        Value::String(text) => {
            let line_start = |at: usize| at == 0 || text[..at].ends_with('\n');
            let start = text
                .match_indices(GEMINI_SYSTEM_NOTE)
                .chain(text.match_indices(GEMINI_REFERENCES_START))
                .map(|(at, _)| at)
                .find(|&at| line_start(at));
            match start {
                None if !text.contains(GEMINI_REFERENCES_START) => gemini_parts(content),
                Some(at)
                    if !text[..at].contains(GEMINI_REFERENCES_START) && ends_block(&text[at..]) =>
                {
                    let words = text[..at].trim_end();
                    with_notice(if words.is_empty() {
                        Vec::new()
                    } else {
                        vec![serde_json::json!({"text": words})]
                    })
                }
                _ => whole(),
            }
        }
        Value::Array(parts) => {
            fn text(part: &Value) -> &str {
                part.as_str()
                    .or_else(|| part["text"].as_str())
                    .unwrap_or("")
            }
            let holds = |part: &Value| part.to_string().contains(GEMINI_REFERENCES_START);
            let start = parts.iter().position(|part| starts_block(text(part)));
            match start {
                None if !parts.iter().any(holds) => gemini_parts(content),
                Some(at) if !parts[..at].iter().any(holds) => {
                    let block: String = parts[at..].iter().map(text).collect::<Vec<_>>().join("");
                    let plain = parts[at..]
                        .iter()
                        .all(|part| part.is_string() || part.get("text").is_some());
                    if plain && ends_block(&block) {
                        with_notice(parts[..at].iter().map(gemini_parts).collect())
                    } else {
                        whole()
                    }
                }
                _ => whole(),
            }
        }
        _ => whole(),
    }
}

#[cfg(test)]
#[path = "publication_records_tests.rs"]
mod tests;
