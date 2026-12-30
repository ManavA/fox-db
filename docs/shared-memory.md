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
  A replaced decision has no row of its own: the active one names it on a `Replaced` line. While
  the new one is unverified and so not shown, the replaced one shows and says so. Of two
  notes that say nearly the same and match equally well, the newer comes first. Link them with
  `supersedes` to fold the old one away.
- An answer keeps the three best rows, rows that hold enough of the question, and rows that hold a
  part of the question no better row holds. The last line counts the rest, for example
  `4 weaker matches left out · cursor=5`. Pass that cursor to see them.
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
stay in recall.

A project keeps 200 agent notes active, decisions aside. When a save goes over that, the note
that was saved, confirmed or shown longest ago moves to the archive, and the reply says so.
Nothing is deleted. Decisions and notes by a person always stay active.
An archived note leaves the brief, the hooks and `fox mem list`. Recall shows the best five
matches from the archive, marked `archived`, and counts the rest as weaker matches. The best of
them is among the first three rows. It comes first only when no active note is about the question. Saving the same note again or
`fox mem restore g:…` makes it active again. `fox mem delete g:…` removes it for good.

Text-only MCP notes stay in recall. Include `kind` to allow automatic context.

Claude's imported memory is visible from its matching checkout by default,
including when searching all projects. Set `share_imports = true` under
`[memory]` in `config.toml` to share imports across checkouts. `fox mem stale`
always checks only the current checkout. Ambiguous import folder names stay
hidden unless sharing is enabled.

Antigravity uses `fox_memory op=brief` for startup memory. Its tool hook adds
quoted notes to tool results. An agent's preference or decision enters automatic
context after a person confirms it with `fox mem edit`.
## Manage notes

- `fox mem list` lists handles and status. `fox mem show g:…` opens a record.
  `fox mem list --archived` lists the archive and `fox mem restore g:…` takes a note back.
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
- `fox mem sessions on` keeps a digest of each session when it stops. It is off by default. See
  [Session transcripts](usage.md#session-transcripts) for what is stored and how to delete it.
- Set `FOXDB_MEMORY_EMPTY=1` for a reviewer session that should start without a
  brief or shared memory. `fox dispatch --reviewer` sets it for the worker.
  Hooks also honor `[hooks] skip_agents` on payloads that identify the agent.

Saving is refused when a field appears to contain credentials or other detected
private data. Health details, street addresses and private plans cannot be
recognized reliably. Leave them out of notes, even if a save would accept them.
The CLI distinguishes agent-managed sessions from ordinary CLI use by session
identity and harness information. It shares the store with processes running
under the same operating-system account.

A newer Fox can recognize more kinds of secrets than the one that saved a note.
`fox mem scrub` lists the saved text of the whole store that holds something Fox
now hides, and changes nothing. It reads notes with their other versions,
proposals, handoffs, session digests, and the tasks and plans of agents.
`fox mem scrub --yes` replaces that text with `[redacted]` in the store and its
search index, and keeps the rows. `fox mem scrub --yes ID...` does so only for the
rows you name. Run it on each of your computers. Memory imported from Claude Code
is a copy of your own files, so edit those. Replace the secrets themselves as well.
A Mailchimp key looks like a content hash with a region (`<hash>-us12`), so Fox
hides both.

A harness bridge can send JSON to `fox hook memory-context --harness NAME` with
`cwd` and a `file` or literal `error`. It receives matching notes or empty output.

## Sync between your computers

Sync brings the notes of the projects you choose to your other computers. It is off by default.
fox does not connect to anything. It writes change packets and reads them, and another
program carries them over its own secure connection.

- `fox mem sync on` and `off` set the current project, or name one: `fox mem sync on PROJECT`.
  A project syncs only when it is on at both ends.
- `fox mem sync on --scope all` also shares notes with the scope `all`. File evidence of these
  notes counts as stale on the other computers. Notes with the scope `machine` never leave.
- `fox mem sync status` shows what is on, notes held back because they look private and the
  projects of other computers that match none here. Add `--json` for programs.
- `fox mem sync changes --peer ID` prints what that computer lacks.
  `fox mem sync apply --peer ID` reads such a packet from standard input and prints counts.
  `ID` is any fixed name for the other computer. `apply --name NAME` gives the name that notes show.

A project is recognized by its first commit and its `origin` remote, without login or protocol.
Its folder does not matter. A plain folder, a shallow clone or a fork with another remote waits.
Take its key from `fox mem sync status` and run `fox mem sync map KEY` in the matching checkout,
on either computer. A project goes with one project of each other computer. Turning sync off
and on again forgets such a mapping.

Notes can move into a project from another one, for example when a linked worktree is removed.
If sync was off there, they wait. `fox mem sync status` counts them. Run `fox mem sync on`
again to share them.

What happens to notes:

- An edit replaces the text everywhere. If two computers edit the same note before they sync, both
  show the same version afterwards. A person's version wins over an agent's, then the one with
  the later logical clock. Computer clocks play no part. `fox mem show` lists the other versions.
  They stay until the note is deleted, at most eight for each note.
- What a person wrote on another computer has the author `person at "NAME"` here, in the brief, in
  recall and in `fox mem show`. Only what you wrote or confirmed at this computer says `person`.
  With `--json`, such a note has `"person": false` and `person_at`.
- If two decisions replace the same one, one of them becomes active on every computer and the other
  is superseded. An agent's replacement of a person's decision stays a proposal.
- A deletion wins over any edit. An id without text stays behind, so a computer that was offline or
  restored from a backup cannot bring the note back. Two kinds of notes can still return
  from a backup made before the upgrade to schema 52: a decision deleted before the upgrade, and
  a note with scope `all` whose first project was no longer indexed at the upgrade.
- A note with 20 or more sources that was edited before the upgrade can show its older text after
  such a backup is restored. The edit is then listed as another version.
- Rarely, two copies of one store that were used separately before the upgrade to schema 52 give
  different notes the same id. Such notes become one, and `fox mem show` lists the other text.
  Deleting it deletes both.
- Received notes count toward the 200 active agent notes. Each computer has its own archive, so
  a note can be archived here and active there. Its text still syncs, and deleting it deletes it
  everywhere. An edit by a person makes it active on every computer.
- fox before schema 54 deletes agent notes above 200 on its own computer only. After the upgrade,
  such notes come back here from another computer that still has them.
- With saving off, a project receives nothing until you turn saving on. With showing off,
  received notes stay hidden.
- A note saved separately on two computers with the same text stays two notes. The brief shows
  it once.

### Packets for programs

A packet is JSON Lines. `hello` carries the format number, a random device id, and the key, name
and `have` cursor of each project that is on. `project` starts the notes of one project and says
where they begin. `note` and `deleted` carry one record each. `end` gives the number of notes
and whether there are `more`. A packet holds up to 500 notes (`--max` for fewer) and about 1 MiB.

To sync, run `changes` on one computer and `apply` on the other, then the same in the other
direction. Repeat while either `apply` answers `"again": true`. The first packets only
introduce the projects. The cursors travel in the packets, so there is nothing to store. If a packet
is cut, `apply` uses its complete lines, answers `"complete": false`, and the next one continues
there. Applying a packet twice changes nothing.

`fox mem sync status --json` tells a program on this computer what is on:

- `protocol`: the number of the packet format, the same as `format` in `hello`. Two computers need
  the same number to sync.
- `device`: the random id in this computer's packets.
- `projects`: one entry for each project that is on. `project` is its name and `folder` the
  absolute path of its checkout here. Only this output names the folder: the text output and
  packets leave it out. `key` is the project's key and `mapped` lists the keys that also count as
  this project. `peers` lists the computers that share it. `notes`, `moved_in` (waiting for `on`),
  `deleted`, `with_other_versions` and `held_back` (look private) are counts.
- `all`: the same counts and `peers` for notes with scope `all`, or only `"on": false`.
- `peers`: each known computer as `peer`, the time of its `last` packet in Unix seconds, and the
  projects `waiting` for a match here, each with `key` and `label`.

## Project identity and removal

A checkout keeps its project record when its directory identity survives a move.
A clone or replacement directory gets its own record.
A backup can preserve the project marker while changing the directory identity.
A person can reconnect its memory by running `fox mem attach --project NAME` in their own terminal from the restored checkout.
Use `fox mem list --all` to find the original name.

- An upgrade binds a path-only record when at least half the sampled indexed size and time stamps still match.
- If fewer stamps match, an upgrade requires at least one matching stamp, both the checkout and its Git directory (if any) to predate registration, and a majority of sampled file paths still present, with at least three present.
- An upgrade leaves the record unbound when the checkout path, Git directory or project kind disagrees, a saved marker conflicts, a directory birth time is at or after registration, or the evidence is insufficient.

When saved memory is waiting, index, status, queries and the session brief give the counts and the attach command.
The brief can also find saved memory in a linked worktree whose main checkout was deleted.
Attach keeps the named project and moves notes, session digests, handoffs and board posts into it while preserving their handles.

All checkouts in a repository share one memory. Notes, proposals, handoffs, board posts,
session digests, sync and the capture and showing switches belong to the main checkout's
project, whichever worktree uses them. Removing a worktree removes none of them. Records that an
older build kept under a worktree move to the main checkout's project on the next use.
A linked checkout's Git directory must point back to it.

A note about a file is stale when its text matches the file in none of these: the checkout you
ask from, the main checkout and the worktree the note was saved in. A note about a change that is
not merged yet is therefore current everywhere. It becomes stale when that worktree is removed
and the main checkout never got the change.

Dispatched workers can read the dispatching project's handoffs and session
digests when it is the parent project. A registration's parent name is for display.

Delete an imported note's source file and run `fox index` to remove it.
Editing or deleting notes also removes old search entries and
truncates the write-ahead log. If a reader blocks cleanup, close it and reopen
the store. `fox handoff delete h:…` also removes the title from board snapshots.
Exports, independently copied text, and filesystem snapshots retain their copies.

## Upgrade and rollback

Close older fox processes before upgrading. If one registers a project during
the upgrade, the next open can reconnect its row when the directory predates
the registration. Restart existing agents to load the current memory rules.

The upgrade checks for free space of at least twice the database size before
changing the schema. Older stores remain available to their original fox
version if the space check stops the upgrade. To roll back, restore a snapshot taken **before**
upgrading. Close all fox processes and save the store and any write-ahead log
together for that snapshot. Older builds do not understand decision
replacements recorded by newer builds. A build from before schema 54 that still runs on an
upgraded store hides archived notes. Each time it saves a note in a project that has 200 active agent
notes, it deletes the oldest of them for good, decisions included. When it saves the text of an archived note again, the note leaves the archive but stays
hidden until a current build saves a note in that project or finds it. Restart those processes.
