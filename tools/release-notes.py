#!/usr/bin/env python3
"""Render the GitHub Release body from CHANGELOG.md.

The changelog is the single source of truth for user-facing notes: tagging a
release must not depend on someone remembering to paste text into the GitHub UI,
and a future `git tag` on an old commit should still produce that version's notes.
Exit code 1 means "no section for this tag" so the workflow can fall back to the
generated notes.

Usage: tools/release-notes.py v0.1.6 [--changelog CHANGELOG.md]
"""
import os
import re
import sys

INSTALL = """## 安装

OpenWrt 一键安装（脚本在仓库里，`packaging/openwrt/install.sh`，不随 Release 资产分发）：

```sh
curl -fsSL https://raw.githubusercontent.com/{repo}/main/packaging/openwrt/install.sh \\
  -o /tmp/omniiptv-install.sh && sh /tmp/omniiptv-install.sh -v {version}
```

仓库私有或路由器连不上 GitHub 时，按
[README 的部署一节](https://github.com/{repo}#部署) 用 PAT 取脚本，或把资产放到本地
HTTP 目录后加 `-b http://<host>:<port>`。手动安装见 Release 里的 `*.ipk` / `*.apk`
与便携包 `omniiptv-engine-*-openwrt-*.tar.gz`。
"""

ASSETS = """## 资产说明

| 文件 | 用途 |
| --- | --- |
| `omniiptv-engine-{version}-openwrt-<arch>.tar.gz` | 便携包：静态二进制 + init 脚本 + `README-install.txt`，`tar -C / -xzf` 解压即用 |
| `omniiptv-engine_{version}_<arch>.ipk` | opkg 包（OpenWrt ≤ 24.10 / iStoreOS） |
| `omniiptv-engine_{version}_<arch>.apk` | apk-tools 3 包（OpenWrt 25.12+） |
| `luci-app-omniiptv_{version}_all.ipk` / `.apk` | LuCI 管理页（服务控制 / 令牌 / 端口 / 升级） |
| `sha256sums.txt` | 以上全部资产的 sha256，安装脚本与 LuCI 升级都会校验 |

校验：

```sh
sha256sum -c sha256sums.txt
```

> v0.1.9 默认 `core` + MIPS 发布：便携包与引擎 ipk/apk 覆盖 `amd64`、`x86_32`、`arm64`、`armv7`、`mipsel_24kc`；LuCI 插件包架构为 `all`。
> `armv6` / `armv5` 仅在维护者手动选择 `full` 配置时额外提供便携包。
> 已装 0.1.5+ 的设备可直接在 LuCI「服务 → OmniIPTV → 升级」里在线更新。
"""


def main(argv):
    if len(argv) < 2:
        sys.exit("usage: release-notes.py <tag> [--changelog PATH]")
    tag = argv[1]
    version = tag[1:] if tag.startswith("v") else tag
    path = "CHANGELOG.md"
    if "--changelog" in argv:
        path = argv[argv.index("--changelog") + 1]

    if not os.path.exists(path):
        return 1
    with open(path, encoding="utf-8") as fh:
        text = fh.read()

    # "## [0.1.6] - 2026-12-12" up to the next "## [" (or EOF).
    pattern = rf"^## \[{re.escape(version)}\][^\n]*\n(.*?)(?=^## \[|\Z)"
    match = re.search(pattern, text, re.S | re.M)
    if not match:
        return 1
    section = match.group(1).strip()
    if not section:
        return 1

    repo = os.environ.get("REPO", "CGG888/OmniIPTV_Engine")
    print(INSTALL.format(repo=repo, version=version))
    print("## 本次更新\n")
    print(section)
    print()
    print(ASSETS.format(version=version))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
