#!/usr/bin/env python3
"""Isolated tests for the LinkEaseFull desktop entry shipped with the LuCI app.

Run on Linux/WSL: python3 tools/tests/test_istore_registration.py -v
Nothing is installed into the host root; IPKG_INSTROOT points at a temporary tree.
"""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LUCI = ROOT / "packaging" / "openwrt" / "pkg" / "luci-app-omniiptv"
HELPER = LUCI / "root" / "usr" / "share" / "omniiptv" / "register-desktop.sh"
MANIFEST = LUCI / "root" / "usr" / "share" / "omniiptv" / "omniiptv-plugin.json"
TARGET = "/usr/share/omniiptv/omniiptv-plugin.json"
STANDARD = "/usr/share/linkease/apps.d/20-omniiptv.json"
LEGACY = "/usr/share/linkeasefull/desktop-apps.d/20-omniiptv.json"
LOGO = ROOT / "packaging" / "istore" / "app-meta-omniiptv" / "logo.png"


@unittest.skipIf(os.name == "nt", "The package lifecycle scripts require a POSIX shell")
class DesktopRegistrationTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "root"
        self.root.mkdir()
        self.install_source_tree()

    def install_source_tree(self):
        dst = self.root / "usr/share/omniiptv"
        dst.mkdir(parents=True)
        shutil.copyfile(MANIFEST, dst / "omniiptv-plugin.json")
        shutil.copyfile(HELPER, dst / "register-desktop.sh")
        os.chmod(dst / "register-desktop.sh", 0o755)

    def run_helper(self, action, root=None):
        env = os.environ.copy()
        env["IPKG_INSTROOT"] = str(self.root if root is None else root)
        return subprocess.run(
            ["/bin/sh", str(HELPER), action],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def run_postrm(self, root):
        env = os.environ.copy()
        env["IPKG_INSTROOT"] = str(root)
        return subprocess.run(
            ["/bin/sh", str(LUCI / "postrm")],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )

    def link(self, device_path):
        return self.root / device_path.lstrip("/")

    def install_owned_standard(self):
        link = self.link(STANDARD)
        link.parent.mkdir(parents=True, exist_ok=True)
        os.symlink(TARGET, link)
        return link

    def test_manifest_matches_runtime_contract(self):
        manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
        self.assertEqual(manifest["schemaVersion"], 1)
        self.assertEqual(manifest["id"], "omniiptv")
        self.assertEqual(manifest["icon"], "logo.png")
        self.assertEqual(manifest["staticRoot"], "/usr/share/omniiptv/www")
        desktop = manifest["desktop"]
        self.assertEqual((desktop["mode"], desktop["component"]), ("builtin", "LuciContainer"))
        self.assertEqual(
            desktop["props"]["initialPath"],
            "/cgi-bin/luci/admin/services/omniiptv",
        )
        self.assertEqual(manifest["standalone"]["url"], desktop["props"]["initialPath"])
        # The runtime entry is a link to the icon owned by app-meta, not a copy.
        self.assertTrue(LOGO.is_file())
        self.assertGreater(LOGO.stat().st_size, 0)
        self.assertLessEqual(LOGO.stat().st_size, 50 * 1024)

    def test_install_adds_the_legacy_link_with_the_device_absolute_target(self):
        standard = self.install_owned_standard()
        result = self.run_helper("register")
        self.assertEqual(result.returncode, 0, result.stderr)
        legacy = self.link(LEGACY)
        self.assertTrue(legacy.is_symlink())
        self.assertEqual(os.readlink(legacy), TARGET)
        self.assertEqual(os.readlink(standard), TARGET)
        self.assertTrue(self.link("/usr/share/omniiptv/omniiptv-plugin.json").is_file())

    def test_register_is_idempotent(self):
        self.install_owned_standard()
        self.assertEqual(self.run_helper("register").returncode, 0)
        legacy = self.link(LEGACY)
        first_inode = legacy.lstat().st_ino
        self.assertEqual(self.run_helper("register").returncode, 0)
        self.assertEqual(os.readlink(legacy), TARGET)
        self.assertEqual(legacy.lstat().st_ino, first_inode)

    def test_register_preserves_an_existing_legacy_occupant(self):
        cases = ("regular-file", "foreign-link", "dangling-link", "directory")
        for case in cases:
            with self.subTest(case=case):
                with tempfile.TemporaryDirectory() as temp:
                    root = Path(temp) / "root"
                    root.mkdir()
                    self.root = root
                    self.install_source_tree()
                    self.install_owned_standard()
                    legacy = self.link(LEGACY)
                    legacy.parent.mkdir(parents=True)
                    if case == "regular-file":
                        legacy.write_text("kept", encoding="utf-8")
                    elif case == "foreign-link":
                        os.symlink("/usr/share/someone-else/app.json", legacy)
                    elif case == "dangling-link":
                        os.symlink("/usr/share/does-not-exist/app.json", legacy)
                    else:
                        legacy.mkdir()
                        (legacy / "kept").write_text("kept", encoding="utf-8")
                    result = self.run_helper("register")
                    self.assertEqual(result.returncode, 0, result.stderr)
                    if case == "regular-file":
                        self.assertEqual(legacy.read_text(encoding="utf-8"), "kept")
                    elif case == "foreign-link":
                        self.assertEqual(os.readlink(legacy), "/usr/share/someone-else/app.json")
                    elif case == "dangling-link":
                        self.assertEqual(os.readlink(legacy), "/usr/share/does-not-exist/app.json")
                    else:
                        self.assertTrue(legacy.is_dir())
                        self.assertEqual((legacy / "kept").read_text(encoding="utf-8"), "kept")

    def test_register_requires_the_owned_manifest(self):
        (self.root / TARGET.lstrip("/")).unlink()
        result = self.run_helper("register")
        self.assertEqual(result.returncode, 1)
        self.assertFalse(self.link(LEGACY).is_symlink())

    def test_remove_deletes_only_owned_links_and_empties_legacy_directory(self):
        self.install_owned_standard()
        self.assertEqual(self.run_helper("register").returncode, 0)
        result = self.run_helper("remove")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(os.path.lexists(self.link(STANDARD)))
        self.assertFalse(os.path.lexists(self.link(LEGACY)))
        self.assertFalse(self.link("/usr/share/linkeasefull/desktop-apps.d").exists())
        self.assertTrue(self.link(TARGET).is_file())
        # A repeated removal is harmless.
        self.assertEqual(self.run_helper("remove").returncode, 0)

    def test_remove_keeps_a_replaced_link_and_nonempty_legacy_directory(self):
        standard = self.install_owned_standard()
        self.assertEqual(self.run_helper("register").returncode, 0)
        standard.unlink()
        standard.write_text("another package now owns this path", encoding="utf-8")
        other = self.link(LEGACY).parent / "40-other.json"
        os.symlink("/usr/share/other/app.json", other)
        result = self.run_helper("remove")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(standard.read_text(encoding="utf-8"), "another package now owns this path")
        self.assertFalse(os.path.lexists(self.link(LEGACY)))
        self.assertEqual(os.readlink(other), "/usr/share/other/app.json")

    def test_invalid_action_is_rejected_without_changes(self):
        self.install_owned_standard()
        result = self.run_helper("bogus")
        self.assertEqual(result.returncode, 2)
        self.assertFalse(os.path.lexists(self.link(LEGACY)))
        self.assertEqual(os.readlink(self.link(STANDARD)), TARGET)

    def test_lifecycle_scripts_use_the_helper_with_an_offline_root(self):
        postinst = (LUCI / "postinst").read_text(encoding="utf-8")
        prerm = (LUCI / "prerm").read_text(encoding="utf-8")
        self.assertIn('root="${IPKG_INSTROOT:-}"', postinst)
        self.assertLess(postinst.index("register-desktop.sh"), postinst.index('[ -n "$root" ] && exit 0'))
        self.assertIn('"$root/usr/share/omniiptv/register-desktop.sh" register', postinst)
        self.assertIn('"$root/usr/share/omniiptv/register-desktop.sh" remove', prerm)

    def test_postrm_removes_the_empty_directories_left_by_opkg(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "root"
            owned = (
                "www/luci-static/resources/view/omniiptv",
                "usr/share/omniiptv/www",
                "usr/share/linkease/apps.d",
                "usr/share/linkeasefull/desktop-apps.d",
            )
            for rel in owned:
                (root / rel).mkdir(parents=True)
            # The shared icon directory belongs to the app-meta package.
            icon_dir = root / "www/luci-static/resources/app-icons"
            icon_dir.mkdir(parents=True)
            result = self.run_postrm(root)
            self.assertEqual(result.returncode, 0, result.stderr)
            for rel in owned + (
                "usr/share/omniiptv",
                "usr/share/linkease",
                "usr/share/linkeasefull",
            ):
                self.assertFalse((root / rel).exists(), rel)
            self.assertTrue(icon_dir.is_dir())

    def test_postrm_keeps_other_files_and_nonempty_shared_directories(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / "root"
            other = root / "usr/share/linkease/apps.d/30-other.json"
            other.parent.mkdir(parents=True)
            other.write_text("another package", encoding="utf-8")
            foreign = root / "usr/share/linkeasefull/desktop-apps.d/30-other.json"
            foreign.parent.mkdir(parents=True)
            foreign.write_text("another package", encoding="utf-8")
            custom = root / "usr/share/omniiptv/www/custom.txt"
            custom.parent.mkdir(parents=True)
            custom.write_text("kept", encoding="utf-8")
            icon = root / "www/luci-static/resources/app-icons/omniiptv.png"
            icon.parent.mkdir(parents=True)
            icon.write_bytes(b"icon owned by app-meta")
            result = self.run_postrm(root)
            self.assertEqual(result.returncode, 0, result.stderr)
            for path in (other, foreign, custom, icon):
                self.assertTrue(path.is_file(), path)

    def test_apk_builder_mounts_postrm_for_deinstall_cleanup(self):
        builder = (ROOT / "packaging/openwrt/make-ipks.sh").read_text(encoding="utf-8")
        self.assertIn("post_deinstall=${7:-}", builder)
        self.assertIn('--script post-deinstall:"$post_deinstall"', builder)
        self.assertIn('"$HERE/pkg/luci-app-omniiptv/postrm"', builder)
        self.assertIn('"$HERE/pkg/omniiptv-engine/postinst" "$HERE/pkg/omniiptv-engine/prerm"', builder)


if __name__ == "__main__":
    unittest.main()
