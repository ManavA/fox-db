# fox radar

`fox radar` finds work in parallel checkouts that will not fit together. Run it in any checkout of a repository, before you merge or while several agents work.

Git compares lines. When one agent changes a function's signature and another adds a call to the old one in a different file, Git merges both without a conflict, and the build breaks. Radar compares definitions and calls, so it reports that pair.

```
fox radar [REV...] [--mine] [--all] [--base REV] [--json]
fox radar --watch [--interval SECS] [--all] [--base REV] [--json]
```

- Without `REV`, it compares the current checkout, the main checkout and every linked worktree that has uncommitted changes or commits the main checkout lacks. Uncommitted and untracked files count.
- `REV...` compares the current checkout with those branches or commits. A branch needs no checkout. If it has one, its uncommitted work counts.
- `--mine` keeps only the pairs that involve the current checkout.
- `--all` adds worktrees unchanged for 14 days. A worktree with a running agent is always in.
- `--base REV` replaces the merge base of each pair.

## Example

Two worktrees start from the same commit. `feature-x` adds a parameter to `parse` and updates its caller. `feature-y` adds `src/jobs.rs`, which calls `parse` the old way. `git merge-tree` reports no conflict in `src/parser.rs` or `src/jobs.rs`.

```
$ fox radar
fox radar: 1 certain conflict across 3 checkouts
  conflict stale_call `parse`: feature-x src/parser.rs:1 changes the signature; feature-y src/jobs.rs:4 job calls parse(9) (git merges it cleanly)
    before: pub fn parse(a: u8) -> u8
    after:  pub fn parse(a: u8, base: u8) -> u8
compared:
  feature-x (current) .claude/worktrees/x, 2 changed files
  main ., no changes
  feature-y .claude/worktrees/y, 2 changed files
```

## What it reports

| Kind | Level | Meaning |
|---|---|---|
| `stale_call` | conflict | One side changed, renamed or removed a definition. The other added or edited a call to the old one. |
| `duplicate_definition` | conflict in one file and container, else risk | Both sides added a definition with the same name. |
| `same_definition` | conflict | Both sides changed the same definition to different text, or one removed what the other edited. Where Git reports a conflict that no definition explains, in any kind of file, the row names the file as its `definition`. |
| `changed_callee` | risk | One side changed the body of a function. The other changed a function that calls it. |

The most important rows come first: certain before guessed, and what Git does not report before what it does.

Changes in formatting and comments alone do not count, unless Git reports a conflict there. A definition nested in another is compared on its own. A Rust function that only becomes more visible has not changed its signature. A renamed parameter counts as a change of the body where a call cannot name it: in Rust, Go, C, C++, Java, JavaScript and TypeScript, and for a positional-only parameter elsewhere. Where a call can name it, such as in Python, Swift or Kotlin, only a new call that passes the old name is a `stale_call`. A call that hides the names, such as `f(**options)`, is a guess. Two parameters that swap names are a changed signature.

## What certain means

A row is `certain` only with proof. Every other row carries the word `guess`.

- `stale_call`: Fox indexes the calling side in memory, and the index resolves that call to that definition with no guess and nothing stale. The definition's name is unique in its file. For a removed definition, nothing else may answer to the name: no other definition in the project on either side, no glob import or macro in the two files, no built-in function, and no base class. A removed Rust or Go method is always a guess, because a trait or an embedded type can offer it, and so is a removal in a language other than Rust, Go, Python, JavaScript and TypeScript.
- `same_definition`: it is a function or method whose name is unique in the file, before and after, on both sides. Edits to the same type or constant are guesses, because two added members can both be right. A removal is certain when Git reports a conflict in that file. A row that names a file is always certain.
- `duplicate_definition`: both are in the same file and container, of the same kind, in a language where one name has one definition there. Legal pairs are guesses: a getter and a setter, a static and an instance method, two TypeScript interfaces, a macro and a function, and definitions under a `cfg`, an `#ifdef` or an `if`. If both sides added the same text, Fox lists it only when Git's merge keeps both copies.
- `changed_callee`: the index resolves the call as above. The row is still a risk: both changes may be right together.

Certain does not mean that the compiler will reject the merge. A new optional parameter also changes a signature, and an old call to it may still work. Read both places.

## Limits

- Radar reads the languages Fox parses. It does not see a call through reflection, a string, a macro's expansion or a configuration file.
- It matches names, so a change to a constructor such as `__init__` does not reach a call written as the class name. A type with a new field does not reach the code that builds it.
- A new call that shares only a name with the changed definition is not listed when nothing connects the two, for example `s.trim()` or a function imported from another module. A note counts such calls.
- A name defined more than once in a file (overloads, conditional code) gives guesses only.
- A side's own forgotten callers are the job of [`fox check`](usage.md).
- It runs at low CPU priority and indexes with at most 4 threads. It compares at most 12 checkouts, and 200 changed code files in each, newest first. It does not parse vendored or generated files, and it does not read uncommitted files with secret-like names. An untracked file that is vendored, generated or over 1 MiB is not compared as text. A project with more than 20,000 code files is not indexed, so its calls are guesses.
- The text form shows the first 30 certain conflicts, 10 guessed conflicts and 10 risks. `--json` lists up to 200 rows.
- Proof needs an index of each checkout whose calls are in question. Building those is the slow part of a run, and nothing is kept for the next one.
- When Fox leaves something out or lists a guess, a note says so and `coverage.complete` is false.

Radar writes nothing into the repository: no commit, object, ref or index change. It asks Git for the merge with a temporary object directory. If the project is indexed (`fox index`), radar starts from those rows and parses only the files that differ.

## Watch

`fox radar --watch` stays open and prints one line for each new certain conflict between this checkout and another one.

- The first look prints the certain conflicts that exist. After that, only a conflict the look before did not have gives a line. One that goes away and returns is told again.
- Guesses, risks and resolved conflicts print nothing. Run `fox radar --mine` for the full picture.
- It looks every 60 seconds. `--interval` takes 15 or more. It compares only when a commit or an uncommitted file of some checkout changed, so an idle repository costs one `git status` per checkout and look.
- With `--json`, each line is one object: a row as in `rows` below.
- Ctrl-C or SIGTERM ends it with exit code 0. It also ends when the reader of its output or the process that started it goes away.
- If the first look fails, it says why and exits with 1. A later failure is tried again at the next look.

In Claude Code, the plugin's `radar` skill starts this watch in the background the first time it runs, and Claude gets each line as a notification.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | no certain conflict; there can be guesses and risks |
| 1 | error, with a message on stderr |
| 2 | wrong usage |
| 3 | at least one certain conflict |

## JSON

`--json` prints one object on one line. This is the example above, wrapped, with one of its three checkouts. Lines are one-based, and paths are relative to the row's checkout.

```json
{"version":1,"project":"shop",
 "checkouts":[{"name":"feature-x","branch":"feature-x","worktree":".claude/worktrees/x","current":true,"head":"<commit id>","dirty":false,"changed_files":2,"agents":[]}],
 "rows":[{"kind":"stale_call","level":"conflict","certainty":"certain","definition":"parse","git":"clean",
   "left":{"checkout":"feature-x","path":"src/parser.rs","line":1,"change":"signature","before":"pub fn parse(a: u8) -> u8","after":"pub fn parse(a: u8, base: u8) -> u8","caller":null},
   "right":{"checkout":"feature-y","path":"src/jobs.rs","line":4,"change":"call","before":null,"after":"parse(9)","caller":"job"}}],
 "conflicts":1,"risks":0,"coverage":{"complete":true,"notes":[]}}
```

- `checkouts[].name` is unique and joins the rows to the checkouts. `worktree` is null for a revision that is not checked out. `changed_files` counts every file that differs from the merge base with the main checkout.
- `change` is `added`, `removed`, `signature`, `body` or `call`. In `stale_call` and `changed_callee`, `left` changed the definition.
- `before` and `after` hold the signature. For `body` they hold the first line that differs. For a removed definition, `line` is its line in the merge base, and `after` is the new signature when it only got another name.
- `git` is what Git does with the row's files when the two sides merge: `clean`, `conflict`, or null when Git could not tell.
- `conflicts` and `risks` count all rows. `rows` holds at most 200, with a note when there are more.
