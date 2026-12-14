# Trae tool history and remaining media boundary

## Implemented contract

The renderer accepts visible text and function-call history with source arguments and paired output. It groups assistant text and calls under their user turn, emits completed UI plan items and `history_v2` assistant/tool records, and remints native identities. Tool argument values are data, not native identity fields, and are not remapped.

A successful empty result remains empty. Missing results receive the existing explicit interrupted-call placeholder and a failure status. Orphan result events, duplicate model call/result identities, results belonging to another message or run, and nonterminal tool tasks are refused. Imported calls are historical records; installation does not execute commands.

Structured native results retain diagnostics rather than extracting stdout and discarding other fields. The canonical generated text-result wrapper is decoded to its original text. Pi assistant tool-call messages also carry a complete zero-valued usage structure, which its runtime context estimator requires when continuing history.

## Verification status

Synthetic tests cover completed calls, empty/failed/missing output, identity localization without changing arguments, model-history ownership, native installation into a nonempty store, and refusal boundaries. Native imports of a synthetic Shell history completed in both tested macOS products, saved Links and retained the tool output on authenticated readback. The user reported the imported tool card displaying in the native interface. Fresh Trae and Trae CN tool-history exports both passed actual Pi model recall with tools disabled after the usage-field correction. Native Trae model continuation from that tool result still requires explicit confirmation; visible history alone is not that proof.

## Media is separate work

Observed native image messages contain an `image_id`; the model history uses that resource key as an `image_url`. These are not embedded image bytes or portable local paths. The client exposes upload/download/resource lookup operations. Carrying the key alone does not establish that the destination can retrieve or render its image, and the initial tool-history extension enables no image resource transport. The subsequent
[PNG image extension](user-images.md) adds validated cache capture and portable Pi restoration. Audio, video and arbitrary attachments are not covered. A controlled native image upload and subsequent resource mapping are required before enabling media restoration.

## Claude/Codex parity for internal context

`domain/install/mod.rs` preserves native JSON fields through same-format localization rather than routing them through the lossy IR. Claude thinking and Codex encrypted reasoning have preservation tests on that path. This does not reconstruct absent system prompts, process memory, provider state, or remote checkpoints. Publication filtering and cross-format rendering impose different boundaries.

Cross-format renderers rebuild text and enriched tool calls/results; opaque reasoning and native media are not generally carried. The next Trae parity target is preservation and safe restoration of selected native opaque fields within the same format, not a claim that all internal state is portable between runtimes.
