# Bundled Git runtime

Prebuilt AgentGit distributions embed Git and Git LFS inside the CLI executable.
Source builds keep using system Git unless the `bundled-git` feature is enabled.
The existing npm, one-shot installation, and self-update paths can continue
copying one file.

## Runtime selection and configuration

On startup, the CLI extracts the payload into
`$AGIT_HOME/git-runtime/<payload-sha256>`, defaulting to `~/.agit/git-runtime`.
Extraction uses a private staging directory and a per-payload lock before
publishing the complete directory. Subsequent invocations reuse it; payloads from
other versions remain available to running processes. No runtime download occurs
on the user's machine.

Git subprocesses select the private executable and helpers. Their PATH includes
the private runtime ahead of the inherited PATH, and their `GIT_EXEC_PATH` selects
the matching helpers. The parent shell environment is unchanged. Global and
repository configuration at their normal locations continue to apply. AGit ignores
the caller's `GIT_CONFIG`, `GIT_CONFIG_*` and repository-routing overrides when
starting Git. Desktop helpers and headers therefore apply only to the desktop's
own Git operations. Hub transport adds its own scoped authentication after this
isolation; it needs no change to the user's credentials. The isolated publication
commands retain their restricted configuration environment. LFS configuration
is installed locally in AgentGit repositories.

`agit doctor` reports whether Git is bundled or system, along with the Git and
LFS versions. Set `AGIT_USE_SYSTEM_GIT=1` to use system Git/LFS when local plugins,
credential helpers, or an administrator-managed Git require that installation.
The bundle does not replace external tools referenced by user configuration,
such as SSH, signing tools, editors, or custom credential helpers.

If extraction fails, check that `AGIT_HOME` is writable and private. To rebuild
a damaged cache, stop processes using that runtime and remove only its hash
directory under `git-runtime`; the next invocation extracts it again. Do not
remove `repos` or other AgentGit state.

## Build a distribution binary

Use Python 3.9 or newer and the Rust prerequisites in [setup](01_setup.md).
For a native macOS ARM64 build:

```sh
python3 scripts/prepare-git-runtime.py \
  aarch64-apple-darwin .cache/runtime-macos-arm64.tar.gz
AGIT_GIT_RUNTIME_ARCHIVE="$PWD/.cache/runtime-macos-arm64.tar.gz" \
  cargo build --locked --release --features bundled-git
```

Use the matching target triple for another platform. `build.rs` checks the
payload's companion `.target` marker against Cargo's target. Packaging scripts
and the release workflow prepare the matching payload automatically.

`scripts/git-runtime-lock.json` pins downloads and license texts by SHA-256.
License texts are vendored under `scripts/git-runtime-licenses` and verified
against those pins, so runtime assembly does not need a license-text service.
Assembly verifies checksums, resolves archive links within the payload, checks
binary architectures, and produces a deterministic compressed archive. The
cache stores verified downloads and can be removed without affecting builds.
Release builds read each pin from this repository's runtime-inputs Release before
upstream (see
[the release artifact contract](../.github/RELEASE_ARTIFACTS.md#runtime-inputs-releases)),
so a pin upstream has removed still builds; any copy must match its SHA-256.

Linux uses Alpine Git with its musl loader and dependency libraries, invoked
through wrappers with a private library path. It uses the host `/bin/sh` and
carries CA certificates and Git templates. macOS uses dugite-native's Git and
helpers with optional credential-manager components omitted. Windows retains
MinGit and its runtime dependencies. All targets include the pinned Git LFS
release, `runtime-manifest.json`, `THIRD-PARTY-NOTICES`, and license texts with
source references. Refresh the pins and rerun the platform checks when updating
Git, LFS, certificates, or dependency security fixes.

Every GitHub release also publishes the corresponding source of the runtime's GPL-
and LGPL-licensed components, built from `scripts/git-runtime-sources.json` (see
[the release artifact contract](../.github/RELEASE_ARTIFACTS.md#source-archives)).
A pin refresh that replaces such a component updates its entry there too: the
Alpine recipe commit and files, the upstream download, or the Git commit the
binary was built from. A MinGit update also redoes
`scripts/git-runtime-mingit-inventory.json`, which assigns each MinGit file to the
MSYS2 or Git for Windows package it comes from: the packages and versions are in
MinGit's `etc/package-versions.txt`, and their file lists in those packages. The
unit tests fail while a copyleft pin has no entry, and
`python3 scripts/git-runtime-sources.py <dir>` builds the archives the way the
release does, including the check that the inventory matches MinGit's files.

## Verification

The daily `git-runtime:pin-watch` checks upstream downloads, Alpine's package
indexes and the GitLab package mirror. A moved version warns while the pinned
bytes still download; a missing or mismatched copy fails the check. To recover,
download the replacement for each affected architecture, verify its package
metadata and recipe, refresh the lock, and check every pin again. On main,
`git-runtime:mirror` adds content-addressed copies without overwriting old ones;
the lock digest selects a new runtime-inputs Release. Verify both before relying
on them. `scripts/git-runtime-data` holds vendored data, not the APK mirror.

Run `python3 scripts/check-git-runtime-pins.py` to check upstream. To audit
copies offline, store them as `<sha256>-<upstream filename>` (the runtime cache
layout) and pass `--mirror-dir DIRECTORY`. This checks every download against
the lock without falling back to the network; it cannot detect upstream moves.

```sh
python3 -m unittest discover -s scripts -p test_git_runtime.py
python3 scripts/smoke-git-runtime.py .cache/runtime-macos-arm64.tar.gz
AGIT_GIT_RUNTIME_ARCHIVE="$PWD/.cache/runtime-macos-arm64.tar.gz" \
  cargo test --locked --features bundled-git --test bundled_git
```

The runtime smoke check stages LFS data, commits, pushes to a local bare remote,
and clones with only private Git helpers on PATH. The CLI integration check
copies the executable to an installation path containing spaces and exercises
LFS commit and restoration with system Git unavailable, while checking that the
user's global Git profile remains unchanged. CI covers native macOS and Windows
and Linux with both glibc and musl hosts; release checks execute the embedded
runtime on the supported Linux distribution matrix.
