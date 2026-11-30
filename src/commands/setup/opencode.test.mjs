import assert from "node:assert/strict";
import processes from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { test } from "node:test";
import plugin from "./opencode.mjs";

test("one settle per finished execution across subscriptions, with the owning directory", async (context) => {
  const calls = [];
  const spawn = context.mock.method(processes, "spawn", (_exe, args) => {
    assert.deepEqual(args, ["hooks", "settle", "--runtime", "opencode"]);
    return { on() {}, unref() {}, stdin: { on() {}, end(payload) { calls.push(JSON.parse(payload)); } } };
  });
  syncBuiltinESMExports();
  context.after(() => { spawn.mock.restore(); syncBuiltinESMExports(); });
  const types = ["succeeded", "failed", "interrupted"].map((outcome) => `session.execution.${outcome}`);
  const events = types.map((type, index) => ({ type, id: `event-${index}`, data: { sessionID: "session" } }));
  events[0].location = { directory: "/event" };
  const subscriptions = [1, 2].map(() => {
    let finish;
    const done = new Promise((resolve) => { finish = resolve; });
    const stop = plugin.setup({
      location: { directory: "/fallback" },
      session: { async get() { return { location: { directory: "/session" } }; } },
      event: { async *subscribe(options) {
        assert.deepEqual(options.types, types);
        yield* events;
        finish();
      } },
    });
    return done.then(stop);
  });
  await Promise.all(subscriptions);
  const legacy = await plugin.server({ directory: "/legacy" });
  await legacy.event({ event: { type: "session.idle", properties: { sessionID: "session" } } });
  assert.deepEqual(calls, ["/event", "/session", "/session", "/legacy"].map((cwd) => ({ session_id: "session", cwd })));
});
