---
name: agit-skill
description: Export the AgentGit Skill bundle as a ZIP archive for clients that require manual upload.
---

# agit skill

## Synopsis

```bash
agit skill archive <ZIP>
```

Create a complete AgentGit Skill archive at `<ZIP>`. The archive contains the `agit/` directory,
its `SKILL.md` entrypoint, version marker, and command reference files. The destination must not
already exist.

Use this command for clients such as Claude Desktop that import Skills from ZIP files. Upload the
result through the client's Skill settings. The Skill's command examples require an execution
environment with `agit` on `PATH`.
