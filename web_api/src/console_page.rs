//! Standalone control page.
//!
//! Served at `GET /console`. A self-contained dark-theme page (no external
//! dependencies) that operates the implemented engine features:
//! - overview tiles (runtime / connections / DB / join-admission policy)
//! - channel management: list, per-channel multi-source view, source switch,
//!   channel deletion
//! - M3U import: paste content or fetch from a URL; identical channel names
//!   collapse into one channel with multiple sources

/// Inline HTML/CSS/JS. Raw-string delimited with `r##"..."##`; the content
/// intentionally never contains the `"##` sequence.
pub const HTML: &str = r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>OmniIPTV Engine · 控制台</title>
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
    border-bottom: 1px solid #1e293b; padding-bottom: 14px; margin-bottom: 14px; flex-wrap: wrap; gap: 8px; }
  h1 { font-size: 20px; font-weight: 700; }
  h1 small { color: #64748b; font-weight: 500; margin-left: 10px; font-size: 13px; }
  .conn { display: inline-flex; align-items: center; gap: 8px; font-size: 13px; color: #94a3b8; }
  .dot { width: 9px; height: 9px; border-radius: 50%; display: inline-block; background: #f87171; }
  .dot.ok { background: #4ade80; box-shadow: 0 0 6px #4ade80; }
  .tabs { display: flex; gap: 4px; border-bottom: 1px solid #1e293b; margin-bottom: 18px; }
  .tab { background: none; border: none; color: #94a3b8; padding: 10px 16px; font-size: 14px;
    cursor: pointer; border-bottom: 2px solid transparent; }
  .tab:hover { color: #e2e8f0; }
  .tab.active { color: #60a5fa; border-bottom-color: #60a5fa; }
  .pane { display: none; }
  .pane.active { display: block; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 12px; margin-bottom: 16px; }
  .card { background: #0f172a; border: 1px solid #1e293b; border-radius: 10px; padding: 12px 14px; }
  .card .lbl { color: #94a3b8; font-size: 12px; margin-bottom: 6px; }
  .card .val { font-size: 22px; font-weight: 700; }
  .card .hint { color: #64748b; font-size: 11px; margin-top: 4px; }
  .panel { background: #0f172a; border: 1px solid #1e293b; border-radius: 10px; margin-bottom: 16px; overflow: hidden; }
  .panel > h2 { font-size: 15px; font-weight: 600; padding: 12px 16px; border-bottom: 1px solid #1e293b;
    display: flex; align-items: center; gap: 10px; }
  .panel > h2 .count { color: #64748b; font-size: 12px; font-weight: 400; margin-left: auto; }
  table { width: 100%; border-collapse: collapse; }
  th { text-align: left; color: #64748b; font-size: 12px; padding: 8px 16px; border-bottom: 1px solid #1e293b; white-space: nowrap; }
  td { padding: 10px 16px; border-bottom: 1px solid #111c2f; vertical-align: top; }
  tr:last-child td { border-bottom: none; }
  .empty { color: #64748b; text-align: center; padding: 24px; }
  .badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 12px; white-space: nowrap; }
  .b-green { background: #14532d; color: #86efac; }
  .b-amber { background: #713f12; color: #fde68a; }
  .b-red { background: #7f1d1d; color: #fecaca; }
  .b-blue { background: #1e3a8a; color: #bfdbfe; }
  .b-gray { background: #334155; color: #cbd5e1; }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 12.5px; }
  .src-url { color: #64748b; font-family: ui-monospace, Menlo, Consolas, monospace; font-size: 11.5px; word-break: break-all; }
  .src-line { font-size: 12.5px; color: #94a3b8; margin: 3px 0; display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  button { background: #1e293b; color: #e2e8f0; border: 1px solid #334155; border-radius: 6px;
    padding: 6px 12px; font-size: 13px; cursor: pointer; }
  button:hover { background: #334155; }
  button.primary { background: #1d4ed8; border-color: #2563eb; }
  button.primary:hover { background: #2563eb; }
  button.danger { background: #7f1d1d; border-color: #991b1b; }
  button.danger:hover { background: #991b1b; }
  button:disabled { opacity: .5; cursor: not-allowed; }
  input[type=text], textarea { background: #0b1526; color: #e2e8f0; border: 1px solid #334155;
    border-radius: 6px; padding: 8px 10px; font-size: 13px; width: 100%; }
  textarea { font-family: ui-monospace, Menlo, Consolas, monospace; min-height: 180px; resize: vertical; }
  .row { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
  .note { color: #94a3b8; font-size: 12.5px; line-height: 1.7; }
  .note b { color: #e2e8f0; }
  .result { display: none; border-radius: 8px; padding: 12px 14px; margin-top: 12px; font-size: 13px; line-height: 1.8; }
  .result.ok { display: block; background: #052e16; border: 1px solid #14532d; color: #bbf7d0; }
  .result.err { display: block; background: #450a0a; border: 1px solid #7f1d1d; color: #fecaca; }
  .chan-head { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .chan-head .name { font-weight: 600; }
  .chan-head .id { color: #64748b; font-size: 12px; }
  .ops { margin-left: auto; display: flex; gap: 8px; }
  footer { color: #475569; font-size: 12px; text-align: center; margin-top: 24px; }
  .counters { display: flex; flex-wrap: wrap; gap: 16px; color: #94a3b8; font-size: 12px; padding: 10px 16px; border-top: 1px solid #1e293b; }
  .counters b { color: #e2e8f0; font-weight: 600; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <h1>OmniIPTV Engine<small>控制台</small></h1>
    <div class="row">
      <span class="conn"><span class="dot" id="connDot"></span><span id="connTxt">连接中…</span></span>
      <button id="refreshBtn" type="button">刷新</button>
    </div>
  </header>

  <nav class="tabs">
    <button class="tab active" data-tab="overview" type="button">总览</button>
    <button class="tab" data-tab="channels" type="button">频道管理</button>
    <button class="tab" data-tab="import" type="button">M3U 导入</button>
  </nav>

  <!-- ============ Overview ============ -->
  <section class="pane active" id="pane-overview">
    <div class="grid">
      <div class="card"><div class="lbl">运行时长</div><div class="val" id="oUptime">-</div><div class="hint" id="oVer">-</div></div>
      <div class="card"><div class="lbl">逻辑频道</div><div class="val" id="oCh">-</div><div class="hint">已入库并受准入管理</div></div>
      <div class="card"><div class="lbl">播放订阅</div><div class="val" id="oSub">-</div><div class="hint">所有观看客户端</div></div>
      <div class="card"><div class="lbl">已加入组播</div><div class="val" id="oMc">-</div><div class="hint">IGMP 上游通道</div></div>
      <div class="card"><div class="lbl">WS 控制台 / DB</div><div class="val" id="oWs">-</div><div class="hint" id="oDb">-</div></div>
      <div class="card"><div class="lbl">源准入重定向</div><div class="val" id="oPol">-</div><div class="hint" id="oPolHint">备份源被302到当前源</div></div>
    </div>
    <div class="panel">
      <div class="counters">
        <span>受管频道: <b id="oPolCh">0</b></span>
        <span>受管组播源: <b id="oPolSrc">0</b></span>
        <span>无源目标拒绝: <b id="oPolRej">0</b></span>
        <span>慢客户端丢弃: <b id="oDrop">0</b></span>
        <span>IGMP 续订: <b id="oRefresh">0</b></span>
      </div>
    </div>
    <p class="note">
      <b>同频道源准入已开启：</b>导入 M3U 后引擎认识每个频道的源地址；播放器并发请求该频道多个源时，
      只有<b>当前源</b>会被 join，其它备份源请求自动 <b>302 重定向</b>到当前源，避免多路全量组播同时占用带宽。
      详细逐频道/逐客户端连接情况见 <a href="/status" style="color:#60a5fa">/status</a> 状态页。
    </p>
  </section>

  <!-- ============ Channels ============ -->
  <section class="pane" id="pane-channels">
    <div class="panel">
      <div class="row" style="padding:12px 16px;gap:12px">
        <input type="text" id="chSearch" placeholder="搜索频道名称…" style="max-width:340px">
        <span class="note" id="chStat"></span>
      </div>
      <div id="chBody"></div>
      <div id="chEmpty" class="empty" style="display:none">暂无频道 —— 请先到「M3U 导入」导入列表</div>
    </div>
  </section>

  <!-- ============ Import ============ -->
  <section class="pane" id="pane-import">
    <div class="panel">
      <h2>从 URL 拉取导入</h2>
      <div style="padding:14px 16px">
        <div class="row">
          <input type="text" id="impUrl" placeholder="http://…/playlist.m3u 或本地 http 地址" style="max-width:560px">
          <button class="primary" id="impUrlBtn" type="button">从 URL 导入</button>
        </div>
      </div>
    </div>
    <div class="panel">
      <h2>粘贴 M3U 内容导入</h2>
      <div style="padding:14px 16px">
        <textarea id="impContent" placeholder="#EXTM3U&#10;#EXTINF:-1 tvg-name=&#34;CCTV-1&#34;,CCTV-1 综合&#10;rtp://239.77.1.150:5146&#10;#EXTINF:-1 tvg-name=&#34;CCTV-1&#34;,CCTV-1 综合&#10;rtp://239.77.1.33:5146&#10;…"></textarea>
        <div style="margin-top:12px" class="row">
          <button class="primary" id="impContentBtn" type="button">导入</button>
          <span class="note">同名（tvg-id / tvg-name / 名称）的多行 URL 会聚合成一个频道、多个源</span>
        </div>
      </div>
    </div>
    <div id="impResult" class="result"></div>
    <p class="note" style="padding:0 16px">
      导入后的频道可在「频道管理」查看与切换当前源。注意：当前版本每次导入会<b>新增</b>频道，
      如需整表替换可先删除旧频道再导入。
    </p>
  </section>

  <footer>OmniIPTV Engine 控制台 · 数据来自 /api/diag 与 /api/import、/api/channels</footer>
</div>

<script>
(function () {
  "use strict";
  var $ = function (id) { return document.getElementById(id); };
  var diag = null;
  var timer = null;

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
    return m + "分";
  }
  function healthBadge(h) {
    if (h === "healthy") return '<span class="badge b-green">Healthy</span>';
    if (h === "failed") return '<span class="badge b-red">Failed</span>';
    if (h && typeof h.degraded === "number")
      return '<span class="badge b-amber">Degraded ' + (h.degraded * 100).toFixed(1) + "%</span>";
    return '<span class="badge b-gray">?</span>';
  }
  function setConn(ok) {
    var dot = $("connDot");
    dot.classList.toggle("ok", !!ok);
    $("connTxt").textContent = ok ? "已连接" : "引擎不可达";
  }

  // ---------- tabs ----------
  var tabs = document.querySelectorAll(".tab");
  tabs.forEach(function (t) {
    t.addEventListener("click", function () {
      tabs.forEach(function (x) { x.classList.remove("active"); });
      t.classList.add("active");
      var panes = document.querySelectorAll(".pane");
      panes.forEach(function (p) { p.classList.remove("active"); });
      $("pane-" + t.dataset.tab).classList.add("active");
      if (t.dataset.tab === "channels") renderChannels();
    });
  });

  // ---------- diag load & overview ----------
  function renderOverview(d) {
    var srv = d.server || {}, st = d.streaming || {}, db = d.db || {},
        ws = d.ws_console || {}, pol = d.policy || {}, ctr = st.counters || {};
    $("oUptime").textContent = fmtDur(srv.uptime_seconds || 0);
    $("oVer").textContent = "v" + (srv.version || "-") + " · " + (srv.public_addr || "");
    var chans = d.channels || [];
    $("oCh").textContent = chans.length;
    $("oSub").textContent = st.subscription_count != null ? st.subscription_count : "-";
    $("oMc").textContent = st.channel_count != null ? st.channel_count : "-";
    $("oWs").textContent = ws.connections != null ? ws.connections : "-";
    $("oDb").textContent = "DB open " + (db.open != null ? db.open : "-") + " / idle " + (db.idle != null ? db.idle : "-");
    $("oPol").textContent = (pol.redirects_total || 0);
    $("oPolCh").textContent = pol.managed_channels || 0;
    $("oPolSrc").textContent = pol.managed_sources || 0;
    $("oPolRej").textContent = pol.rejected_no_target_total || 0;
    $("oDrop").textContent = (st.channels || []).reduce(function (a, c) { return a + (c.dropped_subs_total || 0); }, 0);
    $("oRefresh").textContent = ctr.join_refreshes_total || 0;
  }

  function loadDiag(cb) {
    fetch("/api/diag", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        diag = j.data || {};
        setConn(true);
        renderOverview(diag);
        if (typeof cb === "function") cb(diag);
      })
      .catch(function () { setConn(false); });
  }

  // ---------- channel management ----------
  function renderChannels() {
    var body = $("chBody");
    body.innerHTML = "";
    var list = (diag && diag.channels) || [];
    var q = ($("chSearch").value || "").trim().toLowerCase();
    var filtered = q ? list.filter(function (c) { return String(c.name).toLowerCase().indexOf(q) >= 0; }) : list;
    $("chStat").textContent = "共 " + list.length + " 个频道" + (q ? "（筛选后 " + filtered.length + "）" : "");
    $("chEmpty").style.display = list.length ? "none" : "block";
    if (!filtered.length) {
      body.innerHTML = '<div class="empty">无匹配频道</div>';
      return;
    }

    filtered.forEach(function (c) {
      var srcs = c.sources || [];
      var activeIdx = c.active_source != null ? c.active_source : 0;
      var cb = c.circuit || {};
      var cbBadge = cb.open
        ? '<span class="badge b-red">熔断</span>'
        : (cb.failures ? '<span class="badge b-amber">失败 ' + cb.failures + "</span>" : "");

      var box = document.createElement("div");
      box.className = "panel";
      box.style.marginBottom = "10px";

      var head = document.createElement("div");
      head.style.padding = "12px 16px";
      head.innerHTML =
        '<div class="chan-head">' +
        '<span class="name">' + esc(c.name) + "</span>" +
        '<span class="id">#' + (c.id != null ? c.id : "-") + " · " + srcs.length + " 个源</span>" +
        cbBadge +
        '<span class="ops">' +
        '<button class="btnSwitch" type="button">切换源</button>' +
        '<button class="btnDelete danger" type="button">删除</button>' +
        "</span></div>";
      box.appendChild(head);

      var tbl = document.createElement("table");
      var html = "<tr><th>源</th><th>健康</th><th>地址</th></tr>";
      srcs.forEach(function (s, i) {
        var active = i === activeIdx;
        html += "<tr>" +
          "<td>" + (active ? '<span class="badge b-blue">当前源 ' + (i + 1) + "</span>" : "源 " + (i + 1)) + "</td>" +
          "<td>" + healthBadge(s.health) + "</td>" +
          '<td><span class="src-url">' + esc(s.url || "") + "</span></td></tr>";
      });
      tbl.innerHTML = html;
      box.appendChild(tbl);
      body.appendChild(box);

      head.querySelector(".btnSwitch").addEventListener("click", function () {
        switchSource(c.id, head.querySelector(".btnSwitch"));
      });
      head.querySelector(".btnDelete").addEventListener("click", function () {
        if (confirm("确定删除频道「" + c.name + "」？该操作会同时清除内存与数据库记录。")) {
          deleteChannel(c.id, head.querySelector(".btnDelete"));
        }
      });
    });
  }

  function setBusy(btn, busy) {
    if (!btn) return;
    btn.disabled = !!busy;
    if (busy) { btn._txt = btn.textContent; btn.textContent = "处理中…"; }
    else if (btn._txt) { btn.textContent = btn._txt; }
  }

  function switchSource(id, btn) {
    setBusy(btn, true);
    fetch("/api/channels/" + id + "/switch", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { alert("切换失败: " + (j && j.error ? j.error : "未知错误")); return; }
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  function deleteChannel(id, btn) {
    setBusy(btn, true);
    fetch("/api/channels/" + id, { method: "DELETE" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { alert("删除失败: " + (j && j.error ? j.error : "未知错误")); return; }
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  $("chSearch").addEventListener("input", function () {
    if (diag) renderChannels();
  });

  // ---------- import ----------
  function showResult(j) {
    var el = $("impResult");
    if (!j || j.success !== true) {
      el.className = "result err";
      el.textContent = "导入失败：" + ((j && j.error) || (j && j.data && j.data.error) || "未知错误");
      return;
    }
    var d = j.data || {};
    var lines = [];
    lines.push("导入完成：新增逻辑频道 " + (d.channels_imported != null ? d.channels_imported : d.imported) + " 个，共合并 URL " + (d.total_urls != null ? d.total_urls : d.total) + " 条");
    lines.push("其中多源频道（同名多 URL 聚合）：" + (d.multi_source_channels != null ? d.multi_source_channels : 0) + " 个");
    if (d.errors && d.errors.length) {
      lines.push("错误 " + d.errors.length + " 条：" + d.errors.join("；"));
    }
    el.className = "result ok";
    el.innerHTML = lines.map(function (l) { return "<div>" + esc(l) + "</div>"; }).join("");
    loadDiag(function () { renderChannels(); });
  }

  function postImportContent(content) {
    var btn = $("impContentBtn");
    setBusy(btn, true);
    fetch("/api/import/m3u", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ content: content }),
    })
      .then(function (r) { return r.json(); })
      .then(showResult)
      .catch(function (e) { var el = $("impResult"); el.className = "result err"; el.textContent = "请求失败: " + e.message; })
      .finally(function () { setBusy(btn, false); });
  }

  function importFromUrl() {
    var url = ($("impUrl").value || "").trim();
    if (!url) { alert("请输入 M3U URL"); return; }
    var btn = $("impUrlBtn");
    setBusy(btn, true);
    fetch("/api/import/m3u/url?url=" + encodeURIComponent(url))
      .then(function (r) { return r.json(); })
      .then(showResult)
      .catch(function (e) { var el = $("impResult"); el.className = "result err"; el.textContent = "请求失败: " + e.message; })
      .finally(function () { setBusy(btn, false); });
  }

  $("impContentBtn").addEventListener("click", function () {
    var c = ($("impContent").value || "").trim();
    if (!c) { alert("请先粘贴 M3U 内容"); return; }
    postImportContent(c);
  });
  $("impUrlBtn").addEventListener("click", importFromUrl);

  // ---------- refresh loop ----------
  $("refreshBtn").addEventListener("click", function () { loadDiag(function () { renderChannels(); }); });
  timer = setInterval(function () { loadDiag(); }, 3000);
  loadDiag();
})();
</script>
</body>
</html>
"##;
