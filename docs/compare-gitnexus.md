# foxdb and GitNexus retrieval comparison

## Paired caller and impact results

On 40 tasks across Git, ripgrep, and fzf, foxdb recovered 257 of 258 oracle
items and GitNexus recovered 180. foxdb led on pooled precision and recall.
GitNexus had higher precision on ripgrep, where it returned 18 items to
foxdb's 79.

| Repo | Tool | Tasks | Recall | Precision | High-confidence precision | p50 ms | p95 ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Git | foxdb | 14 | 100.0% (82/82) | 100.0% (82/82) | 100.0% (82/82) | 389.2 | 2,039.3 |
| Git | GitNexus | 14 | 72.0% (59/82) | 86.8% (59/68) | — | 5,497.7 | 37,248.5 |
| ripgrep | foxdb | 10 | 98.6% (68/69) | 86.1% (68/79) | 100.0% (14/14) | 46.8 | 1,085.0 |
| ripgrep | GitNexus | 10 | 24.6% (17/69) | 94.4% (17/18) | — | 1,900.5 | 18,412.9 |
| fzf | foxdb | 16 | 100.0% (107/107) | 95.5% (107/112) | 100.0% (104/104) | 193.8 | 719.8 |
| fzf | GitNexus | 16 | 97.2% (104/107) | 91.2% (104/114) | — | 2,084.1 | 3,700.3 |
| Pooled | foxdb | 40 | 99.6% (257/258) | 94.1% (257/273) | 100.0% (200/200) | 202.3 | 1,304.8 |
| Pooled | GitNexus | 40 | 69.8% (180/258) | 90.0% (180/200) | — | 1,999.4 | 17,101.6 |

GitNexus emitted zero paired rows at the 0.90 cutoff. Rescoring its recorded
edges at 0.80, the documented boundary for fuzzy edges, gave 92.1% precision
(164/178). The 0.80 slice covered 164 of the 258 oracle items.

The 24 one-hop tasks accounted for 132 gold items. foxdb found 131 and
GitNexus found 74. Their one-hop CLI p50/p95 were 131.5/387 ms and
1,566/18,560 ms, respectively. On the 16 two-hop tasks, foxdb found 126 of
126 items and GitNexus found 106. Their two-hop p50/p95 were 381/1,551 ms and
4,527/15,768 ms.

For ripgrep's `LineBufferReader.fill`, GitNexus returned three callers and
all three were correct. foxdb found 20 of the 21 oracle callers and added
one extra. foxdb's ten false positives on `CounterWriter.count` were all
marked as guesses. On fzf, the tools reached similar recall, with foxdb
recovering three additional items and emitting fewer false positives.

The small oracle also generated a function-value store task for Git's
`remotes_remote_for_branch`. foxdb found the single oracle item and marked
it certain. GitNexus lacks the function-value reference relation.

## Index cost

| Repository | foxdb index s | GitNexus index s | foxdb MiB | GitNexus MiB |
| --- | ---: | ---: | ---: | ---: |
| Git | 9.8 | 185.3 | 56.8 | 292.1 |
| ripgrep | 2.6 | 178.6 | 7.7 | 49.8 |
| fzf | 0.9 | 76.3 | 4.7 | 48.5 |
| rust-analyzer | 9.4 | 547.5 | 65.5 | 292.4 |
| Tokio | 1.8 | 57.8 | 19.3 | 95.0 |

foxdb built a smaller index in less time on all five repositories under the
measured configurations. GitNexus's full graph analysis also builds community
and process structures and retains parser caches. The sizes include those
structures when present.

## Large Rust tasks

foxdb found 290 of 291 compiler-confirmed implementor positions
(99.7% recall, 98.3% precision). Exact call sites were substantially harder.
It recovered 7 of 133 (5.3% recall, 63.6% precision). Its certain rows were
correct on both slices (11/11 implementor positions and 5/5 call positions).

GitNexus candidate counts are deduplicated caller symbols or implementing
types. A candidate can correspond to multiple compiler positions, and a
blanket implementation need not have a concrete type node. These counts are
descriptive. Both indexes lacked the anchored `spawn_blocking` declaration
inside Tokio's configuration macro, and both returned zero callers for
rust-analyzer's `SemanticsImpl.resolve_path`.

| Repo | Exact-position task | Gold sites | foxdb recall | foxdb precision | foxdb certain precision | GitNexus candidate rows |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| rust-analyzer | `ra-calls-bridge` | 26 | 3.8% (1/26) | 100.0% (1/1) | 100.0% (1/1) | 8 |
| rust-analyzer | `ra-calls-parse-or-expand` | 13 | 30.8% (4/13) | 50.0% (4/8) | 100.0% (3/3) | 3 |
| rust-analyzer | `ra-calls-resolve-path` | 43 | 0.0% (0/43) | — | — | 0 |
| rust-analyzer | `ra-impl-ast-node` | 187 | 100.0% (187/187) | 100.0% (187/187) | 100.0% (1/1) | 185 |
| rust-analyzer | `ra-impl-has-module` | 22 | 95.5% (21/22) | 100.0% (21/21) | — | 12 |
| rust-analyzer | `ra-impl-has-source` | 1 | 100.0% (1/1) | 100.0% (1/1) | 100.0% (1/1) | 0 |
| tokio | `tokio-calls-read-buf-advance` | 18 | 11.1% (2/18) | 100.0% (2/2) | 100.0% (1/1) | 15 |
| tokio | `tokio-calls-spawn-blocking` | 24 | 0.0% (0/24) | — | — | 0 |
| tokio | `tokio-calls-timeout-at` | 9 | 0.0% (0/9) | — | — | 0 |
| tokio | `tokio-impl-async-read` | 55 | 100.0% (55/55) | 93.2% (55/59) | 100.0% (5/5) | 38 |
| tokio | `tokio-impl-async-seek` | 14 | 100.0% (14/14) | 93.3% (14/15) | 100.0% (4/4) | 6 |
| tokio | `tokio-impl-decoder` | 12 | 100.0% (12/12) | 100.0% (12/12) | — | 12 |

Raw CLI graph latency for these probes is shown separately. foxdb ran five
queries per resolvable target. GitNexus ran one graph query per resolvable
target to capture its coarser output. The GitNexus p95 here is the largest
observed sample on each repository.

| Repo | foxdb samples | foxdb p50/p95 ms | GitNexus samples | GitNexus p50/p95 ms |
| --- | ---: | ---: | ---: | ---: |
| rust-analyzer | 30 | 64.8 / 78.5 | 6 | 1,204.5 / 1,232.8 |
| Tokio | 25 | 24.2 / 44.7 | 5 | 1,033.6 / 1,234.1 |

## Setup

Both arms queried local indexes directly. No model was invoked. Each repository had
one clean checkout for indexing and a separate checkout for compiler probes. The
tools saw the same source revision. The table lists the upstream tags and full
revisions.

| Repository | Tag | Commit |
| --- | --- | --- |
| Git | `v2.51.2` | `bb5c624209fcaebd60b9572b2cc8c61086e39b57` |
| ripgrep | `15.1.0` | `af60c2de9d85e7f3d81c78601669468cf02dabab` |
| fzf | `v0.67.0` | `2ab923f3ae04d5e915e5ff4a9cd3bd515bfd1ea5` |
| rust-analyzer | `2025-11-24` | `4a2b38f49f2c15f4302502027b6ac09914679a8f` |
| Tokio | `tokio-1.48.0` | `556820ff84030b37e74e11b86b7733f5795770ea` |

- **foxdb** used a release build of 0.2.6 at
  `281deb857dd21f1a3571f37f4bbce60bf61ac937`. Each repository got a fresh
  `FOXDB_HOME`. The CLI ran with `FOXDB_NO_DAEMON=1` and indexed with
  `fox index --quiet --no-global`.
- **GitNexus** used the npm distribution of 1.6.12 at
  `c4ecf398de637cf779ab2238e69958cfd5d601ce`, under Node.js 26.13.0. The
  graph-only workload used the README's `analyze --index-only`, with default
  indexing settings and embeddings disabled by default. Each repository had a
  fresh `GITNEXUS_HOME`. The optional LadybugDB FTS extension was unavailable
  locally. The graph commands ran without it. [GitNexus quick start](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/README.md#quick-start)

The host was x86-64 Linux on an Intel Core i9-14900KF with 32 visible logical
CPUs. Checkouts and measured indexes were on tmpfs. Indexing and queries were
sequential within each repository. The Git run overlapped the other runs, and
compiler builds and other host activity shared the machine. These are one-host
wall-clock observations.

## Scoring

The [small compiler oracle](../bench/oracle/README.md) changes function
signatures and collects compiler errors for direct calls, function-value uses,
and up to two hops of direct callers. The task sampler used seed 1 and requested
eight targets per repository, with 3–40 direct caller functions for ordinary
seeds. Depth-2 eligibility follows the oracle's existing rules. Git used GCC
16.2.1 on Linux with `make git NO_GETTEXT=YesPlease NEEDS_LIBICONV=YesPlease`.
Its accelerated compiler probes rechecked translation units whose GCC
dependency lists included a changed file. All eight direct-target records
and six two-hop records matched a separate full compilation run. ripgrep used
Rust 1.95.0 and the workspace check with all targets, enabling
`RUSTC_BOOTSTRAP=1` for its unstable benchmark targets. fzf used Go 1.27.3 and
its normal package builds and test compilation.

For each small task, both arms resolved the supplied definition by source path,
line and identifier before timing. One-hop callers come from `fox code --rel
callers` and GitNexus's `CALLS` edges via its Cypher CLI. For two hops foxdb
follows the first-hop callers by handle, and GitNexus queries a second
`CALLS` edge. The small oracle scopes impact to direct calls, so these queries
use that relation at both hops. Each answer is deduplicated by relative path and
bare enclosing function name. The runner checks that this projection preserves
the gold set's cardinality. It filters both answers to files compiled by the
oracle, including the intermediate file for a two-hop answer. Inactive branches
inside those files remain eligible to produce false positives because GitNexus
provides the caller declaration location. The projection can conflate
same-named methods in one file. A missing or ambiguous indexed target
returns an empty prediction and counts toward recall.

The [large Rust suite](evals-large-repos.md) uses rustc diagnostics to grade
individual identifier positions and Cargo metadata to grade active crate
dependencies. The runner retrieves the same six call targets and six trait
targets in both tools. foxdb supplies a line for each caller and an impl-block
span for each implementor. The runner locates the identifier within that line
or header and counts ambiguous locations as unmatched. GitNexus supplies caller
symbols and implementing type declarations, so its output is retained for
inspection and excluded from exact-position scores. The eight crate-impact
tasks require Cargo's active, normal workspace dependency graph, including
features and transitive reachability. Neither tool's symbol graph expresses
that contract. Four edit tasks require source mutations and compiler validation.

The store grade uses foxdb's non-call references after excluding the target
declaration and the oracle's `other` references. [GitNexus graph schema](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/gitnexus/src/core/lbug/schema.ts)

Precision is hits divided by returned items. Recall is hits divided by gold
items. Counts are summed over tasks before division. The high-confidence slice
uses foxdb's non-guess rows and GitNexus scores of at least 0.90. A two-hop
answer is high-confidence if one path qualifies on both edges. GitNexus scores
are resolver annotations. For example, its local call resolver can assign 0.85
to a correct edge. A high-confidence precision with zero rows is undefined.
[GitNexus MCP tools](https://github.com/abhigyanpatwari/GitNexus/blob/c4ecf398de637cf779ab2238e69958cfd5d601ce/gitnexus/src/mcp/tools.ts)

Query latency includes fresh CLI startup, result transfer, all pages and both
hops where applicable. Target lookup takes place before timing. Each resolved
paired task has five samples per tool. p50 is the median and p95 uses nearest
rank over the pooled samples. Index time is one fresh index build per tool and
repository. Disk size measures allocated bytes for each private index and its
registry, excluding the input checkout and installed binary or packages.

## Reproduce

Clone the revisions from the table into a clean `repos/` directory in scratch
space and make separate disposable clones for the compiler. Install the
released GitNexus package into scratch space and build foxdb from the measured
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

The report includes the one- and two-hop breakdown, large-probe candidates
and timings. To reproduce the 0.80 slice from recorded Cypher output, use
`score` for a single edge and the smaller of `score` and `via_score` for two
edges. Apply the benchmark's file scope and two-hop seed exclusion, then keep
the highest confidence per deduplicated item. An item counts as a hit if it
appears in the saved predictions and is absent from the saved extras. A fresh
run can set `--gitnexus-confidence 0.80` instead.

Command output, task predictions, misses, timings and confidence slices are
saved under `bench/private/gitnexus/`, which is gitignored.
