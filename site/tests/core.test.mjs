import assert from "node:assert/strict";
import { createHash } from "node:crypto";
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
  assert.equal(omitted.value.endsWith(` -v ${FALLBACK_VERSION}`), true);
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

const pages = ["index.html", "toolkit.html", "guide.html", "config.html", "regions.html"];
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
  for (const phrase of ["管理鉴权", "示例配置与内置默认均为 <code>write</code>", "华为制式 FCC", "时移三模 Router", "QoS FEC / Jitter", "0.1.6", "0.1.8", "不会自动热加载", "/iptv.m3u", "?fcc="]) {
    assert.equal(guide.includes(phrase), true, `guide must explain: ${phrase}`);
  }
});

test("config page is wired into every primary navigation, footer, and the sitemap", () => {
  const currentTargets = { "index.html": "./index.html", "toolkit.html": "./toolkit.html", "guide.html": "./guide.html", "config.html": "./config.html", "regions.html": "./regions.html" };
  for (const page of pages) {
    const html = readSite(page);
    const nav = html.match(/<nav class="site-nav"[^>]*>([\s\S]*?)<\/nav>/);
    assert.ok(nav, `${page}: primary navigation exists`);
    const current = [...nav[1].matchAll(/<a href="([^"]+)" aria-current="page">([^<]+)<\/a>/g)];
    assert.equal(current.length, 1, `${page}: exactly one current navigation item`);
    assert.equal(current[0][1], currentTargets[page], `${page}: current item preserved`);
    if (page === "config.html") assert.equal(current[0][2], "配置文件");
    else if (page === "regions.html") assert.equal(current[0][2], "支持地区");
    if (page !== "config.html") {
      assert.ok(nav[1].includes('<a href="./config.html">配置文件</a>'), `${page}: links to the config page`);
    }
    if (page === "config.html") {
      assert.match(nav[1], /<a href="\.\/config\.html" aria-current="page">配置文件<\/a>/);
      assert.match(html, /<link rel="canonical" href="https:\/\/cgg888\.github\.io\/OmniIPTV_Engine\/config\.html">/);
      assert.match(html, /<meta property="og:url" content="https:\/\/cgg888\.github\.io\/OmniIPTV_Engine\/config\.html">/);
      assert.match(html, /<script type="module" src="\.\/assets\/app\.js"><\/script>/);
    }
    const footer = html.match(/<footer class="site-footer">([\s\S]*?)<\/footer>/);
    assert.ok(footer, `${page}: footer exists`);
    assert.ok(footer[1].includes('<a href="./config.html">配置文件</a>'), `${page}: footer Explore links to the config page`);
    assert.match(footer[1], /data-year>2026<\/span>/);
  }
  const sitemap = readSite("sitemap.xml");
  assert.match(sitemap, /<loc>https:\/\/cgg888\.github\.io\/OmniIPTV_Engine\/config\.html<\/loc>\s*<lastmod>2026-12-31<\/lastmod>/);
});

test("config reference has a table of contents for every section and lists the real TOML keys", () => {
  const config = readSite("config.html");
  const toc = config.match(/<nav class="guide-toc[^"]*"[^>]*>([\s\S]*?)<\/nav>/);
  assert.ok(toc, "table of contents exists");
  const expectedIds = ["overview", "wiring", "meta", "server", "portal", "network", "playback", "splice", "qos", "timeshift", "failover", "database", "epg", "epg-logo", "snapshot", "logging", "example", "security", "related"];
  assert.deepEqual([...toc[1].matchAll(/<a href="#([^"]+)">/g)].map((match) => match[1]), expectedIds);
  const sectionIds = [...config.matchAll(/<section class="guide-section" id="([^"]+)">/g)].map((match) => match[1]);
  assert.deepEqual(sectionIds, expectedIds);
  for (const id of expectedIds) assert.ok(toc[1].includes(`<a href="#${id}">`), `toc link #${id}`);
  for (const section of ["meta", "server", "portal", "network", "playback", "splice", "qos", "timeshift", "failover", "database", "epg", "epg.logo", "snapshot", "logging"]) {
    assert.ok(config.includes(`<span>[${section}]</span>`), `toc names [${section}]`);
  }
  for (const key of [
    "schema_version", "bind_address", "port", "admin_token_mode", "admin_token", "unicast_session_idle_secs", "cors_enabled", "allowed_origins", "rate_limit_rpm",
    "multicast_ttl", "multicast_recv_buffer_mb", "unicast_interface", "fcc_interface", "igmp_leave_delay_ms", "igmp_join_delay_ms", "strict_ts_probe", "upstream_user_agent", "upstream_referer", "auto_fallback",
    "legacy_migration", "symbolic_enabled", "export_style", "include_https", "upstream_private_allowlist", "max_concurrent_upstreams", "stream_idle_timeout_secs", "stream_slow_min_kbps", "stream_slow_grace_secs", "quality_probe_enabled", "quality_probe_timeout_ms", "quality_probe_concurrency", "max_storage_gb", "rtsp_url",
    "pipe_capacity_kb", "write_buffer_size_kb", "jitter_buffer_max", "jitter_buffer_watchdog_ms", "fec_enabled", "fec_primary_port", "fec_secondary_port", "fec_matrix_rows", "fec_matrix_cols", "fec_window_ms",
    "enabled", "default_mode", "seek_name", "seek_end_name", "seek_offset", "default_timezone", "catchup_fallback", "local_rolling", "storage_path", "chunk_size_mb", "retention_hours", "write_buffer_kb", "template",
    "watchdog_interval_ms", "switch_cooldown_ms", "circuit_breaker_max_failures", "circuit_breaker_cooldown_secs", "allow_supplement_failover", "allow_cross_operator_failover", "poll_interval_ms", "no_data_polls",
    "backend", "max_connections", "journal_mode", "synchronous", "fetch_hour", "prefetch_days", "past_days", "retention_days", "max_levenshtein_distance", "fts5_tokenizer", "failure_cooldown_min",
    "mode", "batch_concurrency", "request_timeout_ms", "retry_times", "max_bytes", "ffmpeg_path", "ffmpeg_args", "timeout_ms", "cache_ttl_ms", "max_concurrent", "max_width", "prefer", "gop_cache_kb",
    "level", "format", "max_file_size_mb", "max_files",
  ]) {
    assert.ok(config.includes(key), `config reference documents key ${key}`);
  }
});

test("config reference explains the fixed snapshot colour filter and forbids user filters", () => {
  const config = readSite("config.html");
  assert.ok(config.includes("setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"));
  assert.ok(config.includes("setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,scale=&lt;max_width&gt;:-2"));
  assert.match(config, /href="https:\/\/github\.com\/stackia\/rtp2httpd\/issues\/814"[^>]*>stackia\/rtp2httpd issue #814<\/a>/);
  for (const phrase of ["p010le", "FFmpeg 7.x / 8.x", "swscale", "yuv420p", "setparams</code> 必须放在 <code>scale</code> 之前", "C ABI 与 CLI", "不要写 <code>-vf</code>、<code>-filter_complex</code>"]) {
    assert.ok(config.includes(phrase), `snapshot explanation: ${phrase}`);
  }
  const assignments = [...config.matchAll(/ffmpeg_args\s*=\s*"([^"]*)"/g)];
  assert.ok(assignments.length >= 2, "snapshot / example snippets show ffmpeg_args");
  for (const assignment of assignments) {
    assert.equal(/-(?:vf|filter_complex)\b/.test(assignment[1]), false, `ffmpeg_args must not set filters: ${assignment[1]}`);
  }
});

test("config reference keeps wiring, EPG windows, reload, and recovery claims honest", () => {
  const config = readSite("config.html");
  for (const phrase of [
    "没有文件监听或热重载", "未接线键总览：写了不等于生效", "仅解析未消费", "已弃用",
    "<code>[server.security]</code> 整节（CORS、来源白名单、限流）<strong>仅解析，未接线</strong>",
    "schema_version", "--config-check", "--config-migrate", "--db-repair", "--config-export", "--no-backup",
    "database disk image is malformed", ".corrupt-&lt;时间戳&gt;",
    "必须严格大于 past_days", "epg.retention_days must be greater than epg.past_days (the past window must still exist in epg_cache)",
    "prefetch_days", "0–30", "7–180", "1–365", "实时频道与节目的关联仍然只做名称归一化后的精确匹配",
    "与 <code>[epg].enabled</code> 相互独立", "不下载、不落盘", "不会自动清理旧日志", "不会按文件大小切分或轮转",
    "管理员鉴权不是播放鉴权", "不会因为管理员登录而被保护", "旧键，已弃用", "[failover.watchdog]", "数据库覆盖层优先于",
  ]) {
    assert.ok(config.includes(phrase), `config reference must state: ${phrase}`);
  }
});

test("supported regions page stays in sync with the open region list", () => {
  const regions = readSite("regions.html");
  for (const phrase of ["17 个内置门户档案", "8 种认证类型", "广东", "湖南", "四川", "海南", "上海", "北京", "山东", "河北", "湖北", "江苏", "重庆", "贵州", "江西", "吉林", "19 个市县", "21 地市州", "214 条"]) {
    assert.ok(regions.includes(phrase), `regions page mentions ${phrase}`);
  }
  assert.match(regions, /<a href="\.\/regions\.html" aria-current="page">支持地区<\/a>/);
  assert.ok(readSite("sitemap.xml").includes("OmniIPTV_Engine/regions.html"));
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

test("homepage embeds three self-hosted real-device recordings and credits the SrcBox player", () => {
  const index = readSite("index.html");
  const app = readSite("assets/app.js");
  const section = index.match(/<section[^>]*\bid="footage"[\s\S]*?<\/section>/)?.[0];
  assert.ok(section, "real-device footage section exists");
  assert.match(index, /<a href="#footage">实机实录<\/a>/);
  const sectionText = section.replace(/<[^>]+>/g, "");
  for (const phrase of ["实机录屏", "非模拟", "源匣（SrcBox）播放器", "libmpv", "WPF", "Windows IPTV"]) {
    assert.ok(sectionText.includes(phrase), `footage section states: ${phrase}`);
  }
  const credit = section.match(/<a class="footage-repo"[^>]*>/)?.[0] || "";
  assert.ok(credit.includes('href="https://github.com/CGG888/SrcBox"'));
  assert.match(credit, /target="_blank"/);
  assert.match(credit, /rel="noopener noreferrer"/);
  assert.ok(section.includes("github.com/CGG888/SrcBox"));
  const video = section.match(/<video[^>]*>/)?.[0] || "";
  for (const attr of ["controls", "playsinline", 'preload="metadata"', 'width="1280"', 'height="668"']) {
    assert.ok(video.includes(attr), `video has ${attr}`);
  }
  assert.doesNotMatch(video, /\bautoplay\b/i);
  const clips = [
    { key: "catchup", label: "回放", size: [7_000_000, 9_000_000] },
    { key: "fast-zapping", label: "快速切台", size: [7_500_000, 9_000_000] },
    { key: "timeshift", label: "时移", size: [7_500_000, 9_000_000] },
  ];
  for (const clip of clips) {
    assert.match(section, new RegExp(`<button[^>]*data-footage-choice="${clip.key}"`));
    assert.ok(section.includes(clip.label));
    for (const suffix of [".mp4", "-poster.webp"]) {
      const relative = `assets/video/${clip.key}${suffix}`;
      const file = join(siteRoot, relative);
      assert.equal(existsSync(file), true, relative);
      assert.ok(app.includes(`./${relative}`), `homepage player references ${relative}`);
      const bytes = readFileSync(file);
      assert.ok(bytes.length > 75_000 && bytes.length < 10_000_000, `${relative} web weight`);
      if (suffix === ".mp4") {
        assert.equal(bytes.subarray(4, 8).toString("ascii"), "ftyp");
        const moov = bytes.indexOf("moov");
        const mdat = bytes.indexOf("mdat");
        assert.ok(moov > 0 && mdat > moov, `${relative} streams progressively`);
        assert.ok(bytes.length >= clip.size[0] && bytes.length <= clip.size[1]);
      } else {
        assert.equal(bytes.subarray(0, 4).toString("ascii"), "RIFF");
        assert.equal(bytes.subarray(8, 12).toString("ascii"), "WEBP");
      }
    }
  }
});

test("homepage console tour embeds four real screenshots and the privacy-cut operations recording", () => {
  const index = readSite("index.html");
  const app = readSite("assets/app.js");
  const section = index.match(/<div class="ops-tour"[\s\S]*?<!-- /)?.[0] || index.slice(index.indexOf('<div class="ops-tour"'), index.indexOf('</dialog>'));
  assert.ok(section.includes("v0.1.10"));
  const text = section.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ");
  for (const phrase of ["从观看到掌控", "四张来自运行中", "2 分 10 秒的实操录屏", "已隐去敏感弹窗", "敏感字段已脱敏", "操作录屏为无声实录", "仅作界面演示"]) {
    assert.ok(text.includes(phrase), `console tour states: ${phrase}`);
  }
  const video = section.match(/<video[^>]*data-ops-video[^>]*>/)?.[0] || "";
  for (const attr of ["controls", "playsinline", 'preload="metadata"', 'width="1080"', 'height="1538"', 'poster="./assets/video/operations-poster.webp"']) {
    assert.ok(video.includes(attr), `operations video has ${attr}`);
  }
  assert.doesNotMatch(video, /\bautoplay\b/i);
  assert.match(section, /<source src="\.\/assets\/video\/operations\.mp4" type="video\/mp4">/);

  const expected = {
    "assets/video/operations.mp4": "7fd2cfa1642b43f565890c0ec70168f5d60ce7061d0c71f03c69693671170e05",
    "assets/video/operations-poster.webp": "7d69854aa8189a55e9f61ff1bdc2240752cbec4c4bdf52df2092886bc94d17ff",
    "assets/screens/overview.webp": "355d1d18eda443db447498e72b436e9f372f6b660ed5ad378e4465c552fc863e",
    "assets/screens/status.webp": "4b9a50ca46dcb593436088d1631779241e96dee5fda835b2210f8a4c309860cf",
    "assets/screens/channels.webp": "64784c9bc68075cc7a74f6bdd5b1758c15dcd86b617af94e8c7d116060b7977b",
    "assets/screens/settings.webp": "af212aa9650fb38bf49e629dcca9722e29f868cd0c8ba3b436cb4c0294c363b0",
  };
  for (const [relative, digest] of Object.entries(expected)) {
    const file = join(siteRoot, relative);
    assert.equal(existsSync(file), true, relative);
    const bytes = readFileSync(file);
    assert.equal(createHash("sha256").update(bytes).digest("hex"), digest, `${relative} matches reviewed public cut`);
    assert.ok(index.includes(`./${relative}`), `homepage references ${relative}`);
    if (relative.endsWith(".webp")) {
      assert.equal(bytes.subarray(0, 4).toString("ascii"), "RIFF");
      assert.equal(bytes.subarray(8, 12).toString("ascii"), "WEBP");
    } else {
      assert.equal(bytes.subarray(4, 8).toString("ascii"), "ftyp");
      const moov = bytes.indexOf("moov");
      const mdat = bytes.indexOf("mdat");
      assert.ok(moov > 0 && mdat > moov, "operations recording streams progressively");
      assert.ok(bytes.length > 3_500_000 && bytes.length < 4_500_000, "operations recording stays lightweight");
    }
  }
  assert.equal(existsSync(join(siteRoot, "assets/video/OmniIPTV.mp4")), false, "raw pre-edit recording is never published");
  const names = [...section.matchAll(/class="ops-shot-name">([^<]+)</g)].map((m) => m[1]);
  assert.deepEqual(names, ["运行总览", "运行状态", "频道管理", "运营商鉴权"]);
  const links = [...section.matchAll(/<a class="ops-shot"[^>]*>/g)].map((m) => m[0]);
  assert.equal(links.length, 4);
  for (const link of links) {
    assert.match(link, /target="_blank"/);
    assert.match(link, /rel="noopener noreferrer"/);
    assert.match(link, /aria-label="放大查看/);
  }
  assert.match(section, /<img[^>]*loading="lazy"/);
  assert.match(index, /<dialog class="ops-lightbox" data-ops-lightbox/);
  for (const marker of ["showModal", "data-ops-shot", "data-lightbox-next", "data-lightbox-prev", "ArrowLeft", "ArrowRight"]) {
    assert.ok(app.includes(marker), `console lightbox behavior includes ${marker}`);
  }
});
