// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 06_refresh.js - Refresh controls: manual refresh button, interval picker, localStorage memory.

  // ---------- refresh loop ----------
  $("refreshBtn").addEventListener("click", function () {
    ovMeta.nextAt = 0; // force the slower overview metadata to refresh with diag
    loadDiag(function () { renderChannels(); });
  });
  // Overview shortcuts reuse the existing tab / subtab activation paths.
  var ovRoot = document.getElementById("pane-overview");
  if (ovRoot) {
    ovRoot.addEventListener("click", function (ev) {
      var btn = ev.target && ev.target.closest ? ev.target.closest("[data-ov-tab]") : null;
      if (!btn) return;
      var tab = btn.getAttribute("data-ov-tab");
      var mainTab = document.querySelector('.tab[data-tab="' + tab + '"]');
      if (!mainTab) return;
      mainTab.click();
      var sub = btn.getAttribute("data-ov-sub");
      if (sub) {
        var subTab = document.querySelector('#pane-settings .subtab[data-subtab="' + sub + '"]');
        if (subTab) {
          // Nested sub-tabs (e.g. 运营商鉴权 under 网络, 运行开关 under 服务器):
          // activate the owning top-level tab first so the target is visible.
          var scope = subTab.closest ? subTab.closest("[data-subtab-scope]") : null;
          if (scope) {
            var owner = scope.getAttribute("data-subtab-scope");
            var ownerBtn = document.querySelector('#pane-settings > .subtabs .subtab[data-subtab="' + owner + '"]');
            if (ownerBtn) ownerBtn.click();
          }
          subTab.click();
        }
      }
      window.scrollTo({ top: 0, behavior: "auto" });
    });
  }

  // ---- WS live push (Diag frames) with HTTP-poll fallback ----
  // While a Diag frame is flowing the periodic REST poll is skipped and the
  // shared `diag` global is fed from push frames (rendering overview/channels
  // exactly like loadDiag would). Any socket failure/staleness flips back to
  // the existing poll, which stays wired as the safety net.
  var live = false;
  var ws = null;
  var wsRetry = null;
  var lastFrameMs = 0;
  var lastChRenderMs = 0;
  var WS_STALE_MS = 15000;

  function wsSend(obj) {
    if (ws && ws.readyState === 1) ws.send(JSON.stringify(obj));
  }
  function wsPing() {
    if (ws && ws.readyState === 1) ws.send("ping");
  }
  function wsSubState() {
    wsSend({ type: "sub", diag: true, paused: document.hidden });
  }
  function wsConnect() {
    if (ws && (ws.readyState === 0 || ws.readyState === 1)) return;
    var proto = (location.protocol === "https:") ? "wss://" : "ws://";
    var sock;
    try {
      sock = new WebSocket(proto + location.host + "/ws");
    } catch (e) {
      scheduleWsReconnect();
      return;
    }
    ws = sock;
    sock.onopen = function () { wsSubState(); };
    sock.onmessage = function (ev) {
      lastFrameMs = Date.now();
      var m = null;
      try { m = JSON.parse(ev.data); } catch (e) { return; }
      if (!m || m.type !== "Diag" || !m.data) return;
      live = true;
      diag = m.data;
      setConn(true);
      refreshLive();
      renderOverview(diag);
      // Throttle the (heavier) channel-table rebuild while its pane is open —
      // 1.5s keeps live badges fresh without redrawing a long list every second.
      if (isPaneActive("channels") && (Date.now() - lastChRenderMs) >= 1500) {
        lastChRenderMs = Date.now();
        renderChannels();
      }
    };
    sock.onclose = function () {
      live = false;
      ws = null;
      // Fall back to polling right away, then keep reconnecting.
      loadDiag(function () { renderChannels(); });
      scheduleWsReconnect();
    };
    sock.onerror = function () { try { sock.close(); } catch (e) {} };
  }
  function scheduleWsReconnect() {
    if (wsRetry || document.hidden) return;
    wsRetry = setTimeout(function () {
      wsRetry = null;
      wsConnect();
    }, 3000);
  }
  function wsEnsureLive() {
    if (live && lastFrameMs && (Date.now() - lastFrameMs) > WS_STALE_MS) {
      live = false;
      if (ws) { try { ws.close(); } catch (e) {} }
    }
    if (!live) wsConnect();
  }

  // Refresh interval picker (1/2/3/5/10 s — 0.5 s removed so polling cannot
  // drown the engine/log file), remembered in localStorage. The refresh loop
  // pauses while the tab is hidden and resumes with one immediate refresh.
  var REFRESH_KEY = "omniiptv_console_refresh_sec";
  var REFRESH_ALLOWED = { "1": 1, "2": 1, "3": 1, "5": 1, "10": 1 };
  var refreshSec = 3;
  function applyRefreshInterval(sec) {
    refreshSec = sec;
    if (timer) clearInterval(timer);
    timer = setInterval(function () {
      wsEnsureLive(); // keep the push alive; reconnect when stale/closed
      if (live) wsPing(); // keep the server's idle timer fresh
      if (!live) {
        loadDiag(function () { renderChannels(); }); // keep live badges fresh
      }
    }, Math.round(parseFloat(sec) * 1000));
  }
  function initRefreshSelect() {
    var saved = localStorage.getItem(REFRESH_KEY);
    if (saved === "0.5") saved = "1"; // 0.5 s is no longer offered; keep memory sane
    var val = (saved && REFRESH_ALLOWED[saved]) ? saved : "3";
    $("refreshSel").value = val;
    $("refreshSel").addEventListener("change", function () {
      localStorage.setItem(REFRESH_KEY, this.value);
      applyRefreshInterval(this.value);
    });
    applyRefreshInterval(val);
  }
  document.addEventListener("visibilitychange", function () {
    if (document.hidden) {
      if (timer) { clearInterval(timer); timer = null; }
      wsSubState(); // server stops pushing to a hidden tab
    } else {
      applyRefreshInterval(refreshSec);
      wsSubState(); // resume push on return
      loadDiag(function () { renderChannels(); });
    }
  });
