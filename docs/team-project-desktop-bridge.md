# Team project desktop bridge

`agit rc local team-project` accepts a bounded JSON request on stdin and returns the existing local CLI envelope on stdout. The Desktop renderer chooses a typed operation, and the CLI maps that operation to a fixed Hub endpoint. It does not accept arbitrary methods, hosts, or paths from the renderer. The CLI's current authenticated Hub client owns the credential; Tauri passes no bearer token to JavaScript.

Supported operations list organizations and visible projects, create a project, list members, issue an invitation to a named organization member, preview or accept that invitation, and list explicitly assigned project sessions. An invitation token travels in the JSON body and is never placed in a Hub URL. Path segments and token syntax are validated before the request leaves the device.

The backend must deploy its project identity, invitation, and explicit session assignment APIs first. A returned member list grants project reads only; it must not be treated as permission for another person's Remote Control. Session control requires a separate creator consent and an admission check at execution time. This bridge intentionally has no implicit local session discovery or assignment operation.
