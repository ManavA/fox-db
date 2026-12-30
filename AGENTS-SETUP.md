# Setting up fox-db (for AI agents)

fox-db gives Claude Code, Codex and other coding agents a local code graph for
finding callers and tracing change impact. For callers, impact or tracing, call fox_graph first. For literal strings, use grep.
For a shared API, use `fox_graph` with `rel=callers` or `rel=impact`. After a
signature change, run `fox check` before stopping to list untouched `certain` callers.
Agents using the same fox-db store share durable memory and handoffs.
See [shared memory](docs/shared-memory.md) for hooks and setup by harness. [Command reference](docs/usage.md) · [Shared workflows](docs/multi-agent.md)

Follow this guide from top to bottom. Run the `sh` blocks as written except where
a comment gives a substitution. `scripts/docs-test.sh` exercises those blocks in
a scratch home.

## Rules (read first)

- **Ask before changing any harness setting.** Registering the MCP server, adding hooks, copying
  the skill and editing `AGENTS.md` all change the user's environment. Show the user what you
  will run and get a yes for each harness. Installing the binaries into `~/.foxdb` needs no
  harness change.
- **Back up a settings file before you edit it** (the commands below do), and edit it only with
  the commands shown or the harness's own CLI (`claude mcp add`, `codex mcp add`).
- **Never edit harness memory files**: `CLAUDE.md`, `~/.claude/projects/*/memory/`, Codex
  memories or any other file an agent writes for itself. fox-db only reads them.
- Never use `sudo`; everything installs under the user's home.
- Never delete `~/.foxdb` unless the user asked to uninstall: it holds their index and handoff board.
- Do not start `foxd` as a system service without asking; it is optional.
- If a step fails, stop and report the exact output instead of improvising around it.

## 1. Prerequisites

```sh runnable
uname -sm                                   # a prebuilt binary if the release has one for this machine, else a source build
git --version
command -v curl >/dev/null || command -v wget >/dev/null && echo "download: ok" || echo "no curl or wget (source build)"
command -v cargo >/dev/null && cargo --version || echo "cargo: missing (needed only for a source build)"
for h in claude codex opencode jq; do command -v "$h" >/dev/null && echo "found $h" || echo "no $h"; done
[ -z "${FOXDB_HOME:-}" ] || [ "$FOXDB_HOME" = "$HOME/.foxdb" ] || echo "FOXDB_HOME=$FOXDB_HOME is not ~/.foxdb: read the note below before going on"
```

The repository is public; no GitHub login is needed. You need either curl or wget (for a
prebuilt release asset, where the release has one for this machine) or `cargo` 1.88 or newer for
a source build (install from https://rustup.rs if missing, after asking). `jq` is needed only
for the Claude Code hooks step. Note which harnesses were found: you will set up only those.

This guide uses the default data directory `~/.foxdb`. If `FOXDB_HOME` is set to anything else,
ask the user to unset it for fox-db (simplest). Otherwise replace `~/.foxdb` and `$HOME/.foxdb`
with that directory in every command and snippet below, and make sure each harness passes the same
`FOXDB_HOME` to `fox`; the installer and `fox` follow `FOXDB_HOME`, the snippets below do not.

## 2. Build or install

If the user named a local checkout (for example "set up fox-db from ~/fox-db"), `cd` into it and
run `scripts/install.sh --source` instead of the block below, so that checkout is what gets built
(without `--source` the installer prefers the v0.5.0 release asset where there is one).
Otherwise clone the repository and run the installer from inside the clone:

```sh
git clone https://github.com/ManavA/fox-db.git && cd fox-db
```

```sh runnable
scripts/install.sh
export PATH="$HOME/.foxdb/bin:$PATH"
fox --version
```

`scripts/install.sh` picks the release asset for this machine (`uname`: Linux or macOS, x86_64 or
arm64; releases from v0.2.4 have all four, v0.2.2 only Linux x86_64), downloads it and its `.sha256`
from the GitHub release with curl or wget (no login) and checks the checksum; without an asset it
builds `fox` and `foxd` from source with cargo (cloning tag v0.5.0 when run outside a checkout).
`FOXDB_RELEASE_URL` overrides where the asset is downloaded from.
It copies them to `~/.foxdb/bin` (or `$FOXDB_HOME/bin`) and the skill to `~/.foxdb/skill/`, and
touches nothing else. `--source` forces a source build; `--tarball FILE` installs a tarball you
already downloaded. The prebuilt Linux binary needs glibc 2.35 or newer (2.39 for v0.2.2); on an
older system the installer falls back to a source build. Expected last line: `fox 0.5.0`.

A source build takes several minutes (over 5 on a busy machine). If your tool calls have a time
limit, run `scripts/install.sh` in the background with its output going to a log file, and poll
the log until it prints `installed fox 0.5.0`.

Ask the user whether to add `export PATH="$HOME/.foxdb/bin:$PATH"` to their shell profile.
The harness entries below use absolute paths, so they work without it.

## 3. config.toml

All settings are optional. Create the file only if it does not exist:

```sh runnable
mkdir -p ~/.foxdb
[ -f ~/.foxdb/config.toml ] || cat > ~/.foxdb/config.toml <<'EOF'
# foxdb settings; every key is optional. Reference: docs/usage.md#config
# Agents whose name or type matches get no SubagentStart brief (zero-context reviewers).
[hooks]
skip_agents = ["egm-*", "*goldfish*", "*reviewer*"]
# Opt-in tool hooks (step 6, "Tool hooks"); each also needs its Claude Code hook entry.
fact_gate = false
grep_context = false
prompt_context = false
task_context = false
# Restate the swarm board protocol in SubagentStart briefs (docs/multi-agent.md).
swarm_board = false
# Opt-in stop gate (step 6, "Stop gate"): block a stop once while certain callers of a changed
# signature are not in the diff.
stop_check = false
EOF
cat ~/.foxdb/config.toml
```

For Swift projects, `[module_tags]` maps Xcode module names to platform tags; see
`config.example.toml` in the repository.

## 4. Index the user's projects

Ask the user which projects to index (any git repositories). Index each one once; after that
fox-db refreshes in the background whenever an agent uses it there:

```sh runnable
cd ~/src/my-app            # replace with each of the user's project directories
fox index .
fox status
```

Expected: `fox index` prints one line ending in the file, section and symbol counts and a time
in ms; `fox status` lists the project with `*` in front of it and `indexed ... ago`. A very large
project (tens of thousands of files) can take a few minutes the first time; run it in the
background and poll.

## 5. MCP registration

### Plugin (Claude Code and Codex)

For Claude Code and Codex, the fox-db plugin in this repository does steps 5 to 7 in one go,
without editing any settings file: it brings the MCP server, the hooks of step 6 and the
skill of step 7, and in Claude Code it also puts `fox` on the agent's PATH. It runs the `fox`
installed in step 2 (`~/.foxdb/bin/fox`, or `$FOXDB_HOME/bin/fox`); without one, the tools fail and
the session-start hook says how to install it. Ask the user whether they want the plugin or the
manual steps; for each harness use one or the other, never both, or every tool and hook runs twice.

```sh
claude plugin marketplace add ManavA/fox-db && claude plugin install foxdb@foxdb
codex plugin marketplace add ManavA/fox-db && codex plugin add foxdb@foxdb
```

In Claude Code the tools are named `mcp__plugin_foxdb_foxdb__fox_find` and so on, and the skill
`foxdb:foxdb`. Codex asks the user to review the plugin's hooks in `/hooks` before they run.
If you used the plugin for a harness, skip that harness in steps 5 to 7 and go on to step 8. To
remove it: `claude plugin uninstall foxdb@foxdb` and `claude plugin marketplace remove foxdb`, or
`codex plugin remove foxdb@foxdb` and `codex plugin marketplace remove foxdb`.

Without the plugin: the server is `<home>/.foxdb/bin/fox mcp` over stdio. Use the absolute path; the commands
below fill it in from `$HOME`.

### Claude Code

```sh runnable needs=claude
claude mcp add --scope user foxdb -- "$HOME/.foxdb/bin/fox" mcp
```

### Codex

This backs up `~/.codex/config.toml` (once, before the first change), registers the server and
adds two settings to its entry:

```sh runnable needs=codex
mkdir -p ~/.codex
[ ! -f ~/.codex/config.toml ] || [ -f ~/.codex/config.toml.foxdb-backup ] || cp ~/.codex/config.toml ~/.codex/config.toml.foxdb-backup
codex mcp add foxdb -- "$HOME/.foxdb/bin/fox" mcp
grep -q '"FOXDB_SESSION"' ~/.codex/config.toml || {
  awk '{ print } $0 == "[mcp_servers.foxdb]" { print "env_vars = [\"FOXDB_AGENT\", \"FOXDB_PARENT\", \"FOXDB_HOME\", \"FOXDB_SESSION\", \"FOXDB_NO_GLOBAL\"]"; print "tool_timeout_sec = 60" }' \
    ~/.codex/config.toml > ~/.codex/config.toml.foxdb-new &&
  cat ~/.codex/config.toml.foxdb-new > ~/.codex/config.toml && rm ~/.codex/config.toml.foxdb-new
}
codex mcp get foxdb
```

The `env_vars` line forwards the agent identity variables (Codex passes a server only the
variables it names); `tool_timeout_sec = 60` covers `fox_memory op=wait`, which returns within
50 s. The edit uses awk rather than `sed -i`, whose syntax differs between Linux and macOS.

### opencode

Add to the user's `opencode.json` (global: `~/.config/opencode/opencode.json`), merging with any
existing `mcp` key, after backing the file up. Replace `/path/to/home` with the user's home:

```json
{"mcp": {"foxdb": {"type": "local", "command": ["/path/to/home/.foxdb/bin/fox", "mcp"]}}}
```

opencode puts MCP tools behind its Code Mode by default.

### T3 Code

T3 Code runs Claude Code, Codex and opencode with their own settings, so registering fox-db with
each harness as above is enough; each T3 thread then shares the same index and board. Read
[docs/t3code.md](docs/t3code.md) for the identity caveat (all Codex threads under one T3
app-server look like one fox-db agent unless `FOXDB_AGENT` is set per thread) and for
`fox switch --for t3`.

### DeepSeek Harness

This section was written from the dsh 0.4.0-alpha.1 docs and has not been run against a live dsh
yet. Check each step with `dsh --profile <name> --dump-config`.

dsh reads extra plugins from a patch file: `~/.dsh/cordis.patch.yml` for every profile, or
`~/.dsh/profiles/<name>/cordis.patch.yml` for one (`$DSH_HOME` replaces `~/.dsh`). Back the file
up if it exists and add this row to it. Replace `/path/to/home` with the user's home:

```yaml
- insert:
    - id: mcp-foxdb
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: foxdb
        transport: stdio
        command: /path/to/home/.foxdb/bin/fox
        args: [mcp]
        cwd: !!js process.cwd()
```

The tools are then named `mcp__foxdb__fox_find` and so on. dsh passes its environment on to the
server, except `DSH_*` and names that look like credentials, so `FOXDB_HOME` and the agent
identity need no entry.

Skill: dsh reads skills from `~/.dsh/skills`.

```sh
mkdir -p ~/.dsh/skills/foxdb && cp ~/.foxdb/skill/SKILL.md ~/.dsh/skills/foxdb/
```

Hooks are optional, and dsh marks its bridge for Claude Code hooks as experimental. Ask first.
Save this as `~/.dsh/foxdb-hooks.json`:

```json
{"hooks": {
  "SessionStart": [{"hooks": [{"type": "command", "timeout": 5, "command": "/path/to/home/.foxdb/bin/fox hook session-start --harness dsh"}]}],
  "SubagentStart": [{"hooks": [{"type": "command", "timeout": 5, "command": "/path/to/home/.foxdb/bin/fox hook subagent-start --harness dsh"}]}],
  "SubagentStop": [{"hooks": [{"type": "command", "timeout": 30, "command": "/path/to/home/.foxdb/bin/fox hook subagent-stop --harness dsh"}]}]
}}
```

Then add a second row under the same `insert`:

```yaml
    - id: hooks-foxdb
      name: '@deepseek-ai/dsh-hooks-claude-code'
      config:
        configPath: /path/to/home/.dsh/foxdb-hooks.json
```

The hooks give each session and subagent the project brief and register them as `deepseek` agents.
Per its docs the bridge does not pass a subagent's closing text, so no report is saved from
`SubagentStop`; have subagents post with `fox_memory op=post`. It has no PreCompact, and fox-db's
stop gate stays off there because dsh never says that a stop hook already ran.

`fox dispatch --harness dsh` runs a dsh worker, and `fox switch --for dsh` prints a message to
paste into a dsh session: see [docs/multi-agent.md](docs/multi-agent.md).

### Other harnesses

Any MCP client that can launch a stdio server: command `/path/to/home/.foxdb/bin/fox`, argument
`mcp`. Forward `FOXDB_AGENT`, `FOXDB_PARENT`, `FOXDB_HOME` and `FOXDB_SESSION` if the harness
filters the environment.

## 6. Optional hooks

Hooks give every session a short project brief and let subagents report back on the board.
Each is a command hook that prints nothing and exits 0 on any error or after 1.5 s. Ask first.

| Hook | What it does | Cache safety |
|---|---|---|
| `SessionStart` | Project brief (current gate, open milestones, board), capped at 9,500 characters | Runs once per session, before the first prompt, so it is part of the cached prefix |
| `SubagentStart` | A ~1,500-character brief for the helper and a pointer to the parent's board snapshot; skipped for agents matching `skip_agents` | The snapshot is frozen per parent session, so sibling subagents get byte-identical text |
| `PreToolUse` on `StructuredOutput`, `PostToolUse` on `SubagentHandback` | Claude Code only: saves a report the helper delivers through one of those tools; prints nothing | Injects nothing |
| `SubagentStop` | Saves the helper's final message as a report on the board; prints nothing | Injects nothing |
| `PreCompact` | Saves a handoff packet before compaction; for Claude Code, prints a few lines asking the compaction summary to keep each file's exact path with what was done or decided there, the symbols being edited, ruled-out leads and the packet handle | Injects no context: Claude Code hands the lines to the summariser as instructions; the following session start adds one line |

The plugin can add saved evidence when a file or error matches a current note.
The other tool and prompt hooks below are opt-in. See [shared memory setup](docs/shared-memory.md).

### Claude Code hooks

This backs up `~/.claude/settings.json` (once: a second run keeps the first, pre-fox-db backup),
then adds the hooks above, replacing any earlier fox-db entries and keeping everything else:

```sh runnable needs=jq
mkdir -p ~/.claude && f=~/.claude/settings.json && { [ -f "$f" ] || echo '{}' > "$f"; }
[ -f "$f.foxdb-backup" ] || cp "$f" "$f.foxdb-backup"
jq '
  def foxhook(ev): {hooks: [{type: "command", timeout: (if ev == "subagent-stop" or ev == "subagent-report" then 30 else 2 end),
    command: ("H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook " + ev + " --harness claude; exit 0")}]};
  def notfox(m): all(.hooks[]?; (.command // "") | contains(if m then "hook subagent-report" else ".foxdb/bin/fox" end) | not);
  .hooks //= {}
  | reduce (["SessionStart","session-start"], ["SubagentStart","subagent-start"],
            ["PreToolUse","subagent-report","StructuredOutput"], ["PostToolUse","subagent-report","SubagentHandback"],
            ["SubagentStop","subagent-stop"], ["PreCompact","pre-compact"]) as [$e, $v, $m]
      (.; .hooks[$e] = ([(.hooks[$e] // [])[] | select(notfox($m))] + [(if $m then {matcher: $m} else {} end) + foxhook($v)]))
' "$f" > "$f.foxdb-new" && mv "$f.foxdb-new" "$f"
jq -r '.hooks | keys[]' "$f"
```

Expected output: `PostToolUse`, `PreCompact`, `PreToolUse`, `SessionStart`, `SubagentStart`, `SubagentStop` (plus any events
the user already had).

### Tool hooks (opt-in)

These hooks are off unless set to `true` under `[hooks]` in `~/.foxdb/config.toml`.
Each hook can add context to the turn, which costs prompt-cache reuse on that turn.

| Hook | Setting | What it adds |
|---|---|---|
| `PreToolUse` on `Edit\|Write\|Bash` | `fact_gate = true` | One line with a suggestion when an indexed project name or path is provably absent. The tool call runs normally. |
| `PostToolUse` on `Bash` | `grep_context = true` | After a `grep -n`, `rg -n` or `git grep -n` in an indexed project, the enclosing definition and its handle for each hit: at most 12 rows and 1,200 characters. Silent on compound commands, pipes into anything but `head`/`tail`/`sort`/`uniq`/`grep`, counts and file lists, files changed since indexing, and projects fox-db has not indexed |
| `UserPromptSubmit` | `task_context = true` | Skip ordinary startup briefs and only attach evidence for repository questions. Overrides prompt_context. |
| `UserPromptSubmit` | `prompt_context = true` | When the prompt names a code-shaped identifier (`snake_case`, `camelCase`, `Type.member`, a backticked name) or a source path that resolves to exactly one indexed definition or file: its location, caller count and handle, at most 5 rows. Silent otherwise |

The Claude Code entries (add them to `~/.claude/settings.json` next to the ones above; the `if`
fields keep the PostToolUse hook from starting for any other Bash command):

```json
{"hooks": {
  "PreToolUse": [{"matcher": "Edit|Write|Bash", "hooks": [
    {"type": "command", "timeout": 2, "command": "H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook pre-tool-use --harness claude; exit 0"}]}],
  "PostToolUse": [{"matcher": "Bash", "hooks": [
    {"type": "command", "timeout": 2, "if": "Bash(grep *)", "command": "H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook post-tool-use --harness claude; exit 0"},
    {"type": "command", "timeout": 2, "if": "Bash(rg *)", "command": "H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook post-tool-use --harness claude; exit 0"},
    {"type": "command", "timeout": 2, "if": "Bash(git grep *)", "command": "H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook post-tool-use --harness claude; exit 0"}]}],
  "UserPromptSubmit": [{"hooks": [
    {"type": "command", "timeout": 2, "command": "H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook user-prompt-submit --harness claude; exit 0"}]}]
}}
```

The uninstall step below removes these too (their commands contain `.foxdb/bin/fox`).

### Stop gate (opt-in)

Run `fox check` in the indexed Git checkout after changing, renaming or removing a function.
It compares parsed signatures against HEAD and refreshes the working-tree index when it
finds a changed or removed definition. Exit 3 lists certain
callers that still need attention because the diff did not touch their enclosing function
(or their line at file scope). Guessed callers are advisory. Exit 0 means no missed certain
callers were found, and exit 1 signals an error.

With `stop_check = true` under `[hooks]`, the `Stop` and `SubagentStop` hooks run the same
check. When they find a missed certain caller, they return `"decision": "block"` with the
check report as the reason. Else they block once on a certain `fox radar` conflict between
this checkout and another one, if radar answers in time. Run the hooks in the indexed
checkout. A linked worktree without its own index gets one first. If that takes longer than
8 s, only the radar part runs.
If the input has `stop_hook_active: true`, the hooks let the agent stop. `Stop` also passes while
`background_tasks` lists running work: the session is paused, not done. With the gate off,
`Stop` prints nothing and `SubagentStop` only saves the report. The hooks allow 25 s internally
and use a 30 s harness timeout. SubagentStop saves its report before checking and updates the
same report on retry.

```json
{"hooks": {
  "Stop": [{"hooks": [
    {"type": "command", "timeout": 30, "command": "H=\"$HOME/.foxdb/bin/fox\"; [ -x \"$H\" ] && \"$H\" hook stop --harness claude; exit 0"}]}]
}}
```

### Codex hooks

Codex hooks take the same commands with `--harness codex` (output capped at about 2,200 tokens).
Codex reads `~/.codex/hooks.json` (`$CODEX_HOME/hooks.json`) in the same shape as Claude Code's
hooks; hooks are on by default, and Codex skips each new or changed hook until the user has
reviewed and trusted it in `/hooks`. Write the file only if it does not exist yet; otherwise show
it to the user. Replace `/path/to/home` with the user's home (absolute paths, so the hooks work
whatever `PATH` Codex sees):

```json
{"hooks": {
  "SessionStart": [{"hooks": [{"type": "command", "command": "/path/to/home/.foxdb/bin/fox hook session-start --harness codex"}]}],
  "SubagentStart": [{"hooks": [{"type": "command", "command": "/path/to/home/.foxdb/bin/fox hook subagent-start --harness codex"}]}],
  "SubagentStop": [{"hooks": [{"type": "command", "timeout": 30, "command": "/path/to/home/.foxdb/bin/fox hook subagent-stop --harness codex"}]}],
  "PreCompact": [{"hooks": [{"type": "command", "command": "/path/to/home/.foxdb/bin/fox hook pre-compact --harness codex"}]}]
}}
```

Optional, for controllers that dispatch workers: the `asyncRewake` wake hook in
[docs/multi-agent.md](docs/multi-agent.md#wait) wakes an idle Claude session when a worker ends.

## 7. Skill and AGENTS.md lines

Claude Code skill (tells agents when to use the tools):

```sh runnable needs=claude
mkdir -p ~/.claude/skills/foxdb && cp ~/.foxdb/skill/SKILL.md ~/.claude/skills/foxdb/
```

For Codex, opencode and any agent that reads `AGENTS.md`, offer to add these lines to the
project's `AGENTS.md` (show them to the user; do not edit `CLAUDE.md` or memory files):

```md
## Code navigation
For callers, impact or tracing, call fox_graph first. For literal strings, use grep. Without MCP tools, use `fox context "Who calls checkout_cart?"`.
- Shared agent context lives in fox-db: `fox_memory op=read since=me` for new board posts, `op=take id=h:…` before working a handoff, `op=post` for findings; packets via `fox handoff render h:…`.
```

## 8. Verify

```sh runnable
fox --version
cd ~/src/my-app            # a project you indexed in step 4
fox status | head -3
fox find "load config" --budget 100
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  | fox mcp | grep -o '"name":"fox_[a-z]*"' | sort -u
echo '{"hook_event_name":"SessionStart","source":"startup","session_id":"setup-check"}' | fox hook session-start --harness claude | grep -oE '"hookEventName":"SessionStart"|foxdb · [^ ("]+'
```

Expected: `fox 0.5.0`; the project with `*` and `indexed ... ago`; rows that start with a
handle (`c:`, `f:`, `d:` …) and end in `path:line`; exactly four tool names (`fox_find`,
`fox_graph`, `fox_memory`, `fox_read`); and the startup hook's `SessionStart` event and `foxdb · my-app` brief heading.

```sh runnable needs=claude
claude mcp list | grep foxdb
```

```sh runnable needs=codex
codex mcp list | grep foxdb
```

Expected: a `foxdb: … fox mcp` row for Claude Code and an `enabled` `foxdb` row for Codex. Claude Code ends
its row with `✔ Connected`, or with `Not checked` in a folder the user has not trusted yet.
Finally ask the user to start a new session and run `fox_find` on a symbol they know.
For a Rust trait, try `fox code module::Trait --rel implementors` or MCP
`fox_graph target=module::Trait rel=implementors`. Read the impl header and source range
and verify rows marked `guess` before using them.

## 9. Uninstall and rollback

Each block undoes one setup step; run only those for harnesses you set up. The blocks remove
only fox-db's entries and then delete the `*.foxdb-backup` files made during setup. Those backups
hold the files as they were before setup; if the user would rather restore one (which also undoes
every later change), copy it back instead of running that harness's block.

Claude Code: removes the server, the skill and the fox-db hooks (any hook whose command contains
`.foxdb/bin/fox`), keeps every other setting, then deletes the setup backup:

```sh runnable needs=claude
claude mcp remove --scope user foxdb
rm -rf ~/.claude/skills/foxdb ~/.dsh/skills/foxdb
f=~/.claude/settings.json
if [ -f "$f" ] && command -v jq >/dev/null; then
  jq 'if .hooks then .hooks |= (with_entries(.value |= map(select(all(.hooks[]?; (.command // "") | contains(".foxdb/bin/fox") | not))))
        | with_entries(select(.value | length > 0))) | if .hooks == {} then del(.hooks) else . end else . end' "$f" > "$f.foxdb-new"
  mv "$f.foxdb-new" "$f"
fi
rm -f "$f.foxdb-backup"
```

Codex: `codex mcp remove` deletes the whole `[mcp_servers.foxdb]` table, including the
`env_vars` and `tool_timeout_sec` lines added in step 5:

```sh runnable needs=codex
codex mcp remove foxdb
rm -f ~/.codex/config.toml.foxdb-backup
```

If you wrote `~/.codex/hooks.json` in step 6, delete it, or, if the user has added other hooks
since, remove only the entries whose command contains `.foxdb/bin/fox`. For opencode, remove the
`foxdb` key under `mcp` in `opencode.json` (or restore the backup you made, then delete it).

Finally the daemon and the data directory:

```sh runnable
fox daemon stop            # prints "foxd stopped", or "foxd not running"
rm -rf ~/.foxdb            # deletes the index and the handoff board; ask first
```

Remove the `PATH` line from the shell profile and any lines added to `AGENTS.md` by hand.

## Cheat-sheet for agents using fox-db

**When to use which tool**

| Need | MCP | CLI |
|---|---|---|
| Find a symbol, file, doc section, milestone, memory note or past session | `fox_find q=… kind=…` | `fox find <q> [--kind …]` |
| Callers, callees, refs, overrides, conformers, blast radius of a change | `fox_graph target=… rel=…` | `fox code <sym> --rel callers\|impact\|…` |
| Outline of a file or type, one symbol's source, a doc section, a handoff | `fox_read target=… mode=…` | `fox code <sym> --rel outline\|src` |
| Session brief, recall, notes, board, packets, dispatch, wait | `fox_memory op=…` | `fox mem …`, `fox handoff …`, `fox dispatch`, `fox wait` |
| What a doc cites that changed; minimal context for a reviewer | | `fox drift doc.md`, `fox pack doc.md` |

For a literal string, an error message or a file you already know, Grep and Read are the tools.

**Handles.** Every row starts with a handle and ends in `path:line`: `s:` Swift symbol, `c:`
tree-sitter symbol, `f:` file, `d:` doc section, `m:` milestone, `a:` directory, `g:` memory
note, `x:` session digest, `h:` handoff. Pass a handle to `fox_read` or `fox_graph` instead of
re-searching. `~` marks a result that is not compiler-resolved; treat `callers` as a lower bound.

**Budgets.** `budget` is in tokens (default 500, max 4000). Under a tight budget rows shrink
(full, then skeleton, then ids) before any are dropped. `+N more · cursor=K` or `+N more (answer cut) · cursor=K` means the answer is cut: call again
with `cursor=K`; narrow the query before raising the budget.

**Multi-agent recipes** (details in [docs/multi-agent.md](docs/multi-agent.md) and
[docs/swarm.md](docs/swarm.md)):

- Leave a finding for others: `fox_memory op=post kind=fact text=… evidence=path:line` (`kind=failed` for an approach that did not work); read theirs with `op=read since=me`.
- Hand work over: `fox_memory op=packet text=<goal> next=<steps>` returns `packet h:N`; the next agent runs `op=take id=h:N`, then `fox_read target=h:N`.
- One writer, several readers: `fox dispatch --harness codex --task "…" --writer`, then `fox dispatch … --label scan` for readers (a second `--writer` is refused), then `fox wait <ids> --timeout 1800` (exit 0 done, 3 still running, 4 failed or stale) and `fox mem read --kind report`.
- A whole plan: write a `plan.toml` with tasks, dependencies and an optional review panel, then `fox swarm run plan.toml`.
- Switch harness mid-task: `fox switch --to codex --transcript <session.jsonl>` prints the command that continues in Codex from a packet; `fox switch --for t3` (or `--for dsh`) prints a message to paste into a T3 Code thread.
- Reviewers stay zero-context: dispatch with `--reviewer`, or name them to match `skip_agents`.
