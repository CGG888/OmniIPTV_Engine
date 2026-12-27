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
import { fileURLToPath } from 'node:url';

/** 工作区键：大小写与斜杠差异不该被当成两个工作区。与 wsl-agent 的 WS_KEY 保持一致。 */
export const workspaceKey = (root) => String(root || '').replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();

/** FNV-1a，和 agent（`agent/wsl-agent.mjs`）的 hashPort 完全同一套 —— 两侧算出的默认端口必须一致。 */
export function derivePort(key, { base = 18110, span = 800 } = {}) {
  let h = 2166136261;
  for (const ch of String(key)) { h ^= ch.charCodeAt(0); h = Math.imul(h, 16777619); }
  return base + (Math.abs(h) % span);
}

/** 插件**包内自带**的 agent（随插件一起发布，见 package.json 的 files.agent）。
 *  它让插件仓库自治：目标仓库里没有 agent 也能被托管（这是"上传到 DSH 插件仓库后装上就能用"的前提）。 */
export const BUNDLED_AGENT = fileURLToPath(new URL('../agent/wsl-agent.mjs', import.meta.url));
/** 老位置：agent 曾住在工作区的 `tools/wsl-agent.mjs`。保留为**回退**（老仓库/自己改过 agent 的场景）。 */
export const legacyAgentOf = (repoRoot) => join(repoRoot, 'tools', 'wsl-agent.mjs');

/** agent 脚本用哪一份：**包内优先**，没有才回退工作区里的老位置。
 *  返回 `{ script, source: 'bundled' | 'workspace' | 'missing' }` —— source 会下发到面板，
 *  免得"到底跑的是哪一份 agent"要靠猜（插件与 agent 版本必须匹配，混用会出怪问题）。 */
export function agentScriptOf(repoRoot) {
  if (existsSync(BUNDLED_AGENT)) return { script: BUNDLED_AGENT, source: 'bundled' };
  const legacy = legacyAgentOf(repoRoot);
  return { script: legacy, source: existsSync(legacy) ? 'workspace' : 'missing' };
}

/** 一个工作区在本插件里的全部落盘位置（相对该工作区仓库根）。
 *  ★ agent 脚本**不在工作区里**：它在插件包内（`agent/`），只有回退时才用工作区那份。 */
export function agentPaths(repoRoot) {
  const tmp = join(repoRoot, '.tmp');
  return {
    tmp,
    state: join(tmp, 'wsl-agent-state.json'),
    lock: join(tmp, 'wsl-agent.lock'),
    log: join(tmp, 'wsl-agent.log'),
    token: join(tmp, 'wsl-agent-token'),
    script: agentScriptOf(repoRoot).script,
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

/** 请求是否来自本机回环。**控制类路由（改配置/起停服务/读 agent 内部状态）据此收紧**：
 *  部署会把局域网 authority 写进 `trustedHosts`（那是给"看面板"用的），而 `dsh web` 监听 0.0.0.0、
 *  框架鉴权只覆盖 `/api` —— 于是插件路由在局域网里是**无凭据可达**的（安全审计 A1/A2/B6：
 *  可起停构建、删产物、代签实体机验收、读到带 token 的 URL）。围栏本身不是鉴权层，所以这里加一条：
 *  **默认只允许回环调用控制类路由**，要局域网控制必须显式打开 `allowLanControl`（默认 false）。 */
export function isLoopback(req) {
  const a = String(req?.socket?.remoteAddress || '');
  return a === '127.0.0.1' || a === '::1' || a === '::ffff:127.0.0.1';
}
/** 控制类路由的准入判定。返回 `{ok, reason?}`。 */
export function controlAccess(req, cfg = {}) {
  if (isLoopback(req)) return { ok: true };
  if (cfg.allowLanControl === true) return { ok: true, lan: true };
  return {
    ok: false,
    reason: '控制类路由默认只允许本机（127.0.0.1）调用。确实要允许局域网控制构建代理：'
      + '在设置里打开「允许局域网控制」（allowLanControl）—— 那等于把本机构建权限交给整个局域网，风险自负',
  };
}

/** **安全校验：会被拼进 WSL 命令行 / 用作目录名的字符串**。
 *  `wslRepo` 是 `$HOME/<wslRepo>` 里的一段目录名，`repoRoot` 会经 winPathToWsl 拼进 `tar -C "…"`。
 *  命令注入正是从这两个字段进来的（审计 A1/R1：`wslRepo: "x$(…)"` 在双引号里照样展开），
 *  所以这里在**归一化阶段就掐死**：不合法的值一律落回安全默认，并置 `*Invalid` 标记让 readiness 明确拒绝启动。 */
export const WSL_REPO_RE = /^[A-Za-z0-9._-]+$/;
export const isSafeWslRepo = (v) => WSL_REPO_RE.test(String(v || '')) && !String(v).includes('..');
/** Windows 路径：正常路径允许空格、括号、`$`（"Program Files (x86)" 都合法），所以这里只拒
 *  **引号/换行/控制字符**（`"` 本来就是 Windows 文件名的非法字符，`'` 会破坏单引号引用）——
 *  其余字符由 agent 侧的**单引号引用**兜住。 */
export const isSafeRepoRoot = (v) => {
  const s = String(v || '');
  if (!s) return false;
  return !/[\r\n\0'"]/.test(s);
};

// --- 子进程规格 ------------------------------------------------------------
/** 实体机验收的默认清单与部署提示（可在面板设置里改）。
 *  清单里每一项都必须勾上才允许"验收通过"；不适用的项目就从清单里删掉。 */
export const DEFAULT_ACCEPT_CHECKS = '组播播放正常,FCC 起播正常,时移正常,连续播放 10 分钟不花屏';
export const DEFAULT_DEPLOY_HINT = 'scp 包到路由器 /tmp → 覆盖 /usr/local/bin/omniiptv-engine → /etc/init.d/omniiptv-engine restart';
/** 门禁里 cargo test 的策略：always（一律跑）/ product（只有进产物的改动才跑，默认）/ never（不跑）。 */
export const GATE_TEST_MODES = ['always', 'product', 'never'];

// --- GitHub 访问通道（代理 / 镜像）------------------------------------------
/** 通道模式，与 agent 的 `--gh-mode` 同义：
 *  auto（直连优先、失败退代理）· direct · proxy（只走本地代理）· mirror。
 *  红线（实测 2026-09-13）：**带 token 的 API 永不经过镜像** —— gh-proxy 系镜像会剥掉
 *  Authorization 并用它自己的 token 打 GitHub（私有库必然 404）。镜像只服务公开下载。
 *  详见 README「GitHub 访问通道」。 */
export const GH_MODES = ['auto', 'direct', 'proxy', 'mirror'];
/** 本地代理默认值（Clash/V2Ray 常用端口）；留空 = 不用代理。 */
export const DEFAULT_GH_PROXY = 'http://127.0.0.1:10808';
/** 公共镜像默认值；留空 = 不用镜像。本机实测 gh-proxy 主站比 .com 稳。 */
export const DEFAULT_GH_MIRROR = 'https://gh-proxy.org/';
/** http(s) 绝对地址校验（代理/镜像地址都要过这一关）。 */
export const isHttpUrl = (v) => /^https?:\/\/[^\s]+$/i.test(String(v || ''));

// --- GitHub 推送凭据（**按仓库**）-------------------------------------------
/** 凭据来源：auto（默认解析顺序）/ env:<变量> / file:<路径> / manager（Windows 凭据管理器 = DPAPI）/ store（明文文件）。 */
export const GH_CRED_SOURCES = ['auto', 'env', 'file', 'manager', 'store'];
/** 新绑定写到哪个后端（agent 侧 `--gh-cred-helper`）。 */
export const GH_CRED_HELPERS = ['manager', 'store'];
export const DEFAULT_GH_CRED_HELPER = 'manager';
/** 仓库键：`host/owner/repo`（小写、去 `.git`）。**只用于展示与聚合**；真正写/查凭据时 agent 用远端**原样** path
 *  —— git 的 path 匹配逐字符精确（大小写、`.git`、尾斜杠都影响命中，实测过）。 */
export const REPO_KEY_RE = /^[a-z0-9][a-z0-9.-]*\/[a-z0-9._-]+\/[a-z0-9._-]+$/;
export const normalizeRepoKey = (s) => String(s || '').trim()
  .replace(/^https?:\/\//i, '').toLowerCase().replace(/\.git$/, '').replace(/^\/+|\/+$/g, '');
/** 归一化"仓库 → {source, ref}"表：坏键/坏来源/坏引用**直接丢掉**（不抛错、不阻塞启动）。
 *  ★ 表里**只有引用**（env 变量名 / 文件路径 / 后端名），**永远不含 token 真值** ——
 *  这是硬要求：`GET /config` 会把配置回给浏览器。token 本体只在系统 git 凭据里。 */
export function normalizeGhCreds(raw) {
  const out = {};
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return out;
  let n = 0;
  for (const [k, v] of Object.entries(raw)) {
    if (n >= 50) break;
    const key = normalizeRepoKey(k);
    if (!REPO_KEY_RE.test(key)) continue;
    const src = String((v && v.source) || 'auto').toLowerCase();
    if (!GH_CRED_SOURCES.includes(src)) continue;
    const ref = String((v && v.ref) || '').trim();
    if (ref.length > 512 || /[\r\n\0]/.test(ref)) continue;
    if (src === 'env' && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(ref)) continue;
    out[key] = { source: src, ref };
    n += 1;
  }
  return out;
}

/** 可调**运行参数**：与 acceptChecks/deployHint/gateTest 同一类（顶层全局策略，面板可改、保存后重启服务生效），
 *  只是取值是数字。以前它们只有命令行入口（`--max-parallel` 之类），用户要改就得去翻 profile/改启动脚本 ——
 *  这里给每个参数一份"旗标 + 默认 + 允许范围 + 面板文案"，设置页据此自动生成输入框，避免三处各写一遍。
 *  ★ 单位写进 label：`refreshMs/autoIntervalMs` 就是毫秒（命令行怎么收就怎么存，不偷偷换算）。 */
export const TUNING = {
  maxParallel: { flag: '--max-parallel', def: 2, min: 1, max: 4, label: '并行上限（个）', help: '同时跑几个 build。各架构各有 target 目录，并行才真省时间；WSL1 写文件并发高会随机 ENOENT，所以别放开（默认 2，同架构永不并行）。' },
  cargoJobs: { flag: '--cargo-jobs', def: 4, min: 1, max: 32, label: 'cargo 并发总量', help: '所有在跑的 build 加起来用多少核（按"同时几个"自动分摊）。WSL1 建议 ≤4；机器强可上调。' },
  refreshMs: { flag: '--refresh-interval', def: 10000, min: 2000, max: 600000, label: '面板刷新（毫秒）', help: '周期广播状态的间隔（默认 10000 = 10 秒）。只对开着完整面板的 SSE 连接有意义 —— 他处 push / GitHub 新 run 这类外部变化不会产生事件，没有周期刷新就得手动刷页面。' },
  autoIntervalMs: { flag: '--auto-interval', def: 15000, min: 1000, max: 600000, label: '自动门禁轮询（毫秒）', help: '多久查一次"该不该自动跑门禁"（默认 15000 = 15 秒）。只影响触发时机，不影响门禁本身。' },
  keepArtifacts: { flag: '--keep-artifacts', def: 5, min: 0, max: 50, label: '远端产物保留（个）', help: 'WSL 侧 dist/ 按时间保留几个包，超出的自动删（0 = 不删，小心占满磁盘）。本地拉回目录不受影响。' },
  jobTimeoutSec: { flag: '--job-timeout', def: 1800, min: 60, max: 86400, label: '单任务超时（秒）', help: '一个任务最长跑多久，超时即终止（默认 1800 = 30 分钟）。整条门禁流水线按轮计时，慢机器可上调。' },
  idleTimeoutSec: { flag: '--idle-timeout', def: 600, min: 30, max: 86400, label: '无输出超时（秒）', help: '多久没有输出就判定卡死并终止（默认 600 = 10 分钟）。卡在等网络/等 target 锁时靠它先响。' },
  sizeBudgetBytes: { flag: '--size-budget-bytes', def: 0, min: 0, max: 268435456, label: '体积预算（字节）', help: '二进制体积上限；0 = 关闭（默认，2026-12-27 关闭 amd64 预算）。设正数与 CI release.yml 的 SIZE_BUDGET_BYTES 同尺，超限把 build 阶段判红。' },
  keepGhLogs: { flag: '--keep-gh-logs', def: 10, min: 0, max: 100, label: 'CI 日志保留（个 run）', help: '`.tmp/gh-logs/` 按时间保留几个 run 的原始日志（默认 10；0 = 不清理、会无界增长）。' },
  artifactsTtlMs: { flag: '--artifacts-ttl', def: 4000, min: 0, max: 60000, label: '产物列表 TTL（毫秒）', help: '`/artifacts` 在多久内直接回快照（默认 4000）。列产物要现起一次 WSL（实测 ~10s），面板/验收会连着问；0 = 每次都现列。' },
  healthTtlMs: { flag: '--health-ttl', def: 60000, min: 0, max: 3600000, label: '磁盘体检 TTL（毫秒）', help: '`/health` 多久内算「新鲜」（默认 60000）。过期后**先回旧值再后台刷新**（`du` 要十几秒）；build 前的硬闸另用便宜的 `df` 现测。' },
};
export const TUNING_KEYS = Object.keys(TUNING);
/** 越界/写错一律 clamp 回范围（写错也不抛错）——设置页填错东西不该把插件带崩。 */
export function clampTuning(key, v) {
  const t = TUNING[key];
  if (!t) return v;
  const n = Number(v);
  if (!Number.isFinite(n)) return t.def;
  return Math.min(t.max, Math.max(t.min, Math.round(n)));
}

/** ctx.subprocess.spawn 的 spec。argv 直传、永不经过 shell。 */
export function spawnSpec(spec) {
  const { nodePath, script, repoRoot, port, token, wslRepo, auto, autoOn, autoRef, autoArch, acceptChecks, deployHint, gateTest, ghMode, ghProxy, ghMirror, ghWslProxy, ghCredHelper } = spec;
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
  // GitHub 访问通道：模式 + 代理 + 镜像。**地址一律按类型传**（`''` = 显式关掉那条通道）：
  // 用 `if (ghProxy)` 会把"关掉代理"吃掉，agent 又回落到它自己的默认 10808。
  if (GH_MODES.includes(ghMode)) argv.push('--gh-mode', ghMode);
  if (typeof ghProxy === 'string' && (ghProxy === '' || isHttpUrl(ghProxy))) argv.push('--gh-proxy', ghProxy);
  if (typeof ghMirror === 'string' && (ghMirror === '' || isHttpUrl(ghMirror))) argv.push('--gh-mirror', ghMirror);
  if (ghWslProxy === true) argv.push('--gh-wsl-proxy');
  // 按仓库的推送凭据表：**只有引用**（token 本体在系统 git 凭据里），所以可以安全地进 argv
  const creds = normalizeGhCreds(spec.ghCreds);
  if (Object.keys(creds).length) argv.push('--gh-creds', JSON.stringify(creds));
  if (GH_CRED_HELPERS.includes(spec.ghCredHelper)) argv.push('--gh-cred-helper', spec.ghCredHelper);
  // 自动推送：**双向显式**（true/false 都要传），否则"关掉"会被 agent 的默认值吃掉
  if (spec.autoPushOnAccept === true) argv.push('--auto-push-on-accept');
  else if (spec.autoPushOnAccept === false) argv.push('--no-auto-push-on-accept');
  // 可调运行参数：值合法就传，非法/缺省就不传（agent 自己用默认，保持手工起 agent 的老行为）
  for (const k of TUNING_KEYS) {
    const v = spec[k];
    if (v === undefined || v === null || v === '') continue;
    if (!Number.isFinite(Number(v))) continue;
    argv.push(TUNING[k].flag, String(clampTuning(k, v)));
  }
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

/** 该工作区是否具备被托管的条件；不具备时给一句人能看懂的话。
 *  ★ 现在**只要求工作区目录存在**：agent 由插件包自带（`agent/wsl-agent.mjs`），
 *  目标仓库里有没有 `tools/wsl-agent.mjs` 都行（老仓库回退到那份）。 */
export function workspaceReadiness(repoRoot) {
  const { script, token } = agentPaths(repoRoot);
  const src = agentScriptOf(repoRoot);
  // 纵深防御：路径会被拼进 WSL 命令行。**先判危险字符再判存在性** —— 否则"路径不存在"会先返回，
  // 危险输入就被掩盖成"目录不存在"了（fail-closed 的顺序很重要）。
  if (!isSafeRepoRoot(repoRoot)) {
    return { ok: false, reason: '工作区路径含引号或换行等危险字符，拒绝托管（像是注入尝试或粘贴事故）' };
  }
  if (!existsSync(repoRoot)) return { ok: false, reason: `工作区目录不存在：${repoRoot}` };
  if (src.source === 'missing' || !existsSync(script)) {
    return { ok: false, reason: `找不到 agent 脚本（包内的 ${BUNDLED_AGENT} 与工作区的 ${legacyAgentOf(repoRoot)} 都不存在；插件可能装坏了，重装一次）` };
  }
  if (!existsSync(dirname(token))) {
    try { mkdirSync(dirname(token), { recursive: true }); } catch { return { ok: false, reason: `无法创建 ${dirname(token)}` }; }
  }
  return { ok: true, reason: '', agentSource: src.source };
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
    // 验收通过后自动推送（默认**开**：那次点击本身就是"同意推送"；pre-push 钩子仍兜底）
    autoPushOnAccept: defaults.autoPushOnAccept !== false,
    // GitHub 访问通道：模式 + 代理地址 + 镜像地址 + 是否把代理也带进 WSL 门禁命令
    ghMode: GH_MODES.includes(defaults.ghMode) ? defaults.ghMode : 'auto',
    ghProxy: typeof defaults.ghProxy === 'string' ? defaults.ghProxy : DEFAULT_GH_PROXY,
    ghMirror: typeof defaults.ghMirror === 'string' ? defaults.ghMirror : DEFAULT_GH_MIRROR,
    // 推送凭据：按仓库的 {source, ref} 表 + 绑定写到哪个后端（**表里没有 token 真值**）
    ghCreds: normalizeGhCreds(defaults.ghCreds),
    ghCredHelper: GH_CRED_HELPERS.includes(defaults.ghCredHelper) ? defaults.ghCredHelper : DEFAULT_GH_CRED_HELPER,
    ghWslProxy: defaults.ghWslProxy === true,
    nodePath: String(defaults.nodePath || process.execPath),
    trustedHosts: Array.isArray(defaults.trustedHosts) ? [...defaults.trustedHosts] : [],
    workspaces: Array.isArray(defaults.workspaces) ? [...defaults.workspaces] : [],
    // 控制类路由是否允许局域网调用（默认**不允许**；见 controlAccess 的说明）
    allowLanControl: defaults.allowLanControl === true,
    // 不合法输入的**留痕**：归一化会把坏值换成安全默认，但 readiness 要据此明确拒绝启动，
    // 而不是"悄悄改成一个能跑的值"（那样注入尝试会被静默吞掉，用户永远不知道自己被改过配置）
    wslRepoInvalid: false,
    // GitHub 通道里地址写坏时的留痕（不阻塞启动：坏地址只会让那条通道不可用，
    // 而 auto 还有另一条路；设置页据此提示"你填的不是 http(s) 地址"）
    ghProxyInvalid: false,
    ghMirrorInvalid: false,
    configVersion: CONFIG_VERSION,
  };
  // 可调运行参数：默认取 TUNING 里的 def（defaults 给过就尊重，且一律 clamp 进范围）
  for (const k of TUNING_KEYS) out[k] = clampTuning(k, defaults[k] === undefined ? TUNING[k].def : defaults[k]);
  if (!raw || typeof raw !== 'object') return out;

  const str = (v) => (typeof v === 'string' ? v.trim() : '');
  // ★ 会被拼进 WSL 命令行的字段**必须过白名单**：不合法就落回默认 + 打标记（readiness 会拒绝启动）。
  if (str(raw.wslRepo)) {
    if (isSafeWslRepo(str(raw.wslRepo))) out.wslRepo = str(raw.wslRepo);
    else out.wslRepoInvalid = true;
  }
  if (typeof raw.allowLanControl === 'boolean') out.allowLanControl = raw.allowLanControl;
  if (typeof raw.auto === 'boolean') out.auto = raw.auto;
  if (['push', 'commit', 'manual'].includes(raw.trigger)) out.trigger = raw.trigger;
  if (str(raw.autoRef)) out.autoRef = str(raw.autoRef);
  if (typeof raw.autoArch === 'string') out.autoArch = normalizeArchs(raw.autoArch);
  // 按**类型**判断（不是真值）：显式清空清单 = 不做勾选校验，与"没配置"是两回事
  if (typeof raw.acceptChecks === 'string') out.acceptChecks = raw.acceptChecks.trim();
  if (typeof raw.deployHint === 'string') out.deployHint = raw.deployHint.trim();
  if (GATE_TEST_MODES.includes(raw.gateTest)) out.gateTest = raw.gateTest;
  // GitHub 通道。地址字段**按类型判**（不是真值）：空串是"显式关掉这条通道"，与"没配"不同 ——
  // agent 侧也用 argSetOf 语义接收，所以空串必须真的传下去（否则"关掉代理"永远关不掉）。
  if (GH_MODES.includes(raw.ghMode)) out.ghMode = raw.ghMode;
  if (typeof raw.ghProxy === 'string') {
    const v = raw.ghProxy.trim().replace(/\/+$/, '');
    if (!v) out.ghProxy = '';
    else if (isHttpUrl(v)) out.ghProxy = v;
    else out.ghProxyInvalid = true;
  }
  if (typeof raw.ghMirror === 'string') {
    const v = raw.ghMirror.trim().replace(/\/+$/, '');
    if (!v) out.ghMirror = '';
    else if (isHttpUrl(v)) out.ghMirror = v;
    else out.ghMirrorInvalid = true;
  }
  if (typeof raw.ghWslProxy === 'boolean') out.ghWslProxy = raw.ghWslProxy;
  // 按仓库的推送凭据表（**只有引用**）：坏键/坏来源/坏引用逐个丢掉
  if (raw.ghCreds !== undefined && raw.ghCreds !== null) out.ghCreds = normalizeGhCreds(raw.ghCreds);
  if (GH_CRED_HELPERS.includes(raw.ghCredHelper)) out.ghCredHelper = raw.ghCredHelper;
  if (typeof raw.autoPushOnAccept === 'boolean') out.autoPushOnAccept = raw.autoPushOnAccept;
  // 运行参数：**按"有没有给"判断**（不是真值）—— 0 是合法值（例如 keepArtifacts=0 表示不清理），
  // 用 `if (raw[k])` 会把 0 吃掉。越界/非数字一律 clamp 回范围。
  for (const k of TUNING_KEYS) if (raw[k] !== undefined && raw[k] !== null && raw[k] !== '') out[k] = clampTuning(k, raw[k]);
  if (Array.isArray(raw.trustedHosts)) out.trustedHosts = raw.trustedHosts.map(str).filter(Boolean);

  // 工作区列表**无论来自 raw 还是 defaults 都要逐项补齐**默认值。
  // 曾经只在 raw.workspaces 存在时才 map，于是"没写 config"的默认工作区缺了
  // auto/autoRef/autoArch —— 派生 agent 时没带 --auto，门禁静默变成关，面板显示"关"。
  // 只有在**没提供** workspaces 字段时才回退到默认列表；显式传空数组要原样保留，
  // 好让调用方（面板保存）能被明确拒绝，而不是被悄悄替换成默认值。
  const list = Array.isArray(raw.workspaces) ? raw.workspaces : out.workspaces;
  out.workspaces = list
    .filter((w) => w && typeof w === 'object' && str(w.root) && isSafeRepoRoot(str(w.root)))
    .map((w) => ({
      name: str(w.name) || str(w.root),
      root: str(w.root),
      // 工作区级 wslRepo 同样过白名单：它是 `$HOME/<wslRepo>` 的一段目录名
      wslRepo: isSafeWslRepo(str(w.wslRepo)) ? str(w.wslRepo) : out.wslRepo,
      auto: typeof w.auto === 'boolean' ? w.auto : out.auto,
      trigger: ['push', 'commit', 'manual'].includes(w.trigger) ? w.trigger : out.trigger,
      autoRef: str(w.autoRef) || out.autoRef,
      autoArch: normalizeArchs(typeof w.autoArch === 'string' ? w.autoArch : out.autoArch),
    }));
  // 被拒的工作区**不能静默丢掉**：列表空掉的话调用方会以为"你删了工作区"，
  // 而真实原因是路径里带了引号/换行（几乎只可能是注入尝试或粘贴事故）。
  const rejected = list.filter((w) => w && typeof w === 'object' && str(w.root) && !isSafeRepoRoot(str(w.root))).length;
  if (rejected) out.rejectedWorkspaces = rejected;
  return out;
}
