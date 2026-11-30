"""Run with python3 -B to derive runtime edges for the fixture's call sites."""

from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parent / "pycert"
sys.path.insert(0, str(ROOT))

import app
import decoy
import origin
import reassigned
import star

edges = set()


def trace(frame, event, arg):
    if event != "call":
        return
    caller = frame.f_back
    if caller.f_code.co_filename == __file__:
        return
    source = Path(caller.f_code.co_filename)
    target = Path(frame.f_code.co_filename)
    assert source.parent == target.parent == ROOT
    edges.add(f"{source.name}:{caller.f_lineno} {target.name}:{frame.f_code.co_firstlineno}")


sys.setprofile(trace)
origin.run_local()
app.run_imported()
app.shadow(decoy.replacement)
reassigned.run_reassigned()
star.run_star()
decoy.run_decorated()
sys.setprofile(None)
print(*sorted(edges), sep="\n")
