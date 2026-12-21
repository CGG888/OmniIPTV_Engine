#!/usr/bin/env python3
"""Offline tests for tools/istore-sync.py (no GitHub credentials/network used).

The submit tests run the real CLI against a small in-memory GitHub REST fake,
so branch creation, fork safety, PR targeting and repeated runs are exercised.
Package validation is additionally integration-tested with real apk-tools /
OpenWrt package builds; see packaging/istore/README.md.
"""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/istore-sync.py"
SPEC = importlib.util.spec_from_file_location("istore_sync", SCRIPT)
sync = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(sync)


def blob_sha(data: bytes) -> str:
    return hashlib.sha1(f"blob {len(data)}\0".encode() + data).hexdigest()


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class MemoryGitHub:
    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.blobs: dict[str, bytes] = {}
        self.trees: dict[str, dict[str, str]] = {}
        self.commits: dict[str, dict] = {}
        self.refs: dict[tuple[str, str], str] = {}
        self.pulls: list[dict] = []
        self.requests: list[tuple[str, str]] = []
        self.forks = {"CGG888/istore-repo": "istoreos/istore-repo",
                      "CGG888/openwrt-app-meta": "istoreos/openwrt-app-meta"}
        for upstream, branch in (("istoreos/istore-repo", "pending"),
                                 ("istoreos/openwrt-app-meta", "main")):
            self.set_upstream(upstream, branch, {})

    def blob(self, data: bytes) -> str:
        sha = blob_sha(data)
        self.blobs[sha] = data
        return sha

    def commit(self, repo: str, files: dict[str, bytes], parents: list[str], message: str) -> str:
        tree = {path: self.blob(data) for path, data in files.items()}
        tree_sha = hashlib.sha1(json.dumps(sorted(tree.items())).encode()).hexdigest()
        self.trees[tree_sha] = tree
        sha = hashlib.sha1((repo + tree_sha + "".join(parents) + message).encode()).hexdigest()
        self.commits[sha] = {"tree": {"sha": tree_sha}, "parents": [{"sha": p} for p in parents]}
        return sha

    def set_upstream(self, repo: str, branch: str, files: dict[str, bytes]) -> str:
        sha = self.commit(repo, files, [], "upstream fixture")
        self.refs[(repo, branch)] = sha
        return sha

    def files_at(self, repo: str, ref: str) -> dict[str, str] | None:
        # A real upstream ref can be a full SHA; our fake resolves branch names only.
        sha = self.refs.get((repo, ref), ref)
        commit = self.commits.get(sha)
        return self.trees.get(commit["tree"]["sha"]) if commit else None

    def handle(self, method: str, raw_path: str, body: dict | None) -> tuple[int, dict | list]:
        parsed = urllib.parse.urlsplit(raw_path)
        path = urllib.parse.unquote(parsed.path)
        query = urllib.parse.parse_qs(parsed.query)
        with self.lock:
            self.requests.append((method, path))
            parts = path.strip("/").split("/")
            if len(parts) < 3 or parts[0] != "repos":
                return 404, {"message": "Not Found"}
            repo = "/".join(parts[1:3])
            rest = parts[3:]
            if not rest and method == "GET":
                if repo in self.forks:
                    return 200, {"full_name": repo, "fork": True, "parent": {"full_name": self.forks[repo]}}
                return 404, {"message": "Not Found"}
            if rest[:2] == ["git", "ref"] and method == "GET":
                sha = self.refs.get((repo, "/".join(rest[2:]).removeprefix("heads/")))
                return (200, {"object": {"type": "commit", "sha": sha}}) if sha else (404, {"message": "Not Found"})
            if rest[:2] == ["git", "commits"] and method == "GET":
                commit = self.commits.get(rest[2])
                return (200, commit) if commit else (404, {"message": "Not Found"})
            if rest[:1] == ["contents"] and method == "GET":
                ref = query.get("ref", [""])[0]
                files = self.files_at(repo, ref)
                wanted = "/".join(rest[1:])
                if files is not None and wanted in files:
                    return 200, {"type": "file", "sha": files[wanted], "path": wanted}
                return 404, {"message": "Not Found"}
            if rest[:2] == ["git", "blobs"] and method == "POST":
                import base64
                data = base64.b64decode(body["content"])
                return 201, {"sha": self.blob(data)}
            if rest[:2] == ["git", "trees"] and method == "POST":
                tree = dict(self.trees.get(body.get("base_tree"), {}))
                for entry in body["tree"]:
                    tree[entry["path"]] = entry["sha"]
                sha = hashlib.sha1(json.dumps(sorted(tree.items())).encode()).hexdigest()
                self.trees[sha] = tree
                return 201, {"sha": sha}
            if rest[:2] == ["git", "commits"] and method == "POST":
                sha = hashlib.sha1((repo + body["tree"] + "".join(body["parents"]) + body["message"]).encode()).hexdigest()
                self.commits[sha] = {"tree": {"sha": body["tree"]}, "parents": [{"sha": p} for p in body["parents"]]}
                return 201, {"sha": sha}
            if rest == ["git", "refs"] and method == "POST":
                branch = body["ref"].removeprefix("refs/heads/")
                if (repo, branch) in self.refs:
                    return 422, {"message": "Reference already exists"}
                self.refs[(repo, branch)] = body["sha"]
                return 201, {"object": {"type": "commit", "sha": body["sha"]}}
            if rest[:2] == ["git", "refs"] and method == "PATCH":
                branch = "/".join(rest[2:]).removeprefix("heads/")
                old = self.refs.get((repo, branch))
                parents = [p["sha"] for p in self.commits.get(body["sha"], {}).get("parents", [])]
                if not old or old not in parents:
                    return 422, {"message": "Update is not a fast-forward"}
                self.refs[(repo, branch)] = body["sha"]
                return 200, {"object": {"type": "commit", "sha": body["sha"]}}
            if rest == ["pulls"] and method == "GET":
                owner = query.get("head", [""])[0].split(":")[0]
                branch = query.get("head", [""])[0].split(":")[-1]
                base = query.get("base", [""])[0]
                return 200, [p for p in self.pulls if p["_repo"] == repo and p["_owner"] == owner
                             and p["head"]["ref"] == branch and p["base"]["ref"] == base and p["state"] == "open"]
            if rest == ["pulls"] and method == "POST":
                owner, branch = body["head"].split(":", 1)
                sha = self.refs.get((f"{owner}/{repo.split('/')[-1]}", branch))
                if not sha or self.forks.get(f"{owner}/{repo.split('/')[-1]}") != repo:
                    return 422, {"message": "Head branch does not exist"}
                number = len(self.pulls) + 1
                pull = {"number": number, "state": "open", "title": body["title"], "body": body["body"],
                        "html_url": f"https://github.com/{repo}/pull/{number}", "_repo": repo,
                        "_owner": owner, "base": {"ref": body["base"]}, "head": {"ref": branch, "sha": sha}}
                self.pulls.append(pull)
                return 201, pull
            return 404, {"message": f"unhandled {method} {path}"}


def make_handler(state: MemoryGitHub):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            self._serve()

        def do_POST(self):  # noqa: N802
            self._serve()

        def do_PATCH(self):  # noqa: N802
            self._serve()

        def _serve(self):
            if self.headers.get("Authorization") != "Bearer test-token":
                status, payload = 401, {"message": "Bad credentials"}
            else:
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length)) if length else None
                status, payload = state.handle(self.command, self.path, body)
            raw = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def log_message(self, fmt, *args):
            pass
    return Handler


class PrepareUnitTests(unittest.TestCase):
    def test_six_canonical_assets_and_destinations(self):
        specs = sync.package_specs("1.2.3")
        self.assertEqual(6, len(specs))
        self.assertEqual({"x86_64", "aarch64_cortex-a53", "all", "aarch64_generic", "noarch"},
                         {s["arch"] for s in specs})
        apk_arm = next(s for s in specs if s["kind"] == "apk" and s["arch"] == "aarch64_generic")
        self.assertEqual("bin/apks/aarch64_generic/nas", apk_arm["directory"])
        self.assertEqual("1.2.3-r0", apk_arm["version"])
        # Release assets carry an arch suffix; repository filenames rely on
        # the NAS directory for architecture, as upstream packages do.
        self.assertEqual("omniiptv-engine-1.2.3-r0-aarch64_generic.apk", apk_arm["asset_name"])
        self.assertEqual("omniiptv-engine-1.2.3-r0.apk", apk_arm["repo_name"])
        apk_x86 = next(s for s in specs if s["kind"] == "apk" and s["arch"] == "x86_64")
        self.assertEqual("omniiptv-engine-1.2.3-r0-x86_64.apk", apk_x86["asset_name"])
        self.assertEqual("omniiptv-engine-1.2.3-r0.apk", apk_x86["repo_name"])
        apk_luci = next(s for s in specs if s["kind"] == "apk" and s["arch"] == "noarch")
        self.assertEqual("luci-app-omniiptv-1.2.3-r0-noarch.apk", apk_luci["asset_name"])
        self.assertEqual("luci-app-omniiptv-1.2.3-r0.apk", apk_luci["repo_name"])

    def test_version_rejection_and_metadata_render(self):
        for bad in ("", "../1", "v1/2", "1..2", "x1"):
            with self.assertRaises(sync.SyncError):
                sync.validate_version(bad)
        self.assertEqual("1.2.3", sync.validate_version("v1.2.3"))
        rendered = sync.render_metadata("9.8.7", "12").decode("utf-8")
        self.assertIn("PKG_VERSION:=9.8.7\n", rendered)
        self.assertIn("PKG_RELEASE:=12\n", rendered)
        self.assertIn("META_DEPENDS:=+luci-app-omniiptv +omniiptv-engine\n", rendered)
        self.assertIn("META_ARCH:=x86_64 aarch64\n", rendered)
        self.assertIn("提供 LuCI 管理界面", rendered)


class SubmitTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.tmp = Path(self.temp.name)
        self.state = MemoryGitHub()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(self.state))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.api = f"http://127.0.0.1:{self.server.server_address[1]}"

    def prepared(self, version="0.1.8", revision=1, apk_data=None, meta_data=None):
        root = self.tmp / f"prepared-{version}-{revision}"
        manifest = {"schema": 1, "version": version, "metadata_revision": revision,
                    "source_repo": sync.SOURCE_REPO,
                    "release_url": f"https://github.com/CGG888/OmniIPTV_Engine/releases/tag/v{version}",
                    "targets": {"istore-repo": [], "openwrt-app-meta": []}}
        package_path = f"bin/apks/all/nas_luci/luci-app-omniiptv-{version}-r0.apk"
        package_data = apk_data if apk_data is not None else (b"apk-" + version.encode())
        files = [("istore-repo", package_path, package_data)]
        if meta_data is None:
            meta_data = (f"PKG_VERSION:={version}\nPKG_RELEASE:={revision}\n".encode()
                         + (sync.META_TEMPLATE / "Makefile").read_bytes())
        for logical, name, data in (("openwrt-app-meta", "Makefile", meta_data),
                                    ("openwrt-app-meta", "logo.png", b"\x89PNG\r\n\x1a\nlogo")):
            files.append((logical, f"applications/app-meta-omniiptv/{name}", data))
        for target, path, data in files:
            (root / target / path).parent.mkdir(parents=True, exist_ok=True)
            (root / target / path).write_bytes(data)
            entry = {"path": path, "sha256": digest(data), "size": len(data)}
            if target == "istore-repo":
                entry.update({"kind": "apk", "package": "luci-app-omniiptv", "version": version, "arch": "noarch"})
            manifest["targets"][target].append(entry)
        (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        return root

    def submit(self, prepared, target="istore-repo", fork="CGG888/istore-repo", extra=(), token="test-token"):
        env = dict(os.environ)
        env["ISTORE_SYNC_TOKEN"] = token
        cmd = [sys.executable, str(SCRIPT), "submit", "--prepared", str(prepared), "--target", target,
               "--fork", fork, "--api-url", self.api, *extra]
        return subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, timeout=30)

    def test_package_pr_branch_retry_update_and_merged_noop(self):
        old = b"previous release must not be removed"
        old_path = "bin/packages/all/nas_luci/luci-app-omniiptv_0.1.7_all.ipk"
        base_sha = self.state.set_upstream("istoreos/istore-repo", "pending", {old_path: old})
        prepared = self.prepared()
        result_file = self.tmp / "package-result.json"
        first = self.submit(prepared, extra=["--result-file", str(result_file)])
        self.assertEqual(0, first.returncode, first.stderr)
        result = json.loads(result_file.read_text())
        self.assertEqual(("created", "istore-omniiptv-0.1.8"), (result["status"], result["branch"]))
        self.assertEqual(1, len(self.state.pulls))
        pull = self.state.pulls[0]
        self.assertEqual(("pending", "CGG888:istore-omniiptv-0.1.8"),
                         (pull["base"]["ref"], f"{pull['_owner']}:{pull['head']['ref']}"))
        self.assertEqual("istoreos/istore-repo", pull["_repo"])
        branch_sha = self.state.refs[("CGG888/istore-repo", "istore-omniiptv-0.1.8")]
        self.assertEqual([base_sha], [p["sha"] for p in self.state.commits[branch_sha]["parents"]])
        tree = self.state.trees[self.state.commits[branch_sha]["tree"]["sha"]]
        self.assertEqual([old_path], [p for p in tree if "0.1.7" in p])
        new_path = "bin/apks/all/nas_luci/luci-app-omniiptv-0.1.8-r0.apk"
        self.assertEqual(b"apk-0.1.8", self.state.blobs[tree[new_path]])
        self.assertIn("OmniIPTV Engine 0.1.8", pull["body"])

        again = self.submit(prepared)
        self.assertEqual(0, again.returncode, again.stderr)
        self.assertEqual("existing", json.loads(again.stdout)["status"])
        self.assertEqual(1, len(self.state.pulls))
        self.assertEqual(branch_sha, self.state.refs[("CGG888/istore-repo", "istore-omniiptv-0.1.8")])

        # A corrected asset for the same version fast-forwards the existing PR branch.
        corrected = self.prepared(apk_data=b"corrected apk")
        updated = self.submit(corrected)
        self.assertEqual(0, updated.returncode, updated.stderr)
        self.assertEqual("updated", json.loads(updated.stdout)["status"])
        new_sha = self.state.refs[("CGG888/istore-repo", "istore-omniiptv-0.1.8")]
        self.assertNotEqual(branch_sha, new_sha)
        self.assertEqual([branch_sha], [p["sha"] for p in self.state.commits[new_sha]["parents"]])
        self.assertEqual(1, len(self.state.pulls))

        # Once pending contains the same files, a tag rerun is a successful no-op.
        self.state.refs[("istoreos/istore-repo", "pending")] = new_sha
        merged = self.submit(corrected)
        self.assertEqual(0, merged.returncode, merged.stderr)
        self.assertEqual("already_merged", json.loads(merged.stdout)["status"])
        self.assertEqual(1, len(self.state.pulls))

    def test_package_conflict_and_unowned_branch_fail_closed(self):
        path = "bin/apks/all/nas_luci/luci-app-omniiptv-0.1.8-r0.apk"
        self.state.set_upstream("istoreos/istore-repo", "pending", {path: b"different file"})
        conflict = self.submit(self.prepared())
        self.assertEqual(2, conflict.returncode)
        self.assertIn("refusing to overwrite", conflict.stderr)
        self.assertEqual([], self.state.pulls)

        self.state.set_upstream("istoreos/istore-repo", "pending", {})
        base = self.state.refs[("istoreos/istore-repo", "pending")]
        self.state.refs[("CGG888/istore-repo", "istore-omniiptv-0.1.8")] = base
        blocked = self.submit(self.prepared())
        self.assertEqual(2, blocked.returncode)
        self.assertIn("already exists without an open PR", blocked.stderr)
        self.assertEqual(base, self.state.refs[("CGG888/istore-repo", "istore-omniiptv-0.1.8")])

    def test_metadata_pr_targets_main_updates_owned_app_and_links_package_pr(self):
        old_make = b"old metadata for 0.1.7"
        old_logo = b"\x89PNG\r\n\x1a\nold logo"
        upstream_other = {"applications/other-app/Makefile": b"keep me"}
        base = self.state.set_upstream("istoreos/openwrt-app-meta", "main", {
            "applications/app-meta-omniiptv/Makefile": old_make,
            "applications/app-meta-omniiptv/logo.png": old_logo, **upstream_other,
        })
        prepared = self.prepared()
        linked = self.submit(prepared, "openwrt-app-meta", "CGG888/openwrt-app-meta",
                             ["--package-pr-url", "https://github.com/istoreos/istore-repo/pull/42"])
        self.assertEqual(0, linked.returncode, linked.stderr)
        result = json.loads(linked.stdout)
        self.assertEqual(("created", "app-meta-omniiptv-0.1.8-r1"), (result["status"], result["branch"]))
        self.assertEqual(1, len(self.state.pulls))
        pull = self.state.pulls[0]
        self.assertEqual("main", pull["base"]["ref"])
        self.assertIn("Corresponding package PR: https://github.com/istoreos/istore-repo/pull/42", pull["body"])
        branch_sha = self.state.refs[("CGG888/openwrt-app-meta", "app-meta-omniiptv-0.1.8-r1")]
        self.assertEqual([base], [p["sha"] for p in self.state.commits[branch_sha]["parents"]])
        tree = self.state.trees[self.state.commits[branch_sha]["tree"]["sha"]]
        self.assertEqual(upstream_other["applications/other-app/Makefile"],
                         self.state.blobs[tree["applications/other-app/Makefile"]])
        self.assertIn(b"PKG_VERSION:=0.1.8", self.state.blobs[tree["applications/app-meta-omniiptv/Makefile"]])
        self.assertEqual(b"\x89PNG\r\n\x1a\nlogo", self.state.blobs[tree["applications/app-meta-omniiptv/logo.png"]])

        repeat = self.submit(prepared, "openwrt-app-meta", "CGG888/openwrt-app-meta")
        self.assertEqual(0, repeat.returncode, repeat.stderr)
        self.assertEqual("existing", json.loads(repeat.stdout)["status"])
        self.assertEqual(1, len(self.state.pulls))

        # A new version updates the existing app entry instead of requiring a new app.
        self.state.refs[("istoreos/openwrt-app-meta", "main")] = branch_sha
        next_version = self.submit(self.prepared(version="0.1.9"), "openwrt-app-meta", "CGG888/openwrt-app-meta")
        self.assertEqual(0, next_version.returncode, next_version.stderr)
        self.assertEqual("created", json.loads(next_version.stdout)["status"])
        self.assertEqual("app-meta-omniiptv-0.1.9-r1", json.loads(next_version.stdout)["branch"])
        self.assertEqual(2, len(self.state.pulls))

    def test_fork_token_and_manifest_integrity_fail_before_mutation(self):
        prepared = self.prepared()
        not_fork = self.submit(prepared, fork="CGG888/not-a-fork")
        self.assertEqual(2, not_fork.returncode)
        self.assertIn("must be a fork named", not_fork.stderr)
        missing = self.submit(prepared, fork="CGG888/istore-repo2")
        self.assertEqual(2, missing.returncode)
        self.assertIn("must be a fork named", missing.stderr)
        no_token = self.submit(prepared, token="")
        self.assertEqual(2, no_token.returncode)
        self.assertIn("ISTORE_SYNC_TOKEN is empty", no_token.stderr)
        bad_token = self.submit(prepared, token="wrong")
        self.assertEqual(2, bad_token.returncode)
        self.assertIn("HTTP 401", bad_token.stderr)
        self.assertNotIn("wrong", bad_token.stderr)
        (prepared / "istore-repo/bin/apks/all/nas_luci/luci-app-omniiptv-0.1.8-r0.apk").write_bytes(b"tampered")
        tampered = self.submit(prepared)
        self.assertEqual(2, tampered.returncode)
        self.assertIn("changed after prepare", tampered.stderr)
        self.assertEqual([], self.state.pulls)


if __name__ == "__main__":
    unittest.main()
