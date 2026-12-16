# Doubao Work source MVP specification

Status: slice A is implemented in this worktree; validation results are reported with delivery. The [offline source guide](doubao-work-offline.md) defines the implemented file contract. Slice B and live desktop transport remain proposed. Scope is one selected conversation exported from Doubao into AgentGit. Research evidence and its limits are in [the storage report](doubao-work-format.md).

## 1. User contract

A user selects one Doubao Work conversation, captures its readable main history and available execution evidence, and records it in an explicitly selected AgentGit repository/branch. The user can inspect the history and tool details and convert it through existing supported target runtimes with an explicit loss report.

The MVP does not install history back into Doubao, restore live execution environments, scan all account conversations, or promise every attachment/thread/version is present. The registered runtime identity is `doubao-work` with `Capability::ImportOnly`; the implemented offline input contract is documented separately. This means import *into AgentGit*, not import into Doubao.

No new service, environment variable, database schema migration or backend parser is required by this specification. The source integrates with existing Adapter, Link, evidence storage, publication and rendering paths. A library dependency bump in backend is separate delivery after the shared parser is validated.

## 2. Delivery slices

| Slice | Required result | Deliberate boundary |
|---|---|---|
| A: offline source | Load one private versioned export bundle, validate identity/coverage/resources, parse and record into AgentGit, inspect details and use an existing cross-runtime conversion path | No network, application restart, browser debug connection or native store writes |
| B: explicit desktop capture | Read one selected conversation through a user-provided temporary loopback application endpoint and produce the same validated bundle consumed by A | Opt-in experimental transport; no debugger discovery, launch, configuration or persistent control service |

Slice A is the first implementation checkpoint. It consumes raw structured research output through a validated packaging boundary; a question/answer Markdown or official CLI text projection is not silently treated as equivalent raw evidence.

Slice B is required before claiming direct desktop capture in the MVP. Completing A alone must be reported as file-based source import. Neither slice claims a vendor-supported public API. Further platform support requires independent evidence.

Slice A uses `agit import --bundle <directory> --from doubao-work --into <owner/repo@branch> --independent`. Other capture operations in this document remain proposed.

## 3. Input selection and authorization

- Require an exact native conversation ID and an explicit capture source. Do not select by title, newest modification time, active-window guess or first result.
- For the first slice, source identity comes from a private capture manifest with product, source instance, account scope and native conversation ID. It must never be assembled by reading credential stores.
- A capture source identifier is an opaque local provenance value, not a token and not proof of account authorization. Its agreement across records must be checked; authorization for B comes from the already logged-in application and the explicit capture action.
- Native identity remains distinct from the AgentGit branch session identity. Existing Link/store routing must preserve source-instance/account qualification; if `(runtime, native ID)` alone cannot prevent collisions, resolve that in the source binding before offering adoption. Do not broaden the Codex-specific RC registry implicitly.
- Associate a source with a project only from recorded native association or explicit user binding. A bind does not rewrite the source's historical cwd as if it had been recorded there.
- Require the destination repository/branch through the existing import/placement workflow. Do not infer ownership from the application account or adopt unrelated sessions automatically.

## 4. Experimental desktop transport

B connects only to a user-supplied loopback endpoint with a bounded lifetime. Validate both the HTTP discovery endpoint and returned debugger WebSocket authority. Reject non-loopback targets, redirected discovery, embedded URL credentials and unrecognized application/page/version profiles. Do not enumerate or read unrelated chat bodies.

Normal `scan`, `status`, `doctor` and offline bundle inspection must not start a debugger, quit/restart Doubao, open ports, send chat prompts, load cloud history or copy login data. Explicit desktop capture is the only operation allowed to issue history requests.

Use the application's initialized request client. Do not extract, print, persist or replay its cookies, headers, signing material or credentials. A missing login/client/module is an actionable unavailable error, never an empty conversation or a stale-cache success.

The research client proved internal module access on desktop 2.39.20. Module names are a version-specific profile, not a format-independent promise. Reject an unsupported profile before any history request. Do not patch application files or disable its policies to make a profile match.

The first capture reads only the main-chain paging and full-message-body endpoints identified by research. No sending, creating, editing, deleting, sharing, marking read or model/tool execution calls are permitted. Native reads may refresh application caches; disclose that behavior.

Disconnect on success, error, timeout or cancellation, remove probe-owned page state and release streams. Do not kill a user's application or close a user-owned endpoint automatically. If capture itself introduces no debugger endpoint, it must not claim to have closed that endpoint; report remaining user cleanup separately.

## 5. Versioned bundle and native records

Use a private manifest and deterministic native JSONL plus content-addressed resource files. This is an AgentGit research/source format, not a Doubao native import format. The [semantic scenario](samples/doubao/acceptance-scenario.json) is an acceptance description, not a serialized bundle.

The format must carry:

| Part | Required information |
|---|---|
| Manifest | Format version, reader/application profile, source scope, exact native identity, observation bounds, record/resource digests, capture limits and coverage |
| Main history | Original message envelope, conversation/section/thread/message identities, native order, reply relationships, versions/status, regeneration and visibility fields |
| Full message bodies | Raw resolved body and original placeholder linkage, including completion evidence; retain the original page observations |
| Trajectory evidence | Explicit native conversation association, agent identity, original message/tool records, call/result IDs and capture time/digest |
| Resources | Original owner/reference, actual byte length, content hash, relative bundle location, declared/validated type and acquisition outcome |
| Coverage | Separate states for main paging, lazy-body completion, trajectory presence, threads/sections, attachments and environment inventory |

Retain native fields instead of reducing the archive to the Session/Event projection. A capture codec must preserve relevant JavaScript distinctions such as undefined versus null and non-finite numbers, with an unambiguous escaped encoding and a format version. Slice A accepts JSON values only and preserves exact source-file bytes as private evidence; it does not deserialize a JavaScript snapshot. Research `$v8_type`/`$javascript` annotations are not already a proven reversible codec; pin a synthetic collision/round-trip assertion before using them as a maintained format.

Do not include credentials or permission grants as bundle resources. Native source fields may nevertheless contain sensitive configuration, signed URLs or personal data; they remain private inputs subject to existing protection before publication. A locally produced bundle is not automatically sanitized or trustworthy.

Untrusted manifests cannot supply executable SQL, scripts, shell commands or arbitrary host file paths for import. Use a data-only schema and reject path traversal, links, duplicate entries, missing bytes, hash/size mismatches, identity mismatches and unsupported mandatory records before creating a Link or publishing a cache.

## 6. Capture and completion

Read advancing native cursors until the server explicitly ends main-chain pagination. Refuse cursor loops, unsafe numeric conversion, budget exhaustion, unknown response structure, cross-conversation rows or conflicting repeated message observations. An empty result requires explicit server completion rather than a transport error.

Resolve every encountered lazy main message. Stream completion requires a full-message terminal response or an explicitly completed chunk stream with matching ownership. Closing before completion is an error. Preserve original raw pages and resolved bodies separately. Numeric indexes must retain precision and follow native order, not fetch order or timestamps alone.

For a finished source import, main-chain pagination and all encountered lazy bodies must pass. Partial request-cache fragments remain research diagnostics and cannot be adopted as completed sessions. Unknown extra block kinds remain protected raw evidence and must not silently count as ordinary conversation, successful tools or bookkeeping.

The captured main chain is the observed visible history, not a server-wide atomic snapshot or an archive of deleted/hidden alternatives. Surface that coverage without rejecting every useful observation. If nested threads/sections are referenced but unsupported, report the missing coverage; do not flatten or claim them captured.

Reuse the existing capture budgets rather than adding a required configuration variable. Apply independent bounds to pages, rows, raw/decoded bytes, resources, per-request duration and total capture. Release work on cancellation. Do not automatically retry authentication or schema failures. Choose any transient read retry policy only after checking the actual client behavior.

## 7. Trajectory, resources and repeated observations

Trajectory is optional evidence, never a mandatory substitute for the main history. Include it only when its native conversation association is established and read consistently. Retain original agent/user/tool records but do not append their user messages to main conversation turns. Pair results by call ID and preserve unavailable output separately from successful empty output. Missing, truncated or cleaned trajectories produce explicit coverage states.

Resource collection is optional in the first checkpoint. Include selected generated files or tool images only with verified ownership, actual bytes and hashes. Never scan arbitrary paths or authorize a URL merely because it appears in model/tool output. Use existing resource policies for path scope, links, redirects, MIME and size limits. User-uploaded attachment fidelity remains unsupported until a source-file comparison passes.

Do not export process memory, shell state, grants, credentials or runtime binaries under an environment-restore label. Sanitized environment version/fingerprint inventory may be diagnostic only and must retain an unknown conversation association if that is all the evidence supports.

For A, offline bundles are immutable observations and can be recorded as explicit versions. For B, reread the selected source whenever a fresh observation is requested; cached exports never become proof of current source state. Before wiring repeated native observations into ongoing settlement, verify the archive's revision contract using stable native identities. Do not feed mutable cloud history to a byte-prefix append-only path or repurpose OpenCode-specific record kinds. Defer ongoing synchronization if the existing generic contract cannot express it safely.

## 8. Parsing, protection and user-visible output

Produce Session/Event from the validated source, retain raw coordinates for tool and block details, and reuse existing turn normalization and cross-runtime conversion. Main user requests, assistant intermediate content, terminal state, retry/regen, tools and control context must be classified deliberately. Preserve unsupported fields as raw evidence with diagnostic coverage; do not invent completion markers.

Register the source in publication classification and privacy projection as well as the adapter registry. Conversation content and request snapshots/permissions are different publication classes. Apply synthetic private-value tests to native nested blocks, tool arguments/results and URLs. Unknown shapes must not bypass scanning or disappear as a supposedly empty session.

A successful operation reports the destination, native source reference, observed turn/message counts and coverage/losses. Show missing attachments/trajectory/threads explicitly. Failure must identify the relevant boundary without printing private bodies or authentication values. `--as doubao-work` refuses before writing native state.

Terminal and web views use shared parsing. Backend delivery requires an explicit shared-crate revision update after library validation; no second backend parser is part of this work.

## 9. Acceptance scenarios

| ID | Given / when | Required outcome |
|---|---|---|
| S1 | A data-only synthetic bundle with main messages, one paired tool and a hashed resource is imported into an explicit destination | Saved evidence, correct user turns, inspectable raw tool arguments/result, verified file bytes and visible coverage; source files unchanged |
| S2 | That saved source is converted through an existing supported target adapter | Actual rendered history includes user/assistant context and supported tool detail; loss reporting is accurate; no claim of replayed tools or complete environment restoration |
| S3 | B reads one selected finished conversation using small pages and then a larger-page baseline | Same ordered native IDs/indexes/content; explicit final server pagination; no other chat bodies or write requests |
| S4 | An encountered lazy body streams normally or ends early | Completed body is matched and retained; early close/timeout/ownership mismatch fails with no successful adopted observation |
| S5 | A manifest/resource is altered, a path escapes, native scope conflicts, or capture exceeds a bound | Refuse before persistent adoption/cache publication; existing links/history untouched; probe/streams disconnected |
| S6 | Trajectory is absent, output is missing, a block is unknown or a thread/uploaded attachment is unsupported | Coverage and raw evidence remain honest; no duplicate user turns, fabricated empty outputs or full-fidelity claim |
| S7 | A read is repeated, revised or canceled | Immutable observations remain independently inspectable; revised source does not masquerade as append-only growth; cancellation leaves no completed partial capture |
| S8 | A normal listing/status operation runs or Doubao is selected as a restore target | No application restart/debugger/network side effects; target restore fails before any native write |

S1/S2 are the first implementation gate; S3-S8 apply as their behavior becomes reachable. Existing research already supports one real S3 and full-body retrieval, but not the complete maintained adapter contract. Use one representative end-to-end check and focused failure-boundary tests, not a broad product/version matrix.

## 10. Implementation order and completion

1. Define the data-only bundle codec, validation and pure parser; run S1 and publication/detail boundaries with synthetic fixtures.
2. Wire source registry, explicit file adoption and existing target conversion; complete S2 and source-only rejection.
3. Add the explicit desktop transport/profile and source-qualified routing; verify S3/S4/S5/S8 with bounded cleanup.
4. Integrate optional trajectory/resources and revision-aware observations only as supported; exercise S6/S7 and document exclusions.
5. Run applicable repository CI lint/build/test commands for changed code, including portable library checks. Perform one authorized native-source capture and compare terminal details. Backend pin/update follows separately.

Before implementation starts, the export-only scope and explicit endpoint behavior above are the defaults. If an interface, identity boundary or client contract contradicts these defaults, report the concrete mismatch and revise this specification before widening side effects or scope.

Definition of done: a selected validated source can enter AgentGit, preserve useful native evidence, be inspected and converted through a supported target, and truthfully report what was not captured. File-based import and direct desktop capture must be reported separately. No native Doubao import or complete execution-environment claim is included.
