# History reads and agent context

For a question about prior work, search for the topic and inspect the matching saved
turn with `agit show <ref>#n`. Use a directory when the search hit only identifies the
session. Count the bytes returned to the caller separately from the snapshot bytes the
CLI reads to validate, hydrate and parse the selection.

| Surface | Previous default | Current output |
|---|---|---|
| `show` by branch, commit, session ID, `--agent`, or inherited context | Every rendered message in the selected VIEW or native transcript, up to 2000 characters per message | Pipe, JSON and MCP show up to 16 prompt summaries of 96 characters each. The next page is explicit. A saved link identifies its commit and settled ordinal even after a VIEW edit. |
| `show --log-only` | Every rendered LOG message | Same directory, using the explicitly selected LOG. |
| `show --all`, TTY, `--tui` | Line output or interactive transcript browser | `--all` reads rendered body pages of 65536 bytes. Direct terminal reading and interactive navigation retain the full selected sequence. |
| `show ref#n`, `ref#n.k`, `ref:path` | One turn, one native event, or one file. A turn has a per-message rendering limit and can contain many messages. | Same targeted selections. MCP `show` rejects a result larger than 64 KiB and directs the caller to narrow the selection. |
| `show --raw` | Entire selected native evidence, without a total output cap | Explicit selection of up to 65536 bytes, or an error with zero evidence bytes. Use `export` to write larger selections to disk. |
| `view`, MCP `view` | A 60-character excerpt per event for every VIEW event | Pipe, JSON and MCP return 32 events per page. Interactive text retains the complete list. |
| `activity`, MCP `activity` | A cursor page of up to 50 message chunks by default, up to 256 KiB of message text | Same limits. Request another page using the returned cursor. |
| `search`, MCP `search` | 10 hits per query by default, at most 100 per page and 16 queries per batch | Same limits. Local excerpts contain up to 320 characters. Hub JSON retains the server's excerpt and grouping metadata. Human session search truncates displayed excerpts to 300 characters. |
| `log`, Timeline | 20 commit rows on a session line, each with subject and metadata. Repository branch listings show opening subjects. | Same. Timeline opens a transcript when the reader selects it. |
| `diff`, `pr`, `merge` and merge plumbing | Turn diff prints up to 10 commit subjects per side. VIEW diff prints changed IDs. `pr show` prints one PR's title and supplied merge summary with no client text cap. Merge preview prints counts and refs. | Same. The merge agent uses paged `view` and targeted `show` for evidence. Explicit shared-file patches can contain arbitrary file text. |
| `export`, publication preview, report bundles | Explicit `export` writes the complete selected LOG by default (`--view-only` selects VIEW). `share --show-preview` explicitly displays projected records. `month` writes its activity bundle to disk. | Same. Direct full exports to a file. Normal publication and report receipts contain metadata. |

The page limits refer to evidence. CLI JSON envelopes, structured fields, target notices,
and JSON-RPC framing also consume bytes. A native session or an ambiguous event can
have a prompt position without a saved turn ref. Its directory labels it as a prompt.
