# Pi-to-Trae image restoration experiment

## Status

This document records the initial native-feasibility experiment. The subsequent explicit automatic registration path is implemented and verified in [automatic image registration](automatic-image-registration.md). Default restoration still refuses unregistered images; the online bridge requires an explicit option.

## Executed observations

The native renderer's upload-only image facade registered a synthetic red/blue PNG in both international Trae and Trae CN. The upload used the application's current authenticated connection. Temporary upload grants stayed inside Trae; the experiment retained only the native resource reference and a sanitized result. Registration did not submit a chat request.

A temporary copy of the installer admitted only that registered synthetic image. It created a new international test session while the application was stopped, retaining the existing backup, source-change, unrelated-row preservation, encryption and readback checks. No production restoration guard was relaxed.

After an ordinary application restart, the user opened the imported history and confirmed the image was displayed. A subsequent question asked for the left and right colors without including the expected answer. The assistant answered left red and right blue. The experiment establishes that the imported model history can refer to a registered image and use it during continuation. Image enlargement was not independently confirmed. CN resource registration succeeded, but CN installation and continuation were not exercised in this phase.

The image reference belongs in both the visible user content (`image_id`) and the model-history user content (`image_url.url`). A local preview file alone does not establish model access; the tested path registers the resource first.

## Registration bridge boundary

The research bridge used a temporary loopback-only Chromium debugging connection to the existing renderer's upload facade. Internal module identifiers differed between the two installed products. After restarting international Trae, an attempted automated API lookup returned an uninitialized-container error. Manual native continuation supplied the acceptance evidence instead.

This does not establish a stable external upload command or an API that a normal CLI process can call. It also does not justify creating another service container, extracting credentials, or treating a cached preview as a registered resource. The temporary debugging listeners were closed and the application was reopened without debugging arguments.

## Next implementation requirements

- Establish an explicit registration bridge through the native application's authenticated upload-only operation, without starting a model task or exporting credentials.
- Bind each registration result to the selected product, account and image content. Do not reuse another product's or account's resource reference merely because it has the same shape.
- Make the online upload step visible to the caller. Registration needs a running authenticated application; database installation retains its stopped-application requirement.
- Preserve partial-success evidence and avoid blind upload or installation retries after interruption. Report which resources were registered and whether native installation completed.
- Validate input limits and upload results before changing any native store. Keep the current refusal behavior when the bridge is unavailable or unsupported.
- Verify native display, restart persistence and model continuation independently for each supported product before claiming automatic bidirectional image restoration.

Real native identifiers, resource URLs, credentials, databases and screenshots remain outside repository fixtures. The synthetic registered resources and test history were retained for follow-up inspection; existing sessions were not overwritten.

## Automatic bridge readiness follow-up

Read-only cold-start diagnostics obtained the initialized international renderer through the
native package import, `@byted-icube/ai-modules-chat`, without internal module numbers. The
default export provides `Container` and `apis.image.uploadImages`. Checking the container's
initialized state and the upload function before use succeeded after normal restarts. This
narrows the earlier uninitialized-container failure to an unresolved readiness/access issue;
it is not evidence that the native upload operation is intrinsically unusable after restart.

A research-only probe now checks the explicit product and test-window identity, permits only
a loopback debugging endpoint, waits for native readiness, and rejects an unexpected window.
Its tested default operation sends no image and no model request. All temporary listeners
were closed afterward. Batch uploads, timeout/partial-success recovery, account binding and
integration into ordinary restore commands still require verification. Debugging remains a
research transport, not an enabled production dependency.

Other investigated entry points do not currently supply an upload bridge: the desktop
implementation of the extension RPC-client factory throws an unimplemented error; the
`vscode.trae` extension object exposes MCP registration and session-stop events; and official
`trae chat --add-file` routes to generic Chat attachments rather than native image registration.

## Attachment-policy distinction

The existing attachment policy defaults to `original`; `omit` substitutes an omission notice,
and `metadata` keeps descriptive metadata without the image body. These choices apply to the
privacy/encrypted/publication projections, not ordinary push, and do not automatically delete
the original local history. Cross-runtime rendering losses are a separate boundary.

An explicitly requested text-only projection can avoid image registration, but it is not a
fallback for a failed image-preserving restore. Automatic registration must preserve the
caller's keep-images choice or fail with a clear reason; it must not silently omit images.
