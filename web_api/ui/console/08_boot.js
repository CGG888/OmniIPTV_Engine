// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 08_boot.js - Boot sequence: activate initial tab, start refresh loop, first diag load (IIFE closes here).

  // ---------- refresh loop ----------
  activateTab(readActiveTab() || "overview"); // restore the URL-hash tab before first load
  booted = true;
  initRefreshSelect();
  wsConnect(); // WS live push with poll fallback (see 06_refresh.js)
  loadDiag();
})();
