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
function epgAct(label, expr, cls, disabled) {
  // label = visible text; expr = handler JS WITHOUT quotes (number-only args).
  return '<button type="button"' + (cls ? ' class="' + cls + '"' : '') +
    (disabled ? " disabled" : "") + ' onclick="' + expr + '">' + epgEsc(label) + "</button> ";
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
  return '<div class="panel epg-empty-state"><p class="note"><b>EPG / 台标功能未启用</b> — ' + epgEsc(msg || "运行时开关已关闭") +
    "。请到 设置 → EPG / 台标 打开「自动抓取总开关」（即时生效，无需重启）。</p></div>";
}
function epgLoadingHtml() {
  return '<div class="epg-skeleton" role="status" aria-label="正在载入节目单状态">' +
    '<div class="epg-skeleton-head"><i></i><i></i></div>' +
    '<div class="epg-skeleton-grid"><i></i><i></i><i></i></div></div>';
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
    t.setAttribute("role", "status");
    document.body.appendChild(t);
  }
  t.textContent = msg || "";
  t.dataset.tone = ok === false ? "error" : "ok";
  t.classList.add("is-visible");
  if (epgToastTimer) clearTimeout(epgToastTimer);
  epgToastTimer = setTimeout(function () { t.classList.remove("is-visible"); }, 3200);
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
function epgLogoBadge(r) {
  if (!r.has_url) return '<span class="badge b-gray">无 URL</span>';
  var map = { ok: ["b-green", "可用"], missing: ["b-red", "缺失"], retry: ["b-amber", "重试中"], pending: ["b-gray", "待处理"] };
  var it = map[r.status] || ["b-gray", r.status || "未知"];
  return '<span class="badge ' + it[0] + '">' + epgEsc(it[1]) + "</span>";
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
    box.innerHTML = '<div class="epg-logo-empty"><span>没有符合条件的台标</span><small>换一个状态筛选，或选择「全部状态」查看完整登记表。</small></div>';
    if (epgLogoPagerSync) epgLogoPagerSync(0, 1);
    return;
  }
  var hh = ['<table class="tbl epg-logo-table"><thead><tr><th>#</th><th>频道</th><th>台标文件（KEY）</th><th>状态</th><th>大小</th><th>错误</th><th>操作</th></tr></thead><tbody>'];
  shown.forEach(function (r) {
    var ready = !!(r.has_url && r.status === "ok");
    var err = r.err
      ? '<span class="epg-logo-error" title="' + epgEsc(r.err) + '">' + epgEsc(r.err) + "</span>"
      : "";
    hh.push('<tr class="' + (ready ? "is-ready" : "") + '"><td>' + r.number + "</td><td>" + epgEsc(r.name) +
      '</td><td><code class="epg-logo-key">' + epgEsc(r.std_key || "-") + "</code></td><td>" + epgLogoBadge(r) +
      "</td><td>" + epgEsc(epgCapSize(r.bytes)) + "</td><td>" + err + '</td><td><div class="epg-logo-row-action">' +
      epgAct(r.has_url ? "编辑" : "补全台标", "epgEditChannelLogo(" + r.number + ")", "epg-btn " + (ready ? "is-ghost" : "is-accent")) +
      "</div></td></tr>");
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
      ? '<button type="button" onclick="epgLogoNav(-1)">← 上一页</button>'
      : '<button type="button" disabled>← 上一页</button>';
    var next = epgLogoPage < pages
      ? '<button type="button" onclick="epgLogoNav(1)">下一页 →</button>'
      : '<button type="button" disabled>下一页 →</button>';
    var pageTxt = epgLogoLimit >= 1e9
      ? "全部 " + total + " 条"
      : "第 " + epgLogoPage + " / " + pages + " 页";
    pager.innerHTML = '<div class="epg-logo-pager-nav">' + prev + '<span class="epg-logo-page">' + pageTxt + "</span>" + next +
      '</div><span class="epg-logo-pager-total">当前筛选共 ' + total + " 条</span>";
  };
  epgLogosRender();
}

// ---- top stats + redesigned overview (operator first, third-party fill) ----
function epgStatsLoad() {
  // Logos tab stats only; the EPG tab now uses /api/epg/overview below.
  var logoBox = document.getElementById("epgLogoStats");
  if (!logoBox) return;
  logoBox.innerHTML = '<p class="note epg-logo-loading">正在读取台标资产…</p>';
  epgGet("/api/epg/summary").then(function (j) {
    if (!j || j.success !== true) {
      logoBox.innerHTML = '<p class="note epg-logo-loading">台标概览暂时不可用，下方登记表仍可查看。</p>';
      return;
    }
    var d = j.data || {}, lg = d.logos || {};
    function num(v) { v = Number(v); return isFinite(v) && v > 0 ? v : 0; }
    var ok = num(lg.ok), pending = num(lg.pending), noUrl = num(lg.no_url), urlTotal = num(lg.url_total);
    var total = num((d.channels || {}).total) || (ok + pending + noUrl);
    function share(v) { return total > 0 ? Math.min(100, Math.max(0, v / total * 100)) : 0; }
    function pct(v) { return (Math.round(v * 10) / 10).toFixed(1).replace(/\.0$/, ""); }
    var readyPct = share(ok), readyText = pct(readyPct) + "%", urlText = pct(share(urlTotal)) + "%";
    var gap = Math.max(0, total - ok);
    function metric(cls, label, value, meta) {
      return '<div class="epg-logo-metric ' + cls + '"><div class="epg-logo-metric-head"><i></i><span>' + label +
        '</span></div><div class="epg-logo-metric-value"><strong>' + value + '</strong><small>个</small></div>' +
        '<div class="epg-logo-metric-meta">' + meta + "</div></div>";
    }
    logoBox.innerHTML = '<div class="epg-logo-overview">' +
      '<div class="epg-logo-lead"><div class="epg-logo-lead-head"><div><span class="epg-kicker">台标资产态势</span>' +
      '<h2>台标状态</h2><p>先看可用率与待补缺口，再补抓缺失台标或完善台标地址。</p></div>' +
      '<span class="epg-live-tag">本地缓存 · 按需复用</span></div>' +
      '<div class="epg-logo-progress"><div class="epg-logo-progress-copy"><span>台标可用率</span>' +
      '<div><strong>' + readyText + '</strong><small>' + ok + " / " + total + " 个频道</small></div></div>" +
      '<div class="epg-bar"><i style="width:' + readyPct + '%"></i></div>' +
      '<div class="epg-logo-progress-foot"><span><b>' + urlTotal + "</b> 个已配置台标 URL</span>" +
      '<span>还差 <b>' + gap + "</b> 个频道</span></div></div></div>" +
      '<div class="epg-logo-metrics">' +
      metric("is-ready", "可用台标", ok, "本地文件已就绪") +
      metric("is-configured", "已配置 URL", urlTotal, "频道覆盖率 " + urlText) +
      metric("is-pending", "待处理", pending, "已配置，等待下载或重试") +
      metric("is-missing", "无 URL", noUrl, "尚未填写台标地址") +
      "</div></div>";
  }).catch(function () {
    logoBox.innerHTML = '<p class="note epg-logo-loading">台标概览暂时不可用，下方登记表仍可查看。</p>';
  });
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
    function n(v) { v = Number(v); return isFinite(v) && v > 0 ? v : 0; }
    var covered = n(su.covered_today), missing = su.missing_today == null
      ? Math.max(0, total - covered) : n(su.missing_today);
    var op = n(su.operator_today), fill = n(su.thirdparty_fill_today);
    var current = n(su.current_program), tomorrow = n(su.covered_tomorrow);
    function pctOf(v) { return total > 0 ? Math.min(100, Math.max(0, v / total * 100)) : 0; }
    function pctTxt(v) { return (Math.round(v * 10) / 10).toFixed(1).replace(/\.0$/, ""); }
    var pct = pctOf(covered), currentPct = pctOf(current), tomorrowPct = pctOf(tomorrow);
    var srcTotal = op + fill;
    // Compact, decision-oriented overview: one dominant coverage reading,
    // then source mix / live availability / tomorrow / the remaining gap.
    stats.innerHTML = '<div class="epg-insights">' +
      '<article class="epg-coverage">' +
        '<div class="epg-coverage-top"><div><span class="epg-kicker">今日覆盖</span>' +
          '<div class="epg-bigline"><strong>' + covered + '</strong><span>/ ' + total + ' 个频道</span></div></div>' +
          '<div class="epg-ring" style="--epg-progress:' + pct.toFixed(1) + '%" role="img" aria-label="今日覆盖率 ' + pctTxt(pct) + '%">' +
            '<div><strong>' + pctTxt(pct) + '%</strong><small>今日覆盖</small></div></div>' +
        '</div>' +
        '<div class="epg-bar" aria-hidden="true"><i style="width:' + pct.toFixed(1) + '%"></i></div>' +
        '<div class="epg-coverage-foot"><span><i class="epg-dot is-ok"></i>已覆盖 <b>' + covered + '</b> 个频道</span>' +
          '<span class="epg-gap' + (missing ? ' is-warn' : '') + '">待补全 <b>' + missing + '</b></span></div>' +
        '<div class="epg-window"><span>数据窗口</span><b>' +
          (days.length ? epgEsc(days[0].date + " → " + days[days.length - 1].date) : "暂无节目") +
          '</b>' + (days.length ? '<span>' + days.length + ' 天</span>' : '') + '</div>' +
      '</article>' +
      '<div class="epg-kpis">' +
        '<article class="epg-kpi is-sources"><span class="epg-kpi-label">来源构成</span>' +
          '<div class="epg-kpi-value"><strong class="is-op">' + op + '</strong><span>+</span><strong class="is-fill">' + fill + '</strong></div>' +
          '<div class="epg-kpi-meta"><span><i class="epg-dot is-op"></i>运营商 ' + op + '</span><span><i class="epg-dot is-fill"></i>第三方补缺 ' + fill + '</span></div>' +
          '<div class="epg-minibar" aria-hidden="true"><i class="is-op" style="width:' + (srcTotal ? op / srcTotal * 100 : 0).toFixed(1) + '%"></i>' +
            '<i class="is-fill" style="width:' + (srcTotal ? fill / srcTotal * 100 : 0).toFixed(1) + '%"></i></div>' +
        '</article>' +
        '<article class="epg-kpi is-current"><span class="epg-kpi-label">正在播出</span>' +
          '<div class="epg-kpi-value"><strong>' + current + '</strong><span>/ ' + total + ' 个频道</span></div>' +
          '<div class="epg-kpi-meta"><span>当前时刻覆盖率</span><b>' + pctTxt(currentPct) + '%</b></div>' +
          '<div class="epg-minibar" aria-hidden="true"><i class="is-current" style="width:' + currentPct.toFixed(1) + '%"></i></div>' +
        '</article>' +
        '<article class="epg-kpi is-tomorrow"><span class="epg-kpi-label">明日覆盖</span>' +
          '<div class="epg-kpi-value"><strong>' + tomorrow + '</strong><span>/ ' + total + ' 个频道</span></div>' +
          '<div class="epg-kpi-meta"><span>' + epgEsc(d.tomorrow || "明日暂无数据") + '</span><b>' + pctTxt(tomorrowPct) + '%</b></div>' +
          '<div class="epg-minibar" aria-hidden="true"><i class="is-tomorrow" style="width:' + tomorrowPct.toFixed(1) + '%"></i></div>' +
        '</article>' +
        '<article class="epg-kpi is-gap' + (missing ? ' has-gap' : '') + '"><span class="epg-kpi-label">待补全频道</span>' +
          '<div class="epg-kpi-value"><strong>' + missing + '</strong><span>/ ' + total + ' 个频道</span></div>' +
          '<div class="epg-kpi-meta"><span>今日尚未覆盖</span><b>' + pctTxt(pctOf(missing)) + '%</b></div>' +
          '<div class="epg-kpi-foot">运营商优先 · 第三方只补空缺</div>' +
        '</article>' +
      '</div>' +
    '</div>';

    // Chain strip: source capture -> operator EPG -> third-party fill.
    var flow = document.getElementById("epgFlow");
    if (flow) {
      var sync = d.sync || [];
      var hh = ['<div class="epg-flow-head"><span class="epg-kicker">数据链路</span>' +
        '<span class="epg-flow-rule">运营商优先 · 第三方只补空缺</span></div>' +
        '<ol class="epg-pipeline" aria-label="EPG 数据抓取顺序">' +
        '<li class="is-source"><span class="epg-step-no">1</span><div><b>官方源抓取</b><small>同步官方接口与账号数据</small></div></li>' +
        '<li class="is-operator"><span class="epg-step-no">2</span><div><b>运营商 EPG</b><small>第一优先，先写入既有节目</small></div></li>' +
        '<li class="is-fill"><span class="epg-step-no">3</span><div><b>第三方补缺</b><small>仅填补运营商缺少的频道与时段</small></div></li>' +
        '</ol>'];
      if (!sync.length) {
        hh.push('<p class="note" style="margin-top:8px">尚未配置官方 IPTV 接口；第三方源仍可独立抓取。</p>');
      } else {
        hh.push('<div class="epg-sync-title"><b>官方接口联动</b><span>' + sync.length + ' 个接口</span></div>' +
          '<div class="epg-table-scroll"><table class="tbl epg-sync-table"><thead><tr><th>官方接口</th><th>上次抓取</th><th>运营商 EPG</th><th>联动</th></tr></thead><tbody>');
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
        hh.push("</tbody></table></div>");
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
  body.innerHTML = epgLoadingHtml();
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
      epgIndexLoad();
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
  var state = job.state || "idle";
  var running = state === "running";
  var tone = running ? "running" : ((state === "error" || state === "failed") ? "error" : (job.cancelled ? "cancelled" : "idle"));
  var label = running ? "正在抓取" : (state === "error" || state === "failed" ? "抓取异常" : (job.cancelled ? "已取消" : "空闲待命"));
  var detail = running
    ? "正在处理 " + (job.running_provider_id != null ? "数据源 #" + job.running_provider_id : "全部数据源")
    : (job.daily_last_ms ? "最近定时 " + new Date(job.daily_last_ms).toLocaleTimeString() : "可立即手动抓取，或等待定时任务");
  return '<div class="epg-jobbar">' +
    '<div class="epg-jobstate is-' + tone + '" role="status"><i aria-hidden="true"></i><div><b>' + epgEsc(label) + '</b><small>' + epgEsc(detail) + '</small></div></div>' +
    '<div class="epg-job-actions">' +
      epgAct("立即抓取全部", "epgFetchAll()", "primary epg-btn-run", running) +
      (running ? epgAct("取消抓取", "epgCancel()", "danger") : "") +
    '</div></div>';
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
  h.push('<div class="panel epg-overview-panel" id="epgPanelTop">' +
    '<div class="epg-overview-head"><div><span class="epg-kicker">节目单运行态势</span><h2>EPG 状态</h2>' +
      '<p>先看今日覆盖与来源构成，再执行抓取或补全缺口。</p></div>' +
      '<span class="epg-live-tag">运营商优先 · 第三方补缺</span></div>' +
    '<div id="epgStats">' + epgLoadingHtml() + '</div>' +
    '<div id="epgFlow"><p class="note">正在读取数据链路…</p></div>' +
    '<div id="epgJobActions">' + epgJobActionsHtml(st.job || {}) + "</div></div>");

  // ---- 数据源（唯一需要日常操作的表）----
  var provs = st.providers || [];
  epgProviders = provs;
  h.push('<div class="panel epg-sources-panel" id="epgPanelProviders">' +
    '<div class="epg-section-head"><div><span class="epg-kicker">按优先级调度</span><h2>数据源</h2>' +
      '<p>数字越小越先抓取；运营商 EPG 始终优先，第三方只在空缺处补齐。</p></div>' +
      '<span class="epg-count-pill">' + provs.length + ' 个来源</span></div>' +
    '<div class="epg-source-body">');
  if (!provs.length) {
    h.push('<p class="note">暂无数据源 —— 抓一次官方 IPTV 源会自动创建运营商 EPG；也可以在下方添加第三方 XMLTV 源。</p>');
  } else {
    h.push('<div class="epg-table-scroll"><table class="tbl epg-provider-table"><thead><tr><th>名称</th><th>地址 / 联动</th><th>优先级</th><th>定时 · 随源联动</th><th>状态</th><th>操作</th></tr></thead><tbody>');
    provs.slice().sort(function (a, b) { return (a.priority - b.priority) || (a.id - b.id); }).forEach(function (p) {
      var isOp = p.kind === "operator";
      var cd = p.cooldown_until_ms || 0;
      var cdb = (cd > Date.now())
        ? ' <span class="badge b-amber" title="失败冷却至 ' + new Date(cd).toLocaleTimeString() + '，自动轮会跳过">冷却中</span>'
        : "";
      var kindTxt = isOp ? '<span class="badge b-blue">运营商</span>'
        : '<span class="badge b-gray">第三方 ' + epgEsc(p.kind) + "</span>";
      var cov = p.programs
        ? ('<div class="note">' + (p.channels || 0) + ' 频道 · ' + (p.programs || 0) + ' 节目</div>')
        : '<div class="note">尚无节目</div>';
      var addr = isOp
        ? ('<span class="epg-provider-link">随官方接口联动</span>' + (p.interface_name ? ' · ' + epgEsc(p.interface_name) : ''))
        : '<span class="epg-provider-url">' + epgEsc(p.url) + "</span>";
      var iv = Number(p.interval_min || 0);
      var sched = iv > 0 ? ('每 ' + iv + ' 分钟') : '仅全局定时';
      var syncTxt = isOp ? '链首' : (p.sync_after_source ? '随源联动：是' : '随源联动：否');
      var stateTxt = (p.enabled ? '<span class="badge b-green">启用</span>' : '<span class="badge b-gray">停用</span>') + cdb +
        '<div class="note">上次 ' + epgEsc(epgFmtMs(p.last_fetch_at_ms)) + '</div>';
      var acts = epgAct("编辑", "epgEditProvider(" + p.id + ")", "epg-btn is-ghost");
      acts += epgAct(p.enabled ? "停用" : "启用", "epgToggle(" + p.id + "," + (p.enabled ? "false" : "true") + ")", "epg-btn is-ghost");
      acts += epgAct("抓取", "epgFetchOne(" + p.id + ")", "epg-btn is-accent");
      if (!isOp) acts += epgAct("删除", "epgDel(" + p.id + ")", "epg-btn is-danger");
      h.push('<tr><td><div class="epg-provider-name"><b>' + epgEsc(p.name) + '</b>' + kindTxt + '</div>' + cov + "</td><td>" + addr +
        '</td><td><span class="epg-rank' + (isOp ? ' is-primary' : '') + '">' + p.priority + '</span>' + (isOp ? '<div class="epg-rank-note">优先执行</div>' : '') +
        "</td><td>" + sched + '<div class="note">' + syncTxt + "</div></td><td>" + stateTxt +
        '</td><td><div class="epg-row-actions">' + acts + "</div></td></tr>");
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
        epgAct("保存", "epgSaveProvider(" + p.id + ")", "primary") +
        epgAct("取消", "epgEditProvider(" + p.id + ")", "epg-btn is-ghost") +
        "</div></td></tr>");
    });
    h.push("</tbody></table></div>");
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
    epgAct("添加", "epgAddProvider()", "primary") + "</div>" +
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
  h.push('<section class="panel epg-logo-registry" aria-label="台标登记簿"><div class="epg-section-head"><div>' +
    '<span class="epg-kicker">本地资产登记</span><h2>台标登记簿</h2>' +
    '<p>检查台标文件与下载状态，补抓缺失项，或前往频道编辑补全台标地址。</p></div>' +
    '<span class="epg-count-pill">共 ' + rows.length + ' 项</span></div><div class="epg-logo-registry-body">');
  if (lg.enabled === false) {
    h.push('<div class="epg-logo-notice"><b>台标总开关已关闭</b><span>不再下载或迁移台标，「补抓」暂不可用；下方仍可查看历史结果。' +
      "可在 设置 → EPG / 台标 中重新开启。</span></div>");
  }
  h.push('<div class="epg-logo-help"><span>补全指引</span><p>台标缺失或下载失败时，点击「补全台标」或「编辑」会打开对应频道的编辑面板，并定位到台标输入框；在频道管理列表中也可以随时补全。</p></div>');
  h.push('<div class="epg-logo-controls"><div class="epg-logo-control-group">' +
    '<label class="epg-logo-field"><span>状态</span>' +
    '<select id="epgLogoFilterSel" onchange="epgLogoFilterSet(this.value)">' +
    [['all', '全部状态'], ['ok', '可用'], ['missing', '缺失'], ['retry', '重试中'], ['pending', '待处理'], ['no_url', '无 URL']].map(function (s) {
      return '<option value="' + s[0] + '"' + (epgLogoFilter === s[0] ? " selected" : "") + ">" + s[1] + "</option>";
    }).join("") +
    "</select></label>" +
    '<label class="epg-logo-field"><span>每页显示</span>' +
    '<select id="epgLogoLimitSel" onchange="epgLogoLimitSet(this.value)">' +
    '<option value="10"' + (epgLogoLimit === 10 ? " selected" : "") + '>10</option>' +
    '<option value="50"' + (epgLogoLimit === 50 ? " selected" : "") + '>50</option>' +
    '<option value="100"' + (epgLogoLimit === 100 ? " selected" : "") + '>100</option>' +
    '<option value="all"' + (epgLogoLimit >= 1e9 ? " selected" : "") + '>全部</option>' +
    "</select></label></div>" +
    '<div class="epg-logo-refetch">' +
    (lg.enabled === false ? "" : (epgAct("补抓缺失", "epgRefetch(false)", "epg-btn is-accent") + epgAct("全部重抓", "epgRefetch(true)", "epg-btn is-ghost"))) +
    '<button type="button" class="epg-btn is-ghost" id="epgIndexUpdateBtn" onclick="epgIndexUpdate()" title="从上游重新拉取台标索引并落盘">更新台标索引</button>' +
    "</div></div>");
  h.push('<div class="epg-logo-table-wrap"><div id="epgLogoBox"></div></div>');
  h.push('<div id="epgLogoPager" class="epg-logo-pager"></div>');
  h.push('<div class="epg-logo-registry-foot"><span class="epg-logo-location">本地目录 <code>' + epgEsc(lg.dir || "-") +
    '</code> · 模式 <b>' + epgEsc(lg.mode || "local") + '</b></span><span class="epg-logo-location" id="epgIndexInfo">台标索引读取中…</span><span class="epg-logo-switch' + (lg.enabled === false ? " is-off" : "") + '"><i></i>' +
    (lg.enabled === false ? "台标总开关已关闭" : "台标总开关已开启") + "</span></div>");
  h.push("</div></section>");
  var logoHtml = h.splice(logoStart).join("");
  // ---- 折叠明细：覆盖 / 抓取记录 / 调试 / 容量 ----
  h.push('<div class="epg-tools"><div class="epg-tools-head"><span class="epg-kicker">维护与诊断</span>' +
    '<span>按需展开，不影响上方日常操作</span></div>');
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
  h.push('</div>');
  // The logo registry gets its own tab; its stats card is filled by epgStatsLoad.
  var logoStats = '<div class="panel epg-logo-summary-panel"><div id="epgLogoStats"><p class="note epg-logo-loading">正在读取台标资产…</p></div></div>';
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
// ---- logo index status / update (built-in baseline + persisted runtime dir) ----
var epgIndexBusy = false;
function epgIndexHtml(d) {
  var src = { embedded: "内置基线", disk: "本地缓存", upgraded: "已更新" }[d.source] || d.source || "-";
  return '台标索引 <b>' + epgEsc(src) + '</b> · ' + epgEsc(d.entries || 0) + ' 条' +
    (d.built_at ? ' · 构建 <code>' + epgEsc(d.built_at) + '</code>' : '') +
    (d.dir ? ' · <code>' + epgEsc(d.dir) + '</code>' : '');
}
function epgIndexRender(d) {
  var el = document.getElementById("epgIndexInfo");
  if (el) el.innerHTML = epgIndexHtml(d || {});
}
function epgIndexLoad() {
  var el = document.getElementById("epgIndexInfo");
  if (!el) return;
  epgGet("/api/epg/logos/index/status").then(function (j) {
    if (!j || j.success !== true) {
      el.textContent = "台标索引状态不可用" + ((j && j.error) ? "：" + j.error : "");
      return;
    }
    epgIndexRender(j.data || {});
  }).catch(function () { el.textContent = "台标索引状态读取失败"; });
}
function epgIndexUpdate() {
  if (epgIndexBusy) return;
  epgIndexBusy = true;
  var btn = document.getElementById("epgIndexUpdateBtn");
  var el = document.getElementById("epgIndexInfo");
  if (btn) { btn.disabled = true; btn.textContent = "更新中…"; }
  if (el) el.textContent = "正在从上游更新台标索引…";
  fetch("/api/epg/logos/index/update", { method: "POST" })
    .then(function (r) { return r.json(); })
    .then(function (j) {
      if (!j || j.success !== true) throw new Error((j && j.error) || "台标索引更新失败");
      var d = j.data || {};
      epgIndexRender(d);
      epgToast("台标索引已更新：" + (d.entries || 0) + " 条（" + (d.source || "-") + "）", true);
    })
    .catch(function (e) {
      epgToast(e && e.message ? e.message : "台标索引更新失败", false);
      epgIndexLoad();
    })
    .then(function () {
      epgIndexBusy = false;
      if (btn) { btn.disabled = false; btn.textContent = "更新台标索引"; }
    });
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
