# fox-db

**fox-db is a local code graph and shared memory for coding agents. It finds proven callers and traces change impact across large codebases.**

Use it with Claude Code, Codex, OpenCode, DeepSeek Harness, or any agent that can start an MCP server. In the [Fox app](https://github.com/ManavA/fox-app) it is built in, next to Grok Build, Muse Code, Gemini, Copilot and more.

- **99.6% recall vs. 69.8% for GitNexus** across 40 compiler-checked direct-call tasks in Git, ripgrep and fzf. [Paired results](docs/compare-gitnexus.md#paired-direct-call-retrieval)
- **200 of 200 `certain` results were correct** on those tasks, covering 77.5% of the expected functions. [Confidence and coverage](docs/compare-gitnexus.md#confidence-and-coverage)
- **10 of 12 runs passed with a fox packet vs. 5 of 12 with bash and grep** for Inkling-2-Mini on compiler-checked C caller tasks. [Local model benchmark](docs/benchmarks.md#local-models)
- **About 97 to 99% fewer estimated tokens per lookup** in a simulation against grep plus whole-file reads capped at 2,000 lines. Whole tasks with Claude Code have not shown a proven saving yet. [Simulation and baseline](docs/benchmarks.md#versus-grepread-and-caller-recall-021)

**Install.** `curl -fsSL https://raw.githubusercontent.com/ManavA/fox-db/main/scripts/install.sh | sh` · [Connect your agent](AGENTS-SETUP.md)

## Why fox

- **Find proven callers.** fox-db marks calls it can prove as `certain` in Rust, Go,
  TypeScript, Python, Java, Kotlin, C#, Swift, PHP and more. Every other row is marked as a guess. It can prove supported C and C++ direct calls by replaying recorded Clang commands.
  [Call graph changes](CHANGELOG.md#call-graph) · [Resolution rules](docs/usage.md#limitations)
- **Put definitions, callers and two-hop impact in one packet.** `fox packet` defaults to a budget of
  800 estimated tokens. [Packet command](CHANGELOG.md#commands-and-integrations)
- **Run `fox check` before stopping after a signature change.** The check lists
  untouched `certain` callers, and calls that still use a function you removed or renamed. The opt-in Stop hook gives the agent a chance to fix them.
  [Example and exit codes](docs/usage.md#edit-completeness-gate-fox-check)
- **See whether parallel work fits together.** `fox radar` compares the checkouts of a repository
  and reports calls and definitions that can break even where Git merges cleanly. `fox tests` lists
  the tests that reach a change, and `--run` runs only those under a CPU and time cap.
  `fox ready` joins both with `fox check` into one verdict: ready, blocked or unproven.
  [fox ready](docs/ready.md) · [fox radar](docs/radar.md) · [fox tests](docs/affected-tests.md)
- **Carry work across sessions.** Agents share project memory and handoffs in the local store,
  so one that starts in Codex can continue in Claude Code or OpenCode. The fox-dev impact-first workflow lists call sites
  before editing a signature, then checks the diff with `fox check`.
  [Shared workflows](docs/multi-agent.md) · [fox-dev](https://github.com/ManavA/fox-dev)

## Quickstart

### Install with your agent (recommended)

Paste this into Claude Code, Codex, opencode or any coding agent:

> Set up fox-db from https://github.com/ManavA/fox-db by following its
> [AGENTS-SETUP.md](https://github.com/ManavA/fox-db/blob/main/AGENTS-SETUP.md)
> from top to bottom. Ask me before changing any harness setting.

The agent checks prerequisites, installs `fox` and `foxd` into `~/.foxdb/bin` (no root), indexes
your projects, registers the MCP server and skill for each harness it finds, backs up every
settings file first, verifies the result and tells you how to undo it. No GitHub login is needed.

### Install as a plugin (Claude Code or Codex)

Install `fox` and `foxd` into `~/.foxdb/bin` (no root; a prebuilt binary where the release has
one for your machine, else a source build with cargo), then add the plugin. It brings the four
MCP tools, the session and subagent hooks and the skill; in Claude Code it also puts `fox` on the
agent's PATH. Your settings files are not edited.

```sh
curl -fsSL https://raw.githubusercontent.com/ManavA/fox-db/main/scripts/install.sh | sh
claude plugin marketplace add ManavA/fox-db && claude plugin install foxdb@foxdb   # Claude Code
codex plugin marketplace add ManavA/fox-db && codex plugin add foxdb@foxdb         # Codex
```

Run these commands from your project directory, replacing `load_config` with a function in your code.

```sh
~/.foxdb/bin/fox index .
~/.foxdb/bin/fox code load_config --rel callers
```

Start a new session there and ask the agent to use `fox_graph` to find callers of the function you chose.
In Codex, review the plugin's hooks with `/hooks` before running them. Codex asks again after a
plugin update that changes the hook script (`hook.sh`), and skips the hooks until you do. Pick one
setup path per harness to avoid duplicate tools and hooks.

<a id="manual-install-5-minutes"></a>

### Manual install

You need Linux or macOS and git. Where the release has a prebuilt binary for your machine (from v0.2.4:
Linux and macOS, x86_64 and arm64; v0.2.2: Linux x86_64 only), the installer downloads it with
curl (or wget) and checks its sha256; elsewhere you need a Rust toolchain (`cargo`) to build from
source, which takes several minutes. No GitHub login is needed. Release tarballs from v0.2.4
also carry a GitHub build provenance attestation; to check a downloaded one, run
`gh attestation verify foxdb-<version>-<target>.tar.gz --repo ManavA/fox-db`.

1. Get the code and install `fox` and `foxd` into `~/.foxdb/bin` (no root):

```sh
git clone https://github.com/ManavA/fox-db.git && cd fox-db
```

```sh runnable
scripts/install.sh
export PATH="$HOME/.foxdb/bin:$PATH"   # put this line in your shell profile too
fox --version
```

2. Index a project (any git repository of yours; later refreshes happen in the background):

```sh runnable
cd ~/src/my-app
fox index .
fox status
```

3. Ask it something. Replace `load_config` with a function from your own project:

```sh runnable
fox find "load config"
fox code load_config --rel callers
fox code load_config --rel src
```

4. Hook it into Claude Code (the MCP server for every project, plus the skill that tells agents when to use it):

```sh runnable needs=claude
claude mcp add --scope user foxdb -- "$HOME/.foxdb/bin/fox" mcp
mkdir -p ~/.claude/skills/foxdb && cp ~/.foxdb/skill/SKILL.md ~/.claude/skills/foxdb/
```

5. Hook it into Codex:

```sh runnable needs=codex
codex mcp add foxdb -- "$HOME/.foxdb/bin/fox" mcp
```

Start a new session and ask the agent to "use fox_find to find load_config". The session-start
brief, subagent hooks, opencode, T3 Code and multi-agent settings are in
[AGENTS-SETUP.md](AGENTS-SETUP.md).

## Benchmark results

- **Linux callers.** Mean file recall rose from 0.40 before fox-db 0.2.1 to 0.90 with 0.2.1
  on 12 Linux caller queries, using `rg -w` to count call-shaped uses in indexed files.
  [Caller recall results](docs/benchmarks.md#versus-grepread-and-caller-recall-021)
- **Optional vector search.** On 25 vague queries for one Kotlin project in its own store,
  adding the vector arm raised recall@5 from 0.56 to 0.68. In a shared store, that project's
  recall@5 stayed at 0.24.
  [Vector retrieval results](docs/benchmarks.md#vector-arm-milestone-8)

## Usage

Agents call the four MCP tools (`fox_find`, `fox_graph`, `fox_read`, `fox_memory`); you and your
scripts use the same features through the `fox` CLI. Every answer is a short list of rows ending
in `path:line`, each with a handle (`s:1a2`, `d:4`, `h:7`) that `fox code` or `fox_read` expands.
Full reference: [docs/usage.md](docs/usage.md).

### Search

```
fox find "retry failed upload"            # plain question: names, paths, doc sections, comments and bodies
fox find UploadWorker                     # bare identifier: exact and prefix name match first
fox find "release checklist" --kind doc   # only doc sections (also: symbol, file, milestone, dir, memory)
fox find config --all --limit 20          # every indexed project, not just the current one
```

Results from several search methods (exact name, keyword (FTS5 [4], BM25 [5]), substring, fuzzy name, graph
neighbours, and body text for questions, expanded over the call graph [7]) are fused by
reciprocal rank fusion [6] and ranked; definitions rank above tests and
generated code. `fox eval retrieval` measures search quality on a fixed query set
([docs/search-quality.md](docs/search-quality.md)).

### Call graph and code

```
fox code UploadWorker --rel outline       # members of a type or file
fox code upload --rel callers             # who calls it (also callees, refs, overrides, subtypes, impact)
fox code upload --rel impact --depth 3    # indexed dependents up to three hops away
fox code s:1a2 --rel src                  # the source of one symbol, budgeted
fox context "Who calls checkout_cart?"      # silent on routine prompts and unknown symbols
fox packet 'who calls `upload`?'          # callers and 2-hop impact of each symbol a question names, in one answer
fox map                                   # modules by rank, the calls between them, their main symbols
fox why upload                            # commits, likely sessions, decisions and docs behind a definition
```

Rust packets also show trait implementors for named traits and trait methods. For a Rust
type, impl blocks matched by type name are marked `guess`. The packet keeps certain rows
ahead of guesses when the budget runs out.

The graph reports which links its resolver can establish from indexed evidence, where it
guessed by name and where an answer may be incomplete. Its completeness verdict covers the
indexed names it checked. A fresh SCIP import improves matching tree-sitter references,
and covered Swift files use Xcode's index. See [graph limits](docs/usage.md#limitations).

### Docs, milestones and memory

```
fox find "current gate" --kind milestone  # status rows from milestone logs
fox drift docs/design.md                  # code the doc cites that changed, moved or vanished
fox pack docs/design.md                   # the doc plus the code it cites, for a fresh reviewer
fox ingest sessions --since-days 7        # read-only digests of past Claude Code and Codex sessions
fox stats                                 # tokens saved versus reading files directly
```

`fox mem stale` checks imported Claude auto-memory against each note's own project index.
It lists missing paths, symbols and long flags by note and line. A `certain` label means
an explicit `./` path or absolute project path is absent from the index, or a symbol is
absent from the indexed file named by such a path. Other relative paths match by suffix.
Their misses are labeled `guess`, as are misses for qualified names and long flags.
Flags match literal long options in code indexed by tree-sitter. Run `fox index` in the
relevant project to refresh its code and the imported notes. The report reads the first
32 KiB of stored text per note and counts notes that have no matching indexed project.
The report needs a stable database with an empty or absent write-ahead log (WAL).
An open connection can keep the WAL after a checkpoint. If the command prints a retry
hint, close other fox processes, run `fox daemon stop` if it is running, and retry.

### Multi-agent: share, hand off, switch

All agents on the machine share one board. Findings, decisions and reports are posted once and
read by handle, so siblings don't each pay for the same large read.

```
fox mem post "Upload retries ignore 429" --kind finding --evidence src/upload.rs:88
fox mem read --since me                   # only what is new to this agent
fox handoff create --goal "Fix 429 retries" --next "add backoff in upload.rs"   # -> h:12
fox handoff take h:12                     # claimed exactly once, even with several takers
fox switch --to codex --handoff h:12      # prints the command to continue the task in Codex
```

Claude can run Codex workers and the other way round. Each worker is tracked, gets the fox-db
MCP and the parent's packet pointer, and posts its final output as a report:

```
fox dispatch --harness codex --task "Audit upload.rs for retry bugs" --label audit   # -> cx-3
fox dispatch --harness codex --task h:12 --writer                                    # one writer per checkout
fox wait cx-3 cx-4 --all --timeout 1800
fox agents --tree                          # who is running, under whom, and their reports
```

Details: [docs/multi-agent.md](docs/multi-agent.md).

### Swarms

`fox swarm run plan.toml` runs a whole plan: tasks with dependencies, a concurrency cap, one
writer per checkout, a single summary at the end, and an optional reviewer panel that votes. Running
it again resumes and never starts a task twice.

```toml
name = "audit-handlers"
concurrency = 3

[[task]]
id = "scan"
harness = "codex"
task = "List every HTTP handler under api/ that reads the body twice. Report path:line."

[[task]]
id = "fix"
harness = "codex"
task = "Fix the handlers listed in the scan report."
writer = true
depends_on = ["scan"]

[review]
harnesses = ["claude", "codex", "claude"]
task = "Check every handler in the scan was fixed and nothing else changed."
```

```
fox swarm run audit.toml
fox swarm status audit-handlers
```

Patterns (parallel investigators, one writer, review panels, Claude directing Codex and back):
[docs/swarm.md](docs/swarm.md).

### T3 Code

Register fox-db once for the providers T3 Code runs (Codex, Claude, OpenCode) and every T3 thread
shares the same index and board. T3's fork, handoff and merge-back map onto fox-db packets, and
`--for t3` formats a packet to paste into a thread:

```
fox handoff render h:12 --for t3          # packet capped at 2,000 characters
fox switch --for t3 --handoff h:12        # a one-line message pointing at the packet
```

Setup and caveats (Codex threads under one T3 app-server share one fox-db identity):
[docs/t3code.md](docs/t3code.md).

### Scaling

One store can hold multiple projects, and search defaults to the current project. In the
Kubernetes scale benchmark on a shared 32-core host with the store on tmpfs, a cold
index took 77 seconds and a one-file refresh took 0.83 seconds. Run `foxd` to keep
the call graph in memory and answer from a warm cache.
[Scale results](docs/benchmarks.md#scale-milestone-4)

Three opt-in extras change nothing until you turn them on:

| Extra | Turn on | What it gives |
|---|---|---|
| Precise tier (SCIP [2]) | `fox scip import index.scip` | resolves matching tree-sitter references to definitions from your build's SCIP index |
| Tantivy [3] backend | `[search] backend = "auto"` in config.toml, then `fox index rebuild` | switches large indexes to Tantivy, which cut cold CLI p95 from 451 ms to 145 ms in one Linux lexical benchmark run |
| Vector arm [8] | build with `--features vectors`, run `fox vectors setup` and `fox vectors build`, then set `vectors = true` | optional semantic ranking for longer questions, with [mixed benchmark results](docs/benchmarks.md#vector-arm-milestone-8) |

Measured trade-offs and open targets, and the agent A/B harness [9]-[13]: [docs/benchmarks.md](docs/benchmarks.md),
[docs/architecture.md](docs/architecture.md).

## The fox package

| Part | What it does |
| --- | --- |
| [fox-db](https://github.com/ManavA/fox-db) | `fox` indexes projects, serves MCP and runs the CLI. `foxd` is the optional daemon for a warm graph cache. |
| [fox-dev](https://github.com/ManavA/fox-dev) | Development skills for Claude Code and Codex, from spec to PR. With fox-db connected, the skills look up earlier decisions, check a change's impact and pass reviewers the code a spec cites. |
| [Fox app](https://github.com/ManavA/fox-app) | A desktop and web app for coding agents, derived from T3 Code, with fox-db and fox-dev built in. |

### Multi-agent work

Agents using the same store can post findings, hand off work across harnesses and run
workers under a supervisor. See [multi-agent workflows](docs/multi-agent.md) and
[T3 Code setup](docs/t3code.md).

## Docs

- [AGENTS-SETUP.md](AGENTS-SETUP.md): full setup for every harness, verification, uninstall, and an agent cheat-sheet
- [docs/local-models.md](docs/local-models.md): fox-db with Ollama or llama.cpp in OpenCode, Goose, Cline and Continue
- [docs/usage.md](docs/usage.md): CLI and MCP reference, configuration, supported languages, hooks
- [docs/radar.md](docs/radar.md): work in parallel checkouts that will not fit together
- [docs/affected-tests.md](docs/affected-tests.md): the tests that reach a change, and running only those
- [docs/review.md](docs/review.md): what to look at first in a change, and which parts are proven moves, renames or formats
- [docs/map.md](docs/map.md) and [docs/why.md](docs/why.md): a ranked outline of a repository, and the history behind a definition
- [docs/multi-agent.md](docs/multi-agent.md): board, packets, dispatch, wait, switching
- [docs/swarm.md](docs/swarm.md): many workers from one plan, with a review panel
- [docs/crew.md](docs/crew.md): native interactive Claude Code and Codex sessions, one per worktree, in herdr or tmux panes
- [docs/t3code.md](docs/t3code.md): fox-db under T3 Code
- [docs/architecture.md](docs/architecture.md): storage, search pipeline, daemon, caching, and why not Postgres, a graph database or Qdrant yet
- [docs/search-quality.md](docs/search-quality.md): the search backend seam and the retrieval eval
- [docs/benchmarks.md](docs/benchmarks.md): measured numbers and open targets
- [docs/security.md](docs/security.md): threat model, what fox protects and what it does not
- [fox-db and GitNexus retrieval comparison](docs/compare-gitnexus.md)
- [docs/roadmap.md](docs/roadmap.md) and [docs/adr/](docs/adr/): where it is going and why
- [CHANGELOG.md](CHANGELOG.md)

## Limits

fox-db is single-machine and single-user. Treat `callers` and `impact` as a lower
bound. Aliases, dynamic dispatch and code outside the index can leave gaps.
C and C++ compiler proofs cover the recorded Clang invocations. Adding, removing
or changing `compile_commands.json` makes those proofs stale until reindexing.
[Resolution and completeness rules](docs/usage.md#limitations)

The GitNexus comparison measured direct-call retrieval from prebuilt indexes for
known definitions. In separate rust-analyzer and Tokio probes, fox-db found 7 of
133 expected call positions across six probes.
[Comparison scope and Rust probes](docs/compare-gitnexus.md#tasks-outside-the-paired-scores) ·
[Large Rust eval methodology](docs/evals-large-repos.md#subjects-and-correctness)

Shorter excerpts narrowed the simulated token savings.
[Simulation and baseline](docs/benchmarks.md#versus-grepread-and-caller-recall-021) ·
[Open performance targets](docs/benchmarks.md#status-of-the-targets)

## Acknowledgements

fox-db builds on these tools and ideas; each doc lists the references it uses
([architecture.md](docs/architecture.md#references),
[search-quality.md](docs/search-quality.md#references),
[benchmarks.md](docs/benchmarks.md#references), [roadmap.md](docs/roadmap.md#references)).

The agent A/B harness and the search pipeline draw on Stanford CS329Z, Engineering AI Agents
(Fall 2026, https://cs329z.stanford.edu/): Lecture 1, Introduction: What Are Agentic Systems?;
Lecture 3, Retrieval-Augmented Generation (RAG); Lecture 4, Tool Use & Function Calling;
Lecture 13, Evaluation Fundamentals & Benchmark Design; Lecture 15, LLM-as-Judge & Evaluation
Infrastructure; and Lecture 16, the SWE-bench guest lecture.

1. tree-sitter. https://github.com/tree-sitter/tree-sitter
2. SCIP Code Intelligence Protocol. https://github.com/sourcegraph/scip
3. tantivy. https://github.com/quickwit-oss/tantivy
4. SQLite FTS5 extension, the keyword index. https://www.sqlite.org/fts5.html
5. Robertson, S., Zaragoza, H. (2009). The Probabilistic Relevance Framework: BM25 and Beyond. https://doi.org/10.1561/1500000019
6. Cormack, G. V., Clarke, C. L. A., Büttcher, S. (2009). Reciprocal Rank Fusion Outperforms Condorcet and Individual Rank Learning Methods. SIGIR 2009. https://doi.org/10.1145/1571941.1572114
7. Hu, Y., et al. (2026). LARGER: Lexically Anchored Repository Graph Exploration and Retrieval, the graph expansion of questions. https://arxiv.org/abs/2605.16352
8. Model2Vec and potion-code-16M, the optional vector arm. https://github.com/MinishLab/model2vec
9. Yao, S., et al. (2024). τ-bench, for pass^k. https://arxiv.org/abs/2406.12045
10. Zhu, Y., et al. (2025). Establishing Best Practices for Building Rigorous Agentic Benchmarks, for the grader self-test and task isolation. https://arxiv.org/abs/2507.02825
11. Kapoor, S., et al. (2024). AI Agents That Matter, for cost-capped, cost-reported runs. https://arxiv.org/abs/2407.01502
12. Jimenez, C. E., et al. (2023). SWE-bench, for real-repository tasks and the localization runs. https://arxiv.org/abs/2310.06770
13. Yang, J., et al. (2024). SWE-agent, and mini-swe-agent (https://github.com/SWE-agent/mini-swe-agent), for the local bash-loop agent. https://arxiv.org/abs/2405.15793

## License

AGPL-3.0-or-later, see [LICENSE](LICENSE). Copyright (c) 2026 ManavA.
