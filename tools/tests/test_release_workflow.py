"""Offline policy checks for the GitHub release workflow.

Tag releases publish only to this repository by default. External iStore
submission must stay behind an explicit manual dispatch opt-in.
"""
import unittest
from pathlib import Path

import yaml


ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/release.yml"


class ReleaseWorkflowPolicyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        cls.triggers = cls.workflow.get("on", cls.workflow.get(True))
        cls.jobs = cls.workflow["jobs"]

    def test_tag_and_manual_release_triggers_remain_enabled(self):
        self.assertIn("v*", self.triggers["push"]["tags"])
        self.assertIn("core", self.triggers["workflow_dispatch"]["inputs"]["profile"]["options"])
        self.assertNotIn("workflow_dispatch", self.jobs["resolve"].get("if", ""))
        self.assertNotIn("sync_istore", self.jobs["release"].get("if", ""))

    def test_istore_submission_requires_explicit_manual_opt_in(self):
        inputs = self.triggers["workflow_dispatch"]["inputs"]
        self.assertEqual(inputs["sync_istore"]["type"], "boolean")
        self.assertIs(inputs["sync_istore"]["default"], False)
        condition = self.jobs["istore-sync"]["if"]
        self.assertIn("github.event_name == 'workflow_dispatch'", condition)
        self.assertIn("inputs.sync_istore == true", condition)
        self.assertIn("needs.resolve.outputs.release == 'true'", condition)

    def test_external_credentials_are_limited_to_opt_in_job(self):
        for name, job in self.jobs.items():
            text = yaml.safe_dump(job, allow_unicode=True)
            if name == "istore-sync":
                self.assertIn("secrets.ISTORE_SYNC_TOKEN", text)
            else:
                self.assertNotIn("ISTORE_SYNC_TOKEN", text)
                self.assertNotIn("istore-sync.py", text)

    def test_release_notes_still_come_from_changelog(self):
        text = yaml.safe_dump(self.jobs["release"], allow_unicode=True)
        self.assertIn("tools/release-notes.py", text)
        self.assertIn("PATCH", text)
        self.assertEqual(self.jobs["release"]["needs"], ["resolve", "build", "build-mipsel"])


if __name__ == "__main__":
    unittest.main()
