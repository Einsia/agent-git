# Doubao Work storage, export evidence and source integration plan

Status: research evidence for a source adapter; no Doubao adapter is implemented here. Native history import and continuation of externally constructed history remain unverified.

The [source MVP specification](doubao-work-mvp.md) defines the initial scope, explicit capture behavior and implementation acceptance gates.

Evidence labels: **[observed]** means application/package inspection or an executed local experiment; **[documented]** means vendor documentation; **[proposed]** means a future implementation contract. Evidence is from macOS Doubao 2.39.20 unless another version is named.

## 1. Decision

**[observed]** A selected Work conversation can be read through the logged-in desktop application's own IM client as structured messages. Real pagination and full-message-body retrieval succeeded. Matching local Agent trajectories, a generated file and a tool-result image can be archived with content hashes and read back offline.

This establishes source-side feasibility. It does not establish a production-supported authentication/integration surface, complete capture of every session resource, or arbitrary native import. No production adapter, server-side mutation or native conversation installation was performed for Doubao.

**[proposed]** Initially treat Doubao as `Capability::ImportOnly` in AgentGit terminology: Doubao is a source imported into AgentGit, not a destination for `--as`. This is a statement of current implemented/verified scope, not proof that native import is impossible. Do not claim the capability until a parser and capture path are implemented and checked.

Keep the raw conversation, execution evidence and resource files. Tool names differing across products is a conversion/replay boundary, not a reason to discard original calls and results. Target runtimes establish their own execution environments.

## 2. Installed product and local stores

The installed application is `Doubao.app`, bundle `com.bot.pc.doubao`, version 2.39.20. Work functionality is integrated into the product. Native helpers include `AgentInfraService.xpc` and `libagent_infra.dylib`.

Paths are relative to the macOS Application Support `Doubao/` directory:

| Store | Evidence and boundary |
|---|---|
| `sdk_storage/<account>/messages.db`, `im.db` | Headers are not plaintext SQLite. `liblark.dylib` recognizes the names and includes SQLCipher/key-selection code, but the actual opening profile and key provisioning were not established |
| `Default/IndexedDB/chrome_doubao-chat_0.indexeddb.leveldb` and blob directory | Decodable list snapshots, preferences and request-state cache; not a proven complete message archive |
| `Default/.doubao/agent_mode/workspace/.sessions/<conversation-id>/agents/<agent-id>/system/trajectory.jsonl` | A local trajectory directory was matched to the exported native conversation ID |
| `Default/agent_infra/.../task_outputs/<execution-id>/output.log` | Local execution artifacts; not included without a demonstrated conversation association |
| `Default/sandbox_envs_dir/envs/<environment-id>/.agent_infra_environment.json` | Environment descriptors; a reliable mapping from selected conversation to environment was not established |
| `sandbox_runtime/bases/<fingerprint>/` | Runtime base and version/checksum metadata; not a process checkpoint |

No Windows/Linux product store was exercised. Do not infer platform support from these paths.

### IndexedDB findings

A copied chat origin was decoded with pinned offline Chromium/LevelDB/V8/Blink readers. Source/copy content digests matched before and after capture. The source was never opened for writing.

The observation exposed seven logical databases. List variants contained overlapping snapshots of 21 conversation metadata entries with `hasMore=true`. An in-flight protocol state contained one main task, one sent message and one received message. The reply had text, thinking and search blocks, including unfinished flags.

The IM SDK persists `mainTaskDataMap` and `subTaskDataMap` with stage/age filtering for request retry and recovery. That persistence is not evidence of permanent conversation coverage. Messages can carry `ext.need_lazy_load`.

The research reader selected the highest observed sequence per exact key and excluded tombstones because its underlying library's `live_only` path did not enforce current-state filtering. MANIFEST/version membership was not validated. These exports are explicitly partial forensic cache evidence, not an authoritative synchronization baseline. Do not use them as a silent fallback when full history retrieval fails.

## 3. Real structured history read

The application bundles a Chromium DataPack v5 at framework resources `local_webcontents/biz/biz.pak`. Most scripts are gzip-compressed; resource paths are described by its index. Desktop scripts and embedded Office SDKs share concepts but have different module inventories. Research switched to the actual desktop request modules before executing reads.

The observed native sequence is:

```text
selected conversation identity
  -> paginated main message chain
  -> explicit server pagination completion
  -> full body retrieval for lazy or selected reply messages
  -> preserve native blocks, identity and visibility metadata
```

The desktop IM client uses `/im/chain/single` and returns `messages`, `has_more`, `next_index` and optional `regen_messages`. A full-message reader uses `/im/message/stream_load`, terminating on a full-message event or a completed chunk stream. These are internal implementation details, not a documented external API contract.

Messages include native conversation/message/section identities, reply relations, indexes, status and versions. Content blocks carry block IDs, parents, finish flags, patch information and typed payloads. Preserve the native envelope before deriving AgentGit events.

### Execution boundary

The user authorized a normal restart to test a temporary debugger because the application UI did not expose usable developer tools. The unmodified application accepted a temporary Chromium debugging flag. The listener was verified as loopback-only. No external debugger service, application patch, signature change, credential extraction or authentication bypass was used.

A bounded page probe reused the initialized authenticated IM gateway. It did not read or print cookies, common authentication headers or signing configuration, and it did not send model prompts or conversation-write requests. The selected identity came from the previously matched Work cache, not a bulk scan of unrelated histories.

The probe was removed after reading. The application was quit normally and reopened without debug flags; the temporary port was confirmed closed. Opening a debugger is a research technique with broad account access, not the proposed default product integration.

### Executed evidence

| Contract | Result |
|---|---|
| Initial main-chain export | 8 messages; 40 content blocks, all marked finished; server reported no more pages |
| Repeat unchanged observation | Raw page responses were identical |
| Later current conversation | 16 messages, reflecting subsequent user activity rather than a static historical snapshot |
| Forced small-page read | 8 real pages of 2 messages; intermediate pages had more data and the final page ended pagination |
| Current large-page baseline | One page with the same 16 ordered message IDs, indexes and raw message objects |
| Full-body read | All 8 assistant bodies were read through the real body endpoint; their 57 content blocks matched the chain exactly and were marked finished |
| Actual lazy-placeholder sample | Not encountered; full-body endpoint success is distinct from automatic lazy-placeholder resolution |
| Threads | No explicit thread/submessage reference found in the selected sample; thread enumeration remains unverified |

Native indexes contain gaps. Do not fabricate messages to fill them or treat a gap alone as proof of loss. Server-visible main-chain completion is not proof that deleted, hidden, alternate or cross-section records were enumerated.

Preserve regenerated messages separately and determine visibility through evidence. Compare by native identity and revisions; do not collapse messages by their text or deduplicate a tool execution by display order.

## 4. Execution evidence and resources

**[observed]** The matching local trajectory snapshot contained 43 JSONL records: 7 user, 21 assistant and 15 tool records. Fifteen call IDs paired with fifteen result IDs. Tools included Bash, search, web fetch, file writing and file presentation. Tool arguments appeared both as encoded JSON and objects; both forms must be accepted without losing the original representation.

The selected trajectory remained byte-identical across subsequent normal restarts. This disproves an unconditional claim that every task trajectory immediately disappears, but does not establish a retention period or that all earlier model context survives compaction/cleanup.

The server history and trajectory were captured at different times. Their shared native conversation directory establishes association, not an atomic snapshot or complete historical coverage. Do not concatenate trajectory user records into the main history and double-count turns.

| Resource | Actual experiment |
|---|---|
| Generated Markdown | Local file matched the trajectory's Write content byte-for-byte and was referenced by the file-presentation call and a later native local-file block |
| Tool-result image | One trajectory tool-role HTTPS image was fetched as actual JPEG bytes, validated and decoded offline |
| Offline archive | Six content files plus manifest were packaged; a fresh extraction checked every content size and SHA-256 without network or source-directory access |
| Uploaded user attachment | No suitable existing user sample; the user explicitly deferred this experiment |
| Environment | Sanitized platform/version/fingerprint inventory only; no demonstrated native environment restore |

File-operation display blocks in an earlier sample had empty path/content fields. Display summaries are not reliable substitutes for file bytes. Later local-file blocks provide a resource lead, but bytes and provenance still require independent checks.

Only clearly selected local outputs and tool-role image references were captured. Path/parent symlinks were refused, external redirects bounded, and actual resource formats checked. Unknown or unavailable resources remain explicit; saving a URL does not preserve its content.

### What the archive does not restore

The research archive is not a native Doubao import file. It does not restore live processes, memory, interactive shell state, file permission grants, credentials, browser login state, remote tasks, or a cloud model checkpoint. Candidate sandbox descriptors were not proven to belong to the selected conversation and were labeled accordingly. Runtime binaries and arbitrary task output directories were not copied.

For AgentGit, file restoration and execution evidence portability are useful independent of running-environment migration. Do not promise transparent continuation of live OS processes.

## 5. Official CLI lead

**[documented, observed]** Vendor help links to the npm package `@bytedance/doubao-cli`. The separate unscoped package `doubao-cli` is a third-party product; its backends, authentication or Node requirements must not be attributed to the official package.

Official package/runtime 2.40.2 was downloaded to scratch without global installation. npm integrity, native archive SHA-256 and native code signature checks passed. The native binary's `--help` ran under a temporary HOME. No CLI login or authenticated account export was executed.

The official help defines `--list` for cross-directory/device unarchived sessions and `--export <conversation-id>` as read-only main-history export yielding `[{query,response}]` JSON.

Static export implementation inspection shows paging, filtering hidden messages/threads, and projection into question/answer text, including some tool display text while excluding thinking. This is useful supported-source evidence, not a complete raw-tool/media/environment archive. Whether the authenticated CLI lists and exports the exact desktop Work sample still requires an account-level comparison.

**[proposed]** Prefer a supported reader if its coverage satisfies the contract. Do not make installing or verifying the CLI an unnecessary gate for the already demonstrated source path, and do not discard raw evidence merely to fit the CLI's text projection. Record which reader produced an observation and its losses.

References:

- [Official CLI quick start](https://www.doubao.com/work/docs/zh-cn/articles/218099810377-cli-quick-start)
- [Official CLI changelog](https://www.doubao.com/work/docs/zh-cn/articles/571688244493-cli-changelog)

## 6. Native import remains unresolved

Server participation in creating identities and pulling history is observed. It does not by itself prove the server is the sole authority or establish conflict resolution with local caches.

A `/im/message/share/continue_chat` route exists. Continuing a server-side shared conversation is not proof that arbitrary external history can be accepted. No general history-ingestion contract was established or exercised.

The identified AgentInfra interfaces concern instances, tools, shell/process tasks and files. Terms such as ShellRuntimeSession, search session and temporary export refer to those domains; they do not establish conversation import. Native tasks explicitly associate task ID, reply message ID and conversation ID, which must remain distinct.

Do not edit local encrypted message databases expecting cloud history or future model context to follow. A native-import claim requires a disposable authorized experiment showing new native history visible, retained after restart and used by a subsequent response. No such Doubao experiment has passed yet.

## 7. Proposed source adapter work

| Stage | Existing agit boundary | Acceptance |
|---|---|---|
| Identity and discovery | Runtime registry, `Adapter::sessions_for`, `all_sessions`, explicit lookup | Select exact authorized native identity and project association; distinguish unavailable from absent; never merge accounts or sessions by title |
| Capture | `lookup_native_readonly`, `snapshot_native_readonly`, `read_native_bytes_at` | Bounded native structured observation with pagination/body completion and explicit losses; authenticate through a supported account integration rather than copying credentials |
| Native representation | Raw record carrier and `record_identity`/`record_group` | Preserve conversation/section/thread/message IDs, blocks, patches, finish and revision fields; distinguish main history from trajectory evidence |
| Parsing and details | Session/Event, turn boundaries, raw coordinates, ToolDetails | Correct roles/order, tool ID pairing, absent versus empty output, unfinished and interrupted states; no duplicate turns from overlapping sources |
| Resources | Existing native snapshot/media mechanisms where suitable | Content-addressed actual bytes, source association and explicit missing-resource states; resource retrieval cannot silently exceed the selected scope |
| Publication | `publication_records`, privacy projection and detail rendering | Separate user conversation from request snapshots, local permissions and private metadata; protect all native fields including unrecognized blocks |
| Archive | Native archive/revision handling | Preserve observations and revisions; no unproven append-only or timestamp-only ordering assumptions |
| Delivery | Doctor/capability reporting and shared parser consumers | Source-only declaration, truthful coverage, terminal/web agreement through shared parsing; no duplicate backend parser |

A network-backed desktop source may not fit every current local-file discovery assumption. Inspect actual interfaces before coding and scope any required API extension explicitly. Do not silently start a debugger, quit the user's application or create a long-lived account-access service during ordinary scans.

## 8. Remaining validation and release criteria

Already exercised: real selected-account history reads, real pagination with exact baseline comparison, real body readback, copied-cache inspection, source/trajectory association, tool pairing, generated resource bytes, offline archive hashes, restart retention in one sample, and temporary-access cleanup.

Still needed before full source fidelity is claimed:

- actual lazy placeholder followed by full retrieval;
- thread/section, regenerate/edit/delete and compaction semantics;
- uploaded user attachment with independent source-file hash comparison;
- trajectory retention/truncation and multiple agents across tasks;
- stable supported authorization/transport and version routing;
- huge-history budgets and interrupted-read behavior;
- raw-detail and publication protection against synthetic private context;
- representative end-to-end AgentGit capture/conversion, then downstream shared-parser delivery.

Native import and environment restoration remain separate unverified capabilities. Uploaded-attachment testing is deferred for lack of a user-selected sample, not counted as passed.

The [synthetic acceptance scenario](samples/doubao/acceptance-scenario.json) captures the intended source contracts and pending cases. It is neither a native API payload nor a real transcript fixture. Raw messages, private IDs, user paths, account configuration, signed resource links, runtime archives and debugger probes remain outside Git. Exploratory probes do not add mandatory CI jobs.
