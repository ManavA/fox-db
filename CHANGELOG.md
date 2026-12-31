# Changelog

## Unreleased
- `fox review` splits a change into parts, puts the most telling first and gives the reason: a caller that was not updated, no test, a public interface, many callers, often fixed. Moves, renames and format changes are folded only with proof. MCP: `fox_graph rel=review`. See [docs/review.md](docs/review.md).
- `fox tests` lists the nearest tests first with the calls that lead to the change, follows pytest fixtures and imports, and knows Swift, Java, Kotlin and Vite+. When the list may miss a test, it names the test files that can run the change, and `fox tests --run --wide` runs those instead of the whole suite. `--depends` names the files each test file depends on. MCP: `fox_graph rel=tests`. See [docs/affected-tests.md](docs/affected-tests.md).
- `fox check` names a file that usually changes with one of the changed files and is missing from the diff.
- `fox status` lists projects whose folder is gone apart from the others. `fox leftovers` also shows projects in temporary folders, and `fox leftovers remove` deletes the index of the ones you name after asking in a terminal. Notes stay.
- An upgrade can reconnect a checkout whose files changed since its last index. When saved notes, handoffs or session digests are still waiting, index, status, queries and the session brief say how many and give the command to run in your terminal.

## 0.5.0 (2026-12-29)

- `fox radar` and `fox ready` report every conflict Git finds between two checkouts, whatever the file type. Before, a conflict in HTML, CSS, Markdown or between two imports passed as "no conflict".
- `fox code A --rel path --to B` (MCP: `fox_graph rel=path target=A to=B`) shows how A reaches B in one answer: each function on the way, with the source line of each call. Without `--to` it starts at an entry point.
- A call without proof is marked `only definition` when the project defines the name once and no import, receiver type or scope points elsewhere. Before, it was a guess like any other. `callers` says `the list is complete` when every line that names the target is accounted for.
- The session brief, the MCP instructions and the skill tell agents to call `fox_graph` first for callers, impact and tracing, and to use grep for literal strings.
- A session start on a large store that is not in memory yet says at least how to call fox-db. Before, it ran out of time and said nothing.
- `fox index` reads the calls of C files again only for changed files. On a Linux kernel checkout a run without changes took about 40 seconds.
- `fox find` checks for changed files while it searches, against a smaller record.
- A question in words ranks a struct field below types and functions unless it names the field, and code that is only reached through a call below the best text matches.
- A question in one project of a shared store ranks its code by the words of that project alone.
- `fox mem sync` shares notes between your own computers, for the projects you turn on. Edits, replaced decisions and deletions follow. It is off by default, and fox still has no network code: it writes and reads change packets that another program carries. See [docs/shared-memory.md](docs/shared-memory.md#sync-between-your-computers).
- A note that a person wrote on another of your computers names that computer as its author, for example `person at "Desk"`. Only what you wrote or confirmed here says `person`.
- `fox mem show` lists the other versions of a note that was edited on two computers at once.
- The brief shows a note once when two computers each saved the same text.
- Agents can ask for the verdict of `fox ready` through MCP, with `fox_graph rel=ready`. A sandboxed agent needs no approval for it.
- Agent notes above 200 per project move to an archive. Before, the oldest were deleted without a word. The reply to a save says when it happened, recall shows the best archived match among its first three rows, but not first while an active note is about the question, also in a store of two notes, and `fox mem restore` takes one back. Decisions and notes by a person always stay active.
- Recall puts the active decision first and names the one it replaced in the same row. Before, the old one was a row of its own and often came first. When the new one is unverified, the replaced one shows and says so. Of two notes that say nearly the same and match equally well, the newer comes first.
- Recall also matches other forms of a word, so "store a translation" finds "translations are stored". After the best three rows it leaves out rows that hold only a small part of the question and nothing new, says how many, and gives the cursor that shows them.
- In builds with the `vectors` feature and with the arm on, recall and `fox mem read QUERY` also find notes, sessions and board entries that say it in other words. The model runs on this computer.
- `fox mem sessions on` keeps a digest of each Claude Code and Codex session when it stops. It is off until a person turns it on, for one project or with `--all`. `off` excludes a project and `delete` removes the stored digests. A digest is stored only when the hook and the transcript name the same project.
- Session digests and session rows are quoted under the same "quoted data" line as notes.
- A session digest also names failed commands with their error line and the files changed before they passed. The next `fox ingest sessions` reads the transcripts again once.
- Notes, handoffs and session digests hide many more token formats, among them Stripe webhook secrets (`whsec_`), and the tokens of Docker, Grafana, HashiCorp Vault, Databricks, Mailchimp, Shopify, Square, Twilio and newer GitLab kinds. A PGP private key block is hidden too. So are `PGPASSWORD=…` and the like, `_authToken=…` in an npmrc, the password in a shell command (`mysqldump -p…`, `sqlcmd -P …`, `ldapsearch -w …`, `zip -P …`, `htpasswd -b …`, `helm registry login -p …`, `echo root:… | chpasswd` and many more), a key written into a call such as `getToken("…")`, `jwt.sign(data, "…")` or `createHmac("sha256", "…")`, the literal in `process.env.API_KEY ?? "…"`, the value after an option such as `--secret-key`, values on the line after a trailing `\`, values in JSON inside a string, and tokens broken over two lines.
- Saved text keeps references to a secret, such as `export TOKEN=$GITHUB_TOKEN`, `sshpass -p "$PW"` or `${{ secrets.NAME }}`, prose such as `token: always keep it in the keychain`, code that reads the secret elsewhere (`os.environ['API_KEY']`, `await getToken(user)`), types and placeholders (`password: str`, `YOUR_API_KEY`), limits such as `PASSWORD_MIN_LENGTH = 14` or `TOKEN_LIMIT=100000`, `sha512:` digests, a `traceparent`, and `ssh -i ~/.ssh/id_ed25519 deploy@host`. A plain word after `password=` stays hidden.
- `fox mem attach` works in a linked worktree whose main checkout was deleted, and the session brief gives the command there.
- `fox mem scrub` lists saved text that holds a secret an older build did not recognize. With `--yes` it replaces the secret and keeps the row, and `--yes ID...` does so for single rows.
- The first query in a linked worktree builds an index of that worktree and answers from it. Before, `fox find`, `fox code`, `fox map` and other commands answered from the main checkout without saying so. When the worktree cannot have an index, the answer starts with `note: answered from the main checkout` and names the files that differ. See [docs/usage.md](docs/usage.md#linked-worktrees).
- `fox index` and `fox watch` in a linked worktree index that worktree, not the main checkout.
- A query first indexes the files that changed since the last index run, without `fox watch` or the daemon. When that takes too long, the answer names the files it has not seen. No answer lists a call site or definition in a file that is gone.
- A handle from an older index is followed only to the one definition it certainly names. Otherwise the answer asks you to look the name up again.
- All checkouts of a repository share the main checkout's notes, handoffs, board posts, session digests, memory settings and `<name>.toml` tier overrides. Records an older build kept under a linked worktree move there, and saving that was off for the worktree stays off. A note saved in a worktree folder that was moved joins them once `git worktree repair` ran. A note about a file stays current while the main checkout or the worktree it was saved in still has that text.
- The `fact_gate` hook works in linked worktrees, and the MCP server answers from a store in a read-only sandbox.
- When a read-only sandbox meets a store from an older build, the answer says so and what to do. Before, MCP said `no store yet`.
- More TypeScript and JavaScript calls are `certain`, so `fox check` can block on them. fox now reads a `tsconfig.json` with comments, `extends`, `paths` or `baseUrl`, files with backslashes, functions that are also passed as values, module functions without `export`, and declared functions in import cycles.
- Python imports from a source directory (`src/`, or the one that `pyproject.toml`, `setup.cfg` or `setup.py` states) can be `certain`.
- A `setattr`, `patch`, `monkeypatch.setattr` or `module.name = ...` takes Python certainty only from the calls it can reach: the name in the module it names, every definition of the name when the module is unclear, and the whole project when the name is computed too. A write to `self`, `cls` or a class counts as one to an unclear module. Before, one such call in any file turned it off everywhere. A change to `sys.path` or `sys.modules` leaves calls within one file certain. `exec`, `eval`, `reload`, import hooks and a `getattr` or `setattr` on an unclear object with a computed name still turn it off for the whole project.
- Python calls stay guesses when a call gets a module and the function's name (`wrapt.wrap_function_wrapper`, `flexmock(core, load=f)`), and when the module is named like one of Python's own.
- Go: a bare call never goes to a method. Before, `close(c)` or `len(b)` was a certain call of a method `close` or `len` of the project. An import reaches a package only when its path is the module's path and the directory, by `go.mod`, `replace`, `go.work` and `vendor/`; before, `github.com/pkg/errors` could go to a local `errors/`. A receiver of an unknown type, such as `error`, is a guess. So is a function that some builds leave out.
- Go callers: a call of a function in a module's root package is found (`grpc.NewServer()` in a subdirectory of `google.golang.org/grpc`), and so is one of a package whose name is not the last part of its import path (`example.com/chi/v5`, `gopkg.in/yaml.v3`). Before, they were only unresolved mentions.
- TypeScript: an installed `tsconfig` follows the `tsconfig` and `exports` entries of its package. More ways to mock an import make its calls guesses: `spyOn` of any target with the name, `jest['mock']`, and a mock function under another name.
- `fox check` and `fox ready` follow a removed Python, TypeScript or JavaScript function whose old module still gives its name (`from .new import load`, `export { load2 as load }`). Its callers pass when the new function takes the same calls, block when it does not or when the name is no function, and are guesses with a reason when fox cannot tell. A function that only loses its `export` counts as removed for the files that import it.
- `fox check` blocks on a Go caller in a file without build limits when every variant of the function changed. A call `certain` for `callers` still needs the same limits.
- `impact` marks a Python function that is only passed as a value as a guess.
- Go callers: a package name counts until a local variable of the same name is declared. Before, `markup.Resolve(x)` followed by `var markup string` went to the wrong method.
- TypeScript callers: `env.graph.prune()` is listed as a guess when the class of `env` declares `graph` with a class that has one `prune`. Before, it was only an unresolved mention.
- A question in words finds code more often: documents and example code rank below the source that does the thing, unless the question asks for documentation.
- Caller answers are shorter: equal import lines share one row, and a note that every row shares moves to the header or the heading. Each guessed row still says `guess`.
- The store moves to schema 54. Each note gets a lasting id. After the upgrade, JavaScript, TypeScript, Python and Go files are parsed again once.

## 0.4.2 (2026-12-28)

- `fox check` and `fox ready` report calls that still use a removed function name, including calls in edited and new files.
- When several subagents start together, each gets its brief. Before, a start hook that met another process closing the store printed nothing.
- The store upgrade waits when another fox process is saving. Before, it could stop with "store upgrade failed".

## 0.4.1 (2026-12-28)

The first release of the 0.4 series. The v0.4.0 tag has no downloads, because the release build stopped on a false alarm in its own check.

The store moves to schema 51. After the upgrade, Go, JavaScript, TypeScript, Java, Kotlin, Scala, C#, Swift, Dart, PHP, Ruby, Objective-C and Lua files are parsed again once.

### New commands

- `fox ready` gives one verdict on the work in a checkout: `ready`, `blocked` (exit 3) or `unproven` (exit 5). It joins `fox check` against the base of the branch, `fox radar --mine`, the stored test results for this exact content and memory lines the change made stale, and names the next command. It runs no tests. A passed `fox tests --all --run` counts as evidence, so a project without CI can be ready. See [docs/ready.md](docs/ready.md).
- `fox check --base REV` compares with another commit, and `--base branch` with the commit where the branch starts, so committed signature changes count. The default stays `HEAD`.
- `fox check`, `fox tests` and `fox ready` work in a linked worktree without setup: the first use gives it its own index, within the automatic indexing limits. After a linked worktree is deleted, the next index run of the repository drops its rows and moves board posts, notes and session digests to the main project.
- `fox radar` compares the work in parallel checkouts and reports what will not fit together, above all where Git merges it without a conflict: a new call to a signature another checkout changed, a definition both sides changed or added, and a changed function under a changed caller. A row is `certain` only with proof, and exit 3 means a certain conflict. It writes nothing into the repository. See [docs/radar.md](docs/radar.md).
- `fox radar --watch` stays open and prints a line when another checkout starts to conflict with this one, as text or with `--json` as one object per line. The plugin has a new `radar` skill that explains the rows and, in Claude Code, starts the watch.
- `fox tests [diff | SYMBOL...]` lists the tests that reach a change, each `certain` or a guess, and names the changes that no test reaches, with the reason. It covers Rust, Go, pytest, and Vitest or Jest, and compares with the commit where the branch starts. See [docs/affected-tests.md](docs/affected-tests.md).
- `fox tests --run` runs only those tests, one run at a time, under a CPU and time cap that covers the build, and a memory cap where systemd can enforce it. `--all` runs the project's full test commands under the same caps. Exit codes: 4 failed, 5 nothing ran, 6 timed out. A finished run is stored with the Git tree id of the working tree, so a commit keeps it and an edit voids it.
- `fox map` prints a ranked outline of a repository: modules, the calls between them and the most central symbols. `--focus` moves the rank to a path, a symbol or the uncommitted diff. It also shows which checkout changes which module, with its running agents. See [docs/map.md](docs/map.md).
- `fox why <symbol | path[:line]>` lists the commits that changed a definition's lines, the likely agent session behind a commit, and the decisions, handoffs, notes and docs that name it. See [docs/why.md](docs/why.md).
- `fox notes` lists, links, checks and reads project notes: Markdown files under `notes/` (`[notes] dirs` in config.toml) with `[[wikilinks]]`, backlinks and code anchors reported as fresh, stale or unknown. Ambiguous links are reported, not guessed. `fox_read` accepts a note path, `path.md#Heading` or `[[link]]`. One check reads at most 5,000 files and 128 MiB and says when it stopped early.
- `fox check --strict` also exits 3 when a guessed caller of a changed definition is not in the diff, or when it found a call it could not judge, and says which.
- `fox check --json` writes the gate's answer as one JSON object (version 1): changed definitions, untouched certain callers and guessed callers without row caps, and `coverage` and `stale` fields that claim completeness or freshness only with proof.
- `fox check` names test files that start a process, in one line of the text and in `process_tests` with `--json`. They may run the program, and no call in the index shows it.
- `fox mem read --json` prints the board as JSON, with the same filters, cursor and budget as the text form.
- `fox status --workspace PATH --read-only --json` and `fox mem stale` answer from one committed state while another process writes. Before, they failed as busy until the write-ahead log was empty.

### Agents and harnesses

- `FOXDB_NO_GLOBAL=1` keeps Claude Code's global memory notes out of every index run that a process or its children start, such as the automatic run of `fox mcp`.
- An index run no longer ends with `database is locked` when another fox process writes at the same moment. The first automatic index of a project could be lost that way.
- `fox_memory op=recall` (CLI `fox find --kind recall`) shows, under each past session or memory note, the decision rows that share words with the question, with handles for the code they cite. `fox ingest sessions` keeps up to 10 such rows per transcript, chosen by word cues after redaction. No model runs.
- `fox ingest sessions` reads Codex sessions written since 0.147 (turns, title, last answer, parent thread), leaves out Codex's approval reviewer threads, and reads Claude subagent reports handed back through a tool call. The first run digests every transcript in its window again and keeps each `x:` handle unless the session moves to another project; `--since-days` bounds it.
- Subagent reports delivered through a tool call (`SubagentHandback`, `StructuredOutput`) are saved to the board by a new hook, `fox hook subagent-report`. The plugin registers it; a manual install needs the two new entries from AGENTS-SETUP.md. Claude Code's own internal agents no longer post reports.
- A resumed subagent, or a teammate that gets a message, receives the brief it already has, byte for byte, and no new board snapshot.
- `fox check` no longer lists the callers of a Rust function that only became more visible, such as `fn` to `pub(crate) fn`. They still compile.
- `fox check` and `fox ready` no longer block on a renamed parameter that a call cannot name. In languages with named arguments they list only the calls that pass the old name, and `fox radar` follows the same rule.
- The opt-in stop gate lets a session pause while background tasks run. It also blocks once on a certain `fox radar` conflict that involves the checkout.
- Codex agents can opt out of the subagent brief with a `# foxdb: off` comment or `foxdb = "off"` in their `.codex/agents/*.toml` file.
- `fox dispatch --effort E` sets a worker's reasoning effort. On Codex 0.180 and later, writers run with `--approvals-reviewer user` and reviewers with `--no-read-memories --no-subagents`.
- Writer leases belong to a checkout, not a repository: writers in different worktrees run side by side, and a crew plan can have several. Two writers in one checkout are still refused.
- A worker report can say `tests.passed: null` when no tests ran. The dispatch brief names the live board only with `[hooks] swarm_board = true`.
- The compaction instructions ask the summary to keep each file's exact path and what was done or decided there.
- DeepSeek Harness: setup steps, hooks (`--harness dsh`), `fox dispatch --harness dsh` and `fox switch --for dsh`. Written from the dsh 0.4.0-alpha.1 docs and tested against a fake `dsh`, not a live one.
- The multi-agent and crew docs say when Claude Code's own agents, workflows and background sessions are the better choice. The skill is shorter.

### Accuracy

- A call through an object of unknown type is a guess in every language, even when only one method in the project has that name. In Java, Kotlin, Scala, C#, Swift, Dart, PHP, Ruby, Objective-C and Lua, a call is certain when the file shows the receiver's type: a typed parameter, local or field, a constructor in the same scope, `this` or `self`, or a static or module call. Many calls through typed objects that were guesses are now certain, and the number of arguments tells overloads apart. See [Limitations](docs/usage.md#limitations).
- Go calls through a receiver whose declaration states its type (a parameter, a typed `var`, a composite literal or a project function's result) reach that type's method, or the method promoted from its single embedded type. They are certain only when the type and method are unique in the package directory and, for another package's type, the import path and package name match. A package-qualified call such as `util.Parse()` no longer resolves to a same-name method.
- TypeScript and JavaScript calls through a typed parameter or local, `new Name()` or a typed `this` field are guessed callers of that class's method instead of a guess among every same-name method.
- C# and Dart calls with type arguments (`Leaf<int>(1)`) and C# calls through `?.` are indexed as calls. Through an object of unknown type, a call with type arguments is a guess, and so is a Dart call (`o.leaf()`, `o..leaf()`) that matches a top-level function.
- `fox check` also lists typed Go and TypeScript calls to an interface method as guessed callers of the implementations. Without `--strict`, guessed callers do not change its exit code.
- `fox context` can find identifiers such as `verified_identity` for questions such as “Where do we verify identity?” A verb and its inflected form count as one clue. When a class and method point to the same statement, it keeps the definition covering more query terms, prefers the method on ties and skips the local reranker if that leaves only one result.

### Safety

- `fox_read` and other reads through the path guard refuse absolute paths and `..`, and follow a symlink only when it resolves inside the project root to a name that is not denied.
- `compile_commands.json`, `Cargo.toml` and `package.json` are read only from regular files and up to a size cap, so a link to `/dev/zero` or a FIFO no longer exhausts memory or blocks indexing.
- Git runs with `core.fsmonitor`, hooks, signature checks and the repo's own filter and merge drivers disabled, without fetching objects a partial clone lacks, so a repo's `.git/config` cannot start a program through them.
- Names, paths, titles and session fields are printed on one line without control characters or escape sequences. Text quoted from a repo or a session is labelled as quoted, and board posts name their poster.
- Redaction of notes, handoffs and digests also covers quoted values with spaces, values in backticks and more bearer token characters. Recall masks absolute, `~` and `../` paths.
- A JavaScript or TypeScript file nested deeper than 5,000 syntax levels is indexed without symbols instead of stalling the indexer.
- Clang replay gives no proofs for more than 5,000 compile entries, a unit that takes over 20 seconds or a replay that takes over 60 seconds in total. It runs before the write transaction, so other fox processes can write to the store meanwhile.
- `foxd` uses a fallback socket directory only when it is private to the user, checks the peer's user id on both ends, and bounds request size, request time and concurrent connections.
- [docs/security.md](docs/security.md) describes the threat model and its limits.

### Fixes

- Tool output such as `__pycache__`, `*.pyc`, `.pytest_cache`, `node_modules`, `target` and coverage files no longer counts as a change when Git does not ignore it. A test run that writes only such files is stored, and `fox map` no longer shows them as modules. Source in a directory named `target` stays visible when Git tracks it.
- Multibyte text in a milestone heading or `.git/HEAD` no longer panics the session hook; hooks print nothing on a panic.
- Paged answers reserve room for the longest footer line. At very small budgets the first row is still printed whole, so one long row plus the footer can exceed the budget.
- `fox check` lists the targets of a line in one fixed order, and is several times faster when hundreds of signatures changed.
- `FOXDB_TRACE` also prints the time spent in each step of the store loop. `bench/scale.py` measures very large repositories.
- Large-repository indexing stages parsed files in batches before opening the SQLite write transaction.
  C call proofs built from source also run in parallel batches.
- TypeScript and TSX indexing finds type aliases and top-level constants. Files indexed by older
  parsers are updated automatically.
- `fox index` reports read and indexing errors. It exits 1 if the project root is unreadable or
  all code reads fail and there is no unchanged code. A failed Swift import still allows the
  other languages to be indexed.
- `fox find` puts exact names ahead of longer names and definitions ahead of same-name prototypes.
  Crowded prefixes show matches from more files on the first page. Anchored regex searches rank
  matching symbols ahead of approximate hits when the query has a literal prefix.

## 0.3.0 (2026-11-30)

### Commands and integrations

- `fox check` compares parsed signatures with Git HEAD and refreshes the working-tree index when it finds a changed or removed definition. It also checks renamed and deleted definitions, including Rust definitions with doc comments. Exit 3 lists untouched certain callers, exit 0 means it found none, and exit 1 means the check failed. Guessed callers are advisory. The opt-in Stop and SubagentStop hooks use the same check and preserve subagent reports across retries.
- Checks that need historical callers can reuse a cached HEAD index keyed by commit, eligible source contents and index version. The check revalidates historical Python caller evidence against the working tree before letting it block.
- `fox packet "<question>"` (MCP `fox_graph rel=packet`) combines definitions, callers and two-hop impact for up to four named symbols. Qualified names and valid source locations can disambiguate definitions. Rust packets also show trait impls for traits and trait methods, and guessed impls for types matched by name. Guessed callers are shown separately and repeated direct dependents are counted once. The default budget is 800 estimated tokens. The packet trims output to fit, reports omissions and falls back to search when it has no unique definition to expand. The local-model guide suggests trying 3200 tokens for models that benefit from more context.
- The first project-scoped MCP search, graph or read can index a small checkout automatically. File, walk, content and time limits bound that work. Linked worktrees have separate MCP indexes, and saved handles can be read from a ready store without waiting for migration.
- `fox mem stale` checks imported Claude auto-memory against its own project indexes for anchored citations that no longer resolve. It reports findings without changing the notes, handles inline backticks and tolerates non-UTF-8 store paths on systems that support them.
- `fox crew` starts native Claude Code and Codex sessions in separate worktrees, with tmux or Herdr integration. This release includes writer-lease, pane ownership, launch and hook fixes. The SubagentStart board instructions remain opt-in, with a regression test for the on-disk setting.
- An opt-in fact gate checks tool calls with a bounded work budget and skips uncertain suggestions. Added `server.json` and a registry guide for listing the local stdio server through the manual-install path.

### Call graph

- JavaScript and TypeScript caller certainty requires evidence for the target, including supported relative module paths. Ambiguous bindings and cross-language SCIP calls into JS/TS remain guesses.
- Python caller certainty requires binding evidence. Calls exposed to runtime rebinding or unresolved dispatch can remain guesses even when a name matches.
- `fox code module::Trait --rel implementors` (MCP `rel=implementors`) lists Rust trait impl headers and source ranges. Unconditional source paths the index can resolve and fresh rust-analyzer SCIP matches can earn certainty. Unresolved matching names remain guesses. Trait method impact includes methods in the corresponding impls.
- Rust call resolution follows supported qualified paths, aliases and scoped imports, accounts for local shadowing, and separates macros, functions and methods. Calls written in macro arguments can contribute evidence. Unknown receiver types and unresolved paths can yield guesses.
- C and C++ replay Clang commands from a root `compile_commands.json` to resolve supported direct calls. Editing the database downgrades stored call proofs until reindexing. Without a compilation database, the source-only resolver can prove a limited set of direct calls with visible matching declarations. Calls without binding evidence remain guesses.
- C indexes nested function declarators, function-pointer assignments and simple forwarding macros, and excludes calls that only appear inside other macro bodies or name a macro parameter. Same-name shell helpers no longer outrank C definitions. Go recognizes references in positional composite literals and methods on generic receivers, and distinguishes value receivers from package qualifiers.

### Verification and docs

- Seeded differential tests compare incremental indexing with full rebuilds through repository edits. Fixture setup accounts for macOS path handling, and the non-UTF-8 store-path regression runs on Linux.
- Added compiler-oracle caller and function-pointer tasks, two-hop impact labels, large Rust repository evals with grading rules, and a replay runner for `fox check`. The benchmark harness adds resumable runs, local-model and subagent arms, packet-budget comparisons, isolated clones and stores, provenance, precision and recall, and paired uncertainty reporting.
- Expanded setup and local-model guidance, added references for the indexing and retrieval approach, and qualified graph and benchmark claims by their measured scope.

## 0.2.6 (2026-11-23)

- The project is now called fox-db and lives at github.com/ManavA/fox-db (the old URL redirects). The crate, the `fox` and `foxd` binaries, `~/.foxdb`, the `FOXDB_*` variables, the `foxdb` MCP server, the `fox_*` tools, the `foxdb@foxdb` plugin and the release tarball names are unchanged.
- C++ member calls resolve through the receiver's declared or inferred type: a local (`Engine e;`, `Engine e(3);`), a parameter (`Pump* p`, `const Pump& p`), a global, a member of a typed struct (`car.engine.start()`) or of the class the method is in (`engine.start()` in `Car::go`, `this->pump->start()`), `auto e = Engine();`, `auto p = std::make_unique<Pump>();`, `new`, casts and `std::unique_ptr`/`shared_ptr` variables reach that class's method with certainty instead of a guess among every class with a `start`. A smart pointer's or `optional`'s own members (`p.reset()`) and a type in a library namespace with no project class of its name reach no project method; `std::string` beside a project `mylib::string` stays a guess. Anything in doubt stays a guess by name: a receiver whose class cannot be told (`auto x = lookup()`, a template parameter, a call `make()` that may be a method), a class name defined twice or also a typedef, a class that inherits the method instead of defining it, overloads, and virtual or overriding methods. Schema 27; C++ files re-parse once.
- Python calls through `self`, `cls` or `super()` reach the method Python would run, by the calling class's method resolution order (C3): a mixin ahead of a base, the left arm of a diamond, a subclass's own override, and for `super().m()` the next class after the caller's; `callers` and `impact` of an overridden method follow it. Anything in doubt leaves a guess: a base the index cannot follow (a library class, `make()`) unless the calling class defines the method itself, a guessed base link, a class attribute of the name that is no method (`step = _other`), a subclass that would run another definition, `super(Other, self)`, or a name no class of the caller's order defines. Generic bases (`class Repo(Base[T])`) count as bases. A class that appears, goes or whose bases resolve differently (also through a re-targeted import) re-scores the `self.`, `cls.` and `super()` calls of the hierarchy it belongs to. Schema 26; Python files re-parse once.
- C and C++ function-pointer members declared through a typedef (`typedef int (*op_fn)(int); struct ops { op_fn run; };`, also a typedef of a typedef or a function typedef behind a `*`, the typedef in any file) behave like `int (*run)(int)`: calls through them are callers of the member, `.run = impl` stores into it, and impact of `impl` reaches whoever calls `run`. A data member of a typedef type (`myint count;`, `op_fn *table;`) stays a field, and so does a member whose typedef has definitions that disagree. Schema 25; C and C++ files re-parse once.
- `callers` of a C function-pointer member lists the lines storing a function in it (`.irq_mask = foo_mask,`) as their own group after the call sites, `stores a function in it (not calls): N`, no longer among the references that are not calls, and they no longer make the answer read as incomplete. `callers` of a function counts the documentation lines naming it after the verdict (`plus N in docs (not code, not listed)`) and never lists them.
- The SubagentStart brief no longer carries the swarm board protocol line by default: in A/B runs it gave parallel subagents nothing and cost more. `[hooks] swarm_board = true` in `config.toml` brings it back. The parent packet and parent read lines stay.

## 0.2.5 (2026-11-21)

- C and C++ function-pointer struct members are indexed; a call through a member (`a_ops->bmap(...)`) resolves through the receiver's declared type to that member, never to a same-name global, and functions stored in members (`.bmap = ext4_bmap`) are dispatch targets for impact and overrides. On a Linux kernel benchmark, ops-table dispatch recall went from 0 to 1.0. Schema 24; C and C++ files re-parse once.
- The SessionStart brief is fast on very large stores (about 30 ms on the Linux kernel, was about 2 s, which missed its deadline).
- `fox_find` expands a question in words one hop over the call graph, so the files the matching code calls into or is called from rank in the same answer (`FOXDB_EXPAND=0` turns it off).
- The handoff board doubles as a swarm log: fact, failed, summary and question entries with handle attachments, a per-agent `since=me` cursor, and the parent's read files listed as handles in the subagent brief.
- Multi-agent orchestration (`fox dispatch`, `fox wait`) works on macOS.
- Ties between same-score candidates and sorting follow newer clippy; reviewers' fixes for C block scoping, typedef namespaces and incremental re-scoring.

## 0.2.4 (2026-11-19)

The v0.2.3 tag was never released: CI caught that ties between same-score candidates broke differently per filesystem. 0.2.4 is 0.2.3 plus that fix.

- Ties break the same way everywhere: files are indexed in path order. A Python call through a whole-module import (`import core; core.plan()`) resolves to that module's function.

First answers that were empty, wrong or padded in agent benchmark transcripts are fixed.

- `fox_read` also carries `anthropic/alwaysLoad`: with only `fox_find` and `fox_graph` loaded,
  agents read bodies with the native Read instead. The brief's tool line now names
  `fox_read target=<handle>` as the way to read a body.
- `callers`, `refs` and `impact` account for every line that names the target as a whole word
  in the code of its language, so the answer is a labelled superset of `rg -w name` there. The
  first line counts them by group (`16 lines name `f`: 7 calls, 1 definition, 5 imports,
  2 declarations/prototypes, 1 in 1 same-name definition elsewhere, 1 comment; all accounted
  for in indexed Python code`, the code the verdict covers); every occurrence on a line needs its own reference or definition; comments and strings come from the file's tree-sitter parse, and names in strings are
  counted as possible dynamic uses. It reads `all accounted for` only when every line is
  positively classified, the scan was complete and the index is proven fresh (no cited file
  changed, no code file added or edited since indexing that names it, none too big to index,
  nothing pending); otherwise it says what is missing. A complete answer adds nothing else; an
  incomplete one lists at most 20 rows (unresolved lines first, then references that are not
  calls, declarations and imports) and counts the rest. The count is built once per index
  generation on a few threads, capped at 5000 files, 200 MB or 2 s. A name with no indexed
  definition lists its lines instead of answering nothing. On 80 scrapy commits that removed or
  re-signed a function, the share of the lines those commits changed that callers plus refs
  list went from 34% to 37% (only 20 rows are listed; the rest are counted in the first line).
- A call through a module, another type's value or an unrelated receiver no longer resolves
  with certainty to a same-name definition in its own file (`core.plan()` beside a local
  `plan`, Go `s.inner.Plan()` inside `Server.Plan` or `x.plan()` on a local of another type,
  Kotlin `i.plan()`); Swift calls reach Objective-C methods. Every project's references
  re-score once (store schema 22).
- Python `@overload` stubs and property setters/deleters beside their definition are no
  symbols of their own, so the name has one match and calls to it are certain (`must_defer`
  with three stubs said "4 matches" and every call was `guess 1 of 4`); the stub lines count as
  declarations. Python files parse again once (store schema 21).
- `fox_find` no longer pads an identifier's first page with the same attribute repeated in
  every subclass: a field that only contains the name ranks lower, and each further symbol of
  a name already shown counts less (`CrawlerProcess` listed nine `requires_crawler_process`
  fields in its first twenty rows). Long prose queries (an issue's text) keep the identifiers
  in them (`get_proxy`, `RetryMiddleware`, `fetch()`, anything in backticks) among their
  search terms instead of only the longest words.
- A qualifier naming a directory with a dot in it resolves: `yaml.v3.Marshal` and
  `gopkg.in/yaml.v3.Marshal` reach `vendor/gopkg.in/yaml.v3`.
- reStructuredText and AsciiDoc files are split into doc sections like Markdown, so
  `fox_find` answers what the docs say about X in projects documented in `.rst` (scrapy,
  Django); they are read again once. The server instructions and `fox_find` description say
  it answers doc questions.
- `impact` rows at d1 show the line that uses the target (`| :5 raise HttpError(401)`), not
  only the dependent's definition line, and d1 `(top)` rows show their first use line.
- A Go target qualified by its package resolves: `pod.GetContainerStatus`, the repo path
  `pkg/api/v1/pod.GetContainerStatus` or the full import path. `fox_find` takes the same names.
  A qualifier may also be a dotted Python or JS module (`pkg.fields.json.JSONField`). Every
  segment must match (`pkga.Server.Start` is pkga's, Java `p.A.run` is p/A's), an import path
  prefers the longest directory match (`vendor/github.com/acme/pod` over a lone `pod/`), and a
  Go file stem is never a package.
- `overrides` of a method lists the same-name methods of its subtypes at any depth, and the
  methods it overrides, instead of the types that reference it (`Field.get_db_prep_value` said 0;
  it now lists 16).
- Struct and class fields are symbols of kind `field` in Go, C, C++, Rust, Java, C#, TypeScript,
  JavaScript and Python, so `fox_find ContainerLogMaxWorkers` finds the struct field first.
  Fields are never call or reference targets, so callers of a same-name function stay certain;
  `callers`, `refs` and `impact` of a field say its uses are not tracked and list the files that
  name it, its own file included; an answer with no mentions says that does not mean the
  field is unused. A JS/TS class field holding an arrow function is a method, reached with
  certainty only through `this`, its own file or a receiver named like its type (else a guess).
  A qualified target matched equally well by several definitions says so. Files of those grammars
  and PHP parse again once (store schema 20), and when that is most of a project the full-text
  tables are merged at the end, so an upgraded store is no larger than a fresh one.
- When an identifier names a symbol, `fox_find` returns that symbol, names that contain it and
  files or docs that hold it; rows that only share one of its words (docs matching `contains` for
  `IContains`) or only neighbour it in the call graph (the callees of `exec_simple_query`) are
  left out. Doc sections holding a snake_case name (`get_user`) stay. One lookup checks all
  rows at once.
- When the name occurs in lines an answer could not resolve, `callers`, `refs` and `impact` no
  longer ask for `rg`: they are listed at the end as `unresolved mentions` (`path:line | code`).
- Answers carry code. `callers` and `refs` rows end in the call site's line (`  :338 Caller c:1f | return f(x)`),
  or list one `   :line | code` row per site for a caller with several; `impact` rows end in the
  dependent's definition line. The code is shown only when the line still names the target
  (a file changed since indexing shows none), clipped around the name. Code rides along only
  when the whole answer with it fits the budget; otherwise the rows are locations only, as
  before, and the second line names the budget that shows the code (when one up to 4000 does).
- The server instructions, the four tool descriptions, the skill and the brief's tool line lead
  with the question each tool answers ("Where is X?", "Who calls X, and what breaks if X
  changes?"), say to call foxdb first even when a grep looks quicker, and no longer say to skip
  it when one grep answers. The skill is a find, trace, read loop with a completion check. A
  literal string, error message or config value goes to Grep (a kind of content, not a call on
  effort); past decisions go to `fox_memory op=recall`, not `fox_find`. The descriptions say
  that only tree-sitter graph rows carry code and that `~` also marks a Swift file changed since
  the build. Empty-answer hints give the MCP call, not the CLI.
- An empty answer while a project's first index is still running says that foxdb is indexing
  it and to use Grep and Read until it finishes, instead of `no matches`.
- `fox_find` and `fox_graph` carry `_meta: {"anthropic/alwaysLoad": true}`, so Claude Code loads
  them up front instead of deferring them behind tool search. `context-budget.json` now also pins
  the brief's tool line, the bytes every session pays before its first call (instructions, tool
  list and brief line: 5,171) and the list of always-loaded tools.
- `fox_read` with no mode returns a symbol's body, and for a file its declarations with the last
  line of each (`..N`) and how to read one. File outlines count fields instead of listing them;
  a type's own outline lists its fields.
- In a read-only sandbox (`codex sandbox` read-only and workspace profiles) `fox find`, `fox code`,
  `status`, `stats`, `drift`, `pack` and `mem check` no longer fail with "unable to open database
  file". When SQLite cannot open the store's side files, the store's directory is not writable
  and no `-wal` holds unmerged pages, these short CLI reads open the store `immutable=1`. If the
  main file changes during the read (a writer outside the sandbox checkpointed), the command reads
  once more, then says so instead of answering from mixed pages. A store from an older build is
  refused with a message to run fox once outside the sandbox. foxd and the MCP server, which keep
  connections open, never use this mode. A daemon socket the sandbox cannot reach falls back to
  answering directly, as before.
- `fox_read` no longer answers a repeat with `= already sent in this session`. One `fox mcp`
  process serves a Claude Code session and all its subagents (tool calls carry no agent
  identity) and outlives compactions, so the reference pointed subagents and compacted sessions
  at text they never had. The `fresh` argument is gone from the tool list. The CLI keeps its
  per-`FOXDB_SESSION` set for `fox code --rel src|outline`, and the PreCompact hook now clears it.
- The weekly `fox saved ~N tokens` line and `fox stats` compare each answer with a ranged read of
  30 lines around each cited line (never more than the file), not with reading every cited file
  whole, which overstated savings about tenfold.
- `fox hook pre-compact --harness claude` prints four plain lines, which Claude Code hands to the
  compaction summariser as instructions: keep the `path:line` anchors of files being read or
  edited, the symbols being changed, leads already ruled out, and the packet handle `h:…` the
  hook just saved. The text depends only on that handle; Codex gets nothing.
- `fox mem check` (MCP: `fox_memory op=check`) lists memory lines that cite symbols, paths or
  flags that no longer exist, as `path:line | the line | what is missing`, from the project's
  Claude Code auto-memory, `AGENTS.md` / `CLAUDE.md` files and `op=note` notes. Only
  code-shaped tokens that resolve to nothing in the index, the code text or the file system are
  flagged, and each name only when it is anchored to the project on its own (attributed to a
  project path, or qualified by a project symbol); lines recording an absence, planned work or a
  hypothetical are skipped. Memory files are never written. A capped MCP answer counts the rows
  it left out. Each index run records the count (one pass over the code text, about 0.3 s on a
  28 MB project), and while it is above zero the session brief carries one
  `stale memory: N lines … (fox mem check)` line.

## 0.2.2 (2026-11-18)

`impact` finds much more of what a change breaks and says when it may have missed something; the
session brief names the MCP tools.

- The SessionStart and SubagentStart brief names the `fox_find`, `fox_graph`, `fox_read` and
  `fox_memory` MCP tools on its second line, with the `fox` CLI as the fallback, so an agent with
  no shell can still use foxdb. The line stays when a long brief is cut for its budget.
- `impact` keeps uses at a file's top level (a C command table, a Python module-level call, a
  test registered inside an anonymous callback). The file is listed as `  :line (top)` at the
  depth it first appears, counted in the totals and not followed further.
- A function passed as a value is a reference: C and C++ initializer list elements and call
  arguments, Go identifier arguments, Python arguments and keyword values, and JS/TS arguments.
  A parameter or local of the same name is not, in any declaration form (Python comprehension,
  `with`/`except ... as`, `*args`, walrus and module-level loop variables; JS destructuring, rest
  and `catch` parameters; Go `select` and type-switch variables), nor is an all-caps C constant
  or macro (`elog(ERROR, ...)`). A parameter hides the name only in its own function, lambda or
  comprehension; a name taken from `require(...)` or a module-level rebinding of a definition
  (`main = click.command(main)`) hides nothing. A call of a parameter or local
  (`def load(parse): parse(s)`, a Go closure) calls no definition. A definition inside a function
  is visible only inside that function, where it shadows same-name definitions outside (a nested
  `to_str` no longer claims the rest of its file's `to_str()` calls). A value read through a receiver (`f(request.id)`) resolves to a
  member only through `self`/`this`, an import or the exact type name, in its own file too.
- Python and JS: a bare name never resolves to a method, and a call through another object's
  receiver (`self.connection.close()`) is no longer certain to reach a same-file method. A name
  imported from a module (`import { X } from "./m"`, `from pkg.core import X`, including a
  package that re-exports it, and `from m import x as y`) resolves to that module's definition;
  one imported from a module the project does not hold (`from json import loads as parse`, a JS
  package) resolves to none of the project's. A Python name imported from a project module that
  only re-exports it under another name is left unresolved.
- A call guessed among more than eight same-name definitions through a receiver named unlike the
  target's type (`response.close()` with dozens of `close` methods) is no longer listed as a
  caller or dependent; the header counts it (`, 3 weak guesses left out`) and a `partial` or
  `may be incomplete` line says it may be real.
- Dispatch: a method's `impact` also lists callers of the interface or base methods it
  implements or overrides (` via Router.add`), and an interface method's `impact` lists its
  implementations (` implements Router.add`) and their callers. Supertypes come from TS
  `implements`/`extends` (on any line of the class header), plain JS `extends`, Python base
  classes, Kotlin and other grammars' supertype lists, stored as their own reference kind and
  followed only when resolved with certainty. A Go
  type implements an interface when it has every method of it, embedded interfaces included (an
  interface embedding one outside the project is skipped), and the link has evidence: both in one
  directory, or a file of the type's package that imports the interface's package (by its full
  path: a standard library `log` is not the project's `internal/log`) and names the interface.
  A Go qualifier is the name the file uses for an import (its alias, else its last segment). A caller of the interface method found only by a name guess is listed but not
  followed further, and in Python and JS only counts through `self`/`this` or a receiver named
  like the base type. A capped candidate list adds a `partial at d1:` line.
- Go package-qualified calls (`stats.Register()`) prefer the package named by the full import
  path, and reach only packages of that name (`io.Reader` is not the local `Reader`); method
  calls on values (`req.Header.Get()`), including a local named like a package
  (`user := ...; user.Save()`), get no such preference.
- Finding a function's locals and a call's receiver no longer walks up the tree from every
  name: a deeply nested function (psql's `tab-complete.c`, one function with hundreds of
  `else if`) indexes several times faster than in 0.2.1.
- `impact` adds lines starting `partial at dN:` when the walk stopped (5000 dependents, or past
  depth 4) or when a call named like a dependent was guessed to another same-name definition our
  dependent was a real alternative to (a receiver named like its type, or no nearer the call), in
  a file the answer does not list. The existing "also appears in N other files" check now covers
  every file the answer lists at any depth.
- A paged `fox code` or board answer ends `+N more (answer cut) · cursor=K`. Search footers and
  the MCP tool definitions are unchanged.
- Known gaps: a C++ method call (`s.compute()`) can resolve to a same-name free function, a
  TypeScript default import used under another name is not followed, and a call through a Go
  parameter typed as an embedded interface does not dispatch.
- The store moves to schema 19: on the next index run every code file parses again once, and
  every project re-scores its references.

## 0.2.1 (2026-11-17)

Caller and impact answers no longer look complete when they are not, and more calls resolve.

- C and C++: a free function call resolves by name across the whole project (one global
  namespace), not only near the definition. A header prototype stands for its definition
  instead of competing with it, `static` functions outside headers stay in their own file, and
  among several same-name definitions the one nearest in the tree that is not under a test,
  sample or tools directory is taken (labelled `guess 1 of N`). A function named in a designated
  initializer (`.open = foo_open`) is a reference; a parameter or local of the same name
  (`.size = size` in `f(int size)`) is not.
- Calls through a receiver chain or a property (`theme.current.palette.fill()`,
  `inputs.render(plan)`) resolve by their last name. The receiver's last name breaks a tie
  between candidates already in scope (Go embedded fields such as `pl.Evaluator.Preempt()` reach
  `Evaluator.Preempt`). When it is the only signal (`palette` and an unimported `Palette`), the
  call is a guess for a name of several words and stays unresolved for a one-word name, since
  the receiver's real type is unknown (`state.update()` on a library `MutableStateFlow`). With no
  signal at all, a receiver call whose name has several words is a guess among at most three
  same-name members (`guess by name`, `guess 1 of N`); one-word names (`push`, `get`) and
  standard-library method names (`toString`, `hashCode`, `is_empty`, `to_vec`) stay unresolved.
- Function references are references: Kotlin `::fn` and `Type::fn`, and in Go a function named
  by a plain identifier in a keyed composite literal (`RunE: runCmd`), unless a parameter or local
  of the enclosing function has that name. A package-qualified value (`RunE: cmd.Run`) is not
  captured; the completeness line counts its file.
- A symbol query prefers the name as typed over a same-name symbol in another case
  (`render` the method before `Render` the class), and a definition over its C prototype.
- Completeness signal: `callers` and `refs` (CLI and MCP `fox_graph`) add one line when the
  name occurs in more files than the answer lists, counted from the index only (unresolved or
  guessed references of that name, and every code file holding the name as a whole word, case
  as typed, anywhere in the file: file-scope initializers, macro bodies, comments): `may be
  incomplete: `name` also appears in N other files; confirm with: rg -nw name`. `impact` adds
  the same line as `partial at d1: ...`. Nothing is added when the counts agree. Files that
  define a same-name symbol of their own are not counted.
- Source directories named `target` (Linux `drivers/target`, `drivers/nvme/target`) are indexed.
  A `target` directory is skipped as build output only beside a build manifest (`Cargo.toml`,
  `pom.xml`, `build.sbt`, `build.gradle`, `project.clj`) or when it holds a `CACHEDIR.TAG`.
- The store moves to schema 15: on the next index run, C, C++, Objective-C, Kotlin and Go files
  parse again once (handles of their symbols change), every project re-scores its references,
  and every code file is read once more for its words (a new `fts_word` table).

## 0.2.0 (2026-11-17)

Highlights: an opt-in precise tier from SCIP indexes, an opt-in tantivy backend for Linux-sized
projects, a faster change detector for trees of 50,000+ files, and an opt-in vector arm. With
none of them switched on, answers, speed and store size match 0.1.0 (checked side by side on
small and medium repos). The README now leads with agent-driven install.

- An opt-in vector arm (milestone 8), not in the default build. Built with
  `--features vectors`, switched on with `vectors = true` in config.toml, and fed by
  `fox vectors setup`, which names the model (model2vec `potion-code-16M`, MIT, 65 MB from its
  Hugging Face repository at a pinned commit, sha256-checked) before downloading anything. Static
  embeddings computed in Rust (no ONNX, no GPU, no server) over every tree-sitter symbol's body
  text and every doc heading, kept in one flat int8 file per project under
  `~/.foxdb/vectors/`, refreshed after each index run (only changed files are parsed again;
  a run that changes nothing only moves a small stamp file). Only sentences of five words or
  more read it, never identifiers, tokens or short phrases; it is fused after the other arms. A
  stale, damaged or missing index, a missing model or any error leaves the arm empty, so the
  answer is the one without it. In a store holding only that project, a private Kotlin app's
  vague recall@5 rose from 0.56 to 0.68 (MRR 0.38 to 0.48) and kubernetes gained a little (vague
  MRR 0.26 to 0.28, recall@5 unchanged); exact and lexical sets are unchanged. In one store
  holding several projects, as a real `~/.foxdb` does, the gain is small or none (kubernetes
  vague MRR 0.278 to 0.277, the Kotlin app's vague recall@5 unchanged). `fox vectors build` and `fox vectors status`
  manage it. Without the feature or the setting nothing changes: same answers, no files, no
  work.
- Big projects (milestone 7), opt-in. With `[search] backend = "auto"` a project of about a
  million rows or more (a Linux-sized tree; `[search] tantivy_min_docs`) gets a tantivy index,
  kept by `foxd` from a change log written in the same SQLite transaction as the full-text rows;
  `backend = "tantivy"` or `[search.projects]` gives one to a named project. The default is
  `fts5` (no tantivy anywhere) because tantivy's recall trails FTS5 on the kubernetes eval sets.
  Searches read an index only when it has applied every logged change and use FTS5 otherwise, so
  a save is never missing from an answer; FTS5 stays in full. Crash recovery replays the log; an
  index ahead of SQLite, unreadable, or with a missing or damaged segment file is rebuilt; a
  deleted index directory is refilled; a panic in tantivy falls back to FTS5 (release builds now
  unwind instead of aborting). `foxd` writes with one thread and `writer_mb` MB, fills included.
  `fox index rebuild [--backend tantivy|fts5]` builds or drops one, and `fox status` shows its
  lag and whether it is damaged. On Linux `find` p95 fell from about 450 to about 155 ms. The
  `tantivy` Cargo feature is in the default build (about 2-3 MB per binary);
  `--no-default-features` leaves it out.
- A cheaper change detector for trees of 50,000 files or more: the last walk is kept in
  `~/.foxdb/walk/` and a save stats the recorded directories and files instead of walking the
  tree, re-walking only directories that changed and falling back to the full walk whenever it
  cannot be sure. A one-file save on Linux went from 1.8 to 0.67 s. `.git` counts by its presence
  only, so git commands (which touch it) do not force the full walk.
- Smaller projects (anything below both thresholds, kubernetes included) are unchanged: same
  answers, same store, no new files or background work.
- Precise tier from SCIP (milestone 6): `fox scip import <index.scip> [--project P]` reads an
  index your own build produced (scip-java, rust-analyzer `scip`, scip-python, scip-typescript,
  scip-go) and makes the tree-sitter references it covers precise, `guess 1 of N` labels
  included. Per-file freshness by content: a document is trusted only when the index embedded
  its text and that text is the current file, with fallback to tree-sitter for changed files.
  Documents without text (the default for most indexers) are ignored unless the import is given
  `--trust-mtime`, which is opt-in because a modification time cannot prove what the indexer read;
  a re-import replaces the previous one. `fox status` shows the SCIP tier and its freshness;
  `fox drift` reports a symbol moved to another file by its SCIP id. No new dependency, and
  nothing changes for a project without an import.
- The repository is public. Cloning and install need no GitHub login: `scripts/install.sh`
  downloads the release asset with curl or wget and checks its sha256 (`gh` only as a fallback).

## 0.1.0 (2026-11-16)

First release. Linux x86_64 binary tarball (`fox`, `foxd`, skill, README, AGENTS-SETUP, CHANGELOG,
docs, `config.example.toml` and `scripts/install.sh`) with a
sha256; other platforms build from source.

Index and search
- One SQLite store (WAL, contentless FTS5) for every project: files, directories, Markdown
  sections, milestone logs, Claude Code memory notes and code symbols.
- Swift symbols and callers from Xcode's index store; 18 more languages through built-in
  tree-sitter, with scope-aware name resolution and `guess 1 of N` labels for ambiguous calls.
- `find` runs exact, keyword, body, substring, prefix and graph arms in parallel, fused with
  weighted reciprocal rank fusion and code-aware re-ranking; questions read doc comments and
  bodies, identifiers read names.
- Per-project id ranges keep search scoped inside a store shared by several large projects;
  change-sized incremental resolution keeps saves on large trees in seconds.
- `fox eval retrieval` with checked-in query sets as a quality gate; the `SearchBackend` seam
  for a later tantivy or vector backend.
- `fox drift` and `fox pack` for docs that cite code; read-only digests of past Claude Code and
  Codex sessions.

Agents
- CLI `fox`, daemon `foxd` (warm graph and result cache) and an MCP server with four tools:
  `fox_find`, `fox_graph`, `fox_read`, `fox_memory`.
- Budgeted answers with handles and `path:line`, cursors, "already sent" references.
- Fail-open Claude Code and Codex hooks (session brief, subagent brief, subagent report,
  pre-compact packet), all prompt-cache safe and size-committed in `context-budget.json`.
- Multi-agent: a shared board with topics and cursors, handoff packets with lineage, leased
  takes, writer leases, an agent registry with process liveness, `fox dispatch` and `fox wait`
  for Codex and Claude workers with verifiable reports (base and head commits, schema-checked
  answers, rule checks), `fox switch` across harnesses, `fox swarm` for whole plans with a review
  panel, and T3 Code support.

Release
- `fox --version`.
- `scripts/install.sh` installs into `~/.foxdb/bin` without root, from the release asset when
  `gh` is logged in, else from source.
- Docs split out of the README into `docs/`, plus `AGENTS-SETUP.md` for agents doing the setup
  and `scripts/docs-test.sh`, which runs every runnable block of both in a scratch home.

Known open items: a single save on a Linux-sized tree takes about 1.5-2 s; shared-store search
p95 under 150 ms is open and likely missed, since the milestone 5 body arm made `find` about
1.4x slower (not re-measured on a quiet host). See `docs/benchmarks.md`.
