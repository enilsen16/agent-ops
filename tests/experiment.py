"""Exercise the installed CLI protocol locally with deterministic provider stand-ins."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
CLI = os.environ.get("AGENT_OPS_CLI", ROOT / "target/debug/agent-ops")
FAKE = r'''
import json, os, sys, time
from pathlib import Path
args = sys.argv[1:]
scenario = json.loads(sys.stdin.read().split("\n", 1)[1])
assert set(scenario) == {"guidance", "scenario"}
assert "OTEL_RESOURCE_ATTRIBUTES" not in os.environ
assert not list(Path(".").iterdir())
guide = scenario["guidance"]
if guide == "timeout":
    time.sleep(10)
if guide == "broken":
    print("invalid PRIVATE-RESULT")
    raise SystemExit(0)
correct = guide == "PRIVATE-GUIDE\n\nPRIVATE-SKILL"
result = json.dumps({"tool":"record", "exit_code":None if correct else 0})
if Path(sys.argv[0]).name == "codex":
    assert {"--ignore-user-config","--ephemeral","read-only","shell_tool","plugins","multi_agent"} <= set(args)
    print(json.dumps({"type":"item.completed","item":{"type":"agent_message","text":result}}))
    print(json.dumps({"type":"turn.completed","usage":{"input_tokens":4,"output_tokens":7}}))
else:
    assert args[args.index("--tools")+1]==""
    assert "--strict-mcp-config" in args and "--no-session-persistence" in args
    print(json.dumps({"result":result,"total_cost_usd":0.01,"usage":{"input_tokens":2,"output_tokens":6}}))
'''


class Experiment(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for name in ["codex", "claude"]:
            path = self.root / name
            path.write_text(f"#!{sys.executable}\n" + FAKE)
            path.chmod(0o700)
        self.file = self.root / "AGENTS.md"
        self.file.write_text("PRIVATE-GUIDE")
        self.skill = self.root / "SKILL.md"
        self.skill.write_text("PRIVATE-SKILL")

    def invoke(self, *args):
        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ["PATH"],
                   OTEL_RESOURCE_ATTRIBUTES="private-tag")
        return subprocess.run([CLI, "eval", "experiment", "--case", "missing-code", *args],
                              env=env, capture_output=True, text=True)

    def test_preview_and_paired_trials(self):
        args = ["--provider", "codex:test", "--provider", "claude", "--variant", "empty=-",
                "--variant", f"both={self.file}", "--variant", f"both={self.skill}", "--trials", "2"]
        preview = self.invoke(*args)
        self.assertEqual(preview.returncode, 0, preview.stderr)
        plan = json.loads(preview.stdout)
        self.assertEqual(plan["planned_calls"], 8)
        self.assertNotIn("results", plan)
        proc = self.invoke(*args, "--run")
        self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
        self.assertNotIn("PRIVATE", proc.stdout)
        report = json.loads(proc.stdout)
        self.assertEqual(len(report["results"]), 8)
        for group in report["summary"]:
            self.assertEqual(group["paired"], 2)
            if group["variant"] == "both":
                self.assertEqual(group["improvements"], 2)
                self.assertEqual(group["passed"], 2)
            if group["provider"] == "claude":
                self.assertEqual(group["reported_usage"]["cost_usd"], 0.02)
            else:
                self.assertNotIn("cost_usd", group["reported_usage"])

    def test_error_is_not_a_regression(self):
        for guidance, error in [("broken","invalid_response"), ("timeout","timeout")]:
            self.file.write_text(guidance)
            proc = self.invoke("--provider", "codex", "--variant", "empty=-",
                               "--variant", f"test={self.file}", "--timeout", "1", "--run")
            self.assertEqual(proc.returncode, 2)
            self.assertNotIn("PRIVATE", proc.stdout)
            report = json.loads(proc.stdout)
            self.assertEqual(report["results"][1]["error"], error)
            self.assertEqual(report["summary"][1]["paired"], 0)
            self.assertEqual(report["summary"][1]["regressions"], 0)


if __name__ == "__main__":
    unittest.main()
