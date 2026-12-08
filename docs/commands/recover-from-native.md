# Recover pending turns without the old object database

Use this when the native transcript is intact but the local AgentGit checkout cannot fetch or settle. This recovers conversation turns, not uncommitted workspace files, old commit identities or missing attachments. If the transcript or a required parent is missing, stop: a new clone cannot reconstruct turns the Hub never received.

Use your own account and a private destination you can write. A small, existing private recovery repository with a readable `main` avoids fetching the failing session branch. Pick an unused session branch. Do not target the original branch or change its visibility. Stop the native session and take a private copy of its native files, preserving their directory layout. For Codex use a separate `CODEX_HOME` containing the `sessions/` tree; for Claude Code use a separate `CLAUDE_CONFIG_DIR` containing the `projects/` tree. Do not copy the damaged AgentGit home, its Git objects, credentials, or agent settings. For a transcript with earlier turns, independent import includes those earlier turns too; do not publish them unless intended. Use verified `--propose-lineage` / `--onto` if only a suffix should be attached to an existing healthy prefix.

In a new shell, set `hub`, `repo`, `branch`, `runtime`, and `native_id` to the intended Hub, `owner/repo`, unused branch, runtime name and full native session ID. Point the runtime home at the private transcript copy. The example assumes the copy contains exactly the intended 30 turns and uses `jq` to check the history. Do not use `--force`, `--allow-secrets`, or `--all`.

```sh
set -eu
umask 077
unset AGIT_SESSION AGIT_MERGE_TX GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
scratch=$(mktemp -d)
cd "$scratch"
export AGIT_HOME="$scratch/store" AGIT_HUB_URL="$hub"
target="$repo@$branch"
agit login --hub "$hub"
agit whoami --check
agit clone "$repo@main" --no-bind --auto-push=false
agit import "$native_id" --from "$runtime" --independent --into "$target"
agit log "$target" --kind turn -n 31 --json > recovered.json
jq -e '([.result.value.turns[].turn] | unique | sort) == [range(1;31)]' recovered.json
jq '[.result.value.turns[] | [.turn,.subject]]' recovered.json > expected-turns.json
```

Review the local turn subjects and content. At a terminal, publish only the named line and inspect its destination, audience and privacy preview before confirming. A new unregistered session cannot use `--dry-run`; use the ordinary interactive push. Stop on any mismatch, missing turns, divergence, or privacy refusal. Then sign in separately and verify from another empty store. Compare turns and expected published content, not the original Git OID or native JSONL bytes: publication can create a different commit and omit private fields.

```sh
agit push "$target"
export AGIT_HOME="$scratch/readback"
agit login --hub "$hub"
agit clone "$target" --no-bind --auto-push=false
agit log "$target" --kind turn -n 31 --json > readback.json
jq -e --slurpfile expected expected-turns.json '[.result.value.turns[] | [.turn,.subject]] == $expected[0]' readback.json
agit show "$target" --log-only --raw --no-tui
```

Keep the private transcript and recovered store until readback succeeds. If even a fresh clone of the small destination fails, retain the transfer ID and the client's error; do not run repair or garbage collection against the old checkout.
