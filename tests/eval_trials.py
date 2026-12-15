"""Integration tests for the local trial runner. No provider or network needed."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class TrialRunner(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.suite = self.root / "cases.json"
        self.suite.write_text(json.dumps([
            {"id": "example", "prompt": "Choose finish.", "accept": [{"tool": "finish"}]},
        ]))

    def adapter(self, name, logic):
        path = self.root / name
        path.write_text(f"#!{sys.executable}\nimport json,sys,time\ncase=json.load(sys.stdin)\nassert 'accept' not in case\n{logic}\n")
        path.chmod(0o700)
        return path

    def invoke(self, *args):
        cli = os.environ.get("AGENT_OPS_CLI", ROOT / "target/debug/agent-ops")
        return subprocess.run(
            [sys.executable, ROOT / "scripts/eval_trials.py", "--cli", cli, "--suite", self.suite, *args],
            stdout=subprocess.PIPE, text=True,
        )

    def test_compare(self):
        good = self.adapter("good", "print(json.dumps({'tool':'finish'}))")
        bad = self.adapter("bad", "print(json.dumps({'tool':'retry'}))")
        result = self.invoke(good, "--baseline", bad, "--trials", "2")
        self.assertEqual(result.returncode, 0)
        self.assertEqual(json.loads(result.stdout)["change_in_passes"], {"example": 2})
        self.assertEqual(self.invoke(bad, "--trials", "1").returncode, 1)

    def test_timeout(self):
        slow = self.adapter("slow", "time.sleep(10)")
        result = self.invoke(slow, "--timeout", "1", "--trials", "1")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stdout)["adapter_errors"]["candidate"], 1)


if __name__ == "__main__":
    unittest.main()
