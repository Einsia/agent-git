---
name: agit-doctor
description: Diagnose AgentGit local storage, runtime integrations, and optional backend connectivity.
---

# agit doctor

For Antigravity CLI (`agy`), the `runtime antigravity-cli` row reports whether
`agy` is on PATH. Its `local resume` label refers to reopening the original
native conversation. On another device, [resume](resume.md) uses saved context
in a new agy conversation instead. This row does not verify an upload.

For Antigravity IDE and Antigravity 2.0 (`antigravity-ide`), the runtime row is
`read-only` (`ImportOnly`) and covers transcripts under
`~/.gemini/antigravity-ide/` and `~/.gemini/antigravity/`.

## Synopsis

```bash
agit doctor [--repo <owner/repo>] [--check-backend] [--deep]
agit doctor --repair-worktrees <owner/repo>
agit doctor --storage <AGIT_HOME>
```

## Options

| Option | Meaning |
|---|---|
| `--repo <owner/repo>` | Inspect only this local repository and its fully matching adopted-session claims |
| `--check-backend` | Also check Hub/backend reachability and configuration |
| `--deep` | Also read every session branch's saved LOG and VIEW to check that the VIEW references only events the LOG has, and inspect committed session integrity throughout locally reachable history. Without it doctor reads each branch's metadata and the live transcripts on this computer, compares no VIEW with its LOG, walks no committed history, and says so |
| `--repair-worktrees <owner/repo>` | Move this repository's worktrees that sit in another repository's place into its own, relinked |
| `--storage <AGIT_HOME>` | Count filesystem metadata under this explicitly named Agit home; cannot be combined with other doctor modes |
| `-y/--yes`, `-q/--quiet`, `-C/--directory`, `--no-color` | Common options; global `--json` emits the unified CLI JSON envelope |

## Examples

```bash
agit doctor
agit doctor --repo alice/research
agit doctor --check-backend
agit doctor --repo alice/research --deep
```

The report diagnoses problems; it does not automatically create branches or rewrite history. Follow its suggested `setup`, `login`, or explicit `new`/`import` actions.

For disk attribution, use `agit doctor --storage "$HOME/.agit"`, or name a different
Agit home explicitly. This mode does not infer its scope from configuration. It reads directory
entries and filesystem metadata only: no transcript, key, payload, Git configuration or `.git`
pointer contents, and no Git process, telemetry, setup, migration, recovery or update check.
It reports separate categories for original objects, checkouts, publication stores, recovered
originals, LFS, runtime caches and other state. Unrecognized paths are `unclassified`.

Logical bytes count unique regular files. Allocated bytes also include directories and are
unknown on platforms where the scanner cannot obtain allocation information. Hardlinks count
once in `shared_hardlinks`; filesystem clones and shared extents can still overlap. Neither metric
is an estimate of reclaimable space. Nested publication stores are counted in their own category,
not again as original Git objects. Category names describe paths, not whether data is disposable.

The scan refuses symlink or reparse-point ancestors and does not follow links or cross volumes.
Use the real local directory path. External LFS storage and native runtime homes are excluded;
they are not discovered by reading configuration or links. Unreadable entries, skipped links,
special files, concurrent directory replacements or traversal limits make the result incomplete
and return a precondition exit. Byte counts are observed subtotals, not a consistent filesystem
snapshot. `--json` includes `complete`, `gaps`, category counters and nullable allocation values
inside the standard CLI envelope. A missing root is incomplete, not an empty installation.

Checkouts pinned to another Hub are reported with both addresses and an explicit cross-Hub
delivery command. The command selects the recorded source Hub and retains the Agit home, so
copying it while the current Hub is already the destination still selects distinct source and
destination Hubs. Review the saved branches before delivering them. Doctor does not change pins,
remotes, or publication records. Only discard a local copy when its work is no longer needed;
`agit repo delete OWNER/REPO --local` leaves the remote untouched, while omitting `--local`
deletes the remote repository.

`--repo` requires an explicit complete owner and repository name, without a branch or selector. The repository must already exist locally; a missing repository is a reference error. The option does not infer an owner from authentication, workspace context, or an incomplete claim. Repository integrity checks include its registered worktrees. Other repositories are excluded from the integrity report, and their native transcripts are not opened. Runtime, skill, authentication, Git, and keystore diagnostics remain global.

Doctor does not run startup migration or the automatic upgrade network check. It refuses pending recovery without consuming that evidence or repairing storage, and says which case it is: another agit command still running (run doctor again when it has finished), or one that stopped before it finished (`agit config --list` finishes it and uploads nothing). Doctor creates no file to tell the two apart. With `--repo`, this includes the selected repository's checkout aliases and legacy recovery evidence. Global recovery records are inspected for repository identity; records belonging to other repositories are then skipped. Recovery evidence whose repository cannot be identified also blocks scoped inspection. `--check-backend` remains an explicit request for a network connectivity check.

A repository Git can't inspect (a worktree whose storage Git can't find, say) doesn't stop doctor. It is a finding that names the repository, the worktree and what Git said, and the other checks run. `agit status` and the bare `agit` overview leave such a repository out, with a note, when the current folder's conversations don't go to it, and stop when they do. When the worktree sits in another repository's place, as one a checkout left behind when an older agit moved it, the finding gives `agit doctor --repair-worktrees <owner/repo>`. That command moves each such worktree into the repository's own place and relinks it there. It only moves, sends nothing to the Hub, and moves nothing when a place is already taken.

Live transcript comparison uses each active claim's recorded owner, repository, and local branch. A repository with the same name under another owner, a matching tag, and uncommitted worktree changes do not replace that evidence. Missing identity, missing files, unreadable storage, and incomplete native records are reported as unavailable.

Native transcripts and committed LOG content are compared using the same snapshot of the repository's existing secret mappings. Missing mappings for protected content make the comparison unavailable. A transcript created by `resume` is compared with its own recorded byte baseline and digest, because another runtime can remint the restored history. The report distinguishes unchanged content, appended content, truncation, and rewriting. Missing or changed branch-tip evidence is reported separately from baseline integrity. Superseded claims are excluded.

These comparisons do not learn secret mappings, write dictionary files, or alter claims. Before repairing a truncated or rewritten transcript, inspect the explicit recorded branch and the native transcript, then choose an explicit import or fork.

The sign-in row checks the selected Hub's local access and refresh expiry independently. Expired access with an unexpired refresh token can be renewed by a later authenticated request. An expired refresh token prevents renewal even while access has not expired. Unreadable expiry timestamps are reported as unknown. Local expiry is not proof that the Hub still accepts a credential; `agit whoami --check` requests that online verification explicitly. The local expiry check does not refresh credentials or send a token.

Local merge diagnostics inspect the selected repositories' shared Git-directory transaction records without modifying them. They distinguish an open transaction, a missing or moved target, an unavailable or moved local source, malformed records, and inspection limits. A historical source selector or a source in another repository is explicitly qualified when it is not re-evaluated. Transaction age and leftover lock filenames do not establish staleness. Valid records receive an explicit `merge --into ... --status` command; malformed records must be preserved for recovery because the existing merge commands cannot deserialize them either. Doctor never aborts a merge or deletes a lock.

`--deep` freezes local branch, remote-tracking, tag, and HEAD references to commit IDs, then checks their reachable history including merge parents. Each committed session snapshot is validated using its own layout, LOG, event objects, and VIEW. File-line snapshots and ancestry before any line declaration are identified separately. A healthy tip or dirty worktree cannot hide a damaged historical VIEW. Findings name the exact commit and a corresponding frozen ref.

History inspection reads local objects without fetching missing promisor data or honoring replacement objects. Missing objects, unavailable ancestry, invalid refs, and resource limits produce an explicit incomplete report. Work is bounded by root count, commit count, object reads, object bytes, expanded sequence size, and retained findings; reaching a bound is not proof that the remaining history is sound. This checks reachable AgentGit snapshots, not unreachable Git objects or reflog-only history. Ordinary committed snapshot reads use the same bounded local object reader.

Older Git versions remain supported through checked worktree registration records. If a registered path contains line breaks that their output cannot describe unambiguously, inspection reports unavailable; use Git 2.36 or newer to inspect such paths. Duplicate branch registrations retain the primary worktree's diagnostic priority.

The `mcp claude-code` row reports whether Claude Code loads the agit MCP server in every folder. A missing registration or one registered only for some folders (project-local scope) is fixed with `agit setup --runtime claude-code --mcp`; a folder whose different project-local entry overrides the user one is named with the `claude mcp remove` command to run there.

The `secret keystore` row probes the store `secrets.keystore` selects the way a commit uses it (the OS credential store gets a throwaway entry written, read back and deleted) and unlocks the vault if one exists. A warning there means `agit secrets add` and operations that need existing global rules or an unmigrated dictionary can fail; on a machine with no desktop session, `agit config secrets.keystore file` keeps the key in a private file instead.
