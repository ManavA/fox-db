import assert from "node:assert/strict"
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import type { Plugin } from "@opencode/plugin"

type Session = Plugin.Context["session"]
type Tool = Plugin.Context["tool"]
type SessionInfo = Awaited<ReturnType<Session["get"]>>
type SessionArgs = Parameters<Session["get"]>[0]
type Before = import("@opencode/plugin/promise/tool").ToolHooks["execute.before"]
type Context = import("@opencode/plugin/promise/session").SessionContext
type Prompt = import("@opencode/plugin/promise/session").SessionPrompt

test("adds startup and file evidence using the published host fields", async () => {
  const store = mkdtempSync(join(tmpdir(), "fox-opencode-"))
  const previous = process.env.FOXDB_HOME
  process.env.FOXDB_HOME = store
  try {
    mkdirSync(join(store, "bin"))
    const fox = join(store, "bin", "fox")
    writeFileSync(fox, `#!/usr/bin/env node
let input = "";
process.stdin.on("data", chunk => { input += chunk });
process.stdin.on("end", () => {
  const { cwd, file } = JSON.parse(input);
  if (cwd !== process.env.FOXDB_HOME) process.exit(2);
  if (process.argv[3] === "session-start") {
    console.log(JSON.stringify({ hookSpecificOutput: { additionalContext: "startup note" } }));
  } else if (file === "lib.rs") {
    console.log("file note");
  }
});
`)
    chmodSync(fox, 0o700)

    const sessionID = "fixture" as SessionArgs["sessionID"]
    const callbacks = new Map<string, unknown>()
    const register = async (name: string, callback: unknown) => {
      callbacks.set(name, callback)
      return { dispose: async () => { callbacks.delete(name) } }
    }
    const location = { directory: store } satisfies Pick<SessionInfo["location"], "directory">
    const session = {
      get: async (input: SessionArgs) => {
        assert.equal(input.sessionID, sessionID)
        return { location } as SessionInfo
      },
      hook: register,
    } satisfies Pick<Session, "get" | "hook">
    const tool = { hook: register } satisfies Pick<Tool, "hook">
    const { default: plugin } = await import("./index.ts")
    const dispose = await plugin.setup({ session, tool } as unknown as Plugin.Context)
    const emit = async <T>(name: string, event: T) => {
      const hook = callbacks.get(name) as (event: T) => unknown
      assert.equal(typeof hook, "function")
      await hook(event)
    }
    const system: Context["system"] = []
    await emit("prompt", { sessionID } as Prompt)
    await emit("context", { sessionID, system } as Context)
    assert.deepEqual(system.map(part => part.type === "text" && part.text), ["startup note"])

    for (const tool of ["read", "edit", "write"]) {
      await emit("execute.before", { sessionID, tool, input: { path: "lib.rs" } } as Before)
      await emit("context", { sessionID, system } as Context)
      assert.deepEqual(system.pop(), { type: "text", text: "file note" })
    }
    await dispose?.()
  } finally {
    if (previous === undefined) delete process.env.FOXDB_HOME
    else process.env.FOXDB_HOME = previous
    rmSync(store, { recursive: true, force: true })
  }
})
