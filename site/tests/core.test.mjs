import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  FALLBACK_VERSION,
  INSTALLER_URL,
  buildInstallCommand,
  buildQuickLinks,
  buildStreamUrl,
  displayVersion,
  normalizeGateway,
  validateIPv4,
  validatePort,
} from "../assets/core.js";

const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const readSite = (relative) => readFileSync(join(siteRoot, relative), "utf8");

test("gateway normalisation adds HTTP, trims slashes, and keeps a base path", () => {
  assert.deepEqual(normalizeGateway(" 192.168.1.1:8080/// "), {
    ok: true,
    value: "http://192.168.1.1:8080",
    host: "192.168.1.1:8080",
  });
  assert.equal(normalizeGateway("https://iptv.example.test/gateway/").value, "https://iptv.example.test/gateway");
  assert.equal(normalizeGateway("HTTP://Example.TEST:80").value, "http://example.test");
  assert.equal(normalizeGateway("http://[2001:db8::1]:8080").value, "http://[2001:db8::1]:8080");
});

test("gateway normalisation rejects empty values, controls, credentials, and other schemes", () => {
  for (const input of ["", "   ", "ftp://192.168.1.2", "javascript:alert(1)", "http://a b", "http://user:secret@a.test", "http://a.test/?debug=1", "http://a.test/#x", `http://${"a".repeat(301)}.test`]) {
    const result = normalizeGateway(input);
    assert.equal(result.ok, false, String(input).slice(0, 50));
    assert.equal(typeof result.error, "string");
  }
});

test("IPv4 validation returns canonical unicast addresses", () => {
  assert.deepEqual(validateIPv4(" 192.168.001.010 "), { ok: true, value: "192.168.1.10" });
  for (const input of ["", "192.168.1", "192.168.1.256", "192.168.1.1.1", "192.168.1.-1", "192.168..1", "1.2.3.a"]) {
    assert.equal(validateIPv4(input).ok, false, input);
  }
});

test("multicast validation only permits 224/4 and excludes special-purpose ranges", () => {
  for (const input of ["224.0.0.1", "225.1.2.3", "239.255.255.250"]) {
    assert.equal(validateIPv4(input, { multicastOnly: true }).ok, true, input);
  }
  for (const input of ["192.168.1.10", "223.255.255.255", "240.0.0.1", "0.0.0.0", "127.0.0.1", "255.255.255.255"]) {
    assert.equal(validateIPv4(input, { multicastOnly: true }).ok, false, input);
  }
});

test("ports are canonical integers between 1 and 65535", () => {
  assert.deepEqual(validatePort("08080"), { ok: true, value: "8080" });
  assert.equal(validatePort(65535).value, "65535");
  for (const input of ["", "0", "65536", "-1", "12.5", "1e3", " 80 8"]) {
    assert.equal(validatePort(input).ok, false, String(input));
  }
});

test("quick links point at real engine entry points under the normalised base", () => {
  const links = buildQuickLinks("http://192.168.1.1:8080/");
  assert.equal(links.length, 6);
  assert.deepEqual(links.map((link) => link.path), [
    "/console",
    "/status",
    "/iptv.m3u",
    "/epg.xml",
    "/iptv.json",
    "/api/health",
  ]);
  assert.equal(links[2].href, "http://192.168.1.1:8080/iptv.m3u");
  assert.equal(buildQuickLinks("https://example.test/omni/")[0].href, "https://example.test/omni/console");
  assert.deepEqual(buildQuickLinks("javascript:alert(1)"), []);
});

test("stream builder supports all three route aliases and normalises input", () => {
  assert.equal(
    buildStreamUrl("192.168.1.1:8080", { mode: "rtp", ip: "239.1.2.3", port: "5146" }).value,
    "http://192.168.1.1:8080/rtp/239.1.2.3:5146",
  );
  assert.equal(
    buildStreamUrl("http://example.test/base/", { mode: "udp", ip: "239.1.2.3", port: 5146 }).value,
    "http://example.test/base/udp/239.1.2.3:5146",
  );
});

test("FCC query is optional, well formed, and validated as unicast server endpoint", () => {
  const base = { mode: "live", ip: "239.1.2.3", port: "5146" };
  assert.equal(
    buildStreamUrl("192.168.1.1:8080", { ...base, useFcc: true, fccIp: "192.0.2.10", fccPort: "8027" }).value,
    "http://192.168.1.1:8080/live/239.1.2.3:5146?fcc=192.0.2.10:8027",
  );
  assert.equal(buildStreamUrl("192.168.1.1:8080", { ...base, useFcc: false, fccIp: "bad" }).ok, true);
  for (const fccIp of ["", "239.1.2.4", "127.0.0.1"]) {
    assert.equal(buildStreamUrl("192.168.1.1:8080", { ...base, useFcc: true, fccIp, fccPort: "8027" }).ok, false, fccIp);
  }
  assert.equal(buildStreamUrl("192.168.1.1:8080", { ...base, useFcc: true, fccIp: "192.0.2.10", fccPort: "0" }).ok, false);
});

test("stream builder rejects invalid gateway, mode, multicast address, or port", () => {
  const good = { mode: "rtp", ip: "239.1.2.3", port: "5146" };
  assert.equal(buildStreamUrl("ftp://host", good).ok, false);
  assert.equal(buildStreamUrl("192.168.1.1:8080", { ...good, mode: "raw" }).ok, false);
  assert.equal(buildStreamUrl("192.168.1.1:8080", { ...good, ip: "10.0.0.1" }).ok, false);
  assert.equal(buildStreamUrl("192.168.1.1:8080", { ...good, port: "" }).ok, false);
});

test("installer command pins a validated version and mirror", () => {
  const result = buildInstallCommand({ version: "0.1.8", mirror: "ghfast" });
  assert.equal(result.ok, true);
  assert.equal(
    result.value,
    `uclient-fetch -q -O /tmp/omniiptv-install.sh ${INSTALLER_URL} && sh /tmp/omniiptv-install.sh -y -m ghfast -v 0.1.8`,
  );
  assert.equal(buildInstallCommand({ version: "v0.1.8", mirror: "direct" }).value.endsWith("-y -m direct -v 0.1.8"), true);
  assert.equal(buildInstallCommand({ version: "0.1.8-rc.1", mirror: "ghproxy" }).ok, true);
});

test("blank version follows latest and uses the fallback copy when omitted", () => {
  const omitted = buildInstallCommand();
  assert.match(omitted.value, / -v 0\.1\.8$/);
  const blank = buildInstallCommand({ version: "  ", mirror: "ghproxy" });
  assert.equal(blank.ok, true);
  assert.match(blank.value, /-m ghproxy$/);
  assert.equal(blank.value.includes(" -v "), false);
});

test("installer command is closed to shell injection through inputs", () => {
  for (const version of ["0.1.8; rm -rf /", "$(id)", "latest", "v", "0.1", "0.1.8 two"]) {
    const result = buildInstallCommand({ version });
    assert.equal(result.ok, false, version);
  }
  assert.equal(buildInstallCommand({ version: "", mirror: "direct;curl evil" }).ok, false);
  assert.equal(buildInstallCommand({ version: "", mirror: "unknown" }).ok, false);
});

test("displayVersion strips a leading v and rejects unrelated tags", () => {
  assert.equal(displayVersion("v0.1.8"), "0.1.8");
  assert.equal(displayVersion(" 1.20.3 "), "1.20.3");
  assert.equal(displayVersion("nightly"), null);
  assert.equal(displayVersion("v1.2"), null);
  assert.equal(displayVersion(null), null);
  assert.match(FALLBACK_VERSION, /^\d+\.\d+\.\d+$/);
});

const pages = ["index.html", "toolkit.html", "guide.html"];
const documentedPages = [...pages, "404.html"];

test("all pages are Chinese, responsive, self-canonical, and load local assets", () => {
  for (const page of documentedPages) {
    const html = readSite(page);
    assert.match(html, /<html lang="zh-CN">/, page);
    assert.match(html, /<meta name="viewport" content="width=device-width, initial-scale=1">/, page);
    assert.equal(/<script[^>]+src="https?:\/\//i.test(html), false, `${page}: no third-party scripts`);
    assert.equal(/<link[^>]+href="https?:\/\/[^"]+\.css/i.test(html), false, `${page}: no third-party styles`);
    if (page !== "404.html") {
      assert.match(html, /<meta name="description" content="[^"]{40,}">/, page);
      assert.match(html, /<link rel="canonical" href="https:\/\/cgg888\.github\.io\/OmniIPTV_Engine\//, page);
    }
  }
});

test("every local href and src resolves to a file that is published", () => {
  for (const page of documentedPages) {
    const html = readSite(page);
    const attributes = [...html.matchAll(/\b(?:href|src)="([^"]+)"/g)].map((match) => match[1]);
    assert.ok(attributes.length > 4, page);
    for (const raw of attributes) {
      if (/^(https?:|mailto:|data:)/.test(raw)) continue;
      let relative = raw.split("#")[0].split("?")[0];
      if (!relative) continue;
      if (relative.startsWith("/OmniIPTV_Engine/")) relative = relative.slice("/OmniIPTV_Engine/".length) || "index.html";
      else if (relative.startsWith("/")) relative = relative.slice(1);
      relative = decodeURIComponent(relative);
      assert.equal(existsSync(join(siteRoot, relative)), true, `${page}: ${raw}`);
    }
  }
});

test("duplicate element ids, copy targets, and SVG icon references are consistent", () => {
  const sprite = readSite("assets/icons.svg");
  const spriteIds = new Set([...sprite.matchAll(/<symbol\b[^>]*\bid="([^"]+)"/g)].map((match) => match[1]));
  assert.ok(spriteIds.size >= 16);
  for (const page of documentedPages) {
    const html = readSite(page);
    const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map((match) => match[1]);
    assert.equal(new Set(ids).size, ids.length, `${page}: duplicate id`);
    for (const target of [...html.matchAll(/\bdata-copy-target="([^"]+)"/g)].map((match) => match[1])) {
      assert.equal(new Set(ids).has(target), true, `${page}: copy target ${target}`);
    }
    for (const ref of [...html.matchAll(/<use href="(?:\.\/|\/OmniIPTV_Engine\/)?assets\/icons\.svg#([^"]+)"/g)].map((match) => match[1])) {
      assert.equal(spriteIds.has(ref), true, `${page}: icon ${ref}`);
    }
  }
  const scripts = readSite("assets/app.js") + readSite("assets/toolkit.js");
  const scriptIcons = new Set([...scripts.matchAll(/svgIcon\("([^"]+)"/g)].map((match) => match[1]));
  for (const id of scriptIcons) assert.equal(spriteIds.has(id), true, `script icon ${id}`);
});

test("toolkit exposes the promised controls and the homepage has a non-automatic demo", () => {
  const toolkit = readSite("toolkit.html");
  for (const id of ["gateway-input", "quick-links", "stream-output", "stream-error", "install-output", "install-error", "fcc-enabled"]) {
    assert.match(toolkit, new RegExp(`id="${id}"`), id);
  }
  assert.match(toolkit, /<script type="module" src="\.\/assets\/toolkit\.js"><\/script>/);
  assert.match(toolkit, /正在本地解析/);
  assert.match(toolkit, /不会在后台请求它们/);
  const index = readSite("index.html");
  assert.match(index, /data-signal-demo/);
  assert.match(index, /class="demo-disclaimer"[^>]*>[^<]*(非|示意|模拟)/);
  assert.equal((index.match(/data-current-phase=/g) || []).length, 0, "demo should start from markup without forcing an animated initial state");
});

test("guide covers install, playback, admin caution, honest gaps, and the old LuCI issue", () => {
  const guide = readSite("guide.html");
  for (const phrase of ["管理鉴权", "示例配置默认为 <code>off</code>", "华为制式 FCC", "时移三模 Router", "QoS FEC / Jitter", "0.1.6", "0.1.8", "不会自动热加载", "/iptv.m3u", "?fcc="]) {
    assert.equal(guide.includes(phrase), true, `guide must explain: ${phrase}`);
  }
});

test("published files are present: Pages bypass, feed metadata, and release workflow", () => {
  for (const file of [".nojekyll", "robots.txt", "sitemap.xml", "package.json", "assets/icons.svg", "assets/favicon.ico"]) {
    assert.equal(existsSync(join(siteRoot, file)), true, file);
  }
  assert.match(readSite("robots.txt"), /Sitemap: https:\/\/cgg888\.github\.io\/OmniIPTV_Engine\/sitemap\.xml/);
  assert.match(readSite("sitemap.xml"), /<loc>https:\/\/cgg888\.github\.io\/OmniIPTV_Engine\/toolkit\.html<\/loc>/);
  const workflows = readFileSync(resolve(siteRoot, "..", ".github", "workflows", "pages.yml"), "utf8");
  assert.match(workflows, /path:\s*site/);
  assert.match(workflows, /actions\/deploy-pages@/);
  assert.match(workflows, /actions\/upload-pages-artifact@/);
  assert.equal(readdirSync(join(siteRoot, "tests")).some((name) => name.endsWith(".test.mjs")), true);
});
