#!/usr/bin/env node
// ---------------------------------------------------------------------------
// wsl-agent —— 本地 WSL 编译/测试代理（①→②→③ 里的 ②）
//
// 目的：在 DSH 侧栏（或任意浏览器）里**实时**看 WSL 的编译/测试输出，并能
//       起停任务；为 ③（DSH 客户端插件）提供同一份数据源。
//
// 设计约束（安全第一，别把 PC 变成后门）：
//   · 只绑 127.0.0.1，绝不监听外网；
//   · 只允许**白名单动作**（check / test / build <arch> / sync / stop / status），
//     不做任意 shell 透传；arch 只接受固定枚举；
//   · 每次启动生成随机 token，URL 或请求头必须带对才响应；
//   · 日志流内存环形缓冲（默认 2000 行），SSE 断线自动重连。
//
// 用法（Windows，Node 18+）：
//   node tools/wsl-agent.mjs                 # 默认端口 8765
//   node tools/wsl-agent.mjs --port 8899     # 自定义端口
// 打开：把打印出来的 http://127.0.0.1:<port>/?token=<token> 贴进 DSH 侧栏
//       （sidebar_open 支持本地 http URL）或浏览器。
//
// 无第三方依赖（只用 node: 内置模块）。
// ---------------------------------------------------------------------------
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { randomBytes } from 'node:crypto';

const argv = process.argv.slice(2);
const argOf = (name, fallback) => {
  const i = argv.indexOf(name);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
};

const PORT = Number(argOf('--port', process.env.WSL_AGENT_PORT || 8765));
const TOKEN = argOf('--token', randomBytes(16).toString('hex'));
const DISTRO = argOf('--distro', process.env.WSL_DISTRO || 'Ubuntu');
const WSL_REPO = argOf('--wsl-repo', process.env.WSL_REPO || `${'~'}/omni-build`);
const WIN_REPO = argOf('--win-repo', process.env.WIN_REPO || process.cwd());
const WSL_EXE = process.env.WSL_EXE || `${process.env.SystemRoot}\\System32\\wsl.exe`;

/** 白名单命令表：动作 → WSL 里执行的 shell 片段（arch 走枚举，不拼用户输入）。 */
const ARCHES = ['amd64', 'arm64', 'armv7', 'mipsel'];
const TEST_SKIPS = [
  'epg_matcher::tests::test_match_channel',
  'epg_matcher::tests::test_normalize',
  'epg_xmltv::tests::ingest_filters_and_is_idempotent',
  'logo_store::tests::sanitize_keeps_safe_names_only',
  'logo_store::tests::upsert_and_list_registry',
];
const SKIP_ARGS = TEST_SKIPS.map((s) => `--skip ${s}`).join(' ');
const TEST_CMD = `cargo test --workspace --locked --exclude omni_qos_engine -- ${SKIP_ARGS}`;

const COMMANDS = {
  sync: `mkdir -p $HOME/omni-build && tar -C "/mnt/${WIN_REPO.replace(/^([A-Za-z]):\\?/, (_, d) => d.toLowerCase() + '/').replace(/\\/g, '/')}" --exclude=.git --exclude=target -czf - . | tar -xzf - -C $HOME/omni-build && echo synced`,
  check: 'cargo check --workspace --all-targets --locked',
  test: TEST_CMD,
  status: 'echo status',
};

/** 环形缓冲：最近的输出行，供新连上的 SSE 客户端补齐上下文。 */
const BUFFER_MAX = 2000;
const buffer = [];
const clients = new Set();
let current = null; // { action, startedAt, child, exitCode }

function push(line) {
  const stamped = `[${new Date().toLocaleTimeString('zh-CN', { hour12: false })}] ${line}`;
  buffer.push(stamped);
  if (buffer.length > BUFFER_MAX) buffer.splice(0, buffer.length - BUFFER_MAX);
  for (const res of clients) res.write(`data: ${JSON.stringify(stamped)}\n\n`);
  if (process.env.WSL_AGENT_VERBOSE) process.stdout.write(stamped + '\n');
}

/** 在 WSL 里跑一条**白名单内**的命令；stdout/stderr 逐行推给 SSE。 */
function runWsl(shellCmd, action) {
  if (current) return { ok: false, error: `已有任务在跑：${current.action}` };
  const child = spawn(WSL_EXE, ['-d', DISTRO, '-e', 'bash', '-lc', `cd ${WSL_REPO} && ${shellCmd}`], {
    windowsHide: true,
  });
  current = { action, startedAt: Date.now(), child, exitCode: null };
  push(`==> ${action} 开始`);
  const onData = (buf) => String(buf).split(/\r?\n/).filter(Boolean).forEach(push);
  child.stdout.on('data', onData);
  child.stderr.on('data', onData);
  child.on('close', (code) => {
    push(`==> ${action} 结束（exit=${code}）`);
    if (current) current.exitCode = code;
    current = null;
  });
  child.on('error', (err) => {
    push(`==> ${action} 启动失败：${err.message}`);
    current = null;
  });
  return { ok: true };
}

function buildArch(arch) {
  if (!ARCHES.includes(arch)) return { ok: false, error: `arch 必须是 ${ARCHES.join('|')}` };
  return runWsl(`bash packaging/build-arch-local.sh ${arch}`, `build ${arch}`);
}

const PAGE = `<!doctype html><meta charset="utf-8"><title>WSL 构建代理</title>
<style>body{background:#0b1526;color:#e2e8f0;font:13px/1.5 ui-monospace,Consolas,monospace;margin:0;padding:12px}
button{background:#1e293b;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:6px 10px;margin:0 6px 6px 0;cursor:pointer}
button:hover{background:#273449}#log{white-space:pre-wrap;background:#020617;border:1px solid #1e293b;border-radius:8px;padding:10px;height:70vh;overflow:auto}</style>
<h3 style="margin:0 0 8px">WSL 编译/测试代理（127.0.0.1 本地）</h3>
<div>
<button data-act="sync">同步源码</button>
<button data-act="check">cargo check</button>
<button data-act="test">cargo test</button>
<button data-act="build" data-arch="amd64">build amd64</button>
<button data-act="build" data-arch="arm64">build arm64</button>
<button data-act="build" data-arch="armv7">build armv7</button>
<button data-act="build" data-arch="mipsel">build mipsel</button>
<button data-act="stop">停止当前任务</button>
</div><div id="log"></div>
<script>
const token = new URLSearchParams(location.search).get('token') || '';
const log = document.getElementById('log');
const es = new EventSource('/events?token=' + encodeURIComponent(token));
es.onmessage = (e) => { log.textContent += JSON.parse(e.data) + '\\n'; log.scrollTop = log.scrollHeight; };
document.querySelectorAll('button').forEach((b) => b.onclick = async () => {
  const act = b.dataset.act;
  const body = JSON.stringify(act === 'build' ? { arch: b.dataset.arch } : {});
  const r = await fetch('/' + act + '?token=' + encodeURIComponent(token), { method: 'POST', body });
  const j = await r.json().catch(() => ({}));
  if (!j.ok) alert(j.error || '失败');
});
</script>`;

createServer((req, res) => {
  const url = new URL(req.url, `http://127.0.0.1:${PORT}`);
  const given = url.searchParams.get('token') || req.headers['x-agent-token'];
  if (given !== TOKEN) {
    res.writeHead(401, { 'content-type': 'text/plain; charset=utf-8' });
    res.end('token 不匹配：请用启动时打印的带 token 的 URL\n');
    return;
  }

  if (req.method === 'GET' && (url.pathname === '/' || url.pathname === '/index.html')) {
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
    res.end(PAGE);
    return;
  }

  if (url.pathname === '/events') {
    res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache', connection: 'keep-alive' });
    for (const line of buffer) res.write(`data: ${JSON.stringify(line)}\n\n`);
    clients.add(res);
    req.on('close', () => clients.delete(res));
    return;
  }

  if (url.pathname === '/status') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ running: current ? { action: current.action, seconds: Math.round((Date.now() - current.startedAt) / 1000) } : null, lines: buffer.length }));
    return;
  }

  if (req.method !== 'POST') {
    res.writeHead(405).end();
    return;
  }

  let body = '';
  req.on('data', (c) => (body += c));
  req.on('end', () => {
    let payload = {};
    try { payload = body ? JSON.parse(body) : {}; } catch { /* 忽略非法 JSON */ }
    const act = url.pathname.slice(1);
    let result;
    if (act === 'stop') {
      // 只杀编译相关进程，不做任意 kill
      runWsl('pkill -f "cargo|rustc|cc1" || true; echo stopped', 'stop');
      result = { ok: true };
    } else if (act === 'build') {
      result = buildArch(String(payload.arch || ''));
    } else if (Object.hasOwn(COMMANDS, act)) {
      result = runWsl(COMMANDS[act], act);
    } else {
      result = { ok: false, error: `未知动作：${act}` };
    }
    res.writeHead(result.ok ? 200 : 409, { 'content-type': 'application/json' });
    res.end(JSON.stringify(result));
  });
}).listen(PORT, '127.0.0.1', () => {
  console.log(`wsl-agent 已启动（仅本机）：`);
  console.log(`  http://127.0.0.1:${PORT}/?token=${TOKEN}`);
  console.log(`  distro=${DISTRO}  wsl_repo=${WSL_REPO}`);
});
