# fox-db and GitNexus retrieval comparison

## Paired direct-call retrieval

On 40 compiler-oracle tasks across Git, ripgrep and fzf, fox-db recovered
257 of 258 expected functions and GitNexus recovered 180. fox-db had higher
pooled recall and precision. GitNexus had higher precision on ripgrep and
on the pooled one-hop tasks. On fzf, both tools recovered more than 97% of
the expected functions.

| Tasks | Count | fox-db recall | GitNexus recall | fox-db precision | GitNexus precision |
| --- | ---: | ---: | ---: | ---: | ---: |
| Git | 14 | 100.0% (82/82) | 72.0% (59/82) | 100.0% (82/82) | 86.8% (59/68) |
| ripgrep | 10 | 98.6% (68/69) | 24.6% (17/69) | 86.1% (68/79) | **94.4% (17/18)** |
| fzf | 16 | 100.0% (107/107) | 97.2% (104/107) | 95.5% (107/112) | 91.2% (104/114) |
| One hop | 24 | 99.2% (131/132) | 56.1% (74/132) | 92.3% (131/142) | **92.5% (74/80)** |
| Up to two hops | 16 | 100.0% (126/126) | 84.1% (106/126) | 96.2% (126/131) | 88.3% (106/120) |
| Pooled | 40 | 99.6% (257/258) | 69.8% (180/258) | 94.1% (257/273) | 90.0% (180/200) |

Precision is correct functions divided by returned functions. Recall is
correct functions divided by expected functions. Each row sums counts before
dividing. The repository rows and the hop rows are two views of the same 40
tasks.

For ripgrep's `LineBufferReader.fill`, GitNexus returned three callers and
all were correct. fox-db returned 20 correct callers out of 21 expected, plus
one false positive. On `CounterWriter.count`, fox-db marked all ten of its
false positives as guesses.

### Confidence and coverage

The tools attach different meanings to confidence. fox-db marks rows as
certain or guessed. GitNexus assigns edge scores and documents scores below
0.80 as fuzzy. The table describes the tradeoff within each tool. Comparing
precision at equal recall would require a shared operating point.

| Filter | Returned | Precision after filtering | Recall after filtering |
| --- | ---: | ---: | ---: |
| fox-db certain rows | 200 | 100.0% (200/200) | 77.5% (200/258) |
| GitNexus edges at or above 0.80 | 178 | 92.1% (164/178) | 63.6% (164/258) |

A function qualifies if at least one eligible path satisfies the filter on
every edge. The GitNexus slice was replayed from the saved edge scores.
[GitNexus tool definitions](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/gitnexus/src/mcp/tools.ts)

## Tasks outside the paired scores

One Git task asked where `remotes_remote_for_branch` is stored as a function
value. fox-db found the one expected function. The GitNexus graph schema has no
function-value store edge.

The large Rust probes asked for exact source positions. GitNexus's
`CALLS` and `IMPLEMENTS` edges identify caller symbols and implementing
types. A caller can contain several call sites, and a blanket implementation
may not have a concrete type node. The runner saves these candidate sets
without assigning exact-position scores to GitNexus. On its own, fox-db found
290 of 291 implementor positions (98.3% precision) and 7 of 133 call positions
(63.6% precision) across six probes of each kind. Eight Cargo dependency
tasks and four edit-and-compile tasks are outside the graph retrieval workload.
[GitNexus graph schema](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/gitnexus/src/core/lbug/schema.ts)

## Setup and scope

The run took place on 2026-12-01 UTC. Both tools indexed the same clean
checkout per repository. Compiler probes ran in separate checkouts at the
same revisions. No model was invoked.

| Repository | Tag | Commit |
| --- | --- | --- |
| Git | `v2.51.2` | `bb5c624209fcaebd60b9572b2cc8c61086e39b57` |
| ripgrep | `15.1.0` | `af60c2de9d85e7f3d81c78601669468cf02dabab` |
| fzf | `v0.67.0` | `2ab923f3ae04d5e915e5ff4a9cd3bd515bfd1ea5` |
| rust-analyzer | `2025-11-24` | `4a2b38f49f2c15f4302502027b6ac09914679a8f` |
| Tokio | `tokio-1.48.0` | `556820ff84030b37e74e11b86b7733f5795770ea` |

- **fox-db** used a release build of 0.2.6 at
  `281deb857dd21f1a3571f37f4bbce60bf61ac937`. Each repository got a fresh
  `FOXDB_HOME`. The runner used `fox index --quiet --no-global` and
  `FOXDB_NO_DAEMON=1`.
- **GitNexus** used npm version 1.6.12
  (`c4ecf398de637cf779ab2238e69958cfd5d601ce`) under Node.js 26.13.0 with a
  fresh `GITNEXUS_HOME` per repository. The recorded run used
  `analyze --index-only`, with embeddings disabled by default. LadybugDB's
  FTS extension was unavailable. The reproduction command explicitly opts
  out with the documented `--skip-fts` flag for graph-only work.
  [GitNexus CLI guide](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/README.md#configuration)

These results cover retrieval from preindexed graphs for known definitions on
these revisions. They do not measure symbol search, agent-assisted workflows,
general blast radius, or the quality of GitNexus's keyword or embedding
search.

### Compiler oracle and grading

The [small compiler oracle](../bench/oracle/README.md) changes function
signatures and collects compiler diagnostics for direct calls and
function-value uses. The task sampler used seed 1 and requested eight
targets per repository, with 3–40 direct caller functions for ordinary seeds.
Depth-2 eligibility follows the oracle's existing rules. Git used GCC 16.2.1
on Linux with `make git NO_GETTEXT=YesPlease NEEDS_LIBICONV=YesPlease`.
The accelerated Git probes rechecked translation units whose GCC dependency
lists included a changed file. All eight direct-target records and six two-hop
records matched a separate full compilation run. ripgrep used Rust 1.95.0
and a workspace check with all targets, enabling `RUSTC_BOOTSTRAP=1` for its
unstable benchmark targets. fzf used Go 1.27.3 for package builds and test
compilation.

Both arms resolve the target by source path, line and identifier. fox-db follows
`fox code --rel callers` by handle. GitNexus uses Cypher over `CALLS` so the
runner can apply the compiler's file scope to the result and to every
intermediate caller. GitNexus's native `impact` mode gives a depth-ranked
blast-radius view. Its file filters cannot express the oracle's set of
compiled files at each hop. Cypher retrieves both hops in one invocation in
the current runner. [GitNexus impact options](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/README.md#impact-analysis)

Both answers and the gold are deduplicated by relative path and bare enclosing
function name. The runner checks for collisions in the gold. Same-named
methods in one file can still conflate predictions. A missing or ambiguous
indexed target on an expressible task yields an empty prediction. A failed
query or incomplete run stops the report. The scope filter works at file
level, so inactive branches inside compiled files can produce false positives.

The [large Rust suite](evals-large-repos.md) grades compiler-confirmed
identifier positions. For fox-db, the runner uses caller lines and impl spans
to recover positions, counting ambiguous positions as unmatched.

### Timing protocol

The runner records fresh CLI process wall time. It includes startup, result
transfer, pages and both hops, with target lookup outside the timed interval.
Indexes are already built. Target resolution can warm filesystem caches, so
this protocol measures neither cold disk reads nor persistent MCP latency.
Paired timings include only tasks timed in both tools, with the same number
of samples per task. This page omits speed results from the recorded run
because one GitNexus lookup was split across two CLI launches on each two-hop
task and some repository runs overlapped with other work.

## Reproduce

Clone the revisions from the table into a clean `repos/` directory in scratch
space and make separate disposable clones for the compiler. Install the
released GitNexus package into scratch space and build fox-db from the measured
revision.

```sh
npm install --prefix "$scratch/gnx" gitnexus@1.6.12
cargo build --release --locked --bin fox
```

Generate small-oracle gold with the commands in
[`oracle.py`](../bench/oracle/oracle.py), using `-n 8 --seed 1 --depth 2`
and a scratch `--fox-home`. For each small repository, save `oracle.json`
and a `scope.json` object with a `files` array in
`bench/private/gitnexus/<repo>/gold/`. Extract the compiled file set from the
same disposable checkout and compiler environment. Set `lang` to `c`, `rust`
or `go`, `probe` to that checkout, and `gold` to its output directory.

```sh
PYTHONPATH=bench/oracle python3 - "$lang" "$probe" "$gold" <<'PY'
import json
from pathlib import Path
import sys

from oracle import C, Go, Rust

lang = sys.argv[1]
repo, gold = (Path(value).resolve() for value in sys.argv[2:])
backends = {"c": lambda: C(repo, gold / "compdb.jsonl", 6),
            "rust": lambda: Rust(repo, 6), "go": lambda: Go(repo, 4, gold)}
files, _ = backends[lang]().inactive()
(gold / "scope.json").write_text(json.dumps({"files": sorted(files)}))
PY
```

For the large repositories, generate the six probe answers per repository using
[`large_oracle.py`](../bench/large_oracle.py) and its pinned workspace config.
Put the individual task JSON files in the same per-repository layout. Keep
Tokio's generated Cargo lockfile with the gold. The measured run generated
combined `probes.json` artifacts directly from the pinned manifest's probes.
For a combined artifact without task digests, verify its manifest and compiler
configuration before reuse.

```sh
raw=bench/private/gitnexus
python3 bench/compare_gitnexus.py \
  --fox target/release/fox --gitnexus "$scratch/gnx/node_modules/.bin/gitnexus" \
  --repos "$scratch/repos" --gold "$raw" --out "$raw/run" \
  ripgrep fzf rust-analyzer tokio git
python3 bench/compare_gitnexus.py --report "$raw/run"
```

The report includes the one- and two-hop breakdown and large-probe candidates.
Run the report with `--report run-dir-1 run-dir-2` if the repositories were
measured in separate runs. The current runner defaults to 0.80 for GitNexus.
For older logs, use `score` for one edge and the lower of `score` and
`via_score` for two edges. Apply the file scope and exclude the seed from
the two-hop result. Keep the highest score per deduplicated function and
count a hit if the function is among saved predictions and absent from saved
extras.

The gitignored `bench/private/gitnexus/` directory holds command output,
task predictions, misses, timings and confidence slices.
