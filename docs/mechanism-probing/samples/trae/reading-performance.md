# Trae native reading performance

## Scope and method

This is a local macOS Apple Silicon measurement, not a cross-platform benchmark or a release SLO. The shared Trae storage reader serves both `trae` and `trae-cn`; the products select different stores, not different decryption algorithms.

The local international database was 9,076,736 bytes without a WAL. The CN database was 193,916,928 bytes with a 3,930,512-byte WAL. Fixed private copies were used for cryptographic stage measurements. They are not repository fixtures and are not included here. All reconstructed databases passed SQLite integrity checks; the baseline and optimized plaintext digests matched for each fixed input.

An independent Rust probe compiled the original and updated crypto source against the same dependencies and measured decryption, integrity checking, a session-count query and file hashing separately. Single observations below describe this machine and workload; they are not statistical latency guarantees. The stage probe's later runs used the new native hasher, so their hash time must not be attributed to the original hasher.

## Root cause

The old reader did expensive work before its small session query:

1. Hash the entire database and sidecars repeatedly around copy and capture.
2. Authenticate and decrypt the entire database, even for one selected session.
3. Initialize software AES state per page and decrypt one block at a time.
4. Perform unbuffered page-sized file reads and writes.
5. Repeat native capture when the same command calls resolution and reading again.

On the tested Apple Silicon build, the dependency's optional ARM AES intrinsics were not enabled; the portable software backend was used. The problem affects both products. A larger CN store amplified it, while the international store was small enough to finish.

## Fixed-input observations

| Operation | Original | Optimized |
|---|---:|---:|
| CN full decrypt, debug probe | 174.451 s | 3.731 s |
| CN full decrypt, release probe | 9.582 s | 0.795 s |
| CN single file SHA-256, debug | 14.894 s | 0.146 s |
| CN integrity check, optimized debug observation | not a changed algorithm | 0.256 s |
| CN session-count SQL query | 0.025 ms | 0.024 ms |

An intermediate experiment with reused/batched software AES reduced a fixed encrypted sample from approximately 0.8-1.0 seconds per MiB to 0.35 seconds per MiB. Using macOS CommonCrypto for authenticated-page AES-CBC and HMAC removed that debug/software bottleneck. Buffered I/O then reduced the full-store decrypt observation further. Repeating source SHA-256 checks uses CommonCrypto too; the checks are retained rather than removed.

The decryption comparison is about 47x in the debug probe and 12x in the release probe. SQL lookup is not the dominant cost. Disk copying of the CN database plus WAL was measured separately at 0.419 s.

## CLI acceptance

The optimized CLI remained a debug build. No system `agit` replacement or native Trae write was performed. Each command used a private test `AGIT_HOME`, a separately provisioned key, and the existing explicitly selected test session.

| Command | CN | International |
|---|---:|---:|
| `import <id> --from <product> --link-only` | 9.396 s | 3.877 s |
| `show <id> --all` | 9.527 s | 0.511 s |
| `show <id> --raw` | 9.372 s | 0.500 s |

All exited successfully. The previous CN debug import had not completed within a 900-second timeout; that is a lower bound, not a measured completed duration. International raw output matched the earlier working CLI byte-for-byte, and both formatted outputs retained the expected test history. Startup/cache/load differences mean these single command observations should not be treated as stable service-level targets.

## Safety-preserving changes

- Use macOS system AES-CBC and HMAC-SHA512 for the already supported macOS native path. Keep constant-time tag comparison and authenticate before decryption.
- Reuse initialized crypto state; retain the portable Rust fallback with batched block processing.
- Use a streaming native SHA-256 implementation on macOS. Keep full source and sidecar digest comparisons.
- Buffer sequential database/WAL I/O. Flush before WAL-driven truncation and sync the completed output before opening it.
- Retain at most one private authenticated capture per thread. Reuse requires the same path, key and caller limits, with full native source checks before and after reading. A missing/changed key or source, incompatible limits, or a read failure evicts it. The native file is not replaced with a persistent decrypted cache.
- No change to the ciphertext profile, supported schema, row ownership, publication policy or stopped-application installation requirements.

## Verification contracts

The existing authenticated-page/WAL tests cover wrong keys, corruption, stale tails, incomplete tails, committed replay and streaming equivalence. Additional contracts compare native streaming SHA-256 with Rust SHA-256 across chunk boundaries, and verify capture reuse followed by invalidation on key changes and source removal. The nonempty-store install regression still validates unrelated-session preservation and explicit rejection paths.

The initial implementation's remaining limits still apply: text-only restoration, manual native hand-off, a private raw-profile key, and no automatic selected-session launch or full historical-revision archive support. This change resolves the observed reading bottleneck; it does not turn those independent unimplemented capabilities into supported ones.
