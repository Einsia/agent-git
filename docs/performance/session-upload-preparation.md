# Complete-session publication preparation

## Acceptance scope

The measured operation is the production `ProjectedHistory::prepare_sessions` path on an isolated local archive. It stops before destination lookup, registration, upload, acceptance, or acknowledgement. Export timing is not used as upload-preparation evidence.

The frozen Pi Desktop source ends at `2026-12-14T07:00:06.684Z`. It contains 3,033 native records (45,117,853 bytes), including 53 user records, 1,142 assistant records, 1,821 tool records, and seven images. Its SHA-256 is `d211b3e3509b6e5470f6d06509e72ea68acea9ee8e35a47a144af92320928bd9`. Conversion produces 4,854 Pi records (66,882,497 bytes), preserving the original records, complete tool arguments/results, and image content. Fixtures and privacy dependencies remain outside the repository.

The local capture entry creates a fresh archive with cumulative snapshots at user-turn boundaries. It uses canonical production event encoding and a deterministic session identity derived from the complete converted input. Capture, archive copy, and dependency snapshot time are excluded from the preparation timer.

## Reference and candidate

Both variants use the same executable and production preparation entry. Reference uses the original ordered per-field privacy IPC. Candidate sends an already-hydrated complete snapshot through a private spool into a disposable worker, performs the same ordered field projection in that worker, and returns the prepared Git files, projection report, and aliases. Privacy field results are not cached. Every field still uses the current privacy dependencies and context.

The spool is bounded and private. Worker failures, spool failures, or invalid results fall back to the original per-field path. Alias state is adopted only after a complete worker result passes report validation. Local diagnostics record fallback; the benchmark refuses to claim a candidate speedup when fallback occurs.

Both variants share a necessary admission correction: public-only Delivery uses the existing bounded materialization capacity and does not encode an unused private LOG/VIEW recovery body. Encrypted recovery retains its existing input and encoded-size checks. Therefore this comparison is not an untouched-main end-to-end comparison; unmodified main cannot admit this complete input.

Successful canonical-envelope validation reuse and Unix ARM64 SHA acceleration remain enabled in both variants. Earlier isolated hash timings and archived export timings do not measure the incremental whole-snapshot worker change.

The candidate also avoids remote-selector Git subprocesses when the current repository root has no authenticated portable policy association in the local database. It queries that database on every field; if an association exists, the complete selector validation still runs. The shortcut is limited to the whole-snapshot candidate, leaving the reference path unchanged.

## Completed measurement

The user stopped the reference run after sufficient evidence of improvement and requested no further waiting. The script's total elapsed time included the candidate, so it is not the reference runtime.

| Variant | Complete historical preparation | Result |
| --- | ---: | --- |
| Candidate | 437.734 seconds | All 53 snapshots completed, no fallback |
| Reference | More than 920 seconds | Stopped after completing 22 snapshots |

The observed elapsed-time ratio is greater than 2.10x. This is a single-run lower bound, not a completed reference timing or a statistical median. Candidate phases: materialization 26.258 s; capture/hydration 37.500 s; projection/encoding 251.505 s; Git writing 118.675 s. The remaining preparation time covers other production orchestration.

All 22 reference commits present at cancellation have exactly the same object IDs as their candidate counterparts. This binds their complete public trees and parent histories. The remaining candidate history has no completed reference counterpart, so full-history equivalence is **not verified**. Candidate reachable objects pass strict Git integrity checking. A representative two-turn fixture passes reference/candidate heads, reports, manifest, and object checks, including tool arguments/results, an image, and a sensitive field. Existing output-directory reuse is rejected.

The complete captured archive independently matches all 4,854 converted Pi records, including tool and image content, in sequence; all 53 cumulative snapshots and archive integrity pass verification.

Final format, workspace library/binary Clippy, no-default-features library Clippy, and diff whitespace checks pass. The maintained Rust integration target was not executed through Cargo; its representative CLI scenario was exercised directly against the compiled release binary to avoid another expensive LTO test build. Worker-failure fallback is implemented but has not been independently fault-injected. No new pipeline pass is claimed.

## Measurement protocol

Hardware: Apple M5, 10 CPUs, 16 GiB memory; macOS 26.5.2; Rust 1.97.1. Other work on the machine can affect timing. No task-owned compiler runs during measurements. Final binary linking uses ThinLTO with release optimization level 2; project release defaults are unchanged.

The runner freezes privacy dependencies with SQLite online backups, performs an unmeasured complete-final-snapshot reference pass to establish random placeholder identities, then gives each process a disposable identical dependency copy and a new source archive copy. It alternates variant order across pairs. Each complete pair must match public heads, every report, the session manifest, and snapshot count. Reachable objects must exist, and Git strict integrity checking must pass. Matching content-addressed history heads bind every historical public tree, event object, commit, and parent relationship.

Only completed stages and explicit cancellation bounds are reported. No new real-session upload, global installation, merge, or acknowledgement-path measurement is part of this work.

## Reproduction

`scripts/bench-session-preparation.py --binary EXISTING_AGIT --source LOCAL_ARCHIVE --output NEW_DIRECTORY --runs 3` performs no compilation. `--privacy-home` can select an existing dependency source; the default is the current `AGIT_HOME` or `~/.agit`. The source dependency directory is read only, and copied credentials are removed with temporary directories. Existing output directories are refused.

The internal capture command is `agit __record-pi-local-v1 PI_JSONL NEW_REPOSITORY`. The internal preparation command is `agit __prepare-session-local-v1 LOCAL_REPOSITORY BRANCH NEW_OUTPUT_DIRECTORY [--reference]`. These entries run before telemetry and normal network setup. They do not authorize publication to a real destination.

`--seeded` skips the unmeasured identity pass when the supplied dependency copy already contains complete-input placeholder identities. `--candidate-first` runs the candidate before the reference. The runner is a paired comparison and can take a long time on the reference path; it is not a short smoke command.

For a candidate-only local run, use the internal preparation entry without `--reference`, with an isolated dependency copy and a fresh output directory. This executes the same measured production preparation path without compiling or uploading.
