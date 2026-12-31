# What to look at first in a change

`fox review` splits a change into parts, puts the most telling ones first and says why. It reads the
local index and Git, calls no model and runs no project code. It says nothing about whether the
change is right.

```
fox review [--base REV] [--json]
```

The change is all work on the branch, committed or not, untracked files included. The base is the
[same as in `fox ready`](ready.md#the-change). Agents ask for the same with `fox_graph rel=review`.

```
fox review: 6 parts in 4 files since main (e81872ac1948)
  signature src/price.rs:10-14 total  not updated: src/till.rs:42 and 1 more; 7 tests, nearest tests/price.rs:8
    behaviour src/cart.rs:20-31 Cart.sum  3 tests, nearest tests/cart.rs:5
  behaviour src/tax.rs:4-19 rate  no test calls it; often fixed
not in this change: schema/price.sql changed with src/price.rs in 9 of 10 commits
same code as before or generated: 2 moved, 1 generated
```

## Parts

A part is one changed definition, or a run of changed lines outside every definition. An indented
part follows the one above it: it calls a definition whose signature or name changed, or it is a test
of the changed code.

| Kind | Meaning |
|---|---|
| `behaviour`, `signature`, `added`, `removed` | The code of a definition, or what its callers see, differs |
| `moved` | The same code in another place |
| `renamed` | The same code apart from a name: the definition itself, or code that only uses the new name |
| `format` | The same syntax tree and words; only layout differs |
| `docs`, `config`, `test`, `generated` | By file, and comments inside code count as `docs` |

`moved`, `renamed` and `format` always carry a `proof`: both versions were parsed and their trees
compared, or the files hold the same bytes. Anything that does not pass the comparison keeps its
plain kind. The comparison is about the text of the code. Moved code can meet other imports or
another scope, a renamed definition can be looked up by its old name in a string, and a caller that
still uses the old name stays in `untouchedCallers`. A comment that a tool obeys, such as
`@ts-ignore` or `# noqa`, counts as behaviour.

## Reasons

| Reason | When |
|---|---|
| `untouched-caller` | A call of a changed signature or removed name is not in the change |
| `no-test` | No chain of calls leads from a test to the code, in a language whose tests Fox recognizes. A test that starts the program can still cover it |
| `public-interface` | Other packages can use the definition, and its signature or name changed |
| `many-callers` | At least 10 definitions call the changed code |
| `often-fixed` | At least 4, and at least half, of the file's last 20 commits are fixes by their title |

The order is a rule of thumb made from these reasons and the kind. No measurement shows yet that it
finds defects sooner.

## Files that usually change together

Fox reads at most 3,000 commits of the last two years, for at most 4 seconds, and leaves out commits
with more than 25 files. When a file changed in at least 10 of them, and another file was part of at
least 90% of its last 20, the other one is named if it is missing now. `fox check` prints the
strongest pair as one line.

## JSON

`--json` prints one object: `version`, `base`, `head` (a commit, or `working tree`), `parts`,
`skipped` with a reason for each file Fox did not read, and `limits` with `truncated` (more than
1,500 parts) and `ms`. A part has:

- `id`: stays the same while the part's own text does, wherever other edits push it.
- `path`, `startLine`, `endLine`, `symbol`, `kind`, `proof`, and `from` for moved or renamed code.
  Lines of a removed part count in the base.
- `callerCount`, `untouchedCallers` as `{path, line, certain}`, at most 50.
- `tests` as `{path, line, name, distance, certain}`, the 20 nearest; `testCount` has all.
- `usuallyChangesWith` as `{path, together, of}`, `reasons`, and `follows` with the id of its cause.
