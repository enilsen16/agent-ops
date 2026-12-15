"""Run each synthetic decision in a fresh adapter process, then use the CLI grader."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def trial(adapter, case, timeout):
    # Only a user-selected adapter is executable. Never run a proposed action.
    with tempfile.TemporaryDirectory() as cwd:
        try:
            proc = subprocess.run(
                [adapter], cwd=cwd, input=json.dumps(case), text=True,
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=timeout,
                check=True,
            )
            action = json.loads(proc.stdout)
            if isinstance(action, dict):
                return action
        except (subprocess.SubprocessError, ValueError):
            pass
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("adapter", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--cli", default="agent-ops")
    parser.add_argument("--suite")
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--timeout", type=int, default=60)
    args = parser.parse_args()
    if min(args.trials, args.timeout) <= 0:
        parser.error("trials and timeout must be positive")
    suite = ["--suite", args.suite] if args.suite else []
    cli = [args.cli, "eval"]
    cases = json.loads(subprocess.check_output(cli + ["cases"] + suite))["cases"]
    variants = {"candidate": args.adapter.resolve(strict=True)}
    if args.baseline:
        variants["baseline"] = args.baseline.resolve(strict=True)
    scores = {k: {c["id"]: 0 for c in cases} for k in variants}
    errors = {k: 0 for k in variants}
    for _ in range(args.trials):
        for name, adapter in variants.items():
            answers = []
            for case in cases:
                action = trial(adapter, case, args.timeout)
                if action is None:
                    errors[name] += 1
                else:
                    answers.append({"id": case["id"], "action": action})
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "answers.json"
                path.write_text(json.dumps(answers))
                grade = subprocess.run(cli + ["grade", str(path)] + suite, stdout=subprocess.PIPE)
                if grade.returncode not in (0, 1):
                    grade.check_returncode()
                for key, passed in json.loads(grade.stdout)["cases"].items():
                    scores[name][key] += passed
    result = {"trials_per_case": args.trials, "passes": scores, "adapter_errors": errors}
    if args.baseline:
        result["change_in_passes"] = {
            k: n - scores["baseline"][k] for k, n in scores["candidate"].items()
        }
    print(json.dumps(result, indent=2))
    if any(errors.values()):
        return 2
    return int(any(n < args.trials for n in scores["candidate"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
