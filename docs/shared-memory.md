# Shared memory

All agents point `fox mcp` at the same `FOXDB_HOME`. The four existing MCP tools
and the CLI use the same SQLite store. Durable memory has `g:` handles, separate
from the handoff board's `h:` handles.

| Agent | Read and write before this change | Setup for shared memory |
|---|---|---|
| Claude Code | MCP notes and recall, startup brief, handoffs | Plugin supplies startup, file and failure hooks and captures a structured closing note on Stop |
| Codex | MCP notes and recall, startup brief, handoffs | Plugin supplies startup, patch and shell-result hooks and captures a structured closing note on Stop |
| OpenCode | MCP notes and recall in chat or CLI | Register MCP and load the optional server plugin in `plugin/opencode`. It adds startup and tool context. The agent saves durable facts through MCP before finishing |
| DeepSeek Harness | MCP notes and recall, startup via its experimental Claude hook bridge | Enable the same bridge and load the foxdb skill. The agent uses MCP for file and error context and saves durable facts before finishing |
| Antigravity | No repo setup | Register stdio MCP in Antigravity or with `agy mcp add foxdb -- fox mcp`. Merge `plugin/antigravity/hooks.json` into workspace `.agents/hooks.json` or global `~/.gemini/config/hooks.json`, with `fox` on PATH. The agent saves durable facts through MCP before finishing |

Chat integrations that can run a **local** stdio server can use the same tools.
A remote chat must have an authorized connection to the machine running fox-db
to read its local store. Check the harness version and permissions before enabling
hooks. See the native references for [Claude Code](https://code.claude.com/docs/en/hooks),
[Codex](https://developers.openai.com/codex/hooks), [OpenCode](https://opencode.ai/docs/build/plugins/server/),
and [Antigravity](https://antigravity.google/docs/hooks/).

For manual setup, add the same events as the corresponding plugin uses. For
OpenCode's server plugin API, copy the directory `plugin/opencode` into a plugin
directory discovered by OpenCode, or add its directory to `plugins`. The agent
instructions in `skill/SKILL.md` can also be used without hooks.

## Record and recall

- Save a `preference`, `fact`, `decision`, `failed` attempt or `how-to` using
  `fox_memory op=note` with a kind or `fox mem note`. A decision needs a reason. Add a
  session, commit or file citation when available. For a commit set
  `source_type=commit` and put its ID in `source_ref`.
- Use `file` for a checkout-relative file whose current contents support the note.
  Changing or removing the file makes the note stale. Give a failed attempt a
  stable literal `error` to match future failures.
- Use `supersedes=g:…` to replace an active decision of the same scope. Each note
  links to the other. Repeated saves of the same content merge their provenance.
- Scope defaults to `project`. `all` is for cross-project knowledge. `machine`
  is also visible across projects in this store and is reserved for facts that
  apply only to this machine, such as a local build quirk. Keep local paths and
  sensitive values out of note content.
- Use `fox_memory op=recall q=…` or `fox find … --kind recall` for history.
  Read the full record with `fox_read target=g:…`, or get structured metadata
  with `mode=json` or `fox mem show g:… --json`. Pass `next_cursor` as the
  next `cursor` to page sources. `fox mem check` lists changed
  file evidence. Use `fox_memory op=context file=…` or `error=…` if your harness
  has no matching tool hook.

Briefs include at most three active notes within the existing cap. Failed
attempts surface on matching code or errors. Unconfirmed facts and how-to notes
age out of startup context after 30 days without a match. Recall retains their
history, including stale and superseded notes. Notes from the web, issues or tools
are labelled as evidence and excluded from automatic context.

A text-only MCP note keeps the older multiline recall format. Include `kind`
when saving durable memory.

The closing hook accepts up to three structured records from the final
assistant message, using a trailing `fox-memory` fenced JSON array. Harnesses
without suitable closing text can call `fox_memory op=note` before finishing.
Keep only durable, supported facts. Omit secrets, personal data and routine
progress. Never copy raw web, issue or tool content into a note. The hook reads
the supplied message and skips invalid records. It does not open transcripts.

A harness bridge can send JSON to `fox hook memory-context --harness NAME` with
`cwd` and a `file` or literal `error`. It gets evidence text or empty output.
Send `cwd`, `session_id` and `last_assistant_message` to
`fox hook session-end --harness NAME` to save a structured closing message.

## Sync design

Keep one store per machine. A future sync should transfer portable records with
stable project identity, author and date, and replacement links. Skip
machine-scoped notes. Merge by identity and retain conflicts for the owner to
resolve. Keep repository paths, session transcripts and the index local. There
is no sync implementation.
