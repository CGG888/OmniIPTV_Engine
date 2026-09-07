// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 06_refresh.js - Refresh controls: manual refresh button, interval picker, localStorage memory.

  // ---------- refresh loop ----------
  $("refreshBtn").addEventListener("click", function () { loadDiag(function () { renderChannels(); }); });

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
      loadDiag(function () { renderChannels(); }); // keep live badges fresh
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
    } else {
      applyRefreshInterval(refreshSec);
      loadDiag(function () { renderChannels(); });
    }
  });

