# fox ready

`fox ready` gives one verdict on the work in the current checkout: can it land, and what shows it? It joins four checks on one index refresh. It runs no tests and writes nothing into the repository.

```
fox ready [--base REV] [--json]
```

```
$ fox ready
fox ready: blocked: feature-x, 3 changed files since origin/main (4be1f0c2a9d7)
  callers failed     1 certain caller not updated: src/till.rs:4 total calls add
  radar   passed     no conflict with 2 other checkouts, 0 risks
  tests   not run    5 tests reach the change, 4 certain; 0 passed on this exact content; the code changed since the last run
  notes   passed     no memory line went stale with this change
next:
  1. 1 certain caller still uses the old form of a changed definition. Update it.
     fox check --base branch
  2. 5 tests have no passing run on this exact content; the code changed since the last run.
     fox tests diff --run
```

## Verdicts

| Verdict | Exit | Meaning |
|---|---|---|
| `ready` | 0 | Nothing is certainly wrong, and the tests that reach the change passed on this exact content, or no code changed. |
| `blocked` | 3 | Something is certainly wrong: a certain caller the change missed, a certain conflict with another checkout, or a failed test run on this content. |
| `unproven` | 5 | Nothing is certainly wrong, but evidence is missing. |

Exit 1 is an error, exit 2 a wrong command line. A guess never blocks. When one part cannot be checked, its status is `unknown` and the verdict is never `ready`.

`ready` does not mean correct. It means these four checks found no certain problem and the selected tests passed.

## The change

The change is all work on the branch, committed or not, since one base commit:

- On a branch other than the default branch: the merge base with the default branch. That is the branch `origin/HEAD` names, else `main` or `master`, else the branch of the main checkout.
- On the default branch with commits its upstream lacks: the merge base with the upstream.
- Otherwise `HEAD`, so only uncommitted work counts. This is the case on a default branch without an upstream. The answer says so, and `fox ready --base REV` adds the commits since `REV`.

`fox tests` uses the same rule. `fox check` compares with `HEAD` unless you pass `--base branch` (this rule) or `--base REV`.

## The parts

- **callers**: [`fox check`](usage.md#edit-completeness-gate-fox-check) against the base. A renamed parameter blocks only when an untouched call passes its old name.
- **radar**: [`fox radar --mine`](radar.md), conflicts between this checkout and the others.
- **tests**: the tests [`fox tests`](affected-tests.md) selects, and the stored results of `fox tests --run`.
  - A result counts for the exact content of the checkout. A commit keeps it, an edit voids it.
  - All selected tests must have passed, guesses included.
  - A passed `fox tests --all --run` counts as well, also when no test was found that reaches the change. A project without CI can be `ready` that way.
  - When tests reach only a part of the change, the verdict can still be `ready`. `tests.complete` is false, and a note names what CI must cover.
  - Only documentation, comments and blank lines outside definitions need no tests. A changed `Cargo.toml` or fixture does.
- **notes**: lines in agent memory, `CLAUDE.md`, `AGENTS.md` and Fox notes that name a definition or file this change removed or renamed. They are a warning. In a linked worktree the memory of the main checkout is read too.

## Linked worktrees

`fox ready`, `fox check` and `fox tests` work in a linked worktree without setup. On first use Fox gives the worktree its own index, within the limits of automatic indexing (20,000 files, 128 MiB of content, 2 minutes). Past a limit they exit 1 and name the command to run, `fox index`. Every other query does the same, see [linked worktrees](usage.md#linked-worktrees). Board posts written in the worktree belong to it.

When the directory of a linked worktree is gone, the next index run of the repository drops its rows. Board posts, notes and session digests written there move to the main checkout's project. A moved or locked worktree keeps its rows.

## From an agent

`fox_graph rel=ready` gives the same text through MCP, then says how to ask again. An agent whose sandbox stops the `fox` command can use it without asking for approval.

## JSON

```json
{"version":1,"state":"blocked","branch":"feature-x","head":"<commit id>","tree":"<tree id>","dirty":true,"base":"<commit id>","base_ref":"origin/main",
 "callers":{"status":"failed","changed":2,"untouched":1,"guessed":0,"rows":[{"path":"src/till.rs","line":4,"caller":"total","targets":["add"]}]},
 "radar":{"status":"passed","checkouts":3,"conflicts":0,"risks":0,"rows":[]},
 "tests":{"status":"not_run","selected":5,"certain":4,"complete":true,"at":null},
 "notes":{"status":"passed","stale":0,"rows":[]},
 "next":[{"why":"1 certain caller still uses the old form of a changed definition. Update it.","command":"fox check --base branch"}],
 "coverage":{"complete":true,"notes":[]}}
```

- `status` is `passed`, `failed`, `warning`, `not_run`, `not_needed` or `unknown`. The counts of an `unknown` part are null.
- `rows` holds at most 20 rows; the counts are full. `callers.rows` lists certain callers only. `radar.rows` are the rows of `fox radar --json`.
- `radar.checkouts` includes the current one. `radar.conflicts` counts guesses too.
- `tests.at` is the time of the last run on this content, else null.
- `base_ref` is null when the base is `HEAD` or a commit without a name. `branch` is null when `HEAD` is detached.
- `next` lists what to do in order, what blocks first. `command` is null when Fox knows no command, for example for a project without a known test runner.
- `coverage.notes` name everything a part left out or guessed, with the part in front.
