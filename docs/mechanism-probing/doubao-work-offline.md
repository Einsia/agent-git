# Doubao Work offline source

The `doubao-work` adapter reads one explicitly supplied offline observation. For captured API responses without native desktop envelopes, use the separate [API projection format](doubao-api-projection.md). It imports into AgentGit, supports shared transcript details and conversion to existing targets, and cannot install history into Doubao. It never connects to the application, starts a debugger, reads a native database, or executes a bundled command.

```sh
agit import --bundle ./private-export \
  --from doubao-work --into owner/repository@observation --independent
```

The destination must include an owner, repository and branch (or use `-b` for the branch). The ordinary recording workflow still requires a local account identity and applies its destination and privacy policies. Bundle imports stay local; publication uses an explicit `agit push`. `--bundle` cannot be combined with a positional native session, `--link-only`, `--privacy`, `--onto`, lineage preview, or execution limits. A bundle is an immutable observation; a revised bundle receives a separate identity and requires explicit placement. It does not enable ongoing cloud synchronization.

The [synthetic example](samples/doubao/offline-v1/manifest.json) contains no real user data. Copy its directory and use it as `--bundle` to exercise the file path. The reader is portable library code; the maintained behavioral checks run on the development host. Desktop capture and Windows application integration are not implemented.

## Bundle contract

`manifest.json` declares `format: "agentgit-doubao-work-v1"` and `value_codec: "json"`. This is an AgentGit carrier, not a vendor import format. It deliberately differs from the private research tar archive and the official CLI's question/answer projection; neither is silently accepted.

All structural fields in the manifest, history and trajectory containers are checked. Unknown native fields inside messages, page observations and tool records remain private evidence. Unknown mandatory file/trajectory kinds are rejected.

The manifest contains:

- `application_version` and `observed_at`: capture provenance supplied by the producer.
- `scope`: `product: "doubao-work"`, opaque `source_instance`, opaque `account_scope`, and exact `conversation_id`. The same scope must appear in history and trajectory containers. These are provenance labels, never authentication tokens or proof of server authorization.
- `coverage`: main pagination and lazy bodies must be `complete`; trajectory may be `included`, `absent`, or `not_captured`; resources may be `included` or `not_captured`. Threads, uploaded attachments and environment must be `not_captured`. Inventory and coverage must agree.
- `files`: each entry has `path`, `kind`, exact `bytes`, and lowercase SHA-256 `sha256`. Kinds are `history`, `trajectory`, `resource`, and `diagnostic`. Exactly one history is required. A resource also requires `owner_message_id`, `reference`, and `media_type`. Its reference must occur in the owner's explicit `resource_refs` array; the reader does not fetch URLs or inspect paths found in text.

The manifest is limited to 1 MiB and the file inventory to 4096 entries. Aggregate input and canonical JSONL each fit the shared 64 MiB native-read budget, and the carrier fits the shared native record budget. Canonical JSONL includes encoded raw evidence, so an input near the input limit may exceed the carrier limit and be refused. Paths must consist of ordinary relative components; traversal, absolute paths, duplicate entries and links are rejected. Unix reads traverse pinned directory handles without following links and reject hard-linked entries. Other platforms apply the shared bounded regular-file reader and path checks.

## History and completion

The history file contains `scope`, `pages`, ordered `messages`, `resolved_bodies`, and `terminal_message_ids`.

Each page has `cursor`, nullable `next_cursor`, `has_more`, `message_ids`, and an opaque object `raw` holding the original page observation. Cursors must advance through the supplied pages and end explicitly. The set of page message IDs must equal the ordered visible message set. This checks the packaged observation's internal agreement; an offline reader cannot prove that the producer queried the server correctly.

Each message retains its native envelope. Required coordinates are string `conversation_id`, string `message_id`, decimal-string `index_in_conv`, and array `content_block`. Indexes must strictly increase and fit an unsigned 128-bit integer. Text comes from `content_block[].content.text_block.text`; `user_type` 1 and 2 identify user and assistant respectively. Unknown blocks remain raw evidence and produce a conversion-loss event. Native fields are not inferred from titles, timestamps, file names, or the current project directory.

A message marked `lazy: true` requires exactly one resolved body with matching `message_id`, `conversation_id`, `completed: true`, and `raw` equal to the resolved message. The original placeholder/page observations remain in the page evidence. `terminal_message_ids` names only assistant messages with explicit `is_finish: true`; only these create turn-end events. A trailing user request without terminal evidence remains pending under the existing settlement rules.

The codec accepts JSON values only. It does not interpret `$javascript` or `$v8_type` as magic keys, restore undefined/non-finite JavaScript values, or claim a reversible JavaScript runtime snapshot. Such literal objects retain their ordinary meaning, and exact source-file bytes remain in private evidence. A desktop producer that needs non-JSON values must use a separately versioned, tested codec; it must not silently omit or coerce them into this format.

## Trajectory and resources

A trajectory contains matching `scope`, nonempty `agent_id`, and `records`. Each record must name its exact main assistant `message_id` and `conversation_id`. The normalized record kind is `doubao.tool_call`, `doubao.tool_result`, or `doubao.diagnostic`. A call carries unique `call_id`, `name`, and `input`; a result carries a preceding call's `call_id`, string `output`, and boolean `error` under the same message owner. Native trajectory fields can remain alongside the normalized fields. Raw user and control records belong in diagnostics, not additional main user turns.

Tool IDs must be unique across the observation. The reader never pairs by timestamps or text. Missing output remains absent and appears in coverage; a successful empty string remains an empty string. Tool arguments/results are evidence for inspection and conversion, not authorization to replay tools.

Resource validation accepts UTF-8 plain text/Markdown, PNG signatures, and JPEG signatures. This is a carrier type check, not a complete image decoder or proof that a producer chose a safe resource. Credentials, permission grants and runtime binaries must not be packaged. User-uploaded attachment fidelity is unsupported. All resource bytes remain private and are never copied into the publication projection merely because their hash matches.

## Storage and publication

A validated bundle becomes deterministic native JSONL with `doubao.header`, `doubao.evidence`, `doubao.message`, `doubao.tool_call`, `doubao.tool_result`, and `doubao.turn_end` wrappers. Every wrapper carries the same qualified `session_id`; the original message remains under `raw`. Evidence wrappers preserve manifest-file entries as base64 bytes. They are data, never executable instructions.

The local identity is `doubao-<sha256>` derived from the canonical native carrier (excluding the repeated `session_id` fields), including source scope and original evidence bytes. It is separate from the logical AgentGit session branch identity. Materialization uses a private atomic no-clobber write to `$AGIT_HOME/sources/doubao-work/<id>.jsonl`; an existing carrier must match exactly. Reads recompute the observation identity and refuse altered bytes. Link resolution reads this carrier without consulting Doubao. It is local recovery evidence and should be backed up with the AgentGit home; it is not promised to arrive on another machine through a public clone.

Publication constructs new allowlisted message/tool objects and runs the existing privacy projection. Private extensions, original pages, request snapshots, headers and resource bytes stay out of public records. Unknown native blocks are not promoted to text. Supported tool input/output still passes through the ordinary privacy detector. Conversion preserves supported conversation/tool context, reports unsupported events through the existing loss accounting, and does not restore attachments or a live execution environment.

Backend rollout remains separate: the backend must update its shared-crate revision before its web transcript can parse this source. No backend parser, new service, environment variable, or deployment change is part of this slice.
