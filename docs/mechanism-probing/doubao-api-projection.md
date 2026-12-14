# Doubao Work API projection source

`agentgit-doubao-work-api-v1` imports an explicitly identified API projection. It is separate from the native `agentgit-doubao-work-v1` contract. It does not capture Doubao, decrypt local databases, or claim native desktop fidelity. Use the same `import --bundle --from doubao-work` command; the manifest format selects the reader.

The [synthetic example](samples/doubao/api-v1/manifest.json) is executable documentation, not a vendor response schema. Its field names illustrate mappings. A producer preserves the response it actually receives and changes the mapping to match that response; it does not reshape the response to imitate native fields.

```sh
agit import --bundle ./api-observation --from doubao-work \
  --into owner/repository@api-observation --independent
agit export owner/repository@api-observation --format codex -o ./conversation.codex.jsonl
```

Both commands require an explicit repository and branch when invoked from an agent. The normal local account and destination policies apply. Neither command publishes the session. Codex export creates a file; actual Codex installation and model continuation require separate verification. Installation resolves the provider through Codex’s effective configuration for the target working directory and `CODEX_HOME`. A converted session is not installed when that lookup fails. An isolated `CODEX_HOME` needs its intended API configuration and any referenced catalog files; absence of an OpenAI login does not establish that a custom API provider is unavailable.

## Manifest and evidence

The manifest declares `format: "agentgit-doubao-work-api-v1"`, `value_codec: "json"`, `producer_kind: "api_projection"`, `application_version`, `observed_at`, and the same scoped provenance labels as the native format: `product`, `source_instance`, `account_scope`, `conversation_id`. Use only non-secret provenance labels.

`files` uses relative `path`, `kind`, exact `bytes` and lowercase SHA-256 `sha256`. Supported kinds are:

- `api_response`: an original captured JSON response, or a captured request/response envelope when conversation scope is only available in the request.
- `diagnostic`: original trajectory or auxiliary evidence that cannot be attached to a message with verified ownership. These bytes remain private evidence and never become conversation tool calls, tool results or replay authority.

Resource ownership fields and native `trajectory` files are not accepted by this format. The shared native reader enforces path, link, size, hash and aggregate carrier budgets. Every inventoried response must be mapped. Original file bytes and manifest are retained in the immutable local carrier, using the same content-derived identity and no-clobber cache as native observations.

Source labels, JSON pointers and hashes establish local consistency and provenance claims, not independent server authenticity. A dishonest producer can still manufacture its input. Raw responses can contain sensitive values: do not package authentication headers, credentials or unrelated data.

## Mapping original responses

`pages` lists captured response files. Each entry has:

| Field | Meaning |
| --- | --- |
| `file` | An inventoried `api_response` file |
| `turns_pointer` | JSON Pointer to the response's array of turns |
| `has_more_pointer` | JSON Pointer to its boolean pagination flag |
| `conversation_id_pointer` | JSON Pointer to the original request/response conversation ID; it must equal manifest scope |

Pointers use JSON Pointer escaping. The empty pointer selects the current root. Each page pointer is relative to its response file. A page reporting `has_more: false` must be the last supplied page. The final flag may remain true: this is accepted and reported as a partial API window. Cursors and native message pages are not invented. Exhausting the API window does not establish full native history coverage.

The `mapping` object selects fields within each turn:

- `turn_id`: JSON Pointer to its nonempty string ID.
- `sequence`: JSON Pointer to a nonnegative integer or decimal-string API turn sequence. Turns are sorted by this value, so newest-first API output is accepted. Duplicate sequence values or IDs are rejected. The sequence is recorded as `turn_sequence`, never `index_in_conv`.
- `status`: JSON Pointer to the turn's nonempty string status. Only the exact source value `completed` establishes completion.
- `messages`: selectors for the user and assistant message. Each selector contains `pointer` relative to the turn, then `id`, `role`, `content`, optional `truncated`, and optional `timestamp` pointers relative to the selected message.

`id` must resolve to a nonempty original string ID. `role` must resolve to `user` or `assistant`. `content` must resolve to an array. A selector may resolve to JSON null to represent an absent message; an unresolved pointer is an error. A turn must have a user message and may have an assistant message. Duplicate roles in a turn and duplicate message IDs across the observation are rejected. User content precedes assistant content within a turn; this is a declared API projection rule, not inferred native ordering.

Only text blocks with string `text` and an absent `type` or `type` of `text`, `input_text`, or `output_text` become readable text. Other blocks remain evidence and emit unsupported-content loss records. Images and other attachments are not restored through this projection.

`truncated`, when supplied, must resolve to a boolean. True marks truncated text; absence leaves truncation unverified. A supplied `timestamp` must resolve to a nonempty source string; absent timestamps remain absent, rather than being replaced by capture time.

A completed turn with an actual assistant message emits `doubao.turn_end` with `completion_basis: "api_turn_status"`. No native `is_finish` is manufactured. An unfinished or assistant-less turn is accepted only at the chronological tail, retained in the private carrier, and remains pending under normal settlement. Import/export of the settled branch excludes that pending tail; the importer reports the coverage and pending activity. Capture a later immutable observation to include a response once it completes.

## Coverage and conversion losses

Coverage is derived by the reader; arbitrary producer `coverage` claims are refused. The import output includes:

- `producer_kind: api_projection`.
- `api_window: exhausted` or `partial`, based on the final supplied response flag.
- `main_pagination`, `lazy_bodies`: `not_verified`; `history_completeness: unverified`.
- `body_truncation`: `none_reported`, `truncated`, or `not_verified`.
- Message, completed-turn, pending-turn and unsupported-block counts.
- `trajectory: evidence_only` or `not_captured`; projected `tool_calls: 0`.
- Resources, uploaded attachments, threads and execution environment: `not_captured`.

Projection notices and unsupported blocks enter the adapter's ordinary opaque-event loss accounting. Private evidence, raw message extensions and unknown blocks are omitted from publication. Published API messages contain allowlisted readable role/content and source message coordinates only. Source notices identify the projection after publication; they do not grant access to raw private files.

This format enables faithful migration of available API text with explicit limitations. It does not establish complete native history, attachment fidelity, tool execution equivalence, or successful Codex model continuation.
