import { execFile } from "node:child_process"
import { homedir } from "node:os"
import { join } from "node:path"
import { Plugin } from "@opencode/plugin"

const fox = join(process.env.FOXDB_HOME || join(homedir(), ".foxdb"), "bin", "fox")

function hook(event: string, input: object): Promise<string> {
  return new Promise((resolve) => {
    const child = execFile(fox, ["hook", event, "--harness", "opencode"], {
      timeout: 1800, maxBuffer: 16 * 1024,
    }, (error, stdout) => resolve(error ? "" : stdout.trim()))
    child.stdin?.on("error", () => {})
    child.stdin?.end(JSON.stringify(input))
  })
}

export default Plugin.define({
  id: "foxdb",
  async setup(ctx) {
    const started = new Set<string>()

    async function directory(sessionID: string) {
      const session = await ctx.session.get({ sessionID }).catch(() => undefined)
      return session?.location.directory
    }

    async function remember(sessionID: string, trigger: { file?: unknown, error?: unknown }) {
      const file = typeof trigger.file === "string" ? trigger.file : undefined
      const error = typeof trigger.error === "string" ? trigger.error : undefined
      if (!file && !error) return
      const cwd = await directory(sessionID)
      if (!cwd) return
      const text = await hook("memory-context", { cwd, session_id: sessionID, file, error })
      if (text) void ctx.session.synthetic({ sessionID, text }).catch(() => {})
    }

    const registrations = await Promise.all([
      ctx.session.hook("prompt", async (event) => {
        const { sessionID } = event
        if (started.has(sessionID)) return
        const cwd = await directory(sessionID)
        if (!cwd) return
        const output = await hook("session-start", { cwd, session_id: sessionID })
        if (!output) return
        try {
          const context = JSON.parse(output).hookSpecificOutput?.additionalContext
          if (typeof context === "string") {
            if (started.size >= 256) started.clear()
            started.add(sessionID)
            event.prompt.text += "\n\n" + context
          }
        } catch {
          // Skip an unreadable hook response.
        }
      }),
      ctx.tool.hook("execute.before", async (event) => {
        if (!["read", "edit", "write"].includes(event.tool)) return
        const input = event.input as { path?: unknown }
        await remember(event.sessionID, { file: input?.path })
      }),
      ctx.tool.hook("execute.after", async (event) => {
        if (event.status === "error") await remember(event.sessionID, { error: event.error.message })
      }),
    ])

    return async () => {
      await Promise.all(registrations.map((registration) => registration.dispose()))
    }
  },
})
