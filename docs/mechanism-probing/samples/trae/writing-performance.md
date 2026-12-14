# Trae native writing performance and bidirectional acceptance

## Scope

These are local Apple Silicon debug-build observations, not a latency guarantee. Private database copies and isolated AgentGit/Pi homes were used. No database, transcript, key, or native identity is included in repository fixtures.

## Diagnosis and change

Native reads already used CommonCrypto, but native writes still performed software AES-CBC and HMAC for every page. A fixed CN database copy measured 69.685 seconds for encryption. A separate full storage-install probe measured 72.995 seconds overall: capture 7.237 seconds, insert/integrity 1.158 seconds, existing-row preservation 0.816 seconds, encryption 59.903 seconds, verification 3.355 seconds, and replacement 0.496 seconds. Its post-install capture took 3.694 seconds.

The earlier real CN command timed out after 600 seconds despite installing its session. That exact delay did not recur in the isolated baseline, so it is not attributed entirely to encryption.

The writer now uses the supported macOS system AES-CBC/HMAC path and buffers ciphertext output. Plaintext remains in the zeroizing page buffer rather than a non-zeroizing input buffer. The portable implementation remains available on other targets. Fresh salt/IV generation, authentication format, full readback comparison, existing-row preservation, stopped-app checks, durable backups, and source-change checks remain intact.

On the same fixed copy, the final writer encrypted in 0.347 seconds; decryption and verified readback measured 1.727 and 1.686 seconds respectively. An optimized real CN CLI import completed with exit 0 in 14.844 seconds, saved its Link and native cache, and the reopened native agent was healthy. This import used a fresh isolated AgentGit home and a new native identity; it did not overwrite or retry the session from the timed-out import.

## Conversion and continuation acceptance

- International/CN Trae to Pi preserved visible user/assistant text and ordering. Installed outputs were accepted by Pi's native offline exporter.
- Actual Pi model continuations recalled the earlier synthetic history markers for both source products, with tools, extensions, skills, prompt templates and context files disabled. Installed fixtures were copied before continuation and remained unchanged.
- Pi text to both Trae products preserved visible text. Manual acceptance confirmed that both native applications displayed the imported history and could continue the conversation.
- Pi histories containing unsupported tool calls were explicitly refused rather than silently truncated.
- Native Trae `finish.params.summary` is projected as the final assistant reply, not as a tool call. Its regression covers native parsing, publication and Pi rendering.

These checks establish text-history continuation, not lossless native fidelity. Opaque reasoning is not retained by the Pi text projection. Unsupported tools, media and opaque restoration contexts remain outside the supported write contract.

## Maintained checks

The Trae regression suite checks stopped-store installation, unrelated-row preservation, source/key cache invalidation, identity ownership, unsupported-content rejection and final-answer semantics. The writer compatibility test authenticates and decrypts first/subsequent generated pages with independent portable Rust primitives, rather than trusting a matching system encrypt/decrypt pair.
