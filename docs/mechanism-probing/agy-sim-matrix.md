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
