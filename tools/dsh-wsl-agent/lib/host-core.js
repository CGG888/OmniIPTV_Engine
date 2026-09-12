// ---------------------------------------------------------------------------
// dsh-wsl-agent —— 宿主半的**可单测核心**。
//
// 这里刻意不 import 任何 DSH 包：宿主半由 profile 的 Loader 从
// ~/.dsh/profiles/web/node_modules 解析，而 @deepseek-ai/dsh-client-connection
// 之类的包**并不在 profile 里**（它们被内联进 shell bundle）。所以围栏按框架
// 文档的规则自带一份（dsh-better-sidebar 也是自带 src/trust-fence.ts 的）。
// 把纯逻辑放这里，就能用 node 直接跑单测，不必先装进 DSH、重启 GUI。
// ---------------------------------------------------------------------------
import { randomBytes } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

/** 工作区键：大小写与斜杠差异不该被当成两个工作区。与 wsl-agent 的 WS_KEY 保持一致。 */
export const workspaceKey = (root) => String(root || '').replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();

/** FNV-1a，和 tools/wsl-agent.mjs 的 hashPort 完全同一套 —— 两侧算出的默认端口必须一致。 */
export function derivePort(key, { base = 18110, span = 800 } = {}) {
  let h = 2166136261;
  for (const ch of String(key)) { h ^= ch.charCodeAt(0); h = Math.imul(h, 16777619); }
  return base + (Math.abs(h) % span);
}

/** 一个工作区在本插件里的全部落盘位置（相对该工作区仓库根）。 */
export function agentPaths(repoRoot) {
  const tmp = join(repoRoot, '.tmp');
  return {
    tmp,
    state: join(tmp, 'wsl-agent-state.json'),
    lock: join(tmp, 'wsl-agent.lock'),
    log: join(tmp, 'wsl-agent.log'),
    token: join(tmp, 'wsl-agent-token'),
    script: join(repoRoot, 'tools', 'wsl-agent.mjs'),
  };
}

/** 读锁文件 = 读"服务句柄"。返回 null 表示这个工作区当前没有在跑的服务。 */
export function readLock(repoRoot) {
  try {
    const f = agentPaths(repoRoot).lock;
    if (!existsSync(f)) return null;
    const j = JSON.parse(readFileSync(f, 'utf8'));
    if (!j || !Number.isInteger(j.pid) || !j.port) return null;
    return { ...j, repoRoot };
  } catch {
    return null; // 锁文件损坏就当作没在跑，不要因此抛给面板
  }
}

/** 进程是否还活着。EPERM 说明进程存在但没权限发信号 → 也算活着。 */
export function pidAlive(pid) {
  try { process.kill(pid, 0); return true; } catch (err) { return err?.code === 'EPERM'; }
}

// --- 信任围栏 --------------------------------------------------------------
// 复刻 @deepseek-ai/dsh-client-connection 的 /api 围栏语义（见其
// api-request-trust.d.ts）：Host 必须是回环或已声明的可信 authority（DNS rebinding
// 唯一伪造不了的头部），且**浏览器主动附上的标记**必须是同源。
// 说明：本围栏**不是鉴权层**；wsl-agent 自己还有 per-workspace token 兜底。
const LOOPBACK = new Set(['127.0.0.1', 'localhost', '[::1]', '::1']);

/** 去掉端口，得到裸主机名（IPv6 保留方括号）。 */
export function hostOnly(host) {
  const h = String(host || '').trim().toLowerCase();
  if (h.startsWith('[')) { const i = h.indexOf(']'); return i >= 0 ? h.slice(0, i + 1) : h; }
  const i = h.lastIndexOf(':');
  return i > 0 ? h.slice(0, i) : h;
}

/** `trustedHosts` 条目：精确 `host:port`，或**不含端口**的 `host`（匹配任意端口）。 */
export function hostMatches(host, trustedHosts = []) {
  const h = String(host || '').trim().toLowerCase();
  const bare = hostOnly(h);
  if (LOOPBACK.has(bare)) return true;
  for (const raw of trustedHosts) {
    const t = String(raw || '').trim().toLowerCase();
    if (!t) continue;
    if (t === h) return true;          // 精确 host:port
    if (!t.includes(':') && t === bare) return true; // 不含端口 → 匹配任意端口
    if (t.startsWith('[') && t === bare) return true;
  }
  return false;
}

/** 浏览器标记：Origin / Referer / Sec-Fetch-Site 只要出现，就必须指向我们自己。 */
function browserMarkersSameOrigin(headers, host) {
  const origin = headers.origin;
  if (origin) {
    try { if (new URL(origin).host.toLowerCase() !== String(host).toLowerCase()) return false; }
    catch { return false; } // 解析不了的 Origin 一律不放行
  }
  const sfs = headers['sec-fetch-site'];
  if (sfs && !['same-origin', 'none'].includes(String(sfs).toLowerCase())) return false;
  const referer = headers.referer;
  if (referer) {
    try { if (new URL(referer).host.toLowerCase() !== String(host).toLowerCase()) return false; }
    catch { return false; }
  }
  return true;
}

/** 返回 { ok:true } 或 { ok:false, code, reason }。 */
export function checkTrust(req, trustedHosts = []) {
  const headers = req?.headers || {};
  const host = headers.host;
  if (!host) return { ok: false, code: 403, reason: '缺少 Host 头，拒绝' };
  if (!hostMatches(host, trustedHosts)) {
    return { ok: false, code: 403, reason: `Host ${host} 不在回环或 trustedHosts 内，拒绝` };
  }
  if (!browserMarkersSameOrigin(headers, host)) {
    return { ok: false, code: 403, reason: 'Origin/Referer/Sec-Fetch-Site 与 Host 不同源，拒绝' };
  }
  return { ok: true };
}

// --- 子进程规格 ------------------------------------------------------------
/** 实体机验收的默认清单与部署提示（可在面板设置里改）。
 *  清单里每一项都必须勾上才允许"验收通过"；不适用的项目就从清单里删掉。 */
export const DEFAULT_ACCEPT_CHECKS = '组播播放正常,FCC 起播正常,时移正常,连续播放 10 分钟不花屏';
export const DEFAULT_DEPLOY_HINT = 'scp 包到路由器 /tmp → 覆盖 /usr/local/bin/omniiptv-engine → /etc/init.d/omniiptv-engine restart';
/** 门禁里 cargo test 的策略：always（一律跑）/ product（只有进产物的改动才跑，默认）/ never（不跑）。 */
export const GATE_TEST_MODES = ['always', 'product', 'never'];

/** ctx.subprocess.spawn 的 spec。argv 直传、永不经过 shell。 */
export function spawnSpec({ nodePath, script, repoRoot, port, token, wslRepo, auto, autoOn, autoRef, autoArch, acceptChecks, deployHint, gateTest }) {
  const argv = [nodePath, script, '--win-repo', repoRoot, '--port', String(port), '--token', token];
  if (wslRepo) argv.push('--wsl-repo', wslRepo);
  // `auto` 必须**双向显式**：只写 `if (auto) push('--auto')` 时，auto=false 与"没表态"在 argv 里
  // 长得一样，agent 就会用它自己**状态文件**里残留的 on=true 覆盖插件的意思（实测：
  // 面板显示"关"，agent 却还在 commit 后自动跑）。同理 `--auto-arch` 见下。
  argv.push(auto ? '--auto' : '--no-auto');
  if (autoOn) argv.push('--auto-on', autoOn);
  if (autoRef) argv.push('--auto-ref', autoRef);
  // 必须按**类型**判断而不是真值：`autoArch: ''` 是"显式不出包"，与"没配置"是两回事。
  // 原来写 `if (autoArch)` 会让空串被丢掉，agent 收不到 → 回落到自带兜底 mipsel → 照样出包，
  // 于是设置页那句"一个都不勾 = 只门禁不出包"从来没生效过。
  if (typeof autoArch === 'string') argv.push('--auto-arch', autoArch);
  // 同样按类型传：空清单（= 不做勾选校验）与"没配置"必须能区分
  if (typeof acceptChecks === 'string') argv.push('--accept-checks', acceptChecks);
  if (typeof deployHint === 'string') argv.push('--deploy-hint', deployHint);
  if (GATE_TEST_MODES.includes(gateTest)) argv.push('--gate-test', gateTest);
  return {
    argv,
    cwd: repoRoot,
    stdio: { stdin: 'pipe', stdout: { maxBytes: 1 << 20, spill: { maxBytes: 1 << 26 } }, stderr: 'inherit' },
    graceMs: 5000,
  };
}

/** 代理到本工作区 agent 的目标地址；没有在跑就返回 null。 */
export function proxyTarget(repoRoot) {
  const lock = readLock(repoRoot);
  if (!lock || !pidAlive(lock.pid)) return null;
  return { port: lock.port, url: lock.url, pid: lock.pid, workspace: lock.workspace };
}

/** 该工作区是否具备被托管的条件；不具备时给一句人能看懂的话。 */
export function workspaceReadiness(repoRoot) {
  const { script, token } = agentPaths(repoRoot);
  if (!existsSync(repoRoot)) return { ok: false, reason: `工作区目录不存在：${repoRoot}` };
  if (!existsSync(script)) return { ok: false, reason: `找不到 ${script}（工作区根要指向含 tools/wsl-agent.mjs 的仓库）` };
  if (!existsSync(dirname(token))) {
    try { mkdirSync(dirname(token), { recursive: true }); } catch { return { ok: false, reason: `无法创建 ${dirname(token)}` }; }
  }
  return { ok: true, reason: '' };
}

/** 取（必要时**自动生成**）本工作区的 token。
 *  面板要能"打开就能用"：没跑过 wsl-agent 的工作区不该因为缺 token 文件就起不来。
 *  生成的文件与 wsl-agent 自己写的位置/格式一致，两侧可互换。 */
export function ensureToken(repoRoot) {
  const p = agentPaths(repoRoot).token;
  try {
    if (existsSync(p)) {
      const existing = readFileSync(p, 'utf8').trim();
      if (existing) return existing;
    }
    mkdirSync(dirname(p), { recursive: true });
    const t = randomBytes(16).toString('hex');
    writeFileSync(p, `${t}\n`, { encoding: 'utf8', mode: 0o600 });
    return t;
  } catch {
    return '';
  }
}

// --- 面板内设置：持久化 + 归一 ----------------------------------------------
// 面板改完就写这里，而不是让你去手改 profile 的 cordis.patch.yml。
// 优先级：面板保存过的值 > profile 里 config 写的值 > 内置默认。
export const PLUGIN_ARCHES = ['amd64', 'arm64', 'armv7', 'mipsel'];
/** 架构设置 → 校验后的逗号串：只保留已知架构并按固定顺序；空串 = 只门禁不出包。
 *  以前是自由文本框，打错字要到构建时才炸，而且留空会**静默**编 mipsel。 */
export const normalizeArchs = (v) => PLUGIN_ARCHES.filter((a) => String(v || '').split(',').map((x) => x.trim()).includes(a)).join(',');

export const configFileOf = (dshHome) => join(dshHome, 'wsl-agent.json');

export function readJsonFile(file) {
  try { return existsSync(file) ? JSON.parse(readFileSync(file, 'utf8')) : null; } catch { return null; }
}
export function writeJsonFile(file, value) {
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, `${JSON.stringify(value, null, 1)}\n`, 'utf8');
}

/** 配置版本。落盘文件带版本号，才能对"旧默认值"做一次性迁移（见 migrateConfig）。 */
export const CONFIG_VERSION = 2;

/** v1 → v2：**只盖版本号，不替用户改值**。
 *  一度想"把恰好等于旧默认（auto=开 / push / mipsel）的字段按新默认处理"，但文件里
 *  "从没设置过"与"用户主动选的就是这个值"**无法区分** —— 用户刚在设置里显式勾了出包，
 *  就会被静默改回去。宁可什么都不动：新默认只对**未设置的字段**和新安装生效，
 *  已经保存过的值一律尊重；想让现有配置回到新默认，用设置页的「恢复默认」。 */
export function migrateConfig(raw) {
  if (!raw || typeof raw !== 'object') return raw;
  const from = Number(raw.configVersion) || 1;
  if (from >= CONFIG_VERSION) return raw;
  return { ...raw, configVersion: CONFIG_VERSION };
}

/** 新默认值（"没设置过"时的行为）：不自动跑、不出包。设置页的「恢复默认」用的就是它。 */
export const SAFE_DEFAULTS = { auto: false, trigger: 'commit', autoArch: '' };

/** 把任意输入洗成可用配置。**坏输入不抛错**，退回默认 —— 面板保存错东西不该把插件带崩。
 *  默认值即"没设置过"时的行为：**不自动跑、不出包**（要出包必须显式勾架构）。 */
export function normalizeConfig(raw, defaults = {}) {
  const out = {
    wslRepo: String(defaults.wslRepo || 'omni-build'),
    auto: defaults.auto === true,                       // 默认关：没设置就别动
    trigger: ['push', 'commit', 'manual'].includes(defaults.trigger) ? defaults.trigger : 'commit',
    autoRef: String(defaults.autoRef || 'github/main'),
    autoArch: normalizeArchs(defaults.autoArch === undefined ? '' : defaults.autoArch), // 默认空 = 只门禁不出包
    acceptChecks: String(defaults.acceptChecks === undefined ? DEFAULT_ACCEPT_CHECKS : defaults.acceptChecks),
    deployHint: String(defaults.deployHint === undefined ? DEFAULT_DEPLOY_HINT : defaults.deployHint),
    gateTest: GATE_TEST_MODES.includes(defaults.gateTest) ? defaults.gateTest : 'product',
    nodePath: String(defaults.nodePath || process.execPath),
    trustedHosts: Array.isArray(defaults.trustedHosts) ? [...defaults.trustedHosts] : [],
    workspaces: Array.isArray(defaults.workspaces) ? [...defaults.workspaces] : [],
    configVersion: CONFIG_VERSION,
  };
  if (!raw || typeof raw !== 'object') return out;

  const str = (v) => (typeof v === 'string' ? v.trim() : '');
  if (str(raw.wslRepo)) out.wslRepo = str(raw.wslRepo);
  if (typeof raw.auto === 'boolean') out.auto = raw.auto;
  if (['push', 'commit', 'manual'].includes(raw.trigger)) out.trigger = raw.trigger;
  if (str(raw.autoRef)) out.autoRef = str(raw.autoRef);
  if (typeof raw.autoArch === 'string') out.autoArch = normalizeArchs(raw.autoArch);
  // 按**类型**判断（不是真值）：显式清空清单 = 不做勾选校验，与"没配置"是两回事
  if (typeof raw.acceptChecks === 'string') out.acceptChecks = raw.acceptChecks.trim();
  if (typeof raw.deployHint === 'string') out.deployHint = raw.deployHint.trim();
  if (GATE_TEST_MODES.includes(raw.gateTest)) out.gateTest = raw.gateTest;
  if (Array.isArray(raw.trustedHosts)) out.trustedHosts = raw.trustedHosts.map(str).filter(Boolean);

  // 工作区列表**无论来自 raw 还是 defaults 都要逐项补齐**默认值。
  // 曾经只在 raw.workspaces 存在时才 map，于是"没写 config"的默认工作区缺了
  // auto/autoRef/autoArch —— 派生 agent 时没带 --auto，门禁静默变成关，面板显示"关"。
  // 只有在**没提供** workspaces 字段时才回退到默认列表；显式传空数组要原样保留，
  // 好让调用方（面板保存）能被明确拒绝，而不是被悄悄替换成默认值。
  const list = Array.isArray(raw.workspaces) ? raw.workspaces : out.workspaces;
  out.workspaces = list
    .filter((w) => w && typeof w === 'object' && str(w.root))
    .map((w) => ({
      name: str(w.name) || str(w.root),
      root: str(w.root),
      wslRepo: str(w.wslRepo) || out.wslRepo,
      auto: typeof w.auto === 'boolean' ? w.auto : out.auto,
      trigger: ['push', 'commit', 'manual'].includes(w.trigger) ? w.trigger : out.trigger,
      autoRef: str(w.autoRef) || out.autoRef,
      autoArch: normalizeArchs(typeof w.autoArch === 'string' ? w.autoArch : out.autoArch),
    }));
  return out;
}
