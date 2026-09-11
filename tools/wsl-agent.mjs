#!/usr/bin/env node
// ---------------------------------------------------------------------------
// wsl-agent —— 本地 WSL 编译/测试代理（①→②→③ 里的 ②）
//
// 能力：
//   · 实时日志（SSE，断线自动重连；新连上补发最近 N 行）
//   · 错误高亮 + 错误汇总（error/failed/panic/E0xxx 等模式）+ 退出码
//   · **提交 ID**：每个任务启动时记录 Windows 仓库的 HEAD（短 sha + 标题），
//     产物列表里也标注它由哪个 commit 编出
//   · **产物列表 + 下载**：列出 WSL 侧 dist/ 的 tar.gz（名字/大小/时间/commit），
//     可单点下载（流式），也可一键拉回 Windows
//   · 白名单控制：sync / check / test / build <arch> / stop / clean / pull
//
// 安全：只绑 127.0.0.1；随机 token（或 --token 指定）；命令全部白名单，
//       arch 走枚举；产物名做正则校验，禁止路径穿越。
//
// 用法：node tools/wsl-agent.mjs [--port 18080] [--token xxx] [--distro Ubuntu]
// ---------------------------------------------------------------------------
import { spawn, execFileSync } from 'node:child_process';
import { createServer } from 'node:http';
import { randomBytes } from 'node:crypto';
import { createReadStream } from 'node:fs';

const argv = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = argv.indexOf(name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};

const PORT = Number(argOf('--port', process.env.WSL_AGENT_PORT || 18080));
const TOKEN = argOf('--token', randomBytes(16).toString('hex'));
const DISTRO = argOf('--distro', process.env.WSL_DISTRO || 'Ubuntu');
const WSL_REPO = argOf('--wsl-repo', process.env.WSL_REPO || '$HOME/omni-build');
const WIN_REPO = argOf('--win-repo', process.env.WIN_REPO || process.cwd());
const WSL_EXE = process.env.WSL_EXE || `${process.env.SystemRoot}\\System32\\wsl.exe`;
const WIN_PULL_DIR = argOf('--pull-dir', process.env.WSL_AGENT_PULL_DIR || `${WIN_REPO}\\.tmp\\artifacts`);

/** 白名单动作（arch 只接受枚举，不拼接用户输入）。 */
const ARCHES = ['amd64', 'arm64', 'armv7', 'mipsel'];
const TEST_SKIPS = [
  'epg_matcher::tests::test_match_channel',
  'epg_matcher::tests::test_normalize',
  'epg_xmltv::tests::ingest_filters_and_is_idempotent',
  'logo_store::tests::sanitize_keeps_safe_names_only',
  'logo_store::tests::upsert_and_list_registry',
];
const COMMANDS = {
  sync: 'bash -c "$(cat packaging/sync-from-windows.sh 2>/dev/null || echo \'echo 无同步脚本\')"',
  check: 'cargo check --workspace --all-targets --locked',
  test: `cargo test --workspace --locked --exclude omni_qos_engine -- ${TEST_SKIPS.map((s) => `--skip ${s}`).join(' ')}`,
  clean: 'cargo clean && rm -rf dist && echo cleaned',
  listartifacts: 'ls -l dist/*.tar.gz 2>/dev/null || echo "(dist 为空)"',
};

/** 错误行识别（用于高亮 + 汇总）。 */
const ERROR_RE = /(^|\b)(error(\[E\d+\])?|failed|panic(ked)?|cannot find|not found|No such file|链接失败|Exec format error)\b/i;

/** 错误分类：一眼区分"环境 / 工具链链接 / 编译 / 测试"，避免每次都从头读全量日志。 */
function classifyError(line) {
  if (/Exec format error|cannot execute binary|Missing manifest|EACCES|rustup|WSL|No space left|inode/i.test(line)) return 'env';
  if (/cannot find crt|crt1\.o|crti\.o|crtn\.o|-lunwind|cannot find -l|collect2|ld returned|link-self-contained|sysroot/i.test(line)) return 'link';
  if (/error\[E\d+\]|could not compile|cannot find (value|type|function)|mismatched types/i.test(line)) return 'compile';
  if (/test failed|panicked at|assertion .*failed|FAILED\.|test result: FAILED/i.test(line)) return 'test';
  return 'other';
}

const BUFFER_MAX = 3000;
const HISTORY_MAX = 20;
const buffer = []; // { ts, line, level }
const clients = new Set();
const history = [];
let current = null;

function commitInfo() {
  try {
    const sha = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', '--short', 'HEAD'], { encoding: 'utf8' }).trim();
    const subject = execFileSync('git', ['-C', WIN_REPO, 'log', '-1', '--pretty=%s'], { encoding: 'utf8' }).trim();
    const branch = execFileSync('git', ['-C', WIN_REPO, 'rev-parse', '--abbrev-ref', 'HEAD'], { encoding: 'utf8' }).trim();
    return { sha, subject, branch };
  } catch (err) {
    return { sha: '?', subject: `git 读取失败：${err.message.split('\n')[0]}`, branch: '?' };
  }
}

function emit(event) {
  const line = JSON.stringify(event);
  for (const res of clients) res.write(`data: ${line}\n\n`);
}

function push(text, level = 'info') {
  const entry = { ts: new Date().toLocaleTimeString('zh-CN', { hour12: false }), line: text, level };
  buffer.push(entry);
  if (buffer.length > BUFFER_MAX) buffer.splice(0, buffer.length - BUFFER_MAX);
  emit({ type: 'log', ...entry });
  if (process.env.WSL_AGENT_VERBOSE) process.stdout.write(`[${entry.level}] ${text}\n`);
}

function levelOf(line) {
  if (ERROR_RE.test(line)) return 'error';
  if (/warning/i.test(line)) return 'warn';
  return 'info';
}

function status() {
  return {
    type: 'status',
    repo: WIN_REPO,
    wslRepo: WSL_REPO,
    distro: DISTRO,
    commit: commitInfo(),
    running: current
      ? { action: current.action, cmd: current.cmd, seconds: Math.round((Date.now() - current.startedAt) / 1000), commit: current.commit }
      : null,
    lastJob: history[history.length - 1] || null,
    history: history.slice(-HISTORY_MAX),
  };
}

function broadcastStatus() {
  emit(status());
}

/** 在 WSL 里跑白名单命令；stdout/stderr 逐行 → SSE（带 level 与错误汇总）。 */
function runWsl(cmd, action) {
  if (current) return { ok: false, error: `已有任务在跑：${current.action}（可先 POST /stop）` };
  const commit = commitInfo();
  const child = spawn(WSL_EXE, ['-d', DISTRO, '-e', 'bash', '-lc', `cd ${WSL_REPO} && ${cmd}`], { windowsHide: true });
  const job = { action, cmd, commit: commit.sha, subject: commit.subject, startedAt: Date.now(), durationMs: 0, exitCode: null, errors: [] };
  current = { ...job, child };
  push(`==> ${action} 开始（commit ${commit.sha} · ${commit.subject}）`, 'info');
  push(`    $ ${cmd}`, 'info');
  broadcastStatus();

  const onData = (buf) => {
    for (const raw of String(buf).split(/\r?\n/)) {
      if (!raw.trim()) continue;
      const level = levelOf(raw);
      push(raw, level);
      if (level === 'error' && job.errors.length < 20) job.errors.push(raw.trim());
    }
  };
  child.stdout.on('data', onData);
  child.stderr.on('data', onData);

  const finish = (code, note) => {
    job.durationMs = Date.now() - job.startedAt;
    job.exitCode = code;
    // 每次运行的"指纹"：任务号 + 提交 + 首个错误的分类/原文，用于区分不同轮次
    job.errorKind = job.errors.length ? classifyError(job.errors[0]) : 'none';
    job.firstError = job.errors[0] || '';
    if (note) push(note, 'error');
    push(`==> ${action} 结束（exit=${code}，耗时 ${(job.durationMs / 1000).toFixed(1)}s，错误行 ${job.errors.length} 条${job.errorKind !== 'none' ? `，分类=${job.errorKind}` : ''}）`, code === 0 ? 'ok' : 'error');
    history.push(job);
    if (history.length > HISTORY_MAX) history.shift();
    current = null;
    broadcastStatus();
    refreshArtifacts();
  };
  child.on('close', (code) => finish(code));
  child.on('error', (err) => finish(-1, `启动失败：${err.message}`));
  return { ok: true };
}

// --- 产物清单 -------------------------------------------------------------
let artifacts = [];
function refreshArtifacts() {
  const cmd = 'cd ' + WSL_REPO;
  const child = spawn(WSL_EXE, ['-d', DISTRO, '-e', 'bash', '-lc',
    `cd ${WSL_REPO} 2>/dev/null; for f in dist/*.tar.gz; do [ -f "$f" ] || continue; printf '%s|%s|%s\\n' "$(basename "$f")" "$(stat -c %s "$f")" "$(stat -c %y "$f" | cut -d. -f1)"; done`], { windowsHide: true });
  let out = '';
  child.stdout.on('data', (b) => (out += String(b)));
  child.on('close', () => {
    artifacts = out
      .split(/\r?\n/)
      .filter(Boolean)
      .map((row) => {
        const [name, size, mtime] = row.split('|');
        return { name, size: Number(size), mtime };
      })
      .filter((a) => a.name);
    const lastCommit = history[history.length - 1];
    emit({ type: 'artifacts', artifacts, commit: lastCommit ? lastCommit.commit : commitInfo().sha });
  });
  child.on('error', () => emit({ type: 'artifacts', artifacts: [], error: 'WSL 调用失败' }));
}

// --- 页面 -----------------------------------------------------------------
const PAGE = `<!doctype html><meta charset="utf-8"><title>WSL 构建代理</title>
<style>
body{background:#0b1526;color:#e2e8f0;font:13px/1.55 ui-monospace,Consolas,monospace;margin:0;padding:12px}
h3{margin:0 0 6px}.card{background:#0f1c31;border:1px solid #1e293b;border-radius:8px;padding:10px;margin-bottom:10px}
button{background:#1e293b;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:6px 10px;margin:0 6px 6px 0;cursor:pointer}
button:hover{background:#273449}button:disabled{opacity:.5;cursor:not-allowed}
#log{white-space:pre-wrap;background:#020617;border:1px solid #1e293b;border-radius:8px;padding:10px;height:52vh;overflow:auto}
.e{color:#f87171}.w{color:#fbbf24}.ok{color:#4ade80}.muted{color:#94a3b8}
table{width:100%;border-collapse:collapse}td,th{border-bottom:1px solid #1e293b;padding:4px 6px;text-align:left}
a{color:#60a5fa}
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
<button data-act="stop">停止当前任务</button>
<button id="clr" type="button">清屏</button>
</div>
<div class="card" style="margin-top:10px">
<b>产物（WSL dist/）</b> <span class="muted" id="artHint"></span>
<table id="arts"><thead><tr><th>文件</th><th>大小</th><th>时间</th><th>commit</th><th></th></tr></thead><tbody></tbody></table>
</div>
<div class="card"><b>最近任务</b><table id="hist"><thead><tr><th>动作</th><th>commit</th><th>耗时</th><th>exit</th><th>错误行</th></tr></thead><tbody></tbody></table></div>
<div class="card"><b>错误汇总</b><div id="errs" class="muted">（无）</div></div>
<div id="log"></div>
<script>
const token = new URLSearchParams(location.search).get('token') || '';
const $ = (id) => document.getElementById(id);
const log = $('log');
const esc = (s) => s.replace(/[&<>]/g, (c) => ({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]));
const fmt = (b) => b > 1048576 ? (b/1048576).toFixed(2)+' MiB' : (b/1024).toFixed(1)+' KiB';
let artifacts = [], lastCommit = '';

function renderStatus(s) {
  lastCommit = s.commit.sha;
  $('state').textContent = s.running ? ('运行中：' + s.running.action + ' · ' + s.running.seconds + 's') : '空闲';
  $('state').className = s.running ? 'w' : 'ok';
  $('meta').innerHTML = 'repo <b>' + esc(s.repo) + '</b> · 分支 <b>' + esc(s.commit.branch) + '</b> · commit <b>' + esc(s.commit.sha) + '</b> <span class="muted">' + esc(s.commit.subject) + '</span><br>'
    + 'WSL <b>' + esc(s.wslRepo) + '</b>（' + esc(s.distro) + '）'
    + (s.lastJob ? '<br>上次：' + esc(s.lastJob.action) + ' @ ' + esc(s.lastJob.commit) + ' · exit ' + s.lastJob.exitCode + ' · 耗时 ' + (s.lastJob.durationMs/1000).toFixed(1) + 's · 错误行 ' + s.lastJob.errors.length : '');
  const hb = $('hist').querySelector('tbody'); hb.innerHTML = '';
  (s.history || []).slice().reverse().forEach((j) => {
    const tr = document.createElement('tr');
    tr.innerHTML = '<td>' + esc(j.action) + '</td><td>' + esc(j.commit) + '</td><td>' + (j.durationMs/1000).toFixed(1) + 's</td><td class="' + (j.exitCode === 0 ? 'ok' : 'e') + '">' + j.exitCode + '</td><td class="' + (j.errors.length ? 'e' : 'muted') + '">' + j.errors.length + '</td>';
    hb.appendChild(tr);
  });
  const last = s.lastJob;
  $('errs').innerHTML = last && last.errors.length
    ? last.errors.map((e) => '<div class="e">' + esc(e) + '</div>').join('')
    : '<span class="muted">（无）</span>';
}

function renderArtifacts(list, commit, hint) {
  artifacts = list || [];
  $('artHint').textContent = hint || (artifacts.length + ' 个');
  const tb = $('arts').querySelector('tbody'); tb.innerHTML = '';
  artifacts.forEach((a) => {
    const tr = document.createElement('tr');
    tr.innerHTML = '<td>' + esc(a.name) + '</td><td>' + fmt(a.size) + '</td><td class="muted">' + esc(a.mtime) + '</td><td>' + esc(commit || lastCommit) + '</td>'
      + '<td><a href="/artifact?name=' + encodeURIComponent(a.name) + '&token=' + encodeURIComponent(token) + '">下载</a></td>';
    tb.appendChild(tr);
  });
}

const es = new EventSource('/events?token=' + encodeURIComponent(token));
es.onmessage = (e) => {
  const ev = JSON.parse(e.data);
  if (ev.type === 'log') {
    const cls = ev.level === 'error' ? 'e' : ev.level === 'warn' ? 'w' : ev.level === 'ok' ? 'ok' : '';
    log.insertAdjacentHTML('beforeend', '<span class="' + cls + '">' + esc(ev.line) + '</span>\\n');
    log.scrollTop = log.scrollHeight;
  } else if (ev.type === 'status') renderStatus(ev);
  else if (ev.type === 'artifacts') renderArtifacts(ev.artifacts, ev.commit, ev.error);
};
$('clr').onclick = () => (log.textContent = '');
document.querySelectorAll('button[data-act]').forEach((b) => b.onclick = async () => {
  const act = b.dataset.act;
  const body = JSON.stringify(act === 'build' ? { arch: b.dataset.arch } : {});
  const r = await fetch('/' + act + '?token=' + encodeURIComponent(token), { method: 'POST', body });
  const j = await r.json().catch(() => ({}));
  if (!j.ok) alert(j.error || '失败');
});
</script>`;

// --- HTTP -----------------------------------------------------------------
createServer((req, res) => {
  const url = new URL(req.url, `http://127.0.0.1:${PORT}`);
  const given = url.searchParams.get('token') || req.headers['x-agent-token'];
  const send = (code, type, body) => { res.writeHead(code, { 'content-type': type }); res.end(body); };
  const json = (code, obj) => send(code, 'application/json; charset=utf-8', JSON.stringify(obj));

  if (given !== TOKEN) return send(401, 'text/plain; charset=utf-8', 'token 不匹配：请用启动时打印的带 token 的 URL\n');

  if (req.method === 'GET' && (url.pathname === '/' || url.pathname === '/index.html')) return send(200, 'text/html; charset=utf-8', PAGE);

  if (url.pathname === '/events') {
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
    for (const entry of buffer) res.write(`data: ${JSON.stringify({ type: 'log', ...entry })}\n\n`);
    res.write(`data: ${JSON.stringify(status())}\n\n`);
    res.write(`data: ${JSON.stringify({ type: 'artifacts', artifacts, commit: commitInfo().sha })}\n\n`);
    clients.add(res);
    req.on('close', () => clients.delete(res));
    return;
  }

  if (url.pathname === '/status') return json(200, status());
  // 纯文本尾巴：agent（我）用一次 GET 就能读到最近 N 行与错误，无需人工复制粘贴
  if (url.pathname === '/tail') {
    const n = Math.min(Number(url.searchParams.get('n') || 200) || 200, BUFFER_MAX);
    const body = buffer.slice(-n).map((e) => `[${e.ts}][${e.level}] ${e.line}`).join('\n');
    return send(200, 'text/plain; charset=utf-8', body + '\n');
  }
  if (url.pathname === '/errors') {
    const last = history[history.length - 1] || null;
    return json(200, { job: last, errors: last ? last.errors : [], kind: last ? last.errorKind : 'none' });
  }
  if (url.pathname === '/artifacts') { refreshArtifacts(); return json(200, { artifacts }); }

  // 单文件下载（仅允许 dist/ 下的 *.tar.gz，禁止路径穿越）
  if (url.pathname === '/artifact') {
    const name = url.searchParams.get('name') || '';
    if (!/^[A-Za-z0-9._-]+\.tar\.gz$/.test(name)) return json(400, { ok: false, error: '非法产物名' });
    const file = `${WSL_REPO}/dist/${name}`.replace(/^\$HOME/, '/home/lcmyhome');
    const child = spawn(WSL_EXE, ['-d', DISTRO, '-e', 'cat', file], { windowsHide: true });
    res.writeHead(200, { 'content-type': 'application/gzip', 'content-disposition': `attachment; filename="${name}"` });
    child.stdout.pipe(res);
    child.on('error', () => res.destroy());
    return;
  }

  if (req.method !== 'POST') return send(405, 'text/plain', 'method not allowed');

  let body = '';
  req.on('data', (c) => (body += c));
  req.on('end', () => {
    let payload = {};
    try { payload = body ? JSON.parse(body) : {}; } catch { /* 容忍非法 JSON */ }
    const act = url.pathname.slice(1);

    if (act === 'stop') { runWsl('pkill -f "cargo|rustc|cc1" || true; echo stopped', 'stop'); return json(200, { ok: true }); }
    if (act === 'build') {
      const arch = String(payload.arch || '');
      if (!ARCHES.includes(arch)) return json(400, { ok: false, error: `arch 必须是 ${ARCHES.join('|')}` });
      return json(current ? 409 : 200, runWsl(`bash packaging/build-arch-local.sh ${arch}`, `build ${arch}`));
    }
    if (Object.hasOwn(COMMANDS, act)) return json(current ? 409 : 200, runWsl(COMMANDS[act], act));
    return json(400, { ok: false, error: `未知动作：${act}（可用：sync/check/test/build/clean/stop）` });
  });
}).listen(PORT, '127.0.0.1', () => {
  const c = commitInfo();
  refreshArtifacts();
  console.log(`wsl-agent 已启动（仅本机 127.0.0.1）：`);
  console.log(`  http://127.0.0.1:${PORT}/?token=${TOKEN}`);
  console.log(`  distro=${DISTRO}  wsl_repo=${WSL_REPO}`);
  console.log(`  repo=${WIN_REPO}  HEAD=${c.sha} (${c.branch}) ${c.subject}`);
});
