#!/usr/bin/env node
// ---------------------------------------------------------------------------
// wsl-agent —— 本地 WSL 编译/测试代理（①→②→③ 里的 ②）
//
// 设计原则（都是踩坑换来的）：
//   1. **参数一律走环境变量**，不在 shell 命令里拼路径 —— WSL 传参遇到空格/
//      引号会静默丢引号（`cp "/mnt/d/a b/x"` → `cp /mnt/d/a b/x`）；
//   2. **只绑 127.0.0.1 + token + 白名单动作**，arch 走枚举，产物名正则校验，
//      不做任意 shell 透传；
//   3. 每个任务记录"运行指纹"：任务号 / commit / 起止 / 耗时 / 退出码 /
//      错误分类（env|link|compile|test|other）/ 首个错误原文；
//   4. 日志落盘（--log-file），重启后仍能看到历史；SSE 断线自动重连。
//
// 端点（全部需 token）：
//   GET  /                     面板（状态/按钮/产物/历史/错误/日志）
//   GET  /events               SSE 实时流（日志 + 状态 + 产物）
//   GET  /status               JSON 状态（含 lastJob 指纹与最近 20 次历史）
//   GET  /errors?sha=x         JSON 某 commit 的错误集合（不带 sha 则=最近一次任务，保持兼容）
//   GET  /commits              JSON commit 归档列表（状态/错误数/产物，紧凑，给面板）
//   GET  /commit?sha=x         JSON 某 commit 的明细（含错误原文与完整产物列表）
//   GET  /tail?n=200           纯文本最近 N 行（给 agent 自己读，免人工复制）
//   GET  /artifacts            JSON 产物列表（名字/大小/时间/commit/Windows 路径）
//   GET  /artifact?name=x     下载单个产物（仅 dist/*.tar.gz）
//   POST /sync                 把 Windows 仓库同步进 WSL（tar 流，排除 .git/target）
//   POST /check | /test | /clean
//   POST /build {arch}         amd64|arm64|armv7|mipsel
//   POST /pull                 把 dist/*.tar.gz 拷回 Windows 目录
//   POST /stop                 结束当前任务的**进程组**（不记历史、不受"已有任务在跑"守卫阻挡）
//
// 落盘（都在 --win-repo 的 .tmp/ 下，除日志外都是整份覆盖写）：
//   wsl-agent.log             完整日志副本（攒批写 + 超 --log-max-mb 时保留尾部若干行）
//   wsl-agent-state.json      {version, jobSeq, history, watch} —— 重启后面板/任务号/自动门禁接得上
//   wsl-agent.lock            单实例锁（pid 存活则拒绝启动；--force 接管）
//
// 用法：node tools/dsh-wsl-agent/agent/wsl-agent.mjs [--port 18080] [--token xxx] [--distro Ubuntu]
//   **不给 --port 就按工作区路径派生**（同一工作区固定，占用时自动顺延；显式给了则不顺延）
//   **不给 --token 就持久化到 <repo>/.tmp/wsl-agent-token**，这样 URL 跨重启不变
//   [--token-file p] [--host 恒为 127.0.0.1]
//   [--auto|--no-auto] [--auto-on push|commit|manual]（缺省 push）[--auto-arch mipsel]（**给空串 = 只门禁不出包**）[--auto-interval ms] [--auto-ref github/main]
//   [--job-timeout s] [--idle-timeout s] [--kill-grace s]        （0 = 关闭）
//   [--log-max-mb n] [--log-keep-lines n] [--log-flush-ms ms] [--replay-lines n]
//   [--state-file p] [--lock-file p] [--no-lock] [--force]
// ---------------------------------------------------------------------------
import { spawn, execFileSync } from 'node:child_process';
import { createServer, request as httpRequest } from 'node:http';
import { request as httpsRequest, Agent as HttpsAgent } from 'node:https';
import { connect as netConnect } from 'node:net';
import { connect as tlsConnect } from 'node:tls';
import { randomBytes, createHash } from 'node:crypto';
import { appendFileSync, createWriteStream, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, statfsSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { userInfo, homedir } from 'node:os';
import { inflateRawSync } from 'node:zlib';
import { StringDecoder } from 'node:string_decoder';

const argv = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = argv.indexOf(name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};
const hasFlag = (name) => argv.includes(name);
/** 取数值参数；非法/负数一律退回默认值（`--job-timeout abc` 不能让超时变成 NaN）。 */
const numOf = (name, fallback) => {
  const v = Number(argOf(name, fallback));
  return Number.isFinite(v) && v >= 0 ? v : fallback;
};

// 端口默认**按工作区派生**（同一工作区每次同一个，不同工作区自然错开），
// 被占用时自动顺延；显式给了 --port 就完全按它来、不顺延（便于你固定）。
const PORT_ARG = argOf('--port', process.env.WSL_AGENT_PORT || null);
const PORT_EXPLICIT = PORT_ARG !== null && PORT_ARG !== '';
// ★ 非法端口必须**明确拒绝**：过去 `--port abc`/`--port 0` 会静默改用派生端口（提示却仍写"显式指定"），
// 而 `--port 70000`/`--port 1.5` 会让 `server.listen` **同步抛** ERR_SOCKET_BAD_PORT ——
// 抛点在 `server.on('error')` 覆盖范围之外，进程带着栈退出（审计 R23）。
if (PORT_EXPLICIT) {
  const p = Number(PORT_ARG);
  if (!Number.isInteger(p) || p < 1 || p > 65535) {
    console.error(`--port 非法：${JSON.stringify(PORT_ARG)}（需要 1..65535 的整数）`);
    process.exit(2);
  }
}
let PORT = PORT_EXPLICIT ? Number(PORT_ARG) : 0; // 0 = 启动时派生
const HOST = '127.0.0.1';
const DISTRO = argOf('--distro', process.env.WSL_DISTRO || 'Ubuntu');
const WIN_REPO = argOf('--win-repo', process.env.WIN_REPO || process.cwd());
const WSL_HOME_REPO = argOf('--wsl-repo', process.env.WSL_REPO || 'omni-build'); // 相对 $HOME
const PULL_DIR = argOf('--pull-dir', process.env.WSL_AGENT_PULL_DIR || join(WIN_REPO, '.tmp', 'artifacts'));
/** 远端 dist/ 保留最近几个产物（按时间删旧）。0 = 不限制。 */
const KEEP_ARTIFACTS = numOf('--keep-artifacts', process.env.WSL_AGENT_KEEP_ARTIFACTS || 5);
/** 门禁里 test 的策略：always / product（默认，只有进产物的改动才测）/ never。 */
const GATE_TEST_ARG = String(argOf('--gate-test', process.env.WSL_AGENT_GATE_TEST || 'product')).toLowerCase();
const GATE_TEST = ['always', 'product', 'never'].includes(GATE_TEST_ARG) ? GATE_TEST_ARG : 'product';
const LOG_FILE = argOf('--log-file', process.env.WSL_AGENT_LOG || join(WIN_REPO, '.tmp', 'wsl-agent.log'));
const STATE_FILE = argOf('--state-file', process.env.WSL_AGENT_STATE || join(WIN_REPO, '.tmp', 'wsl-agent-state.json'));
const LOCK_FILE = argOf('--lock-file', process.env.WSL_AGENT_LOCK || join(WIN_REPO, '.tmp', 'wsl-agent.lock'));
const TOKEN_FILE = argOf('--token-file', process.env.WSL_AGENT_TOKEN_FILE || join(WIN_REPO, '.tmp', 'wsl-agent-token'));
const WSL_EXE = process.env.WSL_EXE || `${process.env.SystemRoot}\\System32\\wsl.exe`;
// 工作区标识：派生端口与"同一工作区"判定都用它（大小写与斜杠差异不该产生两个服务）
const WS_KEY = String(WIN_REPO).replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
/** token 落盘：这样**任何对话/工具**都能用同一个 URL 调用，而不是每次启动换一个随机串。
 *  落盘失败也要能跑（退回随机串），不能让诊断工具因为写不了文件就起不来。 */
function readOrCreateToken() {
  try {
    if (existsSync(TOKEN_FILE)) {
      const t = readFileSync(TOKEN_FILE, 'utf8').trim();
      if (t) return t;
    }
    const t = randomBytes(16).toString('hex');
    mkdirSync(dirname(TOKEN_FILE), { recursive: true });
    writeFileSync(TOKEN_FILE, `${t}\n`, { encoding: 'utf8', mode: 0o600 });
    return t;
  } catch {
    return randomBytes(16).toString('hex');
  }
}
const TOKEN = argOf('--token', process.env.WSL_AGENT_TOKEN || '') || readOrCreateToken();
const urlWithToken = () => `http://${HOST}:${PORT}/?token=${TOKEN}`;
/** FNV-1a：按工作区路径派生稳定端口，占用时再顺延。 */
function hashPort(seed) {
  let h = 2166136261;
  for (const ch of String(seed)) { h ^= ch.charCodeAt(0); h = Math.imul(h, 16777619); }
  return 18110 + (Math.abs(h) % 800);
}

// 限制（秒，0 = 关闭该项）。
const JOB_TIMEOUT_MS = numOf('--job-timeout', process.env.WSL_AGENT_JOB_TIMEOUT || 1800) * 1000;
const IDLE_TIMEOUT_MS = numOf('--idle-timeout', process.env.WSL_AGENT_IDLE_TIMEOUT || 600) * 1000;
// 发出杀进程组后，等它自然退出多久；超时则连 wsl.exe 一起杀并强制结算。
const KILL_GRACE_MS = numOf('--kill-grace', process.env.WSL_AGENT_KILL_GRACE || 8) * 1000;
const LOG_MAX_BYTES = numOf('--log-max-mb', process.env.WSL_AGENT_LOG_MAX_MB || 5) * 1024 * 1024;
const LOG_KEEP_LINES = numOf('--log-keep-lines', process.env.WSL_AGENT_LOG_KEEP_LINES || 2000);
const LOG_FLUSH_MS = numOf('--log-flush-ms', process.env.WSL_AGENT_LOG_FLUSH_MS || 200);
const REPLAY_LINES = numOf('--replay-lines', process.env.WSL_AGENT_REPLAY_LINES || 200);
// 产物下载的"无进展"上限：客户端保持连接却不再读时，pipe 背压会卡住 cat，
// wsl.exe 会一直挂着（实测见过 7 个 `exec cat` 就这样僵在那里）。0 = 不设。
const STREAM_TIMEOUT_MS = numOf('--artifact-timeout', process.env.WSL_AGENT_ARTIFACT_TIMEOUT || 120) * 1000;
const STATE_VERSION = 1;

// 自动构建门禁。**触发方式可配**（--auto-on）：
//   push   —— 只有 push 推进远端跟踪引用、且本地正处在该提交上才跑（默认）
//   commit —— 本地 HEAD 一变就跑（改文件不算，commit 算）
//   manual —— 什么都不自动触发，只靠面板的"本地门禁"按钮
// 之所以要有 commit/manual：典型用法是**先在本地把门禁和编译跑通，通过了再 push**；
// 只留 push 一种会让"推之前先验一遍"变得没有手段。
// **CLI 优先于状态文件**：只有 CLI/ENV 都没表态时，才从上次落盘的状态恢复开关/架构/ref。
const DEFAULT_AUTO_REF = 'github/main';
const AUTO_MODES = ['push', 'commit', 'manual'];
// 门禁在"**从没设置过**架构"时的兜底。只在没表过态时才用：显式留空 = 只门禁不出包。
const DEFAULT_GATE_ARCH = argOf('--gate-arch', process.env.WSL_AGENT_GATE_ARCH || 'mipsel');
/** 逗号分隔的架构列表 → 只保留已知架构。打错字不许静默变成一条坏命令。 */
const KNOWN_ARCHES = ['amd64', 'arm64', 'armv7', 'mipsel'];
const parseArchs = (v) => String(v || '').split(',').map((x) => x.trim()).filter((a) => KNOWN_ARCHES.includes(a));
/** 取"允许显式留空"的参数：**参数出现即算表过态**，返回 null 才表示没出现。
 *  argOf 的 `argv[i+1] ? … : fallback` 会把空串当假值吃掉，于是"一个架构都不勾"和
 *  "从没配过架构"在实现里无法区分 —— 设置页写着"一个都不勾 = 只门禁不出包"却照样出包。 */
const argSetOf = (name) => { const i = argv.indexOf(name); return i >= 0 ? (argv[i + 1] ?? '') : null; };
const AUTO_ENV = process.env.WSL_AGENT_AUTO === '1' ? true : process.env.WSL_AGENT_AUTO === '0' ? false : null;
const AUTO_FLAG = hasFlag('--auto') ? true : hasFlag('--no-auto') ? false : AUTO_ENV;
const AUTO_ARCH_RAW = argSetOf('--auto-arch');
const AUTO_ARCH_SET = AUTO_ARCH_RAW !== null || typeof process.env.WSL_AGENT_AUTO_ARCH === 'string';
const AUTO_ARCH_ARG = AUTO_ARCH_RAW !== null ? AUTO_ARCH_RAW : (process.env.WSL_AGENT_AUTO_ARCH ?? null);
const AUTO_REF_ARG = argOf('--auto-ref', process.env.WSL_AGENT_AUTO_REF || null);
const AUTO_MODE_ARG = argOf('--auto-on', process.env.WSL_AGENT_AUTO_ON || null);
const AUTO_POLL_MS = numOf('--auto-interval', process.env.WSL_AGENT_AUTO_INTERVAL || 15000);
// 周期状态广播。SSE 只在"事件发生的时刻"推数据，而**外部世界的变化不产生事件** ——
// 你在终端 / 另一个对话里 push 了、GitHub 上跑出了新 run，agent 一无所知，面板就一直停在
// 旧状态（"已推送"迟迟不亮 / 状态列的 run 链接不出来），非得手动刷新页面。这里每 REFRESH_MS
// 主动广播一次，把"外部变化"也纳进刷新节奏（status() 里的 git 查询全带缓存，开销可忽略）。
const REFRESH_MS = numOf('--refresh-interval', process.env.WSL_AGENT_REFRESH_INTERVAL || 10000);
/** 每 N 轮周期刷新顺带问一次 GitHub API（runs 缓存 60s，轮数×REFRESH_MS 与之对齐）。 */
const GH_REFRESH_EVERY = Math.max(1, Math.round(60000 / Math.max(2000, REFRESH_MS)));
/** 同时在跑的任务上限。默认 2：几个架构的 build 各有独立 target 目录，并行才真省时间；
 *  但 WSL1 高并发写文件会随机 ENOENT（见 AGENTS §7），所以不放开了跑。 */
const MAX_PARALLEL = Math.max(1, numOf('--max-parallel', process.env.WSL_AGENT_MAX_PARALLEL || 2));
/** 单次 cargo 的编译并发。build-arch-local.sh 里没有 CARGO_BUILD_JOBS（只有 mipsel 那份脚本有），
 *  所以这里显式给：并行扇出时按"同时几个 build"分摊，避免 2 个 build × 4 并发把 WSL1 写崩。 */
const CARGO_JOBS_TOTAL = Math.max(1, numOf('--cargo-jobs', process.env.WSL_AGENT_CARGO_JOBS || 4));
/** **二进制体积预算**（字节）。0 = 关闭这个守护（默认值，2026-12-27 按用户决定关闭
 *  amd64 体积预算；与 CI 的 `release.yml:SIZE_BUDGET_BYTES` 一致）。设正数时构建脚本打印的
 *  `==> 体积：N B` 超过它会把该 build 阶段判红（fail-fast 拦整轮，push-check 随之拦截）。 */
const SIZE_BUDGET_BYTES = numOf('--size-budget-bytes', process.env.WSL_AGENT_SIZE_BUDGET || 0);
/** 构建输出里的体积行（`build-arch-local.sh` / `build-mipsel-local.sh` 都打这个格式）。 */
const SIZE_LINE_RE = /==>\s*体积：\s*(\d+)\s*B/;
/** `.tmp/gh-logs/<run>/` 保留几个（按目录时间删旧）。每次回查都会落一份完整 job 日志，
 *  没有上限就是无界增长（审计 R10/E7）。0 = 不清理。 */
const GH_LOGS_KEEP = numOf('--keep-gh-logs', process.env.WSL_AGENT_KEEP_GH_LOGS || 10);
/** 单条日志行的**入库长度上限**：错误行会进 job/归档/状态文件/SSE，一条 1MB 的巨行能让
 *  `/status`（每 10s 广播）与状态落盘同时膨胀到 MB 级（审计 R14）。 */
const MAX_LINE_BYTES = numOf('--max-line-bytes', process.env.WSL_AGENT_MAX_LINE_BYTES || 4096);
const clipLine = (s) => {
  const t = String(s);
  return Buffer.byteLength(t) <= MAX_LINE_BYTES ? t : `${t.slice(0, MAX_LINE_BYTES)}…（已截断 ${Buffer.byteLength(t) - MAX_LINE_BYTES} B）`;
};
/** POST body 上限：两侧（agent 与插件）过去都是无上限 `body += c`，一个超大请求体就能吃光内存（审计 R30/A7）。
 *  本工具的 POST 都是小 JSON，256 KiB 足够。 */
const MAX_BODY_BYTES = numOf('--max-body-bytes', process.env.WSL_AGENT_MAX_BODY_BYTES || 262144);
/** `GH_LOG_CACHE` 条数上限（缓存整份报告文本，长时间回查多个 run 会无界增长，审计 R11）。 */
const GH_LOG_CACHE_MAX = 8;
// --- GitHub 访问通道（代理 / 镜像）-------------------------------------------
// 用户需求（2026-09-13）：① 本机 `127.0.0.1:10808` 可代理访问 GitHub；② 用 gh-proxy.com 这类
// 公共镜像加速；③ 关心"GitHub **API** 能不能走代理"。
// 实测结论（2026-09-13，本机；证据见 README「GitHub 访问通道」表）：
//   · **代理可用且安全**：10808 是 CONNECT 隧道（端到端 TLS），带 token 走它问 `/rate_limit`
//     返回 `5000/5000` + `x-oauth-scopes: gist, repo, workflow` —— 与直连逐字节同义。
//   · **镜像不能用于 API**：gh-proxy 系镜像会**剥掉 Authorization**、改用**它自己的 token** 打
//     GitHub（未认证请求也回 `core.limit=5000`）。于是私有库（本仓库）经镜像必然 404，
//     而"把我们的 token 交给第三方"毫无收益 —— 所以 **API 永不经过镜像**，镜像只服务
//     **公开下载**（Release/raw/archive/codeload/gist 这些 host）。
// 通道选择：mode=auto 时 API 先直连、失败退到本地代理；任何一个通道连续失败都会被记住 5 分钟，
// 免得每次调用都先白等一次超时（探测结果与耗时也一并落进 `/status.net` 与 `/doctor`）。
const GH_MODES = ['auto', 'direct', 'proxy', 'mirror'];
const GH_MODE_ARG = String(argOf('--gh-mode', process.env.WSL_AGENT_GH_MODE || 'auto')).toLowerCase();
const GH_MODE = GH_MODES.includes(GH_MODE_ARG) ? GH_MODE_ARG : 'auto';
/** 本地代理（Clash/V2Ray 之类）。**显式给空串 = 不用代理**，所以要用 argSetOf 语义
 *  （`argOf` 会把空串当"没给"从而回落默认值 → "关掉代理"永远关不掉）。 */
const GH_PROXY = String((argSetOf('--gh-proxy') ?? process.env.WSL_AGENT_GH_PROXY ?? 'http://127.0.0.1:10808')).trim().replace(/\/+$/, '');
/** 公共镜像根地址，只用于**公开下载**。默认 gh-proxy 主站（本机实测可用）；空串 = 不用镜像。 */
const GH_MIRROR = String((argSetOf('--gh-mirror') ?? process.env.WSL_AGENT_GH_MIRROR ?? 'https://gh-proxy.org/')).trim().replace(/\/+$/, '');
/** 面板「测试通道」要逐个试的候选镜像（逗号分隔）。默认 = gh-proxy 官方页给出的多区域节点。 */
const GH_MIRROR_NODES = String(argOf('--gh-mirror-nodes', process.env.WSL_AGENT_GH_MIRROR_NODES
  || 'https://gh-proxy.org/,https://cdn.gh-proxy.org/,https://axisnow.gh-proxy.org/,https://v4.gh-proxy.org/,https://v6.gh-proxy.org/,https://gh-proxy.com/,https://ghproxy.net/,https://ghfast.top/'))
  .split(',').map((s) => s.trim().replace(/\/+$/, '')).filter(isHttpUrl);
/** 单次 GitHub HTTP 请求的超时（秒）。比"任务超时"小得多：网络探测不该拖住门禁。 */
const GH_TIMEOUT_MS = numOf('--gh-timeout', process.env.WSL_AGENT_GH_TIMEOUT || 20) * 1000;
/** 是否把代理也导出到 **WSL 内的门禁命令**（cargo/rustup/git/SDK 下载都会读 https_proxy）。
 *  默认关：本机直连可用时不该给 cargo 加一跳。WSL1 与 Windows 共用网络栈，所以
 *  `127.0.0.1:<port>` 在 WSL 里指向的就是 Windows 侧的代理。 */
const GH_WSL_PROXY = hasFlag('--gh-wsl-proxy') || process.env.WSL_AGENT_GH_WSL_PROXY === '1';
/** 验收通过后**自动推送**（默认开；`--no-auto-push-on-accept` 关掉）。这次点击本身就是"同意推送"，
 *  之后仍由 pre-push 钩子兜底；失败**不回滚验收**，只发反馈让工作区去处理。 */
const AUTO_PUSH_ON_ACCEPT = hasFlag('--no-auto-push-on-accept') ? false
  : (hasFlag('--auto-push-on-accept') || process.env.WSL_AGENT_AUTO_PUSH_ON_ACCEPT !== '0');
/** 架构是否已被"明确表态"（命令行 / 环境 / 运行期 /watch / 状态文件恢复）。
 *  只有 false 时才允许回落到 DEFAULT_GATE_ARCH。 */
let archExplicit = AUTO_ARCH_SET;
const watch = {
  on: AUTO_FLAG === true,
  mode: AUTO_MODES.includes(AUTO_MODE_ARG) ? AUTO_MODE_ARG : 'push',
  arch: AUTO_ARCH_ARG || '',
  ref: AUTO_REF_ARG || DEFAULT_AUTO_REF,
  lastBuiltSha: '', // 已经门禁过的远端提交（落盘，重启不重复构建）
  lastAutoSha: '',
  lastAutoAt: '',
  warnedSha: '', // 只用于"远端动了但本地不在其上"的去重告警，不落盘
};

const ARCHES = ['amd64', 'arm64', 'armv7', 'mipsel'];
const TEST_SKIPS = [
  'epg_matcher::tests::test_match_channel',
  'epg_matcher::tests::test_normalize',
  'epg_xmltv::tests::ingest_filters_and_is_idempotent',
  'logo_store::tests::sanitize_keeps_safe_names_only',
  'logo_store::tests::upsert_and_list_registry',
];

/** 单引号 shell 引用（内含单引号走 `'\''`）：路径与命令一律走它 —— 双引号挡不住 `$( )`/反引号。
 *  **必须定义在这里**：下面 `WIN_Q` 在模块加载期就要用它（放后面会 TDZ 崩在启动路径上）。 */
const shq = (s) => `'${String(s).replace(/'/g, `'\\''`)}'`;

/** 会被拼进命令行的两个输入**先过白名单**，不合法就直接拒绝启动（fail-closed，不静默兜底）：
 *  · `--wsl-repo` 是 `$HOME/<wslRepo>` 的一段目录名 → 只允许字母数字与 `. _ -`，且不得含 `..`；
 *  · `--win-repo` 是 Windows 路径 → 只禁引号/换行/控制字符（空格、括号、`$` 都是合法路径字符）。 */
if (!/^[A-Za-z0-9._-]+$/.test(WSL_HOME_REPO) || WSL_HOME_REPO.includes('..')) {
  console.error(`--wsl-repo 非法：${JSON.stringify(WSL_HOME_REPO)}（只允许字母数字与 . _ -，且不能含 ..）`);
  process.exit(2);
}
if (!WIN_REPO || /[\r\n\0'"]/.test(WIN_REPO)) {
  console.error(`--win-repo 非法：${JSON.stringify(WIN_REPO)}（不得含引号/换行/控制字符；" 在 Windows 文件名里本就非法）`);
  process.exit(2);
}

/** 白名单里的 shell 片段。
 *
 * 注意：**不要依赖环境变量**——WSL 不会自动继承 Windows 侧 env（需要 WSLENV），
 * 所以 `$WSL_REPO` / `$WIN_REPO_WSL` / `$ARCH` 在 WSL 里都是空串
 * （表现为 `tar: : Cannot open`）。路径与参数一律在 Node 侧直接拼进命令。
 * ★ `$HOME` 需要展开（所以外层必须双引号），但 `${WSL_HOME_REPO}` 已过上面的白名单；
 *   Windows 侧路径改走单引号 `shq()`，双引号挡不住的字符在那里也炸不了。 */
const REPO_Q = `"$HOME/${WSL_HOME_REPO}"`;
const WIN_Q = shq(winPathToWsl(WIN_REPO));
// WSL 构建副本里没有 .git（sync 排除了它），`git rev-parse` 必然失败 → 产物名会退化成
// `…-local-dev`，两次不同 commit 的编译同名互相覆盖。这里把 HEAD 直接注入构建命令。
const buildCmd = (arch) =>
  `cd ${REPO_Q} && OMNI_BUILD_COMMIT=${commitInfo().sha} bash packaging/build-arch-local.sh "${arch}"`;
const SHELL = {
  // `.tmp` 必须排除：它是本仓库的草稿区，而且 **agent 自己的 log / state / 产物回拉目录都在里面** ——
  // sync 期间它一直在变，GNU tar 会报 "file changed as we read it" 并 **exit 1**，
  // 于是 `&&` 之后的 check/build 全部不执行，门禁被无故判红（实测 #55/#56 就是这么红的：
  // 文档提交 2.8s 就 "失败"，日志里只有这一行）。
  sync: `mkdir -p ${REPO_Q} && tar -C ${WIN_Q} --exclude=.git --exclude=target --exclude=.tmp -czf /tmp/omni-sync.tgz . && tar -xzf /tmp/omni-sync.tgz -C ${REPO_Q} && echo synced`,
  check: `cd ${REPO_Q} && cargo check --workspace --all-targets --locked`,
  test: `cd ${REPO_Q} && cargo test --workspace --locked --exclude omni_qos_engine -- ${TEST_SKIPS.map((s) => `--skip ${s}`).join(' ')}`,
  // 注意：clean 只清编译缓存，**不得**删 dist —— 否则已构建的产物被"清理"掉
  clean: `cd ${REPO_Q} && cargo clean && echo "cleaned (dist 保留)"`,
  pull: `ls ${REPO_Q}/dist/*.tar.gz 2>/dev/null || true`,
};

// --- 进程组：精确终止 ------------------------------------------------------
// 原实现用 `pkill -f "cargo|rustc|…"` 停任务 —— 那是**按名字连坐**：同一发行版里
// 用户自己的 rust-analyzer / 另一个终端里的 cargo 也会被一起杀掉。
// 改成：每条任务用 `setsid` 起自己的进程组，组长 PID 落盘；停止/超时只杀这一个组。
// `setsid` 非组长时会直接 setsid() 而不 fork，所以 `$!` 就是新组的 PGID。
const PID_DIR = '/tmp/omni-wsl-agent';
const pidFileOf = (id) => `${PID_DIR}/job-${id}.pid`;
// （`shq` 已在文件上方定义 —— 它要被模块加载期的 WIN_Q 用到，不能再放这里）
const groupCmd = (id, cmd) => `mkdir -p ${PID_DIR}; setsid bash -c ${shq(cmd)} & echo $! > ${pidFileOf(id)}; wait $!`;
const killGroupCmd = (id) => {
  const f = pidFileOf(id);
  return `if [ -s ${f} ]; then PG=$(cat ${f}); kill -TERM -$PG 2>/dev/null; sleep 1; kill -KILL -$PG 2>/dev/null; ` +
    `echo "已终止进程组 $PG"; else echo "无 pidfile（${f}），该任务可能未起来"; fi`;
};

// 只认"真错误"行：早期版本用宽泛的 /error/ 会把 `unused import: \`error\``、
// `Level::ERROR =>`、`use tracing::{…, error}` 这类**警告/标识符**误判成错误。
const ERROR_LINE_RE =
  /(^error\b|^error\[E\d+\]|error\[E\d+\]|fatal error|cannot find -l|undefined reference|ld returned|collect2: error|No such file or directory|Exec format error|test result: FAILED|panicked at|failed to (compile|run|execute|write)|could not compile|cannot execute binary|Missing manifest)/i;
// rustc/cargo 的"非错误"噪声行（警告正文、源码摘录、note/help、位置指针）
const NOISE_LINE_RE = /^(warning|note|help|-->|\||=|\d+\s*\||\s*\^)/i;

/** 错误分类：env(WSL/工具链环境) | link(链接) | compile(编译) | test(测试) | other */
function classifyError(line) {
  if (/Exec format error|cannot execute binary|Missing manifest|EACCES|rustup|No space left|inode|WSL|no such distro/i.test(line)) return 'env';
  if (/cannot find crt|crt1\.o|crti\.o|crtn\.o|-lunwind|cannot find -l|collect2|ld returned|link-self-contained|sysroot|rcgu\.bc|\.o: No such file/i.test(line)) return 'link';
  if (/error\[E\d+\]|could not compile|cannot find (value|type|function)|mismatched types/i.test(line)) return 'compile';
  if (/test failed|panicked at|assertion .*failed|FAILED\.|test result: FAILED/i.test(line)) return 'test';
  return 'other';
}

const BUFFER_MAX = 3000;
const HISTORY_MAX = 20;
const COMMIT_MAX = 50; // 归档保留的 commit 数（面板"按 commit"卡的数据窗口）
const buffer = [];
const clients = new Set();
const history = [];
/** 正在跑的任务（可能同时有好几个 —— 门禁的 build <arch> 是并行扇出）。
 *  原来是单个 `current`，那样"一个任务"和"一次门禁"被绑死，谁也并不起来。 */
const activeJobs = new Map();
/** 正在跑的流水线（把若干阶段按"组间串行、组内并行"编排）。 */
let currentRun = null;
let runSeq = 0;
const activeCount = () => activeJobs.size;
const firstActive = () => activeJobs.values().next().value || null;
let jobSeq = 0;
let artifacts = [];
/** commit 归档：短 sha → {状态/错误/产物/推送标记}。任务号只是流水，commit 才是回查的钥匙。 */
let commitArchive = new Map();

// --- 工具函数 -------------------------------------------------------------
const now = () => new Date().toLocaleTimeString('zh-CN', { hour12: false });

function winPathToWsl(p) {
  const m = /^([A-Za-z]):[\\/](.*)$/.exec(p);
  if (!m) return p.replace(/\\/g, '/');
  return `/mnt/${m[1].toLowerCase()}/${m[2].replace(/\\/g, '/')}`;
}

/** HEAD 信息。**不做时间窗缓存**：那是错的 —— 连续轮询/刚 commit 完立刻
 *  查状态时，时间窗会让 `/status.commit` 停在上一拍（面板据此说"纯文档"而实际是代码改动，
 *  门禁判断被带偏；实测连续请求会成片滞后）。一次 status() 里只取一次即可（见 status()）。
 *  ★ 一次 fork 就够（2026-09-13）：原来是 3 条 git（sha/subject/branch）≈ 200–600ms，而
 *  `/status` 每次广播都要调它 —— 改成一条 `log -1 --format` 全拿回来，分支名从 `%D` 里解。 */
function commitInfo() {
  let out;
  try {
    // `%x00` = NUL 分隔：主题里带空格/竖线也不会切错字段
    const raw = execFileSync('git', ['-C', WIN_REPO, 'log', '-1', '--format=%h%x00%s%x00%D'], { encoding: 'utf8' });
    const [sha = '?', subject = '', deco = ''] = raw.replace(/\r?\n$/, '').split('\u0000');
    // `%D` 形如 `HEAD -> main, github/main, tag: v0.1.4`；detached 时没有 `HEAD -> x`
    const branch = (/HEAD -> ([^,]+)/.exec(deco) || [])[1] || (sha !== '?' ? 'HEAD' : '?');
    out = { sha: sha || '?', subject: subject || '', branch: branch.trim() };
  } catch (err) {
    out = { sha: '?', subject: `git 读取失败：${String(err.message).split('\n')[0]}`, branch: '?' };
  }
  return out;
}

/** 解析一个 ref 到 commit sha；解析不到（例如远端跟踪引用还没建立）返回 null。
 *  **不能看输出判断成败**：`git rev-parse <不存在的 ref>` 会把 ref 名原样打到 stdout
 *  并以非 0 退出（实测），所以只认异常与形状校验。
 *  ★ **必须缓存**（2026-09-13 卡顿事故）：本函数一次 fork 一个 git 进程（Windows 上 70–220ms），
 *  而 `commitList()` 会对**每一行归档**（最多 50 行）问一次 —— 于是每次 `/status` 要 fork 50 次 git，
 *  单线程事件循环被堵 3–11 秒；侧栏每 2.5s 轮询一次 `/status`，请求层层堆积 →
 *  "点按钮半天没反应"（实测 /status 3618–10831ms）。
 *  ★ 缓存口径**只认 sha 形态的入参**（7–40 位十六进制）：sha 的含义永远不变，缓存绝对安全。
 *  **符号引用（HEAD / 分支 / tag）一律不缓存** —— 它们会移动，而"刚 commit 完立刻查"正是
 *  门禁最依赖的时序（同 `commitInfo()` 注释里那条"不做时间窗缓存"的铁律；加 TTL 的版本
 *  曾让 `/status.commit.kind` 停在上一拍，判错改动类型）。 */
const revCache = new Map(); // sha 形态 → 全 sha
const REV_CACHE_MAX = 600;
function gitRev(ref) {
  const key = String(ref);
  const cacheable = /^[0-9a-f]{7,40}$/i.test(key);
  if (cacheable && revCache.has(key)) return revCache.get(key);
  let sha = null;
  try {
    const out = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', '--verify', '--quiet', `${ref}^{commit}`], { encoding: 'utf8' }).trim();
    if (/^[0-9a-f]{40}$/.test(out)) sha = out;
  } catch { /* 解析不到就是 null */ }
  // 只缓存**成功**结果：失败（例如刚 push 完远端引用还没 fetch 到）必须能重试出来
  if (sha && cacheable) {
    revCache.set(key, sha);
    while (revCache.size > REV_CACHE_MAX) revCache.delete(revCache.keys().next().value);
  }
  return sha;
}

// --- 改动分类：纯文档 / 文档+代码 / 纯代码 -----------------------------------
/** "文档路径"刻意与 GitHub CI **收窄触发条件前**的 paths-ignore 完全一致
 *  （`179f353` 之前的 ci.yml：`*.md` / `**\/*.md` / `docs\/**` / `tasks\/**`）——
 *  这样"本地要不要门禁"和"当年 GitHub 要不要跑 CI"用的是同一把尺子，不会各说各话。 */
const isDocPath = (p) => /\.md$/i.test(p) || /^(docs|tasks)\//i.test(p);
/** "工具路径"：**不参与产物构建**的开发侧文件。改这些不会让路由器上的二进制变样，
 *  所以跑门禁（证明仓库还能编）就够，**不需要实体机验收** —— 逼人在路由器上重测一遍
 *  与上一版完全相同的二进制没有意义。注意 `packaging/**` 与 Rust 源码**不在此列**（它们进产物）。
 *  `.gitea/**` 与 `.github/**` 同理：Gitea 镜像仓库的 CI 配置，同样不进产物。 */
const isToolPath = (p) => /^(tools|\.githooks|\.github|\.gitea|\.claude)\//i.test(p) || /^\.git(ignore|attributes)$/i.test(p);
const KIND_LABEL = { docs: '纯文档', tools: '工具改动', mixed: '文档+代码', code: '纯代码', unknown: '未知' };
const kindLabel = (k) => KIND_LABEL[k] || KIND_LABEL.unknown;

/** 分类结果按 `from..to` 缓存：/status 每次广播都要显示类型，不能每广播都去 fork git。 */
const clsCache = new Map();
function classifyFiles(files) {
  const list = (files || []).filter(Boolean);
  if (!list.length) return { kind: 'unknown', files: 0, docsCount: 0, toolsCount: 0, productCount: 0, sample: [] };
  const docs = list.filter(isDocPath).length;
  const tools = list.filter((p) => !isDocPath(p) && isToolPath(p)).length;
  const product = list.length - docs - tools;
  // 只要有"进产物"的文件，就必须门禁 + 实体机验收；否则看是不是纯文档。
  const kind = product > 0 ? (docs > 0 ? 'mixed' : 'code') : (tools > 0 ? 'tools' : 'docs');
  return { kind, files: list.length, docsCount: docs, toolsCount: tools, productCount: product, sample: list.slice(0, 4) };
}
const gitNames = (args) => {
  try {
    // `-c core.quotepath=false`：否则 git 会把非 ASCII 路径**转义并加引号**
    // （`"tasks/docs/\347\273\217…md"`），于是路径既不以 .md 结尾也不以 tasks/ 开头，
    // 中文名的文档会**全部被判成代码** —— 本仓库的文档恰好全是中文名。
    const out = execFileSync('git', ['-C', WIN_REPO, '-c', 'core.quotepath=false', ...args], { encoding: 'utf8' });
    // 即便关了 quotepath，含引号/控制字符的路径仍会被整段加引号，这里再剥一层。
    return out.split('\n').map((s) => s.trim()).filter(Boolean)
      .map((s) => (s.length > 1 && s.startsWith('"') && s.endsWith('"') ? s.slice(1, -1) : s));
  } catch { return null; }
};
/** 提交改动分类。`from` 给了就按 **from..to 这个区间**判 —— 门禁的单位是"自上次已门禁以来改了什么"，
 *  不是单个提交：只看 HEAD 会漏掉"先提一个代码提交、紧接着提一个文档提交"（那时 HEAD 是纯文档，
 *  但那个代码提交从未门禁过）。`from` 不是祖先（或解析不到）时自动退回单提交判定。 */
function classifyChange(to, from) {
  const key = (from ? from + '..' : '') + to;
  const hit = clsCache.get(key);
  if (hit) return hit;
  const range = (from && to && from !== to) ? gitNames(['diff', '--name-only', from + '..' + to]) : null;
  // 区间**为空**时不能判成"未知"：`--amend` 只改提交信息时树完全一样，diff 是空的，
  // 而"未知"会保守到连包一起打（实测：改一次提交信息就白跑一轮 build）。
  // 空区间退回**单提交**口径；diff 本身失败（null）也退回，行为与原来一致。
  const files = (range && range.length) ? range : gitNames(['show', '--name-only', '--pretty=format:', to]);
  const cls = classifyFiles(files);
  cls.to = to; cls.from = from || '';
  if (clsCache.size > 64) clsCache.clear(); // 粗粒度上限足够：活跃的只有最近几个 sha
  clsCache.set(key, cls);
  return cls;
}

/** 工作树是否干净（用于"这次构建的东西是不是提交内容"的判定）。 */
function treeClean() {
  try {
    return execFileSync('git', ['-C', WIN_REPO, 'status', '--porcelain'], { encoding: 'utf8' }).trim() === '';
  } catch { return false; }
}

// --- 实体机验收（推送前的最后一道门）----------------------------------------
/** 验收状态机：none（还没出包/没验收）→ pending（包已就绪，等人在实体机上试）
 *  → passed（通过，允许推送）/ failed（打回，禁止推送，修完新 commit 重走）。
 *  结论存在 commit 归档里（跨重启存活），**面板、AI、pre-push 钩子读的是同一份**。 */
const ACCEPT_STATES = ['none', 'pending', 'passed', 'failed'];
const blankAcceptance = () => ({
  state: 'none', at: '', by: '', note: '', reason: '', device: '', firmware: '',
  checks: {}, artifacts: [], dirty: false,
  // 验收通过后自动推送的结果（`{ok, blocked, at, ref, summary, fp}`；未推过为 null）
  push: null,
});
const sameArtifactSet = (a, b) => JSON.stringify(a || []) === JSON.stringify(b || []);

/** 产物名 → 里面嵌的 commit 短 sha（实测形如 `<pkg>-<ver>-local-<sha7>-openwrt-<arch>.tar.gz`）。 */
const artifactSha = (name) => shaKey((SHA_IN_NAME_RE.exec(String(name || '')) || [])[1]);

/** **删除许可**（用户口径 2026-09-13）：只有**已通过实体机验收**的提交，其产物才允许被删。
 *  产物就是"我验收过的那个包"的实证：还没验收就把它删掉，等于把待验收这件事抹掉。
 *  fail-closed：名字里没有 sha / 没有归档 / 有归档但状态不是 `passed` → 都不许删，
 *  并给出**可以直接显示给人**的原因（面板据此把删除按钮置灰、清理弹窗据此列出"跳过"）。
 *  ⚠ 远端「保留最近 N 个」（`--keep-artifacts`）**不是**用户删除：它保的是磁盘，
 *    走 `pruneRemoteArtifacts()`，不受本许可限制（本地产物仍在，验收照样能继续）。 */
function artifactLicence(name) {
  const sha = artifactSha(name);
  // 名字里没有 commit 短 sha = 与任何验收都无关（手动塞进 dist/ 的包、测试夹具留下的文件）
  // → 不是验收对象，**可以直接删**（否则这类文件会在列表里灰着删不掉，永远清不掉）。
  if (!sha) return { ok: true, sha: '', state: 'unlinked', exempt: true, reason: '产物名里没有 commit 短 sha：不与任何验收关联，可直接删' };
  // 有 sha 但归档里没有这条：不是本插件门禁出的包（谁手放的、或归档被裁剪），**说不出它的来路** → fail-closed
  const r = commitArchive.get(sha);
  if (!r) return { ok: false, sha, state: 'none', reason: `没有 ${sha} 的验收归档（不是本插件门禁出的包，或归档已被裁剪）：来路说不清，先别删` };
  // ★ **免验收的提交不受本许可约束**（用户口径 2026-09-13）：纯文档 / 工具改动根本不做实体机验收
  //   （`settleAcceptance` 对这两类直接 return），所以它们的产物**没有"待验收"这回事** ——
  //   拿"已通过验收"当删除前提会让这些包永远删不掉（实测：dist/ 里堆着 e4acd7d[docs]、19c0aa2[tools]
  //   之类名字的包，全都灰着删除按钮）。它们的二进制与上一版逐字节等同，删掉不需要任何验收。
  if (r.kind === 'docs' || r.kind === 'tools') {
    return { ok: true, sha, state: 'exempt', exempt: true, reason: `${kindLabel(r.kind)}：免实体机验收，产物可直接删` };
  }
  const a = r.acceptance || blankAcceptance();
  // ★ **门禁没过的提交是死胡同**（用户口径 2026-09-13）：规则是"再提一个新提交修正后重推"，
  //   这个提交既不会被推、也不需要验收 —— 它的产物不是验收对象，所以不受删除许可约束。
  //   （已通过验收的不受影响：那说明门禁早就过了，只是之后手动跑了别的任务。）
  const eff = r.gateStatus || r.status || 'none';
  if (eff !== 'pass' && a.state !== 'passed') {
    const why = (eff === 'fail' || eff === 'stopped') ? `门禁未通过（${eff}）` : `还没有门禁记录（${eff}）`;
    return { ok: true, sha, state: 'nogate', exempt: true, reason: `${why}：这类提交由新提交修正后重推，不需要验收，产物可直接删` };
  }
  if (a.state === 'passed') return { ok: true, sha, state: a.state, reason: `已通过实体机验收${a.at ? '（' + a.at + '）' : ''}` };
  if (a.state === 'pending') return { ok: false, sha, state: a.state, reason: '还在待验收：验收通过后才能删（它就是验收的对象）' };
  if (a.state === 'failed') return { ok: false, sha, state: a.state, reason: '实体机验收未通过：先修完重出包，再删旧的' };
  return { ok: false, sha, state: a.state, reason: '还没有验收记录：验收通过后才能删' };
}

/** 列表里**每一行**的删除许可都现算一次：必须在 `linkArtifacts()` **之后**调用 ——
 *  名字里带的新 sha 的归档行是它刚建出来的，先算许可会把"有归档（免验收/门禁未过）"误判成"没有归档"，
 *  于是面板上的删除按钮会灰着（实测：e2e 里新放的包第一次刷新就拿到"没有归档"）。 */
function applyArtifactLicences() {
  for (const a of artifacts) a.del = artifactLicence(a.name);
}

/** 某个 sha 对应的、**现在还在产物列表里**的产物快照（按名字排序，便于比较）。
 *  ★ 列表是「远端 ∪ 本地」：远端那份被保留策略轮转掉、而本地还留着时，快照照样成立 ——
 *  否则"验收过的包"会因为一次远端清理就凭空失去依据（`/accept` 会拒收空快照）。 */
const artifactSnapshot = (k) => artifacts
  .filter((a) => artifactSha(a.name) === k)
  .map((a) => ({ name: a.name, size: a.size }))
  .sort((a, b) => String(a.name).localeCompare(String(b.name)));

/** 任务结束后决定验收状态。成功的门禁/出包 → 进入"待验收"并记下产物快照。
 *  同一批产物、干净树、且已经验收通过过 → 保持通过（no-op 重跑不该逼人再验一次）。
 *  **工具改动不进验收**：它的产物与上一版二进制等同，逼人重测没有意义。 */
function settleAcceptance(job) {
  const k = shaKey(job.commit);
  const r = k ? commitArchive.get(k) : null;
  if (!r) return;
  if (job.exitCode === 0 && /check/.test(job.action)) r.checked = true; // 门禁真的跑过并通过
  if (r.kind === 'docs' || r.kind === 'tools') return; // 免验收的两类：不生成待验收
  // ★ **门禁没过的提交不进待验收**（用户口径 2026-09-13）：它的处置是"再提一个新提交修正后重推"，
  //   既不会被推、也不需要验收 —— 而"待验收"会把删除按钮锁死（没验收通过就不许删），
  //   于是 dist/ 里堆着一批永远不会被验的死包。这里把非 pass 的裁决记成 state=none（保留产物快照，
  //   便于面板显示"为什么不用验"），**已 passed 的结论不动**（那是人工结论，不该被后续失败任务抹掉）。
  const eff = r.gateStatus || r.status || 'none';
  if (eff !== 'pass') {
    const a0 = r.acceptance || blankAcceptance();
    if (a0.state !== 'passed') {
      const snap0 = artifactSnapshot(k);
      r.acceptance = {
        ...blankAcceptance(), state: 'none', artifacts: snap0, dirty: !!r.dirty,
        note: `门禁结论 ${eff}：由新提交修正后重推，本提交不需要验收`,
      };
      push(`[验收] ${k} 门禁结论 ${eff} → 不进入待验收（修正请提新提交；其产物不再受删除许可约束）`, 'warn');
      saveState();
    }
    return;
  }
  const snap = artifactSnapshot(k);
  if (!snap.length) return; // 这一轮没出包（只门禁）→ 没什么可验收的
  r.dirty = !!job.dirtyAtStart;
  const a = r.acceptance || blankAcceptance();
  if (a.state === 'passed' && sameArtifactSet(a.artifacts, snap) && !r.dirty) return;
  r.acceptance = { ...blankAcceptance(), state: 'pending', artifacts: snap, dirty: r.dirty };
  push(`[验收] ${k} 产物就绪（${snap.length} 个）→ 待实体机验收`
    + (r.dirty ? '（⚠ 构建时工作树是脏的：这个包不是该提交的内容，不能作为验收依据）' : ''), r.dirty ? 'warn' : 'ok');
  saveState();
}

/** 能不能推送这个 sha —— **唯一判定入口**（面板、AI、pre-push 钩子共用同一套结论）。
 *  fail-closed：任何一项说不清，就不许推。
 *  ★ `sha` 可以是 ref / tag / 缩写：**先剥到 commit** —— annotated tag 的 push 会把 tag 对象 sha
 *  传进来，`git show` 还会输出 `tag v0.1.4`/`Tagger: …` 被当成源码路径，于是判成"没有门禁记录"（审计 F2）。 */
function pushReadiness(sha, fullHint) {
  // ★ 归档行里已经存了**全 sha**（`r.fullSha`），别再去 fork 一次 `git rev-parse` 解析它 ——
  //   `commitList()` 会对每行调本函数，一次 fork 就是 70–220ms × 50 行（卡顿事故根因）。
  const hint = /^[0-9a-f]{40}$/i.test(String(fullHint || '')) ? String(fullHint) : '';
  const k = shaKey(hint || gitRev(sha) || sha);
  if (!k) return { ok: false, sha: k, state: 'none', reason: '拿不到提交 sha' };
  const r = commitArchive.get(k);
  if (!r) {
    // 没有归档记录：**现场判一次类型**。"纯文档可以直接推"不能因为"agent 还没见过这个提交"
    // 就被拦下 —— 尤其是钩子会逐个校验推送范围内的每个提交，一批文档提交里只有末端会有记录。
    const cls = classifyChange(k);
    if (cls.kind === 'docs') return { ok: true, sha: k, kind: 'docs', state: 'none', reason: '纯文档提交：免门禁、免验收' };
    if (cls.kind === 'tools') {
      // 工具改动没有自己的门禁记录时，看**末端**（HEAD）的门禁结论：它证明这批工具改动落在
      // 一个能编过的树上。这样"一气提交好几个工具提交、只门禁了末端"也能正常推。
      const headRec = commitArchive.get(shaKey(gitRev('HEAD') || ''));
      if (headRec && headRec.checked && (headRec.gateStatus || headRec.status) === 'pass') {
        return { ok: true, sha: k, kind: 'tools', state: 'none', reason: '工具改动（不进产物）：末端提交门禁已通过，免实体机验收' };
      }
      return { ok: false, sha: k, kind: 'tools', state: 'none', reason: '工具改动还没有门禁记录：先跑一次门禁（面板「本地门禁」）' };
    }
    return { ok: false, sha: k, kind: cls.kind, state: 'none', reason: '这个提交没有归档记录：先在本地跑一次门禁（面板「本地门禁」）' };
  }
  const acc = r.acceptance || blankAcceptance();
  const base = { sha: k, kind: r.kind, state: acc.state, acceptance: acc };
  if (r.kind === 'docs') return { ...base, ok: true, reason: '纯文档提交：免门禁、免验收' };
  // ★ 红线看的是**整条门禁流水线的裁决**（`gateStatus`），而不是"最近一次任务"（`status`）：
  // 否则 test 失败之后手动点一次 cargo check（exit 0）就能把这个提交翻回 pass 并放行（审计 B2）。
  const eff = r.gateStatus || r.status;
  if (!r.checked) return { ...base, ok: false, reason: '还没在这个提交上跑通过门禁（cargo check）' };
  if (eff !== 'pass') {
    return { ...base, ok: false, reason: `这个提交的门禁结论是「${eff}」（失败/已停止）：先修好再验`
      + (r.gateStatus && r.status !== r.gateStatus ? `（最近一次任务「${r.status}」不改这个结论）` : '') };
  }
  // 工具改动：门禁过了就能推，不需要实体机验收（它的产物与上一版二进制等同）
  if (r.kind === 'tools') return { ...base, ok: true, reason: '工具改动（不进产物）：门禁已通过，免实体机验收' };
  if (r.dirty) return { ...base, ok: false, reason: '构建时工作树是脏的：无法确认验收的就是提交内容（先提交，再在干净树上重跑门禁）' };
  if (acc.state === 'pending') return { ...base, ok: false, reason: '产物已就绪但还没做实体机验收（面板「验收」卡片）' };
  if (acc.state === 'failed') return { ...base, ok: false, reason: '实体机验收未通过：' + (acc.reason || '未填原因') };
  if (acc.state !== 'passed') return { ...base, ok: false, reason: '还没有实体机验收记录' };
  if (!(acc.artifacts || []).length) return { ...base, ok: false, reason: '验收记录里没有任何产物快照（没有可测的包）' };
  return { ...base, ok: true, reason: `门禁通过 + 实体机验收通过（${acc.at}${acc.by ? '，' + acc.by : ''}）`, artifacts: acc.artifacts };
}

/** **推送范围**判定：`from..to` 里的每个提交都要满足推送前置（纯文档自动放行）。
 *  为什么需要它：钩子过去在"提交数 > 20"或新分支时**只校验末端** —— 于是
 *  "19 个文档提交 + 1 个没门禁的代码提交 + 末端文档"能整批过关（审计 B5/A5）。
 *  这里逐个提交按**类型**判（docs 免判、其余走 pushReadiness），第一个不满足的**点名**返回。 */
function pushReadinessRange(from, to) {
  const range = { from: shaKey(from), to: shaKey(to), commits: 0 };
  const revs = gitNames(['rev-list', `${from}..${to}`]);
  if (revs === null) {
    return { ok: false, sha: shaKey(to), state: 'none', reason: `解析不了推送范围 ${range.from}..${range.to}（先 git fetch）`, range };
  }
  range.commits = revs.length;
  if (!revs.length) return { ...pushReadiness(to), range };
  if (revs.length > 200) {
    return { ok: false, sha: shaKey(to), state: 'none', reason: `推送范围太大（${revs.length} 个提交）：请分批推（一次 ≤ 200）`, range };
  }
  // `rev-list` 是**最新在前**：一个提交若被"同一批里更新的、已完全就绪（门禁通过 + 实体机
  // 验收通过）"的提交覆盖，就不必再单独满足前置 —— 推上去的是最新那棵树，祖先的改动全在里面。
  // 两类可覆盖（都是实测踩过的）：
  //   · **待验收 / 验收没过**：用户测的是最新那个包（实测：验收了最新包，却因为中间一个包
  //     没验收而推不动）；
  //   · **门禁没过**：规则本身就是"再提一个新提交修正后重推，被修正的那个既不用推也不用验"
  //     （实测 `fc1c0b3` mipsel 失败 → `a226e94` 修好 → 它却把整批卡住）。
  // **不可覆盖**：缺归档（没门禁证据）、构建时工作树脏、范围过大 —— 那几类不是"更新的提交"
  // 能解释的。
  let newerReady = false;
  const covered = [];
  // 可覆盖 = **实体机验收**这一类（待验收 / 验收没过 / 从没验过）、**门禁失败**（已被新提交
  // 修正）或**构建时工作树脏**（旧记录；推的是提交内容，而末端那个提交是干净树上门禁过 +
  // 验收过的）。判据写成"原因文本命中"，这样"没有归档记录""还没跑通过门禁"这些**不可**
  // 覆盖的情形不会被误放行。
  const coverable = (p) =>
    /实体机验收/.test(p.reason || '') ||
    /门禁结论是|已停止/.test(p.reason || '') ||
    /工作树是脏的/.test(p.reason || '');
  for (const s of revs) {
    const p = pushReadiness(s);
    if (p.ok) {
      // ★ 只有**更新的产物提交**（文档+代码 / 纯代码）才算"覆盖依据"：纯文档/工具提交
      //   天然 ok，若拿它们当依据，历史上那条"19 个文档 + 1 个没门禁的代码 + 末端文档
      //   整批过关"的洞就又开了。门禁与验收必须在**同一个代码提交**上都成立。
      if (p.kind === 'mixed' || p.kind === 'code') newerReady = true;
      continue;
    }
    if (newerReady && coverable(p)) {
      covered.push(p.sha);
      continue;
    }
    return { ok: false, sha: p.sha, kind: p.kind, state: p.state, reason: `${p.sha} 未满足推送前置：${p.reason}`, range };
  }
  const coverage = covered.length
    ? `；其中 ${covered.join('、')} 由更新的已就绪提交覆盖（推的是最新那棵树）`
    : '';
  return {
    ok: true,
    sha: shaKey(to),
    state: 'none',
    reason: `范围内 ${revs.length} 个提交逐个判过（纯文档自动放行）都满足推送前置${coverage}`,
    covered,
    range,
  };
}

/** 验收清单 / 部署提示：可配置（插件设置里改），面板拿它渲染勾选项与部署步骤。 */
const ACCEPT_CHECKS = String(argOf('--accept-checks', process.env.WSL_AGENT_ACCEPT_CHECKS
  || '组播播放正常,FCC 起播正常,时移正常,连续播放 10 分钟不花屏') ).split(',').map((s) => s.trim()).filter(Boolean);
const DEPLOY_HINT = argOf('--deploy-hint', process.env.WSL_AGENT_DEPLOY_HINT
  || 'scp 包到路由器 /tmp → 覆盖 /usr/local/bin/omniiptv-engine → /etc/init.d/omniiptv-engine restart');

/** 哪些 sha **已经在远端** —— 判据是"它是 `watch.ref`（默认 github/main）的祖先"。
 *  ★ 原来这个标记只在 `watch.mode === 'push'` 时由 autoTick 置位（"我见过它被推上去"）。
 *  改成默认本地 commit 触发之后那条路径根本不走，于是**已经推到 GitHub 的提交在面板上全显示"—"**
 *  （用户报的正是这个）。现在实际查一次远端跟踪引用：一条 `git log` 拿到最近 200 个 sha，
 *  比逐个 `git merge-base --is-ancestor` 便宜一个数量级。5s 缓存，避免状态广播风暴里反复 fork git。 */
let pushedCache = { ref: '', at: 0, set: new Set() };
function pushedSet() {
  const now = Date.now();
  if (pushedCache.ref === watch.ref && now - pushedCache.at < 5000) return pushedCache.set;
  let set = new Set();
  try {
    const out = execFileSync('git', ['-C', WIN_REPO, 'log', '--format=%H', '-n', '200', watch.ref], { encoding: 'utf8' });
    set = new Set(out.split('\n').map((s) => shaKey(s.trim())).filter(Boolean));
  } catch { /* 引用不存在（还没 fetch/push 过）→ 空集合，面板显示"—" */ }
  pushedCache = { ref: watch.ref, at: now, set };
  return set;
}

/** 远端网页地址：把 `git remote get-url github` 归一成 `https://host/path`（取不到返回 ''）。 */
const normalizeRemote = (raw) => {
  let s = String(raw || '').trim();
  if (!s) return '';
  const scp = /^[\w.-]+@([^:]+):(.+)$/.exec(s); // git@github.com:owner/repo.git
  if (scp) s = 'https://' + scp[1] + '/' + scp[2];
  if (!/^https?:\/\//i.test(s)) return '';
  // ★ 必须剥掉 userinfo：remote 若写成 `https://user:token@github.com/o/r.git`（AGENTS §6 禁项，
  // 但可能是历史残留），原样返回会把**凭据拼进 /status 与面板链接**并渲染进 DOM；
  // 同时 slug 会变成整条 URL、所有 GitHub API 调用 404（审计 R29）。
  try {
    const u = new URL(s);
    u.username = ''; u.password = '';
    s = u.toString();
  } catch { return ''; }
  return s.replace(/\.git$/i, '').replace(/\/+$/, '');
};
const REMOTE_NAME = 'github'; // 推送目标恒为 github（AGENTS §6），据此拼网页链接
let remoteUrlCache = { at: 0, url: '' };
function remoteWebUrl() {
  if (remoteUrlCache.at && Date.now() - remoteUrlCache.at < 30000) return remoteUrlCache.url;
  let url = '';
  try { url = normalizeRemote(execFileSync('git', ['-C', WIN_REPO, 'remote', 'get-url', REMOTE_NAME], { encoding: 'utf8' })); } catch { url = ''; }
  remoteUrlCache = { at: Date.now(), url };
  return url;
}
/** 提交 → tag 名（附注 tag 要用 peeled 的 `*objectname` 才是它指向的提交）。一次 for-each-ref 拿全量。 */
let tagCache = { at: 0, map: new Map() };
function tagMap() {
  if (Date.now() - tagCache.at < 5000) return tagCache.map;
  const map = new Map();
  try {
    const out = execFileSync('git', ['-C', WIN_REPO, 'for-each-ref', '--format=%(refname:short) %(objectname) %(*objectname)', 'refs/tags'], { encoding: 'utf8' });
    for (const line of out.split('\n')) {
      const parts = line.trim().split(/\s+/);
      if (!parts[0]) continue;
      const k = shaKey(parts[2] || parts[1]);
      if (k && !map.has(k)) map.set(k, parts[0]);
    }
  } catch { /* 没有 tag（或还没建过）→ 空表 */ }
  tagCache = { at: Date.now(), map };
  return map;
}

// --- GitHub 网络层：直连 / 本地代理（CONNECT 隧道）/ 公共镜像 --------------------
/** http(s) 绝对地址。**函数声明**：上面的 GH_MIRROR_NODES 初始化就要用到（提升调用）。 */
function isHttpUrl(s) { return /^https?:\/\/[^\s]+$/i.test(String(s || '')); }
/** 能安全套镜像前缀的 host：镜像只懂这些**公开**资源地址（API/Auth 一律不套，见文件头）。 */
const MIRRORABLE_HOSTS = ['github.com', 'raw.githubusercontent.com', 'codeload.github.com', 'gist.githubusercontent.com', 'gist.github.com', 'objects.githubusercontent.com'];
const mirrorable = (url) => {
  try { const u = new URL(url); return u.protocol === 'https:' && MIRRORABLE_HOSTS.includes(u.hostname.toLowerCase()); } catch { return false; }
};
/** 套镜像前缀（gh-proxy 系官方格式）：`<mirror>/<原绝对地址>`。 */
const mirrorOf = (url, mirror) => `${String(mirror || GH_MIRROR).replace(/\/+$/, '')}/${url}`;

/** CONNECT 隧道：让 https 经本地代理出去（不引依赖）。返回**裸 socket**，TLS 由 https.request 的
 *  createConnection 包上去 —— 这样端到端 TLS，token 对代理不可见，代理侧也无需任何配置。 */
function connectTunnel(proxyUrl, host, port) {
  return new Promise((resolve, reject) => {
    let u;
    try { u = new URL(proxyUrl); } catch { return reject(new Error(`代理地址非法：${proxyUrl}`)); }
    const pPort = Number(u.port || (u.protocol === 'https:' ? 443 : 80));
    const sock = u.protocol === 'https:'
      ? tlsConnect({ host: u.hostname, port: pPort, servername: u.hostname })
      : netConnect({ host: u.hostname, port: pPort });
    let done = false;
    const fail = (e) => { if (!done) { done = true; try { sock.destroy(); } catch { /* 忽略 */ } reject(e); } };
    sock.setTimeout(GH_TIMEOUT_MS, () => fail(new Error(`连代理超时（${proxyUrl}，${GH_TIMEOUT_MS / 1000}s）`)));
    sock.once('error', (e) => fail(new Error(`连代理失败：${e.message}`)));
    const onConnect = () => {
      sock.write(`CONNECT ${host}:${port} HTTP/1.1\r\nHost: ${host}:${port}\r\nProxy-Connection: keep-alive\r\n\r\n`);
      let buf = Buffer.alloc(0);
      const onData = (c) => {
        buf = Buffer.concat([buf, c]);
        const i = buf.indexOf('\r\n\r\n');
        if (i < 0) { if (buf.length > 16384) fail(new Error('代理回包异常（头部过大）')); return; }
        sock.removeListener('data', onData);
        const head = buf.slice(0, i).toString('latin1');
        const rest = buf.slice(i + 4);
        const m = /^HTTP\/1\.[01]\s+(\d{3})/.exec(head);
        if (!m) return fail(new Error(`代理回包无法解析：${head.split('\r\n')[0] || '(空)'}`));
        if (m[1] !== '200') return fail(new Error(`代理拒绝 CONNECT：HTTP ${m[1]}`));
        done = true;
        sock.setTimeout(0);
        if (rest.length) sock.unshift(rest); // 代理可能把首个数据段一起塞回来了
        resolve(sock);
      };
      sock.on('data', onData);
    };
    if (u.protocol === 'https:') sock.once('secureConnect', onConnect); else sock.once('connect', onConnect);
  });
}

/** 走本地代理的 https 连接：**必须用自定义 Agent**。
 *  ★ 踩过的坑：写成 `httpsRequest(url, { agent: false, createConnection })` 时 createConnection **被忽略**
 *  —— 请求悄悄走了直连。探针里用"死代理 127.0.0.1:1"当场抓到（本该 ECONNREFUSED，却回了 200）。
 *  Agent 子类才是被保证的挂载点（https-proxy-agent 也是这么做的）。 */
class ProxyTunnelAgent extends HttpsAgent {
  constructor(proxyUrl) {
    super({ keepAlive: false, maxSockets: 8 });
    this.proxyUrl = proxyUrl;
  }
  createConnection(options, cb) {
    connectTunnel(this.proxyUrl, options.host, Number(options.port || 443))
      .then((sock) => cb(null, tlsConnect({ socket: sock, servername: options.host })), (e) => cb(e));
  }
}

/** 单次 GET。https 走直连或 CONNECT 隧道；http 目标（本地桩/自建镜像）走直连，
 *  经代理时用代理的**绝对形式**请求（`GET http://host/path`）—— 常见于自建 http 镜像 + 本地代理。 */
function ghHttpGetOnce(url, headers, channel) {
  return new Promise((resolve, reject) => {
    let u;
    try { u = new URL(url); } catch { return reject(new Error(`URL 非法：${url}`)); }
    const isHttps = u.protocol === 'https:';
    if (!isHttps && u.protocol !== 'http:') return reject(new Error(`只支持 http(s)：${url}`));
    const t0 = Date.now();
    const mod = isHttps ? httpsRequest : httpRequest;
    const opts = {
      method: 'GET', host: u.hostname, port: Number(u.port || (isHttps ? 443 : 80)), path: u.pathname + u.search,
      headers, timeout: GH_TIMEOUT_MS,
    };
    if (channel === 'proxy' && GH_PROXY) {
      if (isHttps) {
        opts.agent = new ProxyTunnelAgent(GH_PROXY);
      } else {
        let p;
        try { p = new URL(GH_PROXY); } catch { return reject(new Error(`代理地址非法：${GH_PROXY}`)); }
        opts.host = p.hostname;
        opts.port = Number(p.port || (p.protocol === 'https:' ? 443 : 80));
        opts.path = u.toString(); // 绝对形式：http 代理按 URL 自己转发
      }
    } else {
      opts.agent = false;
    }
    let settled = false;
    const fail = (e) => { if (!settled) { settled = true; reject(e); } };
    const req = mod(opts, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('error', fail);
      res.on('end', () => {
        if (settled) return;
        settled = true;
        resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks), ms: Date.now() - t0, channel });
      });
    });
    req.on('timeout', () => { try { req.destroy(new Error(`请求超时（${GH_TIMEOUT_MS / 1000}s）`)); } catch { /* 忽略 */ } });
    req.on('error', fail);
    req.end();
  });
}

/** GET + 跟随重定向（最多 5 跳）。**跨 host 重定向一律剥掉 Authorization**：日志接口会 302 到
 *  `*.blob.core.windows.net` 的**自签名** URL，那里不需要也不能带我们的 token（既会被拒，也是泄密面）。 */
async function ghHttpGet(url, { headers = {}, channel = 'direct' } = {}) {
  let target = url;
  let hdrs = { ...headers };
  for (let hop = 0; hop <= 5; hop += 1) {
    const r = await ghHttpGetOnce(target, hdrs, channel);
    const loc = r.headers && r.headers.location;
    if (loc && [301, 302, 303, 307, 308].includes(r.status)) {
      const next = new URL(loc, target);
      if (next.host !== new URL(target).host) {
        hdrs = Object.fromEntries(Object.entries(hdrs).filter(([k]) => k.toLowerCase() !== 'authorization'));
      }
      target = next.toString();
      continue;
    }
    return Object.assign(r, { url: target });
  }
  throw new Error('重定向次数过多');
}

/** 通道健康记忆：auto 时记住"上次哪条通"，省掉每次先白等一次超时（失败也会被记住 5 分钟）。 */
const ghNetState = { api: { channel: '', at: 0, note: '' }, download: { channel: '', at: 0, note: '' } };
const GH_NET_TTL_MS = 5 * 60 * 1000;
/** 带 token 的请求（API）可选通道：**永不包含镜像**（镜像会剥掉 Authorization 并用自己的 token）。 */
function apiChannels() {
  if (GH_MODE === 'direct') return ['direct'];
  if (GH_MODE === 'proxy') return GH_PROXY ? ['proxy'] : ['direct'];
  if (GH_MODE === 'mirror') return ['direct']; // 镜像不服务 API → 明确退直连
  return GH_PROXY ? ['direct', 'proxy'] : ['direct'];
}
/** 下载通道：只有**可镜像的公开地址 + 不带鉴权头**才允许镜像参与（私有库的签名 URL 也不套）。 */
function downloadChannels(url, hasAuth) {
  const canMirror = !hasAuth && !!GH_MIRROR && mirrorable(url);
  if (GH_MODE === 'direct') return ['direct'];
  if (GH_MODE === 'proxy') return GH_PROXY ? ['proxy'] : ['direct'];
  if (GH_MODE === 'mirror') return canMirror ? ['mirror', 'direct'] : ['direct'];
  return (GH_PROXY ? ['direct', 'proxy'] : ['direct']).concat(canMirror ? ['mirror'] : []);
}
/** 按候选顺序试通道，成功即记住；全挂时把**每条通道各自的原因**一起抛出来（只报最后一条会误导）。 */
async function ghGetAuto(url, { headers = {}, kind = 'api' } = {}) {
  const key = kind === 'download' ? 'download' : 'api';
  const hasAuth = Object.keys(headers).some((k) => k.toLowerCase() === 'authorization');
  const cands = kind === 'download' ? downloadChannels(url, hasAuth) : apiChannels();
  const st = ghNetState[key];
  const ordered = st.channel && cands.includes(st.channel) && Date.now() - st.at < GH_NET_TTL_MS
    ? [st.channel].concat(cands.filter((c) => c !== st.channel)) : cands;
  const errs = [];
  for (const ch of ordered) {
    try {
      const target = ch === 'mirror' ? mirrorOf(url, GH_MIRROR) : url;
      const r = await ghHttpGet(target, { headers, channel: ch === 'mirror' ? 'direct' : ch });
      if (r.status >= 400) { errs.push(`${ch}: HTTP ${r.status}`); continue; }
      st.channel = ch; st.at = Date.now(); st.note = '';
      return Object.assign(r, { channel: ch });
    } catch (e) { errs.push(`${ch}: ${String((e && e.message) || e)}`); }
  }
  st.note = errs.join('；');
  throw new Error(`GitHub 取数失败（${ordered.join(' → ')}）：${errs.join('；')}`);
}

/** 公开小文件，用来验证"镜像确实能取到 GitHub 的东西"（体积小、上游稳定）。 */
const NET_PROBE_FILE = 'https://raw.githubusercontent.com/github/gitignore/main/Rust.gitignore';
/** 打一枪某条通道。`/net`、`/doctor` 共用。 */
async function probeChannel(id, url, headers, channel) {
  const t0 = Date.now();
  try {
    const r = await ghHttpGet(url, { headers, channel });
    let extra = '';
    if (r.status < 400 && /rate_limit$/.test(new URL(url).pathname)) {
      try {
        const j = JSON.parse(r.body.toString('utf8'));
        extra = `core=${j.resources.core.limit}（余 ${j.resources.core.remaining}）`;
      } catch { /* 非 JSON 就算了 */ }
    } else if (r.status < 400) extra = `${r.body.length} B`;
    return { id, ok: r.status < 400, ms: Date.now() - t0, status: r.status, detail: extra || `HTTP ${r.status}`, note: '' };
  } catch (e) {
    return { id, ok: false, ms: Date.now() - t0, status: 0, detail: '', note: String((e && e.message) || e) };
  }
}
/** 单个镜像节点：用**公开 raw 文件**实测（根路径 200 只证明站点活着，证明不了它能取 GitHub）。 */
async function probeMirrorNode(base) {
  const t0 = Date.now();
  const url = `${String(base).replace(/\/+$/, '')}/${NET_PROBE_FILE}`;
  try {
    const r = await ghHttpGet(url, { headers: { 'user-agent': 'wsl-agent' }, channel: 'direct' });
    const ok = r.status === 200 && r.body.length > 20;
    return { url: base, ok, ms: Date.now() - t0, status: r.status, bytes: r.body.length, note: ok ? '' : `HTTP ${r.status}` };
  } catch (e) {
    return { url: base, ok: false, ms: Date.now() - t0, status: 0, bytes: 0, note: String((e && e.message) || e) };
  }
}
let netCache = { at: 0, v: null };
/** 通道实测：每条通道各打一枪（并发），可选把候选镜像节点逐个测一遍。结果缓存 60s。
 *  这是"为什么 GitHub 连不上 / 该用哪条路"的唯一事实源（面板「测试通道」、`/doctor`、AI 都读它）。 */
async function netInfo(force = false, withNodes = false) {
  if (!force && !withNodes && netCache.v && Date.now() - netCache.at < 60000) return netCache.v;
  const tok = githubToken();
  const apiHeaders = Object.assign({ accept: 'application/vnd.github+json', 'user-agent': 'wsl-agent' },
    tok ? { authorization: 'Bearer ' + tok } : {});
  const jobs = apiChannels().map((ch) => probeChannel(ch, 'https://api.github.com/rate_limit', apiHeaders, ch));
  if (GH_MIRROR) jobs.push(probeChannel('mirror', mirrorOf(NET_PROBE_FILE), { 'user-agent': 'wsl-agent' }, 'direct'));
  const channels = await Promise.all(jobs);
  const nodes = withNodes ? await Promise.all(GH_MIRROR_NODES.map(probeMirrorNode)) : [];
  const usable = channels.filter((c) => c.ok && c.id !== 'mirror');
  const fastest = usable.slice().sort((a, b) => a.ms - b.ms)[0] || null;
  // 生效通道：direct/proxy 模式看自己那条；auto 看上次实际用的，没有就用实测最快的那条
  const remembered = ghNetState.api.channel && usable.some((c) => c.id === ghNetState.api.channel) ? ghNetState.api.channel : '';
  const apiChannel = GH_MODE === 'auto' ? (remembered || (fastest ? fastest.id : ''))
    : (GH_MODE === 'proxy' ? (usable.some((c) => c.id === 'proxy') ? 'proxy' : '') : (usable.some((c) => c.id === 'direct') ? 'direct' : ''));
  const v = {
    mode: GH_MODE, proxy: GH_PROXY, mirror: GH_MIRROR, wslProxy: GH_WSL_PROXY,
    token: tok ? 'credential-store' : 'none（未认证：私有库接口会 404）',
    at: new Date().toLocaleString('zh-CN', { hour12: false }),
    apiChannel, ok: !!apiChannel,
    channels, nodes,
    bestNode: (nodes.filter((n) => n.ok).sort((a, b) => a.ms - b.ms)[0] || {}).url || '',
    note: ghNetState.api.note || '',
    // 直连不通时，git 自己也要能走代理（推/拉由人执行；这里给现成参数）
    gitProxyArgs: GH_PROXY ? `-c http.proxy=${GH_PROXY} -c https.proxy=${GH_PROXY}` : '',
    hint: GH_MODE === 'mirror'
      ? '镜像只服务**公开下载**；带 token 的 API 一律走直连/代理（镜像会剥掉 Authorization）'
      : 'API（带 token）只走直连/代理；镜像仅用于公开下载',
  };
  // 通道实测结果**一律进缓存**（含候选节点那轮）：面板「测试通道」刚测完，状态卡/`/doctor` 应立刻显示同一结论。
  // 带 nodes 的那轮也不贵（节点是并发打的），没必要留两套口径。
  netCache = { at: Date.now(), v };
  return v;
}
const netText = (n) => [
  `GitHub 通道（${n.at}）mode=${n.mode} 生效=${n.apiChannel || '无可用通道'}`,
  `代理 ${n.proxy || '（未配置）'} · 镜像 ${n.mirror || '（未配置）'} · WSL 内代理=${n.wslProxy ? 'on' : 'off'} · token=${n.token}`,
  ...n.channels.map((c) => `${c.ok ? '✓' : '✗'} ${c.id}：${c.ms}ms ${c.detail}${c.note ? ' ← ' + c.note : ''}`),
  ...(n.nodes.length ? ['候选镜像节点：', ...n.nodes.map((c) => `${c.ok ? '✓' : '✗'} ${c.url}：${c.ms}ms ${c.bytes} B${c.note ? ' ← ' + c.note : ''}`)] : []),
  ...(n.bestNode ? [`最快的镜像节点：${n.bestNode}（填进设置「GitHub 镜像」即可）`] : []),
  ...(n.note ? [`最近一次取数失败：${n.note}`] : []),
  `口径：${n.hint}`,
  '',
].join('\n');

/** `/status.net`：**只回缓存**的通道概况（不打网络）—— 状态每 10s 广播一次，绝不能在里面探测。
 *  已经实测过就把结论带上；没测过就只报配置 + "未探测"。 */
function netSummary() {
  const v = netCache.v;
  return {
    mode: GH_MODE, proxy: GH_PROXY, mirror: GH_MIRROR, wslProxy: GH_WSL_PROXY,
    apiChannel: (v && v.apiChannel) || ghNetState.api.channel || '',
    downloadChannel: ghNetState.download.channel || '',
    checked: !!v, at: (v && v.at) || '',
    ok: v ? !!v.ok : null,
    note: ghNetState.api.note || '',
    gitProxyArgs: GH_PROXY ? `-c http.proxy=${GH_PROXY} -c https.proxy=${GH_PROXY}` : '',
  };
}
/** 门禁命令要不要也走代理（可选）：cargo/rustup/git/SDK 下载都读 `http_proxy`/`https_proxy`。
 *  WSL1 与 Windows **共用网络栈**，所以 `127.0.0.1:<port>` 在 WSL 里就是 Windows 侧那个代理。
 *  默认关：直连可用时不该给 cargo 加一跳。 */
const wslProxyEnv = () => (GH_WSL_PROXY && GH_PROXY
  ? { http_proxy: GH_PROXY, https_proxy: GH_PROXY, HTTP_PROXY: GH_PROXY, HTTPS_PROXY: GH_PROXY }
  : {});

// --- GitHub 推送凭据（**按仓库**）----------------------------------------------
// 用户口径（2026-09-13）：① 来源 = **系统 git 凭据**；② 推送由本插件执行；③ 粒度 = **按仓库**。
// 键 = `host/owner/repo`（小写、去 `.git`）；凭据只存在**系统 git 凭据**里（Windows 凭据管理器 = DPAPI，
// 或明文 `%USERPROFILE%\.git-credentials`），本插件**不另存一份、也不经由浏览器明文传递**。
// 实测（GCM 2.9，假 host）：`credential approve/fill/reject` 带 `path=` + `useHttpPath=true` 时**按仓库隔离**
// （同 host 不同 path 互不可见）；不带 path 就退化成 host 级（同 host 多仓库时"先出现的赢"）。
/** 每仓库的显式配置（插件下发，**只有来源+引用，没有秘密**）：
 *  `{ "github.com/owner/repo": { source: 'auto'|'env'|'file'|'manager'|'store', ref: '' } }` */
const GH_CREDS = (() => {
  const raw = argSetOf('--gh-creds');
  if (!raw) return {};
  try { const j = JSON.parse(raw); return j && typeof j === 'object' ? j : {}; } catch { return {}; }
})();
/** 明文 store 文件（默认就是 git 自己那个）。**首选不是它** —— 先问 git，可能命中 DPAPI 的 manager。 */
const GH_CRED_FILE = String(argSetOf('--gh-cred-file')
  ?? process.env.WSL_AGENT_GH_CRED_FILE ?? join(process.env.USERPROFILE || homedir(), '.git-credentials'));
/** 新绑定写哪个 helper：`manager`（Windows 凭据管理器，DPAPI，默认）或 `store`（明文文件）。 */
const GH_CRED_HELPER = String(argSetOf('--gh-cred-helper') ?? process.env.WSL_AGENT_GH_CRED_HELPER ?? 'manager').toLowerCase();
const normRepo = (s) => String(s || '').trim().replace(/^https?:\/\//i, '').toLowerCase().replace(/\.git$/, '').replace(/^\/+|\/+$/g, '');
/** 远端**原样**的 `host/owner/repo[.git]`（保留大小写与 `.git`）—— git 的 path 匹配逐字符精确，
 *  所以"写/查"必须用远端自己的写法；规范化键只用于展示与聚合。 */
const rawRepoOf = (s) => String(s || '').trim().replace(/^https?:\/\//i, '').replace(/^\/+|\/+$/g, '');
/** 绑定时要写的 path 变体：原样 / 去 .git / 小写 / 小写去 .git（最多 4 条，同 token）。
 *  这样远端写成 `CGG888/OmniIPTV_Engine.git` 或 `cgg888/omniiptv_engine` 都能命中。 */
function repoPathVariants(rawKey, key) {
  const raw = rawRepoOf(rawKey || key);
  const slash = raw.indexOf('/');
  const rawPath = slash < 0 ? '' : raw.slice(slash + 1);
  const kSlash = String(key || '').indexOf('/');
  const normPath = kSlash < 0 ? '' : String(key).slice(kSlash + 1);
  return [...new Set([rawPath, rawPath.replace(/\.git$/i, ''), normPath, normPath.replace(/\.git$/i, '')].filter(Boolean))];
}
const tokenFp = (t) => createHash('sha256').update(String(t)).digest('hex').slice(0, 8);
/** 脱敏：推送/错误输出里绝不允许出现凭据样式。`extra` 是本次实际用到的 token（保险起见按值替换）。 */
function redactSecrets(s, extra = []) {
  let t = String(s);
  for (const v of extra) if (typeof v === 'string' && v.length >= 8) t = t.split(v).join('***');
  return t
    .replace(/(https?:\/\/)[^:@/\s]+:[^@\s]+@/gi, '$1***@')
    .replace(/\bgh[pousr]_[A-Za-z0-9]{16,}\b/g, '***')
    .replace(/\bgithub_pat_[A-Za-z0-9_]{16,}\b/g, '***');
}
/** 当前工作区 `github` 远端对应的仓库键（读不到返回 ''）。 */
function currentRepoKey() {
  const web = remoteWebUrl();
  if (!web || !/github\.com/i.test(web)) return '';
  return normRepo(web);
}
/** 同上的**原样**形式（保留大小写与 `.git`）—— 写/查凭据用它，展示与聚合用规范化键。 */
function currentRepoRaw() {
  const web = remoteWebUrl();
  if (!web || !/github\.com/i.test(web)) return '';
  return rawRepoOf(web);
}
/** 明文 store 里的条目（只用于兜底/诊断）。 */
function gitCredEntries(file = GH_CRED_FILE) {
  const out = [];
  let text = '';
  try { text = existsSync(file) ? readFileSync(file, 'utf8') : ''; } catch { return out; }
  for (const line of text.split('\n')) {
    const s = line.trim();
    if (!s) continue;
    const m = /^(https?):\/\/([^:@/]+):([^@]*)@(.+)$/.exec(s);
    if (!m) continue;
    const rest = m[4];
    const slash = rest.indexOf('/');
    const host = (slash < 0 ? rest : rest.slice(0, slash)).toLowerCase();
    const path = slash < 0 ? '' : normRepo(rest.slice(slash + 1));
    out.push({ protocol: m[1], host, path, username: m[2], password: m[3] });
  }
  return out;
}
/** 读一个"只有一行秘密"的文件（`--gh-creds` 的 `file:` 来源用）。 */
function readSecretFile(p) {
  try {
    const t = readFileSync(String(p), 'utf8').split('\n').map((x) => x.trim()).find(Boolean) || '';
    return t.length > 4 ? t : '';
  } catch { return ''; }
}
/** 问 git 要该仓库的凭据（`credential fill`）。**不弹窗**（`GIT_TERMINAL_PROMPT=0`），异步 + 超时。
 *  `helper` 为空 = 走配置里的完整 helper 链（manager → store …），这正是"按仓库"由 git 自己判的地方。 */
function gitCredFill(repoKey, { helper = '', timeoutMs = 8000, rawKey = '' } = {}) {
  const key = normRepo(repoKey);
  const raw = rawRepoOf(rawKey || key);
  const host = key.split('/')[0];
  const slash = raw.indexOf('/');
  // ★ 用远端**原样**的 path 问（git 的 path 匹配逐字符精确；小写化会命中不到 GCM/store 里的条目）
  const ownerRepo = slash < 0 ? '' : raw.slice(slash + 1);
  const lines = ['protocol=https', `host=${host}`];
  if (ownerRepo) lines.push(`path=${ownerRepo}`);
  const args = ['-c', `credential.useHttpPath=${ownerRepo ? 'true' : 'false'}`];
  if (helper) args.push('-c', 'credential.helper=', '-c', `credential.helper=${helper}`);
  args.push('credential', 'fill');
  return new Promise((resolve) => {
    let child;
    try {
      child = spawn('git', args, {
        windowsHide: true,
        env: Object.assign({}, process.env, { GIT_TERMINAL_PROMPT: '0', GCM_INTERACTIVE: 'never' }),
      });
    } catch (e) { return resolve({ ok: false, why: redactSecrets(String(e.message)) }); }
    let out = '', err = '';
    const timer = setTimeout(() => { try { child.kill(); } catch { /* 忽略 */ } }, timeoutMs);
    const done = (r) => { clearTimeout(timer); resolve(r); };
    child.stdout.on('data', (b) => (out += String(b)));
    child.stderr.on('data', (b) => (err += String(b)));
    child.on('error', (e) => done({ ok: false, why: redactSecrets(String(e.message)) }));
    child.on('close', (code) => {
      const pw = /^password=(.*)$/m.exec(out);
      const user = /^username=(.*)$/m.exec(out);
      if (code === 0 && pw && pw[1].trim()) return done({ ok: true, token: pw[1].trim(), username: user ? user[1].trim() : '' });
      const last = String(err).trim().split('\n').filter(Boolean).pop() || `exit=${code}`;
      done({ ok: false, why: redactSecrets(last) });
    });
    try { child.stdin.end(lines.join('\n') + '\n\n'); } catch { /* 忽略 */ }
  });
}
/** 按仓库解析推送凭据。**fail-closed**：没有该仓库的条目时绝不回落到别的仓库。
 *  顺序：显式配置（env/file/manager/store）→ git 凭据链 → store 精确 path → env → store host-only（带 warn）→ 失败。 */
const tokenCache = new Map(); // repo → { at, v }
const TOKEN_TTL_MS = 30000;
async function resolveRepoToken(repoKey, force = false, rawKey = '') {
  const key = normRepo(repoKey);
  if (!key) return { ok: false, repo: '', source: '', fp: '', warn: '读不到 git 的 github 远端地址', token: '' };
  const raw = rawRepoOf(rawKey || key);
  const hit = tokenCache.get(key);
  if (!force && hit && Date.now() - hit.at < TOKEN_TTL_MS) return hit.v;
  const [host, ...rest] = key.split('/');
  const ownerRepo = rest.join('/');
  const cfg = GH_CREDS[key] || {};
  const want = String(cfg.source || 'auto').toLowerCase();
  const ref = String(cfg.ref || '');
  const stamp = () => new Date().toLocaleString('zh-CN', { hour12: false });
  const wrap = (ok, source, token, warn = '') => ({ ok, repo: key, source, fp: token ? tokenFp(token) : '', warn, token: ok ? token : '', at: stamp() });
  const finish = (v) => { tokenCache.set(key, { at: Date.now(), v }); return v; };
  if (want === 'env' && ref) {
    const t = (process.env[ref] || '').trim();
    return finish(t ? wrap(true, 'env:' + ref, t) : wrap(false, 'env:' + ref, '', `环境变量 ${ref} 为空`));
  }
  if (want === 'file' && ref) {
    const t = readSecretFile(ref);
    return finish(t ? wrap(true, 'file', t) : wrap(false, 'file', '', `读不到凭据文件 ${ref}`));
  }
  if (want === 'manager' || want === 'store') {
    const r = await gitCredFill(key, { helper: want, rawKey: raw });
    return finish(r.ok ? wrap(true, want, r.token) : wrap(false, want, '', r.why));
  }
  // auto：先问 git（可能命中 DPAPI 的 manager）→ store 精确条目 → env → store host-only 兜底
  const viaGit = await gitCredFill(key, { rawKey: raw });
  if (viaGit.ok) return finish(wrap(true, 'git-credential', viaGit.token));
  const entries = gitCredEntries();
  const exact = entries.find((e) => e.host === host && e.path && e.path === ownerRepo);
  if (exact) return finish(wrap(true, 'store-path', exact.password));
  const envTok = (process.env.GITHUB_TOKEN || process.env.GH_TOKEN || '').trim();
  if (envTok) return finish(wrap(true, 'env', envTok));
  const hostOnly = entries.filter((e) => e.host === host && !e.path);
  // ★ host 级兜底只在**没有歧义**时可用：该 host 只有一条 host 级凭据 → 用它等同于 git 自己的行为。
  //   多条（现实中就有：`gho_…` 与 `github_pat_…`）→ **必须 fail-closed**：拿错 token 会推到别的仓库去。
  if (hostOnly.length === 1) {
    return finish(wrap(true, 'store-host', hostOnly[0].password,
      `按 host 兜底（${host} 只有这一条 host 级凭据）：建议在该仓库上「绑定」一条带 path 的凭据，避免日后加仓库时串用`));
  }
  if (hostOnly.length > 1) {
    return finish(wrap(false, 'ambiguous', '',
      `${host} 上有 ${hostOnly.length} 条 host 级凭据（指纹 ${hostOnly.map((e) => tokenFp(e.password)).join(' / ')}），`
      + `无法确定哪条属于 ${key}：请在该仓库上「绑定」一条**按仓库**的凭据`));
  }
  return finish(wrap(false, 'none', '', `没有 ${key} 的可用凭据：点「绑定」（拉起 git 凭据），或命令行执行 git credential approve`));
}
/** 直接读写 store 文件（格式：每行 `proto://user:pass@host[/path]`）。
 *  ★ 为什么不走 `-c credential.helper=store --file=<路径>`：**helper 值会被 git 按空格切分**，
 *  而本仓库路径里就有空格（`D:\github\OmniIPTV Engine\…`）→ 路径被切碎、写不进去（实测踩到）。
 *  store 文件格式是一行一条，直接改比"绕过 git 的字符串解析"更可靠。 */
function storeCredEdit(repoKey, username, secret, remove = false, rawKey = '') {
  const key = normRepo(repoKey);
  const [host] = key.split('/');
  const variants = repoPathVariants(rawKey || key, key);
  const targets = new Set([host, ...(variants.length ? variants : ['']).map((p) => `${host}/${p.toLowerCase().replace(/\.git$/, '')}`)]);
  let lines = [];
  try { lines = (existsSync(GH_CRED_FILE) ? readFileSync(GH_CRED_FILE, 'utf8') : '').split('\n'); } catch { lines = []; }
  const kept = lines.filter((line) => {
    const s = line.trim();
    if (!s) return false;
    const m = /^(https?):\/\/([^:@/]+):([^@]*)@(.+)$/.exec(s);
    if (!m) return true; // 非标准行原样保留（历史上就有几条）
    const rest2 = m[4];
    const slash = rest2.indexOf('/');
    const h = (slash < 0 ? rest2 : rest2.slice(0, slash)).toLowerCase();
    const p = slash < 0 ? '' : rest2.slice(slash + 1).replace(/\.git$/i, '').toLowerCase();
    return !targets.has(p ? `${h}/${p}` : h);
  });
  const added = variants.length ? variants : [''];
  if (!remove) for (const p of added) kept.push(`https://${username || 'git'}:${secret}@${host}${p ? '/' + p : ''}`);
  try {
    const out = kept.filter(Boolean).join('\n');
    const tmp = `${GH_CRED_FILE}.tmp-wsl-agent`;
    writeFileSync(tmp, out ? out + '\n' : '', { encoding: 'utf8' });
    renameSync(tmp, GH_CRED_FILE);
  } catch (e) { return { ok: false, why: `写 store 文件失败：${redactSecrets(String(e.message), [secret])}`, wrote: 0 }; }
  return { ok: true, why: '', wrote: remove ? 0 : added.length };
}
/** 把一条**按仓库**凭据写进目标后端（`manager` = Windows 凭据管理器/DPAPI；`store` = 明文文件）。
 *  ★ 写**两个 path 变体**（远端原样 + 去 `.git`）：git 的 path 匹配逐字符精确（大小写/`.git`/尾斜杠都影响命中）。 */
function gitCredWrite(repoKey, username, secret, helper, kind = 'approve', rawKey = '') {
  if (helper === 'store') return Promise.resolve(storeCredEdit(repoKey, username, secret, kind === 'reject', rawKey));
  const key = normRepo(repoKey);
  const [host] = key.split('/');
  const variants = repoPathVariants(rawKey || key, key);
  const one = (path) => new Promise((resolve) => {
    const lines = ['protocol=https', `host=${host}`];
    if (path) lines.push(`path=${path}`);
    lines.push(`username=${username || 'git'}`, `password=${secret}`, '');
    const args = ['-c', `credential.useHttpPath=${path ? 'true' : 'false'}`, '-c', 'credential.helper=', '-c', 'credential.helper=manager', 'credential', kind];
    let child;
    try { child = spawn('git', args, { windowsHide: true, env: Object.assign({}, process.env, { GIT_TERMINAL_PROMPT: '0' }) }); }
    catch (e) { return resolve({ ok: false, why: redactSecrets(String(e.message), [secret]) }); }
    let err = '';
    const timer = setTimeout(() => { try { child.kill(); } catch { /* 忽略 */ } }, 15000);
    child.stderr.on('data', (b) => (err += String(b)));
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve(code === 0 ? { ok: true } : { ok: false, why: redactSecrets(String(err).trim().split('\n').filter(Boolean).pop() || `exit=${code}`, [secret]) });
    });
    child.on('error', (e) => { clearTimeout(timer); resolve({ ok: false, why: redactSecrets(String(e.message), [secret]) }); });
    try { child.stdin.end(lines.join('\n') + '\n'); } catch { /* 忽略 */ }
  });
  const targets = variants.length ? variants : [''];
  return targets.reduce((p, path) => p.then((acc) => one(path).then((r) => ({
    ok: acc.ok && r.ok, why: [acc.why, r.ok ? '' : r.why].filter(Boolean).join('；'), wrote: acc.wrote + (r.ok ? 1 : 0),
  }))), Promise.resolve({ ok: true, why: '', wrote: 0 }));
}
/** 清除某仓库的凭据（同样写全变体）。 */
const gitCredClear = (repoKey, helper, rawKey = '') => gitCredWrite(repoKey, 'git', '', helper, 'reject', rawKey);
/** **拉起 git 凭据**（GCM 弹原生窗口 / 终端提示），最长等 timeoutMs；成功后把结果写到目标后端。
 *  ★ 这是"绑定"的唯一入口（用户口径 ①）：token 由 git 自己收，**从不经过浏览器/本插件的 HTTP 面**。 */
function gitCredInteractive(repoKey, helper, rawKey = '', timeoutMs = 180000) {
  const key = normRepo(repoKey);
  const raw = rawRepoOf(rawKey || key);
  const host = key.split('/')[0];
  const slash = raw.indexOf('/');
  const ownerRepo = slash < 0 ? '' : raw.slice(slash + 1);
  const lines = ['protocol=https', `host=${host}`];
  if (ownerRepo) lines.push(`path=${ownerRepo}`);
  // 用**完整 helper 链**触发提示（GCM 会弹窗；store 不提示，git 自己会问终端/askpass）
  const args = ['-c', 'credential.useHttpPath=true', 'credential', 'fill'];
  return new Promise((resolve) => {
    let child;
    try {
      // windowsHide:false —— 有些 helper 需要控制台；GCM 自己是 GUI 窗口，不受影响
      child = spawn('git', args, { windowsHide: false, env: Object.assign({}, process.env, { GIT_TERMINAL_PROMPT: '1', GCM_INTERACTIVE: 'auto' }) });
    } catch (e) { return resolve({ ok: false, why: redactSecrets(String(e.message)) }); }
    let out = '', err = '';
    let settled = false;
    const finish = (v) => { if (!settled) { settled = true; clearTimeout(timer); resolve(v); } };
    const timer = setTimeout(() => { try { child.kill(); } catch { /* 忽略 */ } finish({ ok: false, why: `等待绑定超时（${Math.round(timeoutMs / 1000)}s）` }); }, timeoutMs);
    child.stdout.on('data', (b) => (out += String(b)));
    child.stderr.on('data', (b) => (err += String(b)));
    child.on('error', (e) => finish({ ok: false, why: redactSecrets(String(e.message)) }));
    child.on('close', (code) => {
      const pw = /^password=(.*)$/m.exec(out);
      const user = /^username=(.*)$/m.exec(out);
      if (code !== 0 || !pw || !pw[1].trim()) {
        return finish({ ok: false, why: redactSecrets(String(err).trim().split('\n').filter(Boolean).pop() || `exit=${code}`) });
      }
      const secret = pw[1].trim();
      gitCredWrite(key, user ? user[1].trim() : 'git', secret, helper, 'approve', raw).then((r) => {
        finish(r.ok ? { ok: true, approved: true } : { ok: false, why: r.why });
      });
    });
    try { child.stdin.end(lines.join('\n') + '\n\n'); } catch { /* 忽略 */ }
  });
}
/** 跑一次 git（异步 + 超时），返回 {code,out,err}。 */
function runGit(args, timeoutMs = 180000) {
  return new Promise((resolve) => {
    let child;
    try { child = spawn('git', args, { windowsHide: true, env: Object.assign({}, process.env, { GIT_TERMINAL_PROMPT: '0' }) }); }
    catch (e) { return resolve({ code: -1, out: '', err: String(e.message) }); }
    let out = '', err = '';
    const timer = setTimeout(() => { try { child.kill(); } catch { /* 忽略 */ } }, timeoutMs);
    child.stdout.on('data', (b) => (out += String(b)));
    child.stderr.on('data', (b) => (err += String(b)));
    child.on('close', (code) => { clearTimeout(timer); resolve({ code, out, err }); });
    child.on('error', (e) => { clearTimeout(timer); resolve({ code: -1, out, err: String(e.message) }); });
  });
}
/** 对外只给"能不能用 + 指纹"，绝不带真值。 */
const stripToken = (v) => ({ ok: v.ok, repo: v.repo, source: v.source, fp: v.fp, warn: v.warn, at: v.at });

// --- 反馈队列（给"工作区"读的下游动作）----------------------------------------
// 用户口径（2026-09-13）：**验收通过就自动推送**，推送成功后要把结果反馈给工作区（让它做发版/changelog/下一个任务），
// 验收失败要把"要改什么"反馈回去（让它继续改代码），而不是全靠人手动传话。
// 通道：agent 侧的**有界队列**（持久化，重启不丢）+ `GET /feedback` + `POST /feedback-ack`；
// 规则层由 AGENTS §7 要求"每轮开始/状态变化后先读 /feedback"；面板显示未读数与最新一条。
// DSH 插件拿不到"往会话里注入消息"的服务（已核实为打包产物），所以不做依赖它的通知。
const FEEDBACK_MAX = numOf('--feedback-max', process.env.WSL_AGENT_FEEDBACK_MAX || 50);
let feedbackItems = [];
let feedbackSeq = 0;
function emitFeedback(kind, { sha = '', summary = '', detail = '', next = [] } = {}) {
  const it = {
    id: ++feedbackSeq,
    at: new Date().toLocaleString('zh-CN', { hour12: false }),
    kind,
    sha: shaKey(sha || commitInfo().sha),
    summary: clipLine(summary).slice(0, 500),
    detail: clipLine(detail).slice(0, 4000),
    next: (Array.isArray(next) ? next : []).slice(0, 8).map((s) => clipLine(s).slice(0, 300)),
    ackedAt: '',
  };
  feedbackItems.push(it);
  if (feedbackItems.length > FEEDBACK_MAX) feedbackItems = feedbackItems.slice(-FEEDBACK_MAX);
  push(`[反馈] ${kind}：${it.summary}`, kind === 'pushed' ? 'ok' : 'warn');
  saveState();
  broadcastStatus();
  return it;
}
const feedbackUnacked = () => feedbackItems.filter((f) => !f.ackedAt);
const feedbackText = (v) => [
  `工作区反馈（未读 ${v.unacked} 条 · 共 ${v.items.length} 条 · ${v.at}）`,
  ...(v.items.length ? v.items.map((f) => [
    `#${f.id} [${f.kind}] ${f.at} · ${f.sha}`,
    `  ${f.summary}`,
    ...(f.detail ? f.detail.split('\n').map((l) => '  ' + l) : []),
    ...(f.next.length ? ['  建议下一步：', ...f.next.map((s) => '    · ' + s)] : []),
    f.ackedAt ? `  （已确认 ${f.ackedAt}）` : '  （**未确认**：处理完请 POST /feedback-ack {id}）',
  ].join('\n')) : ['（没有反馈）']),
  '',
].join('\n');
/** 推送时给 git 的**一次性凭据文件**路径：`-c credential.helper=store --file=<路径>` 里的值会被
 *  git 按 shell 规则再拆一次词，含空格的路径必须带引号（反斜杠在拆词里是转义符，一并换成正斜杠）。
 *  实测：仓库路径 `D:\github\OmniIPTV Engine\…` 不加引号时 store 收到空 `--file` → 打印 usage →
 *  回落到交互认证 → `could not read Username …: terminal prompts disabled`（2026-09-13）。 */
const gitHelperFileArg = (p) => `"${String(p).replace(/\\/g, '/').replace(/(["\\])/g, '\\$1')}"`;

/** `watch.ref` 是**远端跟踪引用**（`github/main`），**不是分支名** —— 直接拿它当 refspec 源会推错东西
 *  （2026-09-13 实测事故）：`git push github github/main` 把跟踪引用本身推成远端的
 *  `refs/remotes/github/main` → **`main` 一动不动**，远端还多了个垃圾引用；更糟的是 pre-push 钩子
 *  把它当"新分支"、只校验末端提交，门禁的逐提交判定被绕过。
 *  这里统一归一成**远端分支名**，最终推 `HEAD:refs/heads/<branch>`。
 *  `main` → `main`；`github/main` / `origin/main` → `main`；`HEAD`/`refs/remotes/…` → ''（交给调用方兜底）。 */
function pushBranchOf(ref) {
  const s = String(ref || '').trim();
  if (!s || s === 'HEAD' || s.startsWith('refs/remotes/') || s.startsWith('refs/tags/')) return '';
  if (s.startsWith('refs/heads/')) return s.slice('refs/heads/'.length);
  if (s.startsWith('refs/')) return '';
  const parts = s.split('/').filter(Boolean);
  if (parts.length <= 1) return parts[0] || '';
  return parts.slice(1).join('/');
}

/** 推送/清理共用的**一次性凭据上下文**：铺好凭据文件并给出前置的 git 参数（`-C` + `-c` 那几项）。
 *  调用方 `try { ...用 ctx.args... } finally { ctx.done() }`。失败时 `ctx.err` 就是可以直接回给面板的对象。 */
async function pushCredContext(ref) {
  let remote = '';
  try { remote = execFileSync('git', ['-C', WIN_REPO, 'remote', 'get-url', REMOTE_NAME], { encoding: 'utf8' }).trim(); } catch { remote = ''; }
  if (!remote) return { ok: false, err: { ok: false, blocked: true, ref, error: `读不到远端 ${REMOTE_NAME}` } };
  const isHttp = /^https?:\/\//i.test(remote);
  const repo = isHttp ? currentRepoKey() : '';
  let token = '';
  if (isHttp) {
    const r = await resolveRepoToken(repo, false, currentRepoRaw());
    if (!r.ok) {
      return { ok: false, err: { ok: false, blocked: true, ref, repo, error: `该仓库没有可用推送凭据（${repo}）：${r.warn || '未配置'}`, token: stripToken(r) } };
    }
    token = r.token;
  }
  const tmp = join(dirname(TOKEN_FILE), `push-cred-${process.pid}-${Date.now()}`);
  const args = ['-C', WIN_REPO];
  if (isHttp) {
    // ★ 一次性凭据文件的**内容形态**也是实测出来的（见 `.tmp/probe-credmatch.mjs`）：
    //   - 只写 host 级条目（`https://git:tok@github.com`）+ `credential.useHttpPath=true`
    //     → git 请求里带 path，而 store **匹配不到 host-only 条目** → 退化成交互认证 →
    //     `could not read Username for 'https://github.com/…': terminal prompts disabled`（2026-09-13 实测）；
    //   - 带 path 的条目（`…/CGG888/OmniIPTV_Engine.git`）在 useHttpPath 开/关**两种模式下都能命中**。
    //   两条都写：与 git 模式无关，且文件只有这一份凭据、用完 `finally` 删除。
    const ru = new URL(remote);
    const rawPath = ru.pathname.replace(/^\/+/, '');
    writeFileSync(tmp, `https://git:${token}@${ru.host}/${rawPath}\nhttps://git:${token}@${ru.host}\n`, { encoding: 'utf8', mode: 0o600 });
    // ★ `-c credential.helper=<值>` 的值**会被 git 再按 shell 规则拆词**（split_cmdline）：
    //   本仓库路径里有空格（`D:\github\OmniIPTV Engine\…`）→ 不加引号时 `store --file=D:\github\OmniIPTV`
    //   被拆成两段，store 收到空的 `--file` → 打印 usage，随后回落到交互认证（2026-09-13 实测；
    //   与 `storeCredEdit` 那条注释同一个坑，只是这次出在推送的 argv 上）。
    args.push('-c', 'credential.helper=', '-c', `credential.helper=store --file=${gitHelperFileArg(tmp)}`, '-c', 'credential.useHttpPath=true');
  }
  return {
    ok: true, args, token, isHttp, remote,
    tokenInfo: isHttp ? { ok: true, repo, fp: tokenFp(token) } : { ok: null, repo: '', note: '远端不是 https，无需凭据' },
    done: () => { try { rmSync(tmp, { force: true }); } catch { /* 忽略 */ } },
  };
}

/** 推送一次（`POST /push` 与"验收通过后自动推送"共用）。**先过与 pre-push 钩子同一套判定**（fail-closed）。 */
async function doPush(refWanted = '') {
  const wantRaw = String(refWanted || watch.ref || '');
  const head = commitInfo();
  // 目标分支：优先取显式 ref / watch.ref 归一后的分支名，其次用当前分支名
  const branch = pushBranchOf(wantRaw) || pushBranchOf(head.branch);
  const ref = branch ? `${REMOTE_NAME}/${branch}` : (wantRaw || `${REMOTE_NAME}/main`);
  if (!branch) {
    return { ok: false, blocked: true, ref, error: `解析不出要推送的分支名（ref=${wantRaw || '（空）'}）：用 POST /push {ref:"<分支名>"} 明确指定` };
  }
  // ★ 本地在别的分支上却往目标分支推 = 把 feature 分支的内容塞进 main。这种"意外合并"必须拦下
  //  （detached HEAD 不算：那正是"我已经验过这个提交，就推它"的正常用法）。
  const cur = String(head.branch || '');
  if (cur && cur !== 'HEAD' && cur !== branch) {
    return { ok: false, blocked: true, ref, error: `当前本地分支是 ${cur}，而推送目标是 ${branch}：先切到 ${branch}（或显式 POST /push {ref:"${cur}"}）` };
  }
  const verdict = pushReadinessRange(watch.ref, 'HEAD');
  if (!verdict.ok) return { ok: false, blocked: true, ref, error: verdict.reason, range: verdict.range };
  const ctx = await pushCredContext(ref);
  if (!ctx.ok) return ctx.err;
  const t0 = Date.now();
  let res = { code: -1, out: '', err: '' };
  try {
    // ★ 推的是 `HEAD:refs/heads/<branch>`，**不是** `watch.ref` 那个跟踪引用（见 pushBranchOf 的事故注释）。
    ctx.args.push('push', REMOTE_NAME, `HEAD:refs/heads/${branch}`);
    res = await runGit(ctx.args, 180000);
  } finally {
    ctx.done();
  }
  const seconds = Math.round((Date.now() - t0) / 1000);
  const summary = redactSecrets(String(res.err || res.out).trim().split('\n').filter(Boolean).slice(-3).join(' | '), [ctx.token]);
  const tokenInfo = ctx.tokenInfo;
  pushedCache.at = 0; // 让"已推送"立刻反映（否则要等 5s 缓存过期）
  if (res.code === 0) {
    push(`[推送] 成功 → ${REMOTE_NAME} ${ref}（HEAD → refs/heads/${branch}，${seconds}s）`, 'ok');
    broadcastStatus();
    return { ok: true, blocked: false, ref, branch, repo: ctx.isHttp ? currentRepoKey() : '', seconds, summary, token: tokenInfo };
  }
  push(`[推送] 失败 → ${REMOTE_NAME} ${ref}（${seconds}s）：${summary}`, 'error');
  broadcastStatus();
  return { ok: false, blocked: false, ref, branch, repo: ctx.isHttp ? currentRepoKey() : '', seconds, summary, error: summary || '推送失败', token: tokenInfo };
}

/** **只清一种东西**：远端上 `refs/remotes/<远端名>/*` 的垃圾引用 —— 那是"把远端跟踪引用当 refspec 源推出去"
 *  这个 bug 的产物（2026-09-13 事故，见 pushBranchOf）。**不接受任意 ref 名**（不做通用删除），
 *  模式写死、先列出再逐个删，删除结果进日志。 */
async function pushCleanup() {
  const ref = `${REMOTE_NAME}/refs-remotes`;
  const ctx = await pushCredContext(ref);
  if (!ctx.ok) return ctx.err;
  const t0 = Date.now();
  const deleted = [];
  try {
    const pat = `refs/remotes/${REMOTE_NAME}/*`;
    const ls = await runGit([...ctx.args, 'ls-remote', REMOTE_NAME, pat], 60000);
    if (ls.code !== 0) {
      const why = redactSecrets(String(ls.err || ls.out).trim().split('\n').filter(Boolean).slice(-1)[0] || `exit=${ls.code}`, [ctx.token]);
      push(`[清理] 列远端引用失败：${why}`, 'error');
      return { ok: false, ref, error: `列远端引用失败：${why}`, token: ctx.tokenInfo };
    }
    const names = String(ls.out).split('\n').map((l) => l.trim().split(/\s+/)[1]).filter((n) => n && n.startsWith(`refs/remotes/${REMOTE_NAME}/`));
    for (const n of names) {
      const r = await runGit([...ctx.args, 'push', REMOTE_NAME, '--delete', n], 120000);
      if (r.code === 0) deleted.push(n);
      else {
        const why = redactSecrets(String(r.err || r.out).trim().split('\n').filter(Boolean).slice(-1)[0] || `exit=${r.code}`, [ctx.token]);
        push(`[清理] 删除远端垃圾引用失败 ${n}：${why}`, 'warn');
      }
    }
  } finally {
    ctx.done();
  }
  const seconds = Math.round((Date.now() - t0) / 1000);
  push(`[清理] 远端 ${REMOTE_NAME} 的 refs/remotes/* 垃圾引用：删除 ${deleted.length} 个`
    + (deleted.length ? `（${deleted.join('、')}）` : '（没有）') + `（${seconds}s）`, deleted.length ? 'ok' : 'info');
  broadcastStatus();
  return { ok: true, ref, deleted, seconds, token: ctx.tokenInfo };
}
/** 给人和 AI 复制的**推送命令**：一律带 `-C "<仓库>"`。
 *  ★ 为什么不给裸 `git push github main`：用户在一个 shell 里跑它时，**cwd 是哪个仓库就推哪个仓库** ——
 *  实测用户在另一个工作区（SrcBox，只有 origin 没有 github 远端）里跑了它，得到
 *  `fatal: ambiguous argument 'github/main'` + `error: No such remote 'github'`，
 *  看上去像"工具坏了"，其实是命令没带仓库。带 `-C` 后在任何目录都对；路径用正斜杠
 *  （bash 里反斜杠是转义符，Windows 的 git 两种都认）。 */
const pushCmdFor = (branch) => `git -C "${String(WIN_REPO).replace(/\\/g, '/')}" push ${REMOTE_NAME} ${branch || 'main'}`;

/** `/status` 里的反馈摘要（**只回计数与最新一条**，不塞整个队列）。 */
function feedbackSummary() {
  const un = feedbackUnacked();
  const last = feedbackItems[feedbackItems.length - 1] || null;
  return { unacked: un.length, total: feedbackItems.length, last };
}

/** 同步读缓存（`/status` 用，**绝不在状态广播里同步 spawn git**）；没有结论就**后台补一次**。
 *  ★ 为什么不能只回"未探测"：`tokenCache` 只在内存里，**重启后就空了** —— 于是明明已经绑定过的仓库
 *  在面板上显示"未探测"，必须手动点一次「测试推送凭据」才正常（用户实测反馈）。这里按 `/health`、
 *  `/artifacts` 同一套口径处理：**快路径先回，后台刷新，落地后广播**。 */
let tokenResolveInflight = null;
let tokenAttemptAt = 0;
const TOKEN_RETRY_MS = numOf('--token-retry', process.env.WSL_AGENT_TOKEN_RETRY || 60000);
const TOKEN_SWEEP_MS = numOf('--token-sweep', process.env.WSL_AGENT_TOKEN_SWEEP || 300000);
/** 后台补一次凭据判定（不阻塞请求）。冷启动与长期运行都需要：外部可能在 GCM 里改过凭据。 */
function kickTokenResolve(force = false) {
  const repo = currentRepoKey();
  if (!repo || tokenResolveInflight) return;
  const now = Date.now();
  if (!force && now - tokenAttemptAt < TOKEN_RETRY_MS) return;
  const hit = tokenCache.get(repo);
  if (!force && hit && now - hit.at < TOKEN_SWEEP_MS) return;
  tokenAttemptAt = now;
  tokenResolveInflight = resolveRepoToken(repo, true, currentRepoRaw())
    .catch(() => null)
    .then((v) => {
      tokenResolveInflight = null;
      broadcastStatus();
      return v;
    });
}
function tokenSummary(repoKey) {
  const key = normRepo(repoKey);
  const hit = key ? tokenCache.get(key) : null;
  const v = hit ? hit.v : null;
  if (key && !v) kickTokenResolve();
  return {
    repo: key, ok: v ? v.ok : null, source: (v && v.source) || '', fp: (v && v.fp) || '',
    warn: (v && v.warn) || (v ? '' : '正在探测…（后台问一次 git 凭据，稍后自动显示）'),
    at: (v && v.at) || '', pending: !v, configured: !!GH_CREDS[key], credHelper: GH_CRED_HELPER,
  };
}

/** `/tokens` 的纯文本视图（给人/AI 读；**只有指纹**）。 */
const tokenText = (v) => [
  `GitHub 推送凭据（${v.at}）· 后端=${v.credHelper} · store 文件=${v.credFile}`,
  `当前工作区仓库：${v.currentRepo || '（读不到 github 远端）'}`,
  ...v.tokens.map((t) => `${t.ok ? '✓' : '✗'} ${t.repo}：来源=${t.source || '—'} 指纹=${t.fp || '—'}${t.warn ? ' ← ' + t.warn : ''}`),
  ...(v.storeEntries.length ? ['明文 store 条目（host / path / 用户 / 指纹）：',
    ...v.storeEntries.map((e) => `  ${e.host}/${e.path || '（host 级）'} · ${e.username} · ${e.fp}`)] : []),
  `口径：${v.hint}`,
  '',
].join('\n');

// --- GitHub 自动化链接（走认证 API 拿"真实 run 链接"）-------------------------
// 网页链接只能拼出 `/commit/<sha>` 这种通用页；"CI 跑了哪一次、结果如何"必须问 API。
// 本仓库是**私有**库，所以：① 链接必须用**全 40 位 sha**（缩写 + 子路径在私有库下解析不了）；
// ② 问 API 必须带 token —— 从 git 的 credential store 读（等同 git 自己的用法），
//    只在内存里用于请求头，**绝不落盘、绝不进日志**。
let ghTokenCache = null;
function githubToken() {
  if (ghTokenCache !== null) return ghTokenCache;
  let tok = process.env.GITHUB_TOKEN || process.env.GH_TOKEN || '';
  if (!tok) {
    try {
      const cred = join(process.env.USERPROFILE || homedir(), '.git-credentials');
      for (const line of (existsSync(cred) ? readFileSync(cred, 'utf8') : '').split('\n')) {
        const m = /^https:\/\/([^@/]+)@github\.com\/?$/.exec(line.trim());
        if (!m) continue;
        const t = (m[1].split(':')[1] || m[1]).trim();
        if (t.length > tok.length) tok = t;
      }
    } catch { /* 读不到就当没有 */ }
  }
  ghTokenCache = tok;
  return tok;
}
const ghCache = new Map();      // 短 sha → { at, commitUrl, runs:[{name,url,status,conclusion,event}], releaseUrl, note }
let ghOk = true;               // API 不可用（403/网络）时退避，别每轮都打
let ghRetryAt = 0;
const ghApi = async (path) => {
  const res = await fetch('https://api.github.com' + path, {
    headers: Object.assign(
      { accept: 'application/vnd.github+json', 'user-agent': 'wsl-agent' },
      githubToken() ? { authorization: 'Bearer ' + githubToken() } : {},
    ),
  });
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return res.json();
};
/** 刷新某几个提交的 GitHub 链接（异步、带缓存与退避），结果进 ghCache 供状态下发用。
 *  ★ 缓存键一律用 **7 位短 sha**（`shaKey`）：面板读的是短键（`commitList` 里 `ghCache.get(r.sha)`），
 *  而周期刷新过去拿 `fullSha`（40 位）当键 → **周期刷新的结果永远显示不出来**，同一提交还被问两次
 *  （限流消耗翻倍）。审计 C4。 */
async function refreshGhRuns(shas) {
  const web = remoteWebUrl();
  if (!web || !/github\.com/i.test(web)) return;
  const slug = web.replace(/^https?:\/\/github\.com\//i, '');
  const now = Date.now();
  if (!ghOk && now < ghRetryAt) return;
  const todo = [...new Set(shas.map((s) => shaKey(s)).filter(Boolean))].filter((k) => {
    const c = ghCache.get(k);
    return !c || now - c.at > 60000;
  }).slice(0, 3); // 一次最多问 3 个，别把限流吃满
  if (!todo.length) return;
  for (const s of todo) {
    // `s` 是 7 位短 sha；问 API 必须用**全 40 位**（GitHub 的 head_sha 用短 sha 一律 0 run）
    const full = gitRev(s) || '';
    const entry = { at: now, commitUrl: '', runs: [], releaseUrl: '', note: '' };
    if (!full) { entry.note = '本地解析不到该提交的全 sha（先 fetch）'; ghCache.set(s, entry); continue; }
    try {
      const runs = await ghApi(`/repos/${slug}/actions/runs?head_sha=${full}&per_page=20`);
      entry.runs = (runs.workflow_runs || []).map((r) => ({
        id: r.id || 0,
        name: r.name || r.path || 'workflow', url: r.html_url || '',
        status: r.status || '', conclusion: r.conclusion || '', event: r.event || '',
      }));
      const head = entry.runs[0];
      if (head) entry.commitUrl = ''; // 由下面的 commits 接口给权威地址
      const c = await ghApi(`/repos/${slug}/commits/${full}`);
      entry.commitUrl = c.html_url || '';
      ghOk = true;
    } catch (err) {
      entry.note = String(err.message || err);
      // 401/403（限流或无权限）、**429（主限流）**、5xx 都要退避：过去只认 40[13]，
      // 于是 429/5xx 期间每 60s 继续打、面板还反复刷同一条 note（审计 C4）。
      if (/^(401|403|429|5\d\d)\b/.test(entry.note.trim())) { ghOk = false; ghRetryAt = Date.now() + 5 * 60 * 1000; }
    }
    ghCache.set(s, entry);
  }
  broadcastStatus();
}

// --- GitHub run/job 日志（发版出问题时由**本地 WSL 侧**拉回来，不依赖外部 gh/技能）---
// 为什么放在 agent 里：token 已经在手上（credential store，只在内存用）、私有库的认证路径已经通了，
// 而"发版失败要看日志"这件事属于门禁链的延伸 —— 让面板/AI 都能一条 GET 拿到可读报告。
/** GitHub 的日志接口返回 **zip**（每个 job 一个 .txt）。这里只认 stored(0)/deflate(8)，
 *  够用且不必引入依赖；条目名在中央目录里，数据偏移必须按**本地文件头**重算（两者可不一致）。 */
function readZipEntries(buf) {
  const out = [];
  let eocd = -1;
  const floor = Math.max(0, buf.length - 22 - 65536); // 末尾注释最长 64KB
  for (let i = buf.length - 22; i >= floor; i -= 1) {
    if (buf.readUInt32LE(i) === 0x06054b50) { eocd = i; break; }
  }
  if (eocd < 0) return out;
  const count = buf.readUInt16LE(eocd + 10);
  let p = buf.readUInt32LE(eocd + 16);
  for (let n = 0; n < count && p + 46 <= buf.length; n += 1) {
    if (buf.readUInt32LE(p) !== 0x02014b50) break; // 中央目录签名
    const method = buf.readUInt16LE(p + 10);
    const compSize = buf.readUInt32LE(p + 20);
    const nameLen = buf.readUInt16LE(p + 28);
    const extraLen = buf.readUInt16LE(p + 30);
    const commentLen = buf.readUInt16LE(p + 32);
    const localOff = buf.readUInt32LE(p + 42);
    const name = buf.slice(p + 46, p + 46 + nameLen).toString('utf8');
    let text = '';
    try {
      const lNameLen = buf.readUInt16LE(localOff + 26);
      const lExtraLen = buf.readUInt16LE(localOff + 28);
      const dataAt = localOff + 30 + lNameLen + lExtraLen;
      const raw = buf.slice(dataAt, dataAt + compSize);
      text = (method === 0 ? raw : inflateRawSync(raw)).toString('utf8');
    } catch { text = ''; }
    out.push({ name, text });
    p += 46 + nameLen + extraLen + commentLen;
  }
  return out;
}

const GH_LOG_DIR = () => join(dirname(LOG_FILE), 'gh-logs');
/** `.tmp/gh-logs/` 按目录时间只留最近 N 个 run（避免"每次回查都永久落盘"的无界增长，审计 R10/E7）。 */
function pruneGhLogs() {
  if (!(GH_LOGS_KEEP > 0)) return 0;
  const root = GH_LOG_DIR();
  let dirs = [];
  try {
    dirs = readdirSync(root, { withFileTypes: true }).filter((d) => d.isDirectory())
      .map((d) => {
        const p = join(root, d.name);
        let mtime = 0;
        try { mtime = statSync(p).mtimeMs; } catch { /* 忽略 */ }
        return { p, name: d.name, mtime };
      }).sort((a, b) => b.mtime - a.mtime);
  } catch { return 0; }
  let removed = 0;
  for (const d of dirs.slice(GH_LOGS_KEEP)) {
    try { rmSync(d.p, { recursive: true, force: true }); removed += 1; } catch { /* 忽略 */ }
  }
  if (removed) push(`[gh-logs] 保留最近 ${GH_LOGS_KEEP} 个 run 的日志，已清理 ${removed} 个旧目录`, 'info');
  return removed;
}

/** 下载某个 run 的原始日志并落盘到 `.tmp/gh-logs/<run>/`（便于事后翻、也便于 AI 直接 read）。 */
async function ghFetchRunLogs(runId, slug) {
  const tok = githubToken();
  const res = await fetch(`https://api.github.com/repos/${slug}/actions/runs/${runId}/logs`, {
    // 这个接口返回 302 → 短期签名 URL，fetch 默认跟随；签名 URL **不接受** Authorization 头，
    // 但 GitHub 会在重定向时忽略它（实测可用）。
    headers: Object.assign({ 'user-agent': 'wsl-agent' }, tok ? { authorization: 'Bearer ' + tok } : {}),
  });
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  const buf = Buffer.from(await res.arrayBuffer());
  const dir = join(GH_LOG_DIR(), String(runId));
  try { mkdirSync(dir, { recursive: true }); } catch { /* 忽略 */ }
  const out = readZipEntries(buf).map((e) => {
    const safe = String(e.name).replace(/[\\/]/g, '_').replace(/^\.+/, '');
    const file = join(dir, /\.txt$/i.test(safe) ? safe : safe + '.txt');
    let saved = false;
    try { writeFileSync(file, e.text, 'utf8'); saved = true; } catch { /* 忽略 */ }
    return { name: e.name, file, text: e.text, saved };
  });
  pruneGhLogs();
  return out;
}

const GH_LOG_CACHE = new Map(); // runId → { at, text }
/** 某个 run 的可读报告：run 元信息 + 每个 job 的失败步骤 + 失败 job 日志尾部（含 error 行）。
 *  报告同时落盘 `report.md`，方便 AI/人直接看。 */
async function ghRunReport(runId, tailN = 60, save = true) {
  const web = remoteWebUrl();
  if (!web || !/github\.com/i.test(web)) throw new Error('没有 github 远端地址，定位不到仓库');
  const slug = web.replace(/^https?:\/\/github\.com\//i, '');
  const run = await ghApi(`/repos/${slug}/actions/runs/${runId}`);
  const jobs = await ghApi(`/repos/${slug}/actions/runs/${runId}/jobs?per_page=50`);
  const lines = [];
  lines.push(`# GitHub run ${runId} · ${run.name || run.path || ''}`);
  lines.push(`状态 ${run.status}/${run.conclusion || '—'} · event=${run.event} · branch=${run.head_branch || ''}`);
  lines.push(`sha ${run.head_sha || ''} · ${run.created_at || ''} → ${run.updated_at || ''}`);
  lines.push(`链接 ${run.html_url || ''}`);
  let note = '';
  let texts = [];
  if (save) {
    try { texts = await ghFetchRunLogs(runId, slug); }
    catch (err) { note = `⚠ 原始日志下载失败：${err.message}（下面只有 job/step 结论）`; }
  }
  const list = jobs.jobs || [];
  const failed = list.filter((j) => j.conclusion && !['success', 'skipped', 'neutral'].includes(j.conclusion));
  for (const j of list) {
    const steps = j.steps || [];
    lines.push('');
    lines.push(`## job「${j.name}」${j.status}/${j.conclusion || '—'}（${j.started_at || ''} → ${j.completed_at || ''}）`);
    // 步骤**全列**（✔ 成功 / ✖ 失败 / ⊘ 跳过）：全绿的 run 也要能一眼看出跑到哪、跳过了什么，
    // 只列失败步骤会让"发版成功"的报告变成一张白纸。
    for (const s of steps) {
      const mark = s.conclusion === 'success' ? '✔' : s.conclusion === 'skipped' ? '⊘' : (s.conclusion ? '✖' : '·');
      lines.push(`  ${mark} step ${s.number} ${s.name} → ${s.conclusion || s.status || '—'}`);
    }
    if (!steps.length) lines.push('  （该 run 没有 step 明细）');
  }
  // 日志尾部：优先给失败的 job（按名字匹配 zip 里的条目），没有失败就给最后 3 个
  const pick = (jobName) => texts.find((t) => String(t.name).includes(jobName))
    || texts.find((t) => String(t.name).replace(/[\\/]/g, '_').includes(String(jobName).replace(/[\\/]/g, '_')));
  const wanted = (failed.length ? failed : list.slice(-3)).map((j) => ({ job: j, log: pick(j.name) })).filter((x) => x.log);
  for (const { job, log } of wanted) {
    const all = String(log.text).replace(/\r/g, '').split('\n');
    const errs = all.filter((l) => /##\[error\]|\berror\[E\d+\]|panicked at|error:|FAILED|No such file|not found/i.test(l)).slice(0, 40);
    lines.push('');
    lines.push(`## 日志「${job.name}」${failed.length ? '（失败）' : ''}｜文件 .tmp/gh-logs/${runId}/${String(log.name).replace(/[\\/]/g, '_')}`);
    if (errs.length) { lines.push(`-- 关键行（${errs.length} 条，已截断）--`); lines.push(...errs); }
    lines.push(`-- 尾部 ${tailN} 行 --`);
    lines.push(...all.slice(-tailN));
  }
  if (note) lines.splice(4, 0, note);
  const text = lines.join('\n');
  if (save) {
    try { writeFileSync(join(GH_LOG_DIR(), String(runId), 'report.md'), text, 'utf8'); } catch { /* 忽略 */ }
  }
  GH_LOG_CACHE.set(String(runId), { at: Date.now(), text });
  // 按插入顺序裁到上限（Map 保序 → 删最旧的键）；整份报告文本可能几百 KB，不能无界留
  while (GH_LOG_CACHE.size > GH_LOG_CACHE_MAX) {
    const oldest = GH_LOG_CACHE.keys().next().value;
    GH_LOG_CACHE.delete(oldest);
  }
  return { run, text, failed: failed.length, files: texts.map((t) => t.file) };
}

/** 某个 sha 上**最近的** run（发版/推送后按提交定位用）。 */
async function ghRunsForSha(sha) {
  const web = remoteWebUrl();
  if (!web || !/github\.com/i.test(web)) throw new Error('没有 github 远端地址，定位不到仓库');
  const slug = web.replace(/^https?:\/\/github\.com\//i, '');
  const r = await ghApi(`/repos/${slug}/actions/runs?head_sha=${sha}&per_page=20`);
  return { slug, runs: r.workflow_runs || [] };
}

// --- 磁盘守护 / 环境自检 / 发版预检（审计"专业化"三件套）------------------------
/** WSL 根分区可用空间低于这个值就**不启动 build**（把"编到一半 ENOSPC"变成"先清盘再说"）。 */
const DISK_BLOCK_BYTES = numOf('--disk-block-bytes', process.env.WSL_AGENT_DISK_BLOCK || 4294967296); // 4 GiB
const DISK_WARN_BYTES = numOf('--disk-warn-bytes', process.env.WSL_AGENT_DISK_WARN || 10737418240);   // 10 GiB
const fmtGiB = (b) => `${(Number(b || 0) / 1073741824).toFixed(1)} GiB`;

let healthCache = { at: 0, v: null };
/** 磁盘体检的**新鲜阈值**：超过它就算"旧"（`/health` 会先回旧值 + 后台刷新，而不是让页面干等 `du`）。 */
const HEALTH_TTL_MS = numOf('--health-ttl', process.env.WSL_AGENT_HEALTH_TTL || 60000);
/** 后台刷新中的体检（去重：多个请求同时发现过期也只跑一次 `du`）。 */
let healthInflight = null;
/** 只取根分区余量（`df`，~0.3s）。**build 前的硬闸只需要这个数** —— 不必等 `du` 那十几秒，
 *  也不能只信一份几小时前的缓存（`healthInfo` 的缓存只有 60s，但面板可能半天没访问过）。
 *  同步实现：`runPipeline` 本身是同步函数（返回 `{ok, run, done}`，调用方不等它），那里取不了 await。
 *  一次 WSL 冷启动 ~200ms，且只在**要出包**时执行一次，相对一次构建可忽略。 */
function diskFreeSync() {
  try {
    const out = execFileSync(WSL_EXE, ['-d', DISTRO, '-e', 'bash', '-lc', 'df -Pk / 2>/dev/null | tail -n +2'], { encoding: 'utf8' });
    const f = stripWslNoise(out).trim().split(/\s+/);
    if (f.length >= 5 && /^\d+$/.test(f[1])) return { availBytes: Number(f[3]) * 1024, usedPct: f[4], at: Date.now() };
  } catch { /* 取不到就退回缓存值 */ }
  return null;
}
/** 磁盘体检：WSL 根分区 + 各占地目录 + Windows 侧盘余量。`du` 慢 → 结果缓存。
 *  用途有二：给面板/AI 一个"还差多少空间"的数字；build 前给**硬门禁**一个余量数字（见 runPipeline）。 */
async function healthInfo(force = false) {
  if (!force && healthCache.v && Date.now() - healthCache.at < HEALTH_TTL_MS) return healthCache.v;
  const script = [
    'df -Pk / 2>/dev/null | tail -n +2',
    'echo "---"',
    `for d in "$HOME/${WSL_HOME_REPO}" "$HOME/${WSL_HOME_REPO}/target" "$HOME/${WSL_HOME_REPO}/dist" "$HOME/.rustup" "$HOME/opt"; do`,
    '  [ -e "$d" ] && printf "DIR|%s|%s\\n" "$d" "$(du -s -k "$d" 2>/dev/null | cut -f1)"',
    'done',
  ].join('\n'); // ★ 必须按**换行**拼：用 '; ' 拼会把 `do` 变成 `do;`（bash 语法错）→ 整段无输出，数据全 0
  const { out } = await wslRun(script);
  const wsl = { fs: '/', sizeBytes: 0, usedBytes: 0, availBytes: 0, usedPct: '' };
  const dirs = {};
  for (const line of String(out).split('\n')) {
    if (line.startsWith('DIR|')) {
      const [, p, kb] = line.split('|');
      dirs[p.replace(/^.*\/([^/]+)$/, '$1')] = Number(kb) * 1024;
      continue;
    }
    const f = line.trim().split(/\s+/); // Filesystem 1024-blocks Used Available Capacity Mounted
    if (f.length >= 5 && /^\d+$/.test(f[1])) {
      wsl.sizeBytes = Number(f[1]) * 1024; wsl.usedBytes = Number(f[2]) * 1024;
      wsl.availBytes = Number(f[3]) * 1024; wsl.usedPct = f[4];
    }
  }
  let winFree = 0;
  try { const st = statfsSync(WIN_REPO); winFree = Number(st.bavail) * Number(st.bsize); } catch { /* 忽略 */ }
  const level = wsl.availBytes && wsl.availBytes < DISK_BLOCK_BYTES ? 'block'
    : (wsl.availBytes && wsl.availBytes < DISK_WARN_BYTES ? 'warn' : 'ok');
  const suggest = [];
  if (dirs.target > 2 * 1073741824) suggest.push(`WSL 构建缓存 target ${fmtGiB(dirs.target)}：可「清理」（cargo clean）或定向 cargo clean -p <crate>`);
  if (level !== 'ok') suggest.push(`WSL 根分区仅剩 ${fmtGiB(wsl.availBytes)}（阈值 warn ${fmtGiB(DISK_WARN_BYTES)} / block ${fmtGiB(DISK_BLOCK_BYTES)}）——build 前会拒绝启动`);
  const v = { ok: level !== 'block', level, at: new Date().toLocaleString('zh-CN', { hour12: false }),
    wsl, dirs, windows: { repoFreeBytes: winFree, repoFree: fmtGiB(winFree) },
    thresholds: { warnBytes: DISK_WARN_BYTES, blockBytes: DISK_BLOCK_BYTES }, suggest };
  healthCache = { at: Date.now(), v };
  return v;
}
const healthText = (h) => [
  `磁盘体检（${h.at}）level=${h.level}`,
  `WSL ${h.wsl.fs}：${fmtGiB(h.wsl.sizeBytes)} 总 / ${fmtGiB(h.wsl.usedBytes)} 已用（${h.wsl.usedPct}）/ 可用 ${fmtGiB(h.wsl.availBytes)}`,
  `WSL 占地：${Object.entries(h.dirs).map(([k, v2]) => `${k}=${fmtGiB(v2)}`).join(' ')}`,
  `Windows 侧仓库所在盘可用：${h.windows.repoFree}`,
  ...(h.suggest.length ? ['建议：', ...h.suggest.map((s2) => '  · ' + s2)] : []),
  '',
].join('\n');

let doctorCache = { at: 0, v: null };/** **环境自检**：把"环境漂移"这一整类失败前置。每一项 `ok=0|1`，附 detail 与可复制的 hint。 */
async function doctorInfo(force = false) {
  if (!force && doctorCache.v && Date.now() - doctorCache.at < 60000) return doctorCache.v;
  const script = [
    'echo "wsl|$(. /etc/os-release 2>/dev/null; echo "$PRETTY_NAME")|$(uname -r)|nproc=$(nproc)"',
    'echo "rustc|$(rustc --version 2>&1)|$(cargo --version 2>&1)"',
    'echo "toolchain-pin|$(grep -m1 channel rust-toolchain.toml 2>/dev/null | tr -d " \\r")"',
    'echo "components|$(rustup component list --installed 2>/dev/null | tr "\\n" ",")"',
    'echo "targets|$(rustup target list --installed 2>/dev/null | tr "\\n" ",")"',
    'echo "zig|$(zig version 2>&1)"',
    // `cargo zigbuild` 不认识 --version（实测报 unexpected argument）→ 用 cargo install --list 认版本
    'echo "zigbuild|$(cargo install --list 2>/dev/null | grep -A1 "^cargo-zigbuild" | tr "\\n" " " | sed "s/  */ /g")"',
    `echo "musl|$(command -v x86_64-linux-musl-gcc || command -v musl-gcc || echo none)"`,
    `echo "zstd|$(command -v zstd || echo none)"`,
    `echo "sdk|$(ls -d "$HOME"/opt/*openwrt*sdk* 2>/dev/null | head -1 || echo none)"`,
    `echo "jobs|$(echo "${CARGO_JOBS_TOTAL}")"`,
    // WSL 构建树里"源码已删但树里还在"的文件（sync 不带 --delete 的后果）
    `echo "stale|$(cd "$HOME/${WSL_HOME_REPO}" 2>/dev/null && ls -A | grep -vE '^(target|dist|\\.git)$' | head -20 | tr "\\n" "," )"`,
  ].join('; ');
  const { out } = await wslRun(script);
  const get = (k) => {
    const line = String(out).split('\n').find((l) => l.startsWith(k + '|'));
    return line ? line.slice(k.length + 1) : '';
  };
  const comps = get('components');
  const targets = get('targets');
  const checks = [
    { id: 'wsl', ok: !!get('wsl'), detail: get('wsl') },
    { id: 'rustc', ok: /rustc 1\.\d+/.test(get('rustc')), detail: get('rustc').replace(/\|/g, ' · ') },
    { id: 'toolchain-pin', ok: /1\.\d+/.test(get('toolchain-pin')), detail: get('toolchain-pin') || '（没有 rust-toolchain.toml）', hint: 'rust-toolchain.toml 必须钉住与 CI 相同的版本（否则体积/产物不可复现）' },
    { id: 'clippy/rustfmt', ok: /clippy/.test(comps) && /rustfmt/.test(comps), detail: comps || '（读不到组件）', hint: 'rustup component add clippy rustfmt' },
    { id: 'targets', ok: /x86_64-unknown-linux-musl/.test(targets), detail: targets, hint: 'rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf' },
    { id: 'zig', ok: /^0\./.test(get('zig')), detail: get('zig'), hint: '见 packaging/build-arch-local.sh 顶部注释（WSL1 上 zig 交叉会 CacheCheckFailed，只作后备）' },
    { id: 'zigbuild', ok: /cargo-zigbuild/.test(get('zigbuild')), detail: get('zigbuild') || '（没装）', hint: 'cargo install --locked cargo-zigbuild --version 0.21.8（与 CI 同版本）' },
    { id: 'musl-wrapper', ok: get('musl') !== 'none', detail: get('musl'), hint: 'bash packaging/bootstrap-musl-x86_64.sh' },
    { id: 'zstd', ok: get('zstd') !== 'none', detail: get('zstd'), hint: '免 sudo 自举见 packaging/build-mipsel-local.sh' },
    { id: 'openwrt-sdk', ok: get('sdk') !== 'none', detail: get('sdk'), hint: '首次跑 mipsel 构建会自动下载 SDK' },
    { id: 'cargo-jobs', ok: true, detail: `门禁统一 export CARGO_BUILD_JOBS=${get('jobs')}（check/test/build 都限并发）` },
    { id: 'remote', ok: remoteWebUrl() !== '', detail: remoteWebUrl() || '（读不到 github 远端；发版/链接功能不可用）' },
    { id: 'token', ok: !!githubToken(), detail: githubToken() ? '已从 credential store 读到（只内存使用）' : '没有 token（/gh-log 与 run 链接不可用）' },
  ];
  const stale = get('stale').split(',').filter(Boolean);
  checks.push({ id: 'sync-tree', ok: stale.length === 0, detail: stale.length ? `WSL 树里有 ${stale.length} 项非 build 产物：${stale.slice(0, 6).join(' ')}` : '（无多余文件）', hint: '如出现"源码已删但树里还在"，说明 sync 没清旧文件（重建一次：面板「同步源码」）' });
  // GitHub 访问通道：**按 mode 要求**判是否必须有可用通道（auto 只要有一条能用就算过），
  // 代理那条只在"mode=proxy 或开了 WSL 内代理"时才作硬判 —— 否则本机直连可用时会被误报成红。
  const net = await netInfo(false);
  const chOf = (id) => net.channels.find((c) => c.id === id) || null;
  const direct = chOf('direct'), prox = chOf('proxy'), mir = chOf('mirror');
  const need = GH_MODE === 'direct' ? direct : GH_MODE === 'proxy' ? prox
    : GH_MODE === 'mirror' ? mir : (direct && direct.ok ? direct : prox);
  const chText = (c) => (c ? `${c.id}=${c.ok ? '✓' : '✗'}${c.ms}ms${c.detail ? ' ' + c.detail : ''}${c.note ? ' ← ' + c.note : ''}` : '');
  checks.push({
    id: 'gh-access',
    ok: !!(need && need.ok),
    detail: `mode=${GH_MODE} 生效=${net.apiChannel || '无可用通道'}｜${[direct, prox, mir].filter(Boolean).map(chText).join('｜')}`,
    hint: GH_MODE === 'proxy' ? `本地代理不可用：确认它在本机监听（${GH_PROXY || '未配置'}）` : '直连与代理都不通：检查网络/代理端口，或把「公共镜像」用于公开下载',
  });
  if (GH_MODE === 'proxy' || GH_WSL_PROXY) {
    checks.push({ id: 'gh-proxy', ok: !!(prox && prox.ok), detail: chText(prox) || `未配置代理（${GH_PROXY || '空'}）`, hint: `本地代理 ${GH_PROXY} 连不上：确认端口/进程（WSL1 与 Windows 共用网络栈，WSL 内也是 127.0.0.1）` });
  }
  if (GH_MODE === 'mirror') {
    checks.push({ id: 'gh-mirror', ok: !!(mir && mir.ok), detail: chText(mir) || `未配置镜像（${GH_MIRROR || '空'}）`, hint: `镜像 ${GH_MIRROR} 取不到公开文件：换个节点（点「测试 GitHub 通道」看候选）` });
  }
  if (GH_WSL_PROXY && GH_PROXY) {
    checks.push({ id: 'gh-wsl-proxy', ok: true, detail: `门禁命令内 export http(s)_proxy=${GH_PROXY}（cargo/rustup/SDK 下载也走代理）` });
  }
  // 推送凭据（**按仓库**）：只报来源/指纹，绝不报真值
  {
    const repo = currentRepoKey();
    const t = repo ? await resolveRepoToken(repo, false, currentRepoRaw()) : null;
    checks.push(t ? {
      id: 'gh-token',
      ok: !!t.ok,
      detail: `${t.repo}：来源=${t.source || '—'} 指纹=${t.fp || '—'}（后端 ${GH_CRED_HELPER}）${t.warn ? '｜' + t.warn : ''}`,
      hint: `在该仓库上「绑定」（拉起 git 凭据）或执行：printf 'protocol=https\\nhost=<host>\\npath=<owner/repo.git>\\n\\n' | git -c credential.useHttpPath=true credential approve`,
    } : { id: 'gh-token', ok: false, detail: '读不到 git 的 github 远端地址', hint: 'git remote get-url github' });
  }
  const v = { ok: checks.every((c) => c.ok), at: new Date().toLocaleString('zh-CN', { hour12: false }), checks };
  doctorCache = { at: Date.now(), v };
  return v;
}
const doctorText = (d) => [
  `环境自检（${d.at}）：${d.ok ? '全部通过' : '有问题项（见下）'}`,
  ...d.checks.map((c) => `${c.ok ? '✓' : '✗'} ${c.id}：${c.detail}${c.hint && !c.ok ? `\n    ↳ ${c.hint}` : ''}`),
  '',
].join('\n');

/** **发版预检**：打 tag 是唯一不可逆的公开动作，动作前把"能用机器判的"全判一遍。
 *  全部复用已有函数（判定口径与门禁/钩子一致），只加"预检"这一层。 */
function releasePreflight(tagRaw) {
  const tag = String(tagRaw || '').trim();
  const blockers = [], warnings = [], oks = [];
  const head = gitRev('HEAD') || '';
  const short = shaKey(head);
  const rec = commitArchive.get(short) || null;
  // 1) 版本号与 tag 一致
  let ver = '';
  try { ver = (/^\s*version\s*=\s*"([^"]+)"/m.exec(readFileSync(join(WIN_REPO, 'Cargo.toml'), 'utf8')) || [])[1] || ''; } catch { /* 忽略 */ }
  if (!tag) blockers.push({ id: 'tag', msg: '需要 ?tag=vX.Y.Z' });
  else if (tag.replace(/^v/, '') !== ver) blockers.push({ id: 'version', msg: `Cargo.toml version=${ver || '?'} 与 tag ${tag} 不一致`, fix: '改 [workspace.package] version（或换个 tag）' });
  else oks.push({ id: 'version', msg: `版本一致：${ver}` });
  // 2) tag 是否已存在（重打要显式 force）
  const tags = tagMap();
  const exists = [...tags.values()].includes(tag);
  if (exists) warnings.push({ id: 'tag-exists', msg: `tag ${tag} 已存在：重打会移动它（CI 也会重跑一次全量构建）` });
  // 3) 该提交已推送
  if (!pushedSet().has(short)) blockers.push({ id: 'pushed', msg: `${short} 还没推到 ${watch.ref}`, fix: pushCmdFor('main') });
  else oks.push({ id: 'pushed', msg: `已推送：${short} 在 ${watch.ref} 上` });
  // 4) 工作树干净
  if (!treeClean()) blockers.push({ id: 'dirty', msg: '工作树不干净（tag 会指向一个不是工作树内容的提交）', fix: '先提交' });
  else oks.push({ id: 'clean', msg: '工作树干净' });
  // 5) 门禁 + 验收（与钩子同一套结论）
  const p = pushReadiness(head);
  if (!p.ok) blockers.push({ id: 'push-check', msg: p.reason, fix: '跑门禁 / 做实体机验收' });
  else oks.push({ id: 'push-check', msg: p.reason });
  // 6) 体积预算（用归档里留痕的二进制体积，与本地 build 阶段的判定同一把尺子）
  const sizeRows = [];
  for (const rr of commitArchive.values()) {
    for (const [arch, bytes] of Object.entries(rr.binaryBytes || {})) sizeRows.push({ sha: rr.sha, arch, bytes: Number(bytes) });
  }
  const over = SIZE_BUDGET_BYTES > 0 ? sizeRows.filter((s2) => s2.bytes > SIZE_BUDGET_BYTES) : [];
  if (over.length) {
    blockers.push({ id: 'size', msg: `最近的构建已超预算：${over.slice(-3).map((s2) => `${s2.arch} ${s2.bytes} B`).join('、')} > ${SIZE_BUDGET_BYTES} B`, fix: '瘦身，或在设置里上调「体积预算」（CI 的 release.yml 是同一把尺子）' });
  } else if (SIZE_BUDGET_BYTES <= 0) {
    oks.push({ id: 'size', msg: '体积预算守护已关闭（sizeBudgetBytes=0，不再按体积判红）' });
  } else if (sizeRows.length) oks.push({ id: 'size', msg: `体积在预算内（最近 ${sizeRows.length} 次构建的最大 ${Math.max(...sizeRows.map((s2) => s2.bytes))} B ≤ ${SIZE_BUDGET_BYTES} B）` });
  // 7) CI 会编哪些架构 vs 本地出过哪些包
  const wanted = ['amd64']; // CI 当前矩阵（release.yml 的 ALL_TARGETS 被砍到只剩 amd64）
  const have = [...new Set(artifacts.map((a) => (SHA_IN_NAME_RE.exec(a.name) || [])[0]).filter(Boolean))];
  const missing = wanted.filter((w) => !artifacts.some((a) => new RegExp(`-openwrt-${w}\\.tar\\.gz$`).test(a.name)));
  if (missing.length) warnings.push({ id: 'artifacts', msg: `本地还没有 CI 会编的架构包：${missing.join(',')}（发版产物以 CI 为准，本地包只是自测）` });
  else oks.push({ id: 'artifacts', msg: `本地已有 CI 目标架构的包（${wanted.join(',')}）；架构吻合=${have.length ? '部分' : '未知'}` });
  // 8) GitHub 侧可用性（token 在不在）
  if (!githubToken()) warnings.push({ id: 'gh-token', msg: '没有 GitHub token：发版后无法用 /gh-log 读运行日志', fix: '确认 ~/.git-credentials 里有 github 凭据' });
  const plan = [
    exists ? `# tag 已存在，重打请确认：git tag -f ${tag} && git -C "${String(WIN_REPO).replace(/\\/g, '/')}" push -f ${REMOTE_NAME} refs/tags/${tag}`
      : `git -C "${String(WIN_REPO).replace(/\\/g, '/')}" tag -a ${tag} -m "${tag}"`,
    `git -C "${String(WIN_REPO).replace(/\\/g, '/')}" push ${REMOTE_NAME} refs/tags/${tag}`,
  ];
  return { ok: blockers.length === 0, tag, sha: short, version: ver, blockers, warnings, oks, plan };
}
const releaseText = (r) => [
  `发版预检：${r.ok ? '可以打 tag' : '还有阻塞项'}（tag=${r.tag || '?'} sha=${r.sha || '?'} version=${r.version || '?'}）`,
  ...(r.blockers.length ? ['阻塞：', ...r.blockers.map((b) => `  ✗ ${b.id}：${b.msg}${b.fix ? `  → ${b.fix}` : ''}`)] : []),
  ...(r.warnings.length ? ['警告：', ...r.warnings.map((b) => `  ! ${b.id}：${b.msg}${b.fix ? `  → ${b.fix}` : ''}`)] : []),
  ...(r.oks.length ? ['通过：', ...r.oks.map((b) => `  ✓ ${b.id}：${b.msg}`)] : []),
  '计划：',
  ...r.plan.map((l) => '  ' + l),
  '',
].join('\n');

function emit(event) {  const payload = `data: ${JSON.stringify(event)}\n\n`;
  for (const res of [...clients]) {
    // 半开连接上 write 会 EPIPE/ERR_STREAM_WRITE_AFTER_END，一个坏连接不能拖垮整轮广播
    if (res.writableEnded || res.destroyed) { clients.delete(res); continue; }
    try { res.write(payload); } catch { clients.delete(res); }
  }
}

// SSE 心跳：长时间无数据时中间层/浏览器会掐连接，定期发注释行保活（客户端 EventSource 忽略注释）
const heartbeat = setInterval(() => {
  for (const res of [...clients]) {
    if (res.writableEnded || res.destroyed) { clients.delete(res); continue; }
    try { res.write(': ka\n\n'); } catch { clients.delete(res); }
  }
}, 20000);
heartbeat.unref?.();

function push(text, level = 'info') {
  const entry = { ts: now(), line: text, level };
  buffer.push(entry);
  if (buffer.length > BUFFER_MAX) buffer.splice(0, buffer.length - BUFFER_MAX);
  emit({ type: 'log', ...entry });
  queueLogLine(`[${new Date().toISOString()}][${level}] ${text}\n`);
}

// 日志落盘攒批：流式构建每分钟上千行，逐行 appendFileSync 等于在事件循环里做上千次
// 同步 open/write/close。攒 200ms 一次写，代价是一次系统调用。
let logChunks = [];
let logTimer = null;
function queueLogLine(line) {
  logChunks.push(line);
  if (!logTimer) logTimer = setTimeout(flushLog, LOG_FLUSH_MS);
}
function flushLog() {
  if (logTimer) { clearTimeout(logTimer); logTimer = null; }
  if (!logChunks.length) return;
  const data = logChunks.join('');
  logChunks = [];
  try {
    appendFileSync(LOG_FILE, data);
    rotateLogIfNeeded(); // 每次 flush 检查一次大小，代价是一个 statSync（每秒最多 5 次）
  } catch { /* 日志写失败不影响功能 */ }
}
/** 按大小轮转：超限就把尾部若干行留下重写。**行数和字节数都要卡**——只按行截断时，
 *  一条超长行（rustc 偶尔会吐很长的一行）就能让"轮转"后文件依旧超标。 */
function rotateLogIfNeeded() {
  if (!(LOG_MAX_BYTES > 0)) return;
  try {
    if (statSync(LOG_FILE).size < LOG_MAX_BYTES) return;
    const lines = readFileSync(LOG_FILE, 'utf8').split(/\r?\n/).filter(Boolean).slice(-LOG_KEEP_LINES);
    const cap = Math.max(64 * 1024, Math.floor(LOG_MAX_BYTES / 2));
    const kept = [];
    let bytes = 0;
    for (let i = lines.length - 1; i >= 0; i--) {
      const b = Buffer.byteLength(lines[i]) + 1;
      if (bytes + b > cap) break;
      bytes += b;
      kept.push(lines[i]);
    }
    kept.reverse();
    // ★ 至少留一行：如果**最新一行本身就超上限**，上面的循环第一次就 break，kept 会是空 ——
    // 旧实现于是把整份日志清空（"最需要日志的时刻历史全丢"，审计 R12）。这里把它截断后保留。
    if (!kept.length && lines.length) {
      const last = lines[lines.length - 1];
      kept.push(last.slice(0, cap - 64) + '…（单行超上限，已截断）');
      bytes = Buffer.byteLength(kept[0]) + 1;
    }
    // 原子替换：轮转中途被杀不能留下半截文件
    const tmpFile = `${LOG_FILE}.rotating`;
    writeFileSync(tmpFile, kept.length ? `${kept.join('\n')}\n` : '');
    renameSync(tmpFile, LOG_FILE);
    push(`日志已轮转（超过 ${(LOG_MAX_BYTES / 1048576).toFixed(1)} MiB，保留最后 ${kept.length} 行 / ${(bytes / 1024).toFixed(0)} KiB）`, 'warn');
  } catch { /* 轮转失败不致命 */ }
}

function levelOf(line) {
  const s = line.trim();
  if (/^warning/i.test(s)) return 'warn';
  if (NOISE_LINE_RE.test(s)) return 'info';
  if (ERROR_LINE_RE.test(s)) return 'error';
  if (/warning/i.test(s)) return 'warn';
  return 'info';
}

/** 运行中任务的实时快照。**不调 git**（status() 会调），所以可以随错误行高频 emit。 */
function liveInfo(l) {
  return {
    id: l.id,
    action: l.action,
    cmd: l.cmd,
    stage: l.stage || '',
    seconds: Math.round((Date.now() - l.startedAt) / 1000),
    commit: l.commit,
    errorCount: l.errors.length,
    errorKind: l.errors.length ? classifyError(l.errors[0]) : 'none',
    errors: l.errors.slice(-20),
  };
}
/** 并行扇出时会有多个任务同时在跑 —— 逐个给一份实时快照（页面把它们都画成"运行中"行）。 */
const runningList = () => [...activeJobs.values()].map(liveInfo);

/** 流水线快照：阶段状态就是"门禁跑到哪一步了"的唯一答案（面板的阶段徽标用它）。 */
function runInfo() {
  const r = currentRun;
  if (!r) return null;
  return {
    id: r.id,
    label: r.label,
    commit: r.sha,
    state: r.state,
    note: r.note || '',
    seconds: Math.round((Date.now() - r.startedAt) / 1000),
    stages: r.stages.map((s) => ({
      name: s.name, state: s.state, exitCode: s.exitCode, durationMs: s.durationMs, error: s.error || '',
    })),
  };
}

/** `running` 是给"一个任务"用的旧口径：单任务原样返回；流水线/并行时**聚合**成一条
 *  （id 用流水线号，action 用流水线名，错误合并到一张卡里），页面再按 run.stages 画细粒度状态。 */
function runningInfo() {
  const list = [...activeJobs.values()];
  if (!list.length) return currentRun ? Object.assign(liveInfo(currentRun), { id: currentRun.id, action: currentRun.label }) : null;
  const primary = list[0];
  if (list.length === 1 && !currentRun) return liveInfo(primary);
  const errors = list.flatMap((l) => l.errors).slice(0, 20);
  return {
    id: currentRun ? currentRun.id : primary.id,
    action: currentRun ? currentRun.label : list.map((l) => l.action).join(' ∥ '),
    cmd: primary.cmd,
    stage: primary.stage || '',
    seconds: Math.round((Date.now() - (currentRun ? currentRun.startedAt : primary.startedAt)) / 1000),
    commit: primary.commit,
    errorCount: errors.length,
    errorKind: errors.length ? classifyError(errors[0]) : 'none',
    errors,
    parallel: list.length,
  };
}

function status() {
  // 一次广播只读一次 HEAD（原来这里调了两次 commitInfo，相等但白 fork 两次 git）
  const head = commitInfo();
  return {
    type: 'status',
    repo: WIN_REPO,
    wslRepo: `~/${WSL_HOME_REPO}`,
    distro: DISTRO,
    pullDir: PULL_DIR,
    keepArtifacts: KEEP_ARTIFACTS,
    logFile: LOG_FILE,
    // GitHub run 原始日志的落点（面板「日志」按钮 / `GET /gh-log` 会写到这里，便于事后翻）
    ghLogDir: GH_LOG_DIR(),
    stateFile: STATE_FILE,
    lockFile: LOCK_FILE,
    tokenFile: TOKEN_FILE,
    port: PORT,
    url: `http://${HOST}:${PORT}/`,
    // 给人和 AI 复制的推送命令（**带 -C "<仓库>"**，在任何目录执行都对；见 pushCmdFor 的事故注释）
    pushCmd: pushCmdFor('main'),
    workspace: WIN_REPO,
    limits: { jobTimeoutMs: JOB_TIMEOUT_MS, idleTimeoutMs: IDLE_TIMEOUT_MS, streamTimeoutMs: STREAM_TIMEOUT_MS, historyMax: HISTORY_MAX, logMaxBytes: LOG_MAX_BYTES, refreshMs: REFRESH_MS, ghRefreshMs: GH_REFRESH_EVERY * Math.max(2000, REFRESH_MS), sizeBudgetBytes: SIZE_BUDGET_BYTES, cargoJobs: CARGO_JOBS_TOTAL, ghLogsKeep: GH_LOGS_KEEP },
    // HEAD 自身的类型（单提交口径）—— 给面板显示"这个提交要不要门禁"用；
    // 门禁决策用的是**区间**口径（自上次已处理以来），两者刻意分开，别混。
    commit: Object.assign(head, { kind: classifyChange(head.sha).kind }),
    running: runningInfo(),
    // 并行扇出时"当前任务"不止一个：页面逐行画运行中任务（running 是聚合口径，保持兼容）
    runningList: runningList(),
    run: runInfo(),
    lastJob: history[history.length - 1] || null,
    history: history.slice(-HISTORY_MAX),
    commits: commitList(),
    accept: { checks: ACCEPT_CHECKS, deployHint: DEPLOY_HINT, states: ACCEPT_STATES },
    // 远端网页地址：页面里所有 commit 字段都靠它拼 GitHub 链接（私有库要用**全 sha**）
    webUrl: remoteWebUrl(),
    // 面板按这些条渲染"门禁将执行什么"，与真实管线共用 gateSteps/gateStages 构造（避免界面说的和跑的不一样）
    gate: {
      test: GATE_TEST,
      productSteps: gateSteps(undefined, wantsTest('code')), // 进产物的改动
      toolsSteps: gateSteps([], wantsTest('tools')),         // 工具改动（不出包）
      // 展示用的形状：并行扇出的归档用 ∥ 连（"会同时跑"这件事必须在界面上看得出来）
      productChain: gateStepsLabel(undefined, wantsTest('code')),
      toolsChain: gateStepsLabel([], wantsTest('tools')),
      maxParallel: MAX_PARALLEL,
    },
    watch: { on: watch.on, mode: watch.mode, arch: watch.arch, ref: watch.ref, lastBuiltSha: watch.lastBuiltSha, lastAutoSha: watch.lastAutoSha, lastAutoAt: watch.lastAutoAt, intervalMs: AUTO_POLL_MS },
    // GitHub 访问通道：只回**缓存**的结论（状态每 10s 广播，绝不能在这里打网络）。现场实测走 `/net`。
    net: netSummary(),
    // 推送凭据（按仓库）：只回**缓存**的指纹/来源，绝不在状态广播里 spawn git
    token: tokenSummary(currentRepoKey()),
    // 工作区反馈：只回未读数与最新一条（完整队列走 GET /feedback）
    feedback: feedbackSummary(),
    // 验收通过后是否自动推送（面板/插件显示用）
    autoPushOnAccept: AUTO_PUSH_ON_ACCEPT,
  };
}

/** ★ **不要给 `status()` 加时间窗缓存**（2026-09-13 实测教训）：卡顿事故里我一度加了 800ms 快照，
 *  结果 `e2e-accept-artifacts` 立刻挂了 12 项 —— 测试连续提交（docs → tools → 混合 → docs）后**马上**
 *  读 `/status`，快照把 `commit` 停在上一拍：`commit.kind` 说"纯文档"而实际是代码改动，
 *  `/gate` 于是不跳过、门禁判定被带偏（与 `commitInfo()` 注释里那条"不做时间窗缓存"完全同因）。
 *  真正该省的是**每行 50 次 fork git**（见 gitRev 缓存 + pushOfRow），不是把状态本身缓存住：
 *  去掉快照后实测 status() 仍只要 69–96ms（`/watch` 走的是同一条构造路径）。 */
const broadcastStatus = () => emit(status());

/** 统一 spawn：命令走环境变量，避免任何路径拼接/引号问题。 */
function wslSpawn(shellCmd, extraEnv = {}) {
  return spawn(WSL_EXE, ['-d', DISTRO, '-e', 'bash', '-lc', shellCmd], {
    windowsHide: true,
    env: {
      ...process.env,
      WSL_REPO: WSL_HOME_REPO,
      WIN_REPO_WSL: winPathToWsl(WIN_REPO),
      ...extraEnv,
    },
  });
}

/** WSL 在命令**非 0 退出**时会在 stdout 吐一段清屏序列（ESC[3J ESC[H ESC[2J）。
 *  凡是解析 stdout 的地方都必须先剥掉它，否则失败会伪装成"有输出"。 */
const stripWslNoise = (s) => String(s).replace(/\u001b\[[0-9;]*[A-Za-z]/g, '');

/** 跑一次 WSL 并收集输出，返回 {code, out}。
 *  用它做"先确认再动作"：**光看 stdout 有没有内容判断不了成败**（见上）。 */
function wslRun(shellCmd) {
  return new Promise((resolve) => {
    const child = wslSpawn(shellCmd);
    let out = '';
    child.stdout.on('data', (b) => (out += String(b)));
    child.on('close', (code) => resolve({ code, out: stripWslNoise(out) }));
    child.on('error', () => resolve({ code: -1, out: '' }));
  });
}

/** 起一个任务（历史表里一行）。`opts`：
 *  · pipeline —— 由流水线内部调用：允许多个并存（受 `--max-parallel` 与"同架构不重复"约束）；
 *  · noSync   —— 不再前置 sync（流水线第一步已经同步过；每阶段各同步一次等于白打 N 次源码包，
 *                更糟的是并行阶段会同时往同一个 WSL 仓库 tar 解包）；
 *  · label    —— 历史表里的动作名（如 `auto(8a1b2c3) check`），不传就用 action；
 *  · arch     —— 该任务对应的架构（同架构并行会产出同名包并互相删，必须互斥）。
 *  返回 `{ok, job, done}`：`done` 在任务结算（落盘/归档）之后 resolve 出 job，
 *  流水线靠它做"组间串行"的同步点。 */
function runAction(action, shellCmd, extraEnv = {}, opts = {}) {
  const active = [...activeJobs.values()];
  if (opts.pipeline) {
    if (active.length >= MAX_PARALLEL) {
      return { ok: false, error: `并发已到上限 ${MAX_PARALLEL}（--max-parallel），${action} 排队失败` };
    }
    if (opts.arch && active.some((l) => l.arch === opts.arch)) {
      return { ok: false, error: `架构 ${opts.arch} 已有任务在跑（同架构并行会产出同名产物互相覆盖）` };
    }
  } else if (active.length || currentRun) {
    const busy = currentRun || active[0];
    const what = currentRun ? currentRun.label : busy.action;
    const ids = currentRun ? `流水线 #${currentRun.id}` : `#${busy.id}`;
    return { ok: false, error: `已有任务在跑（${ids} ${what}），点「停止」或 POST /stop 可结束它` };
  }
  const commit = commitInfo();
  const label = opts.label || action;
  const job = {
    id: ++jobSeq,
    action: label,
    stage: action,
    runId: opts.runId || 0,
    arch: opts.arch || '',
    cmd: shellCmd,
    commit: commit.sha,
    subject: commit.subject,
    startedAt: Date.now(),
    startedAtText: new Date().toLocaleString('zh-CN', { hour12: false }),
    durationMs: 0,
    exitCode: null,
    errors: [],
    errorKind: 'none',
    firstError: '',
    killedBy: '',
    // ★ 构建**开始时**工作树是否干净。sync 打的是工作树、产物名标的是 HEAD ——
    // 脏树意味着"名为 <sha> 的包并不是 <sha> 的内容"，这种包不该被当作验收依据。
    dirtyAtStart: !treeClean(),
  };
  // 所有仓库内命令都必须先进入 WSL 侧仓库目录（sync 例外：它自己创建目录）。
  // 门禁动作（check/test/build）还要**先自动同步一次源码**，否则会在旧代码上
  // 判定（更糟：新加的文件在 WSL 侧还不存在 → `bash: …: No such file or directory`）。
  // 每条命令已自带 `cd`（见 SHELL），这里只负责前置同步。
  // 白名单里的单个动作（面板直接点的 sync/check/test/build）走自动同步；
  // 流水线（门禁）自己第一步就是 sync，用 noSync 关掉，避免重复打源码包。
  const needsSync = !opts.noSync && /^(check|test|build)/.test(action);
  // ★ 手动按钮（POST /check、/test、/build <arch>）也必须限并发：它们不走 gateStages，
  // 过去就是裸 cargo（WSL 里 nproc=36 → 随机 ENOENT）。这里按动作补默认并发，显式给的优先。
  const cargoDefault = /^(check|test|build)/.test(action) ? { CARGO_BUILD_JOBS: String(CARGO_JOBS_TOTAL) } : {};
  // GitHub 通道可选地也带进 WSL（cargo/rustup/git/SDK 下载）；默认关，见 wslProxyEnv 注释
  const envAll = { ...cargoDefault, ...wslProxyEnv(), ...extraEnv };
  // ★ 环境变量必须写进**命令串**，而且要用 `export`：WSL 不会把 Windows 侧 env 透传进发行版
  // （要 WSLENV），所以早先那种 `wslSpawn(cmd, {ARCH})` 是空转的（脚本里 $ARCH 一直是空串）。
  // 前缀形式 `K='v' cd … && bash script` 只对 `cd` 生效（POSIX：前缀只作用于那条简单命令），
  // 必须 `export` 才能活到 `&&` 之后的脚本里。
  const envPrefix = Object.entries(envAll)
    .filter(([, v]) => v !== undefined && v !== null && v !== '')
    .map(([k, v]) => `${k}='${String(v).replace(/'/g, `'\\''`)}'`).join(' ');
  const bare = (envPrefix ? `export ${envPrefix}; ` : '') + (action === 'sync' ? shellCmd : (needsSync ? `${SHELL.sync} && ` : '') + shellCmd);
  const child = wslSpawn(groupCmd(job.id, bare), envAll);
  const live = { ...job, child, settled: false, killedBy: '', killedKind: '', jobTimer: null, idleTimer: null, forceTimer: null };
  live.done = new Promise((resolve) => { live.doneResolve = resolve; });
  activeJobs.set(job.id, live);
  const tag = opts.tag ? `[${opts.tag}] ` : '';
  push(`==> #${job.id} ${label} 开始${tag ? ` ${tag.trim()}` : ''}（commit ${commit.sha} · ${commit.subject}）`);
  push(`    $ ${shellCmd}`);
  // 把生效的 env 明写一行：面板/AI/测试都能核对"到底限没限并发"（以前只在 build 阶段有，且看不见）
  if (envPrefix) push(`    env: export ${envPrefix}`);
  broadcastStatus();

  /** 空闲看门狗：有任何输出就重置。卡在等网络/等 target 锁时，这里先响。 */
  const armIdle = () => {
    if (!IDLE_TIMEOUT_MS) return;
    clearTimeout(live.idleTimer);
    live.idleTimer = setTimeout(() => killJob(live, `空闲超时（${IDLE_TIMEOUT_MS / 1000}s 无输出）`, 'timeout'), IDLE_TIMEOUT_MS);
    live.idleTimer.unref?.();
  };

  // ★ 按**完整行**处理，并且用 StringDecoder 跨块解码：直接 `String(buf).split()` 会在两个地方出错 ——
  // ① 长行被分片时 `error[E0308]` 这类关键字可能被切断 → 错误漏计、errorKind 误判；
  // ② 多字节字符跨块会变 U+FFFD（中文输出乱码）（审计 R13）。
  const decoders = { out: new StringDecoder('utf8'), err: new StringDecoder('utf8') };
  const pendingLine = { out: '', err: '' };
  const handleLine = (raw) => {
    const line = raw.trim();
    if (!line) return false;
    const level = levelOf(line);
    push(clipLine(line), level);
    let fresh = false;
    if (level === 'error' && job.errors.length < 20) { job.errors.push(clipLine(line)); fresh = true; }
    const sm = SIZE_LINE_RE.exec(line);
    if (sm) job.sizeBytes = Number(sm[1]);
    return fresh;
  };
  const feed = (which, buf) => {
    pendingLine[which] += decoders[which].write(buf);
    const lines = pendingLine[which].split(/\r?\n/);
    pendingLine[which] = lines.pop() || ''; // 末尾不完整的那段留到下一块
    let fresh = false;
    for (const raw of lines) if (handleLine(raw)) fresh = true;
    armIdle();
    // 新错误立刻推给面板，"当前任务错误"卡与运行中的任务行才能实时长出来。
    // 并行扇出时要连 runningList 一起推，否则后起的那个任务的错误没人画。
    if (fresh) emit({ type: 'current', running: runningInfo(), runningList: runningList(), run: runInfo() });
  };
  child.stdout.on('data', (b) => feed('out', b));
  child.stderr.on('data', (b) => feed('err', b));

  const finish = (code, note) => {
    if (live.settled) return; // close 与强制结算可能都来，只认第一次
    live.settled = true;
    clearTimeout(live.jobTimer);
    clearTimeout(live.idleTimer);
    clearTimeout(live.forceTimer);
    // 收尾把两个流里残留的半行吐出来（跨块缓冲的尾巴不能丢）
    for (const which of ['out', 'err']) {
      try { pendingLine[which] += decoders[which].end(); } catch { /* 忽略 */ }
      if (pendingLine[which].trim()) handleLine(pendingLine[which]);
      pendingLine[which] = '';
    }
    job.durationMs = Date.now() - job.startedAt;
    job.exitCode = code;
    job.killedBy = live.killedBy;
    // ★ 体积预算：构建成功但二进制超预算 → 这一阶段判红（CI 有硬 gate，本地过去只打印体积，
    // 实测本地 amd64 已经超出 CI 预算却"本地全绿"）。预算 0 = 关闭守护。
    if (!live.killedBy && code === 0 && job.sizeBytes && SIZE_BUDGET_BYTES > 0 && job.sizeBytes > SIZE_BUDGET_BYTES) {
      job.overBudget = { bytes: job.sizeBytes, budget: SIZE_BUDGET_BYTES };
      job.errors.push(`二进制体积 ${job.sizeBytes} B 超过预算 ${SIZE_BUDGET_BYTES} B（+${job.sizeBytes - SIZE_BUDGET_BYTES} B）：`
        + '要么瘦身，要么在设置里上调「体积预算」（CI 的 release.yml 有同一把尺子）');
      push(`!! ${label}：体积 ${job.sizeBytes} B > 预算 ${SIZE_BUDGET_BYTES} B（+${job.sizeBytes - SIZE_BUDGET_BYTES} B）`, 'error');
    }
    job.errorKind = live.killedBy ? (live.killedKind || 'stopped') : (job.errors.length ? classifyError(job.errors[0]) : 'none');
    job.firstError = job.errors[0] || live.killedBy || '';
    if (note) push(note, 'error');
    push(
      `==> #${job.id} ${label} 结束（exit=${code}，耗时 ${(job.durationMs / 1000).toFixed(1)}s，错误 ${job.errors.length} 条` +
        `${job.errorKind !== 'none' ? `，分类=${job.errorKind}` : ''}${live.killedBy ? `，${live.killedBy}` : ''}）`,
      code === 0 ? 'ok' : 'error',
    );
    history.push(job);
    if (history.length > HISTORY_MAX) history.shift();
    archiveJob(job);
    activeJobs.delete(live.id);
    saveState();
    broadcastStatus();
    // 流水线在等这个任务结算（它拿到的 job 已经归档、状态已经写进 commit 记录）
    live.doneResolve?.(job);
    if (action === 'pull') pullArtifacts(false).catch(() => { /* 失败已记日志 */ });
    else refreshArtifacts().then(() => {
      settleAcceptance(job);
      // 出包成功后**自动拉回**：产物默认就落在本地拉回目录，人不必再点一次按钮
      // （只拷新包/变了的包 —— 已存在且大小一致的直接跳过，所以不会重复搬 MB 级文件）。
      if (job.exitCode === 0 && artifacts.length) {
        // ★ 不再等它（拉回是流式异步的）：写 `<名字>.part` → rename，半截文件不会被当成"已拉回"。
        pullArtifacts(false).then((r) => {
          if (r.copied) push(`[产物] 自动拉回 ${r.copied} 个 → ${PULL_DIR}`, 'ok');
          saveState();
          broadcastStatus();
        }).catch(() => {});
      }
      saveState();
      broadcastStatus();
      // 顺手刷新该提交的 GitHub 链接（异步、带缓存/退避，失败不影响门禁）
      refreshGhRuns([job.commit, (history[history.length - 1] || {}).commit]).catch(() => {});
    }).catch(() => {});
  };
  live.finish = finish;

  if (JOB_TIMEOUT_MS) {
    live.jobTimer = setTimeout(() => killJob(live, `任务超时（${JOB_TIMEOUT_MS / 1000}s）`, 'timeout'), JOB_TIMEOUT_MS);
    live.jobTimer.unref?.();
  }
  armIdle();

  child.on('close', (code) => finish(code));
  child.on('error', (err) => finish(-1, `启动失败：${err.message}（检查 wsl.exe 与发行版 ${DISTRO}）`));
  return { ok: true, job: { id: job.id, action: label, commit: job.commit }, done: live.done };
}

/** 终止**一个**任务（看门狗超时/空闲超时用）。**必须绕开 runAction** —— runAction 开头
 *  的守卫会把「停止」自己也挡回去（历史 bug：提示"可先 POST /stop"，而用户点的就是它）。
 *  这里只杀该任务的进程组；进程组没在宽限期内退出，再杀 wsl.exe 并强制结算。 */
function killJob(live, why, kind = 'stopped') {
  if (!live || live.settled) return { ok: true, stopped: false, note: '该任务已经结束' };
  if (!live.killedBy) {
    live.killedBy = why;
    live.killedKind = kind;
    push(`!! #${live.id} ${live.action} ${why} → 终止该任务的进程组`, 'error');
  }
  try {
    wslSpawn(killGroupCmd(live.id)).on('error', () => { /* 杀不掉也不能把 agent 带崩 */ });
  } catch { /* 忽略 */ }
  clearTimeout(live.forceTimer);
  live.forceTimer = setTimeout(() => {
    try { live.child.kill(); } catch { /* 忽略 */ }
    live.finish(-1, `${why}（进程组未在 ${KILL_GRACE_MS / 1000}s 内退出，已强制结算）`);
  }, KILL_GRACE_MS);
  live.forceTimer.unref?.();
  return { ok: true, stopped: true, id: live.id, action: live.action, why };
}

/** 终止**所有**在跑的任务（面板「停止」/ POST /stop / 进程退出）。
 *  并行扇出时它们属于同一条流水线：只停一个 build 会让另一个继续写 target，
 *  而且流水线还等着它 —— 所以"停止"的语义必须是停掉整条流水线。 */
function killCurrentJob(why, kind = 'stopped') {
  const list = [...activeJobs.values()].filter((l) => !l.settled);
  if (!list.length) {
    if (currentRun) currentRun.note = why;
    return { ok: true, stopped: false, note: '当前没有在跑的任务' };
  }
  if (currentRun) currentRun.note = why;
  const killed = list.map((l) => killJob(l, why, kind));
  const first = killed[0];
  return { ok: true, stopped: true, id: first.id, action: first.action, why, count: killed.length };
}

/** 自动门禁循环。触发方式由 watch.mode 决定（--auto-on）：
 *  push   —— 远端跟踪引用前进、且本地正处其上（只有 push 成功才会推进它）
 *  commit —— 本地 HEAD 变化即触发（改文件不算）
 *  manual —— 不自动触发，只等面板的「本地门禁」按钮
 * 三者跑同一条流水线：sync → check（→ build <arch>）。 */
function autoTick() {
  if (!watch.on || currentRun || activeCount() || watch.mode === 'manual') return;
  const ref = watch.mode === 'commit' ? 'HEAD' : watch.ref;
  const sha = gitRev(ref);
  if (!sha) {
    if (watch.warnedSha !== 'unresolved:' + ref) {
      watch.warnedSha = 'unresolved:' + ref;
      push('[自动] 解析不到 ' + ref + '：门禁不会触发。先 git fetch，或用 --auto-ref 指定正确的远端引用（如 origin/main）', 'warn');
    }
    return;
  }
  if (sha === watch.lastBuiltSha) return; // 这个提交已经门禁过
  if (watch.mode === 'push') {
    const headSha = gitRev('HEAD');
    if (headSha !== sha) {
      // 远端前进了但本地不在那上面（只是 fetch 到别人的提交，或本地还有未推的改动）。
      // 门禁测的是"你推上去的那个提交"，所以跳过；切到/pull 到该提交后会自动补跑。
      if (watch.warnedSha !== sha) {
        watch.warnedSha = sha;
        const short = (v) => (v ? v.slice(0, 7) : '?');
        push('[自动] 跳过：' + ref + ' 已到 ' + short(sha) + '，但本地 HEAD 在 ' + short(headSha) + '（门禁只测你推上去的提交；切到/pull 到该提交后会自动触发）', 'warn');
      }
      return;
    }
  }
  // 纯文档提交不进本地门禁：不需要 cargo check / test，也不需要出包 —— 可以直接推。
  // 判定单位是「自上次已处理提交以来」的**区间**，不是单个 HEAD（见 classifyChange 注释）；
  // 类型本身由 commitRecord 按单提交补齐，这里只决定"跑不跑"。
  const cls = classifyChange(sha, watch.lastBuiltSha);
  const settled = commitRecord(sha);
  if (cls.kind === 'docs') {
    // 记成"已处理"，否则每轮轮询都会重新分类、反复刷同一行日志
    watch.lastBuiltSha = sha;
    watch.lastAutoSha = sha.slice(0, 7);
    watch.lastAutoAt = new Date().toLocaleString('zh-CN', { hour12: false });
    if (settled) { settled.status = 'skipped'; settled.docsSkipped = true; settled.lastAtMs = Date.now(); }
    push('[自动] ' + (watch.mode === 'push' ? ref + ' 前进到' : '本地 HEAD 到') + ' ' + watch.lastAutoSha
      + ' → ' + kindLabel(cls.kind) + '（' + cls.files + ' 个文件全是 .md/docs/tasks）→ 跳过门禁、test 与出包', 'ok');
    saveState();
    broadcastStatus();
    return;
  }
  watch.lastAutoSha = sha.slice(0, 7);
  if (watch.mode === 'push') {
    const rec = commitRecord(sha);
    if (rec) rec.pushed = true; // 只有 push 模式走到这里，才说明该提交确实已在远端
  }
  watch.lastAutoAt = new Date().toLocaleString('zh-CN', { hour12: false });
  // 工具改动**不出包**：Rust 源码没动，打出来的包与上一版逐字节等同，跑了纯属浪费。
  // 只跑 sync → check（门禁），需要出包的是"进产物"的改动。
  // test 也是门禁的一环，但按类型分级（--gate-test）：默认只有"进产物"的改动才跑。
  const gateArchs = cls.kind === 'tools' ? [] : undefined;
  const withTest = wantsTest(cls.kind);
  const stages = gateStages(gateArchs, withTest);
  if (!stages.length) {
    // ★ 构造异常时**不许记账**：`lastBuiltSha = sha` 过去写在开跑之前，于是"管线构造异常/起不来"
    // 这类情况会把提交标成"已门禁过" → 之后**永远不再门禁**（静默失效，审计 B1/W8）。
    push('[门禁] 管线构造异常，已跳过（插件 bug，请用面板手动跑一次）', 'error');
    return;
  }
  push('[自动] ' + (watch.mode === 'push' ? ref + ' 前进到' : '本地 HEAD 到') + ' ' + watch.lastAutoSha
    + ' → ' + kindLabel(cls.kind) + ' → 触发 ' + gateStepsLabel(gateArchs, withTest), 'ok');
  // 流水线名带上**完整步骤链**，别只写 build —— 否则"先门禁后出包"看不出门禁跑过；
  // 并行扇出的那一段用 ∥ 标出来（build amd64 ∥ build mipsel）。
  const started = runPipeline('auto(' + watch.lastAutoSha + ') ' + gateStepsCompact(gateArchs, withTest), stages, {}, { prefix: 'auto(' + watch.lastAutoSha + ')' });
  // ★ 记账放在**确认开跑之后**：没起来（例如已有任务在跑）就不算"已门禁过"，下一轮轮询会重试；
  // 否则一次失败就永久漏跑这个提交（审计 B1）。
  if (started.ok) {
    watch.lastBuiltSha = sha;
  } else {
    watch.lastBuiltSha = '';
    push('[自动] 本轮没能启动门禁：' + started.error + '；保持未门禁状态，稍后自动重试', 'warn');
  }
  saveState();
}

/** 门禁要跑哪些架构。三种输入严格区分 —— 这是"一个都不勾 = 只门禁不出包"的实现基础：
 *  · undefined —— 用当前设置：**表过态**就照它（可能是空 = 不出包），从没表过态才兜底 DEFAULT_GATE_ARCH；
 *  · '' / []    —— 显式"不出包"，门禁只跑 sync → check；
 *  · 'a,b'      —— 指定架构（未知架构被 parseArchs 过滤）。 */
function resolveArchs(archsOverride) {
  if (archsOverride !== undefined) return parseArchs(Array.isArray(archsOverride) ? archsOverride.join(',') : archsOverride);
  if (archExplicit) return parseArchs(watch.arch);
  return parseArchs(watch.arch || DEFAULT_GATE_ARCH);
}
/** 门禁的步骤序列。**任务名、日志、面板展示共用同一份** —— 早先日志写全了
 *  `sync → check → build mipsel` 而任务名只写 `build mipsel`，于是"推送后自动门禁"
 *  在历史表里看起来像"跳过门禁直接 build"。
 *  ★ `test` 现在是门禁的一环（曾只是手动按钮）。按改动类型分级（`--gate-test`）：
 *    always  —— 一律跑 test；
 *    product —— 只有"进产物"的改动才跑（工具改动不进产物，跑 cargo test 纯属仪式）**默认**；
 *    never   —— 不跑 test（想全手动时用）。 */
const gateSteps = (archsOverride, withTest = true) => ['sync', 'check']
  .concat(withTest ? ['test'] : [])
  .concat(resolveArchs(archsOverride).map((a) => 'build ' + a));

/** 步骤链的展示文本。**build <arch> 之间是并行的**，所以用 ∥ 而不是 → ——
 *  界面/日志必须说清"会同时跑"，否则"两个架构的包一起出"这件事在链上看不出来。 */
function chainText(steps, sep) {
  const builds = steps.filter((s) => /^build /.test(s));
  const head = steps.filter((s) => !/^build /.test(s));
  return head.concat(builds.length ? [builds.join(' ∥ ')] : []).join(sep);
}
const gateStepsLabel = (archsOverride, withTest) => chainText(gateSteps(archsOverride, withTest), ' → ');
/** 任务名用的紧凑写法（历史表的"动作"列很窄，带空格的长箭头链会被截掉）。 */
const gateStepsCompact = (archsOverride, withTest) => chainText(gateSteps(archsOverride, withTest), '→');
/** 这个改动类型要不要跑 test（`--gate-test` 决定策略）。 */
const wantsTest = (kind) => GATE_TEST === 'always' || (GATE_TEST === 'product' && kind !== 'tools' && kind !== 'docs');

/** 门禁的阶段序列：**组间串行、组内并行**（组名相同且相邻 = 并行）。
 *  · sync        —— 独占第一步：它把 Windows 工作树打成包再解到 WSL 仓库，并行做等于自毁；
 *  · check/test  —— 各自一组，串行 barrier：它们共用同一份 cargo target 锁，并行只会互相等；
 *  · build <x>   —— 同一组，**并行扇出**：各架构各有自己的 target/<triple> 目录，互不抢锁。
 *  组内并行的阶段按人数分摊 cargo 并发（`--cargo-jobs` 是总量）：WSL1 上并发写文件多了会随机 ENOENT。 */
function gateStages(archsOverride, withTest = true) {
  const archs = resolveArchs(archsOverride);
  // 分摊口径是**实际并发数**（架构数受 --max-parallel 上限约束之后再分）：
  // 2 个架构 + 上限 1 → 串行，每个 build 可以用满 4；4 个架构 + 上限 2 → 每个 2。
  const perBuild = Math.max(1, Math.floor(CARGO_JOBS_TOTAL / Math.max(1, Math.min(archs.length, MAX_PARALLEL))));
  // ★ check/test 也**必须限并发**：AGENTS §7 那条"WSL1 必须 CARGO_BUILD_JOBS=4"过去只覆盖了 build，
  // 而 check/test 是裸 `cargo check/test` → WSL 登录 shell 里该变量为空、nproc=36，
  // 于是冷 check 会以 36 并发写 target（随机 ENOENT 的经典配方，审计 A4）。
  const gateEnv = { CARGO_BUILD_JOBS: String(CARGO_JOBS_TOTAL) };
  const stages = [
    { name: 'sync', cmd: SHELL.sync, group: 'sync' },
    { name: 'check', cmd: SHELL.check, group: 'check', env: gateEnv },
  ];
  if (withTest) stages.push({ name: 'test', cmd: SHELL.test, group: 'test', env: gateEnv });
  for (const a of archs) {
    stages.push({
      name: 'build ' + a, cmd: buildCmd(a), group: 'build', arch: a,
      env: { ARCH: a, CARGO_BUILD_JOBS: String(perBuild) },
    });
  }
  return stages.filter((s) => typeof s.cmd === 'string' && s.cmd.trim() && !/\bNaN\b/.test(s.cmd));
}

/** 把阶段切成"组"：相邻同组 = 一组（并行），组与组之间是串行 barrier。 */
function stageGroups(stages) {
  const groups = [];
  for (const s of stages) {
    const key = s.group || s.name;
    const last = groups[groups.length - 1];
    if (last && last.key === key) last.items.push(s);
    else groups.push({ key, items: [s] });
  }
  return groups;
}

/** 跑一条流水线。**每个阶段在历史表里各占一行**（于是"哪一步慢/哪一步红"都有耗时与错误可查），
 *  流水线本身活在「当前任务」卡里：阶段状态 + 组间串行/组内并行的形状。
 *  失败即停（fail-fast）：同组里已在跑的让它跑完（杀掉半成品包没有意义），没轮到的标记 skipped。
 *  `label` 是流水线名（写全步骤链，如 `auto(8a1b2c3) sync→check→test→build amd64∥build mipsel`）；
 *  `opts.prefix`（如 `auto(8a1b2c3)`）只给**阶段行**用 —— 阶段行叫 `auto(8a1b2c3) check`，
 *  不是把整条链再前缀一遍（那是冗长到看不清的）。
 *  返回 `{ok, run, job, done?}`；`done` 在整条流水线结算后 resolve。 */
function runPipeline(label, stages, extraEnv = {}, opts = {}) {
  if (currentRun || activeCount()) {
    const busy = currentRun ? `流水线 #${currentRun.id} ${currentRun.label}` : `#${firstActive().id} ${firstActive().action}`;
    return { ok: false, error: `已有任务在跑（${busy}），点「停止」或 POST /stop 可结束它` };
  }
  if (!stages.length) return { ok: false, error: '没有可执行的阶段（管线构造失败，详见日志）' };
  // 磁盘守护：要出包但 WSL 根分区快满了 → **不启动**（把"编到一半 ENOSPC / 随机 ENOENT"变成一句人话）。
  // 判定用 `df`（~0.3s，便宜且权威）；`du` 那份完整体检只用来给面板看占用明细，异步补。
  // ★ 不能只信 `healthCache`：它可能已经放了几小时（面板半天没开），而磁盘是在变的。
  if (stages.some((s) => /^build /.test(s.name))) {
    const cached = healthCache.v;
    const fresh = diskFreeSync();
    const avail = fresh ? fresh.availBytes : (cached ? cached.wsl.availBytes : 0);
    if (avail && avail < DISK_BLOCK_BYTES) {
      return {
        ok: false,
        error: `WSL 根分区只剩 ${fmtGiB(avail)}（低于 ${fmtGiB(DISK_BLOCK_BYTES)}）：先清盘再出包`
          + `（GET /health?force=1 看占用与建议；df 实测于 ${fresh ? new Date(fresh.at).toLocaleTimeString('zh-CN', { hour12: false }) : '缓存'}）`,
      };
    }
    if (!cached || Date.now() - healthCache.at > HEALTH_TTL_MS) healthInfo(true).catch(() => { /* 取不到就算了，不挡门禁 */ });
  }
  const prefix = opts.prefix || label;
  const commit = commitInfo();
  const run = {
    id: ++runSeq, label, sha: commit.sha, subject: commit.subject, cmd: label,
    startedAt: Date.now(), state: 'running', note: '', errors: [],
    stages: stages.map((s) => ({ name: s.name, state: 'pending', exitCode: null, durationMs: 0, error: '' })),
  };
  currentRun = run;
  push(`==> 流水线 #${run.id} ${label} 开始（步骤 ${stages.map((s) => s.name).join(' → ')}`
    + `${stages.length > 1 ? `，最多 ${MAX_PARALLEL} 个并行` : ''}）`);
  broadcastStatus();
  run.done = (async () => {
    let failed = false;
    for (const g of stageGroups(stages)) {
      const queue = g.items.slice();
      // 组内 worker：JS 单线程，`queue.shift()` 就是原子的取号，不需要锁。
      // 并发数 = min(上限, 组内阶段数) —— 所以 runAction 的并发守卫不会被自己撞上。
      const workers = Array.from({ length: Math.min(MAX_PARALLEL, queue.length) }, async () => {
        for (;;) {
          const st = queue.shift();
          if (!st || failed) return; // 同组里有失败 → 不再起新的阶段
          const slot = run.stages.find((x) => x.name === st.name);
          slot.state = 'running';
          broadcastStatus();
          const r = runAction(st.name, st.cmd, { ...extraEnv, ...(st.env || {}) },
            { pipeline: true, noSync: true, arch: st.arch, runId: run.id, label: `${prefix} ${st.name}`, tag: g.items.length > 1 ? st.name : '' });
          if (!r.ok) { slot.state = 'blocked'; slot.error = r.error; failed = true; return; }
          const job = await r.done;
          slot.exitCode = job.exitCode;
          slot.durationMs = job.durationMs;
          slot.error = job.firstError || job.killedBy || '';
          // 体积超预算也按"这一阶段没过"处理（fail-fast 会拦下整轮 → push-check 随之拦住）
          slot.state = (job.exitCode === 0 && !job.overBudget) ? 'pass' : (job.killedBy ? 'stopped' : 'fail');
          if (job.exitCode !== 0 || job.overBudget) failed = true;
          broadcastStatus();
        }
      });
      await Promise.all(workers);
      if (failed) break;
    }
    for (const slot of run.stages) if (slot.state === 'pending') slot.state = 'skipped';
    run.state = failed ? 'fail' : 'pass';
    run.durationMs = Date.now() - run.startedAt;
    // 流水线的裁决是**最终裁决**：并行组里"失败的那个先结算、成功的后结算"会让 commit 记录
    // 停在 pass，而推送门禁读的就是它 —— 必须由整条流水线来定，而不是最后一个阶段。
    const rec = commitRecord(run.sha);
    if (rec) {
      rec.status = failed ? 'fail' : 'pass';       // 展示用
      rec.gateStatus = failed ? 'fail' : 'pass';   // 红线判定用（只有整轮裁决能写）
      rec.gateRunId = run.id;
    }
    push(`==> 流水线 #${run.id} ${label} ${failed ? '未通过' : '全部通过'}（${(run.durationMs / 1000).toFixed(1)}s · `
      + run.stages.map((s) => `${s.name}=${s.state}`).join(' '), failed ? 'error' : 'ok');
    currentRun = null;
    saveState();
    broadcastStatus();
    return run;
  })();
  return { ok: true, run: runInfo(), job: { id: run.id, action: label, commit: run.sha }, done: run.done };
}
// --- 产物 -----------------------------------------------------------------
/** 本地拉回目录里的产物（Windows 侧 `readdirSync`，**不花一次 WSL 调用**）。
 *  ★ 为什么必须并进列表：过去只列 WSL `dist/`，于是**远端被保留策略轮转掉、而本地还留着的包**
 *  在面板上凭空消失 —— 用户要的是「远端 ∪ 本地」。未验收的包尤其必须一直看得见：
 *  远端那份可以因为数量策略被清掉，但"我还有一个没验收的包"这件事不能跟着消失。 */
function localArtifactRows() {
  const map = new Map();
  let names = [];
  try { names = readdirSync(PULL_DIR); } catch { return map; } // 目录还没建 = 没有本地产物
  for (const n of names) {
    if (!/^[A-Za-z0-9._-]+\.tar\.gz$/.test(n)) continue;
    const full = join(PULL_DIR, n);
    let st = null;
    try { st = statSync(full); } catch { continue; }
    if (!st.isFile()) continue;
    map.set(n, {
      name: n, size: st.size, mtime: new Date(st.mtimeMs).toLocaleString('zh-CN', { hour12: false }),
      localSize: st.size, localPath: full,
    });
  }
  return map;
}

/** 远端 ∪ 本地 → 一行的字段。**权威字段取远端那份**（大小/时间是构建产物的事实），
 *  本地只作补充标记。`pulled` = 本地有一份副本（2026-12-12 起不再要求大小一致——
 *  用户要求先放开大小控制；大小对不对由 `sizeMatch` 单独展示）。`/pull` 与面板
 *  「已拉回」判定都靠它；新增 `remote`/`local`/`localOnly`/`sizeMatch`/`del`（删除许可）。 */
function mergeArtifactRows(remoteRows) {
  const locals = localArtifactRows();
  const rows = [];
  for (const a of remoteRows) {
    const l = locals.get(a.name);
    if (l) locals.delete(a.name);
    const same = !!l && Number(l.localSize) === Number(a.size);
    rows.push({
      ...a, remote: true, local: !!l, localOnly: false, sizeMatch: same,
      pulled: !!l, localPath: l ? l.localPath || '' : '', localSize: l ? l.localSize : 0,
    });
  }
  for (const l of locals.values()) {
    rows.push({
      name: l.name, raw: '', size: l.size, mtime: l.mtime,
      remote: false, local: true, localOnly: true, sizeMatch: true,
      pulled: true, localPath: l.localPath, localSize: l.localSize,
    });
  }
  // 远端在前、仅本地的排后面（面板上"哪些只剩本地一份"一眼可辨）；各自按时间倒序
  rows.sort((x, y) => (x.remote === y.remote
    ? String(y.mtime || '').localeCompare(String(x.mtime || ''))
    : (x.remote ? -1 : 1)));
  return rows;
}

/** 列出 dist/ 产物。返回 Promise，调用方可 await（否则会读到上一次的旧数组）。 */
function refreshArtifacts() {
  return new Promise((resolve) => {
    const child = wslSpawn(
      `cd "$HOME/${WSL_HOME_REPO}" 2>/dev/null || exit 0; for f in dist/*.tar.gz; do [ -f "$f" ] || continue; ` +
        'printf "%s|%s|%s\\n" "$(basename "$f")" "$(stat -c %s "$f")" "$(stat -c %y "$f" | cut -d. -f1)"; done',
    );
    let out = '';
    child.stdout.on('data', (b) => (out += String(b)));
    child.stderr.on('data', (b) => push(`[ls] ${String(b).trim()}`, 'warn'));
    const done = (code) => {
      artifactsAt = Date.now(); // 供 /artifacts 的 TTL 与 ageMs 用（任何调用路径都更新时间戳）
      // 非 0 退出时 stdout 可能是清屏噪声；此时保留上一次的列表，别把垃圾当产物名发出去
      if (code !== 0) {
        push(`[ls] 产物列举失败（exit=${code}），沿用上一次列表`, 'warn');
        emit({ type: 'artifacts', artifacts, commit: commitInfo().sha });
        return resolve(artifacts);
      }
      const remote = stripWslNoise(out)
        .split(/\r?\n/)
        .filter(Boolean)
        .map((row) => {
          const [rawName, size, mtime] = row.split('|');
          // 历史产物名可能带 CR（Cargo.toml 是 CRLF，sed 把 \r 带进版本号）：
          // 展示/落地用干净名，访问 WSL 文件仍用原样名。
          const name = String(rawName || '').replace(/\r/g, '');
          return { name, raw: rawName, size: Number(size), mtime: String(mtime || '').replace(/\r/g, '') };
        })
        .filter((a) => a.name);
      // ★ 远端 ∪ 本地（见 mergeArtifactRows）：本地产物不会再因为远端轮转而从列表里消失
      artifacts = mergeArtifactRows(remote);
      pruneRemoteArtifacts(); // 远端 dist/ 只留最近 N 个（按时间），其余删掉
      linkArtifacts(); // 产物名里带短 sha → 挂到对应 commit
      applyArtifactLicences(); // ★ 必须在 linkArtifacts **之后**（新 sha 的归档行刚建出来，见函数注释）
      const last = history[history.length - 1];
      emit({ type: 'artifacts', artifacts, commit: last ? last.commit : commitInfo().sha });
      resolve(artifacts);
    };
    child.on('close', done);
    child.on('error', () => {
      artifacts = [];
      emit({ type: 'artifacts', artifacts: [], error: `WSL 调用失败（${DISTRO}）` });
      resolve(artifacts);
    });
  });
}

/** 产物列举的**时间戳 + 去重**（`/artifacts` 用）：TTL 内直接回快照，并发请求共用同一次刷新。
 *  为什么要它：`/artifacts` 每次现起一次 WSL（实测 10.7 s），而面板/验收/脚本会连着问好几次 ——
 *  没有 TTL 就是"每问一次等一次"，没有去重就是"同时问几次就排几次 WSL 调用"。 */
let artifactsAt = 0;
let artifactsInflight = null;
let artifactsInflightStart = 0; // 在飞那次刷新的**开始时刻**（判"它是否覆盖了本次请求"用）
const ARTIFACTS_TTL_MS = numOf('--artifacts-ttl', process.env.WSL_AGENT_ARTIFACTS_TTL || 4000);
/** 同一"拍"的判定窗口：多个 `force=1` 在这段时间内到达视为**一次误触/并发点击**，共用同一次刷新。
 *  晚于它的强制请求（用户真的又点了一次、或脚本在改动远端后又问一次）才另起一次 —— 见下面的生成守卫。 */
const ARTIFACTS_FORCE_JOIN_MS = numOf('--artifacts-join-ms', process.env.WSL_AGENT_ARTIFACTS_JOIN_MS || 25);
function refreshArtifactsCoalesced(force = false) {
  const startedAt = Date.now();
  if (!force && artifactsAt && startedAt - artifactsAt < ARTIFACTS_TTL_MS) return Promise.resolve(artifacts);
  const start = () => {
    artifactsInflightStart = Date.now();
    artifactsInflight = refreshArtifacts().catch(() => artifacts).finally(() => { artifactsInflight = null; });
    return artifactsInflight;
  };
  if (artifactsInflight) {
    // 普通请求、以及"同一拍"的强制请求：共用这一次。
    if (!force || startedAt - artifactsInflightStart <= ARTIFACTS_FORCE_JOIN_MS) return artifactsInflight;
    // 生成守卫（审计 W6）：在飞的这次**早于**本次请求 → 它列出的可能是"我这次请求发起之前"的状态
    // （刚放进去/刚删掉的包看不见）。等它落地后**再补一次**，拿到覆盖本次请求的快照。
    return artifactsInflight.then(() => (artifactsInflight ? artifactsInflight : start()));
  }
  return start();
}

/** 删除动作**异步**（过去是 `execFileSync`）：一次 WSL 冷启动 + `rm` 会把这一个同步调用
 *  变成事件循环上的几百毫秒～几秒的停顿，而它只是"顺手清理"。列表先乐观更新，删完再记日志。
 *  ★ 但"删完了没有"必须**可等待**：`refreshArtifacts()` 把这次 rm 的 promise 存进
 *  `artifactsPrune`，`/artifacts?force=1` 会等它 —— 否则调用方拿到"列表说删了、磁盘上还在"的
 *  不一致视图（实测被 `e2e-accept-artifacts` 的"留下的是最新的 5 个"抓到）。 */
let artifactsPrune = Promise.resolve(false);
function pruneRemoteArtifacts() {
  if (!(KEEP_ARTIFACTS > 0)) return [];
  // ★ 只统计**远端**那份：列表是「远端 ∪ 本地」，把仅本地的行也算进保留名额，
  //   会让远端包被提前删掉（而它才是"还能重新拉回来的源头"）。
  const remoteRows = artifacts.filter((a) => a.remote !== false);
  if (remoteRows.length <= KEEP_ARTIFACTS) return [];
  const byTime = remoteRows.slice().sort((a, b) => String(b.mtime || '').localeCompare(String(a.mtime || '')));
  const drop = byTime.slice(KEEP_ARTIFACTS).filter((a) => /^[A-Za-z0-9._-]+\.tar\.gz$/.test(String(a.name || '')));
  if (!drop.length) return [];
  const names = drop.map((a) => '"' + String(a.raw || a.name).replace(/"/g, '') + '"').join(' ');
  // 远端那份没了，但**本地那份还在**：行不能整条消失（用户要看"我还留着这个包"），降级成"仅本地"
  for (const a of drop) {
    const i = artifacts.indexOf(a);
    if (i < 0) continue;
    if (a.local) artifacts[i] = { ...a, remote: false, localOnly: true, raw: '', size: a.localSize || a.size };
    else artifacts.splice(i, 1);
  }
  const child = wslSpawn(`cd "$HOME/${WSL_HOME_REPO}/dist" && rm -f -- ${names}`);
  let err = '';
  child.stderr.on('data', (b) => (err += String(b)));
  artifactsPrune = new Promise((resolve) => {
    child.on('close', (code) => {
      if (code === 0) {
        const kept = drop.filter((a) => a.local).length;
        push(`[产物] 远端保留最近 ${KEEP_ARTIFACTS} 个，已删旧包 ${drop.length} 个：${drop.map((a) => a.name).join('、')}`
          + (kept ? `（其中 ${kept} 个本地还留着，列表里标为「仅本地」）` : ''), 'ok');
      } else push(`[产物] 远端清理旧包失败（exit=${code}）：${String(err).trim().split('\n')[0] || '（无输出）'}`, 'warn');
      resolve(code === 0);
    });
    child.on('error', () => { push('[产物] 远端清理旧包失败：WSL 调用失败', 'warn'); resolve(false); });
  });
  return drop;
}

/** 删远端 dist/ 里的产物（面板「删除 → 远端」用）。返回删掉的名字（Promise）。
 *  ★ **一次 WSL 调用删一批**：过去是"每个名字一次 `execFileSync`" —— 删 5 个包 = 5 次同步 WSL
 *  冷启动（每次 ~200ms 起），事件循环被堵住好几秒，正是这批修复要消灭的形态。
 *  名字先过白名单，再整体拼进 `rm -f --`（绝不把原始输入直接拼进命令）。 */
function deleteRemoteArtifacts(names) {
  const ok = names.map((raw) => String(raw || '').replace(/"/g, ''))
    .filter((n) => /^[A-Za-z0-9._-]+\.tar\.gz$/.test(n));
  if (!ok.length) return Promise.resolve([]);
  const list = ok.map((n) => `"${n}"`).join(' ');
  return new Promise((resolve) => {
    const child = wslSpawn(`cd "$HOME/${WSL_HOME_REPO}/dist" 2>/dev/null && rm -f -- ${list}`);
    let err = '';
    child.stderr.on('data', (b) => (err += String(b)));
    child.on('close', (code) => {
      if (code === 0) {
        for (const n of ok) push(`已删除远端产物：~/${WSL_HOME_REPO}/dist/${n}`, 'ok');
        resolve(ok);
      } else {
        push(`删除远端产物失败（exit=${code}）：${String(err).trim().split('\n')[0] || '（无输出）'}`, 'error');
        resolve([]);
      }
    });
    child.on('error', () => { push('删除远端产物失败：WSL 调用失败', 'error'); resolve([]); });
  });
}

/** 验收通过后的**远端回收**（用户口径 2026-09-13）：远端包跟随「验收通过」按钮同步删除。
 *  删的是验收记录里的产物快照（远端已经不在了也照发 —— `rm -f` 幂等，不必先问一遍）。
 *  返回被删（或本来就不在）的名单，写进 `acceptance.remoteDeleted` 并发回面板。 */
async function deleteAcceptedRemotes(acc) {
  const names = ((acc && acc.artifacts) || []).map((a) => String((a && a.name) || '')).filter(Boolean);
  if (!names.length) return [];
  const gone = await deleteRemoteArtifacts(names);
  await refreshArtifactsCoalesced(true); // 面板立刻看到"远端没了、本地那份还在（仅本地）"
  return gone;
}

/** 把 dist/*.tar.gz 拷回 Windows（走 wsl cat → 本地文件，兼容 WSL1）。**返回 Promise**。
 *  ★ 已存在且**大小一致**的跳过：这样"每次出包自动拉回"就只拷新包/变了的包，
 *  不会每轮把几 MB 全量重拷一遍（原来每次都全量）。
 *  ★ 改成**流式异步**（过去是 `execFileSync(cat, {maxBuffer: 1GiB})`）：每个包几 MB，
 *  同步读会把事件循环按住数百毫秒～数秒（拉回又正好发生在"刚出包、面板正在刷"的时刻）。
 *  先写 `<名字>.part` 再 rename —— 半截文件不会被当成"已拉回"。`only` 给单名时只拉那一个。 */
async function pullArtifacts(announce = true, only = '') {
  const want = artifacts.filter((a) => !only || a.name === only);
  if (!want.length) {
    if (announce) push(only ? `产物列表里没有 ${only}` : '没有可拉回的产物（dist/ 为空）', 'warn');
    return { ok: true, copied: 0, skipped: 0 };
  }
  mkdirSync(PULL_DIR, { recursive: true });
  let copied = 0, skipped = 0;
  const failures = [];
  for (const a of want) {
    const wslName = String(a.raw || a.name).replace(/"/g, '');
    if (!/^[A-Za-z0-9._\r-]+\.tar\.gz$/.test(wslName) || wslName.includes('/')) continue;
    const target = join(PULL_DIR, a.name);
    const expected = Number(a.size) || 0;
    // 已存在且大小正确才跳过；历史截断文件（例如旧的 6 MiB 截断）会被重拉修复。
    try {
      if (existsSync(target)) {
        const have = statSync(target).size;
        if (!expected || have === expected) { skipped += 1; continue; }
        rmSync(target, { force: true });
      }
    } catch { /* 读不到就当没拉过 */ }
    const tmp = `${target}.part`;
    try { rmSync(tmp, { force: true }); } catch { /* 忽略 */ }
    const fail = (why) => {
      try { rmSync(tmp, { force: true }); } catch { /* 忽略 */ }
      failures.push(`${a.name}：${why}`);
      push(`拉回失败 ${a.name}：${why}`, 'error');
    };
    // WSL1 的 `bash -lc cat` 大包 stdout 管道在本 agent 里曾截断到 6 MiB
    // （6,291,456 B）。盘符路径优先让 WSL 直接写入 `/mnt/<drive>/.../.part`，
    // 不再经 stdout 管道；写完后严格校验字节数，大小不符绝不落地。
    if (/^[A-Za-z]:[\\/]/.test(PULL_DIR)) {
      const wslTmp = winPathToWsl(tmp);
      const r = await wslRun(
        `mkdir -p ${shq(dirname(wslTmp))} && cp -f -- "$HOME/${WSL_HOME_REPO}/dist/${wslName}" ${shq(wslTmp)}`,
      );
      if (r.code !== 0) {
        fail(`WSL 直接复制失败（exit=${r.code}）：${String(r.out).trim().split('\n')[0] || '（无输出）'}`);
        continue;
      }
      let got = 0;
      try { got = statSync(tmp).size; } catch { /* 下面按 0 处理 */ }
      if (expected && got !== expected) {
        fail(`大小不符 ${got} != ${expected}（已删除半截文件）`);
        continue;
      }
      try {
        renameSync(tmp, target);
        copied += 1;
        push(`已拉回：${a.name} → ${target}（${got} B）`, 'ok');
      } catch (e) { fail(String(e.message)); }
      continue;
    }
    // 非盘符路径（UNC / 相对目录）退回流式 cat，但同样严格校验大小。
    const res = await new Promise((resolve) => {
      // 必须经 shell 读文件：`wsl -e cat $HOME/...` **不会展开 $HOME**（-e 不经过 shell）
      const child = wslSpawn(`cat "$HOME/${WSL_HOME_REPO}/dist/${wslName}"`);
      const out = createWriteStream(tmp);
      let bytes = 0;
      let failed = null;
      child.stdout.on('data', (b) => { bytes += b.length; });
      child.stdout.pipe(out);
      child.stderr.on('data', (b) => { failed = failed || String(b).trim().split('\n')[0]; });
      out.on('error', (e) => { failed = failed || String(e.message); });
      child.on('error', (e) => { failed = failed || String(e.message); });
      child.on('close', (code) => {
        out.end(() => {
          if (code !== 0 || failed) return resolve({ ok: false, why: failed || `exit=${code}` });
          try {
            const got = statSync(tmp).size;
            if (expected && got !== expected) return resolve({ ok: false, why: `大小不符 ${got} != ${expected}（已删除半截文件）` });
            renameSync(tmp, target);
            resolve({ ok: true, bytes: got });
          } catch (e) { resolve({ ok: false, why: String(e.message) }); }
        });
      });
    });
    if (res.ok) {
      copied += 1;
      push(`已拉回：${a.name} → ${target}（${res.bytes} B）`, 'ok');
    } else fail(res.why);
  }
  if (announce) push(`拉回完成：新拷 ${copied} 个、跳过 ${skipped} 个${failures.length ? `、失败 ${failures.length} 个` : ''}`, failures.length ? 'error' : (copied || skipped ? 'ok' : 'warn'));
  refreshArtifacts();
  return { ok: failures.length === 0, copied, skipped, failed: failures.length, failures };
}

/** explorer.exe 的绝对路径。**不能依赖 PATH**：agent 由 DSH 拉起，环境里的 PATH 未必含
 *  `C:\Windows`（实测 `spawn explorer.exe` 直接 ENOENT）。用 SystemRoot/WINDIR 拼绝对路径。 */
function explorerPath() {
  const root = process.env.SystemRoot || process.env.WINDIR || 'C:\\Windows';
  const p = join(root, 'explorer.exe');
  return existsSync(p) ? p : 'explorer.exe'; // 实在找不到才退回 PATH
}

/** 打开给定路径：目录 → 文件夹窗口；文件 → 用系统默认程序打开它
 *  （产物是 .tar.gz，默认程序通常是解压工具，正好用来"看看包里有什么"）。
 *  按用户要求，行列按钮对产物走的就是这条"打开文件"。
 *  ★ 三个坑都踩过：
 *  ① **不能 detached**：Windows 上 detached 会请求 CREATE_BREAKAWAY_FROM_JOB，而本进程由 DSH 的
 *     Job Object 监管，创建失败时 Node 抛的是子进程的 **`error` 事件** —— 异步抛出，外层 try/catch
 *     **抓不到**，结果是未捕获异常、agent **静默退出**（表现为"点一下面板就重启"）。
 *  ② **必须挂 error 监听**，并且**必须等结果**：spawn 失败是异步的，只看 `spawn()` 不抛异常就返回
 *     ok:true 是**假成功**（实测：接口回 200，日志里却是 ENOENT，界面上什么都不弹）。
 *     这里等 `spawn`/`error` 事件（或 300ms 兜底）再作答。
 *  ③ `explorer.exe` 要走绝对路径（见 explorerPath）。
 *  另外 explorer.exe 成功时也可能返回非 0，所以不看退出码、不等待它结束。 */
async function openInExplorer(target) {
  const exe = explorerPath();
  return await new Promise((resolve) => {
    let settled = false;
    const done = (v) => { if (!settled) { settled = true; resolve(v); } };
    let child;
    try {
      child = spawn(exe, [target], { stdio: 'ignore', windowsHide: false });
    } catch (err) {
      push(`打开资源管理器失败：${String(err.message).split('\n')[0]}`, 'warn');
      return done({ ok: false, error: `打开失败：${String(err.message).split('\n')[0]}` });
    }
    child.on('error', (err) => {
      const msg = String(err.message).split('\n')[0];
      push(`打开资源管理器失败：${msg}（用 ${exe}）`, 'warn');
      done({ ok: false, error: `打开失败：${msg}` });
    });
    child.on('spawn', () => done({ ok: true, opened: target, via: exe }));
    setTimeout(() => done({ ok: true, opened: target, via: exe, note: '未等到 spawn 事件，按已下发处理' }), 300).unref?.();
    child.unref();
  });
}
/** 产物名 → 本地路径。**必须挡目录穿越**：只认"纯文件名 + .tar.gz"，且必须落在拉回目录内。 */
function localArtifactPath(name) {
  const n = String(name || '').replace(/"/g, '');
  if (!/^[A-Za-z0-9._-]+\.tar\.gz$/.test(n) || n.includes('/') || n.includes('..')) return '';
  return join(PULL_DIR, n);
}

// --- commit 归档 -----------------------------------------------------------
// 键统一取短 sha 的**前 7 位**：job.commit 来自 `git rev-parse --short`，产物名里嵌的也是同一段。
const shaKey = (s) => String(s || '').trim().slice(0, 7);
const stampMs = (ms) => (ms ? new Date(ms).toLocaleString('zh-CN', { hour12: false }) : '');
/** 产物名实测形如 `<pkg>-<ver>-local-<sha7>-openwrt-<arch>.tar.gz` → 抠出中间那段 sha。 */
const SHA_IN_NAME_RE = /-([0-9a-f]{7,40})-openwrt-/i;
const blankCommit = (sha) => ({
  sha, subject: '', firstAtMs: 0, lastAtMs: 0, jobIds: [], status: 'none',
  errorKind: 'none', errors: [], firstError: '', durationMs: 0, artifacts: [], pushed: false,
  // 改动类型：docs（纯文档，免门禁）/ mixed（文档+代码）/ code / unknown（取不到改动清单）
  kind: 'unknown', changedFiles: 0, docsCount: 0, docsSkipped: false,
  // 有没有跑通过门禁（cargo check）；构建时工作树是否干净；实体机验收结论
  checked: false, dirty: false, acceptance: blankAcceptance(),
  // 这个提交**出过**的产物（按名字累积，不随 dist/ 轮转消失）
  produced: {},
});

function commitRecord(sha, subject) {
  const k = shaKey(sha);
  if (!k) return null;
  let r = commitArchive.get(k);
  if (!r) { r = blankCommit(k); r.firstAtMs = Date.now(); commitArchive.set(k, r); }
  if (subject && !r.subject) r.subject = subject;
  // 改动类型在这里**按单提交**补齐：凡是进了归档的 sha（跑过任务、或只是从产物名里认出来的）
  // 都能显示"纯文档 / 工具改动 / 文档+代码 / 纯代码"。注意**不要**把区间口径的结果写到某条记录上 ——
  // "区间里有代码"不代表"HEAD 这个提交是代码"。
  if (r.kind === 'unknown') {
    const c = classifyChange(k);
    r.kind = c.kind; r.changedFiles = c.files; r.docsCount = c.docsCount;
  }
  // 全 40 位 sha：本仓库是**私有库**，缩写 sha 拼 `/commit/<sha>/checks` 这类子路径解析不了（实测 404）。
  // 链接一律用全 sha，所以在这里解析一次并随归档落盘。
  if (!r.fullSha) r.fullSha = gitRev(k) || '';
  return r;
}

/** 任务结束后把结果归到它对应的 commit。同一 commit 跑多次就是**合并**到同一条。 */
function archiveJob(job) {
  const r = commitRecord(job.commit, job.subject);
  if (!r) return;
  if (!r.jobIds.includes(job.id)) r.jobIds.push(job.id);
  r.lastAtMs = Date.now();
  const verdict = job.killedBy ? 'stopped' : ((job.exitCode === 0 && !job.overBudget) ? 'pass' : 'fail');
  r.status = verdict;                        // **展示用**：最近一次任务的结果
  if (job.runId) r.gateStatus = verdict;     // **红线判定用**：只有整条门禁流水线的裁决才写它
  // 错误证据：单步任务成功**不得**抹掉流水线失败的原因 —— 否则面板一片绿，
  // 而 push 被拦，人却查不到是为什么（审计 B2）。
  const keepEvidence = r.gateStatus === 'fail' && !job.runId && !job.errors.length;
  if (!keepEvidence) {
    r.errorKind = job.errorKind || 'none';
    r.errors = (job.errors || []).slice(0, 20);
    r.firstError = job.firstError || '';
  }
  // 同一轮流水线的多个阶段：耗时**累加**成整轮的量（否则面板上的"耗时"只是最后一个阶段，
  // 而门禁真正的代价是 sync+check+test+build 的总和）。换一轮流水线/手动任务则重新计。
  if (job.runId && r.runId === job.runId) r.durationMs = (r.durationMs || 0) + (job.durationMs || 0);
  else { r.durationMs = job.durationMs || 0; r.runId = job.runId || 0; }
  // 二进制体积留痕（按架构）：发版预检要拿它跟预算比，面板/趋势也读它。
  // 构建脚本打的 `==> 体积：N B` 被 runAction 解析进 job.sizeBytes。
  if (job.sizeBytes && job.arch) {
    r.binaryBytes = Object.assign({}, r.binaryBytes || {}, { [job.arch]: job.sizeBytes });
  }
  pruneCommits();
}

function pruneCommits() {
  if (commitArchive.size <= COMMIT_MAX) return;
  const byAge = [...commitArchive.values()].sort((a, b) => (a.lastAtMs || a.firstAtMs) - (b.lastAtMs || b.firstAtMs));
  while (commitArchive.size > COMMIT_MAX) commitArchive.delete(byAge.shift().sha);
}

/** 产物是"每次重建"的，所以 `artifacts`（当前还在 dist/ 里的）先清空再挂 —— 否则被清理掉的
 *  产物会在面板上变成幽灵。但 `produced` 是**累积台账**：只要出过包就记下来（含名字/大小/时间），
 *  这样"按 commit 回查产物"不会因为 dist/ 轮转（每架构只留一个包）而失忆。 */
function linkArtifacts() {
  for (const r of commitArchive.values()) r.artifacts = [];
  for (const a of artifacts) {
    const sha = shaKey((SHA_IN_NAME_RE.exec(String(a.name || '')) || [])[1]);
    if (!sha) continue;
    const r = commitRecord(sha);
    if (!r) continue;
    r.artifacts.push({ name: a.name, size: a.size, mtime: a.mtime, pulled: a.pulled });
    r.produced = r.produced || {};
    const prev = r.produced[a.name];
    // 同名包重出（覆盖）也要更新大小/时间
    if (!prev || prev.size !== a.size || prev.mtime !== a.mtime) {
      r.produced[a.name] = { size: a.size, mtime: a.mtime };
    }
  }
}

/** 给 /status 用的**紧凑**列表：带产物（小），但**不带 errors 数组** ——
 *  50 条 × 20 条错误会把每次状态广播撑到几十 KB，而状态在任务中每条错误都会广播一次。
 *  错误明细走 /commit?sha= 按需取。 */
/** `commitList()` 每行的推送判定：**按行签名记忆**。
 *  为什么必须记忆：状态每 10s 广播一次、侧栏每 2.5s 轮询一次，而 `pushReadiness` 会走归档查询 +
 *  （缺 fullSha 时）fork git；49 行 × 每次广播 = 界面永远在"算状态"（卡顿事故）。
 *  签名只包含**会影响判定**的字段：门禁结论/验收态/脏树/已推送 —— 任一变化都会换签名并重算。 */
const pushMemo = new Map(); // sha → { sig, v }
function pushOfRow(r) {
  const acc = r.acceptance || {};
  const sig = [r.sha, r.fullSha || '', r.kind || '', r.gateStatus || '', r.status || '',
    r.checked ? 1 : 0, r.dirty ? 1 : 0, acc.state || '', acc.at || '', r.pushed ? 1 : 0].join('|');
  const hit = pushMemo.get(r.sha);
  if (hit && hit.sig === sig) return hit.v;
  const v = pushReadiness(r.sha, r.fullSha);
  pushMemo.set(r.sha, { sig, v });
  while (pushMemo.size > COMMIT_MAX * 4) pushMemo.delete(pushMemo.keys().next().value);
  return v;
}

/** 归档行的**有效验收态**：门禁没过的提交**不是验收对象**（用户口径 2026-09-13）——
 *  它的处置是"再提一个新提交修正后重推"，既不推也不验。持久化状态里可能还留着**旧版**写下的
 *  `pending`（那时还没有这条规则；实测用户点名：`2be6716` 已 FAIL 却还挂着"待验收"），
 *  所以读取时也按现规则归一，而不是只靠"下一个任务结算"去改（那样老记录会一直挂着）。
 *  **已 passed 的人工结论不动**。返回 `{ acc, deadEnd }`。 */
function effectiveAcceptance(r) {
  const acc0 = r.acceptance || blankAcceptance();
  const eff = r.gateStatus || r.status || 'none';
  const deadEnd = r.kind !== 'docs' && r.kind !== 'tools' && eff !== 'pass' && acc0.state !== 'passed';
  if (!deadEnd) return { acc: acc0, deadEnd: false, eff };
  return {
    acc: { ...acc0, state: 'none', note: acc0.note || `门禁结论 ${eff}：由新提交修正后重推，本提交不需要验收` },
    deadEnd: true, eff,
  };
}

const commitList = () => {
  const onRemote = pushedSet();
  const web = remoteWebUrl();
  const tags = tagMap();
  return [...commitArchive.values()]
    .sort((a, b) => (b.lastAtMs || b.firstAtMs) - (a.lastAtMs || a.firstAtMs))
    .map((r) => {
      const tag = tags.get(r.sha) || '';
      const full = r.fullSha || '';
      // 链接一律基于**全 sha**；API 拿到什么就显示什么（run 的真实链接 + 结论），
      // 拿不到时退回确定性的通用页，且不假装有 run。
      const gh = ghCache.get(r.sha) || null;
      const ea = effectiveAcceptance(r); // ★ 门禁没过的提交在这里被归一成"不需要验收"
      return {
        sha: r.sha, subject: r.subject,
        firstAt: stampMs(r.firstAtMs), lastAt: stampMs(r.lastAtMs || r.firstAtMs),
        jobIds: r.jobIds, status: r.status, errorKind: r.errorKind, errorCount: r.errors.length,
        firstError: r.firstError, durationMs: r.durationMs,
        // 以实际远端跟踪引用为准；历史上记过 pushed 的仍保留（换了 ref 也不至于丢信息）
        pushed: !!r.pushed || onRemote.has(r.sha),
        pushedRef: watch.ref,
        // GitHub 链接：commit 页、该提交的 checks（= 该提交的自动化运行列表）、以及打了 tag 时的 Release 页。
        // 有 API 结果时用它给的权威地址与**每一次 run** 的链接（CI / 发版打包都在这）。
        fullSha: full,
        url: (gh && gh.commitUrl) || (web && full ? web + '/commit/' + full : ''),
        checksUrl: web && full ? web + '/commit/' + full + '/checks' : '',
        actionsUrl: web ? web + '/actions' : '',
        runs: (gh && gh.runs) || [],
        ghNote: (gh && gh.note) || '',
        tag,
        releaseUrl: web && tag ? web + '/releases/tag/' + encodeURIComponent(tag) : '',
        kind: r.kind || 'unknown', changedFiles: r.changedFiles || 0, docsCount: r.docsCount || 0,
        docsSkipped: !!r.docsSkipped,
        checked: !!r.checked, dirty: !!r.dirty,
        // `gateStatus` = **整条门禁流水线的裁决**（红线判定读它）；`status` 只是"最近一次任务"的展示口径。
        // 两者分开是为了让"test 失败后手动跑一次 check"没法把提交翻回可推（审计 B2）。
        gateStatus: r.gateStatus || '',
        // 各架构二进制的体积留痕（发版预检/趋势读它；来源是构建脚本打的 `==> 体积：N B`）
        binaryBytes: r.binaryBytes || {},
        acceptance: ea.acc,
        acceptanceState: ea.acc.state || 'none',
        // 门禁没过 → 不是验收对象（面板据此显示「不需验收」而不是「待验收」）
        acceptanceDeadEnd: ea.deadEnd,
        acceptanceNote: ea.acc.note || '',
        produced: r.produced || {},
        // 推送判定也一起下发：面板/AI 不必自己拼规则（钩子走 /push-check 的纯文本口径）
        push: (() => { const p = pushOfRow(r); return { ok: p.ok, reason: p.reason }; })(),
        artifactCount: r.artifacts.length, artifacts: r.artifacts,
      };
    });
};

const commitDetail = (sha) => {
  const r = commitArchive.get(shaKey(sha));
  if (!r) return null;
  return { ...r, firstAt: stampMs(r.firstAtMs), lastAt: stampMs(r.lastAtMs || r.firstAtMs) };
};

// --- 持久化 / 单实例 / 收尾 ------------------------------------------------
function pidAlive(pid) {
  try { process.kill(pid, 0); return true; } catch (err) { return err && err.code === 'EPERM'; }
}

/** 单实例锁：两个 agent 指向同一仓库会互相抢日志、状态文件与拉回目录。 */
const LOCK_STARTED_AT = new Date().toISOString();
function acquireLock() {
  if (hasFlag('--no-lock')) return;
  try {
    if (existsSync(LOCK_FILE)) {
      const old = JSON.parse(readFileSync(LOCK_FILE, 'utf8'));
      const foreign = old && Number.isInteger(old.pid) && old.pid !== process.pid && pidAlive(old.pid);
      if (foreign && !hasFlag('--force')) {
        console.error(`已有 wsl-agent 在跑：pid=${old.pid} port=${old.port ?? '?'} 起于 ${old.startedAt}`);
        console.error('  同一仓库的两个实例会互相抢：');
        console.error(`    ${LOG_FILE}`);
        console.error(`    ${STATE_FILE}`);
        console.error(`    ${PULL_DIR}`);
        console.error('  确认那个进程已僵死可加 --force 接管，否则先结束它。');
        process.exit(1);
      }
      if (foreign) console.error(`[warn] --force：接管仍被 pid ${old.pid} 占用的锁`);
    }
  } catch { /* 锁文件坏了当作没有锁 */ }
  writeLock();
}

/** 锁文件同时是**服务句柄**：port/url 写在里面，任何对话 `cat` 一下就知道该调的地址。 */
function writeLock(extra = {}) {
  try {
    mkdirSync(dirname(LOCK_FILE), { recursive: true });
    const body = { pid: process.pid, workspace: WIN_REPO, distro: DISTRO, startedAt: LOCK_STARTED_AT, ...extra };
    writeFileSync(LOCK_FILE, `${JSON.stringify(body, null, 1)}\n`, 'utf8');
  } catch { /* 忽略 */ }
}

function releaseLock() {
  try {
    if (!existsSync(LOCK_FILE)) return;
    const cur = JSON.parse(readFileSync(LOCK_FILE, 'utf8'));
    if (cur && cur.pid === process.pid) rmSync(LOCK_FILE, { force: true });
  } catch { /* 忽略 */ }
}

/** 只留面板真正要用的字段：`cmd` 是长 shell 串、`errors` 已在此截断，避免状态文件无界增长。 */
function jobForState(j) {
  return {
    id: j.id, action: j.action, commit: j.commit, startedAtText: j.startedAtText,
    durationMs: j.durationMs, exitCode: j.exitCode, errorKind: j.errorKind,
    firstError: j.firstError, killedBy: j.killedBy || '', errors: (j.errors || []).slice(0, 20),
  };
}
const isJobLike = (j) => j && Number.isInteger(j.id) && typeof j.action === 'string' && Array.isArray(j.errors);

/** 恢复 {jobSeq, history, watch}。坏文件/版本不符一律按全新启动 —— 状态文件绝不能变成启动阻塞点。 */
function loadState() {
  try {
    if (!existsSync(STATE_FILE)) return;
    const raw = JSON.parse(readFileSync(STATE_FILE, 'utf8'));
    if (!raw || raw.version !== STATE_VERSION) {
      push(`状态文件版本不符（${raw && raw.version} ≠ ${STATE_VERSION}），按全新启动`, 'warn');
      return;
    }
    if (Number.isInteger(raw.jobSeq) && raw.jobSeq >= 0) jobSeq = raw.jobSeq;
    if (Array.isArray(raw.history)) history.push(...raw.history.filter(isJobLike).slice(-HISTORY_MAX));
    // 任务号必须严格大于已恢复的历史最大号，否则新任务会和旧记录撞号（日志里出现两个 #7）
    const maxId = history.reduce((m, j) => Math.max(m, j.id), 0);
    if (jobSeq < maxId) jobSeq = maxId;
    const w = raw.watch;
    if (w && typeof w === 'object') {
      // CLI/ENV 明确表过态的，不该被状态文件覆盖
      if (AUTO_FLAG === null && typeof w.on === 'boolean') watch.on = w.on;
      // 状态文件里的架构只有在"命令行/环境没表过态"时才采纳；采纳即算表过态
      if (!archExplicit && typeof w.arch === 'string' && (w.arch === '' || ARCHES.includes(w.arch))) { watch.arch = w.arch; archExplicit = true; }
      if (!AUTO_REF_ARG && typeof w.ref === 'string' && w.ref) watch.ref = w.ref;
      if (typeof w.lastBuiltSha === 'string') watch.lastBuiltSha = w.lastBuiltSha;
      if (typeof w.lastAutoSha === 'string') watch.lastAutoSha = w.lastAutoSha;
      if (typeof w.lastAutoAt === 'string') watch.lastAutoAt = w.lastAutoAt;
    }
    // 反馈队列：重启后仍在（工作区可能在下一轮才读它）
    if (Array.isArray(raw.feedback)) {
      feedbackItems = raw.feedback.filter((f) => f && typeof f === 'object' && Number.isInteger(f.id)).slice(-FEEDBACK_MAX);
      feedbackSeq = Number.isInteger(raw.feedbackSeq) ? raw.feedbackSeq : (feedbackItems.reduce((m, f) => Math.max(m, f.id), 0));
    }
    // commit 归档：坏记录跳过，不让它把整个状态文件带废
    if (Array.isArray(raw.commits)) {
      for (const c of raw.commits) {
        const k = shaKey(c && c.sha);
        if (!k) continue;
        commitArchive.set(k, { ...blankCommit(k), ...c, sha: k });
      }
      pruneCommits();
    }
    // 改动类型是**派生数据**：每次启动全量重算（历史上加过/改过规则，不能只补 unknown）。
    // 最多 50 条 × 一条 git show，启动时一次的开销可接受。
    let reclassified = 0;
    for (const r of commitArchive.values()) {
      const c = classifyChange(r.sha);
      if (c.kind === 'unknown') continue;
      if (r.kind !== c.kind) reclassified++;
      r.kind = c.kind; r.changedFiles = c.files; r.docsCount = c.docsCount;
      // 规则变化可能让一条记录从"要验收"变成"免验收"：此时残留的 pending 是**无意义**的
      // （面板会显示"待验收"却根本不需要验），清掉它。
      if ((r.kind === 'tools' || r.kind === 'docs') && r.acceptance && r.acceptance.state === 'pending') {
        r.acceptance = blankAcceptance();
      }
      // ★ **门禁没过的提交也不是验收对象**（用户口径 2026-09-13）：旧版状态里留下的 pending 一并归一，
      //   否则面板会一直挂着"待验收"（实测用户点名：`2be6716` 已 FAIL 却显示待验收）。
      const ea = effectiveAcceptance(r);
      if (ea.deadEnd && r.acceptance.state === 'pending') {
        r.acceptance = ea.acc;
        reclassified++;
      }
    }
    if (reclassified) push(`已按当前规则重算 ${reclassified} 条归档的改动类型（纯文档/工具改动/文档+代码/纯代码）`, 'ok');
    push(`已恢复上次状态：历史 ${history.length} 条、commit 归档 ${commitArchive.size} 个、任务号续至 #${jobSeq}${raw.savedAt ? `（存于 ${raw.savedAt}）` : ''}`, 'ok');
  } catch (err) {
    push(`状态文件读取失败（按全新启动）：${String(err.message).split('\n')[0]}`, 'warn');
  }
}

let stateDirty = false;
let stateTimer = null;
function saveState(now = false) {
  stateDirty = true;
  if (now) return writeState();
  if (stateTimer) return;
  stateTimer = setTimeout(() => { stateTimer = null; writeState(); }, 500);
  stateTimer.unref?.();
}
/** 原子写（tmp + rename）：强杀/掉电只会留下 `.tmp`，不会把半个 JSON 变成下次启动的坏输入。 */
function writeState() {
  if (!stateDirty) return;
  stateDirty = false;
  const data = {
    version: STATE_VERSION,
    savedAt: new Date().toISOString(),
    jobSeq,
    history: history.slice(-HISTORY_MAX).map(jobForState),
    commits: [...commitArchive.values()],
    watch: { on: watch.on, mode: watch.mode, arch: watch.arch, ref: watch.ref, lastBuiltSha: watch.lastBuiltSha, lastAutoSha: watch.lastAutoSha, lastAutoAt: watch.lastAutoAt },
    feedback: feedbackItems.slice(-FEEDBACK_MAX),   // 反馈队列（给"工作区"读的下游动作），重启不丢
    feedbackSeq,
  };
  try {
    mkdirSync(dirname(STATE_FILE), { recursive: true });
    const tmp = `${STATE_FILE}.tmp`;
    writeFileSync(tmp, `${JSON.stringify(data, null, 1)}\n`, 'utf8');
    renameSync(tmp, STATE_FILE);
  } catch (err) {
    push(`状态文件写入失败：${String(err.message).split('\n')[0]}`, 'warn');
  }
}

let shuttingDown = false;
/** 收尾：结束当前任务 → 等它结算（这样最后一条任务也能落盘）→ flush 日志 → 释放锁 → 退出。 */
function shutdown(sig) {
  if (shuttingDown) return;
  shuttingDown = true;
  push(`收到 ${sig}，收尾中（结束当前任务 / 落盘状态 / 释放锁）…`, 'warn');
  const exitNow = () => {
    flushLog();
    saveState(true);
    releaseLock();
    process.exit(0);
  };
  if (!activeCount() && !currentRun) return exitNow();
  killCurrentJob(`收到 ${sig}`, 'stopped');
  const deadline = Date.now() + Math.min(KILL_GRACE_MS, 5000);
  const iv = setInterval(() => {
    if (Date.now() > deadline || (!activeCount() && !currentRun)) { clearInterval(iv); exitNow(); }
  }, 200);
}

// --- 页面 -----------------------------------------------------------------
const PAGE = `<!doctype html><meta charset="utf-8"><title>WSL 构建代理</title>
<style>
/* 设计令牌：颜色/圆角集中在这里，改主题只动这一处（行高三个变量仍在下面的 :root 里）。 */
:root{--bg:#070e1a;--bg-2:#0b1526;--panel:#0f1c31;--panel-2:#0c1729;--line:#1e293b;--line-2:#334155;
  --fg:#e6edf7;--fg-2:#c7d2e0;--muted:#8fa3bd;--accent:#60a5fa;--accent-dim:#1d4ed8;
  --ok:#4ade80;--warn:#fbbf24;--err:#f87171;--radius:10px}
*,*::before,*::after{box-sizing:border-box}
body{background:radial-gradient(1100px 520px at 12% -12%,#13253f 0%,var(--bg) 62%) fixed var(--bg);color:var(--fg);
  font:13px/1.55 ui-monospace,SFMono-Regular,Consolas,Menlo,monospace;margin:0;padding:14px;box-sizing:border-box;
  height:100vh;display:flex;flex-direction:column;overflow:hidden;-webkit-font-smoothing:antialiased}
::selection{background:#1d4ed8;color:#fff}
/* 整页不再出现右侧滚动条：页面高度恒等于视口，卡片区自己滚 */
.scroller{flex:1 1 auto;min-height:0;overflow:auto;overscroll-behavior:contain;padding-right:6px}
/* 顶栏：左侧色条 + 标题，右侧状态 */
h3{margin:0 0 10px;display:flex;align-items:center;gap:8px;font-size:15px;font-weight:600;letter-spacing:.2px;
  padding-bottom:8px;border-bottom:1px solid var(--line)}
h3::before{content:'';width:4px;height:16px;border-radius:2px;background:linear-gradient(180deg,var(--accent),var(--accent-dim))}
h3 #state{margin-left:auto;font-weight:400;font-size:12.5px}
/* 工具条：分组横排，窄屏自动换行（button 自身不再带外边距，靠 gap） */
.toolbar{display:flex;flex-wrap:wrap;gap:6px;align-items:center;margin-bottom:12px}
.toolbar .sep{width:1px;height:20px;background:var(--line-2);margin:0 3px}
.card{background:linear-gradient(180deg,var(--panel) 0%,var(--panel-2) 100%);border:1px solid var(--line);
  border-radius:var(--radius);padding:10px 12px;margin-bottom:10px;box-shadow:0 8px 24px -20px #000}
/* 卡片标题：统一加一根强调色小条（纯 CSS，不用改每张卡的 HTML） */
.card>b:first-of-type{font-size:13.5px;font-weight:600;color:#fff;letter-spacing:.2px}
.card>b:first-of-type::before{content:'';display:inline-block;width:3px;height:12px;border-radius:2px;
  background:var(--accent);margin-right:8px;vertical-align:-1px}
.card>b:first-of-type+span.muted{margin-left:8px;font-size:12px}
button{background:#16233a;color:var(--fg-2);border:1px solid var(--line-2);border-radius:7px;padding:5px 11px;
  font:inherit;font-size:12.5px;cursor:pointer;transition:background .12s,border-color .12s,color .12s}
button:hover:not(:disabled){background:#1e3050;border-color:#475569;color:#fff}
button:active:not(:disabled){transform:translateY(1px)}
button:disabled{opacity:.45;cursor:not-allowed}
button:focus-visible{outline:2px solid var(--accent);outline-offset:1px}
button[data-act="build"]{border-color:#1e40af;color:#bfdbfe}
button[data-act="stop"]{border-color:#7f1d1d;color:#fecaca}
button[data-act="clean"],button[data-act="pull"]{color:var(--muted)}
#log{white-space:pre-wrap;background:#020617;border:1px solid var(--line);border-radius:var(--radius);padding:10px;height:calc(var(--err-h) * 10);overflow:auto;font-size:12.5px;line-height:var(--err-h);box-sizing:content-box} /* 日志固定 10 行高，内容内部滚动（content-box：height 就是 10 行内容高，不算 padding/border） */
.e{color:var(--err)}.w{color:var(--warn)}.ok{color:var(--ok)}.muted{color:var(--muted)}
table{width:100%;border-collapse:collapse;font-variant-numeric:tabular-nums}
td,th{border-bottom:1px solid var(--line);padding:4px 6px;text-align:left}
th{font-size:11.5px;font-weight:600;letter-spacing:.4px;text-transform:uppercase;color:var(--muted)}
a{color:var(--accent)}a:hover{color:#93c5fd}
.badge{border-radius:999px;padding:1px 8px;font-size:11.5px;font-weight:600;letter-spacing:.2px;white-space:nowrap}
/* 状态键值表：标签/值两列对齐，长路径自动折行 */
.kv{display:grid;grid-template-columns:max-content 1fr;gap:3px 12px;font-size:12.5px}
.kv .k{color:var(--muted);white-space:nowrap}
.kv .v{color:var(--fg-2);overflow-wrap:anywhere}
.kv .v b{color:#fff;font-weight:600}
.pill{border-radius:999px;padding:1px 9px;font-size:12px;border:1px solid transparent}
.pill.on{background:rgba(74,222,128,.12);color:var(--ok);border-color:rgba(74,222,128,.35)}
.pill.off{background:rgba(148,163,184,.1);color:var(--muted);border-color:var(--line-2)}
.b-env{background:#7f1d1d}.b-link{background:#78350f}.b-compile{background:#1e3a8a}.b-test{background:#4a1d96}.b-other{background:#334155}
.b-timeout{background:#7c2d12}.b-stopped{background:#3f3f46}.b-running{background:#78350f;color:#fde68a}
/* 改动类型徽标：纯文档=灰（免门禁），纯代码/文档+代码=蓝（要门禁）。颜色刻意与"错误分类"错开。 */
.b-docs{background:#334155;color:#cbd5e1}.b-tools{background:#0e7490;color:#cffafe}.b-code{background:#1d4ed8}.b-mixed{background:#5b21b6}.b-unknown{background:#3f3f46;color:#94a3b8}
/* 验收状态：待验收=琥珀（要人动手），已验收=绿，打回=红；不需验收=灰（门禁没过的死胡同提交）。 */
.b-acc-pending{background:#78350f;color:#fde68a}.b-acc-pass{background:#14532d;color:#bbf7d0}.b-acc-fail{background:#7f1d1d;color:#fecaca}
.b-acc-none{background:#3f3f46;color:#cbd5e1}
/* 验收卡片：待验收时整卡描边高亮，避免"忘了推"。 */
#accCard.pending{border-color:#f59e0b;box-shadow:0 0 0 1px #78350f inset}
#accCard.failed{border-color:#ef4444}
.accbody{margin-top:6px}
.accrow{display:flex;flex-wrap:wrap;gap:10px;align-items:center;margin:4px 0}
.acclist{height:calc(var(--err-h) * 3);max-height:calc(var(--err-h) * 3);overflow:auto;background:#020617;border:1px solid var(--line);border-radius:6px;padding:4px 8px;box-sizing:content-box}
.accchk{display:inline-block;margin-right:12px;white-space:nowrap}
.accinput{background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:4px;padding:3px 6px}
.accbtn{background:#166534;color:#dcfce7;border:1px solid #22c55e;border-radius:6px;padding:4px 12px;cursor:pointer}
.accbtn.no{background:#7f1d1d;color:#fee2e2;border-color:#ef4444}
.accbtn:disabled{opacity:.5;cursor:not-allowed}
.accpush{background:#052e16;border:1px solid #166534;border-radius:6px;padding:6px 8px;margin-top:6px}
/* 验收对象点选：产物行/commit 行都能选（产物按**名字里的 sha** 选，比"当前 HEAD"准）。
   选中的那一行描边，避免"我到底在验收哪个提交"说不清。 */
#arts tbody tr,#cmts tbody tr{cursor:pointer}
#arts tbody tr.sel td,#cmts tbody tr.pinned td{background:#1d3055;box-shadow:inset 2px 0 0 var(--accent)}
.accpick{display:inline-flex;flex-wrap:wrap;gap:6px}
.accpick button{padding:2px 9px;font-size:11.5px}
.accpick button.cur{border-color:var(--accent);color:#bfdbfe}
/* 删除许可不满足 → 按钮置灰并给出原因（title；弹窗里另有完整清单） */
.accbtn.no.del-no{opacity:.4;cursor:not-allowed}
.loc{font-size:11.5px}
.loc.only{color:var(--warn);font-weight:600}
/* 推送列：每行一颗「推送」（只对 HEAD 且判定通过时可用） */
#cmts button.prow{padding:1px 7px;font-size:11.5px;line-height:1.25;margin-left:3px}
.pfilter{font-size:11.5px;color:var(--muted);margin-left:8px;user-select:none}
/* 删除范围弹窗：轻量遮罩 + 居中卡片（不用 native confirm —— 它给不了"本地/远端/两边"三选一） */
#modal{position:fixed;inset:0;background:rgba(2,6,23,.62);display:flex;align-items:center;justify-content:center;z-index:99}
#modal .mbody{background:linear-gradient(180deg,var(--panel) 0%,var(--panel-2) 100%);border:1px solid var(--line-2);
  border-radius:var(--radius);padding:14px 16px;box-shadow:0 20px 60px -20px #000;max-width:min(560px,90vw)}
/* 长文本弹窗（GitHub run 日志）：宽一点、内部滚动 —— 日志会长到几百行，遮罩层不影响页面高度预算 */
#modal .mbody.wide{max-width:min(1100px,94vw)}
.ghpre{max-height:62vh;overflow:auto;background:#0b1526;border:1px solid var(--line);border-radius:6px;
  padding:8px 10px;margin:8px 0;font-size:11.5px;line-height:1.5;white-space:pre-wrap;word-break:break-word}
.pass{background:#14532d;color:#4ade80;font-weight:700}.fail{background:#7f1d1d;color:#fca5a5;font-weight:700}
/* 固定行高 + 卡片内滚动：最近任务 5 行 / 当前任务错误 5 行 / 错误汇总 10 行。
   行高统一走 CSS 变量，max-height 由行数算出；错误行强制单行省略 —— 否则长路径
   会把行撑高、卡片高度随内容变化，整页跳动。 */
:root{--row-h:26px;--head-h:28px;--err-h:18px}
.scroll{overflow:auto;overscroll-behavior:contain}
.scroll::-webkit-scrollbar,.errs::-webkit-scrollbar{width:10px;height:10px}
.scroll::-webkit-scrollbar-thumb,.errs::-webkit-scrollbar-thumb{background:#334155;border-radius:5px}
.scroll::-webkit-scrollbar-track,.errs::-webkit-scrollbar-track{background:#0b1526}
#hist,#cmts,#arts{border-collapse:separate;border-spacing:0;table-layout:fixed}
#hist th,#hist td,#cmts th,#cmts td,#arts th,#arts td{height:var(--row-h);box-sizing:border-box;padding:2px 6px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
#hist thead th,#cmts thead th,#arts thead th{height:var(--head-h);position:sticky;top:0;z-index:2;background:#121f36;box-shadow:inset 0 -1px 0 var(--line-2)}
/* 斑马纹 + 悬停：横向扫读时不容易串行（行高不变，5 行预算不受影响） */
#hist tbody tr:nth-child(even) td,#cmts tbody tr:nth-child(even) td,#arts tbody tr:nth-child(even) td{background:rgba(148,163,184,.045)}
#hist tbody tr:hover td,#cmts tbody tr:hover td,#arts tbody tr:hover td{background:#16294a}
/* 数字列右对齐（配合 tabular-nums）：大小/耗时/错误数/产物数 */
#arts th:nth-child(2),#arts td:nth-child(2),#hist th:nth-child(1),#hist td:nth-child(1),
#hist th:nth-child(4),#hist td:nth-child(4),#hist th:nth-child(6),#hist td:nth-child(6),
#cmts th:nth-child(5),#cmts td:nth-child(5),#cmts th:nth-child(6),#cmts td:nth-child(6){text-align:right}
#cmts tbody tr{cursor:pointer}
#cmts tbody tr.pinned td{background:#1d3055;box-shadow:inset 2px 0 0 var(--accent)}
#arts td:last-child{white-space:nowrap}
/* 表格里的按钮必须比工具条上的更矮：表格单元格的 height 只是"最小高度"，
   行内控件一高就把行撑过 --row-h → 5 行预算立刻变成 4 行（实测 28.4px）。 */
#arts button{padding:2px 8px;font-size:11.5px;line-height:1.25}
.h5{max-height:calc(var(--head-h) + var(--row-h) * 5)}
/* 按用户要求：最近任务 / 按 commit 回查默认只露 **3 行**，其余用滚轮看（产物表仍是 5 行）。 */
.h3{max-height:calc(var(--head-h) + var(--row-h) * 3)}
.errs{height:calc(var(--err-h) * 5);max-height:calc(var(--err-h) * 5);overflow:auto;overscroll-behavior:contain} /* 错误日志固定 5 行 */
.errs.ten{height:calc(var(--err-h) * 10);max-height:calc(var(--err-h) * 10)} /* 固定 10 行；必须一并覆盖基类的 max-height，否则被压回 5 行 */
/* 「当前任务」只需要一眼看清正在报什么：3 行足够，剩下的空间留给下面几张卡。 */
.errs.three{height:calc(var(--err-h) * 3);max-height:calc(var(--err-h) * 3)}
/* 按需高度：高度跟内容走，行数上限仍由上面的 max-height 封顶。
   用于「按 commit 回查」的产物/错误明细 —— 一条记录也占满 5/10 行会留下大片空白。 */
.errs.flow{height:auto}
.err{height:var(--err-h);line-height:var(--err-h);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.err b{color:#fca5a5;font-weight:700}
.err .no{color:#475569;margin-right:6px}
/* 运行中一律用缓冲圈（纯 CSS，不依赖图片/字体）：状态行、任务行、当前动作按钮。 */
.spin{display:inline-block;width:10px;height:10px;border:2px solid #334155;border-top-color:#60a5fa;border-radius:50%;animation:sp .8s linear infinite;vertical-align:-1px;margin-right:5px}
button.busy::before{content:'';display:inline-block;width:9px;height:9px;border:2px solid #334155;border-top-color:#60a5fa;border-radius:50%;animation:sp .8s linear infinite;margin-right:6px;vertical-align:-1px}
button.busy{border-color:#60a5fa;color:#bfdbfe}
button.busy:disabled{opacity:1}
@keyframes sp{to{transform:rotate(360deg)}}
@media (prefers-reduced-motion:reduce){.spin,button.busy::before{animation-duration:2.4s}}
/* 滚动条统一（含卡片区与日志） */
.scroller::-webkit-scrollbar,#log::-webkit-scrollbar{width:10px;height:10px}
.scroller::-webkit-scrollbar-thumb,#log::-webkit-scrollbar-thumb{background:var(--line-2);border-radius:5px}
.scroller::-webkit-scrollbar-thumb:hover,#log::-webkit-scrollbar-thumb:hover{background:#475569}
.scroller::-webkit-scrollbar-track,#log::-webkit-scrollbar-track{background:transparent}
/* 空状态：占位文字弱化一点，不与真实数据抢注意力 */
.muted:only-child{font-style:italic}
/* 窄屏：值列换到下一行，按钮更紧凑 */
@media (max-width:900px){
  body{padding:10px}
  .kv{grid-template-columns:1fr;gap:0 0}
  .kv .k{margin-top:5px}
  .card{padding:9px 10px}
  button{padding:5px 9px}
}
/* 流水线阶段徽标（"当前任务"那一行）：状态用颜色区分，行高与 .badge 一致 → 不动布局预算 */
.st{padding:1px 4px;border-radius:4px;border:1px solid var(--line-2);margin:0 1px;font-size:11.5px;white-space:nowrap}
.st-pass{color:var(--ok);border-color:#14532d}
.st-running{color:var(--warn);border-color:#78350f}
.st-fail,.st-stopped,.st-blocked{color:var(--err);border-color:#7f1d1d}
.st-skipped,.st-pending{color:var(--muted)}
.st-sep{color:var(--line-2);margin:0 1px}
</style>
<h3>WSL 编译/测试代理 <span id="state" class="muted">…</span></h3>
<div class="card" id="meta"></div>
<div class="toolbar">
<button data-act="sync">同步源码</button>
<button data-act="check">cargo check</button>
<button data-act="test">cargo test</button>
<span class="sep"></span>
<button data-act="build" data-arch="amd64">build amd64</button>
<button data-act="build" data-arch="arm64">build arm64</button>
<button data-act="build" data-arch="armv7">build armv7</button>
<button data-act="build" data-arch="mipsel">build mipsel</button>
<span class="sep"></span>
<button data-act="clean">清理</button>
<button data-act="stop">停止</button>
<button data-act="pull">拉回产物</button>
<span class="sep"></span>
<button id="retry" type="button">重试上一次</button>
<button id="clr" type="button">清屏</button>
</div>
<div class="scroller">
<div class="card" id="accCard"><b>实体机验收</b> <span class="muted" id="accMeta">（读取中…）</span>
<div id="accPick" class="accrow accpick"></div>
<div id="accBody" class="accbody"></div></div>
<div class="card"><b>产物（远端 dist/ ∪ 本地）</b> <span class="muted" id="artHint"></span>
<div class="scroll h5"><table id="arts">
<colgroup><col><col style="width:76px"><col style="width:76px"><col style="width:148px"><col style="width:76px"><col style="width:64px"><col style="width:210px"></colgroup>
<thead><tr><th>文件</th><th>大小</th><th>验收</th><th>时间</th><th>commit</th><th>本地</th><th>操作</th></tr></thead><tbody></tbody></table></div></div>
<div class="card"><b>当前任务</b> <span class="muted" id="curMeta">（空闲）</span>
<div id="curErrs" class="errs three"><div class="err muted">（无运行中的任务）</div></div></div>
<div class="card"><b>最近任务</b> <span class="muted">显示 3 行 · 滚轮查看其余记录</span>
<div class="scroll h3"><table id="hist">
<colgroup><col style="width:38px"><col style="width:236px"><col style="width:78px"><col style="width:58px"><col style="width:74px"><col style="width:46px"><col style="width:86px"><col></colgroup>
<thead><tr><th>#</th><th>动作</th><th>commit</th><th>耗时</th><th>结果</th><th>错误</th><th>分类</th><th>首个错误</th></tr></thead><tbody></tbody></table></div></div>
<div class="card"><b>按 commit 回查</b> <span class="muted">显示 3 行 · 点一行看它的错误与产物（同时把它设为验收对象）· 推送列＝是否已在远端跟踪引用上</span><label class="pfilter"><input type="checkbox" id="cmtOnlyUnpushed"> 只看未推送</label>
<div class="scroll h3"><table id="cmts">
<colgroup><col style="width:78px"><col style="width:134px"><col style="width:84px"><col style="width:72px"><col style="width:44px"><col style="width:44px"><col style="width:110px"><col></colgroup>
<thead><tr><th>commit</th><th>状态</th><th>类型</th><th>分类</th><th>错误</th><th>产物</th><th>推送</th><th>最近时间 / 标题</th></tr></thead><tbody></tbody></table></div>
<div class="muted" id="cmtMeta">（暂无归档）</div>
<div id="cmtArts" class="errs flow"></div>
<div id="cmtErrs" class="errs ten flow"></div></div>
<div class="card"><b>错误汇总（最近 10 条）</b> <span class="muted">固定 3 行 · 滚轮查看其余</span>
<div class="muted" id="errsMeta">（无）</div>
<div id="errs" class="errs three"></div></div>
<div id="log"></div>
</div>
<script>
const token = new URLSearchParams(location.search).get('token') || '';
const $ = (id) => document.getElementById(id);
const log = $('log');
const esc = (s) => String(s == null ? '' : s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
// 改动类型标签 —— 浏览器侧必须**自己定义一份**：后端（Node 模块作用域）那套常量这里看不见，
// 直接把后端名字拿过来用会 ReferenceError（面板整块渲染不出来）。
const KIND_TEXT = { docs: '纯文档', tools: '工具改动', mixed: '文档+代码', code: '纯代码', unknown: '未知' };
// 产物名里的 sha：**页面侧必须自己一份**，后端那个 SHA_IN_NAME_RE 的作用域到不了浏览器
// （跟 KIND_LABEL 同一类坑：语法检查看不出 ReferenceError，面板会整块渲染不出来）。
const SHA_IN_NAME = /-([0-9a-f]{7,40})-openwrt-/i;
const sha7 = (s) => String(s || '').trim().slice(0, 7); // 后端 shaKey 的页面侧等价物（同名常量到不了这里）
// 产物名 → 短 sha。产物行用它关联 commit 与验收（**不是**当前 HEAD：见用户报过的错标 bug），
// 点选验收对象也用它（"产物名里的 sha 说了算"）。
const artShaOf = (n) => sha7((SHA_IN_NAME.exec(String(n || '')) || [])[1]);
const fmt = (b) => b > 1048576 ? (b/1048576).toFixed(2)+' MiB' : (b/1024).toFixed(1)+' KiB';
const fmtLimit = (ms) => (ms ? (ms / 1000) + 's' : '关');
let lastJob = null, lastArtifacts = [], lastHistory = [], curCommit = '', live = null;
// 页面可能被直接访问（/），也可能经宿主反代挂在某个前缀下（/wsl-agent/proxy/）。
// 一律相对「当前页面所在目录」拼，否则反代下会打到宿主根路径，表现为「只有空框架」。
const BASE = location.pathname.replace(/[^/]*$/, '');
// 经宿主反代时必须把 ws 一路带上：反代靠它决定代理哪个工作区，丢了就一律 404。
const WS = new URLSearchParams(location.search).get('ws') || '';
const WSP = () => (WS ? 'ws=' + encodeURIComponent(WS) + '&' : '');
const rel = (p) => (String(p).charAt(0) === '/' ? String(p).slice(1) : String(p)); // 不用正则：模板字面量会吃掉反斜杠
const api = (path, opts) => fetch(BASE + rel(path) + (path.includes('?') ? '&' : '?') + WSP() + 'token=' + encodeURIComponent(token), opts);

// 错误行清洗：去掉 ANSI 颜色转义（rustc 偶尔带）与首尾空白；行内单行省略 + 悬浮看全文，
// 长路径不再把卡片撑高。error[Exxxx] / panicked at 等关键片段加亮，便于扫读。
const cleanErr = (s) => String(s == null ? '' : s).replace(/\\u001b\\[[0-9;]*[A-Za-z]/g, '').trim();
function errList(lines, empty) {
  const rows = (lines || []).map(cleanErr).filter(Boolean);
  if (!rows.length) return empty ? '<div class="err muted">' + empty + '</div>' : '';
  return rows.map((t, i) => '<div class="err" title="' + esc(t) + '"><span class="no">' + (i + 1) + '</span>'
    + esc(t).replace(/error\\[E\\d+\\]|error:|panicked at|cannot find -l\\S*/g, '<b>$&</b>') + '</div>').join('');
}
/** 重绘错误区：原本贴底就跟随贴底（像日志），否则保持用户当前滚动位置。 */
function fillErrs(el, lines, empty) {
  const atBottom = el.scrollTop + el.clientHeight >= el.scrollHeight - 4;
  el.innerHTML = errList(lines, empty);
  if (atBottom) el.scrollTop = el.scrollHeight;
}

/** 运行中任务的本地秒表：服务端只在事件里给基准秒数，之后由本地推算（不额外轮询）。
 *  并行扇出时会有好几行"运行中"，每行自带基准（data-sec/data-at），各算各的。 */
const elapsed = () => (live ? live.seconds + Math.round((Date.now() - live.baseAt) / 1000) : 0);
function tick() {
  if (!live) return;
  const s = elapsed();
  $('state').innerHTML = '<span class="spin"></span>运行中 #' + live.id + ' ' + esc(live.action) + ' · ' + s + 's';
  const a = $('curSecs'); if (a) a.textContent = s + 's';
  document.querySelectorAll('.liveDur').forEach((e) => {
    e.textContent = (Number(e.dataset.sec || 0) + Math.round((Date.now() - Number(e.dataset.at || 0)) / 1000)) + 's';
  });
}
setInterval(tick, 1000);

/** 运行中的动作对应哪个按钮（auto(sha) build mipsel 也要认到 build mipsel 那颗）。 */
function btnFor(action) {
  const arch = (/build\\s+(\\S+)/.exec(action) || [])[1];
  const act = arch ? 'build' : String(action).trim();
  return [...document.querySelectorAll('button[data-act]')]
    .find((b) => b.dataset.act === act && (!arch || b.dataset.arch === arch)) || null;
}
/** 运行中：命中按钮转缓冲圈（并行时可能同时命中好几颗），其余按钮禁用。 */
function setBusy(list) {
  const arr = Array.isArray(list) ? list : (list ? [list] : []);
  const wants = arr.map((r) => btnFor(r.action)).filter(Boolean);
  document.querySelectorAll('button[data-act]').forEach((b) => {
    b.classList.toggle('busy', wants.indexOf(b) >= 0);
    b.disabled = !!arr.length && b.dataset.act !== 'stop';
  });
  const stop = document.querySelector('button[data-act="stop"]');
  if (stop) stop.disabled = !arr.length;
}

/** 流水线阶段徽标：把"门禁跑到哪一步了"画在同一行里（行高不变，不动布局预算）。
 *  状态用符号 + 颜色区分：✔ 通过 / ⟳ 运行中 / ✖ 失败 / ⊘ 跳过 / · 未开始。 */
const STAGE_MARK = { pass: '✔', running: '⟳', fail: '✖', stopped: '✖', blocked: '✖', skipped: '⊘', pending: '·' };
function stageChips(run) {
  if (!run || !run.stages || !run.stages.length) return '';
  return run.stages.map((s) => {
    const st = STAGE_MARK[s.state] ? s.state : 'pending';
    const mark = STAGE_MARK[st];
    const title = s.state + (s.exitCode == null ? '' : ' exit=' + s.exitCode)
      + (s.durationMs ? ' · ' + (s.durationMs / 1000).toFixed(1) + 's' : '') + (s.error ? ' · ' + cleanErr(s.error) : '');
    return '<span class="st st-' + esc(st) + '" title="' + esc(title) + '">' + esc(s.name) + mark + '</span>';
  }).join('<span class="st-sep">→</span>');
}

/** 顶部状态 + "当前任务错误"卡 + 按钮缓冲态，三处同源，避免各画各的。 */
function applyRunning(r, run) {
  const el = $('curErrs');
  if (!r) {
    live = null;
    $('state').className = 'ok';
    $('state').textContent = '空闲';
    $('curMeta').innerHTML = '<span class="muted">（空闲）</span>';
    fillErrs(el, [], '（无运行中的任务）');
    setBusy(null);
    return;
  }
  live = { ...r, baseAt: Date.now(), errors: r.errors || [] };
  const n = r.errorCount == null ? live.errors.length : r.errorCount;
  const np = r.parallel ? ' <span class="badge b-running">并行 ' + r.parallel + '</span>' : '';
  $('curMeta').innerHTML = '#' + r.id + ' ' + (run ? stageChips(run) : esc(r.action)) + np + ' · ' + cmtLink(r.commit)
    + ' · 错误 ' + n + ' 条'
    + (r.errorKind && r.errorKind !== 'none' ? ' · <span class="badge b-' + esc(r.errorKind) + '">' + esc(r.errorKind) + '</span>' : '')
    + ' · 已运行 <span id="curSecs">' + live.seconds + 's</span>';
  fillErrs(el, live.errors, '（运行中，暂无错误）');
  setBusy(r.parallel ? liveList : r);
  tick();
}

/** 一份 status / current 事件 → 顶部状态 + 当前任务卡 + 任务表，全部同源。 */
function applyLive(o) {
  const live0 = Array.isArray(o.runningList) ? o.runningList : (o.running ? [o.running] : []);
  liveList = live0;
  applyRunning(o.running || live0[0] || null, o.run || null);
  renderHistory(live0, lastHistory);
}
let liveList = [];

function histRow(j, isLive) {
  const err = cleanErr(j.firstError || (j.errors || [])[0] || '');
  const n = isLive ? (j.errorCount == null ? (j.errors || []).length : j.errorCount) : (j.errors || []).length;
  const kind = j.errorKind || 'none';
  const dur = isLive
    ? '<span class="liveDur" data-sec="' + (j.seconds || 0) + '" data-at="' + Date.now() + '">' + (j.seconds || 0) + 's</span>'
    : (j.durationMs / 1000).toFixed(1) + 's';
  const res = isLive ? '<span class="spin"></span><span class="w">运行中</span>'
    : '<span class="badge ' + (j.exitCode === 0 ? 'pass' : 'fail') + '">' + (j.exitCode === 0 ? 'PASS' : 'FAIL') + '</span>';
  const tr = document.createElement('tr');
  tr.innerHTML = '<td>' + j.id + '</td><td>' + esc(j.action) + '</td><td>' + cmtLink(j.commit) + '</td><td>' + dur + '</td>'
    + '<td>' + res + '</td>'
    + '<td class="' + (n ? 'e' : 'muted') + '">' + n + '</td>'
    + '<td><span class="badge b-' + esc(kind) + '">' + esc(kind) + '</span></td>'
    + '<td class="' + (err ? 'e' : 'muted') + '" title="' + esc(err) + '">' + esc(err) + '</td>';
  return tr;
}

/** 运行中的任务作为最上面的若干行实时插入（history 里只有已完成的任务）。
 *  并行扇出时**每一个**在跑的阶段都要有自己的行 —— 否则同时跑的两个 build 只有一个看得见。 */
function renderHistory(running, list) {
  const tb = $('hist').querySelector('tbody'); tb.innerHTML = '';
  (Array.isArray(running) ? running : (running ? [running] : [])).forEach((j) => tb.appendChild(histRow(j, true)));
  (list || []).slice().reverse().forEach((j) => tb.appendChild(histRow(j, false)));
}

// --- 按 commit 回查 --------------------------------------------------------
let lastCommits = [], pinnedSha = '', detailSha = '', detailSig = '';
let accSel = '';       // 验收卡片当前选中的提交（'' = 自动取最近一条有验收记录的）；产物行/commit 行点选都改它
let lastStatus = null; // 验收卡片的提交动作要用整份 status（拿清单/部署提示/产物快照）
let lastPullDir = '.'; // 产物默认落在本地拉回目录（面板标题显示 + 「打开目录」用）
let lastKeep = 0;      // 远端 dist/ 保留几个（面板提示用）
let ghWeb = '';        // GitHub 网页地址（所有 commit 字段靠它拼链接）
/** 提交 sha → GitHub 链接。优先用归档里记的**全 sha / 权威 html_url**（私有库里缩写子路径会 404），
 *  拿不到就退回 web + /commit/ + sha。页面上**每个** commit 字段都走这里，保证可点且一致。 */
function cmtLink(sha, label) {
  const s = String(sha || '').trim();
  if (!s) return '';
  const rec = (lastStatus && (lastStatus.commits || []).find((c) => c.sha === sha7(s))) || null;
  const href = (rec && rec.url) || (ghWeb ? ghWeb + '/commit/' + ((rec && rec.fullSha) || s) : '');
  if (!href) return esc(s);
  return '<a href="' + esc(href) + '" target="_blank" rel="noreferrer" title="在 GitHub 上打开该提交">' + esc(label || s) + '</a>';
}
function cmtRow(c) {
  const tr = document.createElement('tr');
  if (c.sha === pinnedSha) tr.className = 'pinned';
  tr.title = '点击回查该 commit 的错误与产物';
  const st = c.status === 'pass' ? '<span class="badge pass">PASS</span>'
    : c.status === 'fail' ? '<span class="badge fail">FAIL</span>'
    : c.status === 'stopped' ? '<span class="badge b-stopped">已停止</span>'
    : c.status === 'skipped' ? '<span class="badge b-docs">免门禁</span>'
    // 「未跑」太含糊：产物是按文件名里的 sha 挂上来的，门禁可能压根没在这个 sha 上跑过，
    // 并排显示就会被读成「先 build 没门禁」。这里把两种来路分开说清楚。
    : '<span class="badge b-timeout">' + (c.status === 'running' ? '运行中' : (c.pushed ? '已推送·未门禁' : '未门禁')) + '</span>';
  // 改动类型单独一列：纯文档免门禁、纯代码/文档+代码都要门禁 —— 光看错误分类看不出这件事。
  const kk = c.kind || 'unknown';
  const kTag = '<span class="badge b-' + esc(kk) + '" title="改动 ' + (c.changedFiles || 0) + ' 个文件（其中 ' + (c.docsCount || 0) + ' 个文档）'
    + (kk === 'docs' ? '：纯文档无需门禁 / test / 出包' : kk === 'tools' ? '：工具改动，跑门禁但免实体机验收' : '')
    + '">' + esc(KIND_TEXT[kk] || KIND_TEXT.unknown) + '</span>';
  // 验收状态与门禁状态并排：光看 PASS/FAIL 看不出"能不能推"。
  const accS = (c.acceptance && c.acceptance.state) || 'none';
  // 门禁没过的提交**不是验收对象**（用户口径 2026-09-13）：显示「不需验收」而不是「待验收」——
  // 否则会看到"FAIL + 待验收"这种自相矛盾的组合，还让人以为自己得去验一个已经作废的提交。
  const accTag = c.acceptanceDeadEnd
    ? ' <span class="badge b-acc-none" title="' + esc(c.acceptanceNote || '门禁未通过：由新提交修正后重推，不需要验收') + '">不需验收</span>'
    : (accS === 'none' ? '' : ' <span class="badge b-acc-' + esc(accS) + '">'
      + (accS === 'pending' ? '待验收' : accS === 'passed' ? '已验收' : '验收未过') + '</span>');
  const shaCell = c.url
    ? '<a href="' + esc(c.url) + '" target="_blank" rel="noreferrer" title="在 GitHub 上打开该提交">' + esc(c.sha) + '</a>'
    : esc(c.sha);
  // 推送列：是否已在远端 + **GitHub 上的全部自动化链接**。
  // 有 API 结果就逐个列出真实的 workflow run（CI / 发版打包…）并带结论；没有则退回通用页
  // （commit 的 checks 页 = 该提交的运行列表、Actions 总览），不显示造假链接。
  const RUN_BADGE = { success: ['b-acc-pass', '通过'], failure: ['b-acc-fail', '失败'], cancelled: ['b-stopped', '取消'], skipped: ['b-stopped', '跳过'], in_progress: ['b-acc-pending', '运行中'], queued: ['b-acc-pending', '排队'], requested: ['b-acc-pending', '已请求'] };
  const linkCell = [];
  (c.runs || []).forEach((r2) => {
    if (!r2.url) return;
    const b = RUN_BADGE[r2.conclusion || r2.status] || ['b-other', r2.conclusion || r2.status || '—'];
    linkCell.push('<a href="' + esc(r2.url) + '" target="_blank" rel="noreferrer" title="' + esc(r2.name + ' · ' + (r2.event || '') + ' · ' + (r2.conclusion || r2.status || '')) + '">'
      + esc(String(r2.name).slice(0, 12)) + '</a><span class="badge ' + b[0] + '" style="margin-left:2px">' + esc(b[1]) + '</span>');
  });
  if (!(c.runs || []).length) {
    if (c.checksUrl) linkCell.push('<a href="' + esc(c.checksUrl) + '" target="_blank" rel="noreferrer" title="GitHub 上该提交的运行列表（还没有任何 run 时为通用页）">checks</a>');
    if (c.actionsUrl) linkCell.push('<a href="' + esc(c.actionsUrl) + '" target="_blank" rel="noreferrer" title="GitHub Actions 总览">Actions</a>');
  }
  if (c.releaseUrl) linkCell.push('<a href="' + esc(c.releaseUrl) + '" target="_blank" rel="noreferrer" title="发版产物（tag ' + esc(c.tag || '') + '）">Release</a>');
  // 手动推送（用户口径 2026-09-13）：回查表里每行一颗「推送」。
  // ★ **只有 HEAD 可推** —— push 出去的永远是"当前 HEAD → 远端跟踪引用"，
  //   对历史提交按钮不可能"推那一个"（要推历史就得强推/新建分支，那是另一回事，默认不做）。
  //   其余情况按钮置灰，并把原因写在 title 里（不让人猜）。
  const running = ((typeof liveList !== 'undefined' && liveList) || []).length > 0;
  const isHead = !!curCommit && c.sha === sha7(curCommit);
  const canPush = isHead && !running && !!(c.push && c.push.ok);
  const whyPush = canPush ? ((c.push && c.push.reason) || '可以推送')
    : !isHead ? '只有 HEAD 能推：这是历史提交（推历史需要强推/分支，面板不做）'
    : running ? '有任务在跑：等它结束再推'
    : (c.push && c.push.reason) || '推送前置未满足';
  const pushCell = '<button class="prow" data-push="' + esc(c.sha) + '"' + (canPush ? '' : ' disabled')
    + ' title="' + esc(whyPush) + '">推送</button>';
  tr.innerHTML = '<td>' + shaCell + '</td><td>' + st + accTag + '</td><td>' + kTag + '</td>'
    + '<td><span class="badge b-' + esc(c.errorKind || 'other') + '">' + esc(c.errorKind || 'none') + '</span></td>'
    + '<td class="' + (c.errorCount ? 'e' : 'muted') + '">' + c.errorCount + '</td>'
    + '<td class="' + (c.artifactCount ? 'ok' : 'muted') + '">' + c.artifactCount + '</td>'
    + '<td title="' + (c.pushed ? '已在本仓库远端 ' + esc(c.pushedRef || '?') + ' 上' : '不在 ' + esc(c.pushedRef || '?') + ' 上') + '">'
    + (c.pushed ? '<span class="ok">已推送</span>' : '<span class="muted">未推送</span>')
    + (linkCell.length ? ' ' + linkCell.join(' ') : '') + pushCell + '</td>'
    + '<td class="muted" title="' + esc(c.subject || '') + '">' + esc(c.lastAt || '') + (c.subject ? ' · ' + esc(c.subject) : '') + '</td>';
  // 点行 = 回查该 commit **并且**把它设为验收对象（用户口径：产物行/commit 行都能点选）。
  // 推送按钮自己处理点击（stopPropagation 在委托里），不能让"点推送"顺带改选中项。
  tr.onclick = (e) => {
    if (e && e.target && e.target.closest && e.target.closest('button[data-push]')) return;
    pinnedSha = c.sha;
    accSel = c.sha;
    renderCommits(lastCommits);
    renderAcceptance(lastStatus);
  };
  return tr;
}

/** 归档列表。默认钉住最新一个；用户手动点选后不再被刷新抢走。
 *  「只看未推送」勾上后只画未推送的行（过滤**不影响**明细：选中的那条若被过滤掉，
 *  自动把选中项挪到第一条可见行，避免"表里没有、下面却在显示它"的错位）。 */
function renderCommits(list) {
  lastCommits = list || [];
  const only = !!($('cmtOnlyUnpushed') || {}).checked;
  const shown = only ? lastCommits.filter((c) => !c.pushed) : lastCommits;
  const tb = $('cmts').querySelector('tbody'); tb.innerHTML = '';
  if (!lastCommits.length) {
    $('cmtMeta').innerHTML = '<span class="muted">（暂无归档：跑一次任务、或条带 commit 的产物出现后就有了）</span>';
    $('cmtArts').innerHTML = ''; $('cmtErrs').innerHTML = '';
    return;
  }
  if (!shown.length) {
    $('cmtMeta').innerHTML = '<span class="muted">（按「只看未推送」过滤后没有可显示的提交）</span>';
    $('cmtArts').innerHTML = ''; $('cmtErrs').innerHTML = '';
    return;
  }
  if (!shown.some((c) => c.sha === pinnedSha)) pinnedSha = shown[0].sha;
  shown.forEach((c) => tb.appendChild(cmtRow(c)));

  const c = shown.find((x) => x.sha === pinnedSha);
  if (!c) return;
  $('cmtMeta').innerHTML = '已选 <b>' + esc(c.sha) + '</b> · ' + esc(c.lastAt || '')
    + (c.url ? ' · <a href="' + esc(c.url) + '" target="_blank" rel="noreferrer">GitHub 提交</a>' : '')
    + ((c.runs || []).length
      ? ' · ' + c.runs.map((r2) => '<a href="' + esc(r2.url) + '" target="_blank" rel="noreferrer">' + esc(r2.name) + '</a>（'
        + esc(r2.conclusion || r2.status || '—') + '）'
        + (r2.id ? ' <a href="#" class="ghlog" data-ghlog="' + esc(r2.id) + '" title="由本地 WSL 侧拉取这次 run 的日志（失败时给关键行+尾部）">日志</a>' : '')).join(' · ')
      : (c.checksUrl ? ' · <a href="' + esc(c.checksUrl) + '" target="_blank" rel="noreferrer">运行列表</a> <span class="muted">（该提交暂无 run）</span>' : ''))
    + (c.releaseUrl ? ' · <a href="' + esc(c.releaseUrl) + '" target="_blank" rel="noreferrer">Release ' + esc(c.tag || '') + '</a>' : '')
    + ' · ' + esc(KIND_TEXT[c.kind] || KIND_TEXT.unknown)
    + (c.changedFiles ? '（' + c.changedFiles + ' 文件' + (c.docsCount ? '，其中文档 ' + c.docsCount : '') + '）' : '')
    + (c.kind === 'docs' ? ' <span class="muted">→ 无需门禁 / test / 出包</span>' : '')
    + ' · 任务 ' + ((c.jobIds || []).map((i) => '#' + i).join(', ') || '—')
    + ' · 产物 ' + c.artifactCount + ' 个'
    + (c.durationMs ? ' · 耗时 ' + (c.durationMs / 1000).toFixed(1) + 's' : '');
  // 产物明细：**远端 ∪ 本地**（用户口径：只要有没验收的就必须看得见，远端那份被轮转掉也一样）。
  // 每行给两个动作：「验收…」把该 commit 设为验收对象（点选入口之一）；「删除」按**删除许可**置灰
  // ——只有已通过实体机验收的产物才可删（判定在后端，这里只显示它给的原因）。
  $('cmtArts').innerHTML = (c.artifacts || []).length
    ? c.artifacts.map((a) => {
      const L = (lastArtifacts || []).find((x) => x.name === a.name) || null;
      const link = (!L || L.remote)
        ? '<a href="' + BASE + 'artifact?name=' + encodeURIComponent(a.name) + '&' + WSP()
          + '&token=' + encodeURIComponent(token) + '">' + esc(a.name) + '</a>'
        : esc(a.name);
      const dl = L && L.del ? L.del : { ok: false, reason: '删除许可未知（刷新一下产物列表）' };
      return '<div class="err">' + link + ' <span class="muted">' + fmt(a.size) + '</span>'
        + (L && L.localOnly ? ' <span class="loc only" title="远端那份已被保留策略清理，本地还留着">仅本地</span>' : '')
        + ' <button class="accbtn" data-accpick="' + esc(c.sha) + '" style="padding:1px 8px">验收…</button>'
        + ' <button class="accbtn no' + (dl.ok ? '' : ' del-no') + '" data-art="del" data-name="' + esc(a.name) + '"'
        + ' style="padding:1px 8px"' + (dl.ok ? '' : ' disabled') + ' title="' + esc(dl.reason) + '">删除</button>'
        + '</div>';
    }).join('')
    : '<div class="err muted">（该 commit 没有产物）</div>';
  // 只在"与上次取明细时不同"才重新拉，避免每个 status 广播都打一次
  const sig = [c.status, c.errorCount, c.artifactCount, (c.jobIds || []).join(',')].join('|');
  if (c.sha !== detailSha || sig !== detailSig) { detailSha = c.sha; detailSig = sig; loadCommit(c.sha); }
}

async function loadCommit(sha) {
  try {
    const r = await api('/commit?sha=' + encodeURIComponent(sha));
    const j = await r.json().catch(() => null);
    if (!j || !j.commit) { $('cmtErrs').innerHTML = '<div class="err muted">（取不到该 commit 的明细）</div>'; return; }
    $('cmtErrs').innerHTML = errList(j.commit.errors, '（该 commit 没有错误记录）');
  } catch (e) {
    $('cmtErrs').innerHTML = '<div class="err muted">明细读取失败：' + esc(String(e)) + '</div>';
  }
}

function renderStatus(s) {
  curCommit = s.commit.sha;
  lastHistory = s.history || [];
  lastStatus = s;
  lastPullDir = s.pullDir || lastPullDir;
  lastKeep = s.keepArtifacts || 0;
  ghWeb = s.webUrl || ghWeb;
  // 顶部状态卡改成"标签/值"两列网格：路径这类长值自动折行，扫读时不再是一行挤到底。
  const kv = (k, v) => '<span class="k">' + k + '</span><span class="v">' + v + '</span>';
  $('meta').innerHTML = '<div class="kv">'
    + kv('仓库', '<b>' + esc(s.repo) + '</b>')
    + kv('分支 / 提交', '<b>' + esc(s.commit.branch) + '</b> · ' + cmtLink(s.commit.sha) + ' · ' + esc(accKindText(s.commit.kind)))
    + kv('提交标题', '<span class="muted">' + esc(s.commit.subject) + '</span>')
    + kv('WSL 构建副本', '<b>' + esc(s.wslRepo) + '</b>（' + esc(s.distro) + '）')
    + kv('产物本地目录', '<b>' + esc(s.pullDir) + '</b>')
    + kv('服务地址', '<b>' + esc(s.url || '-') + '</b> · 端口 <b>' + (s.port || '-') + '</b>'
      + (s.workspace ? ' · 工作区 <span class="muted">' + esc(s.workspace) + '</span>' : ''))
    + kv('日志 / 状态 / 锁', '<span class="muted">' + esc(s.logFile) + '</span>'
      + '<br><span class="muted">' + esc(s.stateFile || '-') + '</span>'
      + '<br><span class="muted">' + esc(s.lockFile || '-') + '</span>')
    + kv('超时上限', '单任务 <b>' + fmtLimit(s.limits && s.limits.jobTimeoutMs) + '</b> · 空闲无输出 <b>' + fmtLimit(s.limits && s.limits.idleTimeoutMs) + '</b>'
      + ' · 下载无进展 <b>' + fmtLimit(s.limits && s.limits.streamTimeoutMs) + '</b>'
      + ' · 历史 ' + ((s.limits && s.limits.historyMax) || '-') + ' 条 · 日志 ' + (s.limits && s.limits.logMaxBytes ? fmt(s.limits.logMaxBytes) : '不轮转'))
    + kv('自动门禁', '<span class="pill ' + (s.watch && s.watch.on ? 'on' : 'off') + '">' + (s.watch && s.watch.on ? '开' : '关') + '</span>'
      + (s.watch && s.watch.on ? ' 触发＝<b>' + esc(s.watch.ref || '-') + '</b>' + (s.watch.mode === 'commit' ? '（本地 commit）' : s.watch.mode === 'push' ? '（push 后）' : '（仅手动）') : '')
      + (s.watch && s.watch.arch ? ' · 出包 <b>' + esc(s.watch.arch) + '</b>' : ' · 不出包')
      + (s.watch && s.watch.lastAutoSha ? ' · 上次自动 <b>' + esc(s.watch.lastAutoSha) + '</b> @ ' + esc(s.watch.lastAutoAt) : ''))
    // 门禁链必须写全（含 test 与出包），并说明按改动类型分级 —— 否则界面说的和跑的对不上。
    // 并行的 build 用 ∥ 标出来（同一个组会同时跑），串行的用 →。
    + kv('门禁链（进产物）', '<b>' + esc((s.gate && (s.gate.productChain || ((s.gate.productSteps || []).join(' → ')))) || '') + '</b>')
    + kv('门禁链（工具改动）', '<b>' + esc((s.gate && (s.gate.toolsChain || ((s.gate.toolsSteps || []).join(' → ')))) || '') + '</b>'
      + ' <span class="muted">· 纯文档跳过门禁；test 策略 <b>' + esc((s.gate && s.gate.test) || 'product') + '</b>'
      + '（always 一律跑 / product 只有进产物才跑 / never 不跑）· 并行上限 ' + esc((s.gate && s.gate.maxParallel) || 2) + '</span>')
    + '</div>';
  applyLive(s);
  renderCommits(s.commits);
  renderAcceptance(s);
  lastJob = s.lastJob;
  // ★「错误汇总」原来是"只画最后一个任务的错误" —— 那个任务没报错（或被清空）时整卡就是空的，
  // 用户看到的就是"只显示一条 / 什么都没有"。改成**跨近期任务取最新 10 条**，每条前面带任务号，
  // 于是"最近到底在报什么"一眼可见，而不是取决于最后那一次碰巧报了几条。
  const recent = recentErrors(10);
  const fromJobs = [];
  for (const line of recent) {
    const id = String(line).split(' ')[0];
    if (id && fromJobs.indexOf(id) < 0) fromJobs.push(id);
  }
  $('errsMeta').innerHTML = lastJob
    ? (lastJob.errors.length
      ? '最近 <b>' + recent.length + '</b> 条（来自 ' + esc(fromJobs.join(' ')) + '）· 最后一条 '
        + '<span class="badge b-' + esc(lastJob.errorKind || 'other') + '">' + esc(lastJob.errorKind || 'none') + '</span>'
      : '<span class="ok">最后一个任务（#' + lastJob.id + ' ' + esc(lastJob.action) + '）无错误</span>'
        + (recent.length ? ' · 下面是最近的 ' + recent.length + ' 条历史错误' : ''))
    : '<span class="muted">（无）</span>';
  $('errs').innerHTML = recent.length ? errList(recent) : '';
}

/** 最近 N 条错误：当前任务的错误 + 历史任务（新→旧）的错误，每条前面带任务号。
 *  只取"最后一个任务"会让这张卡时有时无（那次没报错就空了）——用户报的正是这个。 */
function recentErrors(n) {
  const out = [];
  const take = (jobs) => {
    for (const j of jobs) {
      if (!j || !j.errors || !j.errors.length) continue;
      for (const e of j.errors) {
        if (out.length >= n) return;
        out.push('#' + j.id + ' ' + e);
      }
    }
  };
  take(lastStatus && lastStatus.running ? [lastStatus.running] : []);
  take((lastHistory || []).slice().reverse());
  return out;
}

function renderArtifacts(list, commit, hint) {
  lastArtifacts = list || [];
  const pulledN = lastArtifacts.filter((a) => a.pulled).length;
  const onlyLocalN = lastArtifacts.filter((a) => a.localOnly).length;
  $('artHint').innerHTML = esc(hint || (lastArtifacts.length + ' 个'))
    + ' · 本地 ' + pulledN + '/' + lastArtifacts.length
    + (onlyLocalN ? ' · <span class="loc only">仅本地 ' + onlyLocalN + '</span>' : '')
    + (lastKeep ? ' · 远端保留最近 ' + lastKeep + ' 个' : '')
    + ' · <span class="muted" title="' + esc(lastPullDir) + '">' + esc(lastPullDir) + '</span>'
    + ' <button class="accbtn" id="openPullDir" style="padding:1px 8px">打开目录</button>'
    + ' <button class="accbtn no" id="pruneArts" style="padding:1px 8px">清理产物…</button>';
  const tb = $('arts').querySelector('tbody'); tb.innerHTML = '';
  lastArtifacts.forEach((a) => {
    const tr = document.createElement('tr');
    // 产物 ↔ 验收的关联：从名字里的 sha 找到那条 commit 归档，显示它的门禁/验收状态。
    // "还没通过实体机验证的产物"因此在列表里一眼可见，而不是只在验收卡片里。
    // ★ 点选也用**这个名字里的 sha**（用户口径 2026-09-13）：产物行点了就把它对应的提交
    //   设为验收对象 —— 比"当前 HEAD"准（一个提交可能有多个包，也可能在看历史包）。
    const sha = artShaOf(a.name);
    const rec = (lastStatus && (lastStatus.commits || []).find((c) => c.sha === sha)) || null;
    const accS = (rec && rec.acceptanceState) || 'none';
    // 免验收的提交（纯文档 / 工具改动）不参与验收：产物名里可能带着它们的 sha（构建时 HEAD 就是这个提交），
    // 但"待验收/已验收"对它们没有意义 —— 列表里明确标「免验收」，别让人对着灰按钮猜。
    const exempt = !!(rec && (rec.kind === 'docs' || rec.kind === 'tools'));
    const accCell = !rec ? '<span class="muted">—</span>'
      : exempt
        ? '<span class="badge b-' + esc(rec.kind) + '" title="' + esc(accKindText(rec.kind) + '：免实体机验收（不进产物/与上版等同），产物不参与验收）') + '">免验收</span>'
        : '<span class="badge b-acc-' + esc(accS === 'none' ? 'none' : accS) + '">'
          + esc(accS === 'pending' ? '待验收' : accS === 'passed' ? '已验收' : accS === 'failed' ? '验收未过' : '无验收') + '</span>';
    // 本地列：远端 ∪ 本地之后有三种真实状态（已拉回 / 本地那份大小对不上 / 只剩本地一份）
    let localCell;
    if (a.localOnly) localCell = '<span class="loc only" title="远端那份已被保留策略清理，本地还留着">仅本地</span>';
    else if (a.pulled) localCell = '<span class="ok" title="' + esc(a.localPath || '') + '">已拉回</span>';
    else if (a.local) localCell = '<span class="loc" title="' + esc(a.localPath || '') + '">本地不一致</span>';
    else localCell = '<span class="muted">未拉回</span>';
    // 删除许可：后端算（唯一真相源），这里只显示「能不能 + 为什么」
    const dl = a.del || { ok: false, reason: '删除许可未知（刷新一下产物列表）' };
    tr.innerHTML = '<td title="' + esc(a.name) + '">' + esc(a.name) + '</td><td>' + fmt(a.size) + '</td><td>' + accCell + '</td>'
      + '<td class="muted">' + esc(a.mtime) + '</td><td>' + (sha ? cmtLink(sha) : '') + '</td><td>' + localCell + '</td>'
      + '<td>'
      + '<button class="accbtn" data-art="open" data-name="' + esc(a.name) + '" style="padding:1px 8px"' + (a.local ? '' : ' disabled') + '>打开文件</button> '
      + '<button class="accbtn" data-art="pull" data-name="' + esc(a.name) + '" style="padding:1px 8px"' + (a.remote === false || a.pulled ? ' disabled' : '') + '>拉回</button> '
      + '<button class="accbtn no' + (dl.ok ? '' : ' del-no') + '" data-art="del" data-name="' + esc(a.name) + '" style="padding:1px 8px"'
      + (dl.ok ? '' : ' disabled') + ' title="' + esc(dl.reason) + '">删除…</button>'
      + '</td>';
    if (sha && sha === accSel) tr.className = 'sel';
    if (sha) tr.title = '点这一行 → 把它（' + sha + '）设为验收对象';
    tr.onclick = (e) => {
      const t = e && e.target;
      if (t && t.closest && t.closest('button[data-art]')) return; // 行内按钮自己处理
      if (!sha) return;
      accSel = sha;
      renderCommits(lastCommits);
      renderAcceptance(lastStatus);
    };
    tb.appendChild(tr);
  });
  // 行内按钮**不再逐次重挂 handler**：统一走 document 上的事件委托（见页面末尾的委托块），
  // 否则每次渲染都要重绑一遍（渲染很频繁），也容易漏挂新加的按钮。
  const od = $('openPullDir');
  if (od) od.onclick = () => act('open', {});
  const pa = $('pruneArts');
  if (pa) pa.onclick = () => askScope('清理全部产物', lastArtifacts.map((a) => a.name));
}

// --- 删除范围弹窗：本地 / 远端 / 两边 ---
// 只让用户选"全部/本地/远端"，**不提供"只删远端某个"的模糊语义** —— 名字列表由调用方给。
// ★ 删除许可（用户口径 2026-09-13）：**没通过实体机验收的产物一律不可删**，三个范围同理。
//   弹窗把它们**列出来并给原因**（"跳过 N 个"），而不是静默少删 —— 用户看到的是"为什么删不了"。
function askScope(title, names) {
  if (!names.length) return;
  const rows = names.map((n) => {
    const a = (lastArtifacts || []).find((x) => x.name === n) || null;
    return { name: n, lic: (a && a.del) || { ok: false, reason: '删除许可未知（刷新一下产物列表）' } };
  });
  const okNames = rows.filter((r) => r.lic.ok).map((r) => r.name);
  const hold = rows.filter((r) => !r.lic.ok);
  const old = $('modal'); if (old) old.remove();
  const box = document.createElement('div');
  box.id = 'modal';
  const holdHtml = hold.length
    ? '<div class="muted" style="margin:6px 0">跳过 ' + hold.length + ' 个（没通过实体机验收 → 删除不可操作）：</div>'
      + hold.slice(0, 8).map((r) => '<div class="err muted" title="' + esc(r.lic.reason) + '">⊘ ' + esc(r.name)
        + ' — ' + esc(r.lic.reason) + '</div>').join('')
      + (hold.length > 8 ? '<div class="err muted">…另有 ' + (hold.length - 8) + ' 个（原因同上）</div>' : '')
    : '';
  box.innerHTML = '<div class="mbody"><b>' + esc(title) + '</b>'
    + '<div class="muted" style="margin:6px 0">可删 ' + okNames.length + ' 个：'
    + esc(okNames.slice(0, 3).join('、') || '（无）') + (okNames.length > 3 ? ' 等' : '') + '</div>'
    + holdHtml
    + '<div class="accrow">'
    + '<button class="accbtn" data-scope="local"' + (okNames.length ? '' : ' disabled') + '>只删本地</button>'
    + '<button class="accbtn no" data-scope="remote"' + (okNames.length ? '' : ' disabled') + '>只删远端（WSL dist/）</button>'
    + '<button class="accbtn no" data-scope="both"' + (okNames.length ? '' : ' disabled') + '>两边都删</button>'
    + '<button class="accbtn" data-scope="">取消</button>'
    + '</div>'
    + '<div class="muted" style="margin-top:6px">远端「保留最近 N 个」是**磁盘策略**（不是这里的删除）：'
    + '它按数量清旧包，不受验收限制；本地产物始终留在列表里（标「仅本地」）。</div></div>';
  document.body.appendChild(box);
  box.querySelectorAll('button[data-scope]').forEach((b2) => b2.onclick = async () => {
    const scope = b2.getAttribute('data-scope');
    box.remove();
    if (!scope || !okNames.length) return;
    const j = await act('artifact-delete', { names: okNames, scope });
    if (j && j.ok) pushLog('已删除：本地 ' + (j.deleted || []).length + ' 个 · 远端 ' + (j.deletedRemote || []).length + ' 个'
      + (hold.length ? ' · 跳过 ' + hold.length + ' 个（未验收）' : ''));
  });
}
const pushLog = (m) => { log.insertAdjacentHTML('beforeend', '<span class="ok">' + esc(new Date().toLocaleTimeString('zh-CN', { hour12: false })) + ' ' + esc(m) + '</span>' + String.fromCharCode(10)); log.scrollTop = log.scrollHeight; };

/** 长文本弹窗：给 GitHub run 日志这类"要看全文"的东西用（遮罩层，不动页面布局）。 */
function showText(title, text, note) {
  const old = $('modal'); if (old) old.remove();
  const box = document.createElement('div');
  box.id = 'modal';
  box.innerHTML = '<div class="mbody wide"><b>' + esc(title) + '</b>'
    + (note ? '<div class="muted" style="margin:6px 0">' + esc(note) + '</div>' : '')
    + '<pre class="ghpre"></pre>'
    + '<div class="accrow"><button class="accbtn" data-close="1">关闭</button></div></div>';
  box.querySelector('pre').textContent = text || '(空)';
  document.body.appendChild(box);
  box.querySelector('button[data-close]').onclick = () => box.remove();
  box.onclick = (e) => { if (e.target === box) box.remove(); };
}

/** 「日志」按钮：由**本地 WSL 侧**去拉 GitHub 的 run 日志（agent 有 token；不依赖 gh/外部技能）。
 *  发版失败时人只要点这一下，就能看到失败步骤 + 关键错误行 + 尾部日志。 */
document.addEventListener('click', async (e) => {
  const a = e.target && e.target.closest ? e.target.closest('a.ghlog') : null;
  if (!a) return;
  e.preventDefault();
  const id = a.getAttribute('data-ghlog');
  const back = a.textContent;
  a.textContent = '拉取中…';
  try {
    const r = await fetch(BASE + 'gh-log?run=' + encodeURIComponent(id) + '&tail=60&' + WSP() + '&token=' + encodeURIComponent(token));
    const t = await r.text();
    showText('GitHub run ' + id, t, '由本地 WSL 侧拉取；原始日志已落盘 ' + (lastStatus && lastStatus.ghLogDir ? lastStatus.ghLogDir : '.tmp/gh-logs') + '/' + id);
  } catch (err) {
    showText('拉取 GitHub 日志失败', String(err && err.message ? err.message : err));
  }
  a.textContent = back;
});

const es = new EventSource(BASE + 'events?' + WSP() + 'token=' + encodeURIComponent(token));
es.onmessage = (e) => {
  const ev = JSON.parse(e.data);
  if (ev.type === 'log') {
    const cls = ev.level === 'error' ? 'e' : ev.level === 'warn' ? 'w' : ev.level === 'ok' ? 'ok' : '';
    log.insertAdjacentHTML('beforeend', '<span class="' + cls + '">' + esc(ev.ts) + ' ' + esc(ev.line) + '</span>\\n');
    log.scrollTop = log.scrollHeight;
  } else if (ev.type === 'status') renderStatus(ev);
  else if (ev.type === 'current') applyLive(ev);
  else if (ev.type === 'artifacts') renderArtifacts(ev.artifacts, ev.commit, ev.error);
};
function act(name, extra) {
  return api('/' + name, { method: 'POST', body: JSON.stringify(extra || {}) })
    .then((r) => r.json().catch(() => ({})))
    .then((j) => { if (!j.ok) alert(j.error || '失败'); return j; });
}

// --- 实体机验收 -------------------------------------------------------------
// 交互设计：出包成功 → 这里自动变成「待验收」（琥珀描边），人拿着这个包去实体机上试，
// 勾完清单、填设备/固件/备注，点「验收通过」——只有通过之后，推送才被允许
// （pre-push 钩子读的是同一个判定）。失败必须写原因，会挡住推送。
let accState = { sha: '', state: 'none' };
/** 上一次渲染验收卡的服务端签名（见 renderAcceptance：签名没变就不重建，避免清掉用户正在填的内容）。 */
let lastAccSig = '';
/** 页面侧要显示的推送命令：以 /status.pushCmd 为准（服务端拼好、带 -C "<仓库>"），
 *  拿不到时退回一个**明确指向本仓库**的等价写法 —— 绝不显示裸 "git push github main"
 *  （那会在别的仓库里执行，用户实测被这个坑到：SrcBox 只有 origin，于是报 "No such remote 'github'"）。 */
function pushCmdText() {
  return (lastStatus && lastStatus.pushCmd) || ('git -C "' + String((lastStatus && lastStatus.repo) || '.').replace(/\\\\/g, '/') + '" push github main');
}
const ACC_LABEL = { pending: '待验收', passed: '已验收', failed: '验收未通过', none: '无待验收' };
const accKindText = (k) => (KIND_TEXT[k] || KIND_TEXT.unknown);

function renderAcceptance(s) {
  const body = $('accBody'), meta = $('accMeta'), card = $('accCard'), pick = $('accPick');
  if (!s || !s.accept) { meta.textContent = '（读取中…）'; return; }
  const all = s.commits || [];
  // ★ 点选（用户口径 2026-09-13）：产物行 / commit 行 / 这里的胶囊都能指定"验收哪个提交"。
  //   产物行与胶囊都按**产物名里的 sha** 或归档 sha 选；没选就取最近一条有验收记录的。
  const withAcc = all.filter((c) => c.acceptance && c.acceptance.state !== 'none');
  const selRec = accSel ? (all.find((c) => c.sha === accSel) || null) : null;
  // ★ 选了但**归档里没有这个 sha**（历史包 / 归档被裁剪）：不许"悄悄换成别的提交"——
  //   那正是用户抱怨过的"界面说的和实际对象对不上"。这里明确报出来，并把可选项摆回去。
  const missing = !!accSel && !selRec;
  const cur = selRec || (missing ? null : withAcc[0]) || null;
  accState = cur ? { sha: cur.sha, state: (cur.acceptance && cur.acceptance.state) || 'none' } : { sha: accSel, state: 'none' };
  // ★ 服务端状态没变就别重建表单：状态每 10s 周期广播一次，无条件重建会把**正在填的**
  //   设备/固件/备注与所有勾选清空（每个周期重置一次，最坏情况反复填不完，审计 R17）。
  //   签名只看服务端事实（sha + 验收状态 + 勾选快照 + 推送/删远端结论），用户本地输入不在其中。
  const sig = [accState.sha, missing ? 'missing' : '', accState.state, JSON.stringify((cur && cur.acceptance && cur.acceptance.checks) || {}),
    JSON.stringify((cur && cur.acceptance && cur.acceptance.push) || null),
    JSON.stringify((cur && cur.acceptance && cur.acceptance.remoteDeleted) || null)].join('|');
  const unchanged = sig === lastAccSig && card.dataset.rendered === '1';
  if (unchanged) return;
  lastAccSig = sig;
  card.className = 'card ' + accState.state;
  card.dataset.rendered = '1';
  // 点选胶囊：所有"有验收记录"的提交 + 当前选中的那个（哪怕它的状态是 none，也要能看见自己在看什么）
  const chips = [];
  if (selRec && !withAcc.some((c) => c.sha === selRec.sha)) chips.push(selRec);
  chips.push(...withAcc);
  pick.innerHTML = chips.length
    ? '<span class="muted">验收对象：</span>' + chips.slice(0, 8).map((c) => {
      const st2 = (c.acceptance && c.acceptance.state) || 'none';
      return '<button class="accbtn' + (cur && c.sha === cur.sha ? ' cur' : '') + '" data-accpick="' + esc(c.sha) + '">'
        + esc(c.sha) + ' · ' + esc(ACC_LABEL[st2] || st2) + '</button>';
    }).join('') + (chips.length > 8 ? '<span class="muted">…另有 ' + (chips.length - 8) + ' 个</span>' : '')
    : '<span class="muted">还没有任何验收记录（出包成功后自动出现）</span>';
  if (!cur) {
    if (missing) {
      meta.innerHTML = '<span class="badge b-acc-fail">选中的提交不在归档里</span> <b>' + esc(accSel) + '</b>';
      body.innerHTML = '<div class="muted">这个 sha（<b>' + esc(accSel) + '</b>）不在 commit 归档里：'
        + '它可能是被保留策略裁剪掉的历史包，或不属于本仓库。这里没法对它做验收 —— '
        + '用上面的胶囊或「按 commit 回查」里的一行换一个验收对象。</div>';
      return;
    }
    meta.innerHTML = '<span class="muted">暂无待验收（出包成功后会自动出现在这里）</span>';
    body.innerHTML = '<div class="muted">流程：本地 commit → 门禁 → 出包 → <b>在这里验收</b> → 才允许推送'
      + '（验收通过会**自动推送**并删除远端包，本地产物保留）。纯文档提交免门禁免验收，可直接推。</div>';
    return;
  }
  const acc = cur.acceptance || blankAcc();
  const bid = 'acc-' + cur.sha;
  meta.innerHTML = '<span class="badge b-acc-' + esc(acc.state) + '">' + esc(ACC_LABEL[acc.state] || acc.state) + '</span> '
    + '<b>' + esc(cur.sha) + '</b> · ' + esc(accKindText(cur.kind))
    + (cur.dirty ? ' · <span class="badge b-acc-fail">脏树构建</span>' : '');
  // 「没有验收记录」的提交（例如从产物行点进来一个历史包）：说清楚为什么不能验收，别让人对着灰按钮猜
  if (acc.state === 'none') {
    // ★ 免验收的两类（纯文档 / 工具改动）要单独说：它们**本来就不该在这里操作**
    //   （产物与上一版逐字节等同），而且它们的产物可以直接删 —— 用户口径 2026-09-13。
    const exempt = (cur.kind === 'docs' || cur.kind === 'tools');
    // ★ 门禁没过的提交：处置是"提一个新提交修正后重推"，**不需要验收、也不需要在这里推**
    //   （用户口径 2026-09-13）；它的产物同样可以直接删。
    const eff = cur.gateStatus || cur.status || 'none';
    const gateBad = (eff === 'fail' || eff === 'stopped' || eff === 'skipped');
    body.innerHTML = exempt
      ? '<div class="muted">这个提交是 <b>' + esc(accKindText(cur.kind)) + '</b>：<b>免实体机验收</b>'
        + (cur.kind === 'tools' ? '（工具改动不进产物，产物与上版逐字节等同）' : '（纯文档不改产物）')
        + ' —— 所以这里没有要你确认的东西；它的产物在下面产物卡里是可直接删的。'
        + '要验收请选一条**进了产物**的提交（胶囊是"有验收记录"的那些；需要时先在那条提交上跑门禁出包）。</div>'
      : gateBad
        ? '<div class="muted">这个提交的门禁结论是 <span class="e">' + esc(eff) + '</span>'
          + (cur.errorKind && cur.errorKind !== 'none' ? '（分类 ' + esc(cur.errorKind) + '）' : '')
          + '：按流程**提一个新的修正提交**，由新提交去走门禁 → 出包 → 验收 → 推送 —— '
          + '这个提交既不需要推送、也不需要验收，它的产物可以直接删。</div>'
        : '<div class="muted">这个提交没有验收记录：'
          + (cur.dirty ? '构建时工作树是脏的（不能作为验收依据）。' : '（还没出过包，或归档里还没生成待验收条目）。')
          + '要在它上面验收，先在这条提交上跑一次门禁并出包（面板工具条「build …」或「本地门禁」）。</div>';
    return;
  }
  const arts = (acc.artifacts || []).length ? acc.artifacts : (cur.artifacts || []);
  const artHtml = arts.length
    ? arts.map((a) => '<div class="err"><span>' + esc(a.name) + '</span> <span class="muted">' + fmt(a.size) + '</span></div>').join('')
    : '<div class="err muted">（没有产物快照：这一轮只跑了门禁，没有出包）</div>';
  const checks = (s.accept && s.accept.checks) || [];
  const chkHtml = checks.map((c) => '<label class="accchk"><input type="checkbox" data-chk="' + esc(c) + '"'
    + (acc.state === 'passed' && acc.checks && acc.checks[c] ? ' checked' : '') + '> ' + esc(c) + '</label>').join('');
  const canAccept = acc.state === 'pending';
  // 验收通过后的两个后果，界面必须自己说出来（否则用户不知道"点了之后发生了什么"）
  const pr = acc.push || null;
  const rd = acc.remoteDeleted || null;
  const afterHtml = acc.state === 'passed'
    ? '<div class="accpush"><b>下一步：推送 / 收尾</b>'
      + '<div class="muted">' + (pr
        ? (pr.ok ? '已自动推送 ' + esc(pr.ref || '') + '（' + esc(pr.at || '') + '，指纹 ' + esc(pr.fp || '—') + '）'
          : '<span class="e">自动推送未完成</span>：' + esc(pr.summary || '（无摘要）'))
        : '（没有推送记录：设置里关掉了自动推送，请手动推）')
      + '<br>远端包：' + (rd
        ? (rd.count ? '已随验收删除 ' + rd.count + ' 个' + (rd.at ? '（' + esc(rd.at) + '）' : '') : '远端本来就没有')
        : '（无记录）')
      + '；本地产物保留在列表里，要清就在产物卡点「删除」。'
      + (pr && pr.ok ? '' : ' 推送可用回查表里 HEAD 行的「推送」按钮重试。') + '</div>'
      + '<code id="' + bid + '-cmd">' + esc(pushCmdText()) + '</code> <button class="accbtn" id="' + bid + '-copy">复制命令</button>'
      + ' <span class="muted">（已带 -C &lt;仓库&gt;，在任何目录执行都对）</span></div>'
    : (acc.state === 'failed' ? '<div class="muted">修好之后重新 commit（新 sha 会重新走门禁与验收）。</div>'
      : '<div class="muted">验收通过前，推送会被 pre-push 钩子拦下。</div>');
  body.innerHTML =
    '<div class="muted">请在实体机上装这个包试运行，然后把结果反馈到下面。</div>'
    + '<div class="acclist">' + artHtml + '</div>'
    + '<div class="accrow muted">部署：' + esc((s.accept && s.accept.deployHint) || '') + '</div>'
    + '<div class="accrow">' + chkHtml + '</div>'
    + '<div class="accrow">'
    + '<input class="accinput" id="' + bid + '-dev" placeholder="设备型号（可选）" value="' + esc(acc.device || '') + '" style="width:160px">'
    + '<input class="accinput" id="' + bid + '-fw" placeholder="固件版本（可选）" value="' + esc(acc.firmware || '') + '" style="width:150px">'
    + '<input class="accinput" id="' + bid + '-note" placeholder="备注（失败时必填原因）" value="' + esc(acc.note || acc.reason || '') + '" style="flex:1;min-width:220px">'
    + '</div>'
    + '<div class="accrow">'
    + '<button class="accbtn" id="' + bid + '-ok"' + (canAccept ? '' : ' disabled') + '>✅ 验收通过（允许推送 + 删远端包）</button>'
    + '<button class="accbtn no" id="' + bid + '-no"' + (canAccept ? '' : ' disabled') + '>❌ 验收失败（打回）</button>'
    + (acc.state === 'passed' ? '<span class="ok">已通过 ' + esc(acc.at) + (acc.by ? ' · ' + esc(acc.by) : '') + '</span>' : '')
    + (acc.state === 'failed' ? '<span class="e">未通过：' + esc(acc.reason || '') + '</span>' : '')
    + '</div>'
    + afterHtml;

  const val = (suf) => { const el = $(bid + suf); return el ? el.value.trim() : ''; };
  const boxes = () => {
    const o = {};
    document.querySelectorAll('input[data-chk]').forEach((b) => { o[b.getAttribute('data-chk')] = !!b.checked; });
    return o;
  };
  const send = (state) => {
    const note = val('-note');
    const payload = { sha: cur.sha, state, checks: boxes(), note, device: val('-dev'), firmware: val('-fw') };
    if (state === 'failed') payload.reason = note;
    act('accept', payload).then((j) => {
      if (j && j.ok) { lastAccSig = ''; renderAcceptance(lastStatus); renderCommits(lastCommits); }
      else if (j) alert(j.error || '失败');
    });
  };
  const okBtn = $(bid + '-ok'), noBtn = $(bid + '-no'), cpBtn = $(bid + '-copy');
  if (okBtn) okBtn.onclick = () => send('passed');
  if (noBtn) noBtn.onclick = () => send('failed');
  if (cpBtn) cpBtn.onclick = () => { const t = pushCmdText(); if (navigator.clipboard) navigator.clipboard.writeText(t); else log.textContent += t + String.fromCharCode(10); cpBtn.textContent = '已复制'; };
}
/** 验收记录的空白形状（页面侧只需要 state/artifacts 等几个字段；后端 blankAcceptance 在浏览器里不可见）。 */
function blankAcc() { return { state: 'none', at: '', by: '', note: '', reason: '', device: '', firmware: '', checks: {}, artifacts: [], push: null, remoteDeleted: null }; }

// --- 行内按钮：一律走**事件委托** -------------------------------------------
// 产物表每次状态广播都会重画；逐次 querySelectorAll + onclick 既费事又容易漏挂新按钮。
// 这里一次性接管三类行内动作：产物（打开/拉回/删除…）、验收对象点选（产物行 & 胶囊）、HEAD 推送。
document.addEventListener('click', (e) => {
  const t = e.target && e.target.closest ? e.target.closest('button[data-art],button[data-accpick]') : null;
  if (!t) return;
  e.preventDefault();
  e.stopPropagation(); // 行点击（选中该行对应提交）不该被按钮顺带触发两次
  const pick = t.getAttribute('data-accpick');
  if (pick) {
    accSel = pick;
    renderCommits(lastCommits);
    renderAcceptance(lastStatus);
    return;
  }
  const name = t.getAttribute('data-name');
  if (t.getAttribute('data-art') === 'del') return askScope('删除产物', [name]);
  act(t.getAttribute('data-art') === 'open' ? 'open' : 'pull', { name });
});
// 「按 commit 回查」里的手动推送：**只对 HEAD 开放**（后端 doPush 推的也是 HEAD → watch.ref）。
document.addEventListener('click', async (e) => {
  const b = e.target && e.target.closest ? e.target.closest('#cmts button[data-push]') : null;
  if (!b) return;
  e.preventDefault();
  e.stopPropagation();
  const sha = b.getAttribute('data-push');
  const back = b.textContent;
  b.disabled = true;
  b.textContent = '推送中…';
  pushLog('开始推送 ' + sha + '（HEAD → 远端跟踪引用）…');
  const j = await act('push', {});
  b.textContent = back;
  if (j && j.ok) {
    pushLog('已推送 ' + (j.ref || '') + '（' + (j.seconds || 0) + 's）');
    if (j.token && j.token.fp) pushLog('使用的推送凭据指纹 ' + j.token.fp);
  }
  if (lastStatus) { renderCommits(lastCommits); renderAcceptance(lastStatus); }
});

document.querySelectorAll('button[data-act]').forEach((b) => b.onclick = () => act(b.dataset.act, b.dataset.act === 'build' ? { arch: b.dataset.arch } : {}));
const onlyUn = $('cmtOnlyUnpushed');
if (onlyUn) onlyUn.onchange = () => renderCommits(lastCommits);
$('retry').onclick = () => { if (!lastJob) return alert('还没有可重试的任务'); act(lastJob.action, lastJob.action.startsWith('build ') ? { arch: lastJob.action.split(' ')[1] } : {}); };
$('clr').onclick = () => (log.textContent = '');
</script>`;

// --- 启动 -----------------------------------------------------------------
mkdirSync(join(WIN_REPO, '.tmp'), { recursive: true });
// 没给 --port 就按工作区派生：同一工作区每次同一个端口，不同工作区自然错开
if (!PORT) PORT = hashPort(WS_KEY);
acquireLock();
loadState();

// 回灌日志面板：日志文件是**完整副本**，这里只取尾部若干行，免得开机就把几千行推给浏览器。
// 分级取文件里记的真实 level（旧实现靠 `][error]` 子串猜，把 ok 一律报成 info）。
try {
  if (existsSync(LOG_FILE)) {
    for (const l of readFileSync(LOG_FILE, 'utf8').split(/\r?\n/).filter(Boolean).slice(-REPLAY_LINES)) {
      const m = /^\[[^\]]+\]\[([a-z]+)\]\s*([\s\S]*)$/.exec(l);
      buffer.push({ ts: l.slice(12, 20), line: m ? m[2] : l, level: m ? m[1] : 'info' });
    }
  }
} catch { /* 忽略 */ }

// --- HTTP -----------------------------------------------------------------
const server = createServer(async (req, res) => {
  // ★ 整个请求处理都包在 try 里：createServer 的 handler 是 async，**任何漏网的 throw 都会变成
  // 未捕获 rejection**（Node 24 默认直接退进程 = 门禁服务凭空消失）。POST 分支本来就有兜底，
  // GET 分支过去没有（审计 W2/安全审计"崩溃面"），这里统一收口。
  try {
  const url = new URL(req.url, `http://127.0.0.1:${PORT}`);
  const given = url.searchParams.get('token') || req.headers['x-agent-token'];
  const send = (code, type, body) => { res.writeHead(code, { 'content-type': type }); res.end(body); };
  const json = (code, obj) => send(code, 'application/json; charset=utf-8', JSON.stringify(obj));

  if (given !== TOKEN) return send(401, 'text/plain; charset=utf-8', 'token 不匹配：请用启动时打印的带 token 的 URL\n');

  if (req.method === 'GET' && (url.pathname === '/' || url.pathname === '/index.html')) return send(200, 'text/html; charset=utf-8', PAGE);

  if (url.pathname === '/events') {
    if (req.method !== 'GET') return send(405, 'text/plain; charset=utf-8', '需要 GET\n');
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
    for (const entry of buffer.slice(-200)) res.write(`data: ${JSON.stringify({ type: 'log', ...entry })}\n\n`);
    res.write(`data: ${JSON.stringify(status())}\n\n`);
    res.write(`data: ${JSON.stringify({ type: 'artifacts', artifacts, commit: commitInfo().sha })}\n\n`);
    clients.add(res);
    req.on('close', () => clients.delete(res));
    return;
  }

  // 优雅退出：插件的「停止服务」走这里（Windows 上直接杀进程 = TerminateProcess，
  // agent 的 shutdown() 永不执行 → 孤儿 cargo 占 target 锁 + 陈旧锁文件，见安全审计 A3/P1）。
  if (url.pathname === '/shutdown' && req.method === 'POST') {
    json(200, { ok: true, note: '收到停止请求，正在收尾（结束任务 / 落盘 / 释放锁）' });
    push('[插件] 收到 POST /shutdown，优雅收尾中…', 'warn');
    setTimeout(() => shutdown('POST /shutdown'), 50).unref?.();
    return;
  }

  if (url.pathname === '/debug') {
    // 自证端点：把运行时的命令表原样吐出来，避免"源码看着对、运行时是 NaN"这种猜谜
    const shellTable = Object.fromEntries(
      Object.entries(SHELL).map(([k, v]) => [k, { type: typeof v, preview: String(v).slice(0, 120) }]),
    );
    const sample = `cd "$HOME/${WSL_HOME_REPO}" 2>/dev/null || exit 3; ${SHELL.sync} && ${SHELL.check}`;
    return json(200, {
      shell: shellTable,
      env: { WSL_HOME_REPO: String(WSL_HOME_REPO), WIN_REPO, winRepoWsl: winPathToWsl(WIN_REPO), distro: DISTRO },
      sampleWrapped: sample,
      node: process.version,
    });
  }
  if (url.pathname === '/status') {
    // ★ 每次**现取**，不做时间窗缓存：刚 commit 完立刻读状态时，缓存会让 commit.kind 停在上一拍，
    //   门禁据此判错类型（见 broadcastStatus 上面的教训）。省时间靠"不 fork 50 次 git"，不靠缓存状态。
    const s = status();
    // ★ token **只在显式索取时**下发（本机 AI/人手工拼 URL 用）。
    // 以前 `status.url` 一直带 token，而状态会经插件反代一路交给浏览器与 SSE——
    // 与"token 不下发给浏览器"的声明自相矛盾（安全审计 A3/B6）。
    if (url.searchParams.get('withToken')) s.tokenUrl = urlWithToken();
    return json(200, s);
  }
  if (url.pathname === '/watch') {
    if (req.method === 'GET') return json(200, status().watch);
    let body = '';
    let tooBig = false;
    req.on('data', (c) => {
      body += c;
      if (body.length > MAX_BODY_BYTES) { tooBig = true; body = ''; try { req.destroy(); } catch { /* 忽略 */ } }
    });
    req.on('end', () => {
      if (tooBig) return json(413, { ok: false, error: `请求体过大（上限 ${MAX_BODY_BYTES} B）` });
      let p = {};
      try { p = body ? JSON.parse(body) : {}; } catch { /* 忽略 */ }
      if (typeof p.on === 'boolean') watch.on = p.on;
      if (typeof p.arch === 'string') {
        if (p.arch && !ARCHES.includes(p.arch)) return json(400, { ok: false, error: `arch 必须是 ${ARCHES.join('|')} 或空` });
        watch.arch = p.arch;
        archExplicit = true; // 运行期改过就算表过态：留空就是"只门禁不出包"，不许再兜底
      }
      push(`[自动] 监视器：${watch.on ? '开' : '关'}${watch.arch ? ` · 附加架构 ${watch.arch}` : ' · 不出包（只 sync → check）'}`);
      saveState();
      broadcastStatus();
      return json(200, { ok: true, ...status().watch });
    });
    return;
  }
  if (url.pathname === '/tail') {
    // 下限也要卡：`n=-5` 过去会让 slice 语义反转（返回几乎整个缓冲区），`n=0` 被 `||200` 吃掉（审计 R22）
    const nRaw = Number(url.searchParams.get('n'));
    const n = Number.isFinite(nRaw) && nRaw > 0 ? Math.min(Math.trunc(nRaw), BUFFER_MAX) : 200;
    return send(200, 'text/plain; charset=utf-8', buffer.slice(-n).map((e) => `[${e.ts}][${e.level}] ${e.line}`).join('\n') + '\n');
  }
  if (url.pathname === '/commits') return json(200, { commits: commitList(), ref: watch.ref, total: commitArchive.size });
  // 推送前判定：面板、AI、pre-push 钩子读的都是这一份结论（唯一真相源）。
  if (url.pathname === '/acceptance' || url.pathname === '/push-check') {
    // `to` 是范围判定的末端写法（钩子用 `?from=&to=`）；`sha` 是单提交写法（面板/AI 用）
    const from = url.searchParams.get('from') || '';
    const sha = url.searchParams.get('to') || url.searchParams.get('sha') || gitRev('HEAD') || '';
    // ★ 范围判定：一次请求判整段（钩子不再"提交多了就只查末端"）——见 pushReadinessRange
    if (url.pathname === '/push-check' && from && sha) {
      const p = pushReadinessRange(from, sha);
      if (url.searchParams.get('plain')) {
        return send(200, 'text/plain; charset=utf-8', (p.ok ? 'OK' : 'NO') + ' ' + p.reason + '\n');
      }
      return json(200, p);
    }
    const p = pushReadiness(sha);
    // 钩子用纯文本：免得在 sh 里解析 JSON（Git for Windows 的 bash 没有 jq）
    if (url.pathname === '/push-check' && url.searchParams.get('plain')) {
      return send(200, 'text/plain; charset=utf-8', (p.ok ? 'OK' : 'NO') + ' ' + p.reason + '\n');
    }
    return json(200, p);
  }
  if (url.pathname === '/commit') {
    const sha = shaKey(url.searchParams.get('sha') || '');
    if (!sha) return json(400, { ok: false, error: '需要 sha 参数' });
    const detail = commitDetail(sha);
    if (!detail) return json(404, { ok: false, error: `没有该 commit 的归档：${sha}` });
    // 明细里再附上仍在内存 history 里的完整任务记录（更早的任务已被裁剪，属正常）
    return json(200, { commit: detail, jobs: history.filter((j) => shaKey(j.commit) === sha) });
  }
  if (url.pathname === '/errors') {
    const sha = shaKey(url.searchParams.get('sha') || '');
    if (sha) {
      const r = commitArchive.get(sha);
      if (!r) return json(404, { ok: false, error: `没有该 commit 的归档：${sha}` });
      return json(200, { sha, job: null, kind: r.errorKind, errors: r.errors });
    }
    const last = history[history.length - 1] || null;
    return json(200, { job: last, kind: last ? last.errorKind : 'none', errors: last ? last.errors : [] });
  }
  // GitHub run 的**错误日志**：发版（tag → release.yml）或任何自动化失败时，由本地 WSL 侧拉回来。
  // 面板的「日志」按钮、AI 读错、人工排查都走这一条；不需要 gh/其它技能（token 在 agent 手里）。
  if (url.pathname === '/gh-log') {
    const tailN = Math.min(Math.max(Number(url.searchParams.get('tail') || 60) || 60, 5), 2000);
    const save = url.searchParams.get('save') !== '0';
    try {
      let runId = String(url.searchParams.get('run') || '').trim();
      // ★ 必须把 sha 解析成**全 40 位**再问 API：GitHub 的 `head_sha=` 用短 sha 一律返回 0 run
      // （实测踩过）。**解析不到就不许退化成短 sha 去问** —— 那会把"本地没有这个提交"
      // 伪装成"GitHub 上没有运行记录"，让人往完全错误的方向排查（审计 R6）。
      const shaArg = url.searchParams.get('sha') || '';
      const resolved = shaArg ? gitRev(shaArg) : '';
      const sha = resolved || (/^[0-9a-f]{40}$/i.test(shaArg.trim()) ? shaArg.trim() : '');
      if (shaArg && !sha) {
        return send(200, 'text/plain; charset=utf-8',
          `本地解析不到这个 ref/sha：${shaArg}\n`
          + '（发版的 tag 常常只存在于远端：先 `git fetch --tags`，或直接给 40 位完整 sha。\n'
          + ' 注意：这里**不会**用短 sha 去问 GitHub —— 短 sha 在 head_sha 过滤下永远 0 run，会假装"没有运行记录"。）\n');
      }
      if (!runId && sha) {
        const { runs } = await ghRunsForSha(sha);
        if (!runs.length) {
          return send(200, 'text/plain; charset=utf-8', `该提交（${sha}）在 GitHub 上没有任何自动化运行记录。\n`
            + '（本仓库日常 push 不触发 workflow；发版才会跑 release.yml —— 先确认 tag 是否推上去了。）\n');
        }
        const pick = runs.find((r) => r.conclusion && r.conclusion !== 'success') || runs[0];
        runId = String(pick.id);
      }
      if (!/^\d+$/.test(runId)) return json(400, { ok: false, error: '需要 run=<id> 或 sha=<sha>' });
      const cached = GH_LOG_CACHE.get(runId);
      if (cached && Date.now() - cached.at < 30000) return send(200, 'text/plain; charset=utf-8', cached.text + '\n');
      const rep = await ghRunReport(runId, tailN, save);
      return send(200, 'text/plain; charset=utf-8', rep.text + '\n');
    } catch (err) {
      push(`[gh-log] 拉取失败：${String(err.message || err)}`, 'error');
      return json(502, { ok: false, error: `拉取 GitHub 日志失败：${String(err.message || err)}` });
    }
  }
  // 产物列表：TTL 内直接回快照（面板/验收/脚本常连着问），并发请求共用同一次 WSL 刷新；
  // `&force=1` 强制现列一次。回包带上 at/ageMs/cached，调用方不必猜"这份是不是刚取的"。
  if (url.pathname === '/artifacts') {
    const force = url.searchParams.get('force') === '1';
    const list = await refreshArtifactsCoalesced(force);
    // 强制现列时把"远端保留策略的删包"也等完：否则调用方会看到"列表说删了、磁盘上还在"
    // 的不一致视图（卡片/验收/脚本据此判断就错了）。TTL 快路径不等它 —— 那是为了让轮询秒回。
    if (force) { try { await artifactsPrune; } catch { /* 删失败已在日志里说明 */ } }
    const ageMs = artifactsAt ? Date.now() - artifactsAt : null;
    return json(200, {
      artifacts: list, pullDir: PULL_DIR,
      at: artifactsAt ? new Date(artifactsAt).toLocaleString('zh-CN', { hour12: false }) : '',
      ageMs, cached: ageMs !== null && ageMs < ARTIFACTS_TTL_MS, refreshing: !!artifactsInflight,
    });
  }
  // 磁盘守护 / 环境自检 / 发版预检（三者都支持 `&plain=1` 给人和 AI 直接读）
  if (url.pathname === '/health') {
    const force = url.searchParams.get('force') === '1';
    const age0 = healthCache.v ? Date.now() - healthCache.at : null;
    const stale = !healthCache.v || age0 > HEALTH_TTL_MS;
    if (!force && healthCache.v) {
      // 「先回旧值 + 后台刷新」：`du` 在这台机器上要十几秒，页面/面板不该为它干等。
      // 需要**确定新鲜**的调用方（面板的强制刷新、人工排查）用 `&force=1`。
      if (stale && !healthInflight) {
        healthInflight = healthInfo(true).catch(() => { /* 后台失败不打扰调用方 */ }).finally(() => { healthInflight = null; });
      }
    } else {
      await healthInfo(force);
    }
    const h = healthCache.v;
    const ageMs = h ? Date.now() - healthCache.at : null;
    const out = Object.assign({}, h, { ageMs, stale: !h || ageMs > HEALTH_TTL_MS, refreshing: !!healthInflight });
    if (url.searchParams.get('plain')) return send(200, 'text/plain; charset=utf-8', healthText(out));
    return json(200, out);
  }
  if (url.pathname === '/doctor') {
    const d = await doctorInfo(url.searchParams.get('force') === '1');
    if (url.searchParams.get('plain')) return send(200, 'text/plain; charset=utf-8', doctorText(d));
    return json(200, d);
  }
  // GitHub 访问通道现场实测：三条通道各打一枪（并发），`&nodes=1` 再把候选镜像节点逐个测一遍。
  // 面板/设置页的「测试 GitHub 通道」走这里；结果同时灌进 netCache，供 /status.net 与 /doctor 复用。
  if (url.pathname === '/net') {
    const n = await netInfo(url.searchParams.get('force') === '1', url.searchParams.get('nodes') === '1');
    if (url.searchParams.get('plain')) return send(200, 'text/plain; charset=utf-8', netText(n));
    return json(200, n);
  }
  // 反馈队列（给"工作区"读的下游动作）：`?since=<id>` 只取新的；`&plain=1` 给人/AI 直接读
  if (url.pathname === '/feedback') {
    const since = Number(url.searchParams.get('since') || 0) || 0;
    const items = feedbackItems.filter((f) => f.id > since);
    const v = {
      at: new Date().toLocaleString('zh-CN', { hour12: false }),
      unacked: feedbackUnacked().length, total: feedbackItems.length,
      items, ackHint: 'POST /feedback-ack {id} 或 {all:true}',
    };
    if (url.searchParams.get('plain')) return send(200, 'text/plain; charset=utf-8', feedbackText(v));
    return json(200, v);
  }
  // 按仓库的**推送凭据**状态（键 = host/owner/repo）。**只回指纹，永不回真值**。
  // `&force=1` = 重新问一次 git（会 spawn git，所以是显式动作）；`&repo=<host/owner/repo>` = 追加探测某个仓库。
  if (url.pathname === '/tokens') {
    const repos = new Set(Object.keys(GH_CREDS));
    const cur = currentRepoKey();
    if (cur) repos.add(cur);
    const only = url.searchParams.get('repo');
    if (only) repos.add(normRepo(only));
    const force = url.searchParams.get('force') === '1';
    const tokens = [];
    // 当前工作区的仓库用**远端原样** path 去查/写（git 的 path 匹配逐字符精确）；其它行用键本身
    const rawOf = (k) => (k === cur ? (currentRepoRaw() || k) : k);
    for (const r of repos) {
      const v = await resolveRepoToken(r, force, rawOf(r));
      tokens.push({ ok: v.ok, repo: v.repo, source: v.source, fp: v.fp, warn: v.warn, at: v.at });
    }
    const v = {
      at: new Date().toLocaleString('zh-CN', { hour12: false }),
      credHelper: GH_CRED_HELPER, credFile: GH_CRED_FILE, currentRepo: cur, tokens,
      // 诊断用：明文 store 里有哪些条目（只有 host/path/用户名/指纹，**没有秘密**）
      storeEntries: gitCredEntries().map((e) => ({ host: e.host, path: e.path, username: e.username, fp: tokenFp(e.password) })),
      hint: 'token 只存在系统 git 凭据里；这里只回指纹。绑定请在面板点「绑定」（拉起 git 凭据）',
    };
    if (url.searchParams.get('plain')) return send(200, 'text/plain; charset=utf-8', tokenText(v));
    return json(200, v);
  }
  if (url.pathname === '/release/preflight') {
    const r = releasePreflight(url.searchParams.get('tag'));
    if (url.searchParams.get('plain')) return send(200, 'text/plain; charset=utf-8', releaseText(r));
    return json(200, r);
  }

  if (url.pathname === '/artifact') {
    const name = url.searchParams.get('name') || '';
    if (!/^[A-Za-z0-9._-]+\.tar\.gz$/.test(name)) return json(400, { ok: false, error: '非法产物名' });
    // 两段式：先探存在与大小，再流式下发。**不能拿"第一块 stdout"当成功标志** ——
    // WSL 在命令非 0 退出时也会往 stdout 吐清屏序列，那样 404 会变成 9 字节的 200。
    // 路径必须内联：WSL 不继承 Windows 侧 env，`$WSL_REPO` 在 bash 里是空串（见文件头注释）。
    const p = `"$HOME/${WSL_HOME_REPO}/dist/${name}"`;
    const probe = await wslRun(`P=${p}; [ -f "$P" ] || exit 7; [ -r "$P" ] || exit 8; stat -c %s "$P"`);
    if (probe.code === 7) return json(404, { ok: false, error: `产物不存在：${name}` });
    if (probe.code !== 0) return json(500, { ok: false, error: `读取产物失败（exit=${probe.code}）：${name}` });
    const size = Number(probe.out.trim()) || 0;
    if (!size) return json(404, { ok: false, error: `产物为空：${name}` });
    res.writeHead(200, {
      'content-type': 'application/gzip',
      'content-length': String(size),
      'content-disposition': `attachment; filename="${name}"`,
    });
    const child = wslSpawn(`exec cat ${p}`);
    // 卡死兜底：客户端连着但不读 → pipe 背压让 cat 永远阻塞，wsl.exe 会一直挂着。
    // 用"数据有进展就重置"的软看门狗，而不是 res.setTimeout（后者会留在 keep-alive 的 socket 上影响后续请求）。
    let stall = null;
    const armStall = () => {
      if (!STREAM_TIMEOUT_MS) return;
      clearTimeout(stall);
      stall = setTimeout(() => {
        push(`产物下载无进展超过 ${STREAM_TIMEOUT_MS / 1000}s，已断开并回收：${name}`, 'warn');
        try { child.kill(); } catch { /* 忽略 */ }
        res.destroy();
      }, STREAM_TIMEOUT_MS);
      stall.unref?.();
    };
    armStall();
    child.stdout.on('data', armStall);
    child.stdout.pipe(res);
    child.on('error', () => res.destroy());
    res.on('close', () => { clearTimeout(stall); try { child.kill(); } catch { /* 忽略 */ } });
    return;
  }

  if (req.method !== 'POST') return send(405, 'text/plain', 'method not allowed');

  let body = '';
  let bodyTooBig = false;
  req.on('data', (c) => {
    body += c;
    if (body.length > MAX_BODY_BYTES) { bodyTooBig = true; body = ''; try { req.destroy(); } catch { /* 忽略 */ } }
  });
  req.on('end', async () => {
    if (bodyTooBig) return json(413, { ok: false, error: `请求体过大（上限 ${MAX_BODY_BYTES} B）` });
    // ★ 整个 POST 分发必须包一层：这是 async 回调，里面任何 throw 都会变成
    // **未捕获的 Promise rejection** → Node 直接退出进程（表现为"点个按钮门禁就重启"）。
    // 路由里已经有 await（readBody / refreshArtifacts）与外部进程交互，必须有兜底。
    try {
      await handlePost();
    } catch (err) {
      push(`[接口] ${url.pathname} 处理失败：${String((err && err.message) || err)}`, 'error');
      try { json(500, { ok: false, error: String((err && err.message) || err) }); } catch { /* 响应可能已发出 */ }
    }

    async function handlePost() {
    let payload = {};
    try { payload = body ? JSON.parse(body) : {}; } catch { /* 容忍非法 JSON */ }
    const act = url.pathname.slice(1);

    if (act === 'build') {
      const arch = String(payload.arch || '');
      if (!ARCHES.includes(arch)) return json(400, { ok: false, error: `arch 必须是 ${ARCHES.join('|')}` });
      // 带上 `arch`：体积留痕（归档 binaryBytes）与"同架构互斥"都靠它
      return json(200, runAction(`build ${arch}`, buildCmd(arch), {}, { arch }));
    }
    // 实体机验收的**唯一写入口**：人工在面板点，或 AI 依据用户反馈代记。
    // 通过 = 允许推送；打回 = 禁止推送（修完新 commit 重走）。
    if (act === 'accept') {
      const k = shaKey(payload.sha || gitRev('HEAD') || '');
      const r = k ? commitArchive.get(k) : null;
      if (!r) return json(404, { ok: false, error: `没有该 commit 的归档：${k || '?'}` });
      const state = String(payload.state || '');
      if (!['passed', 'failed'].includes(state)) return json(400, { ok: false, error: 'state 必须是 passed 或 failed' });
      const note = String(payload.note || '').trim().slice(0, 500);
      const reason = String(payload.reason || '').trim().slice(0, 500);
      if (state === 'failed' && !reason) return json(400, { ok: false, error: '验收失败必须写原因（reason）' });
      const acc = r.acceptance || blankAcceptance();
      if (state === 'passed') {
        if (r.dirty) return json(409, { ok: false, error: '构建时工作树是脏的：这个包不是该提交的内容，不能作为验收依据' });
        if (acc.state !== 'pending') return json(409, { ok: false, error: `这个提交不在待验收状态（当前：${acc.state}）` });
        if (!(acc.artifacts || []).length) return json(409, { ok: false, error: '验收记录里没有产物快照：先出包再验收' });
      }
      const checks = (payload.checks && typeof payload.checks === 'object') ? payload.checks : {};
      if (state === 'passed') {
        const missing = ACCEPT_CHECKS.filter((c) => checks[c] !== true);
        if (missing.length) return json(400, { ok: false, error: '以下测试项未勾选：' + missing.join('、') + '（确实不适用的项目请在设置里从清单中删掉）' });
      }
      let by = String(payload.by || '').trim();
      if (!by) { try { by = userInfo().username; } catch { by = 'unknown'; } }
      r.acceptance = {
        ...acc, state, checks,
        at: new Date().toLocaleString('zh-CN', { hour12: false }),
        by: by.slice(0, 40), note, reason,
        device: String(payload.device || '').trim().slice(0, 80),
        firmware: String(payload.firmware || '').trim().slice(0, 80),
        dirty: !!r.dirty,
      };
      push(`[验收] ${k} → ${state === 'passed' ? '通过（允许推送）' : '未通过（禁止推送）'}`
        + (note ? ' · ' + note : '') + (reason ? ' · ' + reason : '')
        + (r.acceptance.device ? ' · 设备 ' + r.acceptance.device : ''), state === 'passed' ? 'ok' : 'error');
      // ★ 验收通过 → **自动推送**（用户口径 2026-09-13）：这次人工点击本身就是"同意推送"。
      //   推送结果记进验收记录（`acceptance.push`）；**推送失败不回滚验收**（验收 ≠ 推送），
      //   并给工作区发一条反馈（`pushed` / `push-blocked`），让它接着做后续动作或去修问题。
      // ★ 验收通过 → **远端包同步删除**（同一口径）：验收 = 删除许可，远端那份是"构建缓存"，
      //   验完就没必要再占 WSL 磁盘；**本地那份留着**（面板可手动删，删除同样要许可）。
      let pushResult = null;
      let remoteDeleted = [];
      if (state === 'passed') {
        if (AUTO_PUSH_ON_ACCEPT) {
          pushResult = await doPush(watch.ref);
          r.acceptance.push = {
            ok: !!pushResult.ok, blocked: !!pushResult.blocked, at: new Date().toLocaleString('zh-CN', { hour12: false }),
            ref: pushResult.ref || '', summary: pushResult.summary || pushResult.error || '', fp: (pushResult.token && pushResult.token.fp) || '',
          };
        }
        // 删远端在推送之后（顺序无所谓，但先推后删时"远端包"这个概念与 GitHub 无关，
        // 删除许可只取决于验收本身 —— 推送失败也照删，本地那份还在）
        remoteDeleted = await deleteAcceptedRemotes(r.acceptance);
        r.acceptance.remoteDeleted = {
          at: new Date().toLocaleString('zh-CN', { hour12: false }),
          count: remoteDeleted.length, names: remoteDeleted,
        };
        push(`[验收] ${k} 远端产物随验收通过删除 ${remoteDeleted.length} 个`
          + (remoteDeleted.length ? '：' + remoteDeleted.join('、') : '（远端本来就没有）'), 'ok');
        const delLine = `远端包已删除 ${remoteDeleted.length} 个${remoteDeleted.length ? '：' + remoteDeleted.slice(0, 5).join('、') : ''}（本地产物保留，可手动删）`;
        if (pushResult) {
          const pr = pushResult;
          emitFeedback(pr.ok ? 'pushed' : 'push-blocked', {
            sha: k,
            summary: pr.ok ? `验收通过，已自动推送 ${pr.ref}` : `验收已通过，但推送未完成：${pr.error || pr.summary || '未知原因'}`,
            detail: (pr.ok
              ? `ref=${pr.ref} 远端=${REMOTE_NAME} 耗时=${pr.seconds || 0}s 指纹=${(pr.token && pr.token.fp) || '—'}${pr.summary ? '\n' + pr.summary : ''}`
              : `ref=${pr.ref || ''} 远端=${REMOTE_NAME} 原因=${pr.error || pr.summary || ''}\n相关：GET /tokens?force=1（凭据）· GET /doctor（环境）· POST /push（重试）`)
              + '\n' + delLine,
            next: pr.ok
              ? ['如需发版：先 GET /release/preflight?tag=vX.Y.Z 预检，再打 tag 并推送（发版产物以 CI 为准）',
                '把本轮变更写进 tasks/docs/文档更新日志.md 与 tasks/docs/任务台账.md',
                '继续下一个任务；收尾前把未处理的反馈 ack 掉']
              : ['先看原因：凭据 GET /tokens?force=1（需要时在面板「绑定 git 凭据」），环境 GET /doctor',
                '修好后重试：POST /push',
                '仍失败就把摘要贴回会话由人决定（**不要**自动重试成循环）'],
          });
        } else {
          emitFeedback('accept-passed', {
            sha: k,
            summary: '验收通过（自动推送已关闭：请手动推送）',
            detail: `设置项 autoPushOnAccept=false；可用 POST /push，或 git push ${REMOTE_NAME} ${watch.ref}\n${delLine}`,
            next: [`手动推送：POST /push 或 git push ${REMOTE_NAME} ${watch.ref}`],
          });
        }
      } else {
        const lastJob = history[history.length - 1] || null;
        emitFeedback('accept-failed', {
          sha: k,
          summary: `验收未通过：${reason}`,
          detail: [
            `reason=${reason}`,
            r.acceptance.device ? `设备=${r.acceptance.device} 固件=${r.acceptance.firmware}` : '',
            note ? `备注=${note}` : '',
            lastJob ? `最近任务 #${lastJob.id} ${lastJob.action} exit=${lastJob.exitCode} 分类=${lastJob.errorKind}` : '',
            lastJob && lastJob.firstError ? `首个错误：${clipLine(lastJob.firstError)}` : '',
          ].filter(Boolean).join('\n'),
          next: ['按 reason 修代码 → 新 commit → 门禁（面板「本地门禁」）→ 重新出包 → 再验收',
            '若判定口径不合适（例如清单里多了一项），在设置里改「验收清单」'],
        });
      }
      saveState();
      broadcastStatus();
      const p = pushReadiness(k);
      return json(200, {
        ok: true, acceptance: r.acceptance, push: { ok: p.ok, reason: p.reason },
        autoPush: AUTO_PUSH_ON_ACCEPT,
        remoteDeleted,
        pushed: pushResult ? { ok: !!pushResult.ok, blocked: !!pushResult.blocked, summary: pushResult.summary || pushResult.error || '' } : null,
      });
    }
    if (act === 'pull') {
      const only = String(payload.name || '');
      await refreshArtifactsCoalesced(true); // 强制现列（TTL 内也要看到刚放进去/刚删掉的）
      if (only && !artifacts.some((a) => a.name === only)) return json(404, { ok: false, error: `dist/ 里没有 ${only}` });
      // ★ 必须 await：`pullArtifacts` 现在是异步流式（写 .part → rename），不 await 会把一个
      //   Promise 序列化成 `{}` 回给面板（"拉了但没结果"）。
      return json(200, await pullArtifacts(true, only));
    }
    // 打开产物所在的**本地**文件夹（定位到具体文件）。下载按钮改成它：产物默认已自动拉回本地，
    // 直接打开文件夹比再走一遍 HTTP 下载更贴近实际用法（右键复制/拖去做刷机）。
    if (act === 'open') {
      const name = String(payload.name || '');
      if (!name) { mkdirSync(PULL_DIR, { recursive: true }); return json(200, await openInExplorer(PULL_DIR)); }
      const p = localArtifactPath(name);
      if (!p) return json(400, { ok: false, error: '产物名非法' });
      if (!existsSync(p)) return json(404, { ok: false, error: `本地没有 ${name}（先「拉回」）` });
      return json(200, await openInExplorer(p));
    }
    // 删产物。**范围可选**：local（本地拉回目录）/ remote（WSL dist/）/ both（两边都删）。
    // 默认只删本地 —— 远端那份是构建产物，误删要重编；范围由面板的弹窗确认里选。
    if (act === 'artifact-delete') {
      const names = Array.isArray(payload.names) ? payload.names : [payload.name];
      const scope = ['local', 'remote', 'both'].includes(String(payload.scope)) ? String(payload.scope) : 'local';
      const list = names.map((n) => String(n || '')).filter(Boolean);
      // ★ **先校验再动手**（审计 R24）：过去是边删边校验 —— 第 3 个名字非法时前两个**已经删掉了**，
      //   然后返回 400，调用方看到"失败"却已经被删了两个产物（不可逆）。现在一次性校验完再执行。
      const bad = list.filter((n) => scope !== 'remote' ? !localArtifactPath(n) : !/^[A-Za-z0-9._-]+\.tar\.gz$/.test(n));
      if (bad.length) return json(400, { ok: false, error: `产物名非法：${bad.join('、')}` });
      // ★ **删除许可**（用户口径 2026-09-13）：只有**已通过实体机验收**的提交，其产物才允许删，
      //   三个范围（本地/远端/两边）一视同仁 —— 没验收就删掉，等于把"待验收"这件事抹掉。
      //   和上面同一条纪律：名单里只要有一个没许可，**整体拒绝、一个都不删**（绝不"删掉前两个再报错"）。
      const denied = list.map((n) => ({ n, lic: artifactLicence(n) })).filter((x) => !x.lic.ok);
      if (denied.length) {
        return json(403, {
          ok: false, denied: denied.map((x) => ({ name: x.n, sha: x.lic.sha, state: x.lic.state, reason: x.lic.reason })),
          error: '没通过实体机验收的产物不能删除：' + denied.map((x) => `${x.n}（${x.lic.reason}）`).join('；'),
        });
      }
      const doneLocal = [], missing = [];
      if (scope !== 'remote') {
        for (const raw of list) {
          const p = localArtifactPath(raw);
          if (!existsSync(p)) { missing.push(raw); continue; }
          try { rmSync(p, { force: true }); doneLocal.push(raw); push(`已删除本地产物：${p}`, 'ok'); }
          catch (err) { return json(500, { ok: false, error: `删除失败 ${raw}：${String(err.message).split('\n')[0]}` }); }
        }
      }
      const doneRemote = scope !== 'local' ? await deleteRemoteArtifacts(list) : [];
      await refreshArtifactsCoalesced(true);
      broadcastStatus();
      return json(200, { ok: true, scope, deleted: doneLocal, deletedRemote: doneRemote, missing });
    }
    // ---- 推送凭据（按仓库）--------------------------------------------------
    // 「绑定」= 拉起 git 凭据（用户口径 ①）：token 由 git/GCM 自己收，本插件只等结果 + 算指纹。
    if (act === 'token-bind') {
      const rawRepo = rawRepoOf(payload.repoRaw || payload.repo || currentRepoRaw());
      const repo = normRepo(rawRepo);
      if (!repo) return json(400, { ok: false, error: '需要 repo（host/owner/repo），或先让工作区有 github 远端' });
      const helper = ['manager', 'store'].includes(String(payload.helper || '')) ? String(payload.helper) : GH_CRED_HELPER;
      const mode = String(payload.mode || 'interactive');
      if (mode === 'stdin') {
        // 供本机命令行/脚本用（不在浏览器里用）：直接把值交给目标后端，随后只留指纹
        const secret = String(payload.secret || '');
        if (secret.length < 8) return json(400, { ok: false, error: 'secret 太短（至少 8 个字符）' });
        const w = await gitCredWrite(repo, String(payload.username || 'git'), secret, helper, 'approve', rawRepo);
        tokenCache.delete(repo);
        const st = stripToken(await resolveRepoToken(repo, true, rawRepo));
        return json(w.ok ? 200 : 500, { ok: w.ok, mode, helper, repo, wrote: w.wrote, error: w.why || '', token: st });
      }
      const r = await gitCredInteractive(repo, helper, rawRepo);
      tokenCache.delete(repo);
      const st = stripToken(await resolveRepoToken(repo, true, rawRepo));
      push(`[凭据] ${repo} 绑定${r.ok && st.ok ? '成功' : '未完成'}（后端 ${helper}${st.fp ? '，指纹 ' + st.fp : ''}）`, r.ok && st.ok ? 'ok' : 'warn');
      broadcastStatus();
      return json(r.ok && st.ok ? 200 : 500, { ok: r.ok && st.ok, mode: 'interactive', helper, repo, error: r.why || '', token: st });
    }
    if (act === 'token-clear') {
      const rawRepo = rawRepoOf(payload.repoRaw || payload.repo || currentRepoRaw());
      const repo = normRepo(rawRepo);
      if (!repo) return json(400, { ok: false, error: '需要 repo（host/owner/repo）' });
      const helper = ['manager', 'store'].includes(String(payload.helper || '')) ? String(payload.helper) : GH_CRED_HELPER;
      const r = await gitCredClear(repo, helper, rawRepo);
      tokenCache.delete(repo);
      const st = stripToken(await resolveRepoToken(repo, true, rawRepo));
      push(`[凭据] ${repo} 已清除（后端 ${helper}，清掉 ${r.wrote} 条）`, r.ok ? 'ok' : 'warn');
      broadcastStatus();
      return json(r.ok ? 200 : 500, { ok: r.ok, helper, repo, cleared: r.wrote, error: r.why || '', token: st });
    }
    // ---- 推送：先过与 pre-push 钩子**同一套**判定，再由本插件执行 `git push` --------------
    // 反馈队列：工作区（AI/人）读它决定下一步（发版 / 写 changelog / 修代码）
    if (act === 'feedback-ack') {
      const id = Number(payload.id || 0);
      const all = payload.all === true;
      let n = 0;
      const at = new Date().toLocaleString('zh-CN', { hour12: false });
      for (const f of feedbackItems) {
        if ((all || (Number.isInteger(id) && f.id === id)) && !f.ackedAt) { f.ackedAt = at; n += 1; }
      }
      saveState();
      broadcastStatus();
      return json(200, { ok: true, acked: n, unacked: feedbackUnacked().length });
    }
    if (act === 'push') {
      const r = await doPush(payload.ref);
      // 手动推送也要进反馈队列：失败时工作区同样需要"下一步做什么"
      if (r.ok) {
        emitFeedback('pushed', {
          sha: commitInfo().sha,
          summary: `手动推送成功：${r.ref}`,
          detail: `远端=${REMOTE_NAME} 耗时=${r.seconds || 0}s 指纹=${(r.token && r.token.fp) || '—'}${r.summary ? '\n' + r.summary : ''}`,
          next: ['如需发版：GET /release/preflight?tag=vX.Y.Z 预检后打 tag 并推送', '把本轮变更写进 changelog 与台账'],
        });
      } else {
        emitFeedback('push-blocked', {
          sha: commitInfo().sha,
          summary: `手动推送未完成：${r.error || r.summary || '未知原因'}`,
          detail: `ref=${r.ref || ''} 远端=${REMOTE_NAME} 原因=${r.error || r.summary || ''}\n相关：GET /tokens?force=1 · GET /doctor · GET /push-check`,
          next: ['先看原因（凭据/环境/门禁判定），修好后重试 POST /push', '仍失败就把摘要贴回会话由人决定'],
        });
      }
      return json(r.ok ? 200 : (r.blocked ? 409 : 500), r);
    }
    // 一次性修复入口：清掉远端上 `refs/remotes/<远端名>/*` 的垃圾引用（2026-09-13 推送 bug 的产物，
    // 见 pushBranchOf 注释）。**只删这一个写死的模式**，不接受任意 ref 名。
    if (act === 'push-cleanup') {
      const r = await pushCleanup();
      return json(r.ok ? 200 : 500, r);
    }
    // stop 必须走 killCurrentJob：它是**控制动作**，既不能受 runAction 的 `if (current)` 守卫
    // 阻挡（那会让停止按钮形同虚设），也不该在 history 里记一条 PASS 挤掉真实构建结果。
    if (act === 'stop') return json(200, killCurrentJob('手动停止', 'stopped'));
    // 本地门禁：在当前 HEAD 上跑同一条流水线，**不需要 push**。
    // 主流程就是"先在本地跑通、再推"，所以这个入口是必需的。
    // 出不出包按当前设置：架构留空 = 只 sync → check（不再兜底 mipsel）。
    if (act === 'gate') {
      const sha = gitRev('HEAD');
      // 纯文档不必门禁（用户明确要求）。这里直接跳过并说明原因 —— 想强跑单个任务请用
      // 任务区的 cargo check / build 按钮（那是显式动作，不该被"门禁"语义拦下）。
      const cls = classifyChange(sha, watch.lastBuiltSha);
      if (cls.kind === 'docs') {
        return json(200, { ok: true, skipped: true, kind: 'docs', files: cls.files,
          reason: kindLabel(cls.kind) + '（' + cls.files + ' 个文件全是 .md/docs/tasks）：无需门禁、test 与出包' });
      }
      // 工具改动：只跑门禁，不出包（产物与上一版等同）
      const archs = cls.kind === 'tools' ? [] : resolveArchs();
      const withTest = wantsTest(cls.kind);
      const stages = gateStages(archs, withTest);
      if (!stages.length) return json(500, { ok: false, error: '门禁管线构造失败，详见日志' });
      const r = runPipeline('gate(' + (sha || '?').slice(0, 7) + ') ' + gateStepsCompact(archs, withTest), stages, {}, { prefix: 'gate(' + (sha || '?').slice(0, 7) + ')' });
      if (r.ok && sha) {
        // 工作树干净时把该提交记为"已门禁" → push 后不会为同一个提交再跑一遍（省一整轮编译）
        let clean = false;
        try { clean = execFileSync('git', ['-C', WIN_REPO, 'status', '--porcelain'], { encoding: 'utf8' }).trim() === ''; } catch { clean = false; }
        if (clean) { watch.lastBuiltSha = sha; saveState(); }
        else push('[门禁] 工作树有未提交改动：本次结果只对当前工作树有效，push 后仍会重新跑一遍', 'warn');
      }
      return json(200, r);
    }
    if (Object.hasOwn(SHELL, act)) return json(200, runAction(act, SHELL[act]));
    return json(400, { ok: false, error: `未知动作：${act}（可用：sync/check/test/build/clean/stop/pull）` });
    }
  });
  } catch (err) {
    push(`[接口] 请求处理异常：${String((err && err.message) || err)}`, 'error');
    try {
      res.writeHead(500, { 'content-type': 'application/json; charset=utf-8' });
      res.end(JSON.stringify({ ok: false, error: '内部错误（详见面板日志）' }));
    } catch { /* 头可能已发出 */ }
  }
});

// 监听：派生端口被占用时自动顺延（显式 --port 不顺延，便于你固定）
let listenTries = 0;
function onListening() {
  // 把实际端口与带 token 的 URL 写进锁文件 —— 这就是"工作区中的都能调用"的入口
  writeLock({ port: PORT, url: urlWithToken(), tokenFile: TOKEN_FILE, ref: watch.ref });
  const c = commitInfo();
  // 自动门禁的基准是**远端跟踪引用**。启动时**不补跑**历史提交：把远端当前提交标记为
  // "已门禁过"（若状态文件里已有记录则沿用），这样重启不会平白触发一整轮编译。
  const remoteNow = gitRev(watch.ref);
  if (!remoteNow) {
    push(`自动门禁已开，但解析不到 ${watch.ref} —— 先 git fetch，或用 --auto-ref 指定远端引用（如 origin/main）`, 'warn');
  } else if (!watch.lastBuiltSha) {
    if (gitRev('HEAD') === remoteNow) {
      watch.lastBuiltSha = remoteNow;
      saveState();
      push(`自动门禁已开：基准 ${watch.ref}=${remoteNow.slice(0, 7)}（启动不补跑历史提交，之后只有 push 推进该引用才触发）`, 'ok');
    } else {
      push(`自动门禁已开：${watch.ref}=${remoteNow.slice(0, 7)} 与本地 HEAD 不一致，等 push 或切到该提交后再触发`, 'warn');
    }
  }
  setInterval(autoTick, Math.max(1000, AUTO_POLL_MS)).unref?.();
  // 周期刷新：把"外部世界的变化"（他处 push / GitHub 新 run / 别的进程改了仓库）拉进刷新区，
  // 而不是等某个事件。广播只对开着 SSE 的完整面板有意义（侧栏走 HTTP 轮询，随时拿到新状态），
  // 所以没人连着 SSE 时只做 GitHub runs 刷新，不做广播。
  let refreshTick = 0;
  setInterval(() => {
    if (shuttingDown) return;
    refreshTick += 1;
    if (clients.size) broadcastStatus();
    if (refreshTick % GH_REFRESH_EVERY === 0) {
      const shas = commitList().slice(0, 3).map((c) => c.fullSha || c.sha).filter(Boolean);
      if (shas.length) refreshGhRuns(shas).catch(() => { /* 网络/限流都不该影响门禁 */ });
    }
    // 凭据判定也要"会自己刷新"：内部按 TOKEN_SWEEP_MS 判断新鲜度，过期才真去问 git（并广播）
    kickTokenResolve();
  }, Math.max(2000, REFRESH_MS)).unref?.();
  refreshArtifacts();
  kickTokenResolve(true); // 冷启动就把结论取回来，面板不必手动点「测试推送凭据」
  console.log('wsl-agent 已启动（仅本机 127.0.0.1）：');
  console.log(`  ${urlWithToken()}`);
  console.log(`  端口 ${PORT}${PORT_EXPLICIT ? '（--port 显式指定）' : `（按工作区派生自 ${WS_KEY}）`}`);
  console.log(`  token 文件=${TOKEN_FILE}`);
  console.log(`  distro=${DISTRO}  wsl_repo=~/${WSL_HOME_REPO}  pull=${PULL_DIR}`);
  console.log(`  state=${STATE_FILE}`);
  console.log(`  lock=${LOCK_FILE}（内含 port 与带 token 的 url，供其它对话直接取用）`);
  console.log(`  上限：单任务 ${JOB_TIMEOUT_MS / 1000}s · 空闲 ${IDLE_TIMEOUT_MS / 1000}s · 日志轮转 ${LOG_MAX_BYTES ? `${LOG_MAX_BYTES / 1048576} MiB` : '关'}`);
  console.log(`  repo=${WIN_REPO}  HEAD=${c.sha} (${c.branch}) ${c.subject}`);
  if (hasFlag('--verbose')) console.log('  verbose=on');
}

server.on('error', (err) => {
  if (server.listening) { console.error(`  [warn] 服务错误：${err.message}`); return; }
  if (err.code === 'EADDRINUSE' && !PORT_EXPLICIT && listenTries < 20) {
    listenTries += 1;
    PORT += 1;
    console.error(`  端口被占用，顺延到 ${PORT}`);
    setTimeout(() => server.listen(PORT, HOST, onListening), 30);
    return;
  }
  console.error(`  监听失败：${err.message}${PORT_EXPLICIT ? '（--port 是显式指定的，不会自动顺延）' : ''}`);
  process.exit(1);
});
server.listen(PORT, HOST, onListening);

// Ctrl-C / kill：结束当前任务的进程组 → 落盘 → 释放锁，别把 WSL 侧的 cargo 留成孤儿占住 target 锁
process.on('SIGINT', () => shutdown('SIGINT'));
process.on('SIGTERM', () => shutdown('SIGTERM'));

// ★ 最后一道网：**未捕获的 rejection 默认会让 Node 24 直接退进程** —— 一个漏网的 await 就能让
// 门禁服务凭空消失（表现为"面板突然说没在跑"）。这里只记日志不退：服务活着比"干净退出"重要。
process.on('unhandledRejection', (reason) => {
  push(`[内部] 未处理的 Promise rejection：${String((reason && reason.message) || reason)}（已忽略，服务继续）`, 'error');
});
process.on('uncaughtException', (err) => {
  push(`[内部] 未捕获异常：${String((err && err.stack) || err)}（已忽略，服务继续）`, 'error');
  try { flushLog(); } catch { /* 忽略 */ }
});
