# iStore 上架与发版联动

本仓库是 OmniIPTV Engine 的包、图标、iStore 元数据的唯一真源。普通 tag 发版只发布本仓库的
GitHub Release，**不会**执行 `istore-sync`。如需同步，维护者在 Actions 中**手动触发**主仓的
[`release.yml`](../../.github/workflows/release.yml)，并显式勾选 `sync_istore`；在 Release **公开之后**
才由 [`tools/istore-sync.py`](../../tools/istore-sync.py) 向两个上游资源库提交 PR。

这里的“联动发布”是**自动准备并提交符合上游规则的分支 PR**，不是把文件直接推入资源库，也不是自动合并。
两个上游仓库仍由维护者审核；合并并完成其索引/构建后，用户才能在 iStore 看到或升级新版本。

## 1. 一次发版的完整链路

```text
维护者手动触发 release.yml 并勾选 sync_istore
  -> release.yml / resolve -> 多架构构建 -> Release 公开
  -> istore-sync / prepare
       下载 Release 资产，核对 6 个包的包内名称、版本、架构
       把版本号渲染进 app-meta 模板，清点图标和元数据
  -> submit istore-repo
       在 CGG888/istore-repo 建分支 istore-omniiptv-<version>
       向上游 istoreos/istore-repo 的 base=pending 开 PR（只增加版本化包文件）
  -> submit openwrt-app-meta
       在 CGG888/openwrt-app-meta 建分支 app-meta-omniiptv-<version>-r<revision>
       向上游 istoreos/openwrt-app-meta 的 base=main 开 PR，并互链软件包 PR
```

- `istore-sync` 依赖 `resolve` 与 `release` 成功，且仅在 `workflow_dispatch` 手动触发、`sync_istore=true` 时运行；
  普通 tag 发版（push tag）与普通 `main` 提交都不会运行该 job，不提交资源库 PR。
- 两仓是两个独立 PR，不能合成一个 PR。元数据 PR 会引用本次软件包 PR，便于上游核对。
- 本仓不直接写 `istoreos/*` 的 `main`、`pending` 或任何分支。脚本只写自己 fork 里的提交，再通过 GitHub API
  开 PR；不创建 Release、不合并 PR、不改上游旧文件。
- 工作流使用本仓自动提供的 `GITHUB_TOKEN` 读取 Release 资产；只有两个 submit 步骤拿到
  `secrets.ISTORE_SYNC_TOKEN`。脚本不会把 token 写进命令行参数、生成文件或结果 JSON。
- `istore-sync` 失败不会撤销已经公开的 Release；修好外部条件后可重跑这个 job。

## 2. 维护者只需配置一次

### Fork 与上游对应关系

| 写入提交的 fork（CGG888 名下） | 上游 PR 目标仓库 | PR base | 自动化分支 |
|---|---|---|---|
| `CGG888/istore-repo` | `istoreos/istore-repo` | `pending` | `istore-omniiptv-<version>` |
| `CGG888/openwrt-app-meta` | `istoreos/openwrt-app-meta` | `main` | `app-meta-omniiptv-<version>-r<revision>` |

fork 必须仍由上游 fork 而来，且 GitHub 仓库名准确（区分大小写比较上游名）；脚本提交前会校验 `fork` 和
`parent.full_name`。已经存在就不需要每次发版手工建分支或同步 fork 的默认分支：脚本从上游 base 的实际提交对象
派生新提交，固定提交到自己的版本分支。不要直接向 fork 的 `main`、`pending` 手工推资源文件。

### GitHub secret：`ISTORE_SYNC_TOKEN`

在主仓的 **Settings → Secrets and variables → Actions** 新建 repository secret
`ISTORE_SYNC_TOKEN`（组织仓库也可用授权给本仓的 organization secret）。建议用专用维护账号或你的账号签发
一个可限期的 PAT；它不是本仓 `GITHUB_TOKEN`，后者不能跨仓库写 fork。

token 必须能够：

1. 读取两个上游仓库，并在这两个上游仓库创建/读取 PR；
2. 读取两个 fork，并向它们写入 Git blobs/trees/commits 与分支引用。

可按账户可用类型选：

- **fine-grained PAT**：资源包含两个 fork 与两个上游仓库；对两个 fork 的 **Contents** 给 Read and write，
  对两个上游的 **Pull requests** 给 Read and write（仓库元数据读取为基本权限）。若所属组织/账户禁止
  fine-grained token 访问外部公共上游，就用下面的 classic token。
- **classic PAT**：公共仓库用的 `public_repo` 即可覆盖这里的 fork 写与上游 PR；若账户策略要求更宽权限，
  按其策略选择。此工作流不改上游 workflow 文件，不需要为了它给 token 额外开放本仓 Actions 写入。

不要把 token 写进仓库文件、脚本、PR 描述或命令行日志；只放加密 secret / 本机凭据环境。token 到期或被撤销后，
后续发版会在 submit 步骤得到 GitHub `HTTP 401/403`；换新 secret 后重跑失败 job 即可。

## 3. 包名、架构与落盘位置

`<version>` 是不带 `v` 的版本号。Release 是扁平资产目录，同名不同架构会冲突，所以引擎 APK 的 Release 文件名保留
架构后缀；iStore 目录已按架构区分，落盘文件名按上游习惯不带该后缀。`.ipk` 保留下划线命名，`.apk` 使用
`名称-版本-r0[-架构]` 的连字符命名，二者并不相同。

| 包 | 主仓 Release 资产（也是 prepare 输入名） | iStore 仓库路径（相对 istore-repo 根） |
|---|---|---|
| 引擎 ipk / x86_64 | `omniiptv-engine_<version>_x86_64.ipk` | `bin/packages/x86_64/nas/omniiptv-engine_<version>_x86_64.ipk` |
| 引擎 ipk / aarch64 | `omniiptv-engine_<version>_aarch64_cortex-a53.ipk` | `bin/packages/aarch64_cortex-a53/nas/omniiptv-engine_<version>_aarch64_cortex-a53.ipk` |
| LuCI ipk / 全架构 | `luci-app-omniiptv_<version>_all.ipk` | `bin/packages/all/nas_luci/luci-app-omniiptv_<version>_all.ipk` |
| 引擎 apk / x86_64 | `omniiptv-engine-<version>-r0-x86_64.apk` | `bin/apks/x86_64/nas/omniiptv-engine-<version>-r0.apk` |
| 引擎 apk / aarch64 | `omniiptv-engine-<version>-r0-aarch64_generic.apk` | `bin/apks/aarch64_generic/nas/omniiptv-engine-<version>-r0.apk` |
| LuCI apk / noarch | `luci-app-omniiptv-<version>-r0-noarch.apk` | `bin/apks/all/nas_luci/luci-app-omniiptv-<version>-r0.apk` |

`prepare` **不信任文件名**：逐个读取包内字段，要求名称、版本、架构完全匹配才复制。

| 包格式 | 内部必须为 | 校验方式 |
|---|---|---|
| 引擎 ipk x86_64 | `omniiptv-engine` / `<version>` / `x86_64` | 解 outer gzip-tar → `control.tar.gz` → control |
| 引擎 ipk aarch64 | `omniiptv-engine` / `<version>` / `aarch64_cortex-a53` | 同上；这是 opkg 的架构拼写 |
| LuCI ipk | `luci-app-omniiptv` / `<version>` / `all` | 同上 |
| 引擎 apk x86_64 | `omniiptv-engine` / `<version>-r0` / `x86_64` | 官方静态 `apk.static adbdump` 的 `info` |
| 引擎 apk aarch64 | `omniiptv-engine` / `<version>-r0` / `aarch64_generic` | 同上；**不是** ipk 的 `aarch64_cortex-a53` |
| LuCI apk | `luci-app-omniiptv` / `<version>-r0` / `noarch` | 同上 |

apk 的版本带 `-r0`（现有 OpenWrt 构建口径），ipk 的版本不带包修订后缀；LuCI 在 opkg 是 `all`、在 apk 是
`noarch`。这些是实际上游包格式的口径，不是可互相替换的别名。`prepare` 会直接拒绝旧式下划线 APK 文件名、
只有部分架构、错误架构声明或改坏过的包，不会“尽力上传”。

构建端对应改动在 `packaging/openwrt/make-ipks.sh`（新的规范 APK 文件名与架构声明）、
`packaging/openwrt/install.sh`（Release 资产选择，新命名优先、旧资产兜底）和 `release.yml` 的两个 publish
步骤。iStoreOS 24.10 的 opkg 继续走 ipk；OpenWrt 25.12+ 的 apk-tools 走 apk；两者互不替代。
LuCI 包与架构无关，发版时只由 `amd64` job 打包；其余矩阵 job 与独立的 mipsel job 设置
`PACKAGE_LUCI=0`，避免并发删除、上传同一 Release 资产。直接在本机运行脚本时默认仍同时生成 LuCI 包。

> 2026-12-21 经维护者明确授权，`v0.1.8` 的旧公开 Release/tag 已删除，并用新流程从修复后的提交重新发布。
> 这是对同一版本的明确重发，不是脚本静默覆盖；初次实际运行还暴露并修复了多 job 并发上传共享 LuCI 资产的
> 竞态。更早版本保持原样，其旧文件名不满足 `prepare` 的六项输入要求；需要补旧版本时另行人工整理。

## 4. 主仓里的元数据真源

目录 `packaging/istore/app-meta-omniiptv/` 保存上游 `openwrt-app-meta` 的应用条目模板：

- `Makefile`：`PKG_VERSION` 是模板占位版本，每次发版由脚本替换成实际 tag 版本；`PKG_RELEASE` 是**元数据修订号**，
  默认从 `1` 起。其他 `META_*` 字段是维护者需要审核的产品信息。
- `logo.png`：256×256 RGBA PNG，随元数据 PR 一起提交到
  `applications/app-meta-omniiptv/logo.png`。图标不是发布时从官网临时抓取。
- `META_DEPENDS` 只列本项目的两个包 `+luci-app-omniiptv +omniiptv-engine`，一起安装、一起卸载；不把
  `luci-base` 等公共依赖放进去，避免卸载时误删其他插件。LuCI 包自身仍按正常 opkg 依赖带上 `luci-base`。
- `META_ARCH` 只声明 `x86_64 aarch64`；目前只发布这两个架构的软件包，不声明所有架构。
- `META_LUCI_ENTRY` 是真实菜单入口 `/cgi-bin/luci/admin/services/omniiptv`；`META_WEBSITE`、`META_TUTORIAL`
  指向官网和安装教程。`META_TAGS` 为 `net service`。

正常新版本发版时元数据 PR 总是从 `PKG_RELEASE:=1` 开始。若**同一个软件版本**的元数据（文案、字段等）需要
修正，才把元数据修订号加一，例如用 `prepare --metadata-revision 2` 生成 r2；这会得到新分支
`app-meta-omniiptv-<version>-r2`，不是覆盖已提交的 r1。纯元数据修订不会改变软件包版本或已发布 Release。

## 5. 运行包里的 LinkEase 桌面注册

iStore 元数据只负责商店条目、图标和安装依赖；LinkEaseFull 桌面能发现应用，还要求**运行包**提供自己的
注册清单。`luci-app-omniiptv` 的数据根为
[`packaging/openwrt/pkg/luci-app-omniiptv/root/`](../openwrt/pkg/luci-app-omniiptv/root/)，其中包含：

| 运行包内路径 | 作用 |
|---|---|
| `/usr/share/omniiptv/omniiptv-plugin.json` | 应用清单：`id=omniiptv`、名称、清单同目录的 `logo.png`、`staticRoot=/usr/share/omniiptv/www`、`LuciContainer` 的 LuCI 入口、`scoped-dom-css` 隔离与 embed 预载资源 |
| `/usr/share/omniiptv/www/logo.png` | 指向 app-meta 包安装的 `/www/luci-static/resources/app-icons/omniiptv.png` 的绝对符号链接；共享图标仍只由元数据包提供 |
| `/usr/share/linkease/apps.d/20-omniiptv.json` | 当前桌面新规的标准入口，打包时链接到 `/usr/share/omniiptv/omniiptv-plugin.json` |
| `/usr/share/omniiptv/register-desktop.sh` | 安装、升级、卸载时的注册维护脚本；只处理本包拥有的链接，不覆盖其他文件 |

标准入口与图标链接在**打包阶段**写入数据树，由包管理器记录为包文件；不是安装后从网络下载，也不依赖
Windows 源码树支持符号链接。`make-ipks.sh` 在生成 `.ipk` / `.apk` 时保留链接的设备绝对目标。

兼容旧桌面的 `/usr/share/linkeasefull/desktop-apps.d/20-omniiptv.json` 是共享目录，可能同时有其他应用的条目：

- 安装或升级完成后，`register-desktop.sh register` 仅在清单已随包落盘、且兼容路径不存在（包括悬空链接）时
  创建指向本包清单的链接；目录已存在时不会删除或覆盖目录中的其他文件。
- 升级或卸载前，`register-desktop.sh remove` 只删除仍指向本包清单的兼容链接与标准链接；被其他包替换的链接、
  普通文件、目录或悬空链接均保留。兼容目录只有在为空时才尝试删除。
- `.ipk` 用 `postinst` / `prerm` / `postrm` 触发；`.apk` 将脚本挂到
  `post-install`、`post-upgrade`、`pre-upgrade`、`pre-deinstall`、`post-deinstall`。因此升级不只是替换文件，
  旧桌面入口也会先清理再注册；两种格式卸载后都会清理本包专用的空目录。
- 引擎的 `.apk` 同样挂载 `prerm` 到 `pre-upgrade` / `pre-deinstall`，升级或卸载前停服并处理开机自启；
  不再出现只挂安装脚本、卸载后进程和 rc.d 链接仍留在设备上的情况。
- 卸载后只 `rmdir` 已为空的专用目录（`/usr/share/omniiptv`、LuCI 视图目录）以及为本包入口创建的空注册目录；
  app-meta 所有的图标、其他应用的注册条目和任何非空共享目录都保留。
- `IPKG_INSTROOT` 指向镜像根时也会注册链接，但不清理宿主 LuCI 缓存或重载宿主 `uhttpd`；正常安装才做缓存刷新。

以上是主仓打包、上游清单格式和安装生命周期职责；它不会在发版时修改桌面插件，也不代表已经在真实
iStoreOS 的 LinkEaseFull 桌面上完成显示、启动与卸载验收。

已实测的边界：iStoreOS 24.10.8 x86_64（旧 iStore / `opkg`，不含 LinkEaseFull）上，用临时递增版本的 x86_64
引擎与 LuCI 包验证了注册、升级、卸载与停服；LuCI 卸载后专用空目录清理、引擎卸载后进程/自启链接清理均已修正。
该机没有 LinkEaseFull，因此真实桌面显示与启动、以及 `.apk` 的 `apk add/upgrade/del` 仍须在对应固件补验。

## 6. 本地检查、演练与人工提交

Windows 原生 PowerShell 的 `python`/`python3` 不一定存在；可在 WSL 或任意 Python 3.8+ 主机运行。脚本只依赖
Python 标准库；`prepare` 额外需要能执行 `adbdump` 的 apk-tools 3 静态二进制。不需要 Rust 工具链、OpenWrt SDK
或向路由器安装任何东西。

```sh
# 纯逻辑：用内存里的假 GitHub API 验证两个目标的分支、PR、重试与拒绝路径
python3 tools/tests/test_istore_sync.py -v
# POSIX 临时根目录验证运行包注册/升级/卸载清理（Windows 原生会跳过）
python3 tools/tests/test_istore_registration.py -v
python3 -m py_compile tools/istore-sync.py
bash -n packaging/openwrt/make-ipks.sh
sh -n packaging/openwrt/install.sh
# 语法检查 workflow（要求 PyYAML）：yaml.safe_load 后检查各 run 步骤，GitHub runner 默认用 bash
```

本地演练 `prepare`（输出目录必须不存在或为空；不会访问 GitHub，也不会写真实仓库）：

```sh
python3 tools/istore-sync.py prepare \
  --version 0.2.0 --assets /path/to/downloaded/release/assets \
  --apk-tools /path/to/apk.static --output .istore-sync/prepared \
  --release-url https://github.com/CGG888/OmniIPTV_Engine/releases/tag/v0.2.0
python3 tools/istore-sync.py prepare --help
```

它生成 `.istore-sync/prepared/istore-repo/`、`.istore-sync/prepared/openwrt-app-meta/` 与 `manifest.json`。
清单记录每个落盘路径的 SHA-256、包内名称/版本/架构和元数据修订号。人工提交时从凭据环境提供 token，逐个目标执行：

```sh
export ISTORE_SYNC_TOKEN=...   # 仅本机会话环境，勿写进命令历史或仓库
python3 tools/istore-sync.py submit --prepared .istore-sync/prepared \
  --target istore-repo --fork CGG888/istore-repo --result-file .istore-sync/package-pr.json
PKG_PR=$(python3 -c 'import json; print(json.load(open(".istore-sync/package-pr.json")).get("pr_url") or "")')
python3 tools/istore-sync.py submit --prepared .istore-sync/prepared \
  --target openwrt-app-meta --fork CGG888/openwrt-app-meta \
  --package-pr-url "$PKG_PR" --result-file .istore-sync/meta-pr.json
```

人工提交同样只写 fork 分支、开上游 PR；没有 token 不会发请求。结果 JSON 中 `status` 为 `created` / `updated` /
`existing`，或某目标已完全合入时的 `already_merged`。`submit --help` 可查看参数。`.istore-sync/` 是本地临时输出，
不入库。

## 7. 重跑、幂等与失败处理

| 情况 | 脚本行为 / 处理 |
|---|---|
| 同版本同内容、PR 仍开着 | 返回 `existing`，不新增提交，不重复开 PR |
| 上次提交后资产或元数据修正、同版本 PR 仍开着 | 在已有 fork 版本分支上追加提交并更新 PR（`updated`）；不会绕过正常 PR review |
| fork 分支已是新内容，但 PR 被人工关闭且未合并 | 拒绝：`already exists without an open PR`；先检查旧 PR/分支是否已被取代，不静默复用旧分支 |
| 上游 base 分支已包含这 6 个包的完全相同内容 | 包目标返回 `already_merged`，不重复提交；不能据此推断应用已在 iStore 上架 |
| 上游已有同路径但内容不同的包 | 永远拒绝覆写（`refusing to overwrite`）；软件包按不可变发布物处理，需人工判断版本/冲突 |
| 上游已有旧版包、本次是新的规范文件名 | 允许：PR 基于上游 `pending` 的实际树，只增新文件，不删旧版；旧包清理由上游流程负责 |
| `ISTORE_SYNC_TOKEN is empty` | 没配 secret 或 secret 名称不匹配；申请/配置后重跑 job |
| `does not exist` / `is not a fork of` / `must be a fork named` | fork 被删、改名或不是上游 fork；恢复正确 fork，别把 `--fork` 指向上游 |
| `HTTP 401` / `HTTP 403` | token 过期、撤销或权限不足；更新 secret/授权后重跑，不要打印 token 排错 |
| `release is not iStore-ready` / `internal metadata ... does not match` | 新 Release 缺规范资产或内部字段不符；看 job 日志，修复构建/version 后重新发版，不手改 `prepare` 清单绕过 |
| `changed after prepare` / unsafe path | 本地生成物被改动或清单异常；重新在空目录 prepare，不直接提交被改的树 |
| 第一个 PR 成功、第二个失败 | Release 留在公开态，软件包 PR 可保留；修好 token/权限等并重跑 job，第一目标返回 `existing`，随后重试元数据 |
| 上游请求修改或合并 | PR 由维护者审核合并；合并后如需清理 fork 旧分支，由维护者确认已合并后手工处理，脚本不会自动删分支 |

上游 `pending` 是临时集成分支，可能更新或重写；脚本每次读它的当前提交再派生，不把旧 fork 的分支强推到新的
`pending`。`force:false` 保护已有提交；发现分叉/权限冲突会报错而不是覆盖。整个机制不自动“修复”上游冲突，
更不保证 PR 会被合并：它保证的是**维护者显式选择加入时，版本会被校验后，以可审核的分支 PR 形式送达正确体系**。

> 最后更新：2026-12-22 04:48
