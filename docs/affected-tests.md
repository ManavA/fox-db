# Tests that reach a change

`fox tests` lists the tests that reach a change. `fox tests --run` runs only those, under a CPU and
memory cap that covers the build too. Both read the local index and Git. Neither calls a model.

```
fox tests [diff | SYMBOL...] [--base REV] [--json [--depends]]
fox tests [diff | SYMBOL... | --all] --run [--jobs N] [--memory SIZE] [--timeout SECS] [--max N] [--certain | --wide] [--json]
```

- `diff` is the default: all work on the branch, committed or not, untracked files included. The base
  is the [same as in `fox ready`](ready.md#the-change); `--base REV` replaces it. On a default branch
  without an upstream it is `HEAD`, and the answer says so.
- `SYMBOL` is a name, `Type.name` or a handle from `fox find`. A name with several definitions gives
  guesses only.
- `--all` takes the project's full test commands instead of a selection.
- `--run` runs project code. Nothing else starts it, and hooks never do.

It refreshes the index of changed files first. A linked worktree gets its own index on first use.
Fox runs at low CPU priority and indexes with at most 4 threads.

## What it selects

Fox starts at each changed definition and follows the indexed calls in reverse until it finds tests.
The answer has two lists, `certain` and `possible`, each with the nearest test first and the calls
that lead from it to the change: `calls total > add`. Among tests at one distance, the one whose file
is named after the changed file comes first.

A test file that changed in at least a quarter of the last 20 commits of a changed file, and at least
three times, comes right after the certain tests that call the change directly, because it often covers what no call shows, such as a test that
starts the program. When no call leads to it, its tests are `possible` and the reason reads
`its file changed with src/cli.rs in 9 of 20 commits`.

Often the selection cannot stand for the suite: a configuration file or code outside every definition
changed, a name was removed, no test reaches the change, or Fox cannot follow some calls. The answer
then has two steps:

```
run 38 of 204 test files to be sure (fox tests --run --wide); unsure: no test was found that reaches net
```

The selected tests come first. The [test files to be sure](#the-test-files-to-be-sure) hold every test
file that can run the change. Only when Fox cannot set that limit does it say `run all:` and why. Fox
never claims that a list is complete unless `coverage.complete` says so.

| Language | Tests it recognizes |
|---|---|
| Rust | `#[test]`, any `#[...::test]` such as `#[tokio::test]`, `#[rstest]`, `#[test_case]` |
| Go | `func TestX(t *testing.T)` in `_test.go` files |
| Python | `test*` functions, and methods of `Test*` or `TestCase` classes, in `test_*.py` and `*_test.py` |
| JavaScript, TypeScript | `it` and `test`, with modifiers such as `.only` and `.each`, inside their `describe` titles |
| Swift | `test*` methods of `XCTestCase` classes, `@Test` functions |
| Java, Kotlin | methods marked `@Test`, `@ParameterizedTest` and the like |

A changed test selects itself. A change to the imports or setup of a test file selects that file's
tests as guesses.

A pytest fixture leads to the tests that take it as a parameter, as possible ones. When a line outside
every definition changes in a JavaScript, TypeScript or Python file, or no call leads from it to a
test, the tests of the files that import it are possible.

A test is `certain` when every call from it to the change is proven for the files as they are now.
Otherwise it is `guessed`, printed under `possible`. These always make a guess: a function passed as a
value, a call through a trait, interface or base class, a call matched by name, and a call in a
nested callback of a JavaScript test. Fox follows a method matched only by a one-word name, such as
`create`, to a test that calls it, and no further. A note counts the calls it left out.

In Rust these make a guess too, because another item can stand in the place of the change or the
runner may not build the test: a function, module or import under a `cfg` other than
`#[cfg(test)]`, a name that a pattern or a second import binds again, a call among the arguments of
a macro that Fox does not know to evaluate them, and a test file that no Cargo target compiles.

`certain` means that a chain of calls exists. It does not mean that the test runs the changed line.

## The test files to be sure

`--wide` lists these files also when Fox has no doubt about the selection, and `--run --wide` runs them.
A test file is among them when one of these holds:

- It loads a changed file, itself or through other files, and a chain of names leads from it to the
  changed definition. A name counts only in a file that imports it, or gets it from a file that hands it
  on. Strings count as names too.
- It loads code that runs the change when it is loaded, such as a call outside every function. This
  includes code that loading hands to a registry: a Python decorator other than a known wrapper, a
  function written inside a call to a function of the project, and a class whose base keeps a list of its classes.
- It loads modules by a computed name. In JavaScript and TypeScript such a name reaches the files of
  its package, in Python any file. `import(`./parts/${name}.ts`)` reaches only `./parts`.
- It reads a changed file by its name, or lists a directory that the file is in.
- It starts a program of the project, or drives one through a browser. A directory with its own
  lockfile is a project of its own.
- It is selected.

Imports of types only do not count. This follows JavaScript, TypeScript, Python, Go and Rust; Swift, Java
and Kotlin count as one unit for each build. When a changed Python file seems to be loaded by no test,
Fox says `run all:`, because a loader that it does not know may load it. The same holds when every test
file can run the change, which is usual for a single Rust crate and for projects that load everything
through plugins.

This is a careful limit, not a proof. It cannot see a program that another service starts, a name
that the code puts together from parts, or a library that keeps a function written inside a call to it.

## What no test covers

Every change that selects no test is listed with a reason:

| Reason | Meaning |
|---|---|
| `not_code` | A changed file without definitions, such as `Cargo.toml` or a fixture. Any test may depend on it. Documentation is left out. |
| `top_level` | A change outside every definition: an import, a Rust `const`, module code. |
| `removed` | A removed definition or file. |
| `no_test` | No test was found that reaches this definition. |
| `unresolved` | The index does not hold it, or the walk stopped at its cap. |

Changed comments and blank lines outside definitions are ignored.

## What it cannot see

- Tests that start the program as a separate process, or reach it over a network. `fox check` names the
  test files that start a process.
- Reflection, dynamic imports, registration by name, and code that macros generate.
- Rust doc tests, benchmarks and tests of other macros such as `#[quickcheck]`, Go examples, fuzz
  targets and testify suites, and Python setup methods. When the change reaches one of these by a
  call, or a doc test names a definition it reaches, a note says so and the list is not complete.
- Kotlin functions outside a class that a test in another file calls.
- Tests in other languages. A note names the language.
- Ignored files, such as a local `.env`.

`coverage.complete` is true only when nothing is uncovered, no note applies and the caller list of
every definition on the way is proven complete. Fox tries that proof for at most 40 definitions.
When the list is not complete, the answer still shows the full test commands. Fox does not start
them unless you pass `--all`.

A selection visits at most 100,000 callers and parses at most 64 MB of source to recognize tests. A
note says when it stopped.

## How it runs them

Fox groups the tests into few commands, one for each runner, package and test target, because the
build is the main cost. Certain tests run first. Cargo needs `cargo metadata` to find the targets;
listing Rust tests runs that command, which builds nothing.

- Rust: `cargo test`, with the module path of each test.
- Go: `go test -run`.
- Python: `pytest`, through `uv run` or `poetry run` when the project locks with them.
- JavaScript, TypeScript: Vitest or Jest through the package manager from the lockfile.
  A `package.json` test script starting with `node --test` uses Node directly when it is
  on PATH. With Vite+ it is `vp test`. A settings file that the test script names is kept.
  Fox runs the selected files with a name pattern when it can name the tests.
  Fox lists tests for other runners and has no command for them.
- Swift: `swift test --filter`, for packages. Xcode projects have no command.
- Java, Kotlin: `./gradlew :module:test --tests`, or `testDebugUnitTest` for Android. Tests that need a
  device have no command.

Fox passes names as separate arguments, never through a shell. It leaves out a test whose path or
name starts with `-` and says so.

After a failing command, the others run only when they look sure to fit in the time limit.

### Limits

| Limit | Default | Change it with |
|---|---|---|
| CPU and parallel jobs | a quarter of the cores, from 1 to 4 | `--jobs N` |
| Memory, without swap | 8 GB | `--memory 4G` |
| Time for the whole run, build included | 600 seconds | `--timeout 1200` |
| Number of tests | all selected | `--max N`, `--certain`, `--wide` for more |

On Linux with a systemd user session, each command runs in its own scope with these limits, at low
CPU and disk priority. Elsewhere Fox sets the job limits and the low priority, and a note says that
memory is not capped. `run.limits.enforced_by` is `systemd` or `nice`.

One run is active at a time for each Fox home. A second one waits, for at most its own time limit.
On a timeout or an interrupt Fox stops the process group of the running command, and its scope where
systemd made one. It stops no other process.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | The tests that ran passed, or the command only listed tests |
| 1 | Error |
| 2 | Wrong command line |
| 4 | A test or the build failed |
| 5 | Nothing ran |
| 6 | The time limit ended the run; a note names `--timeout` |

Code 0 does not mean that every selected test ran: a runner skips ignored tests and exits 0. A note
says when fewer tests ran than were selected.

## Evidence

A run that passed or failed is stored in `~/.foxdb/test-runs/<project id>.json` with the Git tree id
of the working tree. It counts for that exact tree: a commit keeps it, an edit voids it. Runs on the
same tree add up. A failure stays until the test that failed passes, and a failed `--all` run until an
`--all` run passes. Fox does not store a run
that timed out, ran nothing or changed files; a note says when files changed. [`fox ready`](ready.md) reads this evidence.

Fox keeps the last 4 KB of each command's output, with secrets and home paths removed.

## JSON

`--json` prints one object. `commands` holds what a run would start, without the worker flags;
`run.results[].argv` holds what it did start.

```json
{"version":1,"target":"diff","base":"<commit id>",
 "tests":[{"name":"adds_two","path":"tests/sum.rs","line":8,"runner":"cargo","certainty":"certain","reaches":["sum"]}],
 "uncovered":[{"path":"Cargo.toml","name":null,"reason":"not_code"}],
 "commands":[{"runner":"cargo","cwd":".","argv":["cargo","test","--test","sum","--","--exact","adds_two"],"tests":1}],
 "full_suite":[{"runner":"cargo","cwd":".","argv":["cargo","test"]}],
 "run":{"status":"passed","seconds":3.2,"at":"2026-01-01T10:00:00Z","tree":"<tree id>",
  "limits":{"jobs":4,"memory_bytes":8589934592,"timeout_seconds":600,"enforced_by":"systemd"},
  "results":[{"argv":["cargo","test","-j","4","--test","sum","--","--test-threads=4","--exact","adds_two"],
   "exit_code":0,"seconds":3.1,"tests":1,"output_tail":"..."}]},
 "coverage":{"complete":false,"notes":[]},"stale":false,"full_run":{"needed":false,"why":[]},"wider":null}
```

- `name` is the test's name in its file: `tests::adds`, `TestSum::test_two`, `group > title`.
- Each test also has `distance`, the number of calls to the change (0: it changed itself, null: only
  history ties them), and `via`, those calls as `{name, path, line}`. `history` is
  `{path, together, of}` where the file usually changes with a changed one.
- `full_run` is `{needed, why}`: whether the whole suite should run, and the reasons.
- `wider` is `{why, files, of, commands, without_command}`: the test files to be sure, out of how many,
  and how to run them. It is null when the selection raises no doubt or the whole suite should run.
  `without_command` counts files that no known runner takes, such as Playwright tests.
- `--depends` adds `depends`: `files`, and for each test file `{path, on, complete, why}` where `on`
  holds indexes into `files`. When one of those files changes, an old result of that test file is
  stale. `complete` is false when the test reads files, starts a program or imports a computed name;
  then treat every change as one that can matter. Rust lists the whole package, Swift and Gradle the
  whole build.
- `runner` is null for a JavaScript test without a supported runner. `run` is null without `--run`.
- `run.status` is `passed`, `failed`, `timed_out` or `nothing_to_run`.
- `memory_bytes` is null when nothing enforces it. `exit_code` is null when a signal or the time limit
  ended the command. `results[].tests` counts the tests the runner reports as passed or failed, and
  is null when its output does not say.
