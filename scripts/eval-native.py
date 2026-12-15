# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""One signed source, synthetic trials only. Never forward the caller environment."""
import datetime
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import urllib.request


def api(path, key=None):
    request = urllib.request.Request("https://openrouter.ai/api/v1/" + path)
    if key:
        request.add_unredirected_header("Authorization", "Bearer " + key)
    with urllib.request.urlopen(request, timeout=15) as response:
        return json.load(response)["data"]


def free(model):
    price = model["pricing"]
    return (model["id"].endswith(":free") and not model["id"].startswith("~")
            and "tools" in model["supported_parameters"]
            and all(float(price[k]) == 0 for k in ("prompt", "completion"))
            and all(float(v) == 0 for v in price.values() if v is not None))


def build(target):
    output = subprocess.check_output([
        "cargo", "test", "--offline", "--locked", "--jobs", "2", "--no-default-features",
        "--target-dir", target, "--lib", "--no-run", "--message-format=json"])
    binaries = [item["executable"] for item in map(json.loads, output.splitlines())
                if item.get("executable")]
    binary, = binaries
    return binary


def main():
    key = os.environ.pop("OPENROUTER_API_KEY")
    target = Path(sys.argv[1]).resolve()
    target.mkdir(parents=True, exist_ok=True)
    with (target / "eval-native.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if subprocess.check_output(["git", "status", "--porcelain"]):
            sys.exit("Commit the evaluated source first")
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        subprocess.run(["git", "verify-commit", head], check=True)
        models = sorted((m["id"] for m in api("models") if free(m)),
                        key=lambda name: ("glm" not in name, "nemotron-3.5-super" not in name, name))
        binary = build(target)
        failures = 0
        completed = 0
        with (target / "native-eval.jsonl").open("a") as ledger:
            for n in range(int(os.environ.get("EVAL_TRIALS", "4"))):
                if not models or api("key", key)["free_model_daily_requests"]["remaining"] < 4:
                    break
                started = time.monotonic()
                env = dict(HOME=str(target), PATH="/usr/bin:/bin", OPENROUTER_API_KEY=key,
                           EVAL_MODEL=models[0], EVAL_TRIAL=str(n))
                result = subprocess.run([binary, "frontends::eval::live", "--exact",
                                         "--ignored", "--nocapture"], env=env,
                                        capture_output=True, text=True, timeout=165)
                row, = [json.loads(line[5:]) for line in result.stdout.splitlines()
                        if line.startswith("EVAL ")]
                row.update(source=head, exit=result.returncode,
                           utc=datetime.datetime.now(datetime.timezone.utc).isoformat())
                print(json.dumps(row), file=ledger, flush=True)
                print(json.dumps(row), flush=True)
                if row["ending"] in ("RateLimited", "Transient", "timeout"):
                    models.pop(0)
                elif row["ending"] in ("Auth", "BadRequest") or not row.get("laws") or not row.get("gui"):
                    return 1
                else:
                    completed += 1
                    failures += int(not row["pass"] or result.returncode != 0)
                time.sleep(max(0, 3.2 * row["requests"] - (time.monotonic() - started)))
        return 75 if not completed else int(failures > 0)


if __name__ == "__main__":
    sys.exit(main())
