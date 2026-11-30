// agentgit-opencode-plugin __AGIT_PLUGIN_VERSION__
// Written by `agit setup`, which replaces it with its own newer version; `agit setup --remove-skill`
// removes it with the rest of agit's OpenCode files.
// When an OpenCode conversation becomes idle, it hands that conversation's id and folder to agit,
// which settles the finished turn and, in a folder that uploads by itself, uploads it. Nothing is
// read from the conversation here and nothing leaves this computer from this file. agit runs
// detached, so OpenCode never waits for it; when agit is not installed nothing happens.
import { spawn } from "node:child_process";

const AGIT = "__AGIT_EXE__";

function settle(session, directory) {
  if (typeof session !== "string" || !session || typeof directory !== "string" || !directory) return;
  try {
    const child = spawn(AGIT, ["hooks", "settle", "--runtime", "opencode"], {
      detached: true,
      stdio: ["pipe", "ignore", "ignore"],
    });
    child.on("error", () => {});
    child.stdin.on("error", () => {});
    child.stdin.end(JSON.stringify({ session_id: session, cwd: directory }));
    child.unref();
  } catch {}
}

const server = async ({ directory }) => ({
  event: async ({ event }) => {
    if (event?.type !== "session.idle") return;
    settle(event.properties?.sessionID, directory);
  },
});

const types = ["session.execution.succeeded", "session.execution.failed", "session.execution.interrupted"];
const seen = (globalThis[Symbol.for("agentgit.opencode.settled")] ??= new Set());

function setup(ctx) {
  const controller = new AbortController();
  async function listen() {
    for await (const event of ctx.event.subscribe({ types, signal: controller.signal })) {
      const session = event.data?.sessionID;
      if (!types.includes(event.type) || !session || !event.id || seen.has(event.id)) continue;
      let directory = event.location?.directory;
      if (!directory) {
        try {
          directory = (await ctx.session.get({ sessionID: session }))?.location?.directory;
        } catch {}
      }
      directory ||= ctx.location?.directory;
      if (!directory || seen.has(event.id)) continue;
      seen.add(event.id);
      if (seen.size > 4096) seen.delete(seen.values().next().value);
      settle(session, directory);
    }
  }
  void listen().catch((error) => {
    if (!controller.signal.aborted) console.error("agit: OpenCode event subscription stopped", error?.name);
  });
  return () => controller.abort();
}

export default { id: "agit", server, setup };
