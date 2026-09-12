// ---------------------------------------------------------------------------
// dsh-wsl-agent —— 宿主半（cordis 插件）。
//
// 为什么是宿主插件而不是"每次对话开个后台任务"：DSH 里 `dsh web` 挂载**一棵**插件树，
// 整个 GUI 含全部对话就是**一个 Node 进程**；profile patch 插入的插件行只挂载一次，
// 生命周期 = 该进程。所以这里 spawn 的 wsl-agent 跨全部对话存活，也不随对话结束而消失。
// （换端口再开一个 dsh web 就是另一个进程，会有另一份；这是刻意的边界。）
//
// 两个必须守住的点：
//   1) `patchReload: live` 会在改 profile 补丁时**热重挂插件 fiber 但不重启进程** ——
//      所以 disposer 里必须 terminate() + waitForExit()，否则子进程泄漏/重复派生；
//   2) 本部署的 webserver 开在 0.0.0.0（用户为局域网访问刻意开的），所以自定义路由
//      **必须**自己过信任围栏，否则局域网上的人可以直连这个构建代理。
//      token 由宿主半注入，**不下发给浏览器**。
// ---------------------------------------------------------------------------
import { request as httpRequest } from 'node:http';
import { readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import {
  workspaceKey, derivePort, agentPaths, readLock, pidAlive, checkTrust, spawnSpec, TUNING, TUNING_KEYS,
  agentScriptOf, BUNDLED_AGENT, controlAccess,
  configFileOf, readJsonFile, writeJsonFile, normalizeConfig, migrateConfig, CONFIG_VERSION,
  DEFAULT_ACCEPT_CHECKS, DEFAULT_DEPLOY_HINT, DEFAULT_GH_PROXY, DEFAULT_GH_MIRROR, DEFAULT_GH_CRED_HELPER,
  ensureToken, workspaceReadiness,
} from './host-core.js';

export const name = 'dsh-wsl-agent';
export const inject = ['subprocess', 'webServer'];

const LOG = '[dsh-wsl-agent]';
const RESTART_DELAY_MS = 1500;
const PREFIX = '/wsl-agent';

export function apply(ctx, config = {}) {
  const repoOfPlugin = decodeURIComponent(new URL('../../../', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'));
  /** **顶层全局策略**：这些字段只存一份（设置页顶层），但 agent 是启动时读 argv 的，
   *  所以每条工作区记录里存一份"生效副本"，spawnSpec 用它派生。改值 → 服务重启（见 applyConfig）。 */
  const GLOBALS = ['acceptChecks', 'deployHint', 'gateTest', 'ghMode', 'ghProxy', 'ghMirror', 'ghWslProxy', 'ghCreds', 'ghCredHelper', 'autoPushOnAccept', ...TUNING_KEYS];
  const globalsOf = (c) => Object.fromEntries(GLOBALS.map((f) => [f, c[f]]));
  const defaults = {
    // 默认值 = "没设置过"时的行为：**不自动跑、不出包**。要出包必须显式勾架构。
    // （旧默认 auto=开 / push / mipsel 会让"什么都没设"也变成"每次推送自动打一个包"。）
    wslRepo: 'omni-build', auto: false, trigger: 'commit', autoRef: 'github/main', autoArch: '', nodePath: process.execPath,
    trustedHosts: [], workspaces: [{ name: 'omni-iptv-engine', root: repoOfPlugin }],
    acceptChecks: DEFAULT_ACCEPT_CHECKS, deployHint: DEFAULT_DEPLOY_HINT, gateTest: 'product',
    // GitHub 访问通道（面板可改；保存后重启该工作区服务生效）
    ghMode: 'auto', ghProxy: DEFAULT_GH_PROXY, ghMirror: DEFAULT_GH_MIRROR, ghWslProxy: false,
    // 推送凭据：按仓库的 {source, ref} 表（**只有引用，没有 token 真值**）+ 绑定写到哪个后端
    ghCreds: {}, ghCredHelper: DEFAULT_GH_CRED_HELPER,
    // 验收通过后自动推送（默认开）
    autoPushOnAccept: true,
  };
  // 配置优先级：**面板保存过的值 > profile 里 config 写的值 > 内置默认**。
  // 也就是"打开插件就能设置"，不必去手改 cordis.patch.yml（用户明确要的）。
  const dshHome = process.env.DSH_HOME || join(homedir(), '.dsh');
  const configPath = configFileOf(dshHome);
  const storedRaw = readJsonFile(configPath);
  const stored = storedRaw ? migrateConfig(storedRaw) : null;
  let cfg = normalizeConfig({ ...config, ...(stored || {}) }, defaults);
  if (!cfg.workspaces.length) cfg = normalizeConfig({}, defaults);
  const log = (m) => (ctx.logger?.info ? ctx.logger.info(`${LOG} ${m}`) : console.log(`${LOG} ${m}`));
  const warn = (m) => (ctx.logger?.warn ? ctx.logger.warn(`${LOG} ${m}`) : console.warn(`${LOG} ${m}`));

  const publicConfig = () => ({
    wslRepo: cfg.wslRepo, auto: cfg.auto, trigger: cfg.trigger, autoRef: cfg.autoRef, autoArch: cfg.autoArch,
    trustedHosts: cfg.trustedHosts, workspaces: cfg.workspaces, path: configPath,
    // 控制类路由的局域网开关（默认关）+ 非法配置留痕，供设置页显示
    allowLanControl: cfg.allowLanControl === true,
    wslRepoInvalid: cfg.wslRepoInvalid === true,
    // GitHub 通道地址写坏时的留痕（设置页据此提示"已落回默认值"）
    ghProxyInvalid: cfg.ghProxyInvalid === true,
    ghMirrorInvalid: cfg.ghMirrorInvalid === true,
    rejectedWorkspaces: cfg.rejectedWorkspaces || 0,
    // 顶层全局策略（验收清单/部署提示/test 策略 + 可调运行参数）一起下发，设置页据此渲染
    ...globalsOf(cfg),
    // 每个参数的旗标/默认/范围/文案由 host-core 的 TUNING 提供，设置页不必再抄一遍
    tuning: TUNING,
  });

  /** key → { name, root, handle, lastError }。handle 存在 == 由**本插件**托管的实例。 */
  const registry = new Map();
  for (const w of cfg.workspaces) registry.set(workspaceKey(w.root), { ...w, ...globalsOf(cfg), handle: undefined, lastError: '' });

  const tokenOf = (root) => {
    try { return readFileSync(agentPaths(root).token, 'utf8').trim(); } catch { return ''; }
  };

  /** 该工作区当前是否可用：优先看锁文件（可能是别的实例在跑），否则看自己的 handle。 */
  const statusOf = (rec) => {
    const lock = readLock(rec.root);
    const alive = lock && pidAlive(lock.pid);
    const ready = workspaceReadiness(rec.root);
    return {
      key: workspaceKey(rec.root),
      name: rec.name,
      root: rec.root,
      running: !!alive,
      managed: !!rec.handle,
      port: alive ? lock.port : derivePort(workspaceKey(rec.root)),
      pid: alive ? lock.pid : null,
      startedAt: alive ? lock.startedAt : '',
      auto: !!rec.auto,
      autoRef: rec.autoRef || '',
      autoArch: rec.autoArch || '',
      trigger: rec.trigger || cfg.trigger,
      ready: ready.ok,
      reason: ready.reason,
      // 跑的是包内自带的 agent 还是工作区里那份（插件与 agent 版本必须匹配，混用会出怪问题）
      agentSource: agentScriptOf(rec.root).source,
      lastError: rec.lastError || '',
    };
  };

  function ensure(rec) {
    const key = workspaceKey(rec.root);
    if (rec.handle) return statusOf(rec);
    // ★ 非法配置**明确拒绝启动**（normalizeConfig 已经把坏值换成安全默认并打标记）：
    // 静默用一个"能跑的值"等于把注入尝试吞掉，用户永远不知道自己被改过配置。
    if (cfg.wslRepoInvalid) {
      rec.lastError = 'wslRepo 含非法字符（只允许字母数字与 . _ -，且不能含 ..）：已拒绝启动，请在设置里改正';
      warn(`${rec.name}：${rec.lastError}`);
      return statusOf(rec);
    }
    const lock = readLock(rec.root);
    if (lock && pidAlive(lock.pid)) {
      warn(`${rec.name}：已有实例在跑（pid ${lock.pid}，端口 ${lock.port}），本插件不重复派生`);
      return statusOf(rec);
    }
    // 起之前先确认"这个工作区能不能被托管"，并**自动生成** token ——
    // 面板要"打开就能用"，没跑过 wsl-agent 的工作区不该因为缺 token 文件就起不来。
    const ready = workspaceReadiness(rec.root);
    if (!ready.ok) { rec.lastError = ready.reason; warn(`${rec.name}：${ready.reason}`); return statusOf(rec); }
    const token = ensureToken(rec.root);
    if (!token) { rec.lastError = `无法读写 token 文件：${agentPaths(rec.root).token}`; return statusOf(rec); }
    try {
      rec.handle = ctx.subprocess.spawn(spawnSpec({
        nodePath: cfg.nodePath, script: agentPaths(rec.root).script, repoRoot: rec.root,
        port: derivePort(key), token, wslRepo: rec.wslRepo,
        auto: rec.auto, autoOn: rec.trigger || cfg.trigger, autoRef: rec.autoRef, autoArch: rec.autoArch,
        // 验收清单/部署提示/test 策略 + 可调运行参数 —— 全部来自顶层全局（记录里只是生效副本）
        ...globalsOf(cfg),
      }));
    } catch (err) {
      rec.lastError = `派生失败：${err?.message || err}`;
      warn(`${rec.name}：${rec.lastError}`);
      return statusOf(rec);
    }
    rec.lastError = '';
    log(`${rec.name}：已派生（端口 ${derivePort(key)}，agent=${agentScriptOf(rec.root).source}，托管中）`);
    // 崩溃自愈：done 结算后清掉 handle 再拉起（Unloading 时 disposed 会挡住）
    let disposed = false;
    rec.handle.done.then((outcome) => {
      rec.handle = undefined;
      if (disposed) return;
      warn(`${rec.name}：子进程退出（${JSON.stringify(outcome)}），${RESTART_DELAY_MS}ms 后重启`);
      setTimeout(() => { if (!disposed) ensure(rec); }, RESTART_DELAY_MS).unref?.();
    });
    rec.dispose = () => { disposed = true; };
    return statusOf(rec);
  }

  async function stop(rec) {
    rec.dispose?.();
    const h = rec.handle;
    rec.handle = undefined;
    // ★ 先**优雅停**（agent 自己清进程组 / 落盘 / 释放锁），失败再硬杀。
    // Windows 上 process.kill 的 signal 被忽略、一律 TerminateProcess ⇒ 直接杀等于让 agent 的
    // shutdown() 永不执行：孤儿 cargo 占着 target 锁、锁文件残留、最后一条任务不落盘（审计 A3/P1）。
    const graceful = await gracefulShutdown(rec).catch(() => false);
    if (h) {
      try { h.terminate(); await h.waitForExit(); }
      catch (err) { warn(`${rec.name}：停止时出错 ${err?.message || err}`); }
    }
    // 不是自己托管的实例（例如你手动跑的）也要能停；优雅停成功的就别再发信号了
    const lock = readLock(rec.root);
    if (!graceful && lock && pidAlive(lock.pid)) {
      try { process.kill(lock.pid, 'SIGTERM'); } catch (err) { warn(`${rec.name}：向 pid ${lock.pid} 发信号失败 ${err?.code || err}`); }
    }
    return statusOf(rec);
  }

  /** 请 agent **优雅收尾**：POST /shutdown（带 token）。返回是否被接受。
   *  这是"插件所有停止路径都是硬杀"这条审计发现的正面修法（A3）。 */
  function gracefulShutdown(rec, ms = 5000) {
    const lock = readLock(rec.root);
    if (!lock || !pidAlive(lock.pid)) return Promise.resolve(false);
    const token = tokenOf(rec.root);
    return new Promise((resolve) => {
      let settled = false;
      const fin = (v) => { if (!settled) { settled = true; resolve(v); } };
      const req2 = httpRequest({
        host: '127.0.0.1', port: lock.port, path: '/shutdown', method: 'POST',
        headers: { 'x-agent-token': token, 'content-length': 0 },
      }, (res) => { res.resume(); res.on('end', () => fin(res.statusCode === 200)); });
      const timer = setTimeout(() => { try { req2.destroy(); } catch { /* 忽略 */ } fin(false); }, ms);
      req2.on('error', () => { clearTimeout(timer); fin(false); });
      req2.on('close', () => clearTimeout(timer));
      req2.end();
    });
  }

  const find = (key) => registry.get(String(key || '')) || null;

  function listAll() { return [...registry.values()].map(statusOf); }

  // 旧版落盘的配置升级到 v2 只需**盖版本号**（不替用户改值，见 migrateConfig 注释）。
  // 顺便把"还停在旧行为"这件事说清楚：agent 是启动时读 --auto/--auto-on/--auto-arch 的，
  // 想让新默认生效得改设置（设置页有「恢复默认」），改完 applyConfig 会重启服务。
  if (stored && storedRaw && (Number(storedRaw.configVersion) || 1) < CONFIG_VERSION) {
    const from = Number(storedRaw.configVersion) || 1;
    try { writeJsonFile(configPath, cfg); } catch (err) { warn(`配置升级后写盘失败：${err?.message || err}`); }
    const legacy = [];
    if (cfg.auto) legacy.push('自动门禁=开');
    if (cfg.trigger === 'push') legacy.push('触发=push');
    if (cfg.autoArch) legacy.push('出包=' + cfg.autoArch);
    log(`配置已升级到 v${CONFIG_VERSION}（原 v${from}）。已保存的值一律保留`
      + (legacy.length ? `；当前仍是旧行为：${legacy.join(' / ')}，想让新默认（关 / 本地 commit / 不出包）生效请在设置里改或点「恢复默认」` : ''));
  }

  /** 保存配置：写盘 → 停掉被移除的工作区 → 起新增的。改完立即生效，不用重启 dsh web。 */
  function applyConfig(next) {
    const want = new Map(next.workspaces.map((w) => [workspaceKey(w.root), w]));
    for (const [k, rec] of [...registry]) {
      if (want.has(k)) continue;
      Promise.resolve(stop(rec)).catch(() => {});
      registry.delete(k);
      log(`${rec.name}：已从配置移除，托管实例随之停止`);
    }
    for (const [k, w] of want) {
      const rec = registry.get(k);
      if (rec) {
        // agent 是**启动时**读 --auto-on/--auto-arch 等的：这些设置一变，必须重启才生效，
        // 否则面板显示的是新设置、跑的却是旧方式（用户报的正是这个不一致）。
        // acceptChecks/deployHint/gateTest/运行参数是**顶层全局**设置（记录里存的只是生效副本），
        // 所以拿 next 比 —— 与工作区字段比会永远"不相等"，于是每次保存都白重启一次服务。
        const changed = ['trigger', 'auto', 'autoRef', 'autoArch', 'wslRepo'].filter((f) => String(rec[f]) !== String(w[f]))
          .concat(GLOBALS.filter((f) => String(rec[f]) !== String(next[f])));
        Object.assign(rec, w);
        for (const f of GLOBALS) rec[f] = next[f]; // 记下生效副本，供下次比较
        if (changed.length) {
          log(rec.name + '：派生参数变化（' + changed.join(',') + '）→ 重启服务以生效');
          Promise.resolve(stop(rec)).then(() => ensure(rec)).catch(() => {});
        }
        continue;
      }
      const fresh = { ...w, ...globalsOf(next), handle: undefined, lastError: '' };
      registry.set(k, fresh);
      ensure(fresh);
    }
    cfg = next;
    writeJsonFile(configPath, next);
    log(`配置已保存到 ${configPath}（工作区 ${next.workspaces.length} 个，trustedHosts ${next.trustedHosts.length} 条）`);
  }

  // --- 路由 ---------------------------------------------------------------
  const readBody = (req) => new Promise((resolve) => {
    let b = ''; const cap = 262144;
    req.on('data', (c) => {
      b += c;
      if (b.length > cap) { b = ''; try { req.destroy(); } catch { /* 忽略 */ } }
    });
    req.on('end', () => { try { resolve(b ? JSON.parse(b) : {}); } catch { resolve({}); } });
  });
  const sendJson = (res, code, obj) => {
    const body = JSON.stringify(obj);
    res.writeHead(code, { 'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store', 'content-length': Buffer.byteLength(body) });
    res.end(body);
  };
  /** 包一层：**任何异常都要以可读 JSON 回出去**。
   *  否则 dsh-host-webserver 会把异常统一吞成 400 空体，面板只看到
   *  "Unexpected end of JSON input"，完全不可诊断 —— 我就是这么被绊住的。 */
  async function handle(req, res) {
    try {
      return await routeRequest(req, res);
    } catch (err) {
      // 只回一句人话 + 日志里留全栈：**不要把 err.stack 回给请求方**（会泄露宿主绝对路径，审计 A9）
      warn(`请求处理异常：${err && err.stack ? err.stack : String(err)}`);
      try { sendJson(res, 500, { ok: false, error: `插件内部错误：${err && err.message ? err.message : err}` }); } catch { /* 头可能已发出 */ }
      return undefined;
    }
  }

  /** 所有自定义路由的统一入口：先过围栏，再过"这个 key 存不存在"。
   *  **框架只传 (req, res)，没有第三个 pathname 参数** —— 路径必须自己从 req.url 取。 */
  async function routeRequest(req, res) {
    const gate = checkTrust(req, cfg.trustedHosts);
    if (!gate.ok) return sendJson(res, gate.code, { ok: false, error: gate.reason });
    const url = new URL(req.url, `http://${req.headers.host || '127.0.0.1'}`);
    const route = url.pathname.slice(PREFIX.length) || '/';

    // ★ 控制类路由的**第二道闸**：围栏只回答"这个 Host 可不可信"，不回答"你是谁"。
    // 默认只放行回环；局域网要看面板（GET /list、GET /config）不受影响（审计 A1/A2/B6）。
    if (req.method === 'POST' || route.startsWith('/proxy')) {
      const ctl = controlAccess(req, cfg);
      if (!ctl.ok) return sendJson(res, 403, { ok: false, error: ctl.reason });
    }

    if (route === '/list' || route === '/list/') return sendJson(res, 200, { ok: true, trustedHosts: cfg.trustedHosts, workspaces: listAll() });

    // 面板里的"设置"：GET 读当前配置，POST 保存并立即生效（写 DSH_HOME/wsl-agent.json）
    if (route === '/config' || route === '/config/') {
      if (req.method === 'GET') return sendJson(res, 200, { ok: true, config: publicConfig() });
      if (req.method !== 'POST') return sendJson(res, 405, { ok: false, error: '需要 GET 或 POST' });
      const body = await readBody(req);
      const next = normalizeConfig(body, defaults);
      if (!next.workspaces.length) return sendJson(res, 400, { ok: false, error: '至少要配置一个工作区（每项要有 root）' });
      try { applyConfig(next); } catch (err) { return sendJson(res, 500, { ok: false, error: `保存失败：${err?.message || err}` }); }
      return sendJson(res, 200, { ok: true, config: publicConfig(), workspaces: listAll() });
    }

    if (route === '/start' || route === '/stop' || route === '/restart') {
      if (req.method !== 'POST') return sendJson(res, 405, { ok: false, error: '需要 POST' });
      const body = await readBody(req);
      const rec = find(body.key);
      if (!rec) return sendJson(res, 404, { ok: false, error: `未知工作区：${body.key}` });
      if (route === '/stop') return sendJson(res, 200, { ok: true, workspace: await stop(rec) });
      if (route === '/restart') {
        await stop(rec);
        // ★ 不能只 sleep 500ms 就起新的（审计 P3）：旧进程可能还没释放**端口与锁**，`ensure()` 会
        //   读到"上一个 pid 还活着"的锁 → 要么起不来，要么被顶到别的端口（面板显示的端口就变了）。
        //   这里等到锁真的释放（pid 不在了），最多等 5s，再起。
        const t0 = Date.now();
        while (Date.now() - t0 < 5000) {
          const l = readLock(rec.root);
          if (!l || !pidAlive(l.pid)) break;
          await new Promise((r) => setTimeout(r, 150));
        }
      }
      return sendJson(res, 200, { ok: true, workspace: ensure(rec) });
    }

    if (route === '/proxy' || route.startsWith('/proxy/')) {
      const key = url.searchParams.get('ws') || '';
      const rec = find(key);
      if (!rec) return sendJson(res, 404, { ok: false, error: `未知工作区：${key}` });
      const lock = readLock(rec.root);
      if (!lock || !pidAlive(lock.pid)) return sendJson(res, 503, { ok: false, error: `${rec.name} 当前没有在跑的服务` });
      // `ws` 是给本插件选工作区用的，不该透传给 agent
      const q = new URLSearchParams(url.search);
      q.delete('ws');
      const qs = q.toString();
      const rest = route.slice('/proxy'.length) || '/';
      return proxy(req, res, lock, rest + (qs ? `?${qs}` : ''), tokenOf(rec.root), rec.name);
    }

    return sendJson(res, 404, { ok: false, error: `未知路由：${PREFIX}${route}` });
  }

  /** 反向代理：token 在这里注入，浏览器不需要、也拿不到它。 */
  function proxy(req, res, lock, targetPath, token, label) {
    const up = httpRequest({
      host: '127.0.0.1', port: lock.port, path: targetPath, method: req.method,
      headers: { ...req.headers, host: `127.0.0.1:${lock.port}`, 'x-agent-token': token, 'accept-encoding': 'identity' },
    }, (upRes) => {
      res.writeHead(upRes.statusCode || 502, upRes.headers);
      upRes.pipe(res); // 流式：/events 是 SSE，不能缓冲
    });
    up.on('error', (err) => {
      warn(`${label}：代理到 127.0.0.1:${lock.port} 失败 ${err?.code || err?.message}`);
      try { sendJson(res, 502, { ok: false, error: `agent 不可达：${err?.code || err?.message}` }); } catch { /* 头已发出 */ }
    });
    req.pipe(up);
    res.on('close', () => { try { up.destroy(); } catch { /* 忽略 */ } });
    return undefined;
  }

  ctx.inject(['webServer'], (webCtx) => {
    webCtx.effect(
      () => webCtx.webServer.register({ kind: 'prefix', path: PREFIX, handler: handle }),
      `${name}: routes`,
    );
    log(`路由已挂载：${PREFIX}/list · /start · /stop · /restart · /proxy/*（trustedHosts=${cfg.trustedHosts.length}）`);
  });

  // 生命周期：fiber 卸载（含 patch 热重挂）时必须把子进程收干净
  ctx.effect(() => {
    for (const rec of registry.values()) {
      try { ensure(rec); } catch (err) { warn(`${rec.name}：启动失败 ${err?.message || err}`); }
    }
    return async () => {
      for (const rec of registry.values()) {
        rec.dispose?.();
        const h = rec.handle;
        rec.handle = undefined;
        if (!h) continue;
        try { h.terminate(); await h.waitForExit(); } catch { /* 尽力而为 */ }
      }
      log('已卸载，托管中的子进程已终止');
    };
  }, `${name}: supervised children`);

  ctx.provide?.('wslAgent', {
    list: listAll,
    ensure: (key) => { const r = find(key); return r ? ensure(r) : null; },
    stop: async (key) => { const r = find(key); return r ? await stop(r) : null; },
  });
}
