# Explicit automatic image registration into Trae

## Operating contract

`agit resume <owner/repo@branch> --as trae --register-images --cwd <project>` registers captured user PNG images through the target application's current account, then installs the restored conversation. Use `--as trae-cn` for CN. Images are taken from the archived history; the caller does not reattach them or send them to a model individually.

This is an opt-in experimental path on macOS. The supported installed builds are international Trae 3.6.24 and Trae CN 3.4.32/3.4.35 with the checked client build identities; unknown builds refuse. Node.js 22 or newer must be on PATH. The target must be logged in and the destination project must already exist in its native store. Quit the target product before invoking the command. AgentGit refuses an already-running target rather than closing an existing editor.

Registration is online and uses a temporary loopback Chromium bridge to the native package's upload-only facade. The bridge discovers the initialized package by name, not a webpack module number. It checks the explicit application, window, listener PID and account fingerprint; credentials and temporary upload grants remain inside the editor. The bridge starts a dedicated native instance and terminates only that identified instance before stopped-store installation. It sends no model request.

`--no-launch` suppresses launching the final installed conversation; it does not suppress the temporary online registration window when `--register-images` is explicit. Default resume/export paths remain offline with respect to image registration and refuse unsupported image targets rather than discarding pictures.

## Integrity and interruption behavior

Input PNGs are validated before registration. Duplicate image content is registered once per operation. A private journal under `AGIT_HOME/trae-image-registrations/` binds the selected archive content, product, project, native session identity, account fingerprint and image digests. A product lock prevents concurrent restores from controlling the same native editor.

Before any upload, the proposed native records are trial-inserted into an isolated copy of the target database. Schema or relationship failures leave the native store and remote image resources untouched. Registration results must match the source image count, content-digest key, dimensions and target account. The UI `image_id` references and model-history `image_url` references must agree under the same user turn. Ordered text/image content and image-only prompts are retained. Historical tool calls are not executed.

Each upload is marked in flight before it starts and committed to the journal immediately after a validated success. Completed registrations can be reused on the same account. An interrupted operation with an uncertain upload result stops for inspection instead of uploading again. A journal marked installing/installed likewise refuses a fresh native installation; inspect its recorded session identity and use the normal existing claim when appropriate. Do not delete a journal merely to bypass uncertainty.

The existing native installer retains stopped-application checks, new IDs, project binding, verified backups, unrelated-row preservation, authenticated encrypted readback and rollback behavior. A failure after replacement may leave a valid installed session even if CLI completion failed; inspect before retrying.

## Executed acceptance

A synthetic Pi archive contains two user PNGs in different turns. Ordinary resume without opt-in refused the image target. The same command with `--register-images` completed international restoration in 31.237 seconds and CN restoration in 121.865 seconds on the test machine. Both wrote the native session, Link and an installed journal. Authenticated readback retained both source image digests and corresponding UI/model references. The target applications were stopped after the automatic prepare/install phase.

The user reopened both native products and confirmed that both images displayed and a subsequent prompt recalled their left/right colors correctly in upload order. The new prompt did not provide the expected colors. No manual image retransmission was used. This establishes automatic registration and native history continuation on the tested builds, not a latency guarantee.

Separate bridge checks verified reuse of successful resource references, account-change refusal, uncertain-upload refusal and potentially-installed refusal. Temporary debugging listeners were closed after preparation. Real account/resource identifiers and profile keys are not repository fixtures.

## Limits

PNG user inputs only. This does not add audio/video, arbitrary documents, tool-returned images, remote-resource fallback, lossless opaque-state migration or automatic selected-session launch. Registration requires network access and consumes native account resources; a partial failure may leave uploaded images. No remote-resource deletion or automatic retry of uncertain uploads is performed. Native UI handoff remains manual. Internal native API compatibility is explicitly checked and may require revalidation after an application update.
