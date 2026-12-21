#!/usr/bin/env python3
"""Prepare a release for iStore and submit it through fork branches + PRs.

Two explicit phases:
  prepare  validate the release packages and render the app-meta files locally;
  submit   commit one prepared target to a fork branch and open a PR against the
           upstream base branch (pending for packages, main for app metadata).

This tool never pushes to an upstream repository and never creates a Release.
Only Python's standard library is used. apk-tools is required for `prepare`.
"""
from __future__ import annotations

import argparse
import base64
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parent.parent
META_TEMPLATE = ROOT / "packaging/istore/app-meta-omniiptv"
SOURCE_REPO = "https://github.com/CGG888/OmniIPTV_Engine"
TOKEN_ENV = "ISTORE_SYNC_TOKEN"

# iStore stores every package under a NAS folder. The destination paths and the
# spelling of the architectures are upstream repo conventions, not guesses.
TARGETS: dict[str, dict[str, str]] = {
    "istore-repo": {
        "upstream": "istoreos/istore-repo",
        "base": "pending",
        "fork_name": "istore-repo",
        "branch_prefix": "istore-omniiptv-",
    },
    "openwrt-app-meta": {
        "upstream": "istoreos/openwrt-app-meta",
        "base": "main",
        "fork_name": "openwrt-app-meta",
        "branch_prefix": "app-meta-omniiptv-",
    },
}


class SyncError(RuntimeError):
    """An expected, actionable refusal; no traceback is useful to the operator."""


def validate_version(value: str) -> str:
    version = value[1:] if value.startswith("v") else value
    if (
        not re.fullmatch(r"[0-9][0-9A-Za-z.+_-]{0,63}", version)
        or ".." in version
        or version.endswith(".")
    ):
        raise SyncError(f"unsupported release version {value!r}")
    return version


def package_specs(version: str) -> list[dict[str, str]]:
    """Return the six release assets and their iStore repository destinations.

    The flat GitHub Release uses arch-suffixed names to keep its assets unique.
    iStore directories already identify the architecture, so repository files
    follow the upstream convention of omitting that suffix.
    """
    specs = [
        # opkg: OpenWrt's ipk uses its opkg arch spelling and plain release version.
        (f"omniiptv-engine_{version}_x86_64.ipk", "bin/packages/x86_64/nas",
         f"omniiptv-engine_{version}_x86_64.ipk",
         "ipk", "omniiptv-engine", version, "x86_64"),
        (f"omniiptv-engine_{version}_aarch64_cortex-a53.ipk",
         "bin/packages/aarch64_cortex-a53/nas",
         f"omniiptv-engine_{version}_aarch64_cortex-a53.ipk",
         "ipk", "omniiptv-engine", version, "aarch64_cortex-a53"),
        (f"luci-app-omniiptv_{version}_all.ipk", "bin/packages/all/nas_luci",
         f"luci-app-omniiptv_{version}_all.ipk",
         "ipk", "luci-app-omniiptv", version, "all"),
        # apk-tools 3: noarch is valid for the LuCI app; the aarch64 binary MUST
        # declare aarch64_generic (not the opkg spelling aarch64_cortex-a53).
        (f"omniiptv-engine-{version}-r0-x86_64.apk", "bin/apks/x86_64/nas",
         f"omniiptv-engine-{version}-r0.apk",
         "apk", "omniiptv-engine", f"{version}-r0", "x86_64"),
        (f"omniiptv-engine-{version}-r0-aarch64_generic.apk",
         "bin/apks/aarch64_generic/nas", f"omniiptv-engine-{version}-r0.apk",
         "apk", "omniiptv-engine", f"{version}-r0", "aarch64_generic"),
        (f"luci-app-omniiptv-{version}-r0-noarch.apk", "bin/apks/all/nas_luci",
         f"luci-app-omniiptv-{version}-r0.apk",
         "apk", "luci-app-omniiptv", f"{version}-r0", "noarch"),
    ]
    return [
        {"asset_name": asset_name, "directory": directory, "repo_name": repo_name, "kind": kind,
         "name": package, "version": pkg_version, "arch": arch}
        for asset_name, directory, repo_name, kind, package, pkg_version, arch in specs
    ]


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def git_blob_sha(data: bytes) -> str:
    return hashlib.sha1(f"blob {len(data)}\0".encode("ascii") + data).hexdigest()


def parse_control(text: str) -> dict[str, str]:
    fields: dict[str, str] = {}
    for line in text.splitlines():
        if line[:1] in (" ", "\t") or ":" not in line:
            continue
        key, value = line.split(":", 1)
        fields[key.strip()] = value.strip()
    return fields


def inspect_ipk(path: Path) -> dict[str, str]:
    """Read Package/Version/Architecture from an opkg gzipped-tar package."""
    try:
        with tarfile.open(path, "r:gz") as outer:
            members = {m.name.lstrip("./"): m for m in outer.getmembers()}
            control_member = members.get("control.tar.gz")
            if control_member is None:
                raise SyncError(f"{path.name}: missing control.tar.gz")
            control_raw = outer.extractfile(control_member).read()
        with tarfile.open(fileobj=io.BytesIO(control_raw), mode="r:gz") as control_tar:
            names = {m.name.lstrip("./"): m for m in control_tar.getmembers()}
            member = names.get("control")
            if member is None:
                raise SyncError(f"{path.name}: missing control in control.tar.gz")
            text = control_tar.extractfile(member).read().decode("utf-8")
    except (tarfile.TarError, gzip.BadGzipFile, OSError, EOFError, UnicodeError) as exc:
        raise SyncError(f"{path.name}: not a readable ipk: {exc}") from None
    fields = parse_control(text)
    return {"name": fields.get("Package", ""), "version": fields.get("Version", ""),
            "arch": fields.get("Architecture", "")}


def inspect_apk(path: Path, apk_tools: Path) -> dict[str, str]:
    """Read the signed ADB header through apk-tools instead of trusting names."""
    try:
        result = subprocess.run(
            [str(apk_tools), "adbdump", str(path)],
            capture_output=True, text=True, timeout=60, check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise SyncError(f"cannot execute apk-tools {apk_tools}: {exc}") from None
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip().splitlines()[-3:]
        raise SyncError(f"{path.name}: apk adbdump failed: {' | '.join(detail)}")
    fields: dict[str, str] = {}
    in_info = False
    for line in result.stdout.splitlines():
        if line == "info:":
            in_info = True
            continue
        if not in_info:
            continue
        if line and not line.startswith(" "):
            break
        match = re.match(r"^  (name|version|arch):\s*(.+?)\s*$", line)
        if match:
            fields[match.group(1)] = match.group(2).strip("'\"")
    return fields


def validate_package(path: Path, spec: dict[str, str], apk_tools: Path) -> None:
    actual = inspect_apk(path, apk_tools) if spec["kind"] == "apk" else inspect_ipk(path)
    expected = {key: spec[key.lower()] for key in ("name", "version", "arch")}
    # inspect_ipk returns lowercase keys; inspect_apk returns lowercase keys too.
    normalized = {key.lower(): value for key, value in actual.items()}
    if normalized != expected:
        raise SyncError(
            f"{path.name}: internal metadata {normalized!r} does not match {expected!r}; "
            "refusing to publish a mislabelled or misaddressed package"
        )


def render_metadata(version: str, revision: str | None = None) -> bytes:
    template = (META_TEMPLATE / "Makefile").read_text(encoding="utf-8")
    template, count_v = re.subn(r"(?m)^PKG_VERSION:=.*$", f"PKG_VERSION:={version}", template)
    if revision is not None:
        template, count_r = re.subn(r"(?m)^PKG_RELEASE:=.*$", f"PKG_RELEASE:={revision}", template)
        if count_r != 1:
            raise SyncError("app-meta Makefile template must contain one PKG_RELEASE line")
    if count_v != 1 or not re.search(r"(?m)^PKG_RELEASE:=[0-9]+$", template):
        raise SyncError("app-meta Makefile template must contain one version and a numeric revision")
    rendered_revision = re.search(r"(?m)^PKG_RELEASE:=([0-9]+)$", template).group(1)
    if len(rendered_revision) > 9 or int(rendered_revision) < 1:
        raise SyncError("PKG_RELEASE must be a positive integer")
    return template.encode("utf-8")


def write_file(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)


def cmd_prepare(args: argparse.Namespace) -> int:
    version = validate_version(args.version)
    assets = args.assets.resolve()
    apk_tools = args.apk_tools.resolve()
    if not assets.is_dir():
        raise SyncError(f"release assets directory not found: {assets}")
    if not apk_tools.is_file():
        raise SyncError(f"apk-tools not found: {apk_tools}")
    output = args.output.resolve()
    if output.exists() and any(output.iterdir()):
        raise SyncError(f"output directory is not empty: {output}")
    output.mkdir(parents=True, exist_ok=True)

    revision = str(args.metadata_revision) if args.metadata_revision is not None else None
    if revision is not None and not re.fullmatch(r"[1-9][0-9]{0,8}", revision):
        raise SyncError("metadata revision must be a positive integer")
    metadata = render_metadata(version, revision)

    specs = package_specs(version)
    found = {p.name: p for p in assets.iterdir() if p.is_file()}
    missing = [s["asset_name"] for s in specs if s["asset_name"] not in found]
    if missing:
        raise SyncError(
            "release is not iStore-ready; missing expected canonical assets: " + ", ".join(missing)
        )

    manifest: dict[str, Any] = {
        "schema": 1, "version": version, "source_repo": SOURCE_REPO,
        "release_url": args.release_url, "targets": {name: [] for name in TARGETS},
    }
    for spec in specs:
        source = found[spec["asset_name"]]
        validate_package(source, spec, apk_tools)
        destination = f"{spec['directory']}/{spec['repo_name']}"
        data = source.read_bytes()
        write_file(output / "istore-repo" / destination, data)
        manifest["targets"]["istore-repo"].append({
            "path": destination, "sha256": hashlib.sha256(data).hexdigest(), "size": len(data),
            "kind": spec["kind"], "package": spec["name"], "version": spec["version"], "arch": spec["arch"],
        })

    metadata_revision = re.search(r"(?m)^PKG_RELEASE:=([0-9]+)$", metadata.decode()).group(1)
    manifest["metadata_revision"] = int(metadata_revision)
    logo = (META_TEMPLATE / "logo.png").read_bytes()
    if not logo.startswith(b"\x89PNG\r\n\x1a\n"):
        raise SyncError("app-meta logo is not a PNG")
    for name, data in (("Makefile", metadata), ("logo.png", logo)):
        destination = f"applications/app-meta-omniiptv/{name}"
        write_file(output / "openwrt-app-meta" / destination, data)
        manifest["targets"]["openwrt-app-meta"].append({
            "path": destination, "sha256": hashlib.sha256(data).hexdigest(), "size": len(data),
        })
    write_file(output / "manifest.json", (json.dumps(manifest, ensure_ascii=False, indent=2) + "\n").encode())
    print(f"prepared OmniIPTV Engine {version}: 6 validated packages + app metadata r{metadata_revision}")
    print(f"manifest: {output / 'manifest.json'}")
    return 0


class GitHub:
    def __init__(self, token: str, api_url: str) -> None:
        self.token = token
        self.api_url = api_url.rstrip("/")

    def request(self, method: str, path: str, body: dict[str, Any] | None = None,
                allow: tuple[int, ...] = ()) -> tuple[int, Any]:
        url = self.api_url + path
        headers = {
            "Authorization": f"Bearer {self.token}", "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "OmniIPTV-iStore-sync",
        }
        data = None
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with urllib.request.urlopen(req, timeout=45) as response:
                raw = response.read()
                return response.status, json.loads(raw) if raw else None
        except urllib.error.HTTPError as exc:
            raw = exc.read()
            try:
                payload = json.loads(raw)
            except (ValueError, UnicodeError):
                payload = None
            if exc.code in allow:
                return exc.code, payload
            message = payload.get("message", "") if isinstance(payload, dict) else ""
            errors = payload.get("errors", "") if isinstance(payload, dict) else ""
            raise SyncError(f"GitHub API {method} {path}: HTTP {exc.code} {message} {errors}".rstrip()) from None
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            raise SyncError(f"GitHub API {method} {path}: network failure: {exc}") from None


def repo_path(repo: str) -> str:
    return "/".join(urllib.parse.quote(part, safe="") for part in repo.split("/"))


class Submitter:
    def __init__(self, prepared: Path, target: str, fork: str, gh: GitHub) -> None:
        self.prepared = prepared
        self.target = target
        self.cfg = TARGETS[target]
        self.fork = fork
        self.gh = gh
        self.upstream = self.cfg["upstream"]
        self.base = self.cfg["base"]
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", fork):
            raise SyncError(f"invalid fork repository name: {fork!r}")
        if fork.split("/")[1].lower() != self.cfg["fork_name"] or fork.lower() == self.upstream:
            raise SyncError(f"fork {fork!r} must be a fork named {self.cfg['fork_name']!r} of {self.upstream}")
        manifest_path = prepared / "manifest.json"
        try:
            self.manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            raise SyncError(f"cannot read prepared manifest {manifest_path}: {exc}") from None
        if self.manifest.get("schema") != 1 or target not in self.manifest.get("targets", {}):
            raise SyncError("prepared manifest schema/target is not supported")
        self.version = validate_version(str(self.manifest["version"]))
        self.files: list[tuple[str, bytes, str]] = []
        for item in self.manifest["targets"][target]:
            path = item["path"]
            data_file = (prepared / target / path).resolve()
            try:
                data_file.relative_to((prepared / target).resolve())
            except ValueError:
                raise SyncError(f"unsafe path in manifest: {path!r}")
            try:
                data = data_file.read_bytes()
            except OSError as exc:
                raise SyncError(f"prepared file missing: {path}: {exc}") from None
            if hashlib.sha256(data).hexdigest() != item.get("sha256"):
                raise SyncError(f"prepared file changed after prepare: {path}")
            self.files.append((path, data, git_blob_sha(data)))
        if not self.files:
            raise SyncError("manifest contains no files for this target")
        revision = int(self.manifest.get("metadata_revision", 1))
        self.branch = self.cfg["branch_prefix"] + self.version
        if target == "openwrt-app-meta":
            self.branch += f"-r{revision}"
        self.package_pr_url = None

    def api(self, method: str, path: str, body: dict[str, Any] | None = None,
            allow: tuple[int, ...] = ()) -> tuple[int, Any]:
        return self.gh.request(method, path, body, allow)

    def check_fork(self) -> None:
        status, fork = self.api("GET", f"/repos/{repo_path(self.fork)}", allow=(404,))
        if status == 404:
            raise SyncError(f"fork {self.fork} does not exist; create it on GitHub first")
        parent = (fork.get("parent") or {}).get("full_name", "")
        if not fork.get("fork") or parent.lower() != self.upstream.lower():
            raise SyncError(f"{self.fork} is not a fork of {self.upstream} (parent={parent!r})")

    def ref(self, repo: str, branch: str) -> str | None:
        status, data = self.api(
            "GET", f"/repos/{repo_path(repo)}/git/ref/heads/{urllib.parse.quote(branch, safe='')}",
            allow=(404,),
        )
        if status == 404:
            return None
        obj = data.get("object") or {}
        if obj.get("type") != "commit" or not obj.get("sha"):
            raise SyncError(f"ref {repo}:{branch} is not a commit")
        return obj["sha"]

    def tree_of(self, repo: str, commit_sha: str) -> str:
        _, commit = self.api("GET", f"/repos/{repo_path(repo)}/git/commits/{commit_sha}")
        return commit["tree"]["sha"]

    def file_at(self, repo: str, path: str, ref: str) -> str | None:
        status, data = self.api(
            "GET", f"/repos/{repo_path(repo)}/contents/{urllib.parse.quote(path, safe='/')}?ref={urllib.parse.quote(ref, safe='')}",
            allow=(404,),
        )
        if status == 404:
            return None
        if data.get("type") != "file":
            raise SyncError(f"{repo}:{ref}:{path} is not a regular file")
        return data.get("sha")

    def open_prs(self) -> list[dict[str, Any]]:
        query = urllib.parse.urlencode({"state": "open", "head": f"{self.fork.split('/')[0]}:{self.branch}",
                                        "base": self.base, "per_page": "100"})
        _, pulls = self.api("GET", f"/repos/{repo_path(self.upstream)}/pulls?{query}")
        return pulls

    def body(self) -> str:
        lines = [
            f"## OmniIPTV Engine {self.version}",
            "",
            f"Source release: {self.manifest.get('release_url') or SOURCE_REPO + '/releases'}",
            f"Source repository: {self.manifest.get('source_repo', SOURCE_REPO)}",
            "",
        ]
        if self.target == "istore-repo":
            lines += [
                "Publish the OmniIPTV Engine packages for iStore (x86_64 and aarch64).",
                "This PR adds only the new versioned package files under the repository's NAS folders.",
                "",
                "| Package | Version | Arch | iStore path |",
                "|---|---|---|---|",
            ]
            for item in self.manifest["targets"][self.target]:
                lines.append(f"| {item['package']} | {item['version']} | {item['arch']} | `{item['path']}` |")
            lines += ["", "All package headers (name, version, architecture) were verified before upload.",
                      "Packages are built by the upstream tag release workflow; no existing repository files are changed."]
        else:
            lines += [
                "Add/update the iStore app entry for OmniIPTV Engine.",
                "",
                f"- Metadata revision: {self.manifest.get('metadata_revision', 1)}",
                "- Maintains one app-meta Makefile and its PNG icon.",
                "- META_ARCH is limited to x86_64 and aarch64, matching the published packages.",
                "- The source release is open source (GPL-2.0-only).",
            ]
            if self.package_pr_url:
                lines += ["", f"Corresponding package PR: {self.package_pr_url}"]
            elif self.manifest.get("release_url"):
                lines += ["", "Corresponding release assets are linked above."]
        return "\n".join(lines) + "\n"

    def run(self) -> dict[str, Any]:
        self.check_fork()
        base_sha = self.ref(self.upstream, self.base)
        if base_sha is None:
            raise SyncError(f"upstream base branch {self.upstream}:{self.base} does not exist")
        base_files = {path: self.file_at(self.upstream, path, base_sha)
                      for path, _, _ in self.files}
        if all(base_files[path] == blob for path, _, blob in self.files):
            return self.result("already_merged", None, "")
        if self.target == "istore-repo" and any(sha is not None for sha in base_files.values()):
            # Even an existing path with different bytes is a conflict: packages
            # are immutable and the submit script must never replace one.
            conflicts = [path for path, sha in base_files.items() if sha is not None]
            raise SyncError(f"{self.upstream}:{self.base} already contains some package files, refusing to overwrite: {conflicts}")

        prs = self.open_prs()
        if len(prs) > 1:
            raise SyncError(f"multiple open PRs use {self.fork}:{self.branch}")
        pr = prs[0] if prs else None
        branch_sha = self.ref(self.fork, self.branch)
        if pr is not None:
            if branch_sha is None:
                raise SyncError(f"PR #{pr['number']} exists but fork branch {self.branch} is missing")
            if all(self.file_at(self.fork, path, self.branch) == blob for path, _, blob in self.files):
                return self.result("existing", branch_sha, pr["html_url"])
            parent_sha, parent_tree = branch_sha, self.tree_of(self.fork, branch_sha)
        else:
            if branch_sha is not None:
                raise SyncError(
                    f"fork branch {self.branch} already exists without an open PR; "
                    "it may be an old merged/closed submission. Inspect it before deleting/reusing it."
                )
            parent_sha, parent_tree = base_sha, self.tree_of(self.upstream, base_sha)

        entries = []
        for path, _, _ in self.files:
            data = next(data for p, data, _ in self.files if p == path)
            _, blob = self.api("POST", f"/repos/{repo_path(self.fork)}/git/blobs",
                               {"content": base64.b64encode(data).decode("ascii"), "encoding": "base64"})
            entries.append({"path": path, "mode": "100644", "type": "blob", "sha": blob["sha"]})
        _, tree = self.api("POST", f"/repos/{repo_path(self.fork)}/git/trees",
                           {"base_tree": parent_tree, "tree": entries})
        if self.target == "istore-repo":
            title = f"feat(istore): add OmniIPTV Engine {self.version} packages"
        else:
            title = f"feat(app-meta): update omniiptv {self.version}"
        _, commit = self.api("POST", f"/repos/{repo_path(self.fork)}/git/commits",
                             {"message": title + "\n\nSubmitted from the OmniIPTV Engine release workflow.",
                              "tree": tree["sha"], "parents": [parent_sha]})
        if branch_sha is None:
            _, ref = self.api("POST", f"/repos/{repo_path(self.fork)}/git/refs",
                              {"ref": f"refs/heads/{self.branch}", "sha": commit["sha"]})
            if ref.get("object", {}).get("sha") != commit["sha"]:
                raise SyncError("GitHub did not create the fork branch at the new commit")
        else:
            _, ref = self.api("PATCH", f"/repos/{repo_path(self.fork)}/git/refs/heads/{urllib.parse.quote(self.branch, safe='')}",
                              {"sha": commit["sha"], "force": False})
            if ref.get("object", {}).get("sha") != commit["sha"]:
                raise SyncError("GitHub did not update the fork branch at the new commit")

        if pr is None:
            title = f"Add OmniIPTV Engine {self.version}" if self.target == "istore-repo" else f"Add iStore app-meta-omniiptv {self.version}"
            _, created = self.api("POST", f"/repos/{repo_path(self.upstream)}/pulls",
                                  {"title": title, "head": f"{self.fork.split('/')[0]}:{self.branch}",
                                   "base": self.base, "body": self.body(), "maintainer_can_modify": True})
            return self.result("created", commit["sha"], created["html_url"])
        return self.result("updated", commit["sha"], pr["html_url"])

    def result(self, status: str, sha: str | None, pr_url: str) -> dict[str, Any]:
        return {"target": self.target, "status": status, "version": self.version,
                "fork": self.fork, "branch": self.branch, "head_sha": sha, "pr_url": pr_url or None}


def cmd_submit(args: argparse.Namespace) -> int:
    token = os.environ.get(TOKEN_ENV, "")
    if not token:
        raise SyncError(f"{TOKEN_ENV} is empty; configure the fork/PR credential as a repository secret")
    gh = GitHub(token, args.api_url or os.environ.get("GITHUB_API_URL", "https://api.github.com"))
    submitter = Submitter(args.prepared.resolve(), args.target, args.fork, gh)
    submitter.package_pr_url = args.package_pr_url
    result = submitter.run()
    if args.result_file:
        write_file(args.result_file.resolve(), (json.dumps(result, ensure_ascii=False) + "\n").encode())
    print(json.dumps(result, ensure_ascii=False))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    prepare = sub.add_parser("prepare", help="validate release assets and render both submission trees")
    prepare.add_argument("--version", required=True)
    prepare.add_argument("--assets", type=Path, required=True, help="directory with downloaded release assets")
    prepare.add_argument("--output", type=Path, required=True)
    prepare.add_argument("--apk-tools", type=Path, required=True, help="apk-tools 3 binary with adbdump")
    prepare.add_argument("--release-url", default="")
    prepare.add_argument("--metadata-revision", type=int, help="override PKG_RELEASE from the template")
    prepare.set_defaults(func=cmd_prepare)
    submit = sub.add_parser("submit", help="push a prepared target to a fork branch and open/update its PR")
    submit.add_argument("--prepared", type=Path, required=True)
    submit.add_argument("--target", choices=list(TARGETS), required=True)
    submit.add_argument("--fork", required=True, help="OWNER/REPO of the pre-existing fork")
    submit.add_argument("--package-pr-url", default="")
    submit.add_argument("--result-file", type=Path)
    submit.add_argument("--api-url", help="GitHub API endpoint override (tests/GitHub Enterprise)")
    submit.set_defaults(func=cmd_submit)
    args = parser.parse_args()
    try:
        return args.func(args)
    except SyncError as exc:
        print(f"istore-sync: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
