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
function epgCall(url, method, payload, okMsg) {
  var opts = { method: method };
  if (payload) {
    opts.headers = { "Content-Type": "application/json" };
    opts.body = JSON.stringify(payload);
  }
  return fetch(url, opts)
    .then(function (r) { return r.json(); })
    .then(function (j) {
      if (!j || j.success !== true) throw new Error((j && j.error) || "操作失败");
      if (okMsg) epgToast(okMsg, true);
      renderEpgUI();
    })
    .catch(function (e) { epgToast(e && e.message ? e.message : "网络错误", false); });
}
function epgStatusBadge(s) {
  var map = { ok: "b-green", missing: "b-red", retry: "b-amber", pending: "b-gray", none: "b-gray" };
  var cls = map[s] || "b-gray";
  return '<span class="badge ' + cls + '">' + epgEsc(s || "none") + "</span>";
}
function epgDisabledPane(msg) {
  return '<p class="note"><b>EPG / 台标功能未启用</b> — ' + epgEsc(msg || "运行时开关已关闭") +
    "。请到 设置 → EPG / 台标 打开「自动抓取总开关」（即时生效，无需重启）。</p>";
}

// ---- shared helpers (time + toast) ----
function epgHm(epoch) {
  // +08:00 HH:MM for a UTC epoch (engine exports are +08:00 viewer time).
  if (epoch == null) return "-";
  return new Date((epoch + 8 * 3600) * 1000).toISOString().slice(11, 16);
}
var epgToastTimer = null;
function epgToast(msg, ok) {
  var t = document.getElementById("epgToast");
  if (!t) {
    t = document.createElement("div");
    t.id = "epgToast";
    t.style.cssText = "position:fixed;top:14px;right:14px;z-index:999;" +
      "padding:10px 16px;border-radius:var(--r-md);font-size:13px;font-weight:600;" +
      "box-shadow:var(--up-lg);max-width:420px;display:none";
    document.body.appendChild(t);
  }
  t.textContent = msg || "";
  t.style.background = ok === false ? "var(--danger-bg)" : "var(--ok-bg)";
  t.style.color = ok === false ? "var(--danger)" : "var(--ok)";
  t.style.display = "block";
  if (epgToastTimer) clearTimeout(epgToastTimer);
  epgToastTimer = setTimeout(function () { t.style.display = "none"; }, 2600);
}

// ---- programme timeline modal (P3 查节目) ----
var epgProgCand = null; // { number, name, tvg_id, date } of the open modal
function epgOpenProg() {
  var m = document.getElementById("epgProgModal");
  if (m) m.style.display = "flex";
}
function epgCloseProg() {
  var m = document.getElementById("epgProgModal");
  if (m) m.style.display = "none";
  epgProgCand = null;
}
(function () {
  document.addEventListener("click", function (ev) {
    var m = document.getElementById("epgProgModal");
    if (m && m.style.display === "flex" && ev.target === m) epgCloseProg();
  });
  var b = document.getElementById("epgProgClose");
  if (b) b.addEventListener("click", epgCloseProg);
})();

// ---- P4 logo list client state (kept across re-renders) ----
var epgLogosAll = [];      // full row snapshot (refreshed on each pane render)
var epgProviders = [];     // provider snapshot (used by the edit dialog)
var epgLogoLimit = 10;     // rows per page: 10 | 50 | 100 | 1e9 ("all")
var epgLogoFilter = "all"; // status filter: all | ok | missing | retry | pending | no_url
var epgLogoPage = 1;       // 1-based page of the filtered list

function epgLogoPages(listLen) {
  if (epgLogoLimit >= 1e9) return 1;
  return Math.max(1, Math.ceil(listLen / epgLogoLimit));
}
function epgLogoNav(delta) {
  var list = epgLogoFiltered();
  var pages = epgLogoPages(list.length);
  epgLogoPage = Math.min(pages, Math.max(1, epgLogoPage + delta));
  epgLogosRender();
}
function epgLogoFiltered() {
  function match(r) {
    if (epgLogoFilter === "all") return true;
    if (epgLogoFilter === "no_url") return !r.has_url;
    return !!r.has_url && (r.status || "") === epgLogoFilter;
  }
  return epgLogosAll.filter(match);
}
function epgLogoLimitSet(v) {
  epgLogoLimit = (String(v) === "all") ? 1e9 : (parseInt(v, 10) || 10);
  epgLogoPage = 1;
  epgLogosRender();
}
function epgLogoFilterSet(v) {
  epgLogoFilter = String(v || "all");
  epgLogoPage = 1;
  epgLogosRender();
}
function epgLogosRender() {
  var box = document.getElementById("epgLogoBox");
  if (!box) return;
  var list = epgLogoFiltered();
  var pages = epgLogoPages(list.length);
  if (epgLogoPage > pages) epgLogoPage = pages;
  var start = (epgLogoPage - 1) * (epgLogoLimit >= 1e9 ? list.length : epgLogoLimit);
  var shown = list.slice(start, start + (epgLogoLimit >= 1e9 ? list.length : epgLogoLimit));
  if (!shown.length) {
    box.innerHTML = '<p class="note" style="margin:6px 10px">无匹配行。</p>';
    if (epgLogoPagerSync) epgLogoPagerSync(0, 1);
    return;
  }
  var hh = ['<table class="tbl epg-logo-table"><thead><tr><th>#</th><th>频道</th><th>key</th><th>状态</th><th>大小</th><th>错误</th><th>操作</th></tr></thead><tbody>'];
  shown.forEach(function (r) {
    var st = !r.has_url
      ? '<span class="badge b-gray">无URL</span>'
      : epgStatusBadge(r.status);
    hh.push("<tr><td>" + r.number + "</td><td>" + epgEsc(r.name) + "</td><td>" + epgEsc(r.std_key || "-") +
      "</td><td>" + st + "</td><td>" + (r.bytes != null ? r.bytes : "-") +
      "</td><td>" + epgEsc(r.err || "") + "</td><td>" +
      epgAct(r.has_url ? "编辑台标" : "补全台标", "epgEditChannelLogo(" + r.number + ")") +
      "</td></tr>");
  });
  hh.push("</tbody></table>");
  box.innerHTML = hh.join("");
  if (epgLogoPagerSync) epgLogoPagerSync(list.length, pages);
}

// Pager row under the logo table (kept in sync with the rendered page).
var epgLogoPagerSync = null;
function epgLogoBindPager() {
  var pager = document.getElementById("epgLogoPager");
  if (!pager) return;
  epgLogoPagerSync = function (total, pages) {
    if (!pager) return;
    if (!total) {
      pager.innerHTML = "";
      return;
    }
    var prev = epgLogoPage > 1
      ? '<button type="button" onclick="epgLogoNav(-1)">上一页</button>'
      : '<button type="button" disabled>上一页</button>';
    var next = epgLogoPage < pages
      ? '<button type="button" onclick="epgLogoNav(1)">下一页</button>'
      : '<button type="button" disabled>下一页</button>';
    var pageTxt = epgLogoLimit >= 1e9
      ? "全部"
      : "第 " + epgLogoPage + " / " + pages + " 页";
    pager.innerHTML = prev + " " + pageTxt + " " + next +
      ' <span class="note" style="font-size:12px">共 ' + total + " 行</span>";
  };
  epgLogosRender();
}

// ---- top stats + redesigned overview (operator first, third-party fill) ----
function epgStatsLoad() {
  // Logos tab stats only; the EPG tab now uses /api/epg/overview below.
  var logoBox = document.getElementById("epgLogoStats");
  if (!logoBox) return;
  logoBox.innerHTML = '<p class="note">加载中…</p>';
  epgGet("/api/epg/summary").then(function (j) {
    if (!j || j.success !== true) { logoBox.innerHTML = ""; return; }
    var d = j.data || {}, lg = d.logos || {};
    var card = '<div class="epg-card"><div class="epg-card-t">台标（本地）</div>' +
      '<div class="epg-card-v" style="font-size:24px"><span style="color:var(--ok)">' + (lg.ok || 0) + '</span>' +
      ' <span style="color:var(--ink-3);font-size:14px">/ 有URL ' + (lg.url_total || 0) + '</span></div>' +
      '<div class="epg-card-s"><span class="badge b-amber">待处理 ' + (lg.pending || 0) + '</span> ' +
      '<span class="badge b-gray">无URL ' + (lg.no_url || 0) + '</span></div></div>';
    logoBox.innerHTML = '<div class="epg-cards">' + card + '</div>';
  }).catch(function () { logoBox.innerHTML = ""; });
}

function epgFmtMs(ms) {
  if (!ms) return "—";
  try { return new Date(ms).toLocaleString(); } catch (e) { return String(ms); }
}
function epgOverviewLoad() {
  var stats = document.getElementById("epgStats");
  if (!stats) return;
  epgGet("/api/epg/overview").then(function (j) {
    if (!j || j.success !== true) {
      var msg = (j && j.error) || "读取概览失败";
      ["epgStats", "epgFlow", "epgDaily", "epgCov"].forEach(function (id) {
        var el = document.getElementById(id);
        if (el) el.innerHTML = '<p class="note">' + epgEsc(msg) + '</p>';
      });
      return;
    }
    var d = j.data || {}, su = d.summary || {}, days = d.days || [];
    var total = su.total_channels || 0;
    var cards = [];
    function card(title, main, sub) {
      cards.push('<div class="epg-card"><div class="epg-card-t">' + title + '</div>' +
        '<div class="epg-card-v">' + main + '</div>' +
        '<div class="epg-card-s">' + sub + '</div></div>');
    }
    card("今日有节目", '<span style="color:var(--ok)">' + (su.covered_today || 0) + '</span>' +
      ' <span style="color:var(--ink-3);font-size:14px">/ ' + total + '</span>',
      '缺 <b>' + (su.missing_today || 0) + '</b> 个频道');
    card("来源", '<span style="color:var(--ok)">' + (su.operator_today || 0) + '</span> + ' +
      '<span style="color:var(--ink)">' + (su.thirdparty_fill_today || 0) + '</span>',
      '运营商 + 第三方补缺');
    card("正在播", '<span style="color:var(--ok)">' + (su.current_program || 0) + '</span>' +
      ' <span style="color:var(--ink-3);font-size:14px">/ ' + total + '</span>',
      '当前时刻有节目');
    card("明日覆盖", '<span style="color:var(--ink)">' + (su.covered_tomorrow || 0) + '</span>' +
      ' <span style="color:var(--ink-3);font-size:14px">/ ' + total + '</span>',
      d.tomorrow ? epgEsc(d.tomorrow) : "-");
    var win = days.length ? (days[0].date + " ~ " + days[days.length - 1].date) + "（" + days.length + " 天）" : "暂无节目";
    stats.innerHTML = '<div class="epg-cards">' + cards.join("") + '</div>' +
      '<p class="note" style="margin-top:10px">今日 <b>' + (su.covered_today || 0) + '/' + total +
      '</b> 个频道有节目（运营商 ' + (su.operator_today || 0) + ' + 第三方补缺 ' + (su.thirdparty_fill_today || 0) +
      '，缺 ' + (su.missing_today || 0) + '），正在播 <b>' + (su.current_program || 0) + '</b> 个 · 数据范围 ' +
      epgEsc(win) + '。规则：<b>运营商 EPG 优先</b>，第三方源只补空缺。</p>';

    // Chain strip: source capture -> operator EPG -> third-party fill.
    var flow = document.getElementById("epgFlow");
    if (flow) {
      var sync = d.sync || [];
      var hh = ['<div class="row" style="gap:8px;flex-wrap:wrap;align-items:center">' +
        '<span class="badge b-green">① 官方源抓取</span><span style="color:var(--ink-3)">→</span>' +
        '<span class="badge b-green">② 运营商 EPG（优先）</span><span style="color:var(--ink-3)">→</span>' +
        '<span class="badge b-gray">③ 第三方补缺</span></div>'];
      if (!sync.length) {
        hh.push('<p class="note" style="margin-top:8px">尚未配置官方 IPTV 接口；第三方源仍可独立抓取。</p>');
      } else {
        hh.push('<table class="tbl" style="margin-top:8px"><thead><tr><th>官方接口</th><th>上次抓取</th><th>运营商 EPG</th><th>联动</th></tr></thead><tbody>');
        sync.forEach(function (r) {
          var linked = r.operator_provider_id
            ? '<span class="badge ' + (r.operator_enabled ? "b-green" : "b-gray") + '">' +
              (r.operator_enabled ? "已联动" : "已停用") + '</span>'
            : '<span class="badge b-amber">待创建</span>';
          hh.push("<tr><td>" + epgEsc(r.interface_name || ("#" + r.interface_id)) +
            (r.interface_enabled ? '' : ' <span class="badge b-gray">接口停用</span>') + "</td><td>" +
            epgEsc(epgFmtMs(r.interface_last_fetch_at_ms)) + "</td><td>" +
            (r.operator_provider_id ? ("#" + r.operator_provider_id + " " + epgEsc(r.operator_provider_name || "")) : "—") +
            "</td><td>" + linked + "</td></tr>");
        });
        hh.push("</tbody></table>");
      }
      flow.innerHTML = hh.join("");
    }

    // Daily coverage table (inside the 覆盖明细 fold).
    var daily = document.getElementById("epgDaily");
    if (daily) {
      if (!days.length) { daily.innerHTML = '<p class="note">暂无节目数据。</p>'; }
      else {
        var dh = ['<table class="tbl"><thead><tr><th>日期</th><th>运营商</th><th>第三方</th><th>合计</th><th>节目数</th></tr></thead><tbody>'];
        days.slice().reverse().forEach(function (x) {
          var eff = x.total_channels || 0;
          dh.push('<tr' + (x.today ? ' style="background:var(--bg-sunken)"' : '') + '><td>' + epgEsc(x.date) +
            (x.today ? ' <span class="badge b-green">今日</span>' : '') + '</td><td>' + (x.operator_channels || 0) +
            '</td><td>' + (x.thirdparty_channels || 0) + '</td><td><b>' + eff + '</b> / ' + total +
            '</td><td>' + ((x.operator_programs || 0) + (x.thirdparty_programs || 0)) + '</td></tr>');
        });
        dh.push("</tbody></table>");
        daily.innerHTML = dh.join("");
      }
    }

    // Group coverage table (inside the 覆盖明细 fold).
    var box = document.getElementById("epgCov");
    if (box) {
      var groups = d.groups || [];
      epgCovGroups = groups;
      if (!groups.length) { box.innerHTML = '<p class="note">暂无频道分组数据。</p>'; }
      else {
        var gh = ['<table class="tbl epg-cov-table"><thead><tr><th>分组</th><th>有节目</th><th>缺</th><th>正在播</th><th></th></tr></thead><tbody>'];
        groups.forEach(function (g, idx) {
          var jump = g.group ? epgAct("跳转", "epgJumpGroup(" + idx + ")") : "";
          gh.push("<tr><td>" + epgEsc(g.group || "(未分组)") + "</td><td><b>" + (g.covered || 0) + "</b> / " +
            g.total + "</td><td>" + (g.missing || 0) + "</td><td>" + (g.current || 0) +
            "</td><td>" + jump + "</td></tr>");
        });
        gh.push("</tbody></table>");
        box.innerHTML = gh.join("");
        epgLabelTables(box);
      }
    }
  }).catch(function () {
    ["epgStats", "epgFlow", "epgDaily", "epgCov"].forEach(function (id) {
      var el = document.getElementById(id);
      if (el) el.innerHTML = '<p class="note">网络错误</p>';
    });
  });
}

// Copy column headings onto each cell so narrow screens can lay the same
// table out as labelled cards without changing the data or desktop columns.
function epgLabelTables(root) {
  if (!root || !root.querySelectorAll) return;
  Array.prototype.forEach.call(root.querySelectorAll("table.tbl"), function (tbl) {
    var heads = tbl.querySelectorAll("thead th");
    if (!heads.length) return;
    Array.prototype.forEach.call(tbl.querySelectorAll("tbody tr"), function (tr) {
      Array.prototype.forEach.call(tr.children, function (td, i) {
        if (td.tagName === "TD" && heads[i]) {
          td.setAttribute("data-label", heads[i].textContent.trim());
        }
      });
    });
    tbl.setAttribute("data-label-ready", "1");
  });
}

// Tables are rendered asynchronously in several places; one observer keeps
// labels in sync for the whole pane, including job rows refreshed every 3 s.
function epgWatchTables(root) {
  epgLabelTables(root);
  if (!root || !window.MutationObserver || root._epgTableWatch) return;
  root._epgTableWatch = new MutationObserver(function () { epgLabelTables(root); });
  root._epgTableWatch.observe(root, { childList: true, subtree: true });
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
      epgWatchTables(body);
      epgJobAutoRefresh((st.data && st.data.job) || {});
      epgStatsLoad();
      epgLogoBindPager();
      epgOverviewLoad();
      epgCapacityLoad();
      if (__epgPendingName) {
        var inp = document.getElementById("epgProbeName");
        if (inp) {
          inp.value = __epgPendingName;
          __epgPendingName = null;
          // Bring the probe/match panel into view (channel row EPG button
          // jumps here), flash its border, then run the probe. The stats /
          // coverage panels load async above/below and shift layout, so the
          // scroll is repeated once the page has settled.
          function scrollToDebug(pan) {
            if (!pan) return;
            if (pan.tagName === "DETAILS") pan.open = true; // folded by default
            pan.scrollIntoView({ behavior: "smooth", block: "start" });
            pan.style.outline = "2px solid var(--accent)";
          }
          var pan0 = document.getElementById("epgPanelDebug");
          scrollToDebug(pan0);
          setTimeout(function () {
            var pan = document.getElementById("epgPanelDebug");
            scrollToDebug(pan);
            if (pan) setTimeout(function () { pan.style.outline = ""; }, 1600);
          }, 800);
          epgProbeRun();
        }
      }
    }).catch(function () { body.innerHTML = epgDisabledPane("网络错误"); });
  }).catch(function () { body.innerHTML = epgDisabledPane("网络错误"); });
}

// P1 running-job body (state line + last results with time col + actions).
// Reused for the 3s auto-refresh while a job is running.
function epgJobActionsHtml(job) {
  var running = (job.state || "") === "running";
  return '<div class="row" style="gap:8px;align-items:center;flex-wrap:wrap">' +
    epgAct("立即抓取全部", "epgFetchAll()") +
    (running ? epgAct("取消", "epgCancel()") : "") +
    '<span class="note">状态：<b>' + epgEsc(job.state || "idle") + '</b>' +
    (job.running_provider_id != null ? " · 正在抓 #" + job.running_provider_id : "") +
    (job.cancelled ? ' · <span class="badge b-amber">已取消</span>' : "") +
    (job.daily_last_ms ? " · 最近定时 " + new Date(job.daily_last_ms).toLocaleTimeString() : "") +
    "</span></div>";
}
function epgJobBodyHtml(job) {
  var s = [];
  var last = (job.last_results || []).slice(0, 8);
  if (!last.length) {
    s.push('<p class="note">本轮还没有抓取记录。</p>');
    return s.join("");
  }
  s.push('<table class="tbl epg-job-table"><thead><tr><th>时间</th><th>数据源</th><th>结果</th><th>读取/入库/变更</th><th>错误</th></tr></thead><tbody>');
  last.forEach(function (r) {
    var okTxt = r.ok
      ? (r.not_modified
        ? '<span class="badge b-gray" title="源文件未变化，未重新导入">未变化</span>'
        : '<span class="badge b-green">成功</span>')
      : '<span class="badge b-red">失败</span>';
    var at = r.at_ms ? new Date(r.at_ms).toTimeString().slice(0, 8) : "-";
    var counts = r.not_modified ? "—" : ((r.read || 0) + " / " + (r.kept || 0) + " / " + (r.changed || 0));
    s.push("<tr><td>" + epgEsc(at) + "</td><td>" + epgEsc(r.provider_name || r.provider_id) +
      "</td><td>" + okTxt + "</td><td>" + counts + "</td><td>" + epgEsc(r.error || "") + "</td></tr>");
  });
  s.push("</tbody></table>");
  return s.join("");
}
// 3s polling of the running job while `state=running`; stops on idle/error.
var epgJobTimer = null;
function epgJobAutoRefresh(job) {
  if (epgJobTimer) { clearInterval(epgJobTimer); epgJobTimer = null; }
  if (!job || (job.state || "") !== "running") return;
  epgJobTimer = setInterval(function () {
    var pane = document.getElementById("pane-epg");
    if (!pane || !pane.classList.contains("active")) { // left the EPG tab
      if (epgJobTimer) { clearInterval(epgJobTimer); epgJobTimer = null; }
      return;
    }
    epgGet("/api/epg/admin/status").then(function (j) {
      var body = document.getElementById("epgJobBody");
      var acts = document.getElementById("epgJobActions");
      if (!j || j.success !== true) return;
      var nb = (j.data && j.data.job) || {};
      if (body) body.innerHTML = epgJobBodyHtml(nb);
      if (acts) acts.innerHTML = epgJobActionsHtml(nb);
      if ((nb.state || "") !== "running" && epgJobTimer) {
        clearInterval(epgJobTimer);
        epgJobTimer = null;
        epgOverviewLoad();
      }
    }).catch(function () {});
  }, 3000);
}

function epgPanes(st, lg) {
  var h = [];
  var bar = document.querySelector("#pane-epg .subtabs");
  var active = (window.omniSubtabName && window.omniSubtabName(bar)) || "epg";
  function pane(name, html) {
    return '<div class="subpane' + (name === active ? " active" : "") +
      '" data-subpane="' + name + '">' + html + "</div>";
  }
  // ---- EPG tab: 状态 → 数据源 →（折叠）明细 ----
  h.push('<div class="panel" id="epgPanelTop"><h2>EPG 状态 <span class="count">运营商优先 · 第三方补缺</span></h2>' +
    '<div id="epgStats"><p class="note">加载中…</p></div>' +
    '<div id="epgFlow"><p class="note">加载中…</p></div>' +
    '<div id="epgJobActions">' + epgJobActionsHtml(st.job || {}) + "</div></div>");

  // ---- 数据源（唯一需要日常操作的表）----
  var provs = st.providers || [];
  epgProviders = provs;
  h.push('<div class="panel" id="epgPanelProviders"><h2>数据源 <span class="count">数字越小越优先</span></h2><div>');
  if (!provs.length) {
    h.push('<p class="note">暂无数据源 —— 抓一次官方 IPTV 源会自动创建运营商 EPG；也可以在下方添加第三方 XMLTV 源。</p>');
  } else {
    h.push('<table class="tbl epg-provider-table"><thead><tr><th>名称</th><th>地址 / 联动</th><th>优先级</th><th>定时 · 随源联动</th><th>状态</th><th>操作</th></tr></thead><tbody>');
    provs.slice().sort(function (a, b) { return (a.priority - b.priority) || (a.id - b.id); }).forEach(function (p) {
      var isOp = p.kind === "operator";
      var cd = p.cooldown_until_ms || 0;
      var cdb = (cd > Date.now())
        ? ' <span class="badge b-amber" title="失败冷却至 ' + new Date(cd).toLocaleTimeString() + '，自动轮会跳过">冷却中</span>'
        : "";
      var kindTxt = isOp ? '<span class="badge b-green">运营商</span>'
        : '<span class="badge b-gray">第三方 ' + epgEsc(p.kind) + "</span>";
      var cov = p.programs
        ? ('<div class="note">' + (p.channels || 0) + ' 频道 · ' + (p.programs || 0) + ' 节目</div>')
        : '<div class="note">尚无节目</div>';
      var addr = isOp
        ? ('随官方接口联动' + (p.interface_name ? ' · ' + epgEsc(p.interface_name) : ''))
        : "<span style='word-break:break-all'>" + epgEsc(p.url) + "</span>";
      var iv = Number(p.interval_min || 0);
      var sched = iv > 0 ? ('每 ' + iv + ' 分钟') : '仅全局定时';
      var syncTxt = isOp ? '链首' : (p.sync_after_source ? '随源联动：是' : '随源联动：否');
      var stateTxt = (p.enabled ? '<span class="badge b-green">启用</span>' : '<span class="badge b-gray">停用</span>') + cdb +
        '<div class="note">上次 ' + epgEsc(epgFmtMs(p.last_fetch_at_ms)) + '</div>';
      var acts = epgAct("编辑", "epgEditProvider(" + p.id + ")");
      acts += epgAct(p.enabled ? "停用" : "启用", "epgToggle(" + p.id + "," + (p.enabled ? "false" : "true") + ")");
      acts += epgAct("抓取", "epgFetchOne(" + p.id + ")");
      if (!isOp) acts += epgAct("删除", "epgDel(" + p.id + ")");
      h.push("<tr><td><b>" + epgEsc(p.name) + "</b> " + kindTxt + cov + "</td><td>" + addr +
        "</td><td>" + (isOp ? '<span class="badge b-green">优先</span> ' : '') + p.priority +
        "</td><td>" + sched + '<div class="note">' + syncTxt + "</div></td><td>" + stateTxt +
        "</td><td>" + acts + "</td></tr>");
      // Inline editor row (hidden until 编辑 is clicked).
      h.push('<tr id="epgEditRow' + p.id + '" style="display:none"><td colspan="6">' +
        '<div class="row" style="gap:6px;flex-wrap:wrap;align-items:center">' +
        '<span class="note">编辑 #' + p.id + "</span>" +
        '<input id="epgEdName' + p.id + '" value="' + epgEsc(p.name) + '" placeholder="名称" style="max-width:150px">' +
        (isOp
          ? '<span class="note">地址/类型：随官方接口联动，不可改</span>'
          : ('<input id="epgEdUrl' + p.id + '" value="' + epgEsc(p.url) + '" placeholder="http(s)://…" style="min-width:260px">' +
            '<select id="epgEdKind' + p.id + '">' +
            '<option value="xmltv"' + (p.kind === "xmltv" ? " selected" : "") + '>xmltv</option>' +
            '<option value="diyp"' + (p.kind === "diyp" ? " selected" : "") + '>diyp</option>' +
            "</select>")) +
        '<input id="epgEdPrio' + p.id + '" value="' + Number(p.priority == null ? 0 : p.priority) + '" placeholder="优先级" style="max-width:90px">' +
        '<input id="epgEdIv' + p.id + '" value="' + iv + '" placeholder="定时(分钟)" style="max-width:110px" title="每 N 分钟自动抓取；0 = 只跟随 EPG 全局定时">' +
        (isOp ? "" : ('<label style="color:var(--ink-2);font-size:12px"><input type="checkbox" id="epgEdSync' + p.id + '"' +
          (p.sync_after_source ? " checked" : "") + ' style="vertical-align:middle"> 随源联动</label>')) +
        epgAct("保存", "epgSaveProvider(" + p.id + ")") +
        epgAct("取消", "epgEditProvider(" + p.id + ")") +
        "</div></td></tr>");
    });
    h.push("</tbody></table>");
  }
  // Add form folded: 日常不需要，只有新增第三方源时才展开。
  h.push('<details class="epg-fold"><summary>添加第三方源</summary><div class="epg-fold-body">' +
    '<div class="row" style="gap:6px;flex-wrap:wrap;align-items:center">' +
    '<input id="epgNewName" placeholder="名称，如 51zmt" style="max-width:150px">' +
    '<select id="epgNewKind"><option value="xmltv">xmltv</option><option value="diyp">diyp</option></select>' +
    '<input id="epgNewUrl" placeholder="http(s)://…" style="min-width:240px">' +
    '<input id="epgNewPrio" placeholder="优先级(默认0)" style="max-width:110px">' +
    '<input id="epgNewInterval" placeholder="定时(分钟,0=仅全局)" style="max-width:150px">' +
    '<label style="color:var(--ink-2);font-size:12px"><input type="checkbox" id="epgNewSync" style="vertical-align:middle"> 随源联动</label>' +
    epgAct("添加", "epgAddProvider()") + "</div>" +
    '<p class="note">第三方源只补运营商没有的频道和时段；勾选「随源联动」后，官方源抓取完会接着抓它。</p>' +
    "</div></details>");
  h.push("</div></div>");

  // ---- Logos tab: registry panel is collected separately ----
  var logoStart = h.length;
  var rows = lg.rows || [];
  epgLogosAll = rows;
  var counts = { ok: 0, missing: 0, retry: 0, pending: 0, no_url: 0 };
  rows.forEach(function (r) {
    if (!r.has_url) counts.no_url++;
    else if (r.status) counts[r.status] = (counts[r.status] || 0) + 1;
  });
  h.push('<div class="panel"><h2>台标（本地 ' + epgEsc(lg.dir || "-") + "，模式 " + epgEsc(lg.mode || "local") +
    "）</h2><div style='padding:10px 16px'>");
  if (lg.enabled === false) {
    h.push('<p class="note">台标总开关已关闭（设置 → EPG / 台标 → 台标总开关）：不再下载/迁移台标，"补抓"接口返回未启用；' +
      "下面的注册表仍可查看历史结果。</p>");
  }
  h.push("<p>共 " + rows.length + " 频道 · 台标URL " + (counts.ok + counts.missing + counts.retry + counts.pending) +
    " · ok " + (counts.ok || 0) + " · 待处理 " + (counts.missing + counts.retry + counts.pending) +
    " · 无URL " + (counts.no_url || 0) + "</p>");
  h.push('<p class="note">台标缺失或下载失败？点击某行的「补全台标 / 编辑台标」会打开该频道的编辑面板并定位到台标输入框；' +
    "在频道管理列表中也可以随时点「编辑」补全。</p>");
  h.push('<div class="row" style="gap:8px;flex-wrap:wrap;padding-bottom:8px">' +
    '<label style="color:var(--ink-2);font-size:12px">每页 ' +
    '<select id="epgLogoLimitSel" onchange="epgLogoLimitSet(this.value)" style="padding:4px 6px">' +
    '<option value="10"' + (epgLogoLimit === 10 ? " selected" : "") + '>10</option>' +
    '<option value="50"' + (epgLogoLimit === 50 ? " selected" : "") + '>50</option>' +
    '<option value="100"' + (epgLogoLimit === 100 ? " selected" : "") + '>100</option>' +
    '<option value="all"' + (epgLogoLimit >= 1e9 ? " selected" : "") + '>全部</option>' +
    "</select></label>" +
    '<label style="color:var(--ink-2);font-size:12px">状态 ' +
    '<select id="epgLogoFilterSel" onchange="epgLogoFilterSet(this.value)" style="padding:4px 6px">' +
    [['all', '全部'], ['ok', 'ok'], ['missing', 'missing'], ['retry', 'retry'], ['pending', 'pending'], ['no_url', '无URL']].map(function (s) {
      return '<option value="' + s[0] + '"' + (epgLogoFilter === s[0] ? " selected" : "") + ">" + s[1] + "</option>";
    }).join("") +
    "</select></label>" +
    (lg.enabled === false ? "" : (epgAct("补抓缺失", "epgRefetch(false)") + epgAct("全部重抓", "epgRefetch(true)"))) + "</div>");
  h.push('<div class="well" style="height:340px;overflow:auto">' +
    '<div id="epgLogoBox"></div></div>');
  h.push('<div id="epgLogoPager" style="padding:8px 2px 0;display:flex;gap:6px;align-items:center;flex-wrap:wrap"></div>');
  h.push("</div></div>");
  var logoHtml = h.splice(logoStart).join("");
  // ---- 折叠明细：覆盖 / 抓取记录 / 调试 / 容量 ----
  h.push('<details class="epg-fold"><summary>覆盖明细（按天 / 按分组）</summary><div class="epg-fold-body">' +
    '<div id="epgDaily"><p class="note">加载中…</p></div>' +
    '<div id="epgCov"><p class="note">加载中…</p></div>' +
    "</div></details>");

  h.push('<details class="epg-fold"><summary>抓取记录</summary><div class="epg-fold-body">' +
    '<div id="epgJobBody">' + epgJobBodyHtml(st.job || {}) + "</div></div></details>");

  var provOpts = (st.providers || []).map(function (p) {
    return '<option value="' + epgEsc(p.name) + '">' + epgEsc(p.name) +
      (p.enabled ? "" : " (停用)") + "</option>";
  }).join("");
  h.push('<details class="epg-fold" id="epgPanelDebug"><summary>节目调试 / 匹配测试</summary><div class="epg-fold-body">' +
    '<div class="row" style="gap:6px;flex-wrap:wrap;padding-bottom:8px">' +
    '<input id="epgProbeName" placeholder="频道名，如 湖南卫视" style="max-width:200px">' +
    '<input id="epgProbeDate" placeholder="YYYY-MM-DD(空=今天)" style="max-width:160px">' +
    epgAct("匹配/查询", "epgProbeRun()") +
    '<label style="color:var(--ink-2);font-size:12px">绑定源 ' +
    '<select id="epgProbeProvider" style="padding:6px 8px;max-width:220px">' +
    '<option value="">选择数据源…</option>' + provOpts +
    "</select></label></div>" +
    '<div class="well"><div id="epgProbeOut"><p class="note">输入频道名点「匹配/查询」：显示候选 →「查节目」看时间轴，「绑定 tvg-id」写入该频道别名。</p></div></div>' +
    "</div></details>");

  h.push('<details class="epg-fold" id="epgPanelCap"><summary>容量与维护</summary><div class="epg-fold-body">' +
    '<div id="epgCap"><p class="note">加载中…</p></div></div></details>');
  // The logo registry gets its own tab; its stats card is filled by epgStatsLoad.
  var logoStats = '<div class="panel"><h2>统计概览 <span class="count">台标</span></h2>' +
    '<div id="epgLogoStats" style="padding:12px 16px"><p class="note">加载中…</p></div></div>';
  return pane("epg", h.join("")) + pane("logos", logoStats + logoHtml);
}
// ---- P2 actions ----
function epgAddProvider() {
  var name = (document.getElementById("epgNewName") || {}).value || "";
  var url = (document.getElementById("epgNewUrl") || {}).value || "";
  var kind = (document.getElementById("epgNewKind") || {}).value || "xmltv";
  var prio = parseInt((document.getElementById("epgNewPrio") || {}).value || "0", 10);
  if (isNaN(prio)) prio = 0;
  var iv = parseInt((document.getElementById("epgNewInterval") || {}).value || "0", 10);
  if (isNaN(iv) || iv < 0) iv = 0;
  var sync = !!(document.getElementById("epgNewSync") || {}).checked;
  if (!name || !url) { epgToast("请填写 provider 名称与 URL", false); return; }
  epgCall("/api/epg/admin/providers", "POST", {
    name: name, kind: kind, url: url, priority: prio, enabled: true,
    interval_min: iv, sync_after_source: sync,
  }, "已添加第三方 provider");
}
function epgToggle(id, on) {
  epgCall("/api/epg/admin/providers/" + id, "PATCH", { enabled: on });
}
// Edit a provider in place (PATCH /api/epg/admin/providers/:id). The editor is
// an inline row under the provider, so third-party URL / kind / priority /
// schedule / source-sync can all be changed in one place.
function epgEditProvider(id) {
  var row = document.getElementById("epgEditRow" + id);
  if (!row) { epgToast("provider #" + id + " 不在当前列表里，请刷新", false); return; }
  row.style.display = row.style.display === "none" ? "" : "none";
}
function epgSaveProvider(id) {
  var p = null;
  epgProviders.forEach(function (x) { if (Number(x.id) === Number(id)) p = x; });
  if (!p) { epgToast("provider #" + id + " 不在当前列表里，请刷新", false); return; }
  function val(suffix) {
    var el = document.getElementById("epgEd" + suffix + id);
    return el ? String(el.value || "").trim() : "";
  }
  var name = val("Name");
  if (!name) { epgToast("名称不能为空", false); return; }
  var prio = parseInt(val("Prio") || "0", 10);
  if (isNaN(prio)) { epgToast("优先级必须是数字", false); return; }
  var iv = parseInt(val("Iv") || "0", 10);
  if (isNaN(iv) || iv < 0) { epgToast("定时必须是 ≥0 的分钟数", false); return; }
  var payload = { name: name, priority: prio, interval_min: iv };
  if (p.kind === "operator") {
    // Operator providers are bound to the official interface; URL/kind stay.
    epgCall("/api/epg/admin/providers/" + id, "PATCH", payload, "已更新运营商 provider #" + id);
    return;
  }
  var url = val("Url");
  if (!/^https?:\/\//i.test(url)) { epgToast("URL 必须以 http:// 或 https:// 开头", false); return; }
  var kindEl = document.getElementById("epgEdKind" + id);
  var kind = kindEl ? String(kindEl.value || "xmltv") : (p.kind || "xmltv");
  if (kind !== "xmltv" && kind !== "diyp") { epgToast("类型只能是 xmltv 或 diyp", false); return; }
  var syncEl = document.getElementById("epgEdSync" + id);
  payload.url = url;
  payload.kind = kind;
  payload.sync_after_source = !!(syncEl && syncEl.checked);
  epgCall("/api/epg/admin/providers/" + id, "PATCH", payload, "已更新 provider #" + id);
}
function epgTest(id) {
  epgCall("/api/epg/admin/providers/" + id + "/test", "POST", {}, "已发起单源测试抓取");
}
function epgFetchOne(id) {
  epgCall("/api/epg/admin/fetch", "POST", { provider_id: id }, "已发起抓取");
}
async function epgDel(id) {
  if (!(await window.uiConfirm("删除 provider #" + id + "？", { title: "删除 EPG Provider", okText: "删除" }))) return;
  epgCall("/api/epg/admin/providers/" + id, "DELETE", null, "已删除 provider");
}
function epgFetchAll() {
  epgCall("/api/epg/admin/fetch", "POST", {}, "已发起全量抓取");
}
function epgCancel() {
  epgCall("/api/epg/admin/fetch/cancel", "POST", {}, "已请求取消");
}
function epgRefetch(refreshAll) {
  epgCall("/api/epg/logos/refetch", "POST", { refresh_all: !!refreshAll },
    refreshAll ? "已请求全部重抓台标" : "已请求补抓缺失台标");
}

// ---- P5 coverage summary ----
var epgCovGroups = [];
function epgJumpGroup(i) {
  var g = (epgCovGroups[i] || {}).group || "";
  if (!g) return;
  window.__epgJumpGroup = g;
  location.hash = "#channels";
}
// Open a channel's editor in the channel manager with the logo field focused.
// Used by the logo registry rows so missing / failed logos can be completed
// right where the gap is noticed.
function epgEditChannelLogo(id) {
  if (id == null) return;
  window.__channelEditTarget = { id: id, ts: Date.now(), focus: "logo" };
  location.hash = "#channels";
}
function epgCoverageLoad() {  var box = document.getElementById("epgCov");
  if (!box) return;
  epgGet("/api/epg/coverage").then(function (j) {
    if (!j || j.success !== true) { box.innerHTML = ""; return; }
    var groups = j.data.groups || [];
    epgCovGroups = groups;
    if (!groups.length) { box.innerHTML = '<p class="note">暂无频道分组数据。</p>'; return; }
    var hh = ['<table class="tbl epg-cov-table"><thead><tr><th>分组</th><th>频道</th><th>有EPG</th><th>无EPG</th><th>台标ok</th><th>有台标URL</th><th></th></tr></thead><tbody>'];
    groups.forEach(function (g, idx) {
      var jump = g.group ? epgAct("跳转", "epgJumpGroup(" + idx + ")") : "";
      hh.push("<tr><td>" + epgEsc(g.group || "(未分组)") + "</td><td>" + g.total + "</td><td>" +
        g.with_epg + "</td><td>" + g.no_epg + "</td><td>" + g.logo_ok + "</td><td>" + g.logo_url +
        "</td><td>" + jump + "</td></tr>");
    });
    var sum = groups.reduce(function (a, g) {
      a.total += g.total || 0; a.with_epg += g.with_epg || 0;
      a.no_epg += g.no_epg || 0; a.logo_ok += g.logo_ok || 0; a.logo_url += g.logo_url || 0;
      return a;
    }, { total: 0, with_epg: 0, no_epg: 0, logo_ok: 0, logo_url: 0 });
    hh.push('<tr style="border-top:1px solid var(--line)"><td><b>合计</b></td><td><b>' + sum.total +
      "</b></td><td><b>" + sum.with_epg + "</b></td><td><b>" + sum.no_epg + "</b></td><td><b>" +
      sum.logo_ok + "</b></td><td><b>" + sum.logo_url + "</b></td><td></td></tr>");
    hh.push("</tbody></table>");
    box.innerHTML = hh.join("");
  }).catch(function () { box.innerHTML = ""; });
}

// ---- P6 capacity / maintenance ----
function epgCapSize(b) {
  if (b == null) return "-";
  if (b < 1024) return b + " B";
  if (b < 1024 * 1024) return (b / 1024).toFixed(1) + " KB";
  return (b / 1024 / 1024).toFixed(2) + " MB";
}
function epgCapacityLoad() {
  var box = document.getElementById("epgCap");
  if (!box) return;
  box.innerHTML = '<p class="note">加载中…</p>';
  epgGet("/api/epg/capacity").then(function (j) {
    if (!j || j.success !== true) { box.innerHTML = ""; return; }
    var d = j.data || {};
    var ec = d.epg_cache || {}, lg = d.logo || {}, db = d.db_file || {};
    var win = (ec.min_date || "-") + " ~ " + (ec.max_date || "-");
    var rows = [
      ["EPG 缓存", ec.rows + " 行 · " + ec.keys + " 个 key · 日期 " + win],
      ["保留天数", d.retention_days + " 天（设置 → EPG/台标 可运行时调整）"],
      ["台标注册表", "总 " + lg.registry_total + " · ok " + lg.registry_ok + " · 模式 " + epgEsc(lg.mode)],
      ["台标文件", lg.files + " 个 · " + epgCapSize(lg.bytes) + (lg.dir ? " · " + epgEsc(lg.dir) : "")],
      ["SQLite 库", epgCapSize(db.bytes) + (db.path ? " · " + epgEsc(db.path) : "")],
    ];
    var hh = ['<table class="tbl"><tbody>'];
    rows.forEach(function (r) {
      hh.push("<tr><td style='width:120px;color:var(--ink-2)'>" + r[0] + "</td><td>" + epgEsc(r[1]) + "</td></tr>");
    });
    hh.push("</tbody></table>");
    hh.push('<div class="row" style="gap:8px;padding-top:10px">' +
      epgAct("手动清理", "epgCapacityCleanup()") + epgAct("VACUUM", "epgCapacityVacuum()") +
      '<span class="note">清理 = retention + 孤儿审计；VACUUM 仅手动、不自动跑</span></div>');
    box.innerHTML = hh.join("");
  }).catch(function () { box.innerHTML = ""; });
}
async function epgCapacityCleanup() {
  if (!(await window.uiConfirm("立即执行 retention + 孤儿清理？", { title: "容量清理", okText: "执行" }))) return;
  epgCall("/api/epg/capacity/cleanup", "POST", {}, "清理完成");
}
async function epgCapacityVacuum() {
  if (!(await window.uiConfirm("执行 VACUUM（压缩 SQLite，期间写操作可能阻塞）？", { title: "VACUUM", okText: "执行" }))) return;
  epgCall("/api/epg/capacity/vacuum", "POST", {}, "VACUUM 完成");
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
    var hh = ['<table class="tbl epg-probe-table"><thead><tr><th>#</th><th>频道</th><th>tvg-id</th><th>距离</th><th>置信度</th><th>操作</th></tr></thead><tbody>'];
    cands.forEach(function (c) {
      var acts = epgAct("查节目", "epgShowProgram(" + c.number + ")");
      if (c.tvg_id) acts += epgAct("绑定tvg-id", "epgBind(" + c.number + ")");
      hh.push("<tr><td>" + c.number + "</td><td>" + epgEsc(c.name) + "</td><td>" + epgEsc(c.tvg_id || "-") +
        "</td><td>" + c.distance + "</td><td>" + (c.confidence * 100).toFixed(0) + "%</td><td>" + acts + "</td></tr>");
    });
    hh.push("</tbody></table>");
    out.innerHTML = hh.join("");
  }).catch(function () { out.innerHTML = epgDisabledPane("网络错误"); });
}
// Programme timeline in a modal: title = candidate channel name + queried date.
function epgShowProgram(number) {
  var cand = null;
  for (var i = 0; i < epgProbeCands.length; i++) { if (epgProbeCands[i].number === number) cand = epgProbeCands[i]; }
  if (!cand) return;
  var date = epgProbeDate();
  epgProgCand = { number: cand.number, name: cand.name, tvg_id: cand.tvg_id, date: date };
  var t = document.getElementById("epgProgTitle");
  if (t) t.textContent = cand.name;
  var s = document.getElementById("epgProgSub");
  if (s) s.textContent = date + "（+08:00）节目单";
  var body = document.getElementById("epgProgBody");
  if (body) body.innerHTML = '<p class="note">查询中…</p>';
  epgOpenProg();
  var ch = cand.tvg_id || cand.name;
  epgGet("/api/epg/program?ch=" + encodeURIComponent(ch) + "&date=" + encodeURIComponent(date)).then(function (j) {
    if (!body) return;
    if (!j || j.success !== true) { body.innerHTML = epgDisabledPane((j && j.error) || "请求失败"); return; }
    var prog = j.data.programs || [];
    if (!prog.length) {
      body.innerHTML = '<p class="note">该 key 当日无节目（可能未抓取/未绑定，先「绑定tvg-id」再触发抓取）。</p>';
      return;
    }
    var hh = ['<table class="tbl epg-program-table"><thead><tr><th>时间</th><th>节目</th><th>描述</th></tr></thead><tbody>'];
    prog.forEach(function (p) {
      var t = epgHm(p.start_time) + "–" + epgHm(p.end_time);
      hh.push("<tr><td>" + epgEsc(t) + "</td><td>" + epgEsc(p.program_name) + "</td><td>" + epgEsc(p.description || "") + "</td></tr>");
    });
    hh.push("</tbody></table>");
    body.innerHTML = hh.join("");
    epgLabelTables(body);
  }).catch(function () { if (body) body.innerHTML = epgDisabledPane("网络错误"); });
}
function epgBind(number) {
  var sel = document.getElementById("epgProbeProvider");
  var provider = sel ? (sel.value || "").trim() : "";
  if (!provider) { epgToast("请先选择绑定用 provider", false); return; }
  var cand = null;
  for (var i = 0; i < epgProbeCands.length; i++) { if (epgProbeCands[i].number === number) cand = epgProbeCands[i]; }
  if (!cand || !cand.tvg_id) { epgToast("该候选无 tvg-id 可绑定", false); return; }
  fetch("/api/channels/" + number + "/meta", {
    method: "PATCH",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ epg_aliases: [{ provider: provider, epg_key: cand.tvg_id }] }),
  })
    .then(function (r) { return r.json(); })
    .then(function (j) {
      if (!j || j.success !== true) throw new Error((j && j.error) || "绑定失败");
      epgToast("已绑定 " + cand.name + " → " + provider + ":" + cand.tvg_id, true);
      renderEpgUI();
    })
    .catch(function (e) { epgToast("绑定失败: " + e.message, false); });
}
