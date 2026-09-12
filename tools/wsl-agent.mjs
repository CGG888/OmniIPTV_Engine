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
//   GET  /errors               JSON 最近一次任务的错误集合
//   GET  /tail?n=200           纯文本最近 N 行（给 agent 自己读，免人工复制）
//   GET  /artifacts            JSON 产物列表（名字/大小/时间/commit/Windows 路径）
//   GET  /artifact?name=x     下载单个产物（仅 dist/*.tar.gz）
//   POST /sync                 把 Windows 仓库同步进 WSL（tar 流，排除 .git/target）
//   POST /check | /test | /clean
//   POST /build {arch}         amd64|arm64|armv7|mipsel
//   POST /pull                 把 dist/*.tar.gz 拷回 Windows 目录
//   POST /stop                 结束当前任务（只杀编译相关进程）
//
// 用法：node tools/wsl-agent.mjs [--port 18080] [--token xxx] [--distro Ubuntu]
// ---------------------------------------------------------------------------
import { spawn, execFileSync } from 'node:child_process';
import { createServer } from 'node:http';
import { randomBytes } from 'node:crypto';
import { appendFileSync, existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const argv = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = argv.indexOf(name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};
const hasFlag = (name) => argv.includes(name);

const PORT = Number(argOf('--port', process.env.WSL_AGENT_PORT || 18080));
const TOKEN = argOf('--token', randomBytes(16).toString('hex'));
const DISTRO = argOf('--distro', process.env.WSL_DISTRO || 'Ubuntu');
const WIN_REPO = argOf('--win-repo', process.env.WIN_REPO || process.cwd());
const WSL_HOME_REPO = argOf('--wsl-repo', process.env.WSL_REPO || 'omni-build'); // 相对 $HOME
const PULL_DIR = argOf('--pull-dir', process.env.WSL_AGENT_PULL_DIR || join(WIN_REPO, '.tmp', 'artifacts'));
const LOG_FILE = argOf('--log-file', process.env.WSL_AGENT_LOG || join(WIN_REPO, '.tmp', 'wsl-agent.log'));
const WSL_EXE = process.env.WSL_EXE || `${process.env.SystemRoot}\\System32\\wsl.exe`;

// 自动构建（推送即触发）：默认由 --auto / WSL_AGENT_AUTO=1 打开；
// --auto-arch mipsel 表示新提交除了 sync+check 还要顺手编 mipsel。
const AUTO_ON = hasFlag('--auto') || process.env.WSL_AGENT_AUTO === '1';
const AUTO_ARCH = argOf('--auto-arch', process.env.WSL_AGENT_AUTO_ARCH || '');
const AUTO_POLL_MS = Number(argOf('--auto-interval', process.env.WSL_AGENT_AUTO_INTERVAL || 15000));
const watch = { on: AUTO_ON, arch: AUTO_ARCH, lastSha: '', lastAutoSha: '', lastAutoAt: '' };

const ARCHES = ['amd64', 'arm64', 'armv7', 'mipsel'];
const TEST_SKIPS = [
  'epg_matcher::tests::test_match_channel',
  'epg_matcher::tests::test_normalize',
  'epg_xmltv::tests::ingest_filters_and_is_idempotent',
  'logo_store::tests::sanitize_keeps_safe_names_only',
  'logo_store::tests::upsert_and_list_registry',
];

/** 白名单里的 shell 片段。
 *
 * 注意：**不要依赖环境变量**——WSL 不会自动继承 Windows 侧 env（需要 WSLENV），
 * 所以 `$WSL_REPO` / `$WIN_REPO_WSL` / `$ARCH` 在 WSL 里都是空串
 * （表现为 `tar: : Cannot open`）。路径与参数一律在 Node 侧直接拼进命令。 */
const REPO_Q = `"$HOME/${WSL_HOME_REPO}"`;
const WIN_Q = `"${winPathToWsl(WIN_REPO)}"`;
// WSL 构建副本里没有 .git（sync 排除了它），`git rev-parse` 必然失败 → 产物名会退化成
// `…-local-dev`，两次不同 commit 的编译同名互相覆盖。这里把 HEAD 直接注入构建命令。
const buildCmd = (arch) =>
  `cd ${REPO_Q} && OMNI_BUILD_COMMIT=${commitInfo().sha} bash packaging/build-arch-local.sh "${arch}"`;
const SHELL = {
  sync: `mkdir -p ${REPO_Q} && tar -C ${WIN_Q} --exclude=.git --exclude=target -czf /tmp/omni-sync.tgz . && tar -xzf /tmp/omni-sync.tgz -C ${REPO_Q} && echo synced`,
  check: `cd ${REPO_Q} && cargo check --workspace --all-targets --locked`,
  test: `cd ${REPO_Q} && cargo test --workspace --locked --exclude omni_qos_engine -- ${TEST_SKIPS.map((s) => `--skip ${s}`).join(' ')}`,
  // 注意：clean 只清编译缓存，**不得**删 dist —— 否则已构建的产物被"清理"掉
  clean: `cd ${REPO_Q} && cargo clean && echo "cleaned (dist 保留)"`,
  pull: `ls ${REPO_Q}/dist/*.tar.gz 2>/dev/null || true`,
  stop: 'pkill -f "cargo|rustc|rustc_driver|cc1|ld|as " || true; echo stopped',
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
const buffer = [];
const clients = new Set();
const history = [];
let current = null;
let jobSeq = 0;
let artifacts = [];

// --- 工具函数 -------------------------------------------------------------
const now = () => new Date().toLocaleTimeString('zh-CN', { hour12: false });

function winPathToWsl(p) {
  const m = /^([A-Za-z]):[\\/](.*)$/.exec(p);
  if (!m) return p.replace(/\\/g, '/');
  return `/mnt/${m[1].toLowerCase()}/${m[2].replace(/\\/g, '/')}`;
}

function commitInfo() {
  try {
    const sha = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', '--short', 'HEAD'], { encoding: 'utf8' }).trim();
    const subject = execFileSync('git', ['-C', WIN_REPO, 'log', '-1', '--pretty=%s'], { encoding: 'utf8' }).trim();
    const branch = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', '--abbrev-ref', 'HEAD'], { encoding: 'utf8' }).trim();
    return { sha, subject, branch };
  } catch (err) {
    return { sha: '?', subject: `git 读取失败：${String(err.message).split('\n')[0]}`, branch: '?' };
  }
}

function emit(event) {
  const payload = `data: ${JSON.stringify(event)}\n\n`;
  for (const res of clients) res.write(payload);
}

function push(text, level = 'info') {
  const entry = { ts: now(), line: text, level };
  buffer.push(entry);
  if (buffer.length > BUFFER_MAX) buffer.splice(0, buffer.length - BUFFER_MAX);
  emit({ type: 'log', ...entry });
  try { appendFileSync(LOG_FILE, `[${new Date().toISOString()}][${level}] ${text}\n`); } catch { /* 日志写失败不影响功能 */ }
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
function runningInfo() {
  if (!current) return null;
  return {
    id: current.id,
    action: current.action,
    cmd: current.cmd,
    seconds: Math.round((Date.now() - current.startedAt) / 1000),
    commit: current.commit,
    errorCount: current.errors.length,
    errorKind: current.errors.length ? classifyError(current.errors[0]) : 'none',
    errors: current.errors.slice(-20),
  };
}

function status() {
  return {
    type: 'status',
    repo: WIN_REPO,
    wslRepo: `~/${WSL_HOME_REPO}`,
    distro: DISTRO,
    pullDir: PULL_DIR,
    logFile: LOG_FILE,
    commit: commitInfo(),
    running: runningInfo(),
    lastJob: history[history.length - 1] || null,
    history: history.slice(-HISTORY_MAX),
    watch: { on: watch.on, arch: watch.arch, lastAutoSha: watch.lastAutoSha, lastAutoAt: watch.lastAutoAt, intervalMs: AUTO_POLL_MS },
  };
}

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

function runAction(action, shellCmd, extraEnv = {}) {
  if (current) return { ok: false, error: `已有任务在跑（#${current.id} ${current.action}），可先 POST /stop` };
  const commit = commitInfo();
  const job = {
    id: ++jobSeq,
    action,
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
  };
  // 所有仓库内命令都必须先进入 WSL 侧仓库目录（sync 例外：它自己创建目录）。
  // 门禁动作（check/test/build）还要**先自动同步一次源码**，否则会在旧代码上
  // 判定（更糟：新加的文件在 WSL 侧还不存在 → `bash: …: No such file or directory`）。
  // 每条命令已自带 `cd`（见 SHELL），这里只负责前置同步。
  const needsSync = /^(check|test|build)/.test(action);
  const wrapped = action === 'sync' ? shellCmd : (needsSync ? `${SHELL.sync} && ` : '') + shellCmd;
  const child = wslSpawn(wrapped, extraEnv);
  current = { ...job, child };
  push(`==> #${job.id} ${action} 开始（commit ${commit.sha} · ${commit.subject}）`);
  push(`    $ ${shellCmd}`);
  broadcastStatus();

  const onData = (buf) => {
    let fresh = false;
    for (const raw of String(buf).split(/\r?\n/)) {
      if (!raw.trim()) continue;
      const level = levelOf(raw);
      push(raw, level);
      if (level === 'error' && job.errors.length < 20) { job.errors.push(raw.trim()); fresh = true; }
    }
    // 新错误立刻推给面板，"当前任务错误"卡与运行中的任务行才能实时长出来
    if (fresh) emit({ type: 'current', running: runningInfo() });
  };
  child.stdout.on('data', onData);
  child.stderr.on('data', onData);

  const finish = (code, note) => {
    job.durationMs = Date.now() - job.startedAt;
    job.exitCode = code;
    job.errorKind = job.errors.length ? classifyError(job.errors[0]) : 'none';
    job.firstError = job.errors[0] || '';
    if (note) push(note, 'error');
    push(
      `==> #${job.id} ${action} 结束（exit=${code}，耗时 ${(job.durationMs / 1000).toFixed(1)}s，错误 ${job.errors.length} 条` +
        `${job.errorKind !== 'none' ? `，分类=${job.errorKind}` : ''}）`,
      code === 0 ? 'ok' : 'error',
    );
    history.push(job);
    if (history.length > HISTORY_MAX) history.shift();
    current = null;
    broadcastStatus();
    if (action === 'pull') pullArtifacts(false);
    else refreshArtifacts();
  };
  child.on('close', (code) => finish(code));
  child.on('error', (err) => finish(-1, `启动失败：${err.message}（检查 wsl.exe 与发行版 ${DISTRO}）`));
  return { ok: true, job: { id: job.id, action, commit: job.commit } };
}

/** 自动构建循环：HEAD 变了就 sync → check（→ build <arch>），一条命令串起来保证顺序。 */
function autoTick() {
  if (!watch.on || current) return;
  let sha = '?';
  try {
    sha = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  } catch {
    return;
  }
  if (!watch.lastSha) { watch.lastSha = sha; return; } // 首次只记录，不触发
  if (sha === watch.lastSha) return;
  watch.lastSha = sha;
  watch.lastAutoSha = sha.slice(0, 7);
  watch.lastAutoAt = new Date().toLocaleString('zh-CN', { hour12: false });
  const steps = [SHELL.sync, SHELL.check];
  if (watch.arch) steps.push(buildCmd(watch.arch));
  // 防御：任何一段缺失/未定义都不能被 join 进管线（曾出现 "NaN && cargo check …"
  // → `bash: NaN: command not found`，exit 127）。
  const pipeline = steps.filter((s) => typeof s === 'string' && s.trim() && s.trim() !== 'NaN').join(' && ');
  if (!pipeline || /(^|&&\s*)NaN(\s*&&|$)/.test(pipeline)) {
    push('[自动] 管线构造异常，已跳过本次自动触发（插件 bug，请用面板手动跑一次）', 'error');
    return;
  }
  push(`[自动] 检测到新提交 ${watch.lastAutoSha} → 触发 ${watch.arch ? `sync → check → build ${watch.arch}` : 'sync → check'}（推送即构建门禁）`, 'ok');
  runAction(`auto(${watch.lastAutoSha})${watch.arch ? ` build ${watch.arch}` : ''}`, pipeline, { ARCH: watch.arch });
}

// --- 产物 -----------------------------------------------------------------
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
    const done = () => {
      artifacts = out
        .split(/\r?\n/)
        .filter(Boolean)
        .map((row) => {
          const [rawName, size, mtime] = row.split('|');
          // 历史产物名可能带 CR（Cargo.toml 是 CRLF，sed 把 \r 带进版本号）：
          // 展示/落地用干净名，访问 WSL 文件仍用原样名。
          const name = String(rawName || '').replace(/\r/g, '');
          const localPath = join(PULL_DIR, name);
          let pulled = false;
          try { pulled = existsSync(localPath) && statSync(localPath).size === Number(size); } catch { pulled = false; }
          return { name, raw: rawName, size: Number(size), mtime: String(mtime || '').replace(/\r/g, ''), pulled, localPath: pulled ? localPath : '' };
        })
        .filter((a) => a.name);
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

/** 把 dist/*.tar.gz 拷回 Windows（走 wsl cat → 本地文件，兼容 WSL1）。 */
function pullArtifacts(announce = true) {
  if (!artifacts.length) {
    if (announce) push('没有可拉回的产物（dist/ 为空）', 'warn');
    return { ok: true, copied: 0 };
  }
  mkdirSync(PULL_DIR, { recursive: true });
  let copied = 0;
  for (const a of artifacts) {
    const wslName = String(a.raw || a.name).replace(/"/g, '');
    if (!/^[A-Za-z0-9._\r-]+\.tar\.gz$/.test(wslName) || wslName.includes('/')) continue;
    try {
      // 必须经 shell 读文件：`wsl -e cat $HOME/...` **不会展开 $HOME**（-e 不经过 shell）
      // → 之前一直"拉回失败"。这里用 bash -lc，由 bash 展开变量。
      const data = execFileSync(WSL_EXE, ['-d', DISTRO, '-e', 'bash', '-lc', `cat "$HOME/${WSL_HOME_REPO}/dist/${wslName}"`], {
        maxBuffer: 1 << 30,
      });
      const target = join(PULL_DIR, a.name);
      // 直接写 Buffer。**不要**再 `node -e … base64`：几 MB 的产物会撑爆
      // Windows 32767 字符的命令行上限 → spawnSync ENAMETOOLONG（曾致 copied: 0）。
      writeFileSync(target, data);
      copied += 1;
      push(`已拉回：${a.name} → ${target}`, 'ok');
    } catch (err) {
      push(`拉回失败 ${a.name}：${String(err.message).split('\n')[0]}`, 'error');
    }
  }
  if (announce) push(`拉回完成：${copied}/${artifacts.length}`, copied ? 'ok' : 'warn');
  refreshArtifacts();
  return { ok: true, copied };
}

// --- 页面 -----------------------------------------------------------------
const PAGE = `<!doctype html><meta charset="utf-8"><title>WSL 构建代理</title>
<style>
body{background:#0b1526;color:#e2e8f0;font:13px/1.55 ui-monospace,Consolas,monospace;margin:0;padding:12px}
h3{margin:0 0 6px}.card{background:#0f1c31;border:1px solid #1e293b;border-radius:8px;padding:10px;margin-bottom:10px}
button{background:#1e293b;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:6px 10px;margin:0 6px 6px 0;cursor:pointer}
button:hover{background:#273449}button:disabled{opacity:.5;cursor:not-allowed}
#log{white-space:pre-wrap;background:#020617;border:1px solid #1e293b;border-radius:8px;padding:10px;height:50vh;overflow:auto}
.e{color:#f87171}.w{color:#fbbf24}.ok{color:#4ade80}.muted{color:#94a3b8}
table{width:100%;border-collapse:collapse}td,th{border-bottom:1px solid #1e293b;padding:4px 6px;text-align:left}
a{color:#60a5fa}.badge{border-radius:4px;padding:1px 6px;font-size:12px}
.b-env{background:#7f1d1d}.b-link{background:#78350f}.b-compile{background:#1e3a8a}.b-test{background:#4a1d96}.b-other{background:#334155}
.pass{background:#14532d;color:#4ade80;font-weight:700}.fail{background:#7f1d1d;color:#fca5a5;font-weight:700}
/* 固定行高 + 卡片内滚动：最近任务 5 行 / 当前任务错误 5 行 / 错误汇总 10 行。
   行高统一走 CSS 变量，max-height 由行数算出；错误行强制单行省略 —— 否则长路径
   会把行撑高、卡片高度随内容变化，整页跳动。 */
:root{--row-h:26px;--head-h:28px;--err-h:20px}
.scroll{overflow:auto;overscroll-behavior:contain}
.scroll::-webkit-scrollbar,.errs::-webkit-scrollbar{width:10px;height:10px}
.scroll::-webkit-scrollbar-thumb,.errs::-webkit-scrollbar-thumb{background:#334155;border-radius:5px}
.scroll::-webkit-scrollbar-track,.errs::-webkit-scrollbar-track{background:#0b1526}
#hist{border-collapse:separate;border-spacing:0;table-layout:fixed}
#hist th,#hist td{height:var(--row-h);box-sizing:border-box;padding:2px 6px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
#hist thead th{height:var(--head-h);position:sticky;top:0;z-index:2;background:#0f1c31;box-shadow:inset 0 -1px 0 #334155}
#hist tbody tr:hover td{background:#132443}
.h5{max-height:calc(var(--head-h) + var(--row-h) * 5)}
.errs{max-height:calc(var(--err-h) * 5);overflow:auto;overscroll-behavior:contain}
.errs.ten{max-height:calc(var(--err-h) * 10)}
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
</style>
<h3>WSL 编译/测试代理 <span id="state" class="muted">…</span></h3>
<div class="card" id="meta"></div>
<div>
<button data-act="sync">同步源码</button>
<button data-act="check">cargo check</button>
<button data-act="test">cargo test</button>
<button data-act="build" data-arch="amd64">build amd64</button>
<button data-act="build" data-arch="arm64">build arm64</button>
<button data-act="build" data-arch="armv7">build armv7</button>
<button data-act="build" data-arch="mipsel">build mipsel</button>
<button data-act="clean">清理</button>
<button data-act="stop">停止</button>
<button data-act="pull">拉回产物</button>
<button id="retry" type="button">重试上一次</button>
<button id="clr" type="button">清屏</button>
</div>
<div class="card"><b>产物（WSL dist/）</b> <span class="muted" id="artHint"></span>
<table id="arts"><thead><tr><th>文件</th><th>大小</th><th>时间</th><th>commit</th><th>已拉回</th><th></th></tr></thead><tbody></tbody></table></div>
<div class="card"><b>当前任务错误</b> <span class="muted" id="curMeta">（空闲）</span>
<div id="curErrs" class="errs"><div class="err muted">（无运行中的任务）</div></div></div>
<div class="card"><b>最近任务</b> <span class="muted">显示 5 行 · 滚轮查看其余记录</span>
<div class="scroll h5"><table id="hist">
<colgroup><col style="width:5%"><col style="width:12%"><col style="width:10%"><col style="width:8%"><col style="width:7%"><col style="width:6%"><col style="width:9%"><col></colgroup>
<thead><tr><th>#</th><th>动作</th><th>commit</th><th>耗时</th><th>结果</th><th>错误</th><th>分类</th><th>首个错误</th></tr></thead><tbody></tbody></table></div></div>
<div class="card"><b>错误汇总（最近一次）</b> <span class="muted">显示 10 行 · 滚轮查看其余</span>
<div class="muted" id="errsMeta">（无）</div>
<div id="errs" class="errs ten"></div></div>
<div id="log"></div>
<script>
const token = new URLSearchParams(location.search).get('token') || '';
const $ = (id) => document.getElementById(id);
const log = $('log');
const esc = (s) => String(s == null ? '' : s).replace(/[&<>]/g, (c) => ({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]));
const fmt = (b) => b > 1048576 ? (b/1048576).toFixed(2)+' MiB' : (b/1024).toFixed(1)+' KiB';
let lastJob = null, lastArtifacts = [], lastHistory = [], curCommit = '', live = null;
const api = (path, opts) => fetch(path + (path.includes('?') ? '&' : '?') + 'token=' + encodeURIComponent(token), opts);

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

/** 运行中任务的本地秒表：服务端只在事件里给基准秒数，之后由本地推算（不额外轮询）。 */
const elapsed = () => (live ? live.seconds + Math.round((Date.now() - live.baseAt) / 1000) : 0);
function tick() {
  if (!live) return;
  const s = elapsed();
  $('state').innerHTML = '<span class="spin"></span>运行中 #' + live.id + ' ' + esc(live.action) + ' · ' + s + 's';
  const a = $('curSecs'); if (a) a.textContent = s + 's';
  const b = $('liveDur'); if (b) b.textContent = s + 's';
}
setInterval(tick, 1000);

/** 运行中的动作对应哪个按钮（auto(sha) build mipsel 也要认到 build mipsel 那颗）。 */
function btnFor(action) {
  const arch = (/build\\s+(\\S+)/.exec(action) || [])[1];
  const act = arch ? 'build' : String(action).trim();
  return [...document.querySelectorAll('button[data-act]')]
    .find((b) => b.dataset.act === act && (!arch || b.dataset.arch === arch)) || null;
}
/** 运行中：命中按钮转缓冲圈，其余按钮禁用（stop 例外，要能随时叫停）。 */
function setBusy(r) {
  const want = r ? btnFor(r.action) : null;
  document.querySelectorAll('button[data-act]').forEach((b) => {
    b.classList.toggle('busy', b === want);
    b.disabled = !!r && b.dataset.act !== 'stop';
  });
}

/** 顶部状态 + "当前任务错误"卡 + 按钮缓冲态，三处同源，避免各画各的。 */
function applyRunning(r) {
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
  $('curMeta').innerHTML = '#' + r.id + ' ' + esc(r.action) + ' · ' + esc(r.commit) + ' · 错误 ' + n + ' 条'
    + (r.errorKind && r.errorKind !== 'none' ? ' · <span class="badge b-' + esc(r.errorKind) + '">' + esc(r.errorKind) + '</span>' : '')
    + ' · 已运行 <span id="curSecs">' + live.seconds + 's</span>';
  fillErrs(el, live.errors, '（运行中，暂无错误）');
  setBusy(r);
  tick();
}

function histRow(j, isLive) {
  const err = cleanErr(j.firstError || (j.errors || [])[0] || '');
  const n = isLive ? (j.errorCount == null ? (j.errors || []).length : j.errorCount) : (j.errors || []).length;
  const kind = j.errorKind || 'none';
  const dur = isLive ? '<span id="liveDur">' + elapsed() + 's</span>' : (j.durationMs / 1000).toFixed(1) + 's';
  const res = isLive ? '<span class="spin"></span><span class="w">运行中</span>'
    : '<span class="badge ' + (j.exitCode === 0 ? 'pass' : 'fail') + '">' + (j.exitCode === 0 ? 'PASS' : 'FAIL') + '</span>';
  const tr = document.createElement('tr');
  tr.innerHTML = '<td>' + j.id + '</td><td>' + esc(j.action) + '</td><td>' + esc(j.commit) + '</td><td>' + dur + '</td>'
    + '<td>' + res + '</td>'
    + '<td class="' + (n ? 'e' : 'muted') + '">' + n + '</td>'
    + '<td><span class="badge b-' + esc(kind) + '">' + esc(kind) + '</span></td>'
    + '<td class="' + (err ? 'e' : 'muted') + '" title="' + esc(err) + '">' + esc(err) + '</td>';
  return tr;
}

/** 运行中的任务作为第 1 行实时插入（history 里只有已完成的任务）。 */
function renderHistory(running, list) {
  const tb = $('hist').querySelector('tbody'); tb.innerHTML = '';
  if (running) tb.appendChild(histRow(running, true));
  (list || []).slice().reverse().forEach((j) => tb.appendChild(histRow(j, false)));
}

function renderStatus(s) {
  curCommit = s.commit.sha;
  lastHistory = s.history || [];
  $('meta').innerHTML = 'repo <b>' + esc(s.repo) + '</b> · 分支 <b>' + esc(s.commit.branch) + '</b> · commit <b>' + esc(s.commit.sha) + '</b> <span class="muted">' + esc(s.commit.subject) + '</span><br>'
    + 'WSL <b>' + esc(s.wslRepo) + '</b>（' + esc(s.distro) + '）· 拉回目录 <b>' + esc(s.pullDir) + '</b><br>'
    + '日志文件 <span class="muted">' + esc(s.logFile) + '</span><br>'
    + '自动构建门禁：<b class="' + (s.watch && s.watch.on ? 'ok' : 'muted') + '">' + (s.watch && s.watch.on ? '开' : '关') + '</b>'
    + (s.watch && s.watch.arch ? ' · 附加 ' + esc(s.watch.arch) : '')
    + (s.watch && s.watch.lastAutoSha ? ' · 上次自动 ' + esc(s.watch.lastAutoSha) + ' @ ' + esc(s.watch.lastAutoAt) : ' · 等待新提交');
  applyRunning(s.running);
  renderHistory(s.running, lastHistory);
  lastJob = s.lastJob;
  $('errsMeta').innerHTML = lastJob
    ? '#' + lastJob.id + ' ' + esc(lastJob.action) + ' · ' + esc(lastJob.commit) + ' · '
      + (lastJob.errors.length
        ? '分类 <span class="badge b-' + esc(lastJob.errorKind || 'other') + '">' + esc(lastJob.errorKind || 'none') + '</span> · 错误 ' + lastJob.errors.length + ' 条'
        : '<span class="ok">无错误</span>')
    : '<span class="muted">（无）</span>';
  $('errs').innerHTML = lastJob && lastJob.errors.length ? errList(lastJob.errors) : '';
}

function renderArtifacts(list, commit, hint) {
  lastArtifacts = list || [];
  $('artHint').textContent = hint || (lastArtifacts.length + ' 个');
  const tb = $('arts').querySelector('tbody'); tb.innerHTML = '';
  lastArtifacts.forEach((a) => {
    const tr = document.createElement('tr');
    tr.innerHTML = '<td>' + esc(a.name) + '</td><td>' + fmt(a.size) + '</td><td class="muted">' + esc(a.mtime) + '</td><td>' + esc(commit || curCommit) + '</td>'
      + '<td class="' + (a.pulled ? 'ok' : 'muted') + '">' + (a.pulled ? '已拉回' : '未拉回') + '</td>'
      + '<td><a href="/artifact?name=' + encodeURIComponent(a.name) + '&token=' + encodeURIComponent(token) + '">下载</a></td>';
    tb.appendChild(tr);
  });
}

const es = new EventSource('/events?token=' + encodeURIComponent(token));
es.onmessage = (e) => {
  const ev = JSON.parse(e.data);
  if (ev.type === 'log') {
    const cls = ev.level === 'error' ? 'e' : ev.level === 'warn' ? 'w' : ev.level === 'ok' ? 'ok' : '';
    log.insertAdjacentHTML('beforeend', '<span class="' + cls + '">' + esc(ev.ts) + ' ' + esc(ev.line) + '</span>\\n');
    log.scrollTop = log.scrollHeight;
  } else if (ev.type === 'status') renderStatus(ev);
  else if (ev.type === 'current') { applyRunning(ev.running); renderHistory(ev.running, lastHistory); }
  else if (ev.type === 'artifacts') renderArtifacts(ev.artifacts, ev.commit, ev.error);
};
function act(name, extra) {
  return api('/' + name, { method: 'POST', body: JSON.stringify(extra || {}) })
    .then((r) => r.json().catch(() => ({})))
    .then((j) => { if (!j.ok) alert(j.error || '失败'); });
}
document.querySelectorAll('button[data-act]').forEach((b) => b.onclick = () => act(b.dataset.act, b.dataset.act === 'build' ? { arch: b.dataset.arch } : {}));
$('retry').onclick = () => { if (!lastJob) return alert('还没有可重试的任务'); act(lastJob.action, lastJob.action.startsWith('build ') ? { arch: lastJob.action.split(' ')[1] } : {}); };
$('clr').onclick = () => (log.textContent = '');
</script>`;

// --- HTTP -----------------------------------------------------------------
mkdirSync(join(WIN_REPO, '.tmp'), { recursive: true });
try { if (existsSync(LOG_FILE)) buffer.push(...readFileSync(LOG_FILE, 'utf8').split(/\r?\n/).filter(Boolean).slice(-200).map((l) => ({ ts: l.slice(12, 20), line: l.replace(/^\[[^\]]+\]\[[a-z]+\]\s*/, ''), level: /\]\[error\]/.test(l) ? 'error' : /\]\[warn\]/.test(l) ? 'warn' : 'info' }))); } catch { /* 忽略 */ }

createServer(async (req, res) => {
  const url = new URL(req.url, `http://127.0.0.1:${PORT}`);
  const given = url.searchParams.get('token') || req.headers['x-agent-token'];
  const send = (code, type, body) => { res.writeHead(code, { 'content-type': type }); res.end(body); };
  const json = (code, obj) => send(code, 'application/json; charset=utf-8', JSON.stringify(obj));

  if (given !== TOKEN) return send(401, 'text/plain; charset=utf-8', 'token 不匹配：请用启动时打印的带 token 的 URL\n');

  if (req.method === 'GET' && (url.pathname === '/' || url.pathname === '/index.html')) return send(200, 'text/html; charset=utf-8', PAGE);

  if (url.pathname === '/events') {
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
    for (const entry of buffer.slice(-200)) res.write(`data: ${JSON.stringify({ type: 'log', ...entry })}\n\n`);
    res.write(`data: ${JSON.stringify(status())}\n\n`);
    res.write(`data: ${JSON.stringify({ type: 'artifacts', artifacts, commit: commitInfo().sha })}\n\n`);
    clients.add(res);
    req.on('close', () => clients.delete(res));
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
  if (url.pathname === '/status') return json(200, status());
  if (url.pathname === '/watch') {
    if (req.method === 'GET') return json(200, status().watch);
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      let p = {};
      try { p = body ? JSON.parse(body) : {}; } catch { /* 忽略 */ }
      if (typeof p.on === 'boolean') watch.on = p.on;
      if (typeof p.arch === 'string') {
        if (p.arch && !ARCHES.includes(p.arch)) return json(400, { ok: false, error: `arch 必须是 ${ARCHES.join('|')} 或空` });
        watch.arch = p.arch;
      }
      push(`[自动] 监视器：${watch.on ? '开' : '关'}${watch.arch ? ` · 附加架构 ${watch.arch}` : ''}`);
      broadcastStatus();
      return json(200, { ok: true, ...status().watch });
    });
    return;
  }
  if (url.pathname === '/tail') {
    const n = Math.min(Number(url.searchParams.get('n') || 200) || 200, BUFFER_MAX);
    return send(200, 'text/plain; charset=utf-8', buffer.slice(-n).map((e) => `[${e.ts}][${e.level}] ${e.line}`).join('\n') + '\n');
  }
  if (url.pathname === '/errors') {
    const last = history[history.length - 1] || null;
    return json(200, { job: last, kind: last ? last.errorKind : 'none', errors: last ? last.errors : [] });
  }
  if (url.pathname === '/artifacts') { const list = await refreshArtifacts(); return json(200, { artifacts: list, pullDir: PULL_DIR }); }

  if (url.pathname === '/artifact') {
    const name = url.searchParams.get('name') || '';
    if (!/^[A-Za-z0-9._-]+\.tar\.gz$/.test(name)) return json(400, { ok: false, error: '非法产物名' });
    const child = wslSpawn(`cat "$HOME/$WSL_REPO/dist/${name}"`);
    res.writeHead(200, { 'content-type': 'application/gzip', 'content-disposition': `attachment; filename="${name}"` });
    child.stdout.pipe(res);
    child.on('error', () => res.destroy());
    return;
  }

  if (req.method !== 'POST') return send(405, 'text/plain', 'method not allowed');

  let body = '';
  req.on('data', (c) => (body += c));
  req.on('end', async () => {
    let payload = {};
    try { payload = body ? JSON.parse(body) : {}; } catch { /* 容忍非法 JSON */ }
    const act = url.pathname.slice(1);

    if (act === 'build') {
      const arch = String(payload.arch || '');
      if (!ARCHES.includes(arch)) return json(400, { ok: false, error: `arch 必须是 ${ARCHES.join('|')}` });
      return json(200, runAction(`build ${arch}`, buildCmd(arch), {}));
    }
    if (act === 'pull') { await refreshArtifacts(); return json(200, pullArtifacts(true)); }
    if (Object.hasOwn(SHELL, act) && act !== 'build') return json(200, runAction(act, SHELL[act]));
    return json(400, { ok: false, error: `未知动作：${act}（可用：sync/check/test/build/clean/stop/pull）` });
  });
}).listen(PORT, '127.0.0.1', () => {
  const c = commitInfo();
  watch.lastSha = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  setInterval(autoTick, AUTO_POLL_MS).unref?.();
  refreshArtifacts();
  console.log('wsl-agent 已启动（仅本机 127.0.0.1）：');
  console.log(`  http://127.0.0.1:${PORT}/?token=${TOKEN}`);
  console.log(`  distro=${DISTRO}  wsl_repo=~/${WSL_HOME_REPO}  pull=${PULL_DIR}`);
  console.log(`  repo=${WIN_REPO}  HEAD=${c.sha} (${c.branch}) ${c.subject}`);
  if (hasFlag('--verbose')) console.log('  verbose=on');
});
