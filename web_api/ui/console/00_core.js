// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 00_core.js - Shared state/helpers, connection dot, URL-hash tab router, overview & diag polling (IIFE opens here).

(function () {
  "use strict";
  var $ = function (id) { return document.getElementById(id); };
  var diag = null;
  var timer = null;
  var diagBusy = false; // in-flight guard: never stack a /api/diag poll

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
    // health metadata is never actually maintained at runtime — drop the
    // always-true "Healthy" marker; only real signals (play / data verdicts)
    // are shown.
    if (h === "healthy") return "";
    if (h === "failed") return '<span class="badge b-red">Failed</span>';
    if (h && typeof h.degraded === "number")
      return '<span class="badge b-amber">Degraded ' + (h.degraded * 100).toFixed(1) + "%</span>";
    return "";
  }
  // Play-result badge: reflects the LAST actual play attempt from the console
  // (persisted in DB). Real playback is the only trustworthy signal.
  function fmtClock(ms) {
    if (!ms) return "";
    var d = new Date(ms);
    return ("0" + d.getHours()).slice(-2) + ":" + ("0" + d.getMinutes()).slice(-2);
  }
  function playBadge(st) {
    if (!st) return '<span class="badge b-gray">未播放</span>';
    if (st.ok) return '<span class="badge b-green" title="最近一次播放成功">正常 · ' +
      fmtClock(st.at_ms) + "</span>";
    return '<span class="badge b-red" title="' + esc(st.err || "播放失败") + '">播放失败 ' +
      fmtClock(st.at_ms) + "</span>";
  }
  // Server-persisted no-data/stalled verdict (single authority). Shows while
  // the group is live too, so a red 无数据 appears as soon as the watchdog
  // records it (≈6 s) rather than relying on a client-side guess.
  function dataHistBadge(st) {
    if (!st) return "";
    if (st.state !== "nodata" && st.state !== "stalled") return "";
    var red = st.state === "nodata";
    var lbl = red ? "无数据" : "停滞";
    var t = st.at_ms ? fmtClock(st.at_ms) : "";
    return ' <span class="badge ' + (red ? "b-red" : "b-amber") + '" title="' + lbl +
      " " + t + '（服务端判定，已落盘）">' + lbl + " " + t + "</span>";
  }

  function setConn(ok) {
    var dot = $("connDot");
    dot.classList.toggle("ok", !!ok);
    $("connTxt").textContent = ok ? "已连接" : "引擎不可达";
  }

  // ---------- tabs (URL-hash state: refresh / deep-link / back restore the tab) ----------
  var TAB_NAMES = ["overview", "channels", "epg", "interfaces", "settings"];
  // Legacy deep links: the standalone M3U 导入 tab was folded into 频道管理.
  var TAB_ALIAS = { "import": "channels" };
  var booted = false;

  function readActiveTab() {
    var h = (location.hash || "").replace(/^#\/?/, "");
    if (TAB_ALIAS[h]) h = TAB_ALIAS[h];
    return TAB_NAMES.indexOf(h) >= 0 ? h : "";
  }
  function isPaneActive(name) {
    var p = $("pane-" + name);
    return !!p && p.classList.contains("active");
  }
  function activateTab(name) {
    if (TAB_NAMES.indexOf(name) < 0) name = "overview";
    var tabs = document.querySelectorAll(".tab");
    tabs.forEach(function (x) { x.classList.toggle("active", x.dataset.tab === name); });
    var panes = document.querySelectorAll(".pane");
    panes.forEach(function (p) { p.classList.toggle("active", p.id === "pane-" + name); });
    // Lazy-load the pane just shown; every pane refreshes only while visible.
    if (name === "channels") renderChannels();
    if (name === "settings") loadSettingsUI();
    if (name === "epg") renderEpgUI();
    if (name === "interfaces") renderInterfacesUI();
    if (name === "overview" && booted) loadDiag();
  }
  var tabs = document.querySelectorAll(".tab");
  tabs.forEach(function (t) {
    t.addEventListener("click", function () {
      var name = t.dataset.tab;
      activateTab(name);
      // Keep the fragment in the URL (no history spam) so a browser refresh or
      // a copied link reopens the same tab instead of always landing on 总览.
      try { history.replaceState(null, "", "#" + name); }
      catch (e) { location.hash = name; }
    });
  });

  // ---------- in-pane sub-tabs ----------
  // #pane-settings (network/snapshot/EPG/runtime/watchdog/breaker/config),
  // #pane-epg (programme guide vs logo registry) and #pane-interfaces (EPG
  // feed / logos / playlists) each split one endless scroll by theme. Every bar
  // remembers its own choice; a bar without data-subtab-key keeps the legacy
  // settings key so previously stored preferences still restore.
  var SUBTAB_LS_KEY = "omniiptv.console.settingsSubtab";
  function subtabKey(bar) {
    return bar.getAttribute("data-subtab-key") || SUBTAB_LS_KEY;
  }
  function subtabPane(bar) {
    return bar.closest(".pane") || bar.parentNode;
  }
  // Name of the sub-tab currently selected in `bar` (or "" when none yet).
  window.omniSubtabName = function (bar) {
    if (!bar) return "";
    var b = bar.querySelector(".subtab.active");
    return b ? (b.dataset.subtab || "") : "";
  };
  function activateSubtab(bar, name, remember) {
    var pane = subtabPane(bar);
    var found = false;
    bar.querySelectorAll(".subtab").forEach(function (b) {
      var on = b.dataset.subtab === name;
      if (on) found = true;
      b.classList.toggle("active", on);
      b.setAttribute("aria-selected", on ? "true" : "false");
    });
    if (!found) return;
    pane.querySelectorAll(".subpane").forEach(function (p) {
      p.classList.toggle("active", p.dataset.subpane === name);
    });
    if (remember) { try { localStorage.setItem(subtabKey(bar), name); } catch (e) {} }
    // Per-sub-tab lazy hooks (top-level shards 09+, e.g. the IPTV interface
    // form) so a sub-tab can load its own data only when it becomes visible.
    var hooks = window.omniiptvSubtabHooks;
    if (hooks && typeof hooks[name] === "function") {
      try { hooks[name](); } catch (e) { /* hook failures must not break tabs */ }
    }
  }
  document.querySelectorAll(".subtabs").forEach(function (bar) {
    var saved = "";
    try { saved = localStorage.getItem(subtabKey(bar)) || ""; } catch (e) {}
    bar.querySelectorAll(".subtab").forEach(function (b) {
      b.addEventListener("click", function () { activateSubtab(bar, b.dataset.subtab, true); });
    });
    var first = bar.querySelector(".subtab");
    activateSubtab(bar, saved || (first ? first.dataset.subtab : ""), false);
  });
  // Shards load after this file and register their sub-tab loaders on
  // window.omniiptvSubtabHooks. A pane restored from localStorage is already
  // active by then, so it would stay empty until the user re-clicks the tab;
  // each shard calls this once after registering to let that pane load.
  window.omniSubtabHooksReady = function () {
    var hooks = window.omniiptvSubtabHooks;
    if (!hooks) return;
    document.querySelectorAll(".subtabs").forEach(function (bar) {
      var b = bar.querySelector(".subtab.active");
      if (!b) return;
      var fn = hooks[b.dataset.subtab];
      if (typeof fn === "function") {
        try { fn(); } catch (e) { /* a failing loader must not break boot */ }
      }
    });
  };

  window.addEventListener("hashchange", function () {
    activateTab(readActiveTab() || "overview");
  });

  // ---------- diag load & overview ----------
  function renderOverview(d) {
    if (!isPaneActive("overview")) return; // only (re)draw while this pane is visible
    var srv = d.server || {}, st = d.streaming || {}, db = d.db || {},
        ws = d.ws_console || {}, pol = d.policy || {}, ctr = st.counters || {};
    $("oUptime").textContent = fmtDur(srv.uptime_seconds || 0);
    var ver = "v" + (srv.version || "-");
    $("oVer").textContent = ver + " · " + (srv.public_addr || "");
    var ftVer = $("ftVer");
    if (ftVer) ftVer.textContent = ver;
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
    var nd = $("oNoData");
    if (nd) {
      // Count sources currently being watched whose server verdict is bad.
      var bad = 0;
      chans.forEach(function (c) {
        (c.sources || []).forEach(function (s) {
          var st = s.data_status;
          if (!st || (st.state !== "nodata" && st.state !== "stalled")) return;
          var a = srcAddr(s.url);
          if (a && liveNow[a]) bad++;
        });
      });
      nd.textContent = bad;
      nd.parentNode.classList.toggle("warn", bad > 0);
    }
  }

  function loadDiag(cb) {
    if (diagBusy) return; // coalesce: skip a refresh whose request is still in flight
    diagBusy = true;
    fetch("/api/diag", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        diag = j.data || {};
        setConn(true);
        refreshLive();
        renderOverview(diag);
        if (typeof cb === "function") cb(diag);
      })
      .catch(function () { setConn(false); })
      .finally(function () { diagBusy = false; });
  }

