# Using agit

A guide for users, organized by **what you want to do** rather than as a command table. Every
section can be typed as written.

Written against `agit 0.9.0` (`agit --version` tells you which one you have). The full flag list
is in `agit <command> --help`; this document covers only the part you reach for most.

## 1. The mental model first

```
agent   = a git repo       lives in ~/.agit/repos/<owner>/<name>
branch  = one session      once a session occupies a branch, that branch never changes hands
commit  = one user turn    you ask, the agent finishes answering: that is one commit
main    = the file line    AGENTS.md, memory/, skills/ — what sessions share
```

This is not a metaphor; underneath it is a real git repo. `agit log` is the history from the
session's point of view, `agit repo path` prints the repo path, and `git log` inside it shows the
same commits.

Two words recur below:

- **settle**: cut "the conversation added since the last record" into turn commits. The command is
  `agit commit`.
- **VIEW**: the context the agent really sees on the next resume. It is derived — when
  `agit revert` takes something out of it, the original record (the log) does not move a byte.

### Select a repository and ref

Use a full target such as `alice/payments@work`, or set
`AGIT_SESSION=alice/payments@work` before using a local ref such as `work` or `main`.
A workspace binding does not select an existing session for these commands.

For an ordinary explicit ref, a missing local branch can resolve to a single matching
remote-tracking branch. Several remotes carrying that name are ambiguous; a local branch
keeps its identity even when its remote counterpart has advanced. A same-named tag or
another matching object can still make an ordinary explicit ref ambiguous.

`@` selects the exact local session branch in `AGIT_SESSION`. If that local branch is missing,
it refuses instead of selecting a tag, remote-tracking ref, or checkout HEAD. Historical
selectors such as `@#2` are applied after capturing that local branch's tip.

Human command results begin with the verified target and how it was selected:

```text
target: alice/payments@work (via AGIT_SESSION)
```

Fully qualified arguments report `explicit arguments`; a local ref whose repository comes
from the environment reports `explicit arguments + AGIT_SESSION`. An explicit picker choice
reports `interactive selection`. Changing directories with `-C` does not select a session.
An unresolved target never receives a notice. Startup diagnostics and
acquisition progress can appear on stderr before the result.

| Output | Target notice |
| --- | --- |
| `commit`, ordinary `log`/`show`/`view`, tag creation, `fork`/`run`/`resume`, memory status/sync | Verified session, branch, native session identity, or immutable history point |
| Branch and tag lists, `log --branches`/`--graph`, selected-repository fetch, repository-wide pull, `scan` | Repository scope; scan covers the repository publish surface even when refs were supplied |
| Branch/tag mutations, selected-branch push/pull | Actual selected refs; push labels the local source refs |
| `diff`, `merge`, `cherry-pick`, `revert` | Labeled endpoints or target and sources on the same line; transaction sources are identified as recorded state |
| `memory distill`, `distill` | Validated source branch and `main` destination |
| File export, PR creation | Validated source; exported bytes and the remote request remain separate from the human result |

JSON envelopes, quiet mode, active full-screen interfaces, hooks and MCP do not receive a new
human target notice. The existing byte outputs of `show --raw`, `show ref:path`, `show ref#n.k`,
stdout export, `diff --files`, working-state `diff`, `memory diff`, and `repo path` stay unchanged.
Global listings, status, search, `fetch --all`, repository administration, and creation/adoption
commands have their own scope or identity reports rather than an implicit session notice.
For merge transaction controls, `recorded-from` describes the source stored in that transaction;
`commit:<sha>` means its repository namespace was not recorded and is not inferred.

## 2. Getting started

### 2.1 Install

```sh
npx -y create-agit@latest            # installs agit, then runs agit setup
# or as a global package (prebuilt binary, no Rust toolchain required):
npm install -g @einsia/agent-git --allow-scripts=@einsia/agent-git
agit --version
```

The global package runs `agit setup` from its install script. If npm skipped that script (npm 12
and later skip a script that has not been allowed), run `agit setup` (2.3) once yourself.

People changing the code install from source:
`git clone https://github.com/Einsia/agent-git && cd agent-git && ./setup.sh`. Both paths install
the same binary.

You also need **git >= 2.28** (repo init uses `git init --initial-branch`). The rest of the
details (musl static linking on Linux, environment variables, platform sub-packages) are in
[`01_setup.md`](01_setup.md) and [`../npm/README.md`](../npm/README.md).

> Do not install `@einsia/agentgit` (no hyphen) — that is the pre-rewrite CLI; its protocol does
> not match.

### 2.2 Sign in

```sh
agit login
```

On a TTY it asks whether to authorize in the browser or use a device code. Where there is no TTY
but someone is watching the output — a container, say — `agit login --device` skips the menu and
goes straight to the device code (it prints a short code you confirm on another device). Fully
unattended CI and agent subprocesses have one path:

```sh
agit login --with-token < token.txt
```

Signing in is not only for push. **Settlement needs an account name**: the commit author and the
`<owner>/` of the repo path both come from the credentials, and neither can be filled in
afterwards. Without a sign-in, `agit commit` refuses outright.

To mark a session offline first, use the `--link-only` of 3.1 below.

### 2.3 Wire up the runtimes (once; after that, forget it)

```sh
agit setup
```

It configures the following integrations for the runtimes installed on this computer: a program
on PATH, or the configuration folder a runtime makes when it first runs. Run it again after
installing another runtime, or use `agit setup --all` to prepare every runtime agit supports.
Repeating setup updates existing managed entries. `agit setup --remove-skill --runtime <runtime>`
turns agit's Skill off for one runtime and keeps it off through later setups and upgrades:

| What        | Where                                              | Effect                                                       |
| ----------- | -------------------------------------------------- | ------------------------------------------------------------ |
| hooks       | `~/.claude/settings.json`, `$CODEX_HOME/hooks.json`, `~/.gemini/config/hooks.json` (Antigravity CLI, IDE and 2.0) | SessionStart registers the session, Stop settles eligible turns |
| skill       | `~/.claude/skills/agit/`, `$CODEX_HOME/skills/agit/`, and so on | teaches the agent the `agit commit --milestone` discipline |
| MCP         | the runtime's MCP config, including Antigravity's shared `~/.gemini/config/mcp_config.json` | the agent can `search` / `show` sessions it can access |
| AGENTS.md   | the current project                                | the project-level rules block                                |

Name the one runtime you use, so no config is written for tools you do not have:

```sh
agit setup --runtime claude-code
agit setup --runtime codex --hooks
agit setup --runtime agy
agit setup --runtime antigravity-ide
cd ~/Projects/payments && agit setup --agents-md     # install just the project-level block
```

Trae and Trae CN use separate global Skill directories. Setup and upgrades manage the
bundle in `~/.trae/skills/agit/` and `~/.trae-cn/skills/agit/`, respectively.
To install the Skill for just one edition, run:

```sh
agit setup --skill --runtime trae
agit setup --skill --runtime trae-cn
```

Doubao Work stores user Skills inside its application profile. Open the app once, then install. On
Windows, setup searches the roaming and local application-data roots. On macOS and Linux it uses
the user application-data root. Existing profiles are discovered by their workspace Skill
directory, and setup does not create a Doubao profile.

```sh
agit setup --skill --runtime doubao-work
```

Claude Desktop imports Skills through its Skills settings. Create a ZIP with the bundled command
references using `agit skill archive "$HOME/Downloads/agit-skill.zip"`, then upload that archive
in Claude's Skills settings. The Skill's command examples require an execution environment with
`agit` on PATH. Claude Desktop refreshes the Skill through its own settings.

With hooks installed, Claude Code, hook-enabled Codex and Antigravity (CLI, IDE and 2.0)
save completed turns in enrolled folders without `agit commit`. Manual settlement stays useful — see the
milestones in 3.2.

Use `agit save <id>` for a conversation listed in the folder. To choose the
destination yourself, run `agit import <id> --from agy --into owner/repo@branch`
for CLI sessions or use `--from antigravity-ide` for IDE and 2.0 sessions.
Choose lineage when prompted, or add `--independent` for a new history.

OpenCode has no hook setting; `agit setup` writes one plugin file instead,
`opencode/plugin/agit.js` in OpenCode's configuration folder (`$XDG_CONFIG_HOME` when that is an
absolute path, `~/.config` otherwise), which OpenCode loads in every folder. `agit project bind
--auto-upload` counts an installed OpenCode as an agent that saves by itself and sets it up. When an OpenCode
conversation goes idle, the plugin starts agit in the background with that conversation's id and
folder and nothing else; OpenCode does not wait for it, and when agit is not installed it does
nothing. setup names the file it wrote (`opencode_plugin` with `--json`), replaces only a file it
wrote itself, and `agit setup --remove-skill --runtime opencode` removes it. A conversation the
plugin ran for uploads at the end of each turn in a folder that uploads by itself, under the same
rules as Claude Code's: conversations from before the folder was turned on, ones you dropped, and
conversations a sub-agent started stay until you save them. `agit doctor` says whether the plugin
is installed and is this agit's.

Codex hook installation is capability-gated by `codex features list`; unsupported installations
are left untouched. Codex treats user hooks as untrusted until they are reviewed, so it asks for
approval before first use or after the installed command changes, and saves nothing until then.
`agit setup`, `agit doctor` and `agit project status` say which AgentGit hooks Codex will not run
yet; approve them in Codex's startup review or in `/hooks`. Cursor has no equivalent "turn
finished" callback; the skill above injects the settlement discipline into the agent, and the
agent types `agit commit` itself at the right moment. OpenCode without the plugin is the same: in
a folder that uploads by itself, an OpenCode conversation goes up when its agent runs
`agit commit` or you run `agit save`, not at the end of each turn; `agit on`, `agit`,
`agit status` and `agit doctor` say so there when OpenCode is installed and the plugin has not run
in that folder, and say nothing about it in a folder that is off, only set up for a repository, or
on with its uploads held.

`agit setup --agents-md` refreshes the managed section and normalizes nested AgentGit markers,
preserving the text around that section. An unchanged repeat does not append another marker pair.

### 2.4 Create an agent repo inside a project

```sh
cd ~/Projects/payments
agit init payments
```

At a terminal, bare `agit init` opens the same operation as a full-screen wizard: type the repo
name, choose whether to bind this directory, and optionally review seed assets. Seed choices start
empty and the screen closes before the existing init path writes anything. Explicit arguments,
pipes, CI and agent sessions keep the command-line behavior.

```
✓ repo created: alice/payments (main is the file line; scaffolding in ~/.agit/repos/alice/payments)
  bound to this directory. Next:
    agit import          adopt a running session (settles on import)
    agit new -b <name>   start a fresh session (inherits memory/skills)
```

`--seed` finds the AGENTS.md / CLAUDE.md / `.claude/skills/` already in the project and collects
them into main **after asking you item by item**. With no TTY it collects nothing (personal memory
can hold private material, and it is never collected silently); `-y` takes everything.

**`agit init` writes no file into your code repo.** The binding between the directory and the
agent is recorded under `~/.agit/workspaces/`. (The only things that touch project files are the
AGENTS.md block from `agit setup`, and the `agit commit --code` you ask for explicitly in 3.2.)

## 3. The everyday path

A fictional project `payments` ties the rest together. The output fragments are real runs.

### 3.1 Put a running session under version control

The most common starting point: you have done a stretch of work in Claude Code and want that
conversation to have a history.

```sh
cd ~/Projects/payments
agit import                       # no argument: lists the unadopted sessions in this directory
```

At a terminal, the zero-argument form opens a full-screen candidate list. Pick a session, choose
the destination repo with `Tab`, type a new branch, or press `l` for the offline `--link-only`
path. The screen closes before lineage selection or the ordinary import command writes anything.
Pipes, CI and agent sessions list explicit choices and leave local state unchanged.

With a full native ID, runtime and destination, inspect and choose the lineage:

```sh
agit import 7f3a1c2e-1111-4a4a-8b8b-000000000001 --from claude-code --into alice/payments@ratelimit
```

The terminal offers verified local prefix candidates, an independent import, and cancellation.
A single candidate still requires a choice. Noninteractive calls return the choices and exit
without adopting; `--onto <ref>` selects a base and `--independent` explicitly starts a separate
line. `--propose-lineage` prints the same local evidence without applying a choice. Semantic
comparison is unavailable, so a missing verified prefix does not prove unrelated history.

Codex preview can stream large local rollouts, including paginated history. A child inherits
only the part of its parent named by the byte and ordinal coordinates in its header. There
is no total transcript size or record-count ceiling on this stream. An oversized individual
record, an ambiguous parent, or an invalid boundary still prevents a verified proposal.
See [CLI inspection limits](cli-inspection-limits.md) for the other resource limits.

Settings injected by a desktop runtime belong to its own Git invocation. AGit removes
them before starting Git, without parsing key names, values or list order. Import,
manual push and automatic upload therefore work with new runtime settings without
changing your credentials. AGit uses its own scoped bearer token for Hub requests.
An explicit repository override such as `GIT_DIR` still stops lineage selection and
publication so they cannot act on a different repository from the one you selected.

After accepting an independent import, the session's turns are recorded:

```
✓ adopted claude-code 7f3a1c2e-111
working dir  unknown (filled in when a version is recorded)
link         ~/.agit/store/claude-code/7f3a1c2e-1111-4a4a-8b8b-000000000001.json

#1 a37029959 add a per-user_id rate limit to payments
#2 21d8a51ff add a test for it

✓ settled 2 turns → alice/payments @ ratelimit
```

Select that branch explicitly for subsequent commands in this terminal:

```sh
export AGIT_SESSION=alice/payments@ratelimit
```

`agit import` cannot change its parent shell's environment. Keep this selection while following
the commands below, or supply `alice/payments@ratelimit` directly to each session command.

Adopting and recording the first version are **one command** — the in-between state ("linked, but
unversioned") means nothing to anyone.

A fresh claim needs an explicit destination repo and session branch. Use
`--into alice/payments@ratelimit`, or `--repo alice/payments -b ratelimit`.
The compatibility `-n <agent>` form names a repo for an explicit independent/base import and
still needs `-b <branch>`; read-only lineage discovery requires the qualified destination.
Session turns cannot land on `main`, which is the file line. Use `--from codex` or
`--from claude-code` to name the source runtime; the option is named `--from`, not `--runtime`.

import **does not copy** the transcript; it writes a link. The original session keeps growing and
the link keeps pointing at it.

**Offline** (on a plane, not signed in yet):

```sh
agit import 7f3a1c2e --link-only    # mark it only, record no version
# back online: choose lineage before recording the first version
agit import 7f3a1c2e-1111-4a4a-8b8b-000000000001 --from claude-code --into alice/payments@ratelimit
```

The offline link has no repository owner or branch claim. The explicit import target establishes
that identity before recording; `agit commit` cannot infer it from the account you sign in to.

**To show it to outsiders**, redact first: `--privacy` adopts a washed copy (secrets become
`[redacted:<rule>]`; home directory, user name and host name become stable pseudonyms), and not
one byte of the original enters history. claude-code only; other runtimes use
`agit export --redact`.

The copy is **frozen** and carries its own new session id: the original session keeps growing, the
copy does not follow. To publish later conversation, run
`agit import <id> --privacy --into alice/payments@<new-branch> --independent` again — every run is a new frozen copy, and the old
branch, already taken by the old copy, is never refreshed.

### 3.2 Settle: get new conversation into history

With hooks installed this step is automatic. Three occasions call for typing it by hand.

**a. Land it every so often**

```sh
agit commit
```

```
target: alice/payments@ratelimit (via AGIT_SESSION)
#3 6b2bb67d8 make the rate-limit threshold configurable

✓ settled 1 turns → alice/payments @ ratelimit
  next: agit push to publish · agit log to read history
```

One turn is one commit, and the message is that turn's user prompt (squashed to one line,
truncated when too long). A trailing turn that has not ended stays for next time — the question is
there but the agent has not answered, or a tool call the agent made has not returned yet (when the
agent runs `agit commit` from inside a turn, that call is the open one). It says so:
`the current turn is still in flight`. The turn lands on the next `agit commit` after the turn
ends (the Stop hook does this), and another `agit push` is what puts it on the Hub. With nothing
new it prints `nothing new since ...` and exits normally; that is not an error.

**b. A phase is done: mark a milestone**

```sh
agit commit --milestone "rate limiting done, tests pass" --tag ms-ratelimit --code
```

- `--milestone` writes a one-line phase summary into the last turn commit; `agit log` shows it
  as ★.
- `--tag` tags it while you are there.
- `--code` also commits in the **code repo** of the directory you run it in (not the directory
  the session was started from), on whatever branch that checkout has checked out, and writes the
  `origin@sha` cross anchor into this turn. It stages tracked changes only, plus whatever you have
  already staged; it really commits only when that leaves something to commit, and on a clean
  tree it records the current HEAD as the anchor. If the checkout has untracked files, it refuses
  and lists them: `git add` the ones that belong to the work, remove or ignore the rest, and run
  it again. The code repo must already have an `origin` remote; when cwd is not a Git repo,
  `--code` warns and skips the code-side commit, and the session turn still settles normally.

This one is for "whoever reads the log later and wants to know how far it got". Automatic
settlement does not write it for you.

One precondition: all three flags **attach only to the new turns this settlement produces**. With
no new turn pending, the whole command is a no-op (it prints `nothing new since ...`, exits
normally, and lands neither the ★ nor the tag nor the anchor). So with hooks installed, have the
agent type this inside the session — while the Stop hook has not settled that turn yet; typing it
in the terminal afterwards cannot catch up.

**c. Only shared files changed**

```sh
cd $(agit repo path)          # into the agent repo's main checkout (the main file line): edit memory/ skills/ AGENTS.md directly
                              # a session branch's copy lives in its own worktree: agit repo path <owner/repo>@<branch>
cd -                          # back to the project directory to settle: context resolves against the project directory, never inside the agent repo
agit commit -m "memory: conclusions on the refund path"
```

`-m` is a file-only commit, legal only when **no new conversation is pending settlement**. With
new turns it refuses; run `agit commit` first.

### 3.3 Look back

```sh
agit log
```

**Typed in front of a terminal, this opens the full-screen interface**, not the text below: a
timeline ordered by turn, `Tab` switches to the branch view, Enter reads that turn's conversation.
In a pipe, in CI and inside an agent session it stays text; to get text in a terminal too, add
`--no-tui`. The tests and the other screens are in [`docs/07_tui.md`](07_tui.md).

Here is the text form:

```
#  1 acdd8307e [file ] agit: init (main file line)
#  2 82eb408cb [file ] agit: claim session line ratelimit
#  1 a37029959 [turn ] add a per-user_id rate limit to payments
#  2 21d8a51ff [turn ] add a test for it
#  3 6b2bb67d8 [turn ] make the rate-limit threshold configurable
#  4 2f5f1a3a6 [turn ] make the error code configurable too  ⌂ ms-ratelimit
      code https://github.com/alice/payments.git@3d0fac3
      ★ rate limiting done, tests pass
```

That last turn is what the settlement in 3.2b produced: `⌂` is the tag, `★` is the milestone, and
`code` is the code anchor `--code` recorded.

Common combinations:

```sh
agit log --oneline -n 50            # one line per turn
agit log --kind turn                # conversation only, without file commits like repo creation and claims
agit log --grep rate --since 7d     # message substring + time
agit log --graph                    # the structure when there are several branches
agit log -- memory/notes.md         # only commits that touched this shared file
```

**Read the conversation itself**:

```sh
agit show                                   # the branch explicitly selected by AGIT_SESSION
agit show 7f3a                              # by session id prefix — this one is exact
agit show alice/payments@ratelimit          # the VIEW of one branch of one repo (the world resume sees)
agit show 'ratelimit#5.1'                   # the 1st event the 5th commit added, raw JSON
agit show 'ratelimit:AGENTS.md'             # a shared file's contents at that point
agit show --agent alice/payments --tui      # full-screen browsing
```

Mind the quotes: `#` starts a comment in the shell, so always quote a reference carrying a `#`.

**Compare two points**:

```sh
agit diff main..ratelimit                   # fork point + which turns each side added (the default)
agit diff --view 'ratelimit#3..ratelimit'   # insertions / deletions in the VIEW sequence
agit diff --files v0.1..ratelimit           # text diff of the shared files
agit diff                                   # no range: what is still unsettled in the workspace
```

With unrelated Git histories, `diff --turns` and merge reconnaissance also report a
**semantic prefix** and each side's remaining normalized LOG turns. This comparison
uses the full saved LOG even when VIEW has been compacted or edited. Its turn ordinals
are content positions, not `#n` commit selectors. A semantic hash is never a Git merge
base, and it does not change merge parents or the endpoints used by `--view` and `--files`.

Semantic comparison uses the shared runtime IR: it excludes timestamps, runtime identity,
path metadata, tool results, compaction and unmodeled content. Tool details depend on what
the native adapter represents. Matching hashes therefore do not establish complete
transcript equality. An endpoint without comparable user turns is reported as unavailable.

**See what the VIEW is made of** (the scouting command before a merge):

```sh
agit view ratelimit
```

```
  VIEW @ ratelimit (8 events)
     0    log#0 user           488B this branch            add a per-user_id rate limit to payments
     1    log#1 assistant      466B this branch
     ...
```

### 3.4 Continue yesterday's session

```sh
agit resume ratelimit
```

When the native session is still on this machine it is zero-copy (`claude --resume <id>`
directly); otherwise a new one is materialized from the VIEW and launched.

```sh
agit resume ratelimit --no-launch      # print the launch command only, paste it yourself
agit resume ratelimit --as codex       # switch runtime (it shows you the lossy list first)
agit resume ratelimit --cwd ../payments-2
```

Preparing the same branch tip for the same runtime and directory is idempotent: agit prints the
existing runtime session command again. If the branch advances, agit replaces a prepared instance
only when its baseline proves that the runtime transcript is untouched. Unsettled content blocks
replacement and must be committed or continued on a fork.

The zero-copy path reuses the runtime's native transcript and bypasses the VIEW. So what
`agit revert` (see 4.3) just took out of the VIEW is **still visible** in a session resumed
zero-copy on this machine. For a revert to take effect in the resumed session, the materialized
path has to run. Selecting the same runtime with `--as` does not force a new
conversation. For agy, `--cwd` can reopen the original conversation after a
folder rename if its history still matches the saved branch.

With agy hooks installed, `agit resume owner/repo@branch --as agy` can also
start a new CLI conversation from any unclaimed branch's saved VIEW, including
an IDE import. This transfers text, not the native trajectory. `agit clone`
only fetches the repository; run `resume` separately to start agy. Neither
Antigravity runtime can act as a merge archive file agent, which requires
installing a new native session.

Every turn settlement also records a summary of the Git state of the cwd at that moment. On
resume, when the current cwd's origin, HEAD, branch or worktree summary has changed, resume lists
both states first and lets you continue, inject the difference into the runtime as
system/developer instructions, or cancel. When the current cwd is not a Git repo it only says the
comparison is impossible and continues; it never blocks the resume.

`resume` is a **strict entry point**: it takes a branch only. Tags, historical commits and `#n`
are all refused; those go through `fork` (next section). The reason is that history is not
rewritten — to get back to an old state, grow a new line instead of bending the old one back.

Start a session from scratch (no old context, only the team memory):

```sh
agit new alice/payments -b onboarding   # inherits AGENTS.md / memory/ / skills/ from main
```

Name the destination repo explicitly when starting a session. An omitted repo requires
`AGIT_SESSION`; a workspace binding or adopted transcript does not supply a session target.

### 3.5 Off track: back to one turn and start over

```sh
agit log                               # find that point's short sha or tag first
agit fork 21d8a51 -b ratelimit-retry --resume
```

```
✓ forked 21d8a51 into ratelimit-retry (alice/payments @ e45a9f2e8 — new session in place)
```

fork is the only form of "checking out an old state" in agit. The source can be a branch head, a
historical commit, a tag, `<ref>#n`, someone else's `owner/repo@ref`, even a sealed branch. The
old line stays exactly as it was.

`--resume` means "launch it right after the fork"; without it you only get the branch and
`agit resume` it yourself later.

### 3.6 Publish and pick up

**Publish**:

```sh
agit push alice/payments@ratelimit           # review destination creation and the session preview
agit push alice/payments@ratelimit --dry-run # inspect an already registered destination/session
```

- **New sessions default to plain publication.** Before first registration, the creator
  can enable encryption with `agit privacy mode alice/payments@ratelimit encrypted`.
  Use `plain` to return to the default before registration. Existing sessions keep their recorded
  settings, so both schemes can coexist in one repository. First publication needs a registered
  destination and session before a dry-run preview can be prepared. Explicit unattended
  publication uses `--yes` to confirm creation and the prepared preview.
- **Visibility is decided at the first push only.** On a TTY it asks; non-interactive defaults to
  private. Change it afterwards with `agit repo visibility alice/payments public`; `agit push`
  never touches it.
- **A branch that moved on the Hub while you settled your own turn is refused as diverged.** To keep
  both, `agit push alice/payments@ratelimit --keep-both` publishes your line as `ratelimit-local`
  (or the next free name) beside the Hub's, which stays as it is. At a terminal the refused push
  asks the same question, default no; `--yes` doesn't answer it. The refusal also names the merge
  that brings the Hub's line in instead.
- **Publishing is selective.** By default only the current session branch is pushed, `-b` can be
  repeated, and `--all` selects all local branches. Accepted ancestors retain their commit identities;
  newly introduced encrypted snapshots publish a sanitized projection and an authenticated original.
- **There is no `--force`.** History only grows.

**Publish one saved conversation to another repository**:

```sh
agit push alice/payments@ratelimit --to team/research
```

The positional target is the actual saved source session; `--to` chooses a writable destination
on the same Hub for this invocation. It publishes already saved history under the same branch
name. Settle any pending turns into the explicit source first when needed. For an ordinary
checkout it preserves the source claim, checkout origin, folder binding and future default or
automatic upload destination. All source, parent, privacy and destination permission checks
still apply, and existing repository visibility is retained.

`agit on --repo`, `agit save --repo` and project `--rebind` affect the folder's future saving and
uploads. They are not needed for this one publication. `import --independent` chooses session
lineage and can move a native claim; it is not a destination switch. There is no persistent
per-session `-u` or `--set-upstream` option; a Git remote named `upstream` is clone provenance.

A device-local RC repository can use `--to` to select its initial Hub destination, but cannot
replace an already confirmed destination. A folder rebind does not replace that destination.

**Pick up someone else's**:

```sh
agit clone einsia/payments                  # fetch only, nothing is launched; origin points at the source
agit show einsia/payments@refund-fix        # look at one of its session branches first
agit run einsia/payments@refund-fix -b my-take   # to actually run it: forks a branch you can write to and launches it
```

Both of those must point at a **session branch**. `@main` is the file line and carries no session,
so `show` and `run` both refuse it (to start a new session on its team memory, use `agit new`).
When you do not know the branches, run `agit log einsia/payments` first.

`clone` is **read-only by default**: nothing is created in your name, and local `agit commit` works
as usual. When you decide to take over:

```sh
agit clone einsia/payments --mine      # copies it under your name on the hub, repoints origin at yours, remembers the source as upstream
```

`agit run` is "one command to run any frozen ref": fetch → arbitrate (fork if needed) →
materialize → launch. The one-line reproduction command you hand people in a README usually looks
like this:

```sh
agit run lab/repro@v1 -b repro-1
```

**Sync between two machines**:

```sh
agit pull        # fast-forward only. On a real divergence it offers merge / fork and decides nothing on its own
agit fetch       # objects and remote refs only — local branches never move
```

### 3.7 Memory: the local directory, the session branch, main

Memory has three homes; the first two sync automatically, and the third moves only when you decide
it does:

```text
the runtime's own memory dir   Claude Code: ~/.claude/projects/<project>/memory/   ← live copy, agit does not take it over
the session branch's memory/   this session's versioned snapshot                   ← collected at every agit commit
main's memory/                 shared by the team, inherited by agit new           ← moves only through agit distill / merge
```

`new` / `resume` merge the branch's memory into the runtime directory before launching, into
per-branch subdirectories `agit/<owner>/<name>/<branch>/`. A top-level local file with the same
name and the same content is not placed again, and no file of your own is touched. The
conversation is told of the copies when it starts, on the runtime's own command line, and agit
writes nothing into `MEMORY.md`: every conversation started in the folder reads that file,
whatever its repository. Claude Code gets the index through `--append-system-prompt` (from
`agit new`, `agit resume`, a merge agent and a conversation started from the Hub alike). Codex gets
it from agit's session-start hook, since instructions on its command line would replace your own;
without those hooks it starts without its team memory, and `agit new` / `agit resume` say so.
Other runtimes get no team memory. `resume` the same branch on another machine and Claude reads
that memory immediately. Both sides look only at first-level `*.md` (the shape of Claude memory);
subdirectories and other extensions do not enter the branch.

Claude Code keeps the instructions a conversation was first given until it is compacted, so a
conversation you resume keeps the index it started with; the copies it points at are the ones
placed now. Older versions of agit wrote a marked index section into `MEMORY.md`; it may belong to
another repository. agit takes such sections out, and nothing else in the file:

- once per agit version: the first agit process of a new version on a startup path that prepares
  local state cleans every `MEMORY.md` under Claude Code's `projects` folder, and records the
  version only when it handled every one. That path is taken by most commands that write and by
  the hooks; read-only commands such as `agit status`, `agit doctor` or `agit diff`, and the few
  that check their own scope first (such as `agit project`), don't take it. Below Claude Code's
  configuration folder it doesn't go through a link (on Windows it checks for one before each
  step rather than opening through the folder it already holds), and it reads no index larger
  than 1 MiB; either leaves the version unrecorded, so a later process cleans again;
- in every `agit setup`, which says how many it cleaned;
- before `agit new`, `agit resume` or a conversation started from the Hub starts Claude Code;
- at each Claude Code session start and turn end, through agit's hooks.

agit never writes over a `MEMORY.md` saved meanwhile. It moves the index into the memory folder's
`.agit-kept/`, checks it is still what it read, and gives the cleaned one the name only where the
name is free. The moved file stays in `.agit-kept/` and agit never removes it: a program that had
the index open may still write to it, and those lines stay there to recover. It may hold the old
sections and your own lines, for as long as you keep it; it is a local copy, not a sign that
anything was removed for good. Delete it when you no longer need it. agit doesn't collect or index
what is in `.agit-kept/`. Whether Claude Code reads it on its own hasn't been checked, and an
agent or tool running as you can open it like any of your files. On macOS and Linux the folder is
yours alone (mode 0700, checked before anything moves into it); on Windows it gets an access list
for your account alone. Neither keeps out a program that runs as you. If Claude Code writes the
index while agit has moved it aside, Claude Code's file stays. For that moment the folder has no
index, so a conversation starting then reads none.

A Claude Code conversation started without agit (`claude`, `claude -p`, an IDE) can still send such
a section if its folder's `MEMORY.md` held one when it started, even when its own session-start
hook cleans the file. That happens when its hook is the new version's first agit process on a
path that prepares local state; when the once-per-version cleanup didn't finish or didn't reach
that file (a link, a file too large or unreadable, another Claude configuration folder or
`AGIT_HOME`); when the new version arrived without any such process running (a binary copied by
hand, or npm with its install script turned off), no hooks are set up, and only read-only agit
commands have run since; or when an older agit, still running or started again, wrote a section
after the cleanup. What that conversation received stays with it: cleaning the file later doesn't
take it back, and compaction isn't shown to remove it. The next conversation started in the
folder reads the cleaned file. Without agit's hooks, the section stays until agit next starts or
resumes a conversation there, or `agit setup` runs. Another repository's copies stay in the memory
folder's `agit/` subfolder, where such a conversation can open them, until agit starts a
conversation there and moves them aside.

Memory is private by default: the repository's memory allowlist starts empty. Authorize each
intended filename or pattern before collection, for example:

```sh
agit privacy policy allow-memory decisions.md --repo alice/payments
```

Repository, branch and mandatory exclusions still apply. `agit memory status` shows excluded
changes and gives the authorization command when the allowlist is missing an entry.

Every `agit commit` (the Stop hook's automatic settlement included) collects authorized changes
**relative to the baseline taken at launch** into the session branch, as one file commit: what was
newly written, modified or deleted at the top level, plus the agent's edits and deletions inside
the mirrored subdirectories. Personal memory that was already there at launch and was not touched
this time does not enter the branch. Secret matches receive reversible local replacements when possible;
content that cannot be protected stays off the branch and is retried later. A session not launched through agit has no
baseline: settlement establishes the baseline and collects nothing, and an explicit
`agit memory sync` considers authorized files currently at the top level.
`agit config memory.track off` turns local collection off.

`main` does not move on its own — it gets pushed and inherited by a colleague's `agit new`, while
the runtime's memory directory naturally holds personal feedback and private material. When a
phase is done:

```sh
agit memory status          # one line per file: branch vs main, local vs branch
agit memory diff notes.md
agit distill                # files this branch changed enter main after item-by-item confirmation (with best-effort local protection)
agit push -b main
```

A file deleted on the branch that main had passed down is carried into main as a deletion by
distillation too. Distillation merges each file three ways: a file the branch left alone is not
carried, so it never undoes a colleague's change on main, and a file both sides changed keeps both
changes. Where they changed the same lines, `distill` stops with nothing written and shows those
lines with who changed them on main; make yours match main's there, or keep yours with
`agit distill --take-mine notes.md`, which names whose change it replaces. `commit --milestone` and `push` report how many items are not distilled yet.
Distillation compares against this clone's `main`, so it first reads the Hub's: when the Hub's
`main` has changes this clone's lacks, it stops with nothing written and names
`agit pull <owner>/<repo>@main`, after which a colleague's change to the same file is merged or
shown as above instead of missed; when the Hub can't be reached it says so and goes on. Once a
distill lands, it says for each file whether it was carried as the branch has it or merged with
main's changes. The session's branch must be in this clone: memory commands read the session's
own branch, so a colleague's session is distilled on the computer that holds it.
`agit memory sync` does one bidirectional sync right away. Only Claude Code has a per-project
memory directory on disk; on other runtimes `sync` is a no-op, while `status` / `distill` work on
the branch as usual.

## 4. Several people, several lines

### 4.1 Share with someone who does not have agit

```sh
agit share owner/repo@branch --expire 24h --views 3
agit share owner/repo@branch --full-log
agit share 7f3a --expire 24h --views 3
```

Saved refs share their VIEW; `--full-log` selects the saved LOG, including discarded history.
An explicit native session ID shares its live transcript and is labelled accordingly. Omitting
the target requires `AGIT_SESSION` and selects that exact branch's saved VIEW. Invalid or
missing VIEW content is refused without widening the share.

Mints a read-only sharing link; the other side needs no account. **End-to-end encrypted by
default**, with the key in the URL's `#k=` fragment, printed once at that moment and never again —
so send the whole link; `agit share list` cannot give the key back.

```sh
agit share list           # which links are still alive
agit share rm <slug>      # revoke one
```

`--public` sends a structured public projection without private recovery data; `--password` adds
a passphrase. Privacy rules rewrite or omit excluded content and secrets before publication.
Public and encrypted links contain the same sanitized selected records. The encrypted link key
protects those records during sharing. Original recovery is separate and requires the signed-in
account's membership and entitlement for the exact source snapshot.
Creating links requires a Hub and viewer that support the versioned privacy share protocol.

### 4.2 Search for precedent

```sh
agit search "monorepo build cache" -n 5
```

Searches the corpus you can read for "has anyone done this before". Every hit carries an outcome
(success / failed / unknown) — a failed one is a warning about the pitfall, not a recipe.

The main entry point is MCP: after `agit setup` the agent calls `search` itself and looks for
precedent whenever it is stuck.

In its default permission mode, Claude Code asks you before each call to an MCP tool, agit's
`search` included. `search` sends your agent's query to the AgentGit Hub (unless the agent asks
for history saved on this computer only) and returns sessions you can read. If you would rather
it not ask for that one tool, you can add a permissions allow rule for it yourself, in
`~/.claude/settings.json` (or a project's `.claude/settings.json`), next to any rules already
there:

```json
{ "permissions": { "allow": ["mcp__agit__search"] } }
```

Whether to add it is your choice. agit never writes this rule; remove the entry and Claude Code
asks again.

### 4.3 Merge two sessions

You forked off the main line to try something, the conclusion is worth bringing back, but the
process must not pollute the main line's context:

```sh
agit merge try-ratelimit --dry-run      # the fork point and how much each side added, first
agit merge try-ratelimit -m "the conclusion only, not the process"
```

The second opens a transaction, locks the target branch, and then **launches a merge agent** to do
the reconciliation. Text conflicts are not the point; **intent conflicts** are (one side buckets by
`user_id`, the other renames it to `uid`; both compile, and together they are wrong).

The merge agent runs in your terminal and takes it over until the merge lands. Before anything is
opened, `agit merge` says so, names the `--manual` command that merges without an agent, and asks
whether to start it; answering no leaves nothing open. `-y` starts it without asking.

The merge agent runs the whole process on its own side — picking material, reconciling shared
files, writing the conclusion, landing it — and you only read the result. To learn where it got
to, or to call it off:

```sh
agit merge --status      # while the transaction is open and unlanded, where it is stuck
agit merge --abort       # give up; the target branch never moved
```

That `-m` sentence goes to the merge agent as the opening prompt and bounds the reconciliation
("the conclusion only", "keep the reproduction steps", and so on). Without a summary nothing
lands; agit enforces that and the agent cannot get around it.

**To pick a few turns only**, not worth a transaction:

```sh
agit cherry-pick try-ratelimit#3..#4 -m "take the uid rename over"
```

A pick copies context, not activity. Publishing the picks alone leaves the original
conversation out of Hub activity. For a large conversation, use a current CLI and push
the original branch intact (`agit push alice/payments@try-ratelimit`). Standard plain
push stores events separately and does not require the conversation to fit in an
encrypted snapshot. Review the original for sensitive data before publishing: repository
readers can read plain sessions. Existing picks do not count again when the source lands.

**Take a bad conclusion out of the context**:

```sh
agit revert @#12.4 -m "the conclusion is wrong"
```

It removes from the VIEW only; not a line of evidence leaves the log. This is the one correct way
to undo — no rebase, no amend, no force push.

### 4.4 PR

Propose a change to someone else's agent:

```sh
agit clone einsia/payments --mine                        # a pushable copy under your own name first
# do the work, agit commit
agit push -b my-branch
agit pr create einsia/payments@refund-fix -b my-branch -m "what it does"
```

`-b` is the source branch in your fork; the positional argument is their destination
(`<owner/repo>[@<branch>]`). The author's `agit pr merge` **does not launch a merge agent** — it
only lands what you proposed, so when the two sides have really diverged, reconcile it in your own
fork (4.3) before proposing.

On the author's side:

```sh
agit pr list alice/payments      # owner/repo must be written out here
agit pr show 12
agit pr fetch 12                 # lands at local refs/agit-pr/12
agit pr merge 12
```

## 5. Scan for secrets before publishing

```sh
agit scan
```

```
✓ clean scan (1 refs)
```

`agit push` runs the same scan internally; `agit scan` runs it separately, up front (CI uses it
too). The exit code is 7 when it finds something.

- **False positive**: add that string to `$AGIT_HOME/.agit-allow-secrets`, or put an
  `agit:allow-secret` note on that line of the original.
- **A real secret**: inspect the reported carrier before publishing. `agit revert @#n.k`
  removes context from the VIEW; it preserves the LOG and Git history that publishing carries.

`--sensitive` reviews selected committed VIEW events for suspected disclosure risks:

```sh
agit config runtime.default claude-code
agit scan alice/payments@session-1 --sensitive
```

The review adapter supports installed Claude Code versions with the required isolation controls.
The configured provider may be remote, and the native runtime's authentication housekeeping may
perform its own I/O. Unsettled turns and working files are outside this selected VIEW review.
Reports are advisory: AgentGit never applies model-supplied remedies automatically.

A completed review returns exit 0 without findings or exit 7 with findings. Failure to run or
complete the model review returns exit 4. The deterministic secret scan is an explicit diagnostic and never gates publication. See the [scan command manual](../src/commands/subskills/scan.md) for runtime requirements,
scope selection, review limits, and report fields.

To review the complete outgoing publication interactively, use:

```sh
agit push alice/payments@session-1 --audit
```

This opens the reviewer in the current terminal, where it shows progress and asks
questions. Its workflow reads full historical LOG through immutable `agit show`
targets and reviews the remaining published text, including shared-file history
and readable LFS payloads. After it finishes, push validates the report and asks
separately before publishing. Ordinary push does not launch a model. An incomplete
or interrupted audit stops this push; `--audit --dry-run` reviews without publishing.
See the [push command manual](../src/commands/subskills/push.md) for runtime, terminal,
and report requirements.

## 6. Detach a session from the terminal (remote control)

Closing the laptop must not stop the session.

```sh
agit login
agit rc start --detach --name my-laptop
agit rc status
```

The daemon connects to the hub over outbound WSS; no inbound port is opened. Then **Bind a
folder** in the web interface: at the moment of binding, the private agent repo for that folder is
created. Every message sent from the web interface still goes through the same hooks settlement
path, lands as a turn commit, and shows up in `agit log`.

```sh
agit rc list             # every machine under your name (offline ones included)
agit rc revoke <id>      # revoke one: disconnects immediately, frees the slot
agit rc stop
```

The quota is 5 machines per person; an offline machine still holds its slot, and only a revoke
frees it. The full design is in [`04_workspaces.md`](04_workspaces.md).

## 7. When something goes wrong

```sh
agit doctor
```

```
  [✓] runtime claude-code resumable · format claude-code · /Users/alice/.local/bin/claude
  [✓] git              git version 2.47.1
  [✓] local store      1 adopted sessions, 1 versioned
  [!] agent repos      1 of them, 1 with unpublished commits: payments
  [✓] sign-in          alice @ https://agent-git.com

=== session metadata integrity ===
  ✓ all 1 repos’ session metadata is consistent
  ✓ checked 1 live transcripts: all continue committed content
  ✓ the VIEW of 1 repos all reference reachable events
```

An offline check-up: whether the runtimes are on PATH, the git version, the store against the
remote, whether the VIEW is self-consistent, whether live transcripts are still being appended to.
Add `--check-backend` when you suspect the network.

A hard stop (power loss, a killed VM) can leave empty object files in a local repository. Doctor
then names the repository and the branches that reach them, and commands stop before writing on
top of that history. The repair restores what the Hub has and names what only this machine had:

```sh
agit doctor --repair-objects alice/payments
```

If Git reports an HTTP/2 stream error, doctor retries the same fetch once over HTTP/1.1.
It keeps the configured proxy and does not change Git settings for other commands.
If the Hub refuses authentication, check the selected account with `agit whoami --check` and
confirm it can read the repository before retrying. An HTTP repair fetch stops if the peer
stays silent; it honors Git's configured low-speed settings and has no total transfer deadline.

Commits that never reached the Hub cannot come back. The repair lists them, and with your
confirmation (or `--yes`) moves a branch that stays unreadable to
`refs/agit/damaged/<branch>-<tip>`, so the session continues from its last published turn. A
repair that stops early (no network, no confirmation) is picked up again by the next `agit doctor`
and by running the repair again.

A checkout that an older agit moved without its worktrees can leave a worktree in another
repository's place, where Git can't reach its storage. `agit status` names the repository and
leaves it out when your folder doesn't use it, and doctor names the worktree and the repair:

```sh
agit doctor --repair-worktrees alice/wiki-work
```

It moves each such worktree into the repository's own place and relinks it, and moves nothing if a
place is already taken. `agit repo rename` and `agit clone --mine` move a repository's worktrees
with it.

```sh
agit upgrade --check      # report whether a new release exists, nothing else
agit upgrade              # atomically replaces the current binary; on failure the installed one is untouched
```

## 8. Quick reference

### 8.1 Reference syntax

```
owner/repo              a repo on the hub (the repo name alone when it is unique locally)
owner/repo@<ref>        a ref in someone else's / a remote repo
<branch> <tag> <sha>    a ref inside the current repo (sha prefix ≥ 4; an ambiguous match is reported, never resolved for you)
@                       the current session's branch (resolved through AGIT_SESSION, valid only inside a session)
<ref>~n                 n commits back
<ref>#n                 the n-th turn, as its last commit (#-1 is the last turn)
<ref>#n.k               the k-th event in the n-th turn, counted across all its commits
<ref>#a..#b             a turn range
<ref>:<path>            the file contents at that point
```

Two easy traps:

1. **The n in `#n` is the turn ordinal in the left column of `agit log`**. Repo creation, claims,
   a fork's identity commit, a `-m` file commit and merge commits take no turn ordinal and leave
   that column blank in the log; point at them with a short sha, a tag or `<ref>~n`. Only when the
   whole history never declared a turn ordinal (an ordinary git branch pushed in from outside)
   does `#n` fall back to "the n-th commit from the root". A turn the agent kept working on after
   it replied, with no new prompt, can have several commits, one per Stop that settled part of
   it (an import lands each turn as one commit): the log shows the first as `#n` and the later
   ones as `+n`, and `#n` resolves to the last of them.
2. The shell treats a leading `#` as a comment. Always quote a reference containing `#`:
   `agit show 'ratelimit#5.1'`.

### 8.2 "What is the current branch"

Ordinary commands take their target from explicit arguments or `AGIT_SESSION`. `agit status`
reports the supplied identity and discovered sessions; discovery never chooses a branch.

```text
1. Explicit positional arguments or --repo
2. AGIT_SESSION=<owner>/<repo>@<branch>
3. Otherwise require an explicit target
```

`@` requires `AGIT_SESSION`. Native runtime IDs only help reject a stale supplied identity;
workspace bindings, checkout state and the newest session cannot select the target. Interactive
import and resume pickers accept an explicit user choice.

```sh
agit log alice/payments@ratelimit
export AGIT_SESSION=alice/payments@ratelimit
agit log @
agit branch --repo alice/payments
```

### 8.3 Command overview

| Goal                   | Command                                                   |
| ---------------------- | --------------------------------------------------------- |
| Sign in / identity     | `login` `logout` `whoami` `config`                        |
| Create / fetch repos   | `init` `clone` `repo` (create/list/info/visibility/collab/invite/rename/delete/path) |
| Invite an org member   | [`org invite <org> --user <username>`](commands/org.md) |
| Adopt / status         | `import` `status` `switch` `branch` (rename/rm/seal)      |
| Record                 | `commit` `tag` `memory` (status/diff/distill/sync) `distill` |
| Inspect                | `log` `show` `diff` `view`                                |
| New line / continue    | `fork` `new` `resume` `run`                               |
| Merge / undo           | `merge` (pick/drop/summary) `cherry-pick` `revert`        |
| Remote                 | `push` `pull` `fetch` `remote`                            |
| Discover / share       | `search` `share` (list/rm) `pr` (create/list/show/fetch/merge) |
| Export / diagnostics   | `export` `scan` `setup` `upgrade` `doctor`                |
| Remote control         | `rc` (start/stop/status/list/pair/revoke)                 |

Global options: `--no-color` `--json` `-y/--yes` `-q/--quiet` `-C <dir>`.
Only some commands really emit JSON for `--json` today (`view` and `scan` certainly do); do not
rely on it indiscriminately in scripts.

### 8.4 Where things live

```
~/.agit/repos/<owner>/<name>/    agent repos (real git repos)
~/.agit/store/                   session links (pointing at the original in the runtime directory, not a copy)
~/.agit/workspaces/              directory ↔ Agent repo bindings
~/.agit/credentials/<hub>.json   credentials, one file per hub (0600)
~/.agit/config.json              global config
~/.agit/secret-filter/           the encrypted vault of registered secrets (its key is elsewhere)
~/.agit/keystore/                the vault key, only with `secrets.keystore = file` (0600)
```

`AGIT_HOME` moves the whole thing elsewhere (default `~/.agit`). `AGIT_HUB_URL` switches hub for
the commands run with it set, and **switching hub is switching identity**: credentials are stored
per host, so switching back and forth needs no new sign-in. To keep using another hub, sign in to
it once with `agit login --hub <url>`: that records it as `hub.url`, so later commands go there
without `AGIT_HUB_URL`. `agit config hub.url <url>` switches back, and a hub you signed in to
before keeps its sign-in.

Config has six keys, and the same command reads and writes:

```sh
agit config --list
agit config runtime.default codex     # write
agit config runtime.default           # read
```

At a terminal, bare `agit config` opens a full-screen editor for every supported key. It shows
effective and stored values separately, including an active `AGIT_HUB_URL` override. Explicit
keys, values, `--unset`, `--list`, pipes, CI and agent sessions retain the command-line path.

`hub.url` · `runtime.default` · `push.visibility` · `commit.auto` · `notice.unsaved` (`true | false`,
whether a conversation starting in a folder nothing saves says so, once per folder) · `memory.track` (`session | off`,
whether the runtime's project memory is collected into the session branch, see 3.7) ·
`secrets.keystore` (`os | file`, where the global registration key lives: the system credential store,
or a private file under `~/.agit/keystore/` for a machine with no desktop session such as an SSH
login or a CI runner — Unix only, and a backup of `~/.agit` then carries the key along with the
global vault; repository dictionaries keep their own local keys beside the mappings in `.git`;
`AGIT_SECRETS_KEYSTORE` overrides it, and `agit doctor` reports whether the chosen store
answers) · `privacy.entropy` (`report | replace`; captured content always has provider credentials,
private keys, credential assignments and explicitly blocked values replaced with reversible
placeholders, while values whose only evidence is high entropy or the generic key rule stay
unchanged unless this is `replace`). Protocol fields are the exception: the identity and linkage
fields a runtime needs to resume (Codex `call_id`, Claude Code tool-use IDs) and its opaque carriers
(thinking signatures, `redacted_thinking` data, Codex `encrypted_content`) keep their bytes, even
when they hold a blocked value or have a credential's shape.
`push.visibility` governs the first publish only: push's `--private`/`--public` overrides it, and so
does the preference `agit init --private` records in the repo; set to `ask` (the default) it asks
once at the first publish, and a non-interactive environment gets private.
New sessions publish plain. Sessions that an earlier client registered as encrypted keep their
registered mode.
Automatic settlement is enabled by default: `commit.auto = true`. Setting it to `false` disables
hook and supervisor settlement; explicit `agit commit` remains available. Unsetting the key
restores the enabled default. The config list and editor show this effective default separately
from the stored value.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success, including nothing to do |
| `1` | Generic failure, or an aggregate result containing failed entries |
| `2` | Invalid arguments or request configuration |
| `3` | A reference does not resolve, or a terminal selection is ambiguous |
| `4` | An execution precondition is not met |
| `5` | Authentication is missing or no longer valid |
| `6` | Network or Hub request failure |
| `7` | Policy refusal for explicit policy operations |
| `8` | Interaction or explicit candidate selection is required |

`1` is a supported generic result when the command cannot establish a more precise cause.
Known failures use their specific category: a failed local store preparation is `4`, an
expired credential is `5`, and a positively identified Hub failure is `6`. Unknown Git stderr
does not establish any of those causes merely by containing similar words.

Batch search uses `1` when at least one query fails and preserves each query's result or
error. Scripts should inspect those entries instead of assuming a single cause for the batch.
Human, quiet, and JSON output preserve the command's category; JSON also includes it in
`exit_code`, with `ok` true only for success. Read the diagnostic and any structured recovery
actions before deciding how to retry a failed operation.

## 9. Read on

| To learn about                              | Where                                                  |
| ------------------------------------------- | ------------------------------------------------------ |
| Build, run the backend, debug               | [`01_setup.md`](01_setup.md)                           |
| How sessions are stored locally             | [`02_session_store.md`](02_session_store.md)           |
| The one-branch-one-session model in detail  | [`03_branch_model.md`](03_branch_model.md)             |
| The design of workspaces and remote control | [`04_workspaces.md`](04_workspaces.md)                 |
| Login / token mechanics                     | [`commands/auth.md`](commands/auth.md)                 |
| Probed storage formats of each runtime      | [`mechanism-probing/`](mechanism-probing/)             |
