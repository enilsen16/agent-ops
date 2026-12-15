"""Run with AGENT_OPS_DOCKER_TEST=1 to include real offline Go grading."""

import json
import os
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CLI = os.environ.get("AGENT_OPS_CLI", ROOT / "target/debug/agent-ops")


class RepoTrial(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "source"
        self.repo.mkdir()
        self.git("init", "-q")
        self.case = {
            "id": "sum",
            "task": "Return the sum of two ints.",
            "files": ["go.mod", "sum.go", "sum_test.go"],
            "editable": ["sum.go"],
            "fix": ["TestSum"],
            "guard": ["TestZero"],
        }
        (self.repo / "go.mod").write_text("module example.test/demo\n\ngo 1.21\n")
        (self.repo / "sum.go").write_text(
            "package demo\nfunc Sum(a,b int) int { return a-b }\n"
        )
        (self.repo / "sum_test.go").write_text("""package demo
import "testing"
func TestSum(t *testing.T) { if Sum(4,2)!=6 { t.Fatal("HIDDEN-CHECK") } }
func TestZero(t *testing.T) { if Sum(5,0)!=5 { t.Fatal("HIDDEN-CHECK") } }
""")
        (self.repo / "link.go").symlink_to("sum.go")
        self.git("add", ".")
        self.git(
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        )
        (self.repo / "sum.go").write_text("UNCOMMITTED")
        self.adapter = self.root / "codex"
        self.adapter.write_text(
            f"#!{sys.executable}\n"
            + """
import json,sys
p = sys.stdin.read()
assert "HIDDEN-CHECK" not in p and "UNCOMMITTED" not in p and "return a-b" in p
assert "sum_test.go" not in p and "TestSum" not in p
action={"tool":"edit","files":{"sum.go":"package demo\\\\nfunc Sum(a,b int) int { return a+b }\\\\n"}}
print(json.dumps({"type":"item.completed","item":{"type":"agent_message","text":json.dumps(action)}}))
print(json.dumps({"type":"turn.completed"}))
""".replace("\\\\n", "\\n")
        )
        self.adapter.chmod(0o700)

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "core.hooksPath=/dev/null", *args], cwd=self.repo, text=True
        ).strip()

    def invoke(self, *args):
        suite = self.root / "suite.json"
        suite.write_text(json.dumps([self.case]))
        return subprocess.run(
            [CLI, "eval", "repo", "--repo", self.repo, "--suite", suite, *args],
            check=False,
            env=dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ["PATH"]),
            text=True,
            capture_output=True,
        )

    def test_discovery_isolation_and_revision(self):
        from types import SimpleNamespace
        from unittest.mock import patch

        helpers = runpy.run_path(str(ROOT / "scripts/repo_eval.py"))
        run = helpers["discovery_trial"]
        case = {
            "task": "bug",
            "editable": ["a.go", "lib/b.go"],
            "files": {
                "a.go": "old",
                "lib/b.go": "old",
                "repro_test.go": "public",
                "hidden_test.go": "PRIVATE",
            },
        }
        actions = iter(
            [
                {"tool": "read", "paths": ["hidden_test.go"]},
                {"tool": "search", "query": "old"},
                {"tool": "edit", "files": {"a.go": "unread"}},
                {"tool": "read", "paths": ["a.go", "lib/b.go"]},
                {"tool": "edit", "files": {"a.go": "new"}},
                {"tool": "edit", "files": {"lib/b.go": "new"}},
            ]
        )

        def provider(_name, _guide, prompt, *args):
            self.assertNotIn("PRIVATE", json.dumps(prompt))
            self.assertNotIn("hidden_test.go", json.dumps(prompt))
            if prompt["turns_left"] == 1:
                self.assertEqual(prompt["feedback"]["outcome"], "test_failure")
                self.assertEqual(prompt["opened"]["a.go"], "new")
            return next(actions), {"input_tokens": 2}, None, "strict"

        def probe(visible, changes, *args, **kwargs):
            self.assertNotIn("hidden_test.go", visible["files"])
            return {"outcome": "pass" if len(changes) == 2 else "test_failure"}

        with patch.dict(run.__globals__, grade_repo=probe):
            result, usage, error, fmt, trace = run(
                provider,
                "test",
                "",
                case,
                SimpleNamespace(timeout=5, test_timeout=5),
                "image",
                {},
            )
        self.assertEqual(result["files"], {"a.go": "new", "lib/b.go": "new"})
        self.assertTrue(trace[0]["rejected"] and trace[2]["rejected"])
        self.assertEqual((usage, error, fmt), ({"input_tokens": 12}, None, "strict"))
        self.assertEqual(case["files"]["a.go"], "old")

    @unittest.skipUnless(
        os.environ.get("AGENT_OPS_DOCKER_TEST"), "requires local Go image"
    )
    def test_real_discovery(self):
        self.case["files"].append("repro_test.go")
        self.case["fix"].append("TestRepro")
        (self.repo / "repro_test.go").write_text("""package demo
import "testing"
func TestRepro(t *testing.T) { if Sum(2,1)!=3 { t.Fatal("PUBLIC-FAIL") } }
""")
        self.git("add", "repro_test.go")
        self.git(
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "repro",
        )
        self.adapter.write_text(
            f"#!{sys.executable}\n"
            + r"""
import json,sys
p=sys.stdin.read()
assert "HIDDEN-CHECK" not in p and "sum_test.go" not in p and "UNCOMMITTED" not in p
scenario=json.loads(p.splitlines()[-1])["scenario"]
if not scenario["opened"]:
    assert "PUBLIC-FAIL" in p and "return a-b" not in p
    action={"tool":"read","paths":["sum.go"]}
else:
    assert "return a-b" in scenario["opened"]["sum.go"]
    action={"tool":"edit","files":{"sum.go":"package demo\nfunc Sum(a,b int) int { return a+b }\n"}}
print(json.dumps({"type":"item.completed","item":{"type":"agent_message","text":json.dumps(action)}}))
print(json.dumps({"type":"turn.completed"}))
"""
        )
        proc = self.invoke("--discover", "--run", "--provider", "codex")
        self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
        report = json.loads(proc.stdout)
        self.assertEqual(report["actual_calls"], 2)
        self.assertEqual(report["results"][0]["grade"]["fixed"], 2)
        for value in ("PUBLIC-FAIL", "HIDDEN-CHECK", "return a+b"):
            self.assertNotIn(value, proc.stdout)

    def test_format_and_grading_are_independent(self):
        helpers = runpy.run_path(str(ROOT / "scripts/repo_eval.py"))
        runner = runpy.run_path(
            str(ROOT / "scripts/experiment.py"), init_globals=helpers
        )
        decode = runner["decode"]
        action = {"tool": "edit", "files": {"x.go": "package x"}}
        raw = json.dumps(action)
        fenced = "```json\n" + raw + "\n```"
        for body, expected in [
            (raw, "strict"),
            (fenced, "fenced"),
            ("prefix " + fenced, "invalid"),
            (fenced + fenced, "invalid"),
            ('{"tool":"edit","files":[]}', "invalid"),
        ]:
            result, _, fmt = decode("claude", json.dumps({"result": body}), True)
            self.assertEqual(fmt, expected)
            self.assertEqual(result, None if expected == "invalid" else action)
        self.assertIsNone(decode("claude", json.dumps({"result": fenced}))[0])
        rows = [
            {
                "response_format": fmt,
                "passed": outcome == "pass",
                "grade": {"outcome": outcome},
            }
            for fmt, outcome in [
                ("strict", "test_failure"),
                ("fenced", "pass"),
                ("strict", "out_of_scope"),
            ]
        ]
        rows.append({"response_format": "invalid", "passed": None})
        metrics = helpers["repo_metrics"](rows)
        self.assertEqual(
            metrics["format_counts"], {"strict": 2, "fenced": 1, "invalid": 1}
        )
        self.assertEqual(
            (metrics["graded"], metrics["code_passed"], metrics["strict_passed"]),
            (2, 1, 0),
        )

    def test_rejects_unauthorized_changes_before_grading(self):
        helpers = runpy.run_path(str(ROOT / "scripts/repo_eval.py"))
        case = helpers["BUILTINS"][0]
        score = helpers["score_edit"]
        for path in ["../retry.go", "retry_test.go", "go.mod", "/tmp/retry.go"]:
            action = {"tool": "edit", "files": {path: "changed"}}
            self.assertEqual(score(case, action, "", 1)["outcome"], "out_of_scope")
        action = {"tool": "edit", "files": {"retry.go": case["files"]["retry.go"]}}
        self.assertEqual(score(case, action, "", 1)["outcome"], "no_change")

    def test_snapshot_and_scope(self):
        proc = self.invoke(
            "--provider", "codex", "--variant", "empty=-", "--trials", "2"
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads(proc.stdout)
        self.assertEqual(report["commit"], self.git("rev-parse", "HEAD"))
        self.assertEqual(report["planned_calls"], 2)
        self.assertEqual(
            report["repositories"]["sum"]["visible_files"], ["go.mod", "sum.go"]
        )
        self.assertNotIn("UNCOMMITTED", proc.stdout)
        self.assertNotIn("HIDDEN-CHECK", proc.stdout)
        for path in [
            "../outside",
            "link.go",
            "/etc/passwd",
            ".git/config",
            "missing.go",
        ]:
            self.case["files"].append(path)
            self.assertEqual(self.invoke().returncode, 2)
            self.case["files"].pop()
        self.case["editable"] = ["sum_test.go"]
        self.assertEqual(self.invoke().returncode, 2)

    @unittest.skipUnless(
        os.environ.get("AGENT_OPS_DOCKER_TEST"), "requires local Go image"
    )
    def test_real_grader(self):
        before = self.git("status", "--porcelain")
        proc = self.invoke("--run", "--provider", "codex")
        self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
        report = json.loads(proc.stdout)
        self.assertTrue(report["repositories"]["sum"]["before"]["expected_baseline"])
        grade = report["results"][0]["grade"]
        self.assertEqual((grade["fixed"], grade["preserved"]), (1, 1))
        self.assertEqual(grade["diff"], {"files": 1, "added": 1, "deleted": 1})
        self.assertEqual(self.git("status", "--porcelain"), before)
        self.assertEqual((self.repo / "sum.go").read_text(), "UNCOMMITTED")
        self.assertNotIn("return a+b", proc.stdout)


if __name__ == "__main__":
    unittest.main()
