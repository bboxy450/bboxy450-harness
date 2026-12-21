# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""One signed source, synthetic trials only. Never forward the caller environment."""
import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import urllib.request


# Inspired by LEDGER (OpenWiki's evaluation), https://github.com/langchain-ai/openwiki
# (MIT); no code copied. Every trial ends in exactly one outcome, all rates share one
# denominator, and a score is recomputed from the whole ledger, never a running delta.
UNAVAILABLE = ("ModelUnsupported", "RateLimited", "Transient", "timeout", "Auth")
OUTCOMES = ("passed", "failed", "fault", "unavailable")


def outcome(row):
    """The one outcome of a ledger row.

    unavailable: the provider did not serve the trial; says nothing about the harness.
    fault: the harness broke a protocol law, the GUI disagreed with replay, or we sent
    a request the provider refused; our bug whatever the model did.
    passed: graded correct with a clean exit. failed: everything else the model did.
    """
    if row.get("mcp_warnings") or row.get("mcp_complete") is False:
        return "fault"
    if row.get("ending") in UNAVAILABLE:
        return "unavailable"
    # The full lane has no GUI replay comparison; its faults are laws and refused requests.
    gui = row.get("gui") or row.get("lane") == "full"
    if not row.get("laws") or not gui or row.get("ending") == "BadRequest":
        return "fault"
    if row.get("pass") and row.get("exit", 0) == 0:
        return "passed"
    return "failed"


def score(rows):
    """Four counts over one denominator, their rates, and the metric a locked loop.run
    scorer reads: the pass rate over trials a provider actually served."""
    counts = {name: 0 for name in OUTCOMES}
    for row in rows:
        counts[outcome(row)] += 1
    total = sum(counts.values())
    served = total - counts["unavailable"]
    return dict(metric=round(counts["passed"] / served, 4) if served else 0.0,
                trials=total, **counts,
                rates={name: round(n / total, 4) if total else 0.0 for name, n in counts.items()})


def key(row):
    return (row.get("model"), row.get("case"), bool(row.get("research")))


def compare(rows, before, after):
    """Matched cases only: a (model, case) pair counts when both sources ran it and a
    provider served it in both. One trial per side is never a claim."""
    sides = {}
    for row in rows:
        if row.get("source") in (before, after) and outcome(row) != "unavailable":
            sides.setdefault(key(row), {}).setdefault(row["source"], []).append(row)
    matched = {k: v for k, v in sides.items() if before in v and after in v}
    pick = lambda source: [r for v in matched.values() for r in v[source]]
    first, second = score(pick(before)), score(pick(after))
    changes = []
    for k, v in sorted(matched.items(), key=lambda item: str(item[0])):
        was, now = score(v[before])["metric"], score(v[after])["metric"]
        if was != now:
            changes.append(dict(model=k[0], case=k[1], research=k[2], before=was, after=now))
    claim = min(first["trials"], second["trials"]) >= 2
    return dict(metric=second["metric"], delta=round(second["metric"] - first["metric"], 4),
                matched=len(matched), claim=claim, before=first, after=second, changes=changes)


def ledger(path):
    with open(path) as lines:
        return [json.loads(line) for line in lines if line.strip()]


def api(path, key=None):
    request = urllib.request.Request("https://openrouter.ai/api/v1/" + path)
    if key:
        request.add_unredirected_header("Authorization", "Bearer " + key)
    with urllib.request.urlopen(request, timeout=15) as response:
        return json.load(response)["data"]


def free(model):
    price = model["pricing"]
    return ((model["id"].endswith(":free") or model["id"] == "openrouter/free")
            and "tools" in model["supported_parameters"]
            and all(float(price[k]) == 0 for k in ("prompt", "completion"))
            and all(float(v) == 0 for v in price.values() if v is not None))


FULL = os.environ.get("EVAL_LANE") == "full"


def build(target):
    """The confined lane is the lib test; EVAL_LANE=full is tests/eval_full.rs, the stack a
    seat runs: python_execute, a 140-tool MCP catalogue behind tool_search, compaction."""
    lane = (["--features", "embedded,test-fixtures", "--test", "eval_full"] if FULL
            else ["--no-default-features", "--lib"])
    output = subprocess.check_output([
        "cargo", "test", "--offline", "--locked", "--jobs", "2", *lane,
        "--target-dir", target, "--no-run", "--message-format=json"])
    binaries = [item["executable"] for item in map(json.loads, output.splitlines())
                if item.get("executable") and (not FULL or item["target"]["name"] == "eval_full")]
    binary, = binaries
    return binary


def run(binary, target, provider, model, credential, key, n, research, game=None, jev=None):
    env = dict(HOME=str(target), PATH="/usr/bin:/bin", EVAL_PROVIDER=provider,
               EVAL_MODEL=model, EVAL_TRIAL=str(n), EVAL_RESEARCH=str(int(research)),
               EVAL_HARD=os.environ.get("EVAL_HARD", "0"))
    if game:
        env["EVAL_GAME_DIR"] = str(game)
    env[credential] = key
    if jev:
        # EVAL_TURN_CHECK=1: the Jev turn check, its key and nothing else.
        env["BBOXY450_HARNESS_DECISION_MODEL"] = json.dumps({
            "url": "https://api.typesafe.ai/v1/systemone", "model": "jev-1.14.0",
            "api_key_env": "TYPESAFE_API_KEY"})
        env["TYPESAFE_API_KEY"] = jev
    if FULL:
        # python_execute needs this user's interpreter and runtime; never a seat's identity.
        env.update(HOME=os.environ["HOME"], PATH=os.environ["PATH"],
                   EVAL_MCP_CATALOG=str(Path(os.environ["EVAL_MCP_CATALOG"]).resolve(strict=True)))
    result = subprocess.run([binary, "eval_full_live" if FULL else "frontends::eval::live",
                             "--exact", "--ignored", "--nocapture"], env=env,
                            capture_output=True, text=True,
                            timeout=900 if FULL else 755 if game else 165)
    rows = [json.loads(line[5:]) for line in result.stdout.splitlines()
            if line.startswith("EVAL ")]
    if len(rows) != 1:
        raise RuntimeError(f"{model}: missing or duplicate eval row (exit {result.returncode})")
    row, = rows
    row.update(provider=provider, exit=result.returncode, turn_check=bool(jev),
               utc=datetime.datetime.now(datetime.timezone.utc).isoformat())
    return row


def run_trial(binary, target, provider, model, credential, key, n, research, game, jev):
    # Never replay a game into a live output directory or exceed the free quota.
    attempts = []
    for attempt in range(3):
        row = run(binary, target, provider, model, credential, key, n, research, game, jev)
        if (row["ending"] != "ModelUnsupported" or outcome(row) != "unavailable"
                or game or attempt == 2):
            break
        if provider == "openrouter" and api("key", key)["free_model_daily_requests"]["remaining"] < (10 if os.environ.get("EVAL_HARD") == "1" else 7 if research else 4):
            break
        attempts.append({k: row[k] for k in ("ending", "requests", "exit", "utc")})
        time.sleep(max(2 ** attempt, 3.2 * row["requests"] if provider == "openrouter" else 0))
    if attempts:
        row["interruptions"] = attempts
        row["requests"] += sum(a["requests"] for a in attempts)
    return row


def main():
    provider = os.environ.get("EVAL_PROVIDER", "openrouter")
    if provider not in ("anthropic", "openrouter"):
        sys.exit("Unknown provider")
    paid = provider == "anthropic"
    credential = "ANTHROPIC_API_KEY" if paid else "OPENROUTER_API_KEY"
    if FULL and paid and os.environ.get("EVAL_ANTHROPIC_PROFILE"):
        credential = "EVAL_ANTHROPIC_PROFILE"
    key = os.environ.pop(credential, None)
    if not key:
        sys.exit(f"{provider} eval requires {credential}")
    if FULL and not os.environ.get("EVAL_MCP_CATALOG"):
        sys.exit("Full live eval requires EVAL_MCP_CATALOG (export the seat schemas first)")
    os.environ.pop("ANTHROPIC_API_KEY", None)
    os.environ.pop("OPENROUTER_API_KEY", None)
    jev = os.environ.pop("TYPESAFE_API_KEY") if os.environ.get("EVAL_TURN_CHECK") == "1" else None
    os.environ.pop("TYPESAFE_API_KEY", None)
    target = Path(sys.argv[1]).resolve()
    target.mkdir(parents=True, exist_ok=True)
    with (target / "eval-native.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if subprocess.check_output(["git", "status", "--porcelain"]):
            sys.exit("Commit the evaluated source first")
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        subprocess.run(["git", "verify-commit", head], check=True)
        selected = os.environ.get("EVAL_MODELS", "").split()
        game = None
        if "EVAL_GAME_DIR" in os.environ:
            if (len(selected) != 1 or os.environ.get("EVAL_TRIALS", "1") != "1"
                    or os.environ.get("EVAL_RESEARCH") == "1"):
                sys.exit("Game generation requires one explicit model, one trial and no research mode")
            source = Path(os.environ["EVAL_GAME_DIR"]).resolve(strict=True)
            game = source / "run"
            if game.exists():
                sys.exit("Game run exists. Preserve it and use a fresh directory")
        if paid:
            if not selected or not all(name.startswith("claude-") for name in selected):
                sys.exit("Explicit Claude model IDs required")
            models = selected
        else:
            available = {m["id"] for m in api("models") if free(m)}
            if not set(selected) <= available:
                sys.exit("Requested route is unavailable or has nonzero prices")
            models = selected or sorted(available, key=lambda name: (
                "glm" not in name, name.startswith("~"), "nemotron-3.5-super" not in name, name))
        binary = build(target)
        failures = completed = 0
        trials = int(os.environ.get("EVAL_TRIALS", "1" if game else "4"))
        research = os.environ.get("EVAL_RESEARCH") == "1"
        sweep = FULL or os.environ.get("EVAL_SWEEP") == "1"
        with (target / "native-eval.jsonl").open("a") as ledger:
            for model in models:
                for n in range(trials):
                    if not paid and api("key", key)["free_model_daily_requests"]["remaining"] < (8 if game else 10 if os.environ.get("EVAL_HARD") == "1" else 7 if research else 4):
                        return 75
                    if game:
                        inputs = {name: (source / name).read_bytes()
                                  for name in ("PROMPT.txt", "SPEC.txt")}
                        game.mkdir(mode=0o700)
                        for name, data in inputs.items():
                            (game / name).write_bytes(data)
                    started = time.monotonic()
                    row = run_trial(binary, target, provider, model, credential, key, n, research, game, jev)
                    row["source"] = head
                    if game:
                        row["hashes"] = {name: hashlib.sha256(data).hexdigest()
                                         for name, data in inputs.items()}
                        with (game / "receipt.json").open("x") as receipt:
                            json.dump(row, receipt, indent=2)
                    print(json.dumps(row), file=ledger, flush=True)
                    print(json.dumps(row), flush=True)
                    ROWS.append(row)
                    if not paid:
                        time.sleep(max(0, 3.2 * row["requests"] - (time.monotonic() - started)))
                    if row["ending"] in ("ModelUnsupported", "RateLimited", "Transient", "timeout"):
                        if FULL:
                            failures += 1
                            if paid and row["ending"] != "RateLimited":
                                continue
                        break
                    if row["ending"] == "Auth" or outcome(row) == "fault":
                        failures += 1
                        if not sweep or row["ending"] == "Auth":
                            return 1
                        if FULL:
                            continue
                        break
                    completed += 1
                    failures += int(not row["pass"] or row["exit"] != 0)
                if not sweep and completed:
                    break
        return 1 if failures else (0 if completed else 75)


ROWS = []


def report():
    """`score LEDGER [SOURCE]` and `compare LEDGER BEFORE AFTER`: read-only, no model,
    no key. The last stdout line is JSON with a `metric`."""
    verb, path, *sources = sys.argv[1:]
    rows = ledger(path)
    if verb == "score" and len(sources) <= 1:
        print(json.dumps(score([r for r in rows if not sources or r.get("source") == sources[0]])))
    elif verb == "compare" and len(sources) == 2:
        print(json.dumps(compare(rows, *sources)))
    else:
        sys.exit("usage: eval-native.py score LEDGER [SOURCE] | compare LEDGER BEFORE AFTER")


if __name__ == "__main__":
    if len(sys.argv) > 2 and sys.argv[1] in ("score", "compare"):
        sys.exit(report())
    code = main()
    print(json.dumps(score(ROWS)))
    sys.exit(code)
