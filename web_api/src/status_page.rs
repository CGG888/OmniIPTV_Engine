//! Standalone connection status page.
//!
//! A self-contained (zero external dependency) dark-theme HTML page served at
//! `GET /status`. It polls the `GET /api/diag` JSON endpoint every 2 seconds
//! and renders live connection diagnostics:
//! - client stream subscriptions per multicast channel (incl. per-client list)
//! - upstream multicast group lifecycle / stream format / throughput
//! - WebSocket console connection count and database pool usage
//! - per-logical-channel source health and circuit breaker state

/// Inline HTML/CSS/JS. Raw-string delimited with `r##"..."##`; the content
/// intentionally never contains the `"##` sequence.
pub const HTML: &str = r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>OmniIPTV Engine · 连接状态</title>
<link rel="icon" type="image/x-icon" href="/favicon.ico">
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    background: #0b1120; color: #e2e8f0;
    font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    font-size: 14px; min-height: 100vh;
  }
  .wrap { max-width: 1200px; margin: 0 auto; padding: 20px 16px 60px; }
  header { display: flex; align-items: center; justify-content: space-between;
    border-bottom: 1px solid #1e293b; padding-bottom: 14px; margin-bottom: 18px; flex-wrap: wrap; gap: 8px; }
  h1 { font-size: 20px; font-weight: 700; display: flex; align-items: center; gap: 10px; }
  h1 > svg { width: 32px; height: 32px; flex: none; }
  h1 small { color: #64748b; font-weight: 500; margin-left: 2px; font-size: 13px; }
  .conn { display: inline-flex; align-items: center; gap: 8px; font-size: 13px; color: #94a3b8; }
  .dot { width: 9px; height: 9px; border-radius: 50%; display: inline-block; background: #f87171; }
  .dot.ok { background: #4ade80; box-shadow: 0 0 6px #4ade80; }
  .conn.paused .dot { background: #fbbf24; box-shadow: none; }
  .controls { display: flex; gap: 10px; align-items: center; }
  button {
    background: #1e293b; color: #e2e8f0; border: 1px solid #334155;
    border-radius: 6px; padding: 6px 12px; font-size: 13px; cursor: pointer;
  }
  button:hover { background: #334155; }
  .err { display: none; background: #7f1d1d; border: 1px solid #b91c1c; color: #fecaca;
    border-radius: 8px; padding: 10px 14px; margin-bottom: 14px; }
  .err.show { display: block; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(160px, 1fr)); gap: 12px; margin-bottom: 20px; }
  .card { background: #0f172a; border: 1px solid #1e293b; border-radius: 10px; padding: 14px 16px; }
  .card .lbl { color: #94a3b8; font-size: 12px; margin-bottom: 6px; }
  .card .val { font-size: 24px; font-weight: 700; }
  .card .hint { color: #64748b; font-size: 11px; margin-top: 4px; }
  .card.warn .val { color: #fbbf24; }
  .card.bad  .val { color: #f87171; }
  .panel { background: #0f172a; border: 1px solid #1e293b; border-radius: 10px; margin-bottom: 18px; overflow: hidden; }
  .panel > h2 { font-size: 15px; font-weight: 600; padding: 12px 16px; border-bottom: 1px solid #1e293b;
    display: flex; align-items: center; gap: 8px; }
  .panel > h2 .count { color: #64748b; font-size: 12px; font-weight: 400; }
  .panel > h2 .right { margin-left: auto; color: #64748b; font-weight: 400; font-size: 12px; }
  table { width: 100%; border-collapse: collapse; }
  th { text-align: left; color: #64748b; font-size: 12px; font-weight: 600;
    padding: 8px 16px; border-bottom: 1px solid #1e293b; white-space: nowrap; }
  td { padding: 9px 16px; border-bottom: 1px solid #111c2f; vertical-align: top; }
  tr:last-child td { border-bottom: none; }
  td.num, th.num { text-align: right; font-variant-numeric: tabular-nums; }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 12.5px; }
  .badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 12px; white-space: nowrap; }
  .b-green  { background: #14532d; color: #86efac; }
  .b-amber  { background: #713f12; color: #fde68a; }
  .b-red    { background: #7f1d1d; color: #fecaca; }
  .b-blue   { background: #1e3a8a; color: #bfdbfe; }
  .b-gray   { background: #334155; color: #cbd5e1; }
  .empty { color: #64748b; text-align: center; padding: 22px; }
  .detail-row > td { background: #0b1526; }
  .subs { margin: 6px 0; font-size: 12.5px; color: #94a3b8; }
  .subs .peer { color: #e2e8f0; font-family: ui-monospace, Menlo, Consolas, monospace; }
  .chan-click { cursor: pointer; }
  .src-line { font-size: 12.5px; color: #94a3b8; margin: 3px 0; display: flex; gap: 6px; align-items: center; flex-wrap: wrap; }
  .src-url { color: #64748b; font-family: ui-monospace, Menlo, Consolas, monospace; font-size: 11.5px;
    word-break: break-all; }
  .counters { display: flex; flex-wrap: wrap; gap: 18px; color: #94a3b8; font-size: 12px; padding: 10px 16px;
    border-top: 1px solid #1e293b; }
  .counters b { color: #e2e8f0; font-weight: 600; }
  footer { color: #475569; font-size: 12px; text-align: center; margin-top: 24px; }
  .chan-tag { margin-top: 4px; color: #7dd3fc; font-size: 11.5px; line-height: 1.6; }
  .card.warn2 { border-color: #b45309; }
  .card.warn2 .val { color: #fbbf24; }
  .trend { display: flex; gap: 14px; flex-wrap: wrap; padding: 12px 16px; }
  .trend-box { flex: 1 1 300px; min-width: 260px; }
  .trend-box .ttl { color: #94a3b8; font-size: 12px; margin-bottom: 5px; display: flex; gap: 8px; align-items: center; }
  .trend-box .ttl .now { margin-left: auto; font-variant-numeric: tabular-nums; color: #e2e8f0; }
  canvas.trend-cv { width: 100%; height: 60px; display: block; background: #0b1526;
    border: 1px solid #1e293b; border-radius: 6px; }
  .tblwrap { overflow-y: auto; overflow-x: auto; }
  .tblwrap thead th { position: sticky; top: 0; background: #0f172a; z-index: 1; }
  .logbar { display: flex; flex-wrap: wrap; gap: 8px; align-items: center;
    padding: 8px 16px; border-bottom: 1px solid #1e293b; }
  .logbar select, .logbar input[type="text"] { background: #0d1526; color: #e2e8f0;
    border: 1px solid #334155; border-radius: 6px; padding: 4px 8px; font-size: 12px; outline: none; }
  .logbar select:focus, .logbar input[type="text"]:focus { border-color: #3da9fc; }
  .chkLbl { display: inline-flex; gap: 4px; align-items: center; color: #94a3b8; font-size: 12px; }
  .logbox { max-height: 380px; overflow-y: auto; background: #0b1526;
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 11.5px; line-height: 1.55; padding: 6px 12px; }
  .logline { display: flex; gap: 8px; align-items: baseline; white-space: pre-wrap;
    word-break: break-all; padding: 1px 0; }
  .lg-ts { color: #64748b; font-size: 10.5px; flex: 0 0 auto; white-space: nowrap; }
  .lg-badge { display: inline-block; min-width: 46px; text-align: center; flex: 0 0 auto;
    border-radius: 4px; font-size: 10px; font-weight: 700; padding: 1px 4px; line-height: 1.5; }
  .lg-mod { color: #93c5fd; flex: 0 0 auto; }
  .lg-msg { color: #e2e8f0; flex: 1 1 auto; }
  .lg-error .lg-msg { color: #fca5a5; } .lg-error .lg-badge { background: #7f1d1d; color: #fecaca; }
  .lg-warn  .lg-msg { color: #fcd34d; } .lg-warn  .lg-badge { background: #713f12; color: #fde68a; }
  .lg-info  .lg-msg { color: #e2e8f0; } .lg-info  .lg-badge { background: #1e3a8a; color: #bfdbfe; }
  .lg-debug .lg-msg { color: #94a3b8; } .lg-debug .lg-badge { background: #334155; color: #cbd5e1; }
  .lg-trace .lg-msg { color: #64748b; } .lg-trace .lg-badge { background: #1e293b; color: #64748b; }
  .logmeta { color: #64748b; font-size: 11px; padding: 6px 16px; border-top: 1px solid #1e293b;
    word-break: break-all; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <h1><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512"><defs><linearGradient id="ring" x1="86" y1="120" x2="440" y2="400" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#4F46E5"/><stop offset="45%" stop-color="#6366F1"/><stop offset="75%" stop-color="#8B5CF6"/><stop offset="100%" stop-color="#A855F7"/></linearGradient><radialGradient id="coreGlow" cx="50%" cy="50%" r="50%"><stop offset="0%" stop-color="#7C3AED" stop-opacity="0.45"/><stop offset="55%" stop-color="#6D28D9" stop-opacity="0.15"/><stop offset="100%" stop-color="#6D28D9" stop-opacity="0"/></radialGradient><filter id="soft" x="-30%" y="-30%" width="160%" height="160%"><feGaussianBlur stdDeviation="4"/></filter><filter id="dotGlow" x="-200%" y="-200%" width="500%" height="500%"><feGaussianBlur stdDeviation="9"/></filter><filter id="triShadow" x="-30%" y="-30%" width="160%" height="160%"><feDropShadow dx="0" dy="6" stdDeviation="9" flood-color="#1E1B4B" flood-opacity="0.45"/></filter></defs><circle cx="256" cy="256" r="170" fill="none"
          stroke="#A5B4FC" stroke-opacity="0.18" stroke-width="2.5"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="url(#ring)" stroke-width="11" stroke-linecap="round"
          pathLength="100" stroke-dasharray="27 73" transform="rotate(-90 256 256)"
          opacity="0.95"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="#A855F7" stroke-width="22" stroke-linecap="round"
          pathLength="100" stroke-dasharray="25 75" transform="rotate(-90 256 256)"
          opacity="0.14" filter="url(#soft)"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="url(#ring)" stroke-width="9" stroke-linecap="round"
          pathLength="100" stroke-dasharray="18 82" transform="rotate(30 256 256)"
          opacity="0.7"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="url(#ring)" stroke-width="8" stroke-linecap="round"
          pathLength="100" stroke-dasharray="15 85" transform="rotate(150 256 256)"
          opacity="0.9"/><circle cx="171" cy="109" r="16" fill="#22D3EE" opacity="0.28" filter="url(#dotGlow)"/><circle cx="171" cy="109" r="7.5" fill="#E0F2FE"/><circle cx="171" cy="109" r="3.5" fill="#FFFFFF"/><circle cx="256" cy="256" r="120" fill="url(#coreGlow)"/><polygon points="226,216 226,296 286,256"
           fill="#FFFFFF" filter="url(#triShadow)"/></svg>OmniIPTV Engine<small>连接状态 / 实时诊断</small></h1>
    <div class="controls">
      <span id="conn" class="conn"><span class="dot"></span><span id="connTxt">连接中…</span></span>
      <label style="color:#94a3b8;font-size:13px">刷新
        <select id="refreshSel" title="页面刷新间隔" style="background:#1e293b;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:5px 6px;font-size:13px;margin-left:4px">
          <option value="0.5">0.5秒</option>
          <option value="1">1秒</option>
          <option value="2" selected>2秒</option>
          <option value="3">3秒</option>
          <option value="5">5秒</option>
          <option value="10">10秒</option>
        </select>
      </label>
      <button id="pauseBtn" type="button">暂停刷新</button>
    </div>
  </header>

  <div id="err" class="err"></div>

  <section class="grid">
    <div class="card" id="t-sub"><div class="lbl">播放订阅连接</div><div class="val">-</div><div class="hint">所有频道观看客户端总数</div></div>
    <div class="card" id="t-ch"><div class="lbl">已加入组播组</div><div class="val">-</div><div class="hint">IGMP 上游通道（含 draining）</div></div>
    <div class="card" id="t-ws"><div class="lbl">WebSocket 控制台</div><div class="val">-</div><div class="hint">/api/ws 客户端数</div></div>
    <div class="card" id="t-db"><div class="lbl">数据库连接池</div><div class="val">-</div><div class="hint" id="dbHint">open / idle</div></div>
    <div class="card" id="t-src"><div class="lbl">逻辑频道</div><div class="val">-</div><div class="hint">含源的频道总数</div></div>
    <div class="card" id="t-drop"><div class="lbl">慢客户端丢弃</div><div class="val">-</div><div class="hint" id="dropHint">累计 / 近期速率</div></div>
    <div class="card" id="t-cpu"><div class="lbl">CPU 占用</div><div class="val">-</div><div class="hint" id="cpuHint">系统负载</div></div>
    <div class="card" id="t-mem"><div class="lbl">内存占用</div><div class="val">-</div><div class="hint" id="memHint">引擎 RSS / 系统可用</div></div>
    <div class="card" id="t-rx"><div class="lbl">下行 RX</div><div class="val">-</div><div class="hint" id="rxHint">网卡接收 · 自启动累计</div></div>
    <div class="card" id="t-tx"><div class="lbl">上行 TX</div><div class="val">-</div><div class="hint" id="txHint">网卡发送 · 自启动累计</div></div>
    <div class="card" id="t-redir"><div class="lbl">源准入重定向</div><div class="val">-</div><div class="hint">备份源 302 累计</div></div>
    <div class="card" id="t-rej"><div class="lbl">无源目标拒绝</div><div class="val">-</div><div class="hint">无 active 组播 503 累计</div></div>
  </section>

  <section class="panel">
    <h2>资源与带宽趋势 <span class="count">CPU · 内存 · 网卡上下行</span>
      <span class="right">RX = 引擎接收(组播进入) · TX = 引擎发送(向客户端)</span></h2>
    <div class="trend">
      <div class="trend-box">
        <div class="ttl">CPU <span class="mono">系统</span><span class="now" id="trCpuNow">-</span></div>
        <canvas id="trCpu" class="trend-cv" height="60"></canvas>
      </div>
      <div class="trend-box">
        <div class="ttl">带宽 <span class="mono">RX 下行 / TX 上行</span><span class="now" id="trNetNow">-</span></div>
        <canvas id="trNet" class="trend-cv" height="60"></canvas>
      </div>
      <div class="trend-box">
        <div class="ttl">引擎进程 <span class="mono">CPU vs RSS</span><span class="now" id="trProcNow">-</span></div>
        <canvas id="trProc" class="trend-cv" height="60"></canvas>
      </div>
    </div>
  </section>

  <section class="panel">
    <h2>播放客户端订阅 <span class="count" id="subCount"></span>
      <span class="right">容量: <span id="capTxt">-</span></span></h2>
    <div class="tblwrap" id="chTblWrap">
      <table>
        <thead>
          <tr>
            <th>组播频道</th><th>所属频道</th><th>状态</th><th>流格式</th>
            <th class="num">观看</th><th class="num">包/秒</th><th class="num">速率</th>
            <th class="num">丢弃</th><th class="num">存活</th>
          </tr>
        </thead>
        <tbody id="chanBody"></tbody>
      </table>
    </div>
    <div class="counters">
      <span>累计驱逐(drain shed): <b id="cShed">0</b></span>
      <span>IGMP 续订: <b id="cRefresh">0</b></span>
      <span>续订失败: <b id="cRefreshFail">0</b></span>
      <span>同频道源重定向: <b id="cRedirect">0</b></span>
      <span>无源目标拒绝: <b id="cReject">0</b></span>
      <span>运行时长: <b id="cUptime">-</b></span>
    </div>
  </section>

  <section class="panel">
    <h2>逻辑频道 · 源健康与熔断器 <span class="count" id="srcCount"></span></h2>
    <div class="tblwrap" id="srcTblWrap">
      <table>
        <thead>
          <tr><th>频道</th><th>异常源 / 状态</th><th>熔断器</th></tr>
        </thead>
        <tbody id="srcBody"></tbody>
      </table>
    </div>
    <div id="srcEmpty" class="empty" style="display:none">暂无频道数据（可先通过 /console 导入 M3U）</div>
    <div class="counters"><span>完整频道与源管理请使用 <a href="/console" style="color:#60a5fa">/console 控制台</a></span></div>
  </section>

  <section class="panel">
    <h2>运行日志 <span class="count">tail [logging].dir</span>
      <span class="right">等级为显示过滤 · 捕获级别取决于 config.toml [logging].level</span></h2>
    <div class="logbar">
      <select id="logFile" title="日志文件（默认最新）"></select>
      <select id="logLevel" title="只显示 ≥ 该级别">
        <option value="all">全部级别</option>
        <option value="trace">TRACE</option>
        <option value="debug">DEBUG</option>
        <option value="info" selected>INFO</option>
        <option value="warn">WARN</option>
        <option value="error">ERROR</option>
      </select>
      <input type="text" id="logQ" placeholder="关键字过滤…" style="width:150px">
      <button id="logClear" type="button">清屏</button>
      <label class="chkLbl"><input type="checkbox" id="logFollow" checked> 自动滚动</label>
      <button id="logBottom" type="button">回到底部</button>
    </div>
    <div id="logBox" class="logbox"><div class="empty">日志加载中…</div></div>
    <div id="logMeta" class="logmeta"></div>
  </section>

  <footer>数据每 2 秒刷新 · OmniIPTV Engine /api/diag</footer>
</div>

<script>
(function () {
  "use strict";
  var POLL_MS = 2000;
  var paused = false;
  var prev = {};      // channelKey -> { ts, packets, bytes }
  var openKeys = {};  // channelKey -> whether the subscriber detail is expanded
  var timer = null;

  var $ = function (id) { return document.getElementById(id); };

  // ---- log viewer state ----
  var logFiles = [];
  var logCurFile = "";
  var logPinned = true;
  var lastLog = null;
  var MAX_LOG_ROWS = 1500;   // DOM row cap (drop oldest silently)
  var logSig = "";           // last-applied filter signature (file|level|q)
  var logShownFile = "";     // last-rendered file name
  var logSeen = 0;           // how many source lines are already rendered
  var LOG_WEIGHT = { trace: 0, debug: 1, info: 2, warn: 3, error: 4 };
  var LOG_CLS = ["lg-trace", "lg-debug", "lg-info", "lg-warn", "lg-error"];

  // ---- host-metric history & helpers (CPU / mem / NIC RX-TX) ----
  var histCpu = [], histProc = [], histRx = [], histTx = [];
  var HIST_MAX = 120;
  var lastPollAt = 0;
  var prevDropSum = null;

  function fmtBps(v) {
    v = v || 0;
    if (v >= 1e9) return (v / 1e9).toFixed(2) + " GB/s";
    if (v >= 1e6) return (v / 1e6).toFixed(2) + " MB/s";
    if (v >= 1e3) return (v / 1e3).toFixed(1) + " KB/s";
    return Math.round(v) + " B/s";
  }
  function fmtGB(v) { return (v / 1e9).toFixed(2) + " GB"; }

  // Draw one or two series as a line chart on the given canvas.
  function drawSeries(canvas, series, fixedMax) {
    if (!canvas) return;
    var ctx = canvas.getContext("2d");
    var dpr = window.devicePixelRatio || 1;
    var cw = canvas.clientWidth || 300;
    var ch = canvas.clientHeight || 60;
    canvas.width = Math.round(cw * dpr);
    canvas.height = Math.round(ch * dpr);
    ctx.scale(dpr, dpr);
    ctx.clearRect(0, 0, cw, ch);
    var max = fixedMax;
    if (!max) {
      max = 10;
      series.forEach(function (s) {
        s.data.forEach(function (v) { if (v > max) max = v; });
      });
      max *= 1.1;
    }
    if (max <= 0) max = 1;
    var n = 0;
    series.forEach(function (s) { n = Math.max(n, s.data.length); });
    if (n < 2) return;
    var pad = 2;
    series.forEach(function (s) {
      var pts = s.data.length;
      ctx.strokeStyle = s.color;
      ctx.lineWidth = 1.5;
      ctx.beginPath();
      for (var i = 0; i < pts; i++) {
        var x = pad + (i / (n - 1)) * (cw - pad * 2);
        var y = ch - pad - (Math.max(0, Math.min(s.data[i], max)) / max) * (ch - pad * 2);
        if (i === 0) ctx.moveTo(x, y); else ctx.lineTo(x, y);
      }
      ctx.stroke();
    });
  }

  function renderSys(s) {
    if (!s) return;
    var cpuEl = $("t-cpu"), memEl = $("t-mem"),
        rxEl = $("t-rx"), txEl = $("t-tx");

    var cpu = s.cpu_pct || 0, proc = s.proc_cpu_pct || 0;
    cpuEl.querySelector(".val").textContent = cpu.toFixed(0) + "%";
    $("cpuHint").textContent = "系统负载 · 引擎进程 " + proc.toFixed(0) + "% / " + (s.ncpu || 1) + " 核";
    cpuEl.classList.remove("warn", "bad", "warn2");
    if (cpu > 90) cpuEl.classList.add("bad");
    else if (cpu > 70) cpuEl.classList.add("warn2");

    var rss = s.proc_rss_kb || 0, mt = s.mem_total_kb || 0, ma = s.mem_avail_kb || 0;
    memEl.querySelector(".val").textContent = (rss / 1024).toFixed(1) + " MB";
    var usedPct = mt ? (100 * (mt - ma) / mt) : 0;
    $("memHint").textContent = "引擎 RSS · 系统已用 " + usedPct.toFixed(0) + "% (可用 " +
      (ma / 1048576).toFixed(1) + "G / " + (mt / 1048576).toFixed(1) + "G)";
    memEl.classList.remove("warn", "bad", "warn2");
    if (usedPct > 90) memEl.classList.add("bad");
    else if (usedPct > 75) memEl.classList.add("warn2");

    var rx = s.net_rx_bps || 0, tx = s.net_tx_bps || 0;
    rxEl.querySelector(".val").textContent = fmtBps(rx);
    txEl.querySelector(".val").textContent = fmtBps(tx);
    $("rxHint").textContent = "引擎接收(组播进入) · 累计 " + fmtGB(s.net_rx_total || 0);
    $("txHint").textContent = "引擎发送(向客户端) · 累计 " + fmtGB(s.net_tx_total || 0);

    // History for the trend canvases.
    var now = Date.now();
    var dt = lastPollAt ? (now - lastPollAt) / 1000 : 0;
    lastPollAt = now;
    histCpu.push(cpu); histProc.push(proc); histRx.push(rx); histTx.push(tx);
    if (histCpu.length > HIST_MAX) histCpu.shift();
    if (histProc.length > HIST_MAX) histProc.shift();
    if (histRx.length > HIST_MAX) histRx.shift();
    if (histTx.length > HIST_MAX) histTx.shift();

    drawSeries($("trCpu"), [{ data: histCpu, color: "#60a5fa" }], 100);
    drawSeries($("trNet"), [
      { data: histRx, color: "#34d399" },
      { data: histTx, color: "#fbbf24" },
    ], 0);
    drawSeries($("trProc"), [{ data: histProc, color: "#c084fc" }], 0);
    $("trCpuNow").textContent = "系统 " + cpu.toFixed(0) + "%";
    $("trNetNow").textContent = fmtBps(rx) + " / " + fmtBps(tx);
    $("trProcNow").textContent = "进程 " + proc.toFixed(0) + "% · " +
      (rss / 1024).toFixed(1) + "MB";
  }

  function esc(s) {
    return String(s).replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }
  function fmtDur(s) {
    s = Math.max(0, Math.floor(s));
    var d = Math.floor(s / 86400), h = Math.floor(s % 86400 / 3600), m = Math.floor(s % 3600 / 60);
    if (d > 0) return d + "天 " + h + "小时";
    if (h > 0) return h + "小时 " + m + "分";
    if (m > 0) return m + "分 " + (s % 60) + "秒";
    return s + "秒";
  }
  function fmtRate(kbps) {
    if (kbps >= 1024) return (kbps / 1024).toFixed(2) + " Mbps";
    return Math.round(kbps) + " kbps";
  }
  function badge(lifecycle) {
    var map = { active: ["b-green", "播放中"], draining: ["b-amber", "排空等待"],
                joining: ["b-blue", "加入中"], dying: ["b-gray", "关闭中"] };
    var m = map[lifecycle] || ["b-gray", lifecycle];
    return '<span class="badge ' + m[0] + '">' + m[1] + "</span>";
  }
  function modeTxt(mode) {
    var map = { raw_ts: "Raw TS", rtp: "TS-over-RTP", unknown: "未知" };
    return map[mode] || mode;
  }
  function healthBadge(h) {
    if (h === "healthy") return '<span class="badge b-green">Healthy</span>';
    if (h === "failed") return '<span class="badge b-red">Failed</span>';
    if (h && typeof h.degraded === "number")
      return '<span class="badge b-amber">Degraded ' + (h.degraded * 100).toFixed(1) + "%</span>";
    return '<span class="badge b-gray">?</span>';
  }
  function setConn(ok) {    var el = $("conn");
    var dot = el.querySelector(".dot");
    var txt = $("connTxt");
    if (paused) {
      el.classList.add("paused");
      txt.textContent = "已暂停";
    } else if (ok) {
      el.classList.remove("paused");
      dot.classList.add("ok");
      txt.textContent = "实时连接正常";
    } else {
      el.classList.remove("paused");
      dot.classList.remove("ok");
      txt.textContent = "引擎不可达";
    }
  }

  function buildDetail(ch) {
    var subs = ch.subscribers || [];
    var head = "";
    if (ch.channel) {
      head = '<div class="subs">所属频道: <b>' + esc(ch.channel.name || ("#" + ch.channel.id)) +
        "</b> · " + (ch.channel.role === "active" ? "当前源" : "备份源") + "</div>";
    }
    if (subs.length === 0) {
      return head + '<div class="subs">客户端：无客户端（等待播放器接入）</div>';
    }
    var html = head + '<div class="subs" style="margin-top:6px;font-weight:600">客户端（' +
      subs.length + "）：</div>";
    subs.forEach(function (s) {
      html += '<div class="subs" style="padding-left:12px"><span class="peer">' + esc(s.peer) +
        "</span> · 接入 " + fmtDur(s.connected_secs) +
        (s.idle_secs > 3 ? " · 空闲 " + fmtDur(s.idle_secs) : "") +
        ' <button class="kickOne" type="button" data-ip="' + esc(ch.multicast_ip) +
        '" data-port="' + esc(String(ch.port)) + '" data-peer="' + esc(s.peer) +
        '" style="margin-left:6px;padding:1px 8px;font-size:11px;color:#fecaca;background:#7f1d1d;border:1px solid #991b1b;border-radius:6px;cursor:pointer">断开</button></div>';
    });
    return html;
  }

  // 所属频道 cell: logical channel name + current/backup source badge with the
  // 1-based source number (当前源1 / 备份源2), or 未登记 for unbound addresses.
  function chanNameCell(t) {
    if (!t) return '<span class="badge b-gray">未登记频道</span>';
    var num = (t.index != null && t.index > 0) ? String(t.index) : "";
    var txt = t.role === "active" ? "当前源" : "备份源";
    var cls = t.role === "active" ? "b-blue" : "b-amber";
    return '<div style="font-weight:600">' + esc(t.name || ("#" + t.id)) + "</div>" +
      '<span class="badge ' + cls + '">' + txt + num + "</span>";
  }

  // Fixed-height panels: show ~VISIBLE_ROWS table rows by default and scroll
  // the rest inside the wrapper. Detail rows (expandable subscriber lists)
  // are not counted toward the row budget.
  var VISIBLE_ROWS = 5;
  function capRows(wrapId) {
    var wrap = document.getElementById(wrapId);
    if (!wrap) return;
    var rows = [];
    var trs = wrap.querySelectorAll("tbody > tr");
    for (var i = 0; i < trs.length; i++) {
      if (!trs[i].classList.contains("detail-row")) rows.push(trs[i]);
    }
    if (rows.length <= VISIBLE_ROWS) { wrap.style.maxHeight = ""; return; }
    var sumH = 0;
    var n = Math.min(VISIBLE_ROWS, rows.length);
    for (var j = 0; j < n; j++) sumH += (rows[j].offsetHeight || 0);
    var avgH = n ? sumH / n : 0;
    var thead = wrap.querySelector("thead");
    var headH = thead ? thead.offsetHeight || 0 : 0;
    wrap.style.maxHeight = Math.max(140, Math.ceil(headH + VISIBLE_ROWS * avgH + 2)) + "px";
  }

  function renderChannels(list) {
    var body = $("chanBody");
    body.innerHTML = "";
    var now = Date.now();
    var newRows = {};
    var viewers = 0;
    var activeGroups = 0;

    list.forEach(function (ch) {
      var key = (ch.interface || "*") + "|" + ch.multicast_ip + ":" + ch.port;
      viewers += ch.viewers || 0;
      if (ch.lifecycle === "active") activeGroups += 1;

      var p = prev[key];
      var pps = 0, kbps = 0;
      if (p && ch.packets_total >= p.packets && ch.bytes_total >= p.bytes) {
        var dt = (now - p.ts) / 1000;
        if (dt > 0) {
          pps = (ch.packets_total - p.packets) / dt;
          kbps = (ch.bytes_total - p.bytes) * 8 / 1000 / dt;
        }
      }
      prev[key] = { ts: now, packets: ch.packets_total, bytes: ch.bytes_total };

      var row = document.createElement("tr");
      row.className = "chan-click";
      var isOpen = !!openKeys[key];
      row.innerHTML =
        "<td><b>" + esc(ch.multicast_ip) + ":" + ch.port + "</b>" +
        (ch.interface ? '<div class="src-url">iface: ' + esc(ch.interface) + "</div>" : "") + "</td>" +
        "<td>" + chanNameCell(ch.channel) + "</td>" +
        "<td>" + badge(ch.lifecycle) + "</td>" +
        "<td>" + modeTxt(ch.mode) + "</td>" +
        '<td class="num">' + (ch.viewers || 0) + "</td>" +
        '<td class="num">' + (pps ? pps.toFixed(0) : "-") + "</td>" +
        '<td class="num">' + (kbps ? fmtRate(kbps) : "-") + "</td>" +
        '<td class="num">' + (ch.dropped_subs_total || 0) + "</td>" +
        '<td class="num">' + fmtDur(ch.age_secs || 0) + "</td>";

      var detail = document.createElement("tr");
      detail.className = "detail-row";
      detail.style.display = isOpen ? "" : "none";
      var detailCell = document.createElement("td");
      detailCell.colSpan = 9;
      detailCell.innerHTML = buildDetail(ch);
      detail.appendChild(detailCell);

      if (isOpen) row.style.background = "#16233c";

      row.addEventListener("click", function () {
        var show = detail.style.display === "none";
        openKeys[key] = show;
        detail.style.display = show ? "" : "none";
        row.style.background = show ? "#16233c" : "";
      });

      body.appendChild(row);
      body.appendChild(detail);
      newRows[key] = true;
    });

    // drop stale rate samples and expansion state for channels that left
    Object.keys(prev).forEach(function (k) { if (!newRows[k]) delete prev[k]; });
    Object.keys(openKeys).forEach(function (k) { if (!newRows[k]) delete openKeys[k]; });

    $("subCount").textContent = "共 " + viewers + " 个播放客户端 / " + activeGroups + " 个活动频道";
    $("t-sub").querySelector(".val").textContent = viewers;
    $("t-sub").classList.toggle("warn", viewers >= 0 && list.length > 0 && viewers === 0);
  }

  // Channels health panel: summary + issues only — never the full list.
  // Full channel/source browsing and management lives on /console.
  function isSrcIssue(h) {
    return h === "failed" ||
      (h && typeof h.degraded === "number" && h.degraded > 0);
  }

  function renderSources(list) {
    var body = $("srcBody");
    body.innerHTML = "";
    if (!list.length) {
      $("srcEmpty").style.display = "block";
      $("srcCount").textContent = "";
      return;
    }
    $("srcEmpty").style.display = "none";

    var total = list.length, multi = 0, issues = [];
    list.forEach(function (c) {
      var srcs = c.sources || [];
      if (srcs.length > 1) multi += 1;
      var cb = c.circuit || {};
      var bad = [];
      srcs.forEach(function (s, i) {
        if (isSrcIssue(s.health)) bad.push({ n: i + 1, h: s.health });
      });
      var noActive = srcs.length === 0 ||
        (typeof c.active_source === "number" && c.active_source >= srcs.length);
      if (cb.open || bad.length > 0 || noActive) {
        issues.push({ c: c, cb: cb, bad: bad, noActive: noActive });
      }
    });
    $("srcCount").textContent =
      "共 " + total + " 频道 · " + multi + " 多源 · " + issues.length + " 异常";

    if (!issues.length) {
      var ok = document.createElement("tr");
      ok.innerHTML = '<td colspan="3" class="empty">全部源健康正常，无熔断频道</td>';
      body.appendChild(ok);
      return;
    }

    var MAX_ROWS = 60;
    issues.slice(0, MAX_ROWS).forEach(function (it) {
      var c = it.c;
      var row = document.createElement("tr");
      var cells = it.bad.map(function (b) {
        return '<span class="badge b-amber">源 ' + b.n + "</span> " + healthBadge(b.h);
      }).join(" ");
      if (it.noActive) {
        cells += ' <span class="badge b-red">无有效当前源</span>';
      }
      if (!cells) cells = '<span class="badge b-green">源健康</span>';
      var cbHtml = it.cb.open
        ? '<span class="badge b-red">熔断中 (失败 ' + (it.cb.failures || 0) + ")</span>"
        : (it.cb.failures
            ? '<span class="badge b-amber">失败 ' + it.cb.failures + "</span>"
            : '<span class="badge b-green">正常</span>');
      row.innerHTML =
        "<td><b>" + esc(c.name) + "</b> <span class='badge b-gray'>#" +
          (c.id != null ? c.id : "-") + "</span></td>" +
        "<td>" + cells + "</td>" +
        "<td>" + cbHtml + "</td>";
      body.appendChild(row);
    });
    if (issues.length > MAX_ROWS) {
      var more = document.createElement("tr");
      more.innerHTML = '<td colspan="3" class="empty">… 以及其余 ' +
        (issues.length - MAX_ROWS) + " 个异常频道（详见 /console）</td>";
      body.appendChild(more);
    }
  }

  function render(d) {
    if (!d) return;
    var srv = d.server || {};
    var st = d.streaming || {};
    $("t-ch").querySelector(".val").textContent = st.channel_count != null ? st.channel_count : "-";
    $("t-ws").querySelector(".val").textContent = (d.ws_console && d.ws_console.connections != null)
      ? d.ws_console.connections : "-";
    var db = d.db || {};
    $("t-db").querySelector(".val").textContent = db.open != null ? db.open : "-";
    $("dbHint").textContent = "open " + (db.open != null ? db.open : "-") +
      " / idle " + (db.idle != null ? db.idle : "-");
    $("t-src").querySelector(".val").textContent = (d.channels || []).length;
    var caps = st.caps || {};
    $("capTxt").textContent = "组播 " + caps.max_channels + " · 订阅 " + caps.max_subscriptions;
    var counters = st.counters || {};

    // Slow-subscriber drop total + recent per-second rate.
    var dropSum = (st.channels || []).reduce(function (a, c) { return a + (c.dropped_subs_total || 0); }, 0);
    $("t-drop").querySelector(".val").textContent = dropSum;
    var dropRate = 0;
    if (prevDropSum != null && lastPollAt > 0) {
      var dSec = (Date.now() - lastPollAt) / 1000;
      if (dSec > 0) dropRate = (dropSum - prevDropSum) / dSec;
    }
    prevDropSum = dropSum;
    $("dropHint").textContent = "累计 " + dropSum + " · 近期 " + dropRate.toFixed(2) + " 次/秒";

    $("cShed").textContent = counters.shed_total || 0;
    $("cRefresh").textContent = counters.join_refreshes_total || 0;
    $("cRefreshFail").textContent = counters.join_refresh_failures || 0;
    var pol = d.policy || {};
    $("cRedirect").textContent = pol.redirects_total || 0;
    $("cReject").textContent = pol.rejected_no_target_total || 0;
    $("t-redir").querySelector(".val").textContent = pol.redirects_total || 0;
    $("t-rej").querySelector(".val").textContent = pol.rejected_no_target_total || 0;
    $("cUptime").textContent = fmtDur(srv.uptime_seconds || 0);
    document.title = "OmniIPTV Engine · 连接状态 (" + fmtDur(srv.uptime_seconds || 0) + ")";
    renderSys(d.sys);
    renderChannels(st.channels || []);
    renderSources(d.channels || []);
    capRows("chTblWrap");
    capRows("srcTblWrap");
  }

  // “断开” a single viewer (one client row inside the expanded detail).
  function kickOne(ip, port, peer, btn) {
    if (!confirm("确定断开客户端 " + peer + "（组 " + ip + ":" + port + "）？")) return;
    var old = btn.textContent;
    btn.disabled = true;
    btn.textContent = "断开中…";
    fetch("/api/stream/disconnect?ip=" + encodeURIComponent(ip) +
      "&port=" + encodeURIComponent(port) + "&peer=" + encodeURIComponent(peer),
      { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "操作失败");
        load();
      })
      .catch(function (e) { alert("断开失败: " + e.message); })
      .finally(function () { btn.disabled = false; btn.textContent = old; });
  }

  // ---- log viewer: fetch + render ----
  var LEVEL_NAMES = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"];

  // Parse one log line (JSON or plain full/pretty) into structured parts so
  // the viewer can lay out 时间 | 级别 | 模块 | 消息 like:
  //   2026-09-05T19:22:07.243145Z  INFO omni_core_network::splice_server: msg
  function parseLogLine(line) {
    // Only attempt JSON when the line actually looks like an object — the
    // common "full"/pretty format would otherwise pay a failed JSON.parse
    // cost for every row on every poll.
    if (line.charAt(0) === "{" || line.charAt(0) === "[") {
      try {
        var o = JSON.parse(line);
        if (o && typeof o === "object" && !Array.isArray(o)) {
          var w = LOG_WEIGHT[String(o.level || "").toLowerCase()] != null
            ? LOG_WEIGHT[String(o.level || "").toLowerCase()] : 2;
          var msg = "";
          if (o.fields && typeof o.fields.message === "string") msg = o.fields.message;
          else if (typeof o.message === "string") msg = o.message;
          else if (o.fields) msg = JSON.stringify(o.fields);
          return { w: w, ts: o.timestamp || "", mod: o.target || "", msg: msg, full: line };
        }
      } catch (e) { /* not JSON after all — fall through to plain parsing */ }
    }
    // Plain "full" format: [ts] LEVEL target: message
    var parts = line.split(/\s+/);
    var li = -1;
    for (var i = 0; i < Math.min(parts.length, 4); i++) {
      var lv = (parts[i] || "").toUpperCase();
      if (LOG_WEIGHT[lv.toLowerCase()] != null) { li = i; break; }
    }
    if (li < 0) return { w: 2, ts: "", mod: "", msg: line, full: line };
    var w = LOG_WEIGHT[parts[li].toLowerCase()];
    var ts = li === 1 ? parts[0] : "";
    var rest = parts.slice(li + 1).join(" ");
    var mod = "";
    var msg = rest;
    var ci = rest.indexOf(": ");
    if (ci > 0) { mod = rest.slice(0, ci); msg = rest.slice(ci + 2); }
    return { w: w, ts: ts, mod: mod, msg: msg, full: line };
  }

  function fetchLogs() {
    var url = "/api/logs?max_lines=1000";
    if (logCurFile) url += "&file=" + encodeURIComponent(logCurFile);
    fetch(url, { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("unexpected payload");
        lastLog = j.data;
        renderLog(lastLog);
      })
      .catch(function () { /* keep last view; diag connection error is surfaced above */ });
  }

  // Friendly label for a file name: prefer the trailing YYYY-MM-DD date.
  function logFileLabel(name) {
    var m = /^omniiptv\.log(?:\.(\d{4}-\d{2}-\d{2}))?$/.exec(name || "");
    return m && m[1] ? m[1] : (name || "");
  }

  // Build one structured log row: ts | level badge | module | message.
  function logRowEl(p) {
    var row = document.createElement("div");
    row.className = "logline " + (LOG_CLS[p.w] || "lg-info");
    if (p.ts) {
      var tEl = document.createElement("span");
      tEl.className = "lg-ts";
      tEl.textContent = p.ts;
      row.appendChild(tEl);
    }
    var bEl = document.createElement("span");
    bEl.className = "lg-badge";
    bEl.textContent = LEVEL_NAMES[p.w] || "INFO";
    row.appendChild(bEl);
    if (p.mod) {
      var moEl = document.createElement("span");
      moEl.className = "lg-mod";
      moEl.textContent = p.mod + ":";
      row.appendChild(moEl);
    }
    var mEl = document.createElement("span");
    mEl.className = "lg-msg";
    mEl.textContent = p.msg || p.full;
    row.appendChild(mEl);
    return row;
  }

  function renderLog(tail) {
    var box = $("logBox");
    var meta = $("logMeta");
    var sel = $("logFile");
    if (!box || !meta) return;

    if (!tail || !tail.enabled) {
      box.innerHTML = '<div class="empty">文件日志未启用 —— 请在 config.toml [logging] 设置 dir（目录）后重启。</div>';
      meta.textContent = tail && tail.dir ? "dir=" + tail.dir : "";
      logSig = ""; logShownFile = ""; logSeen = 0;
      return;
    }

    // Keep file list + selection in sync (friendly date labels).
    var filesKey = (tail.files || []).join(",");
    if (filesKey !== logFiles.join(",")) {
      logFiles = tail.files || [];
      var cur = logCurFile || (logFiles[0] || "");
      sel.innerHTML = "";
      logFiles.forEach(function (f) {
        var opt = document.createElement("option");
        opt.value = f;
        opt.textContent = logFileLabel(f);
        sel.appendChild(opt);
      });
      if (logFiles.indexOf(cur) >= 0) sel.value = cur;
      logCurFile = sel.value || cur;
    }

    var thr = LOG_WEIGHT[$("logLevel").value] != null ? LOG_WEIGHT[$("logLevel").value] : -1;
    if ($("logLevel").value === "all") thr = -1;
    var q = ($("logQ").value || "").trim().toLowerCase();
    var lines = tail.lines || [];

    var following = $("logFollow").checked;
    var wasPinned = logPinned || (box.scrollTop + box.clientHeight >= box.scrollHeight - 24);
    var curSig = (logCurFile || "") + "|" + $("logLevel").value + "|" + q;

    // Full rebuild only on filter/file change, file rotation (line count
    // shrank), or a truncated file while following the live tail. Otherwise
    // only the newly fetched lines are appended — no per-poll DOM rebuild.
    var full = (curSig !== logSig) || (tail.file !== logShownFile) ||
               (lines.length < logSeen) || (following && wasPinned && tail.truncated);
    if (full) { box.innerHTML = ""; logSeen = 0; }

    if (logSeen < lines.length) {
      var frag = document.createDocumentFragment();
      for (var i = logSeen; i < lines.length; i++) {
        var p = parseLogLine(lines[i]);
        if (thr >= 0 && p.w < thr) continue;
        if (q && p.full.toLowerCase().indexOf(q) < 0) continue;
        frag.appendChild(logRowEl(p));
      }
      if (frag.childNodes.length) box.appendChild(frag);
      logSeen = lines.length;
    }

    // Keep the DOM bounded: drop oldest rows when over the cap.
    while (box.childElementCount > MAX_LOG_ROWS) box.removeChild(box.firstChild);

    logSig = curSig;
    logShownFile = tail.file;

    if (box.childElementCount === 0) {
      var empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = q || thr >= 0 ? "无匹配日志行（更改等级/关键字）" : "日志为空";
      box.appendChild(empty);
    }

    var disp = box.querySelectorAll(".logline").length;
    var metaTxt = "目录 " + (tail.dir || "-") + " · 捕获级别 " + (tail.configured_level || "-") +
      " · 保留 " + (tail.retention_days || 7) + " 天 · 文件 " +
      logFileLabel(tail.file) + " · " + (tail.total_bytes || 0) + " B · 显示 " + disp + " / " +
      lines.length + " 行";
    if (tail.truncated) metaTxt += " · 仅尾部窗口";
    meta.textContent = metaTxt;

    if (following && wasPinned) box.scrollTop = box.scrollHeight;
  }

  function load() {
    fetch("/api/diag", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { throw new Error("unexpected payload"); }
        setConn(true);
        $("err").classList.remove("show");
        render(j.data);
      })
      .catch(function (e) {
        setConn(false);
        var el = $("err");
        el.textContent = "无法获取 /api/diag：" + e.message + "（引擎可能未运行或连接中断）";
        el.classList.add("show");
      });
  }

  $("pauseBtn").addEventListener("click", function () {
    paused = !paused;
    this.textContent = paused ? "继续刷新" : "暂停刷新";
    if (paused) {
      setConn(false); // reflects the paused state
    } else {
      load();     // next poll outcome decides the real status
      fetchLogs();
    }
  });

  // ---- log viewer controls ----
  var logBoxEl = $("logBox");
  if (logBoxEl) {
    logBoxEl.addEventListener("scroll", function () {
      logPinned = (this.scrollTop + this.clientHeight >= this.scrollHeight - 24);
    });
  }
  $("logFile").addEventListener("change", function () {
    logCurFile = this.value;
    fetchLogs();
  });
  $("logLevel").addEventListener("change", function () { if (lastLog) renderLog(lastLog); });
  $("logQ").addEventListener("input", function () { if (lastLog) renderLog(lastLog); });
  $("logFollow").addEventListener("change", function () {
    if (this.checked && logBoxEl) logBoxEl.scrollTop = logBoxEl.scrollHeight;
  });
  $("logBottom").addEventListener("click", function () {
    $("logFollow").checked = true;
    if (logBoxEl) { logBoxEl.scrollTop = logBoxEl.scrollHeight; logPinned = true; }
  });
  $("logClear").addEventListener("click", function () {
    if (logBoxEl) logBoxEl.innerHTML = "";
    if ($("logMeta")) $("logMeta").textContent = "";
    // Reset incremental state so the next poll repopulates fresh lines.
    logSeen = 0;
    logSig = "";
    logShownFile = "";
  });

  // Delegated handler for per-client “断开” buttons inside expanded details
  // (the detail rows are recreated every poll, so we bind once on the tbody).
  $("chanBody").addEventListener("click", function (ev) {
    var t = ev.target;
    while (t && t !== $("chanBody") && !(t.classList && t.classList.contains("kickOne"))) {
      t = t.parentNode;
    }
    if (!t || t === $("chanBody")) return;
    ev.stopPropagation();
    kickOne(t.getAttribute("data-ip"), t.getAttribute("data-port"),
      t.getAttribute("data-peer"), t);
  });

  // Refresh interval picker (0.5/1/2/3/5/10 s), remembered in localStorage.
  var REFRESH_KEY = "omniiptv_status_refresh_sec";
  var REFRESH_ALLOWED = { "0.5": 1, "1": 1, "2": 1, "3": 1, "5": 1, "10": 1 };

  function applyRefreshInterval(sec) {
    if (timer) clearInterval(timer);
    timer = setInterval(function () {
      if (!paused) {
        load();
        fetchLogs();
      }
    }, Math.round(parseFloat(sec) * 1000));
  }

  function initRefreshSelect() {
    var saved = localStorage.getItem(REFRESH_KEY);
    var val = (saved && REFRESH_ALLOWED[saved]) ? saved : "2";
    $("refreshSel").value = val;
    $("refreshSel").addEventListener("change", function () {
      localStorage.setItem(REFRESH_KEY, this.value);
      applyRefreshInterval(this.value);
      if (!paused) {
        load();
        fetchLogs();
      }
    });
    applyRefreshInterval(val);
  }

  initRefreshSelect();
  load();
  fetchLogs();
})();
</script>
</body>
</html>
"##;
