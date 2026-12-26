# fox map

`fox map` prints a ranked outline of the current project: its modules, the calls between them and the most central symbols. Read it before you enter a repository you do not know. It reads the index and Git, and changes neither.

```
fox map [--focus PATH|SYMBOL|diff] [--budget TOKENS] [--json]
```

```
shop · 6 files · 7 symbols · 6 modules
src/log  rank 0.349  1 file, 2 symbols
  function write_line  src/log.rs:1  c:f
src/api  rank 0.199  1 file, 1 symbol  calls src/log 1, src/store 1
  function handle_request  src/api.rs:4  c:a
```

The text form fits 1000 tokens unless `--budget` says otherwise (32 to 4000). It lists modules by rank and prints as many symbols per module as leave room for the modules that hold most of the rank. Pass a handle such as `c:f` to `fox code` for callers or source. When a module has proven calls, the text form names only the modules it provably calls; the JSON form lists the others too.

## Rank

Rank is PageRank over calls and type references: a definition ranks high when central code uses it. It runs a fixed number of rounds over definitions numbered by path and line, so the same code gives the same ranks after any number of index runs. The ranks of all definitions and files sum to 1, and a module's rank is the sum of its parts.

- A guessed call weighs 0.03, divided by its number of candidates. A certain call weighs 1.
- A call guessed among more than 8 definitions is left out.
- Tests, generated code and vendored code keep a tenth of their rank.
- Code outside any definition counts as a node of its own, one per file.

`--focus` starts the rank at a module, a file, a directory, a symbol, or the definitions the uncommitted diff touches (`diff`). Code near the focus rises, callers included. It takes every module id the map lists, such as `src/lang` for `src/lang.rs`. When a directory is split, its id means the files the map keeps in that module, and `src/` with a slash means the whole directory. Below the top of the checkout, a path from the current directory comes first. For a directory named `diff`, write `./diff`. If a symbol name has several definitions, the map uses the first and a note names it.

## Modules

A module is a directory. Fox starts with the top directories and splits a module that holds more than a quarter of the project's own symbols (tests, generated and vendored code left out):

1. into its subdirectories, with the files directly in it kept together under its own name;
2. then, if 4 or more files sit directly in it, into one module per file name without its extension.

`src/db.rs` and `src/db/` therefore share the module `src/db`. Files at the top of the repository form the module `.`.

## JSON

`--json` prints one object. It ignores `--budget`.

```json
{"version":1,"project":"shop","focus":null,"modules_total":1,"modules_hidden":0,
 "modules":[{"id":"src/api","files":7,"symbols":120,"rank":0.21}],
 "edges":[{"from":"src/api","to":"src/db","calls":31,"certain":28}],
 "symbols":[{"handle":"c:1f","name":"connect","kind":"function","path":"src/db/mod.rs","line":10,"rank":0.03,"module":"src/db"}],
 "checkouts":[{"name":"feature-x","branch":"feature-x","worktree":".claude/worktrees/x","current":false,"dirty":true,"changed_files":4,"modules":[{"id":"src/api","files":3},{"id":"src/db","files":1}],"agents":[]}],
 "coverage":{"complete":false,"notes":["3 calls between modules were guessed by name."]},"stale":false}
```

- `modules_total` counts all modules of the project, and `modules_hidden` those that `modules` leaves out.
- It holds at most 60 modules, 400 edges and 120 symbols. A note says what was cut. An edge goes when one of its modules was cut.
- `edges` count call sites between different modules, calls outside any definition included. `certain` is how many of them Fox can prove against the files on disk; the rest are guesses. A call from or to a file that changed since the last index is never certain. Swift index-store calls count as guesses here.
- `symbols` counts and lists definitions without fields, prototypes and module declarations. `name` includes the containing type.
- `checkouts` lists the current checkout, the main one and the linked worktrees with work on them, as [`fox radar`](radar.md) does, with the modules each one changes and its running agents. The text form prints those with changes or agents under `changed now:`.
- `stale` is true when an indexed file changed since the last index. A file added since then is not detected. Run `fox index` to refresh.
- Handles are only good until the file is parsed again.
