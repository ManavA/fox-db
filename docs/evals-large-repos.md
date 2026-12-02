# Large Rust repository evaluations

The suite compares Claude Code on pinned snapshots of rust-analyzer (2025-11-24) and Tokio (1.48.0). It exercises 24 tasks across multi-hop crate impact, trait resolution, signature-change call sites, and behavior-preserving refactors. Two tasks use four fresh conversations apiece to measure whether an investigation survives a handoff.

## Subjects and correctness

The task manifest fixes full source revisions, feature sets, the Linux target scope, and each task's output contract.

| Tasks | Scoring oracle |
| --- | --- |
| 8 crate impact | Cargo metadata resolves active dependencies on Linux. Traverse reverse normal edges between workspace packages to a fixed point. Apply reporting exclusions after traversal. |
| 6 trait resolution | Add task-specific deprecation annotations to the exact traits in a disposable checkout and run Cargo check. Collect rustc references where the deprecated trait appears in an explicit implementation header. Count a macro template's source location once when it produces implementations in the checked targets. |
| 6 signature-change inventories | Use the same rustc probe on the defining function or method. Keep the identifier positions of compiled invocations, including calls in tests and examples. Deprecation lets compilation continue across crate boundaries and distinguishes same-name APIs by definition. |
| 4 refactors | Compare the Rust diff to a reference identifier rename, including its documentation references, and require unchanged file modes. Run the workspace Cargo check and the task's targeted Cargo test. Verify that the reference passes and that the original tree fails. |

Set answers are JSON arrays. The grader requires exact membership for a pass and records precision, recall and F1 for partially correct sets. It rejects duplicate and malformed entries. Staged set tasks also require the pinned tree and its lockfile to remain unchanged. Write handoff notes in the provided handoff directory. Gold verification also exercises a missing entry and an extra entry for every set task. Paths and positions are relative to the pinned source tree and columns are one-based byte offsets.

Rustc probes cover the selected Linux feature and target matrix. That scope excludes doctest-only references, disabled cfg branches, and downstream crates outside the workspace. The oracle uses a compiler-resolved span and inspects the surrounding source to classify it. The impact score measures potential exposure through the Cargo graph. Specific breakage is covered by the call-site and edit tasks.

## Arms and measurement

Each repeat pairs the three arms on every task. The seed controls the random task order and arm order within a task. The arms share the model, stage prompts, budget, source, Cargo lockfile and scoring rules.

| Arm | Configuration |
| --- | --- |
| `none` | Claude Code shell and file tools with an empty MCP configuration. |
| `fox` | The same tools plus fox-db MCP and a prebuilt per-cell scratch index. |
| `fox+fox-dev` | The fox arm plus the explicitly loaded fox-dev plugin. |

The runner reuses scheduling, scratch-store setup, MCP configuration, command construction and Claude usage parsing from [bench/ab.py](../bench/ab.py). A cell has an independent checkout and scratch store. Staged tasks reuse those within the cell and start fresh Claude conversations. Every arm can pass notes through a separate handoff directory, while the two fox arms can also use their available memory tools. The paired comparison measures the workflow as a whole, including a model's choice of handoff mechanism.

The runner supplies the checkout and handoff directory as the agent's work scope and keeps gold out of its inputs. Shell tools still have host filesystem access. Treat the benchmark as a cooperative eval and use a separate filesystem sandbox for adversarial runs.

Results record strict pass, precision, recall, F1, input and output tokens, cache reads and writes, Claude-reported cost and turns, per-stage elapsed time, setup time and total wall time. Use per-task paired differences and stratify by task kind, repository and staged status. Keep failed attempts in totals and report infrastructure failures separately from completed low scores. Keep the same Claude model version, fox binary, plugin revision, machine, toolchain and lockfiles across a comparison. The first run is descriptive. Repeated paired runs are needed to estimate variance.

## Reproduce the dry run

Run from the fox-db repository root on x86-64 Linux with Python 3.11+, Git and a stable Rust toolchain.

```sh
mkdir -p bench/private/repos
git clone --depth 1 --branch 2025-11-24 https://github.com/rust-lang/rust-analyzer.git bench/private/repos/rust-analyzer
git clone --depth 1 --branch tokio-1.48.0 https://github.com/tokio-rs/tokio.git bench/private/repos/tokio
(cd bench/private/repos/rust-analyzer && cargo +stable fetch --locked)
(cd bench/private/repos/tokio && cargo +stable fetch)
python3 bench/large_oracle.py
python3 bench/large_repos.py --fox target/release/fox --fox-dev path/to/fox-dev
```

Tokio omits its lockfile from Git. The oracle saves the resolved lockfile with the private gold, and the runner copies it into every Tokio cell. Keep that copy when reproducing a measured run. Cargo checks and tests run offline and locked once dependencies are cached. The rust-analyzer project-model test excludes its real-sysroot smoke test, which needs Rust source installed in the toolchain. The oracle leaves source checkouts unchanged.

The dry run validates prerequisites and prints the schedule and cost estimate without starting Claude. One repeat schedules 72 cells and 90 stage calls. The default budget estimate is **$22.50** at $0.25 per call. That figure is the sum of configured caps and actual usage may vary. Paid execution requires explicit `--run`, Claude Code and an API key.

Sources, gold answers, patches, tool logs and result rows live under the ignored `bench/private/` directory. Only the suite definition, harness, tests and this method are tracked.
