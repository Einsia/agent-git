# Trae session storage and bidirectional integration plan

Status: basic text history and manual continuation were verified on the tested macOS builds. The initial adapter supports structured capture and offline text restoration with a manual hand-off; the boundaries below remain explicit rather than implying complete native compatibility.

Evidence labels: **[observed]** denotes local inspection or an executed experiment; **[user-verified]** denotes application screenshots and manual continuation supplied by the user; **[proposed]** denotes an implementation contract still requiring code and tests.

## 1. Decision and scope

**[observed, user-verified]** Both Trae CN and international Trae accept a synthetic conversation added to their existing native stores while the application is stopped. After restart, the conversation is loaded by the native session layer. The user opened the history and obtained new model replies. The international sample also answered a history-recall question whose current prompt did not contain the expected answer.

This establishes a bidirectional integration path. Trae need not be restricted to the read-only approach used by the current Cursor adapter. It does not establish production-safe import, lossless recovery of every native record, automatic launch of a selected session, or compatibility with every release.

**[proposed]** Register `trae` and `trae-cn` as distinct runtime identities, sharing `format() == "trae"`, storage routing, parsing and installation logic. Distinct identities prevent the same native ID in the two product directories from becoming one local Link. Do not implement `trae-cn` as an alias that silently searches both stores.

The current RC source registry and native source binding contain Codex-specific validation. Extending that registry to every runtime is separate work, not a prerequisite for these thin registrations.

## 2. Product and platform observations

| Tested product | macOS app | Bundle ID | Version | Data root under Application Support |
|---|---|---|---|---|
| International | `Trae.app` | `com.trae.app` | 3.6.24 | `Trae/` |
| CN | `Trae CN.app` | `cn.trae.app` | 3.4.32 | `Trae CN/` |

**[observed]** The core table column definitions used by the experiments match between these installed builds. CN has additional Assistant migration tables. This supports a shared core implementation with schema detection, not an assumption that all product versions have identical schemas.

No Windows or Linux installation was exercised. Their directories, key access, process handling and atomic replacement semantics remain unverified. Do not advertise these platforms based on macOS results.

## 3. Native storage

```text
<product-data>/
  ModularData/ai-agent/
    database.db
    database.db-wal                 optional
    database.db-shm                 coordination sidecar
    snapshot/<native-id>/v2/.git/   observed code snapshots
    command-execution/<id>/         observed execution metadata and output files
  User/
    workspaceStorage/<id>/
      workspace.json
      state.vscdb
    globalStorage/state.vscdb
```

**[observed]** `database.db` is encrypted SQLite using SQLCipher-compatible authenticated pages and WAL. Standard SQLite cannot open the encrypted file. Both products were read using the same tested cipher profile.

**[observed]** `state.vscdb` is ordinary SQLite with `ItemTable` key/value records. Keys include `memento/icube-ai-agent-storage`, `ai-chat-v2.lastActiveSessionId`, input history and model/mode relations. The inspected cached session entries contained empty `messages` arrays. This metadata is not a fallback for complete conversation content. Electron's `Session Storage` directory is not the AI transcript store.

**[observed]** Code snapshot directories and command output files are separate resources. Snapshot cleanup exists in the application. Merely retaining a path does not make an attachment or historical file portable.

### Encryption and snapshot boundary

The verified raw-key profile uses AES-256-CBC, a 4096-byte page, an 80-byte reserve, a first-page salt, and HMAC-SHA512. Authentication includes the native page number. The probe verifies main pages, WAL checksums and replayed page HMACs, then runs SQLite `integrity_check` on the reconstructed view.

A public exporter supplied a candidate profile; local authentication and integrity checks established that it applies to these samples. The exporter was not executed. Its omission of authentication and live-WAL handling was not adopted.

No cipher key, decrypted database, real transcript, account configuration, private native identifier or process-memory capture belongs in this repository. Public availability of a profile does not make the reconstructed conversation public. Native context may contain model connection settings; protect those fields before publication.

**[observed]** Offline reading copies the database and optional WAL, compares copied/source digests, validates the WAL generation and rolling checksums, and replays only frames through the last verified commit. CN samples contained a stale-generation WAL tail, which was excluded. The research reader refuses changed sources and matching-generation corruption; it is not an online snapshot or crash-recovery implementation.

**[proposed]** Select a maintained SQLCipher-capable implementation or independently tested bounded decoder before production coding. The existing `sqlite_native::open` uses ordinary SQLite and cannot directly open the encrypted store. Do not add a key to Git, argv, logs, fixtures or defaults. Establish supported profile provisioning and version changes explicitly.

## 4. Record relationships

| Native table | Role and ownership |
|---|---|
| `project`, `session_project` | Native project identity and session association; project IDs are text identities, not integer row IDs |
| `chat_session` | Title, session identity, parent, product behavior, project, pin and visibility state |
| `chat_message` | Message identity, role/type, `message_index`, reply relationship, archive/deletion state |
| `chat_message_general` | User/general content linked through `message_id` |
| `chat_message_task`, `task` | Assistant/task presentation, summary and task linkage |
| `chat_turn` | User/assistant linkage through `reply_to_message_id` and `response_message_id`; turn status and context |
| `agent_run` | Session/run identity and parent-run linkage |
| `history_v2` | Structured model history, message/run linkage, summaries and compaction/deletion state |
| `toolcall`, `plan`, `plan_item` | Additional native tool/planning representation, depending on session generation |
| `chat_requirement` | Requirement linkage used by the native installation experiment |
| `snapshot`, `snapshot_file` | Snapshot metadata and references to external file content |

**[observed]** `history_v2.messages` contains JSON with `raw_messages`. Samples include `user`, `assistant` and `tool` roles, call IDs, function names, arguments and result bodies. `function_call` is present in the tested payloads. UI task content separately contains plan-item text, reasoning fields and tool-call details.

These are overlapping representations. Concatenating UI task content and model history would duplicate activity. Empty legacy `toolcall` tables do not imply that no tools were used.

**[observed]** A selected CN history had call IDs without matching result IDs. Their cause was not established. Keep missing output distinct from successful empty output, as `ToolDetail` already requires. Reasoning fields being present does not prove that all model reasoning is persisted.

### Ordering, revisions and visibility

Repeated offline captures of unchanged selected sessions produced identical canonical bytes. The probe sorts rows by table and primary key for comparison; that is not chronological transcript ordering.

Native databases also contain archived messages, soft-deleted histories/turns, nonzero `micro_compacted`, and rows whose update time follows creation. These observations do not identify which user action changed a row, but invalidate choosing an append-only strategy without further evidence.

**[proposed]** Preserve native message order and identity, parent/run relationships, archive/deletion state, turn status and compaction fields. Separate the visible conversation from retained execution evidence. Do not sort solely by timestamps, infer completion from the last assistant text, or append every previous model request as another user turn.

A controlled generation/cancel/retry/compact/revert experiment is still required to specify record revisions and visible-history selection. OpenCode's schema router and revision-aware archive are closer precedents than a file byte-offset reader.

## 5. Executed restore experiment

The user explicitly authorized adding a test session to each real product store and manually continuing it. The accepted write sequence was:

1. Open a dedicated empty project through the product so its native project/account association is created by Trae.
2. Quit that product normally; refuse database writes while its processes remain. Do not force-close unsaved user work.
3. Back up the native database and all existing WAL/SHM sidecars; verify backup digests.
4. Reconstruct a working database and insert a new synthetic session using new native IDs. Keep existing native schema, indexes, triggers and migrations.
5. Compare every pre-existing row in non-FTS business tables against the original. Permit only the expected new session relationships. Existing FTS triggers maintain derived search records.
6. Authenticate an encrypted staging database, run integrity checks and verify the new session before installation.
7. Recheck that the application is stopped and the original source has not changed. Install the staging file and remove only backed-up sidecars belonging to the old generation.
8. Restart the product, verify Agent health, then read back the new session. The user opens it and performs continuation.

| Acceptance | CN 3.4.32 | International 3.6.24 |
|---|---|---|
| Native Agent healthy after install | observed | observed |
| New session persists after restart | observed | observed |
| Native renderer logs new session status | observed | observed |
| Imported user/assistant history visible | user-verified | user-verified in IDE and Agent windows |
| New model reply after import | user-verified | user-verified |
| Reply uses imported history | reply volunteered the CN marker | recall prompt returned the international marker exactly |

The reproducible, wholly synthetic scenario is in [samples/trae/acceptance-scenario.json](samples/trae/acceptance-scenario.json). It contains semantic test inputs and expected observations, not an official Trae import file or a ready-to-install native database.

The experiments preserved IDs when restoring into empty scratch databases, then generated new IDs for sessions installed into existing stores. A complete collision/remapping implementation for arbitrary source conversations remains work to do. The experiment did not restore attachments, tool execution state or checkpoints.

### Native startup and CLI findings

`trae[-cn] chat` exists and accepts a prompt, modes and context files. The inspected path forwards to `workbench.action.chat.open`. Invocations returned success, but the test marker was not found in native history and no reply was confirmed. Do not use its exit code as proof of delivery, a selected-session resume command, or successful import.

Internal `lite` handlers include `export_past_chat`, `get_messages`, `fork_session` and migration entry points. The application's `migration_work_agent_data` call names a source database and supporting resource directories. No general single-session import contract was established. Attachment restoration is not whole-session restoration; forking an existing session is not arbitrary import.

A local macOS Agent runs as `libharness.dylib` under customized Electron/Basil hosting. Exported BP symbols do not establish its loader ABI. Isolated app attempts with an outer sandbox failed Agent health checks; ordinary product launch later succeeded. Those failures are environment evidence, not proof that native import is impossible.

`--user-data-dir` does not redirect every early configuration access. `--transient` creates temporary data directories, not a stronger isolation boundary. Do not claim isolation from these flags alone.

## 6. Capability declaration

**[proposed]** Separate the demonstrated ability to restore data from the CLI's launch guarantees:

- Source reading can enter the normal adapter path after structured parsing and publication rules pass.
- Installation can be offered only with explicit stopped-application requirements, readback, backups and verified loss reporting.
- A manual hand-off may fit `Capability::ExportOnly`, once it produces a verified installed conversation and actionable product/project/title instructions.
- `LocalResume` refers to continuing an original local conversation; it does not by itself authorize installing arbitrary history.
- Do not declare `Resumable` until a reliable selected-session launch path is established. Basic manual continuation is not that command contract.

Do not weaken shared capability checks or silently restart the user's IDE just to make a declaration fit.

## 7. Implementation work packages

Each package is a reviewable stage, not authorization to publish or enable unverified capabilities.

| Stage | Existing integration points | Deliverable and acceptance |
|---|---|---|
| Discovery | `adapter/registry.rs`, `Adapter::sessions_for`, `all_sessions`, `resolve`, `unreadable_store` | Separate product roots, explicit schema/profile recognition, native project ownership, clear absent/unreadable distinction; no full transcript read for every list entry |
| Structured capture | `Adapter::lookup_native_readonly`, `snapshot_native_readonly`, `read_native_bytes_at`; OpenCode storage and `native_snapshot` | Bounded consistent capture of one identity, deterministic source-faithful records, exact ownership and complete-read errors; no partial success or stale-cache fallback |
| Parsing and detail | `Adapter::parse`, record identity/group/class, `requires_turn_end`, `tail_is_complete`, tool/event/line details | Correct visible turn order, call/result pairing, missing-result semantics, compaction and cancellation mapping, raw record coordinates; no UI/history duplication |
| Publication | `domain/publication_records.rs`, `domain/privacy_publication.rs`, adapter details and privacy paths | Recognize both runtime identities; classify user text, runtime context and request snapshots; protect native connection fields and preserve allowed conversation content |
| Native installation | `Adapter::install`, `Installed`/`Next`, `domain/install`; format-family localization | New IDs throughout all relationships, native project binding, stopped-store coordination, transactional insertion, backup/rollback, original-row preservation and selected-session readback |
| Archive and continuation | `domain/native_archive`, OpenCode revision handling, commit continuation paths | Preserve observations/revisions and branch evidence identity; no unsupported byte-prefix assumption; keep runtime-native IDs separate from AgentGit branch session identity |
| App delivery | Runtime capability reports and backend's pinned `agit` dependency | Truthful manual hand-off; terminal/web rendering agreement after explicit backend dependency update; no duplicate backend parser |

Inspect each interface in the implementation checkout before coding. The backend consumes a pinned shared crate; its dependency update and deployment are separate changes after library validation.

## 8. Required verification before release

Prefer a representative end-to-end contract with focused independently meaningful boundaries:

- Discover each product and round-trip a synthetic conversation through the adapter into a nonempty native target; every unrelated session remains unchanged.
- Reject wrong profile, corrupt HMAC/WAL, mixed session ownership, unsupported schema and changing source without writing a partial installation.
- Verify native ID reminting, embedded JSON relationships, project identity and conflict handling. A failed second import cannot silently become success.
- Simulate failure before install, between file/sidecar steps and during rollback. Keep recoverable originals and avoid replaying sidecars from another generation. The experiment's replacement sequence is not a crash-safe production installer specification.
- Observe live generation, cancellation, retry, compaction and revert; pin the demonstrated revision/visibility semantics rather than adding a combinatorial matrix.
- Check native UI history, restart and manual continuation. Tool calls/results, media and external snapshot files need separate proof before claiming full fidelity.
- Validate raw-detail expansion and publication with synthetic connection fields; unknown records must not bypass protection or be treated as empty.
- Validate portable library builds without CLI features, CLI lint/tests, and downstream rendering after the dependency update. No new mandatory CI matrix is needed for exploratory probes.

## 9. Evidence retention

Measurements and user screenshots informed this document. Real records, full databases, profile material, absolute user paths and private IDs remain local and are deliberately not copied into repository fixtures. Temporary Python probes are research tools, not production code; their macOS-only crypto backend and offline assumptions must not become an accidental compatibility promise.

Public reference: [trae-session-export](https://github.com/xitula/trae-session-export) supplied a hypothesis for the cipher profile. It is not an official format contract. No dependency on that project is proposed.

## 10. Initial adapter operating contract

The two runtime names are `trae` and `trae-cn`, with a shared `trae` format. Their
capability is `ExportOnly`: installation ends with a manual hand-off, not a claimed
automatic resume command. They are not part of the default resumable-target fan-out.

Native database access currently requires macOS and a separately provisioned raw
profile key file at `AGIT_HOME/keys/trae.key` or `AGIT_HOME/keys/trae-cn.key`. Without
`AGIT_HOME`, these paths are under `~/.agit`. The file contains the hexadecimal raw
key for the locally validated profile, must be private to the user, and is never
included in exported records. Do not pass key material on the command line. A missing
key or incompatible profile is an explicit unavailable store, not an empty history.

Before installing, open the destination project once in the selected Trae product,
then quit that product yourself. The installer refuses a running application or an
unknown/ambiguous destination project. It does not close the editor automatically.
A verified backup remains in the native database directory after installation.

The tool-history extension accepts text and captured function calls/results when source
arguments are available. It reconstructs completed native tasks and paired model history;
it does not execute the imported calls. Missing results receive explicit failure
placeholders. Native histories containing external resources, remote state, worktrees,
opaque reasoning, or unsupported relationships remain refused. Media resource transport
supports captured user PNG images when restoring into Pi; other media and reverse
image restoration remain unsupported. See [user images](samples/trae/user-images.md) and
[tool-history acceptance](samples/trae/tool-history.md) for the
implemented boundary and pending native continuation checks.

The initial capture path obtains a stable offline observation and rejects concurrent
source changes. Full mutation-aware incremental archiving and portable media recovery
remain unverified; changed historical evidence must fail closed rather than be silently
appended or replaced.

Native access has a fixed encrypted-store allowance of 512 MiB across the database and
its coordination sidecars, separate from selected-session output budgets. Oversized
stores are refused rather than truncated. Plaintext working copies are private. At most
one authenticated database generation is retained per reader thread; eviction and thread
exit close the database and remove its working directory. Reuse requires the same source,
key and caller limits, plus full source/sidecar hashes before and after the read. A changed,
unavailable or invalid source evicts the generation rather than returning stale content.
The on-disk body-record export cache is not an authoritative replacement for native data.

The cross-runtime renderer refuses missing tool arguments, unpaired result events,
attachments/opaque content, interjections and compaction records it cannot represent faithfully. Source-side
capture may retain these native records for inspection, but this does not authorize
installing them through the validated restoration path. Historical mutations are detected by the
existing evidence checks; revision-aware continued archival is not yet implemented for
Trae and must not be presented as append-only support.

The measured reading bottleneck and shared optimization are documented in
[samples/trae/reading-performance.md](samples/trae/reading-performance.md).
