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
type After = import("@opencode/plugin/promise/tool").ToolHooks["execute.after"]
type Prompt = import("@opencode/plugin/promise/session").SessionPrompt

test("adds the startup note to the first prompt and sends file and error notes", async () => {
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
  const { cwd, file, error } = JSON.parse(input);
  if (cwd !== process.env.FOXDB_HOME) process.exit(2);
  if (process.argv[3] === "session-start") {
    console.log(JSON.stringify({ hookSpecificOutput: { additionalContext: "startup note" } }));
  } else if (process.argv[3] === "memory-context") {
    console.log(file ? "note for " + file : "note for " + error);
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
    const notes: unknown[] = []
    const session = {
      synthetic: async (input: unknown) => { notes.push(input) },
      get: async (input: SessionArgs) => {
        assert.equal(input.sessionID, sessionID)
        return { location } as SessionInfo
      },
      hook: register,
    }
    const tool = { hook: register } satisfies Pick<Tool, "hook">
    const { default: plugin } = await import("./index.ts")
    const dispose = await plugin.setup({ session, tool } as unknown as Plugin.Context)
    const emit = async <T>(name: string, event: T) => {
      const hook = callbacks.get(name) as (event: T) => unknown
      assert.equal(typeof hook, "function")
      await hook(event)
    }
    const first = { sessionID, prompt: { text: "Fix it" } } as Prompt
    await emit("prompt", first)
    assert.equal(first.prompt.text, "Fix it\n\nstartup note")
    const second = { sessionID, prompt: { text: "Go on" } } as Prompt
    await emit("prompt", second)
    assert.equal(second.prompt.text, "Go on")

    for (const tool of ["read", "edit", "write"]) {
      await emit("execute.before", { sessionID, tool, input: { path: "lib.rs" } } as Before)
      assert.deepEqual(notes.pop(), { sessionID, text: "note for lib.rs" })
    }
    await emit("execute.before", { sessionID, tool: "bash", input: { path: "lib.rs" } } as Before)
    assert.deepEqual(notes, [])
    await emit("execute.after", { sessionID, status: "error", error: { message: "boom" } } as After)
    assert.deepEqual(notes, [{ sessionID, text: "note for boom" }])
    await dispose?.()
  } finally {
    if (previous === undefined) delete process.env.FOXDB_HOME
    else process.env.FOXDB_HOME = previous
    rmSync(store, { recursive: true, force: true })
  }
})
