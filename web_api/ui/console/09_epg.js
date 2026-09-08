// OmniIPTV Engine console page - assembly fragment.
// 09_epg.js - EPG / Logos pane (appended AFTER the 00-08 IIFE: this file runs
// in the global script scope on purpose, so it must not touch 00-08's private
// variables; it only reads/writes DOM and the EPG admin REST endpoints).
// Lazy-rendered by activateTab("epg") via the global renderEpgUI().

function epgEsc(s) {
  return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
    return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
  });
}
function epgAct(label, expr) {
  // label = visible text; expr = handler JS WITHOUT quotes (number-only args).
  return '<button type="button" onclick="' + expr + '">' + epgEsc(label) + "</button> ";
}
function epgGet(url) {
  return fetch(url, { cache: "no-store" }).then(function (r) { return r.json(); });
}
function epgCall(url, method, payload) {
  var opts = { method: method };
  if (payload) {
    opts.headers = { "Content-Type": "application/json" };
    opts.body = JSON.stringify(payload);
  }
  return fetch(url, opts).then(function (r) { return r.json(); }).then(function () {
    renderEpgUI();
  });
}
function epgStatusBadge(s) {
  var map = { ok: "b-green", missing: "b-red", retry: "b-amber", pending: "b-gray", none: "b-gray" };
  var cls = map[s] || "b-gray";
  return '<span class="badge ' + cls + '">' + epgEsc(s || "none") + "</span>";
}
function epgDisabledPane(msg) {
  return '<p class="note"><b>EPG / 台标功能未启用</b> — ' + epgEsc(msg || "配置 [epg].enabled=false") +
    "。请启用后重启进程；新路由/表/任务在此前保持关闭。</p>";
}

function renderEpgUI() {
  var body = document.getElementById("epgBody");
  if (!body) return;
  var ref = document.getElementById("epgRefresh");
  if (ref && !ref._epgHooked) {
    ref._epgHooked = true;
    ref.addEventListener("click", renderEpgUI);
  }
  body.innerHTML = '<p class="note">加载中…</p>';
  epgGet("/api/epg/admin/status").then(function (st) {
    if (!st || st.success !== true) {
      body.innerHTML = epgDisabledPane((st && st.error) || "请求失败");
      return;
    }
    epgGet("/api/epg/logos/status").then(function (lg) {
      if (!lg || lg.success !== true) {
        body.innerHTML = epgDisabledPane((lg && lg.error) || "请求失败");
        return;
      }
      body.innerHTML = epgPanes(st.data || {}, lg.data || {});
      epgCoverageLoad();
      if (__epgPendingName) {
        var inp = document.getElementById("epgProbeName");
        if (inp) { inp.value = __epgPendingName; __epgPendingName = null; epgProbeRun(); }
      }
    }).catch(function () { body.innerHTML = epgDisabledPane("网络错误"); });
  }).catch(function () { body.innerHTML = epgDisabledPane("网络错误"); });
}

function epgPanes(st, lg) {
  var h = [];
  // ---- P1 job state ----
  var job = st.job || {};
  var last = (job.last_results || []).slice(0, 5);
  h.push('<div class="panel"><h2>运行状态</h2><div style="padding:10px 16px">');
  h.push("<p>状态：<b>" + epgEsc(job.state || "idle") + "</b>" +
    (job.running_provider_id != null ? " · 仅 provider #" + job.running_provider_id : "") +
    (job.cancelled ? " · <span class='badge b-amber'>已取消</span>" : "") +
    (job.daily_last_ms ? " · 最近定时 " + new Date(job.daily_last_ms).toLocaleTimeString() : "") +
    "</p>");
  if (last.length) {
    h.push('<table class="tbl"><thead><tr><th>Provider</th><th>结果</th><th>read/kept/changed</th><th>错误</th></tr></thead><tbody>');
    last.forEach(function (r) {
      var okTxt = r.ok ? '<span class="badge b-green">ok</span>' : '<span class="badge b-red">fail</span>';
      h.push("<tr><td>" + epgEsc(r.provider_name || r.provider_id) + "</td><td>" + okTxt +
        "</td><td>" + (r.read || 0) + "/" + (r.kept || 0) + "/" + (r.changed || 0) +
        "</td><td>" + epgEsc(r.error || "") + "</td></tr>");
    });
    h.push("</tbody></table>");
  }
  h.push('<div class="row" style="padding:6px 0;gap:8px">' +
    epgAct("立即抓取全部", "epgFetchAll()") + epgAct("取消", "epgCancel()") + "</div>");
  h.push("</div></div>");

  // ---- P2 providers ----
  var provs = st.providers || [];
  h.push('<div class="panel"><h2>数据源 (Provider)</h2><div style="padding:10px 16px">');
  h.push('<div class="row" style="gap:6px;flex-wrap:wrap;padding-bottom:8px">' +
    '<input id="epgNewName" placeholder="名称，如 51zmt" style="max-width:140px">' +
    '<select id="epgNewKind"><option value="xmltv">xmltv</option><option value="diyp">diyp</option></select>' +
    '<input id="epgNewUrl" placeholder="http(s)://…" style="min-width:260px">' +
    epgAct("添加", "epgAddProvider()") + "</div>");
  if (!provs.length) {
    h.push('<p class="note">暂无 provider —— 添加一个 XMLTV 源后点「立即抓取全部」。</p>');
  } else {
    h.push('<table class="tbl"><thead><tr><th>#</th><th>名称</th><th>类型</th><th>URL</th><th>优先级</th><th>启用</th><th>操作</th></tr></thead><tbody>');
    provs.forEach(function (p) {
      var stb = p.enabled ? '<span class="badge b-green">on</span>' : '<span class="badge b-gray">off</span>';
      var acts = "";
      acts += epgAct(p.enabled ? "停用" : "启用", "epgToggle(" + p.id + "," + (p.enabled ? "false" : "true") + ")");
      acts += epgAct("测试", "epgTest(" + p.id + ")");
      acts += epgAct("抓取", "epgFetchOne(" + p.id + ")");
      acts += epgAct("删除", "epgDel(" + p.id + ")");
      h.push("<tr><td>" + p.id + "</td><td>" + epgEsc(p.name) + "</td><td>" + epgEsc(p.kind) +
        "</td><td style='word-break:break-all'>" + epgEsc(p.url) + "</td><td>" + p.priority +
        "</td><td>" + stb + "</td><td>" + acts + "</td></tr>");
    });
    h.push("</tbody></table>");
  }
  h.push("</div></div>");

  // ---- P4 logos ----
  var rows = lg.rows || [];
  var counts = { ok: 0, missing: 0, retry: 0, pending: 0 };
  rows.forEach(function (r) { if (r.status) counts[r.status] = (counts[r.status] || 0) + 1; });
  h.push('<div class="panel"><h2>台标（本地 ' + epgEsc(lg.dir || "-") + "，模式 " + epgEsc(lg.mode || "local") +
    "）</h2><div style='padding:10px 16px'>");
  h.push("<p>总 " + rows.length + " · ok " + (counts.ok || 0) + " · missing " + (counts.missing || 0) +
    " · retry " + (counts.retry || 0) + " · pending " + (counts.pending || 0) + "</p>");
  h.push('<div class="row" style="gap:8px;padding-bottom:8px">' +
    epgAct("补抓缺失", "epgRefetch(false)") + epgAct("全部重抓", "epgRefetch(true)") + "</div>");
  var shown = rows.slice(0, 60);
  if (shown.length) {
    h.push('<table class="tbl"><thead><tr><th>#</th><th>频道</th><th>key</th><th>状态</th><th>大小</th><th>错误</th></tr></thead><tbody>');
    shown.forEach(function (r) {
      h.push("<tr><td>" + r.number + "</td><td>" + epgEsc(r.name) + "</td><td>" + epgEsc(r.std_key || "-") +
        "</td><td>" + epgStatusBadge(r.status) + "</td><td>" + (r.bytes != null ? r.bytes : "-") +
        "</td><td>" + epgEsc(r.err || "") + "</td></tr>");
    });
    h.push("</tbody></table>");
    if (rows.length > shown.length) h.push('<p class="note">仅显示前 ' + shown.length + " 行。</p>");
  }
  h.push("</div></div>");
  // ---- P3 programme debug / match-test / one-click bind ----
  h.push('<div class="panel"><h2>节目调试 / 匹配测试</h2><div style="padding:10px 16px">');
  h.push('<div class="row" style="gap:6px;flex-wrap:wrap;padding-bottom:8px">' +
    '<input id="epgProbeName" placeholder="频道名，如 湖南卫视" style="max-width:200px">' +
    '<input id="epgProbeDate" placeholder="YYYY-MM-DD(空=今天)" style="max-width:160px">' +
    epgAct("匹配/查询", "epgProbeRun()") +
    '<input id="epgProbeProvider" placeholder="绑定用 provider 名" style="max-width:160px">' +
    "</div>" +
    '<div id="epgProbeOut"><p class="note">输入频道名点「匹配/查询」：显示候选 → 「查节目」看出口 A 时间轴，「绑定」写 manual 别名到频道。</p></div>' +
    "</div></div>");
  // ---- P5 coverage summary (read-only; group-jump lands later) ----
  h.push('<div class="panel"><h2>覆盖统计</h2><div id="epgCov" style="padding:10px 16px"><p class="note">加载中…</p></div></div>');
  return h.join("");
}
// ---- P2 actions ----
function epgAddProvider() {
  var name = (document.getElementById("epgNewName") || {}).value || "";
  var url = (document.getElementById("epgNewUrl") || {}).value || "";
  var kind = (document.getElementById("epgNewKind") || {}).value || "xmltv";
  if (!name || !url) return;
  epgCall("/api/epg/admin/providers", "POST", { name: name, kind: kind, url: url, priority: 0, enabled: true });
}
function epgToggle(id, on) {
  epgCall("/api/epg/admin/providers/" + id, "PATCH", { enabled: on });
}
function epgTest(id) {
  epgCall("/api/epg/admin/providers/" + id + "/test", "POST", {});
}
function epgFetchOne(id) {
  epgCall("/api/epg/admin/fetch", "POST", { provider_id: id });
}
function epgDel(id) {
  if (!window.confirm("删除 provider #" + id + "？")) return;
  epgCall("/api/epg/admin/providers/" + id, "DELETE", null);
}
function epgFetchAll() {
  epgCall("/api/epg/admin/fetch", "POST", {});
}
function epgCancel() {
  epgCall("/api/epg/admin/fetch/cancel", "POST", {});
}
function epgRefetch(refreshAll) {
  epgCall("/api/epg/logos/refetch", "POST", { refresh_all: !!refreshAll });
}

// ---- P5 coverage summary ----
var epgCovGroups = [];
function epgJumpGroup(i) {
  var g = (epgCovGroups[i] || {}).group || "";
  if (!g) return;
  window.__epgJumpGroup = g;
  location.hash = "#channels";
}
function epgCoverageLoad() {  var box = document.getElementById("epgCov");
  if (!box) return;
  epgGet("/api/epg/coverage").then(function (j) {
    if (!j || j.success !== true) { box.innerHTML = ""; return; }
    var groups = j.data.groups || [];
    epgCovGroups = groups;
    if (!groups.length) { box.innerHTML = '<p class="note">暂无频道分组数据。</p>'; return; }
    var hh = ['<table class="tbl"><thead><tr><th>分组</th><th>频道</th><th>有EPG</th><th>无EPG</th><th>台标ok</th><th>有台标URL</th><th></th></tr></thead><tbody>'];
    groups.forEach(function (g, idx) {
      var jump = g.group ? epgAct("跳转", "epgJumpGroup(" + idx + ")") : "";
      hh.push("<tr><td>" + epgEsc(g.group || "(未分组)") + "</td><td>" + g.total + "</td><td>" +
        g.with_epg + "</td><td>" + g.no_epg + "</td><td>" + g.logo_ok + "</td><td>" + g.logo_url +
        "</td><td>" + jump + "</td></tr>");
    });
    hh.push("</tbody></table>");
    box.innerHTML = hh.join("");
  }).catch(function () { box.innerHTML = ""; });
}

// ---- P3 helpers (candidate list cached for number-based actions) ----
var epgProbeCands = [];
var __epgPendingName = null;
function epgTestMatchFromModal() {
  // Called from the channel edit modal (01_ channels): probe the channel name.
  var nm = (document.getElementById("mName") || {}).value || "";
  __epgPendingName = nm;
  location.hash = "#epg";
}
function epgProbeChannel(name) {
  // Called from a channel row (01_ channels): probe that channel's EPG.
  __epgPendingName = String(name || "");
  location.hash = "#epg";
}
function epgProbeDate() {
  var v = (document.getElementById("epgProbeDate") || {}).value || "";
  if (v) return v;
  var d = new Date();
  var mm = ("0" + (d.getMonth() + 1)).slice(-2);
  var dd = ("0" + d.getDate()).slice(-2);
  return d.getFullYear() + "-" + mm + "-" + dd;
}
function epgProbeRun() {
  var out = document.getElementById("epgProbeOut");
  if (!out) return;
  var name = (document.getElementById("epgProbeName") || {}).value || "";
  if (!name) { out.innerHTML = '<p class="note">请输入频道名</p>'; return; }
  out.innerHTML = '<p class="note">匹配中…</p>';
  epgGet("/api/epg/debug/match?name=" + encodeURIComponent(name)).then(function (j) {
    if (!j || j.success !== true) { out.innerHTML = epgDisabledPane((j && j.error) || "请求失败"); return; }
    var cands = j.data.candidates || [];
    epgProbeCands = cands;
    if (!cands.length) { out.innerHTML = '<p class="note">无候选（阈值 ' + j.data.threshold + '）。</p>'; return; }
    var hh = ['<table class="tbl"><thead><tr><th>#</th><th>频道</th><th>tvg-id</th><th>距离</th><th>置信度</th><th>操作</th></tr></thead><tbody>'];
    cands.forEach(function (c) {
      var acts = epgAct("查节目", "epgShowProgram(" + c.number + ")");
      if (c.tvg_id) acts += epgAct("绑定tvg-id", "epgBind(" + c.number + ")");
      hh.push("<tr><td>" + c.number + "</td><td>" + epgEsc(c.name) + "</td><td>" + epgEsc(c.tvg_id || "-") +
        "</td><td>" + c.distance + "</td><td>" + (c.confidence * 100).toFixed(0) + "%</td><td>" + acts + "</td></tr>");
    });
    hh.push("</tbody></table><div id='epgProgOut'></div>");
    out.innerHTML = hh.join("");
  }).catch(function () { out.innerHTML = epgDisabledPane("网络错误"); });
}
function epgShowProgram(number) {
  var cand = null;
  for (var i = 0; i < epgProbeCands.length; i++) { if (epgProbeCands[i].number === number) cand = epgProbeCands[i]; }
  var box = document.getElementById("epgProgOut");
  if (!box || !cand) return;
  var ch = cand.tvg_id || cand.name;
  box.innerHTML = '<p class="note">查询节目（ch=' + epgEsc(ch) + "，date=" + epgEsc(epgProbeDate()) + "）…</p>";
  epgGet("/api/epg/program?ch=" + encodeURIComponent(ch) + "&date=" + encodeURIComponent(epgProbeDate())).then(function (j) {
    if (!j || j.success !== true) { box.innerHTML = epgDisabledPane((j && j.error) || "请求失败"); return; }
    var prog = j.data.programs || [];
    if (!prog.length) { box.innerHTML = '<p class="note">该 key 当日无节目（可能未抓取/未绑定，先「绑定tvg-id」再触发抓取）。</p>'; return; }
    var hh = ['<table class="tbl"><thead><tr><th>时间</th><th>节目</th><th>描述</th></tr></thead><tbody>'];
    prog.forEach(function (p) {
      var t = p.start_time ? new Date(p.start_time * 1000).toTimeString().slice(0, 5) : "-";
      hh.push("<tr><td>" + epgEsc(t) + "</td><td>" + epgEsc(p.program_name) + "</td><td>" + epgEsc(p.description || "") + "</td></tr>");
    });
    hh.push("</tbody></table>");
    box.innerHTML = hh.join("");
  }).catch(function () { box.innerHTML = epgDisabledPane("网络错误"); });
}
function epgBind(number) {
  var provider = (document.getElementById("epgProbeProvider") || {}).value || "";
  if (!provider) { alert("请先在上方填写绑定用 provider 名"); return; }
  var cand = null;
  for (var i = 0; i < epgProbeCands.length; i++) { if (epgProbeCands[i].number === number) cand = epgProbeCands[i]; }
  if (!cand || !cand.tvg_id) { alert("该候选无 tvg-id 可绑定"); return; }
  epgCall("/api/channels/" + number + "/meta", "PATCH", {
    epg_aliases: [{ provider: provider, epg_key: cand.tvg_id }]
  });
}
