/**
 * Pure, browser-independent helpers for the OmniIPTV Engine toolkit.
 * Nothing here performs a network request or persists user input.
 */

export const FALLBACK_VERSION = "0.1.14";
export const REPO_URL = "https://github.com/CGG888/OmniIPTV_Engine";
export const SITE_URL = "https://cgg888.github.io/OmniIPTV_Engine/";
export const INSTALLER_URL =
  "https://raw.githubusercontent.com/CGG888/OmniIPTV_Engine/refs/heads/main/packaging/openwrt/install.sh";

const MIRRORS = new Set(["direct", "ghproxy", "ghfast"]);
const STREAM_MODES = new Set(["rtp", "udp", "live"]);
const VERSION_PATTERN = /^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/;

/**
 * Parse a gateway address entered by the operator. A missing scheme defaults
 * to http://. Only plain HTTP(S) origins (optionally with a base path) pass.
 * @param {string} input
 * @returns {{ok: true, value: string, host: string} | {ok: false, error: string}}
 */
export function normalizeGateway(input) {
  let raw = String(input ?? "").trim();
  if (!raw) return { ok: false, error: "请输入网关地址，例如 192.168.1.1:8080。" };
  if (raw.length > 300) return { ok: false, error: "地址过长，请检查是否粘贴了多余内容。" };
  if (/[\s\u0000-\u001f]/.test(raw)) return { ok: false, error: "地址中不能包含空格或控制字符。" };
  if (!/^[a-z][a-z0-9+.-]*:\/\//i.test(raw)) raw = `http://${raw}`;
  let url;
  try {
    url = new URL(raw);
  } catch {
    return { ok: false, error: "无法解析该地址，请检查 IP、端口与路径。" };
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    return { ok: false, error: "仅支持 http:// 或 https:// 地址。" };
  }
  if (url.username || url.password) {
    return { ok: false, error: "请勿在地址中写入用户名或密码；管理令牌应在控制台内使用。" };
  }
  if (!url.hostname) return { ok: false, error: "缺少主机名或 IP 地址。" };
  if (url.search || url.hash) return { ok: false, error: "网关地址不能包含查询参数或 # 片段。" };
  const path = url.pathname.replace(/\/+$/, "");
  return { ok: true, value: `${url.origin}${path}`, host: url.host };
}

/**
 * Validate a dotted-quad IPv4 address and return its canonical form.
 * @param {string} input
 * @param {{multicastOnly?: boolean, unicastOnly?: boolean}} [options]
 */
export function validateIPv4(input, options = {}) {
  const value = String(input ?? "").trim();
  const parts = value.split(".");
  if (parts.length !== 4 || parts.some((p) => !/^\d{1,3}$/.test(p))) {
    return { ok: false, error: "请输入点分十进制 IPv4 地址。" };
  }
  const octets = parts.map(Number);
  if (octets.some((n) => n < 0 || n > 255)) {
    return { ok: false, error: "IPv4 每一段都必须在 0–255 之间。" };
  }
  const first = octets[0];
  if (options.multicastOnly && (first < 224 || first > 239)) {
    return { ok: false, error: "组播地址的第一段必须在 224–239 之间。" };
  }
  if (options.unicastOnly && first >= 224 && first <= 239) {
    return { ok: false, error: "这里需要单播 IPv4 地址，不能使用组播或保留范围。" };
  }
  if (first === 0 || first === 127 || first >= 240) {
    return { ok: false, error: "该地址属于保留或回环范围，不能作为示例组播/服务器地址。" };
  }
  return { ok: true, value: octets.join(".") };
}

/** @param {string} input */
export function validatePort(input) {
  const value = String(input ?? "").trim();
  if (!/^\d{1,5}$/.test(value)) return { ok: false, error: "端口必须是 1–65535 的整数。" };
  const number = Number(value);
  if (number < 1 || number > 65535) return { ok: false, error: "端口必须是 1–65535 的整数。" };
  return { ok: true, value: String(number) };
}

/** Escape a value for a CSS selector without embedding untrusted syntax. */
function escapeSelector(value) {
  if (globalThis.CSS && typeof globalThis.CSS.escape === "function") return globalThis.CSS.escape(value);
  return String(value).replace(/[^a-zA-Z0-9_-]/g, "\\$&");
}

/**
 * Build the six read-only entry points that the engine already serves.
 * @param {string} gateway A gateway accepted by normalizeGateway.
 */
export function buildQuickLinks(gateway) {
  const normalized = normalizeGateway(gateway);
  if (!normalized.ok) return [];
  const base = normalized.value;
  return [
    { id: "console", label: "控制台", path: "/console", hint: "频道 · 接口 · 设置", icon: "i-grid" },
    { id: "status", label: "运行状态", path: "/status", hint: "会话 · 码率 · 资源", icon: "i-monitor" },
    { id: "playlist", label: "M3U 订阅", path: "/iptv.m3u", hint: "电影电视壳 / 播放器", icon: "i-layers" },
    { id: "epg", label: "XMLTV 节目单", path: "/epg.xml", hint: "支持 x-tvg-url", icon: "i-book" },
    { id: "json", label: "JSON 频道表", path: "/iptv.json", hint: "TVBox / 影视壳", icon: "i-grid" },
    { id: "health", label: "健康检查", path: "/api/health", hint: "存活与基础状态", icon: "i-shield" },
  ].map((item) => ({ ...item, href: `${base}${item.path}` }));
}

/**
 * Build a direct multicast proxy URL, with an optional Telecom/ZTE FCC hint.
 * @param {string} gateway
 * @param {{ip: string, port: string|number, mode?: string, useFcc?: boolean, fccIp?: string, fccPort?: string|number}} options
 */
export function buildStreamUrl(gateway, options) {
  const normalized = normalizeGateway(gateway);
  if (!normalized.ok) return normalized;
  const mode = options.mode ?? "rtp";
  if (!STREAM_MODES.has(mode)) return { ok: false, error: "未知的路由前缀。" };
  const ip = validateIPv4(options.ip, { multicastOnly: true });
  if (!ip.ok) return ip;
  const port = validatePort(options.port);
  if (!port.ok) return port;
  let query = "";
  if (options.useFcc) {
    const fccIp = validateIPv4(options.fccIp, { unicastOnly: true });
    if (!fccIp.ok) return { ok: false, error: `FCC 服务地址：${fccIp.error}` };
    const fccPort = validatePort(options.fccPort);
    if (!fccPort.ok) return { ok: false, error: `FCC 服务端口：${fccPort.error}` };
    query = `?fcc=${fccIp.value}:${fccPort.value}`;
  }
  return {
    ok: true,
    value: `${normalized.value}/${mode}/${ip.value}:${port.value}${query}`,
  };
}

/**
 * Build a copy-ready OpenWrt installer command. The upstream script ships with
 * the repository and verifies release checksums by default.
 * @param {{version?: string, mirror?: string}} [options]
 */
export function buildInstallCommand(options = {}) {
  const rawVersion = String(options.version ?? FALLBACK_VERSION).trim();
  const version = rawVersion.replace(/^v/i, "");
  if ((rawVersion && !version) || (version && !VERSION_PATTERN.test(version))) {
    return { ok: false, error: "版本号格式应类似 0.1.14；留空则跟随最新正式版。" };
  }
  const mirror = options.mirror ?? "ghfast";
  if (!MIRRORS.has(mirror)) return { ok: false, error: "未知的下载通道。" };
  // The version is constrained by VERSION_PATTERN and mirror is allow-listed,
  // so neither can introduce shell syntax into this command. An empty version
  // deliberately omits -v so the installer resolves the latest release.
  const pinned = version ? ` -v ${version}` : "";
  return {
    ok: true,
    value:
      `uclient-fetch -q -O /tmp/omniiptv-install.sh ${INSTALLER_URL} && ` +
      `sh /tmp/omniiptv-install.sh -y -m ${mirror}${pinned}`,
  };
}

/** @param {string} tag */
export function displayVersion(tag) {
  const match = String(tag ?? "").trim().match(/^v?(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)$/);
  return match ? match[1] : null;
}

/**
 * Keep keyboard focus inside an element while a dialog is open.
 * @param {ParentNode} root
 * @param {KeyboardEvent} event
 */
export function trapFocus(root, event) {
  if (event.key !== "Tab") return;
  const nodes = [...root.querySelectorAll('a[href], button:not([disabled]), [tabindex]:not([tabindex="-1"])')].filter(
    (node) => !node.hasAttribute("hidden"),
  );
  if (!nodes.length) return;
  const first = nodes[0];
  const last = nodes[nodes.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}

// Keep the selector helper referenced by documentation tools that inspect exports.
export const _internal = { escapeSelector };
