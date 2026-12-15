---
name: agit-resume
description: Strictly resume a writable session branch.
---

# agit resume

## Purpose

Continue the current head of an existing branch. It does not turn a tag, historical commit, sealed branch, or someone else's branch into a new line; use `fork` or `run` for those cases.

For a saved Antigravity CLI branch, use `agit resume owner/repo@branch --as agy`.
If the original local conversation still matches the saved branch, this reopens it. On a second
device where no local session holds the branch, run `agit setup --runtime agy`
and `agit clone owner/repo` first. AgentGit opens a new native conversation with the saved history as context;
subsequent turns continue the same AGit branch. This does not copy the native ID.

The same handoff works from other runtimes, including Antigravity IDE.
It passes text from the saved VIEW through SessionStart, not native tool state.
If another conversation holds the branch, fork it first with
`agit fork owner/repo@branch -b next`, then `agit resume owner/repo@next --as agy`.
The handoff cannot carry a recovered private snapshot or system notice.

If you renamed the original folder, pass `--cwd <new-folder>` or use the native
`agy --conversation <id>` there. New turns are saved on the original local
branch but do not upload automatically, even if you turn on the renamed folder.

## Synopsis

```bash
agit resume [branch|@] [options]
```

With no target at a terminal, this opens a session picker; choosing one hands the terminal to the runtime and takes it back when that exits. It stays text in pipes, in CI, and inside an agent session. Bare `agit` is the same thing.

The picker groups branches with the same recorded code repository across forge SSH and HTTPS
remote spellings. Repository paths remain case-sensitive, and custom service ports remain distinct.
Home-relative SSH paths outside the `git` service account and explicitly named SSH homes retain
their login and literal path identity.
This grouping offers candidates; it does not select a session target.

## Options

| Option | Meaning |
|---|---|
| `[branch|@]` | Explicit owner/repo@branch, or a branch in the repo supplied through `AGIT_SESSION`; `@` requires `AGIT_SESSION`. Omitted targets open an interactive picker |
| `--as <runtime>` | Runtime to open it in; without it, the runtime that recorded its latest turn (`runtime.default` applies only to new sessions) |
| `--cwd <dir>` | Runtime working directory; without it, the folder the session last ran in (from another worktree of that repository, a terminal asks, here first) |
| `--no-launch` | Resolve/materialize without starting |
| `--force` | Explicitly replace local active claims; known unintegrated tracking history still refuses |
| `--register-images` | Explicit experimental online registration of user PNGs with `--as trae` or `--as trae-cn`; temporarily starts the stopped target app, uploads through its account, closes it, then installs history |
| `--tui` / `--no-tui` | Force or forbid the full-screen interface. `--tui` overrides the agent-session check but not `--json` / `-q` / `-y` |
| `-y/--yes`, `-q/--quiet`, `-C/--directory`, `--no-color` | Common options; global `--json` emits the unified CLI JSON envelope |

`--register-images` requires macOS, Node.js 22 or newer, a supported installed Trae build, a logged-in target account, and a native destination project already opened once in that product. Quit the target application first; the bridge never closes an existing running editor. The tested builds are Trae 3.6.24 and Trae CN 3.4.35; the checked CN 3.4.32 client build is also admitted. The online prepare phase uses a temporary loopback debugging transport to the native upload-only API; it sends no model request. Even with `--no-launch`, that phase starts and closes a dedicated native window. No credentials are exported from the editor.

Private per-image registration journals under `AGIT_HOME/trae-image-registrations/` bind the source, target product, directory, account fingerprint and content digests. Completed registrations can be reused, but an uncertain upload or installation stops for inspection rather than uploading or installing again. Do not delete the journal just to bypass that refusal: first inspect the recorded native session ID and resources. Registration does not make cross-runtime conversion lossless, and it does not enable audio, video or tool-returned images.

Preparing the same branch tip, runtime, and directory again reuses the existing runtime session when its recorded baseline remains valid. Without `--force`, a materialized instance whose branch advanced is superseded only when its recorded baseline proves that no new content exists; otherwise resume refuses before creating another writer.

After `privacy unlock`, resume installs the original private VIEW through the ordinary runtime
installer. Same-runtime history retains native roles, models, tool records and other native fields;
cross-runtime conversion uses the usual loss warnings. Uncontinued legacy quoted recoveries are
rebuilt from the verified cache, preserving the old transcript and recording its replacement.
Legacy recoveries with new conversation must be committed before automatic replacement.

If an encrypted snapshot needs recovery, resume requests its exact content key using the signed-in
account, verifies the publication bindings, and installs the original context locally. Access requires
current membership and a snapshot entitlement. To recover separately, use `agit privacy unlock`
on the execution machine as described in [privacy](privacy.md). Continuation retains the session owner.

Instance ownership is scoped to the selected local AgentGit store (`AGIT_HOME`, default `~/.agit`). New claims in `store/<runtime>/<native-id>.json` bind the native session to its owner/repository and branch; materialized claims also record the baseline used to detect unsettled content. Resume rechecks active claims and the selected branch head under local locks. Separate stores have separate claims, even on the same machine. A serialized `runtime_instances` field is retained for compatibility, but is not populated as an active registry or consulted for ownership.

Resume can prepare locally available history offline and does not acquire a Hub branch lease. It cannot establish whether another machine is still running the same branch. If machines advance independently, reconcile the histories explicitly with merge or fork. `--force` deliberately replaces local active claims even when their transcripts cannot be proven settled; it leaves those transcripts available for recovery. It cannot revoke an instance on another machine, and the selected branch and tracking-history checks still apply. Remote Control operates through the connected machine's daemon and does not turn this local claim mechanism into a global branch lease.

Resume checks the tracking ref configured for the explicitly selected branch, even when the primary checkout is on another branch. The tracking check uses only local objects and does not fetch updates; absent tracking refs are allowed. A known tracking tip must already be an ancestor of the local tip; remote advances and divergence refuse both native reuse and materialization, including `--force`. Tracking identity and tip changes across confirmation prompts also require a retry.

The refusal prints a manual merge command for that exact known tracking version and selected branch. It does not assume the remote is `origin` or that its branch has the same name. Add `--dry-run` instead of `--manual` to inspect the graph without opening a merge transaction. On Windows, copy the printed command into PowerShell.

## Examples

When both Git snapshots are available, different states or an uncertain worktree comparison require a decision.
Without an interactive terminal it reports the states and choices on stderr and exits with
code `8` before native session reuse or materialization. Use a terminal to choose whether to
inject an environment notice, or pass `--yes` to continue without that notice.

```bash
agit resume szh/p1@feature-a
agit resume szh/p1@feature-a --as codex --cwd ~/Projects/p1
agit resume szh/p1@handoff --no-launch --json
```

On failure, run `agit status` to check `AGIT_SESSION`, sealing, and the real ref.

Agent and script calls use `--no-launch --json` to prepare a runtime without
starting a nested TUI. Preparation may write a native transcript, session claim,
and shared memory files. Use `agit show szh/p1@handoff --json` or
`agit view szh/p1@handoff --json` for read-only inspection.

Without a target, `resume` offers the candidates it finds; when there is no terminal to choose with, it lists them on stderr and exits 8 — name the branch instead. A branch whose history contains a `revert`, `cherry-pick`, or `merge` is always materialized from its head VIEW rather than reusing the native session, because those commits change what the agent should see without changing the underlying log.

Turn commits record a compact `cwd_state` Git summary: origin, HEAD, branch, staged/unstaged/untracked/conflict counts, and a status digest. Before launching either resume path, AgentGit compares that summary with the selected cwd. Different or uncertain comparable states require the choice described above. Selecting the environment notice appends it to Claude system instructions. `--yes` continues without that CLI notice; a non-Git directory warns and continues. AgentGit does not override configured Codex developer instructions or invent a user message. No code files are checked out or restored. Older sessions without a saved summary remain resumable. Matching status counts and digests do not prove that uncommitted file contents match; inspect the current checkout before relying on earlier code changes.
