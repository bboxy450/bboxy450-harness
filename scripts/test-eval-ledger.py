# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""The eval ledger: one outcome per trial, one denominator, matched comparisons.
No model, no key, no network: python3 -I scripts/test-eval-ledger.py"""
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("eval_native", here / "eval-native.py")
ev = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ev)


def row(source="A", model="m", case=0, **kw):
    base = dict(source=source, model=model, case=case, ending="end", laws=True, gui=True, exit=0, pass_=False)
    base.update(kw)
    base["pass"] = base.pop("pass_")
    return base


# Each row ends in exactly one outcome, in this order of blame.
assert ev.outcome(row(ending="RateLimited", laws=False)) == "unavailable"
assert ev.outcome(row(ending="timeout")) == "unavailable"
assert ev.outcome(row(laws=False, pass_=True)) == "fault", "a broken law is ours even when graded right"
assert ev.outcome(row(gui=False)) == "fault"
assert ev.outcome(row(ending="BadRequest")) == "fault"
assert ev.outcome(row(pass_=True)) == "passed"
assert ev.outcome(row(pass_=True, exit=1)) == "failed", "a pass with a dirty exit is not a pass"
assert ev.outcome(row()) == "failed"
assert ev.outcome({}) == "fault", "a row missing its laws never counts as a pass"

# One denominator: the four rates sum to one; the metric ignores unserved trials.
rows = [row(pass_=True), row(pass_=True), row(), row(laws=False), row(ending="Transient")]
s = ev.score(rows)
assert (s["passed"], s["failed"], s["fault"], s["unavailable"], s["trials"]) == (2, 1, 1, 1, 5), s
assert abs(sum(s["rates"].values()) - 1) < 1e-9, s
assert s["metric"] == 0.5, s
assert ev.score([])["metric"] == 0.0
assert ev.score([row(ending="Auth")])["metric"] == 0.0, "nothing served scores zero, not a division error"

# Matched comparison: only cases both sources ran and a provider served.
rows = [
    row("A", case=0), row("A", case=0, pass_=True),
    row("B", case=0, pass_=True), row("B", case=0, pass_=True),
    row("A", case=1, pass_=True), row("B", case=1),                     # regressed
    row("A", case=2, pass_=True),                                       # B never ran it
    row("B", case=3, pass_=True),                                       # A never ran it
    row("A", case=4, pass_=True), row("B", case=4, ending="RateLimited"),  # B unserved
]
c = ev.compare(rows, "A", "B")
assert c["matched"] == 2, c
assert (c["before"]["trials"], c["after"]["trials"]) == (3, 3), c
assert c["before"]["metric"] == round(2 / 3, 4) and c["after"]["metric"] == round(2 / 3, 4), c
assert c["delta"] == 0 and c["claim"], c
assert {(x["case"], x["before"], x["after"]) for x in c["changes"]} == {(0, 0.5, 1.0), (1, 1.0, 0.0)}, c
# One trial a side is never a claim.
assert not ev.compare([row("A", pass_=True), row("B")], "A", "B")["claim"]

# The CLI reads a ledger and ends with the metric line a locked scorer reads.
with tempfile.TemporaryDirectory() as tmp:
    path = Path(tmp) / "native-eval.jsonl"
    path.write_text("".join(json.dumps(r) + "\n" for r in rows))
    run = lambda *args: subprocess.run([sys.executable, "-I", str(here / "eval-native.py"), *args],
                                       capture_output=True, text=True, env={"PATH": "/usr/bin:/bin"})
    out = run("score", str(path), "B")
    assert out.returncode == 0, out.stderr
    assert json.loads(out.stdout.splitlines()[-1])["trials"] == 5, out.stdout
    out = run("compare", str(path), "A", "B")
    assert json.loads(out.stdout.splitlines()[-1])["matched"] == 2, out.stdout
    assert run("compare", str(path), "A").returncode != 0
print("eval ledger: 4 outcomes, one denominator, matched comparison OK")

full = row(lane="full", pass_=True, mcp_complete=True)
del full["gui"]
assert ev.outcome(full) == "passed"
assert ev.outcome(dict(full, mcp_complete=False)) == "fault"
assert ev.outcome(dict(full, mcp_warnings=["mcp bboxy: tool limit 128"])) == "fault"

from unittest.mock import patch
for endings in [["ModelUnsupported","end"], ["ModelUnsupported"] * 3, ["BadRequest"]]:
    rows = [row(ending=e, pass_=e=="end", requests=1, utc="fixture") for e in endings]
    with patch.object(ev, "run", side_effect=rows) as run, patch.object(ev.time, "sleep"):
        args = (None,None,"anthropic","m",None,None,7,False,None,None)
        final = ev.run_trial(*args)
        assert run.call_count == len(rows) and all(c.args == args for c in run.call_args_list)
        if endings[-1]=="end":
            pair=ev.compare([row("B", pass_=True),final],"A","B")
            assert pair["before"]["trials"]==pair["after"]["trials"]==1 and pair["delta"]==0
        assert final["requests"] == len(rows)
        assert len(final.get("interruptions", [])) == len(rows)-1
        assert ev.outcome(final) == {"end":"passed","ModelUnsupported":"unavailable","BadRequest":"fault"}[endings[-1]]
