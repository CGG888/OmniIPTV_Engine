"""Offline policy checks for the GitHub release workflow.

Tag releases publish only to this repository by default. External iStore
submission must stay behind an explicit manual dispatch opt-in.
"""
import os
import subprocess
import sys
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

    def test_amd64_size_budget_is_disabled(self):
        # 2026-12-27: amd64 size budget turned off; the report still prints
        # bytes, while the gate step skips when the ceiling is 0.
        self.assertEqual(self.workflow["env"]["SIZE_BUDGET_BYTES"], "0")
        gate = yaml.safe_dump(self.jobs["build"]["steps"], allow_unicode=True)
        self.assertIn("SIZE_BUDGET_BYTES", gate)
        self.assertIn("-le 0", gate)
        self.assertIn("skipping size gate", gate)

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

    def test_v0110_release_notes_explain_script_fallback_when_luci_cannot_upgrade(self):
        env = dict(os.environ, PYTHONIOENCODING="utf-8")
        result = subprocess.run(
            [sys.executable, str(ROOT / "tools/release-notes.py"), "v0.1.10"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = result.stdout
        self.assertIn("## 本次更新", notes)
        self.assertIn("修复 LuCI 长期显示旧的升级成功提示", notes)
        self.assertIn("LuCI 无法升级时，请使用脚本升级", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -v 0.1.10", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.10", notes)
        self.assertIn("校验 SHA-256", notes)
        self.assertIn("v0.1.10 默认", notes)
        self.assertNotIn("v0.1.9 默认", notes)

    def test_v0111_release_notes_follow_public_release_requirements(self):
        env = dict(os.environ, PYTHONIOENCODING="utf-8")
        result = subprocess.run(
            [sys.executable, str(ROOT / "tools/release-notes.py"), "v0.1.11"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = result.stdout
        self.assertIn("## 本次更新", notes)
        self.assertIn("符号播放入口", notes)
        self.assertIn("LuCI 升级状态修复", notes)
        self.assertIn("LuCI 无法升级时，请使用脚本升级", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -v 0.1.11", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.11", notes)
        self.assertIn("校验 SHA-256", notes)
        self.assertIn("v0.1.11 默认", notes)
        self.assertNotIn("v0.1.10 默认", notes)
        self.assertNotIn("仓库私有", notes)
        self.assertNotIn("私有仓库", notes)
        self.assertNotIn("PAT", notes)

    def test_v0112_release_notes_cover_quality_probe_and_portal_updates(self):
        env = dict(os.environ, PYTHONIOENCODING="utf-8")
        result = subprocess.run(
            [sys.executable, str(ROOT / "tools/release-notes.py"), "v0.1.12"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = result.stdout
        self.assertIn("## 本次更新", notes)
        self.assertIn("画质标签与探测", notes)
        self.assertIn("湖南常德电信门户抓取", notes)
        self.assertIn("LuCI 无法升级时，请使用脚本升级", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -v 0.1.12", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.12", notes)
        self.assertIn("校验 SHA-256", notes)
        self.assertIn("v0.1.12 默认", notes)
        self.assertNotIn("v0.1.11 默认", notes)


    def test_v0113_release_notes_cover_multi_operator_and_thanks(self):
        env = dict(os.environ, PYTHONIOENCODING="utf-8")
        result = subprocess.run(
            [sys.executable, str(ROOT / "tools/release-notes.py"), "v0.1.13"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = result.stdout
        self.assertIn("## 本次更新", notes)
        self.assertIn("多运营商与多线路", notes)
        self.assertIn("感谢名单", notes)
        self.assertIn("stackia/hainan-telecom-iptv-updater", notes)
        self.assertIn("denymz/sh-tel-iptv-spider", notes)
        self.assertIn("guitarzsr", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -v 0.1.13", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.13", notes)
        self.assertIn("v0.1.13 默认", notes)
        self.assertNotIn("v0.1.12 默认", notes)

    def test_v0114_release_notes_cover_profiles_fcc_export_and_thanks(self):
        env = dict(os.environ, PYTHONIOENCODING="utf-8")
        result = subprocess.run(
            [sys.executable, str(ROOT / "tools/release-notes.py"), "v0.1.14"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        notes = result.stdout
        self.assertIn("## 本次更新", notes)
        self.assertIn("17 个", notes)
        self.assertIn("8 种", notes)
        self.assertIn("补全源", notes)
        self.assertIn("export_style", notes)
        self.assertIn("FCC", notes)
        self.assertIn("感谢名单", notes)
        self.assertIn("stackia/hainan-telecom-iptv-updater", notes)
        self.assertIn("terryz89/iptv-gateway", notes)
        self.assertIn("kunxiang1/ctc-iptv", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -v 0.1.14", notes)
        self.assertIn("sh /tmp/omniiptv-install.sh -m ghfast -v 0.1.14", notes)
        self.assertIn("v0.1.14 默认", notes)
        self.assertNotIn("v0.1.13 默认", notes)


if __name__ == "__main__":
    unittest.main()
