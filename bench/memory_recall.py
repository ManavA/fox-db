#!/usr/bin/env python3
"""Recall over made-up notes and sessions: does a question bring back the note that answers it?

usage: memory_recall.py --fox PATH --work DIR [--records FILE --questions FILE] [--out FILE] [--config TOML]

Without files it uses the built-in set: a marina's booking system, 60 questions written before any
search ran. Notes are saved through `fox mcp` as an agent, sessions through `fox ingest sessions`.
Everything lives in DIR with its own HOME and FOXDB_HOME.
"""
import argparse, json, os, random, re, shutil, sqlite3, statistics, subprocess, time

D, F, H, X = "decision", "fact", "how-to", "failed"
ANSWERS = [  # id, kind, text, reason, question class, question
    ("e1", D, "Berth contracts are signed with DocuSeal", "the old signing service had no Dutch forms", "exact", "What do we sign berth contracts with?"),
    ("e2", F, "The tide feed answers HTTP 418 when the station id has a leading zero", None, "exact", "tide feed 418 station id"),
    ("e3", H, "Run just reset-moorings before the crane tests, otherwise SlotTakenError appears", None, "exact", "SlotTakenError in the crane tests"),
    ("e4", D, "Fuel pump readings are polled every 15 seconds over Modbus", "the pump firmware has no push mode", "exact", "How often are fuel pump readings polled?"),
    ("e5", F, "Customer references start with MRN- and end with a check letter", None, "exact", "What do customer references start with?"),
    ("e6", X, "Moving the berth map to WebGPU failed on the harbour office tablets", None, "exact", "berth map WebGPU"),
    ("e7", F, "The invoice job is called quay-close and runs at 01:15", None, "exact", "When does quay-close run?"),
    ("e8", D, "Boat documents above 40 MB are refused at the form", "the scanner upload filled the disk", "exact", "boat documents above 40 MB"),
    ("e9", H, "To renew the pontoon gateway certificate run bin/gw-renew and wait for the green lamp", None, "exact", "How do I renew the pontoon gateway certificate?"),
    ("e10", F, "crane_queue_depth is 12 on the west quay", None, "exact", "crane_queue_depth"),
    ("e11", D, "Exchange rates come from the central bank feed", "the paid feed had gaps on Sundays", "exact", "Where do exchange rates come from?"),
    ("e12", H, "Pass --skip-winter to the planner to leave out boats in dry storage", None, "exact", "--skip-winter planner"),
    ("r1", D, "Guests may cancel a berth free of charge until noon of the day before", "the harbour master needs the afternoon to refill it", "reworded", "What is the deadline for backing out of a reservation without paying?"),
    ("r2", F, "Text messages to skippers are sent at most twice per day", None, "reworded", "How many SMS may a captain get daily?"),
    ("r3", D, "Old camera footage is erased after four weeks", "the insurer never asked for older recordings", "reworded", "How long do we retain surveillance videos?"),
    ("r4", X, "Caching the weather tiles on the phone filled its storage and crashed the app", None, "reworded", "Why can't we store forecast maps on mobile devices?"),
    ("r5", D, "Dimensions of a boat are kept in centimetres as whole numbers", "metres with decimals gave berths that were too short", "reworded", "In which unit is vessel length saved?"),
    ("r6", F, "The gate at the car park opens by number plate", None, "reworded", "How do vehicles get past the barrier?"),
    ("r7", H, "When the pump display freezes, pull its fuse for ten seconds", None, "reworded", "The fuel screen is stuck, how do I reboot it?"),
    ("r8", D, "Heavy lifting is planned only between two tides", "the slipway is under water otherwise", "reworded", "When can the crane hoist big ships?"),
    ("r9", F, "Only the harbour master and her deputy can waive a late fee", None, "reworded", "Who has permission to drop a penalty for overdue payment?"),
    ("r10", X, "Sorting the waiting list by boat length made small boats wait for years", None, "reworded", "Which queue ordering turned out to be unfair?"),
    ("r11", D, "Every screen works without a mouse", "the office staff wear gloves in winter", "reworded", "Do pages need to support keyboard navigation?"),
    ("r12", F, "The payment provider repeats its callback until it gets a 200", None, "reworded", "Can the same billing webhook arrive more than once?"),
    ("r13", D, "The public website is generated as static files", "it must stay up when the booking server is down", "reworded", "How is the homepage hosted so it survives a backend outage?"),
    ("r14", H, "Talk to Bram before touching the electricity meters", None, "reworded", "Who should I contact about power metering changes?"),
    ("r15", F, "New colleagues get read access only for their first two weeks", None, "reworded", "What rights does a fresh employee have at the start?"),
    ("r16", D, "Names of guests are removed from the statistics", "the board publishes the yearly report", "reworded", "Do we anonymise visitor data in analytics?"),
    ("s1", D, "Rejected card payments are retried after two days", "salaries arrive late in the month", "stem", "When do we retry a rejected payment by card?"),
    ("s2", F, "Subscriptions renewing in January get a reminder letter", None, "stem", "Is there a reminder for a subscription that renews?"),
    ("s3", X, "Compressed backups restored too slowly on the spare server", None, "stem", "restoring a compressed backup on the spare server"),
    ("s4", H, "Clean the sensors on the breakwater after each storm", None, "stem", "cleaning a breakwater sensor"),
    ("s5", D, "Translations are stored beside the templates", "translators work in the repository", "stem", "Where do we store a translation?"),
    ("s6", F, "Anchoring in the swimming zone triggers an alarm on the radar", None, "stem", "What happens when a boat anchors where people swim?"),
    ("l1", F, "Der Schlüssel für das Bootshaus liegt beim Hafenmeister", None, "language", "Where is the key to the boathouse?"),
    ("l2", D, "Drones are banned above the harbour", "a rotor hit a mast", "language", "Sind Drohnen über dem Hafen erlaubt?"),
]
REPLACED = [  # id, kind, old, reason, new, reason, linked by supersedes, question
    ("o1", D, "Chat with guests runs on Mattermost", "it was free", "Chat with guests runs on Zulip", "threads keep requests apart", True, "Which chat do we use with guests?"),
    ("o2", D, "Berth prices are rounded to whole euros", "easier to pay in cash", "Berth prices are rounded to ten cents", "cash was abolished", True, "How are berth prices rounded?"),
    ("o3", D, "The mobile app is built with Flutter", "one code base", "The mobile app is built with Kotlin and Swift", "the map plugin was abandoned", True, "What is the mobile app built with?"),
    ("o4", D, "Backups go to the server in the lighthouse", "it was the only second site", "Backups go to the bunker at the town hall", "the lighthouse flooded", True, "Where do backups go?"),
    ("o5", D, "Harbour announcements are read by a speech service", "saves staff", "Harbour announcements are recorded by the staff", "nobody understood the synthetic voice", False, "Who reads harbour announcements?"),
    ("o6", F, "The tide table is refreshed every 6 hours", None, "The tide table is refreshed every 2 hours", None, False, "How often is the tide table refreshed?"),
    ("o7", F, "The slipway fee is 35 euro", None, "The slipway fee is 48 euro", None, False, "How much is the slipway fee?"),
    ("o8", D, "Logs are collected with Fluentd", "known by operations", "Logs are collected with Vector", "Fluentd lost lines during restarts", False, "What collects our logs?"),
]
CONFLICTS = [  # id, kind, one, other, question
    ("c1", F, "Dogs are allowed on the guest pontoon", "Dogs are not allowed on the guest pontoon", "Are dogs allowed on the guest pontoon?"),
    ("c2", F, "The shower code changes every Monday", "The shower code never changes", "When does the shower code change?"),
    ("c3", H, "Reboot the lock controller after a firmware update", "The lock controller must not be rebooted after a firmware update", "Do I reboot the lock controller after a firmware update?"),
    ("c4", F, "Winter storage ends on 31 March", "Winter storage ends on 15 April", "When does winter storage end?"),
]
UNANSWERED = [
    "Which message broker connects the services?", "What is the name of our lawyer?", "How do we deploy to the Azure region in Norway?",
    "Who won the regatta last summer?", "What is the maximum size of the memory cache for thumbnails?", "Do we support logging in with a passkey?",
    "Which font does the annual report use?", "What did the auditors say about our insurance?",
]
SESSIONS = [  # id, prompt, answer, question
    ("x1", "The report of quayside revenue is wrong for June, please look", "The June revenue was counted twice because the closing job ran again after the power cut. I made the job skip a closed month.", "Why was the June revenue counted twice?"),
    ("x2", "Try to make the berth planner faster", "The planner now takes 0.4 seconds for 900 boats. We decided to keep the greedy method instead of the solver.", "How fast is the berth planner for 900 boats?"),
    ("x3", "Can we print the crane schedule on A3?", "Printing on A3 failed since the driver only offers A4. We decided to split the crane schedule into two pages.", "crane schedule printed on A3"),
    ("x4", "Users say the harbour map is empty in Safari", "The map was empty because Safari blocks the tile host. Tiles are served from our own domain from now on.", "Why was the harbour map empty in Safari?"),
]
NEAR = [  # notes close to a question, but not its answer
    (F, "Berths on the east quay have water and electricity"), (F, "The harbour office answers the phone from 8 to 18"), (F, "Guests can pay at the machine beside the crane"),
    (F, "Skippers sign the visitor book on arrival"), (H, "To add a boat, open the owner's page and choose New boat"), (F, "The weather mast stands on the breakwater"),
    (F, "The slipway is closed on public holidays"), (D, "Error pages show the phone number of the office"), (F, "The west quay has room for 48 boats"),
    (H, "Restart the display server when the lobby screen is black"), (F, "The deputy harbour master works on Fridays"), (F, "Late arrivals moor at the guest pontoon"),
    (F, "Invoices are mailed as PDF"), (D, "Photos of boats are shown at 640 pixels"), (F, "The booking server has 64 GB of memory"),
    (F, "The crane driver starts at seven"), (F, "Contracts are filed by berth number"), (D, "Phone numbers are stored in international format"),
    (F, "The car park has 120 places"), (F, "The library for charts is loaded on demand"),
]


def filler(n, rnd):
    parts = ["mooring editor", "visitor register", "price table", "meter import", "crane roster", "gate log", "owner search", "key cabinet", "storm alert", "launch page"]
    things = ["column order", "date picker", "row colours", "export button", "input checks", "page size", "sort arrow", "empty state", "help text", "keyboard focus"]
    shapes = [(F, "The {p} uses the shared {t}", None), (F, "{w} looks after the {t} of the {p}", None), (D, "The {t} of the {p} stays as it is", "nobody complained in {n} months"),
              (X, "Changing the {t} in the {p} confused {n} testers", None), (H, "To see the {t} of the {p}, open /preview/{n}", None), (F, "The {p} was rewritten in sprint {n}", None)]
    out, seen = [], set()
    while len(out) < n:
        kind, text, reason = rnd.choice(shapes)
        v = dict(p=rnd.choice(parts), t=rnd.choice(things), n=rnd.randint(3, 98), w=rnd.choice(["Joke", "Pieter", "Aylin", "Sanne"]))
        text = text.format(**v)
        if text not in seen:
            seen.add(text)
            out.append((kind, text, reason and reason.format(**v)))
    return out


def built_in():
    rnd = random.Random(60)
    note = lambda i, k, t, r=None, **more: dict(id=i, kind=k, text=t, reason=r, project="marina", **more)
    first = [note(i, k, t, r) for i, k, t, r, _, _ in ANSWERS] + [note(f"n{i}", k, t, "agreed in the weekly meeting" if k == D else None) for i, (k, t) in enumerate(NEAR)]
    later, questions = [], [dict(id="q" + i, cls=c, q=q, gold=[i], old=[]) for i, _, _, _, c, q in ANSWERS]
    for i, k, old, why, new, reason, linked, q in REPLACED:
        first.append(note(i, k, old, why))
        later.append(note(i + "n", k, new, reason, replaces=i if linked else None))
        questions.append(dict(id="q" + i, cls="replaced" if linked else "outdated", q=q, gold=[i + "n"], old=[i]))
    for i, k, one, other, q in CONFLICTS:
        first.append(note(i, k, one))
        later.append(note(i + "b", k, other))
        questions.append(dict(id="q" + i, cls="contradiction", q=q, gold=[i, i + "b"], old=[]))
    questions += [dict(id=f"qn{i}", cls="no_answer", q=q, gold=[], old=[]) for i, q in enumerate(UNANSWERED)]
    fill = [note(f"f{i}", k, t, r) for i, (k, t, r) in enumerate(filler(180, rnd))]
    first += fill[:120]
    rnd.shuffle(first)
    later += fill[120:]
    rnd.shuffle(later)
    sessions = [dict(id=i, kind="session", project="marina", turns=[[p, a]]) for i, p, a, _ in SESSIONS]
    sessions += [dict(id=f"xf{i}", kind="session", project="marina", turns=[[f"Please check this: {t}?", f"Done. {t}."]]) for i, (_, t, _) in enumerate(filler(36, rnd))]
    questions += [dict(id="q" + i, cls="session", q=q, gold=[i], old=[]) for i, _, _, q in SESSIONS]
    return first + later + sessions, questions


class Mcp:
    def __init__(self, fox, env, cwd):
        self.p = subprocess.Popen([fox, "mcp"], cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1)
        self.i = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "1"}})

    def rpc(self, method, params):
        self.i += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.i, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        while True:
            reply = json.loads(self.p.stdout.readline())
            if reply.get("id") == self.i:
                return reply

    def memory(self, **args):
        content = self.rpc("tools/call", {"name": "fox_memory", "arguments": args})["result"]["content"]
        return content[0]["text"] if content else ""

    def close(self):
        self.p.stdin.close()
        self.p.wait()


def load(fox, work, records, config):
    shutil.rmtree(work, ignore_errors=True)
    projects = sorted({r["project"] for r in records})
    for d in ["home", "store", "claude/p", "codex", *projects]:
        os.makedirs(f"{work}/{d}")
    env = {"HOME": f"{work}/home", "FOXDB_HOME": f"{work}/store", "PATH": "/usr/bin:/bin", "FOX_SKIP_XCODE": "1", "FOXDB_NO_DAEMON": "1", "LANG": "C.UTF-8",
           "FOXDB_CLAUDE_PROJECTS": f"{work}/claude", "FOXDB_CODEX_SESSIONS": f"{work}/codex", "GIT_CONFIG_GLOBAL": "/dev/null"}
    env |= {k: v for k, v in os.environ.items() if k.startswith("FOXDB_VECTORS")}
    if config:
        open(f"{work}/store/config.toml", "w").write(config)
    run = lambda cwd, *a: subprocess.run([fox, *a], cwd=cwd, env=env, check=True, capture_output=True, text=True).stdout
    for p in projects:
        open(f"{work}/{p}/main.py", "w").write(f"def {p}_main():\n    return 1\n")
        subprocess.run("git init -q && git add . && git -c user.name=t -c user.email=t@example.com commit -qm x", shell=True, cwd=f"{work}/{p}", env=env, check=True)
        run(f"{work}/{p}", "index", "--quiet", "--no-global")
    servers = {p: Mcp(fox, env, f"{work}/{p}") for p in projects}
    handles = {}
    for n, r in enumerate(records):
        if r["kind"] == "session":
            with open(f"{work}/claude/p/{r['id']}.jsonl", "w") as f:
                for i, (prompt, answer) in enumerate(r["turns"]):
                    base = dict(sessionId=r["id"], cwd=f"{work}/{r['project']}", timestamp=f"2026-12-01T10:{n % 60:02d}:{i:02d}Z")
                    f.write(json.dumps({**base, "type": "user", "message": {"role": "user", "content": prompt}}) + "\n")
                    f.write(json.dumps({**base, "type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": answer}]}}) + "\n")
            continue
        args = {"op": "note", "text": r["text"], "kind": r["kind"]}
        if r.get("reason"):
            args["reason"] = r["reason"]
        if handles.get(r.get("replaces")):
            args["supersedes"] = handles[r["replaces"]]
        reply = servers[r["project"]].memory(**args)
        if "unknown durable memory handle" in reply:
            print(f"lost before it was replaced: {args.pop('supersedes')}")
            reply = servers[r["project"]].memory(**args)
        saved = re.search(r"g:[0-9a-f]+", reply)
        if not saved:
            raise SystemExit(f"not saved: {r['text']}\n{reply}")
        handles[r["id"]] = saved.group()
    for s in servers.values():
        s.close()
    run(f"{work}/{projects[0]}", "ingest", "sessions")
    if "FOXDB_VECTORS" in env:
        for p in projects:
            run(f"{work}/{p}", "vectors", "build")
    return env, handles


def table(rows):
    out = {}
    for cls in [*dict.fromkeys(r["cls"] for r in rows), "ALL"]:
        v = [r for r in rows if r["cls"] == cls or cls == "ALL" and r["cls"] != "no_answer"]
        top = lambda k: sum(bool(r["rank"] and r["rank"] <= k) for r in v)
        out[cls] = dict(n=len(v), first=top(1), top5=top(5), top10=top(10))
        if any(r["replaced"] for r in v):
            out[cls]["old_first"] = sum(bool(r["old"] and (not r["rank"] or r["old"] < r["rank"])) for r in v)
        if cls == "no_answer":
            out[cls] = dict(n=len(v), with_rows=sum(r["rows"] > 0 for r in v), rows=sum(r["rows"] for r in v))
    out["tokens"] = dict(median=statistics.median(r["tokens"] for r in rows), mean=round(statistics.mean(r["tokens"] for r in rows)))
    out["ms"] = dict(median=statistics.median(r["ms"] for r in rows), max=max(r["ms"] for r in rows))
    return out


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--fox", required=True)
    a.add_argument("--work", required=True)
    a.add_argument("--records")
    a.add_argument("--questions")
    a.add_argument("--out")
    a.add_argument("--config", default="")
    a = a.parse_args()
    records, questions = (json.load(open(a.records)), json.load(open(a.questions))) if a.records else built_in()
    env, handles = load(a.fox, a.work, records, a.config)
    names = {v: k for k, v in handles.items()}
    db = sqlite3.connect(f"file:{a.work}/store/fox.db?mode=ro", uri=True)
    names |= {f"x:{i:x}": os.path.basename(p).split(".")[0] for i, p in db.execute("SELECT id, path FROM node WHERE kind = 'session'")}
    project = {r["id"]: r["project"] for r in records}
    home = max(set(project.values()), key=list(project.values()).count)
    servers = {p: Mcp(a.fox, env, f"{a.work}/{p}") for p in set(project.values())}
    rows = []
    for q in questions:
        server = servers[project[q["gold"][0]] if q["gold"] else home]
        t = time.perf_counter()
        text = server.memory(op="recall", q=q["q"], budget=2000)
        ms = round((time.perf_counter() - t) * 1000, 1)
        found = [names.get(m[1], m[1]) for m in re.finditer(r"^~?([a-z]:[0-9a-f]+)\b", text, re.M)]
        place = lambda ids: min((found.index(i) + 1 for i in ids if i in found), default=None)
        rows.append(dict(id=q["id"], cls=q["cls"], q=q["q"], rank=place(q["gold"]), old=place(q["old"]), replaced=bool(q["old"]), rows=len(found), tokens=(len(text) + 3) // 4, ms=ms, found=found[:10]))
    for s in servers.values():
        s.close()
    if a.out:
        json.dump(rows, open(a.out, "w"), indent=0, ensure_ascii=False)
    for k, v in table(rows).items():
        print(k, json.dumps(v))


if __name__ == "__main__":
    main()
