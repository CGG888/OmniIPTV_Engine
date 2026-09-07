// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 05_import.js - M3U import view: paste content or fetch by URL, result reporting.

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

