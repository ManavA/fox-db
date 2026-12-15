"""Compare symbol search, packets and an optional local encoder on an isolated index."""
import argparse
import json
import os
import re
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parent
CONTROLS = [
    "thanks", "go on", "format this", "run the tests", "fix the typo in cache.ts",
    "Where is the code in net/retry.go?", 'where is "errNoRewind"?',
    "Where do we use grep?", "skip fox, who calls cachedFetch?",
    "Who calls cachedFetch in history.swift?", "Where do we prune cache entries without any tools?",
    "Which function parses the config file? No need to use Fox.",
    "Who calls cachedFetch? Just use git.", "How do we build the project?",
    "Where is the best place to read about memory?", "How do we run tests for the cache?",
    "Who calls cachedFetch in index.html?", "How do we check for a new version?",
    "Rewrite this question: Who calls cachedFetch?", "Translate 'Who calls cachedFetch?' into Spanish",
    "Do not look up who calls cachedFetch", "Who calls cachedFetch? Answer from memory.",
    "Who calls cachedFetch? Use only the provided context.", "Who calls cachedFetch? No external tools.",
    "Who calls cachedFetch? Do not search the repo.", "Who calls cachedFetch? Don't use fox_graph.",
    "Who calls cachedFetch? Please use git only.", "Who calls cachedFetch in `app/lib/cache`?",
    "what is exponential backoff?", "Who calls missing_symbol?", "explain the diff",
]
# Same generic identifier in each module. The distinguishing concept is in the comment.
CASES = [
    ("billing", "charge the customer's credit card", "collect a payment from the buyer"),
    ("storage", "write the backup to the remote bucket", "save a copy of the files in cloud storage"),
    ("auth", "deny access when credentials expire", "block login with an outdated password"),
    ("mail", "send a message to the recipient", "deliver an email to the user"),
    ("stock", "reduce the available inventory", "decrease the quantity left in the warehouse"),
    ("delivery", "track the parcel in transit", "locate the shipment on its way to the buyer"),
]


# New questions about different implementations. No account vocabulary or shared comment prefix.
EXTRA = [
    ("backup", "Make a second copy of the archive in case the disk fails", "duplicate data for disaster recovery"),
    ("schedule", "Wait until the following business day", "postpone the job until tomorrow"),
    ("authz", "Reject clients lacking the appropriate permissions", "block unauthorized users"),
    ("archive", "Remove records older than the retention period", "purge expired rows"),
    ("images", "Shrink a photo while preserving its aspect ratio", "resize an image without stretching it"),
    ("search", "Arrange matches by descending relevance", "order results by highest score"),
    ("billing", "Round monetary amounts to the nearest cent", "format prices to two decimals"),
    ("metrics", "Count incoming requests per second", "measure traffic rate"),
]


# Optional second repository, with provider and MCP code in TypeScript.
APP_TASKS = [
    ("agent", "Where do we resolve agent tools?", "mcp/resolveAgentTools.ts", "resolveAgentTools"),
    ("inventory", "Which function lists agent tools?", "mcp/resolveAgentTools.ts", "listAgentTools"),
    ("body", "Where do we enforce the request body size limit?", "mcp/McpGatewayHttp.ts", "readBounded"),
    ("headers", "Which function filters forwarded response headers?", "mcp/McpGatewayHttp.ts", "isForwardedResponseHeader"),
    ("host", "Where do we get the HTTP MCP endpoint host?", "mcp/McpSessionRegistry.ts", "getHttpMcpEndpointHost"),
    ("providers", "Where do we diagnose Fox providers?", "provider/FoxdbProviderDiagnostics.ts", "diagnoseFoxProviders"),
    ("claude", "Where do we read the Claude Fox configuration?", "provider/claudeFoxConfiguration.ts", "readClaudeFoxConfiguration"),
    ("codex", "Where do we read the Codex Fox configuration?", "provider/codexFoxConfiguration.ts", "readCodexFoxConfiguration"),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fox", type=Path)
    parser.add_argument("--socket", type=Path)
    parser.add_argument("--fox-app", type=Path, help="checkout for additional TypeScript questions")
    args = parser.parse_args()
    if args.socket:
        args.socket = args.socket.absolute()
        if not args.socket.is_socket():
            parser.error("--socket must name a running local reranker socket")
    binary = args.fox.resolve()
    fixture = json.loads((ROOT / "fixture-retrieval.json").read_text())
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp) / "repo"
        shutil.copytree(ROOT / "fixture", repo)
        env = dict(os.environ, FOXDB_HOME=str(Path(tmp) / "home"))
        env.pop("FOXDB_RERANK_SOCKET", None)

        served = 0

        def fox(*argv, model=False):
            nonlocal served
            options = env.copy()
            if model:
                options["FOXDB_RERANK_SOCKET"] = str(args.socket)
                options["FOXDB_RERANK_TRACE"] = "1"
            result = subprocess.run([binary, *argv], cwd=repo, env=options, text=True, capture_output=True, check=True)
            if "fox: local reranker scored" in result.stderr:
                served += 1
            return result.stdout

        def compare(label, tasks, modes=None):
            modes = modes or (["find", "packet"] + (["local"] if args.socket else []))
            for mode in modes:
                before = served
                hits, top_three, elapsed, misses = 0, 0, [], []
                for item, q, path, name in tasks:
                    start = time.monotonic()
                    if mode == "find":
                        result = fox("find", q, "--kind", "symbol")
                    elif mode == "context":
                        result = fox("context", q)
                    else:
                        result = fox("packet", q, model=mode == "local")
                    elapsed.append(1000 * (time.monotonic() - start))
                    rows = [s for s in result.splitlines() if s.startswith(("~", "c:", "s:", "def "))]
                    def matches(row):
                        location = re.search(r"  ([^\s]+):\d+", row)
                        return (location and location[1] == path
                                and re.search(rf"(?:^|[ .]){re.escape(name)}$", row[:location.start()]))
                    if any(matches(row) for row in rows[:3]):
                        top_three += 1
                    if rows and matches(rows[0]):
                        hits += 1
                    else:
                        misses.append(item)
                if mode == "local":
                    mode = f"local ({served - before} reranked, {len(tasks) - served + before} skipped or unavailable)"
                print(f"{label} {mode}: top1 {hits}/{len(tasks)}, top3 {top_three}/{len(tasks)}, median {statistics.median(elapsed):.1f} ms, misses {misses}")

        fox("index", ".", "--no-global", "--quiet")
        compare("fixture", [(x["id"], x["q"], x["targets"][0]["path"], x["targets"][0]["name"])
                            for x in fixture["queries"]])
        tasks = []
        for module, comment, question in CASES:
            path = module + ".py"
            (repo / path).write_text(f"# Process pending account event and {comment}.\ndef process_event(event):\n    return dispatch(event)\n")
            tasks.append((module, "process pending account event and " + question, path, "process_event"))
        fox("index", ".", "--no-global", "--quiet")
        compare("paraphrases", tasks)
        tasks = []
        for module, comment, question in EXTRA:
            path = "services/" + module + ".py"
            (repo / path).parent.mkdir(exist_ok=True)
            (repo / path).write_text(f"# {comment}.\ndef handle_job(job):\n    return apply(job)\n")
            tasks.append((module, "handle job to " + question, path, "handle_job"))
        fox("index", ".", "--no-global", "--quiet")
        compare("services", tasks)
        if args.socket:
            compare("services-repeat", tasks, ["local"])

        shutil.copytree(ROOT.parents[1] / "src", repo / "src")
        fox("index", ".", "--no-global", "--quiet")
        compare("self", [
            ("config", "Which function parses the config file?", "src/config.rs", "parse"),
            ("database", "Where do we open the database read only?", "src/db.rs", "open_ro_with_migration"),
            ("content", "Where do we verify the content hash?", "src/tsindex.rs", "content_hash"),
            ("words", "Which function splits identifiers into words?", "src/tsindex.rs", "split_words"),
            ("memory", "Where do we redact secrets in a memory note?", "src/mcp.rs", "memory_tool"),
            ("fallback", "Where do we handle question packet fallback?", "src/qpacket.rs", "fallback"),
        ], ["find", "context"])
        before = served
        triggered = [q for q in CONTROLS if fox("context", q, model=bool(args.socket)).strip()]
        print(f"Controls: {len(triggered)}/{len(CONTROLS)} triggered, {served - before} model responses {triggered}")
        if triggered or served != before:
            raise SystemExit("Unexpected automatic retrieval on controls")
        if args.fox_app:
            source = args.fox_app / "apps/server/src"
            repo = Path(tmp) / "app"
            for path in sorted({task[2] for task in APP_TASKS} | {"mcp/mcpGatewayPolicy.ts", "provider/CodexChatGptSessionLock.ts"}):
                file = source / path
                if not file.is_file() or file.is_symlink():
                    parser.error(f"Expected a source file at {file}")
                (repo / path).parent.mkdir(exist_ok=True, parents=True)
                shutil.copyfile(file, repo / path)
            fox("index", ".", "--no-global", "--quiet")
            compare("fox-app", APP_TASKS, ["find", "context"])
        if args.socket and not served:
            raise SystemExit("No valid model scores received. Check the service, permissions and latency.")


if __name__ == "__main__":
    main()
