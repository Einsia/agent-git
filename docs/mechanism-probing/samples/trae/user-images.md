# Trae user-image capture and Pi restoration

## Supported path

On the tested macOS Trae and Trae CN cache layout, AgentGit captures PNG images attached to visible user messages. It resolves the exact native resource key in Chromium Simple Cache v5, validates the key hash and optional SHA-256 key trailer, checks the image-stream CRC, then validates PNG framing, dimensions and chunk CRCs. The captured message contains the PNG bytes as base64 plus a SHA-256 digest. The request URL, its signed query and cache filename are not carried into the portable image payload.

The first supported media format is PNG, limited to 16 MiB per image and the existing selected-session byte/working-memory budgets. Cache scanning is bounded and does not follow symlinks. Only observed Trae image origins and transformations are accepted. Unknown formats, missing/evicted cache entries, conflicting content for the same key, invalid checksums and exhausted budgets fail rather than silently producing a text-only transcript. AgentGit does not fetch the image over the network. If an image is unavailable, open the original image in Trae and capture the conversation again.

## Archive and replay

Images live inside the existing native record envelopes, so a successfully captured version no longer depends on the original cache, account or local file path. The private archive retains native records; publication emits only the typed image carrier and applies the existing attachment policy. A publication policy that omits attachments still controls its own output. A kept image is validated again before replay.

Cross-runtime restoration to Pi carries text and image blocks in their original user-message order, including image-only prompts. The same detail survives native source grouping and event-coordinate remapping, and the canonical message representation used by privacy projection. Unsupported target conversions are refused rather than dropping a captured image.

Typical flow is an ordinary `agit import <native-id> --from trae --into <owner/repo@branch>` (or `--from trae-cn`), followed by `agit export <owner/repo@branch> --format pi` or `agit resume <owner/repo@branch> --as pi`. The normal local identity and repository permissions apply; no new credential or environment variable is introduced.

## Verification and limits

Synthetic coverage checks exact key matching, origin/transform restrictions, key and body integrity, budgets, unsafe paths, image-only messages, ordered mixed content, source-cache deletion after capture, publication filtering, and rejection by unsupported targets. Existing text/tool restoration remains covered. The completion boundary includes the native turn-status record so a final completed image turn remains complete when a snapshot is cut for archival.

The real-image acceptance uses an existing user-authorized international Trae conversation. Ordinary CLI capture, export and Pi installation run locally. Export and installation are repeated with an empty HOME and an archive-only AgentGit home that has neither Trae cache, native links nor raw-profile keys; image digests must remain unchanged. Real transcripts, resource keys, signed URLs and image bytes stay in private scratch evidence, never repository fixtures.

The subsequent [explicit automatic image-registration extension](automatic-image-registration.md) adds PNG restoration into Trae. Tools returning images, audio/video, PDF/general attachments, arbitrary image formats, remote-only resource retrieval and hidden agent state remain unsupported. No backend deployment or system agit replacement is part of this change.

The reverse direction's native feasibility and remaining registration boundary are recorded in
[Pi-to-Trae image restoration experiment](reverse-image-experiment.md). The experiment does not
enable automatic reverse migration.
