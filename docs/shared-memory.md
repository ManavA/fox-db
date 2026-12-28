# Shared memory

All agents point `fox mcp` at the same `FOXDB_HOME`. The four existing MCP tools
and the CLI use the same SQLite store. Durable memory has `g:` handles, separate
from the handoff board's `h:` handles.

| Agent | Read and write before this change | Setup for shared memory |
|---|---|---|
| Claude Code | MCP notes and recall, startup brief, handoffs | Plugin supplies startup, file and failure hooks |
| Codex | MCP notes and recall, startup brief, handoffs | Plugin supplies startup, patch and shell-result hooks |
| OpenCode | MCP notes and recall in chat or CLI | Register MCP and load the optional server plugin in `plugin/opencode`. It adds quoted context to prompts and synthetic messages. The agent saves durable facts through MCP before finishing |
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
- Use `supersedes=g:…` when changing a decision. To return to a previous decision,
  point to the current decision. If an agent proposes changing a person's
  decision, the proposal appears in recall and the person's decision stays active.
- Agents can save project notes. A person can use the CLI to save an `all` or
  `machine` note. Both scopes are visible across projects in this store.
  Use `machine` for facts that apply to this machine. In other projects, the
  note omits its source project, file, source reference and session.
- Use `fox_memory op=recall q=…` or `fox find … --kind recall` for history.
  Open a `g:` handle with `fox_read target=g:…` or `fox mem show g:… --json`.
  Pass `next_cursor` as the next `cursor` to page through sources.
  `fox mem check` lists changed file evidence. A harness without file or failure
  hooks can call `fox_memory op=context` with `file` or `error`.
- Choose a distinctive error marker with at least four characters and three
  letters or digits. Match the first diagnostic line after the command status.

Hooks quote saved notes and mark them as reference data.
Shared-memory hooks never save notes from answers, prompts, files, pages or tool
output. Make a direct note to retain something. Durable records created before
direct writes were distinguished from hook capture are available to the owner via
`fox mem list`, `fox mem show` and `fox mem export`. Review the text before
editing one back into shared context.

A brief holds up to three active notes and gives preferences priority. Stale file
notes stay in history. Facts and how-to notes age out of the brief after 30 days
without confirmation or a match. Notes attributed to web pages, issues or tools
stay in recall. Project memory keeps up to 200 agent notes, evicting the oldest
unused notes first. Notes by the person have no retention limit.

Text-only MCP notes stay in recall. Include `kind` to allow automatic context.

Claude's imported memory is visible from its matching checkout by default,
including when searching all projects. Set `share_imports = true` under
`[memory]` in `config.toml` to share imports across checkouts. `fox mem stale`
always checks only the current checkout. Ambiguous import folder names stay
hidden unless sharing is enabled.

Antigravity startup memory is available through `fox_memory op=brief`.
Its tool hook can add quoted notes to tool results. A saved agent preference
enters automatic context after a person confirms it with `fox mem edit`.

## Manage notes

- `fox mem list` lists handles and status. `fox mem show g:…` opens a record.
- `fox mem edit g:… "Revised text"` edits the text under the same handle.
  `fox mem delete g:…` removes it from the store and search, including notes
  found in history. Deleting a decision leaves any earlier decisions superseded.
- `fox mem export` writes JSON Lines. Use `--all` with `list` or `export` to
  include every project.
- `fox mem capture off` turns off saving and `fox mem showing off` hides notes
  in search and automatic context for the current project. Add `--all` to apply
  a switch store-wide. Use `on` to re-enable it. Owner commands still let you
  inspect, export and delete notes with showing off. You can also set `capture`
  and `show` in `[memory]` or `[memory.projects."<project>"]` in `config.toml`.
  A store-wide off setting applies to every project.
- Set `FOXDB_MEMORY_EMPTY=1` for a reviewer session that should start without a
  brief or shared memory. `fox dispatch --reviewer` sets it for the worker.
  Hooks also honor `[hooks] skip_agents` on payloads that identify the agent.

Saving is refused when a field appears to contain credentials or other detected
private data. Health details, street addresses and private plans cannot be
recognized reliably. Leave them out of notes, even if a save would accept them.
The CLI distinguishes agent-managed sessions from ordinary CLI use by session
identity and harness information. It shares the store with processes running
under the same operating-system account.

A harness bridge can send JSON to `fox hook memory-context --harness NAME` with
`cwd` and a `file` or literal `error`. It receives matching notes or empty output.

## Project identity and removal

An indexed checkout keeps its identity when renamed on the same filesystem.
Clones and replacement directories have their own identity. An upgrade binds
legacy records when the directory at the registered path is demonstrably older
than the registration. Ambiguous legacy records stay in the store and are
available in an owner export. Keep a snapshot from before the upgrade if you plan to roll back
to a build that cannot read the current memory schema.

Linked worktrees have separate memory. When a removed worktree is pruned,
its board posts, notes and session digests move to the main checkout. A
`.git` pointer needs Git's backlink to the checkout. Project identity works with read-only Git directories. Git layouts with a
pointer and no backlink are treated as standalone folders. Dispatched workers can read their
parent project's handoffs and session digests and their assigned handoff.

`fox handoff delete h:…` removes a handoff from the current project. To remove
an imported note, delete its source file and run `fox index`.

The first store upgrade compacts SQLite and replaces the derived search index.
Close older fox processes before upgrading. Editing and deleting notes
remove old full-text entries and truncate the WAL. If a reader holds it open,
close that reader and reopen the store to finish cleanup. Exports, copied packet text and filesystem
snapshots are outside note removal. On Unix the store file is private to its owner.

The person check is a workflow guard. Processes running under the same
operating-system account can access the store directly.

## Sync design

Keep one store per machine. A future sync should transfer portable records with
stable project identity, author and date, and replacement links. Skip
machine-scoped notes. Merge by identity and retain conflicts for the owner to
resolve. Keep repository paths, session transcripts and the index local. There
is no sync implementation.
