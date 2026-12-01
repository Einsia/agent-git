# Antigravity CLI lifecycle checks

Use two independent user homes and AGit stores on the same Sim Hub account. Never seed the second device with the first device's brain, trajectory, AGit objects or bindings. Read the session ref on the Hub before and after each probe; a model reply or a local commit alone does not establish publication. Use only disposable prompts and workspaces.

| Scenario | Expected behavior and distinguishing evidence |
| --- | --- |
| Switch devices | A saves a distinctive fact. B fetches using only its Hub identity and runs `agit resume --as agy`; the model recalls the fact without seeing it in the new prompt and the new turn reaches the Hub. Test with no native trajectory and again with B's own continued session. Distinguish a new contextual handoff from restoration of the original native ID. |
| Concurrent conversations | Start two real processes in one enabled folder. Distinct IDs and replies reach distinct Hub branches without crossing prompts. |
| Killed process | Interrupt a running conversation, then resume its native ID. Do not fabricate a reply to an unfinished prompt. Completed, durable turns should be settled exactly once. |
| Offline publication | Make only the test client's Hub unavailable for a completed turn. Restore connectivity; a later turn must publish both in order without manual saving. |
| Native resume | Use `agy --conversation` for the next prompt; the native ID and AGit branch remain stable and the Hub tip advances. |
| Long history and compaction | Establish an early fact, grow history, trigger native context compaction and verify a checkpoint. Continue and compare prior saved turns and the new reply. Disk metadata compaction alone is not evidence of context compaction. |
| Upgrade | Create a native conversation with 0.2.68 installed. Upgrade, run setup twice and continue it; verify the existing history, one AGit hook group and no duplicate turns. |
| Saving disabled | A completed reply can exist in agy's native store. There must be no new AGit branch or Hub ref for it. |
| Subdirectory | Run inside a child of an enabled project; check the owning folder and branch, not just the existence of a save. |
| Renamed folder | Move a disposable workspace, resume and inspect binding resolution. Do not silently attach the session to an unrelated project at the former path. |

Classify a failure at the first observable boundary: trajectory or checkpoint creation belongs to agy; folder binding, historical context handoff, settlement and retry belong to AGit; a valid uploaded history missing from Hub views belongs to Hub. A missing native trajectory rules out local-ID resume, not all forms of cross-device continuation.

## Sim baseline, December 1, 2026

The Linux ARM64 binary from main job #202458 identified itself as `0.2.69-dev+194c52861516`. Its SHA-256 was `6481815037e0b7f3e0c17d1d54f27c4b82db50a63020db443f418839a59f1f85`. The native CLI was agy 1.5.20. All markers below are synthetic. These are observations of that binary, not verification of a subsequent fix.

| Probe | Observed result |
| --- | --- |
| Concurrent conversations and native resume | Separate native UUIDs answered `orchid-592.` and `topaz-592.` in the same folder. Their native resumes answered `orchid-592. amber` and `topaz-592. jade`. The first readback was empty; one publication reported a database conflict. Subsequent stops produced separate Hub refs, including `5b22a728cefd` and `fe66aacaa85a`. This does not establish reliable first-stop publication under concurrency. |
| No native state on B | B reported no conversations, cloned A's willow branch from the Hub (`c0f1d58b9c3b`) and could read its saved VIEW. `agit resume --as agy` refused before launching: the adapter requires the original local trajectory. A scoped experimental SessionStart hook supplied that VIEW as a `userMessage` to a new B conversation. It answered `willow-592 silver` without tools and recorded the injection as `SYSTEM_SDK`, not `USER_EXPLICIT`. The probe was disabled afterwards. It neither restores the original UUID nor establishes publication back to A's branch. |
| Interrupted response | After SIGKILL (exit 137), agy recorded another explicit input before any terminal reply. The resumed reply included `topaz-592. fern` and answered the interrupted question. AGit committed the interrupted prompt separately (`dee374513095`) despite no reply before the next input. |
| Offline and subdirectory | The child folder published to its parent's repository. Blocking only the test client's Hub connection preserved local turn 4 (`3a4b08657a99`, `offline-592.`); the remote stayed at `778ea3511ca8`. Online turn 5 replied `offline-592online`; status showed uploaded and authenticated refs returned `00be2dee7a34`. No manual save or push. |
| Long context | After a 14,550-byte prompt and native `/compact`, the transcript contained a completed system `CHECKPOINT` at step 17. Overlapping processes on this same UUID produced a combined answer and an interrupted caller. A subsequent sequential invocation succeeded and included `lantern-683 maple`. At turn seven local history was `5a04e334cca6`; Hub ref `fd8e730eaae4`. A checkpoint does not prove that AGit selected the checkpoint as its VIEW boundary. |
| Upgrade | With release 0.2.68 installed, agy answered `saffron-592.`. After upgrading, running setup twice installed one handler for each event. The same conversation answered `saffron-592. spruce.`; both turns were committed, and the Hub ref was `6e5b95e596d1`. |
| Disabled folder | `slate-592.` exists in the separate native conversation, but not among the test repository's local session branches or remote refs. |
| Renamed folder | The native ID still recalled `saffron-592. spruce. birch.`. The moved directory reported no bound repository. The prior branch still contained two turns and its Hub ref did not move. Native recall does not relocate AGit's folder registration. |
| Hub readback | The refs endpoint returned HTTP 200. The sessions endpoint with the orchid branch as `ref` returned HTTP 404, `this version has no readable transcript for this session`. This is a separate investigation from the client's local-only resume refusal. |

## Candidate checks on Sim

These checks use a locally built Linux ARM64 candidate, not a main artifact or release. Device B used an independent HOME, AGIT_HOME and workspace, the same Sim Hub account, and no trajectory or link from A. `agy conversations list` reported no conversations. B cloned the selected branch, enabled saving and installed the standard hooks. No test hook supplied the context or saved a turn.

| Probe | Evidence |
| --- | --- |
| First handoff and repeat | `agit resume sim-repro/agy-lifecycle-r592@reply-exactly-willow-592-5b09 --as agy` launched real agy with a prompt on stdin that did not name the marker. B replied `offline-592onlinecopper`. The authenticated ref returned `945390d6f885`, turn 6. Repeating the command reused B's `1fb2cfbc-7433-498b-94f2-9c17afa5200a`, replied `offline-592onlinecopperbronze`, and published turn 7 at `c985f8fe527a` on the original logical session. |
| Fresh-session guard | With candidate SHA-256 `eaa8a876000bc01d727df2ac1010857ee74f9f7f4c32e4f1d7de7f7b4228f714`, B continued A's orchid branch, replied `orchid-592. granite` in a new UUID, and published `d30e43058587` to that same branch. The hook accepts a single launch for the selected folder and tip; a saved VIEW is reference material, not new explicit user input. |
| Concurrent first publication | On the baseline, separate prompts produced `coral-r592-recheck` and `indigo-r592-recheck`; only coral appeared in Hub refs (`a8b1e9e2764d`). The other upload recorded the Hub database-busy response as `other`, with no retry scheduled. On the checked candidate, `glacier592` appeared at `4774510d80b3`; the same contention on `cinder592.` recorded a retryable `hub` failure, and its automatic Stop retry published `8ee090e027d7`. Neither session was resumed or manually pushed. |
| Move and explicitly enable | After `agit on --repo` at the new path, native resume replied `saffron-592. spruce. birch. cedar.`. The original native index still named the old workspace and the Hub still pointed at `6e5b95e596d1`. An `uploaded` status for the previous tip is not evidence for the moved turn. Folder capture must not adopt a conversation on the strength of a reported new path alone. Restore the original folder to continue its recording, or start a fresh conversation in the enabled folder. |

## Renamed folder comparison (ISR-191, December 1, 2026)

Sim ran main `bc9a31e95ad69380f36cb66326554f026a75a84a` (Linux ARM64, job #202714). Each row used its own home, store, private test repository and first-turn marker. The native route used the original runtime ID. The AGit route selected the original branch with `agit resume --cwd "$PWD" --as <runtime>`; a print-mode driver delivered the prompt to the launched runtime. The prompt asked for the seed marker without supplying its value. `off` means the renamed folder had not been enabled, not that someone ran `agit off`. `on` means `agit on --repo` selected the same repository there.

| Runtime and route | Replies: off / on | Original local branch: seed / off / on | Original Sim Hub ref: seed / off / on | Visible notice or limitation |
| --- | --- | --- | --- | --- |
| agy native | `amber626agynativeoff` / `amber626agynativeon` | `182ee1a42fc5` / same / same | `d07f1744c4c1` / same / same | No rename warning in the captured terminal output. |
| agy via AGit | No launch / no launch | `aa602d3a45c8` / same / same | `69f319b01b7c` / same / same | Both commands required the original computer and workspace or another runtime. |
| Claude Code native | `amberoff` / `amberon` (not the seed marker) | `f3ee441c8d7f` / same / same | `0d15135b4899` / same / same | Exit zero and no notice. The replies do not demonstrate recall. |
| Claude Code via AGit | `amber626claudeagitoff` / `amber626claudeagiton` | `c27a11adab84` / `cacefb9e5295` / `faf02803afb6` | `ea19b78a1185` / same / same | First materialized, then reused the session. The terminal reported a pending save; status attributed the withheld upload to an unknown conversation origin. |
| Codex native | `amber626codexnativeoff` / `amber626codexnativeon` | `f82c7a162ebb` / same / same | `4e08f364f0fb` / same / same | Manual seed upload; not an automatic capture control. |
| Codex via AGit | `amber626codexagitoff` / `amber626codexagiton` | `5ecfbf74d42c` / same / same | `f50cff3d838e` / same / same | Manual seed upload; not an automatic capture control. The successful print-mode retry honored the selected working directory and daemon flag. |

The authenticated `GET /api/agents/<slug>/refs` responses contained no new session branch. The local hashes are not expected to equal the published hashes; the comparisons are within each column. Receipts are under `sim-repro:/home/repro/isr191-r626/<runtime>-<route>/check2` (`check4` for the completed Codex AGit retry). They include the local ref listing, full Hub branch names and hashes, process output, exit status, and folder overview. The first driver's immediate `seed-hub` snapshots preceded the asynchronous publication of the four Claude Code and agy seeds.

### Automatic seed control

All six routes ran again with main `bc4d45cea9c7100f960b04153c972e74d9ed9bea`, Linux ARM64 job #202784. Each isolated Codex profile trusted only the installed binary's SessionStart and Stop commands; `hooks/list` returned `trusted` for both. Every route read its own automatically uploaded seed from the Sim Hub before renaming. No route used `agit save` or `agit push`.

| Runtime and route | Recall: off / on | Original local branch: seed / off / on | Sim Hub ref throughout | Terminal |
| --- | --- | --- | --- | --- |
| Codex native | yes / yes | `fef2735bc83f` / `722804545c97` / `9859102c3ebd` | `2a1586bd26d6` | Both hooks completed; no rename notice. Local settlement was asynchronous. |
| Codex via AGit | yes / yes | `2261ff17cd94` / `b1942cda001d` / `9c48336fd3f2` | `9c6f6c4860b8` | Saved locally; the unknown conversation origin prevents automatic upload. |
| Claude Code native | yes / yes | `af544c0753ad` / same / same | `83851c0cd060` | No rename notice. |
| Claude Code via AGit | yes / yes | `0882fadf4a7c` / `1e70d3fc629f` / `92d84c7d004c` | `2a064bb3c1c2` | Pending save; first materialized, then reused. |
| agy native | yes / yes | `768cf84e2da4` / same / same | `8db5a54392f6` | No rename notice. |
| agy via AGit | no launch / no launch | `6ab510b55242` / same / same | `a9b9ca53c454` | Required the original computer and workspace both times. |

In every repository the authenticated refs endpoint listed only `main` and the original session branch. Receipts: `sim-repro:/home/repro/isr191-control-bc4d/<runtime>-<route>/check`. For native Codex the immediate snapshots lagged; the final branch log contains both prompts in order. Enabling the new folder did not authorize upload of an old conversation in either comparison client. The missing behavior in agy is continuing the selected local conversation and recording subsequent turns locally, not moving a registration or publishing from an unproven origin.

### agy candidate on Sim

The real idle Stop after a rename reported `cwd: old`, `workspacePaths: [old, new]` and the original conversation ID and transcript. The SQLite index still listed only `old`. A single-workspace Stop fixture alone cannot establish this behavior. A moved Stop can settle an existing local claim; neither the second path nor a missing first path establishes a new upload destination.

The Linux ARM64 candidate used for the moved turns had SHA-256 `764b682948951c0b966de9c57942a56a7ad73eb78221c32a7cba804f467845c8`. Both routes recalled their seed off and on, without manual save or push. On the native route the original local branch advanced `b4e8350e8f81` → `83b4d13e575c` → `10872fdddd80`; the Hub stayed at `c4f034158275`. Via AGit it advanced `121886588c29` → `5d40adcd1566` → `442c7433c029`; the Hub stayed at `9e0d3fdb1571`. The native terminal showed the replies but no rename notice. AGit explicitly reported the missing origin and the upload limitation before launch. Full receipts: `sim-repro:/home/repro/isr191-final/agy-{native,agit}/check`. These are candidate results, not post-merge or release receipts.
