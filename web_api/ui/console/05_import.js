// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 05_import.js - M3U import modal (opened from 频道管理): URL / local file / paste.

  // ---------- M3U import modal ----------
  var IMPORT_MAX_FILE = 8 * 1024 * 1024; // client-side cap for local .m3u files
  var IMPORT_HINT_BASE =
    "文件按 UTF-8 读取，单次 ≤ 8 MB；如文件不是 UTF-8 编码，导入结果可能乱码（请转存为 UTF-8 后重试，或改用下方粘贴）。";

  function openImportModal() {
    var m = $("importModal");
    if (!m) return;
    m.style.display = "flex";
    var r = $("impResult");
    if (r) { r.className = "result"; r.textContent = ""; }
    var h = $("impFileHint");
    if (h) { h.className = "note"; h.style.color = ""; h.textContent = IMPORT_HINT_BASE; }
    var f = $("impFile");
    if (f) f.value = "";
  }
  function closeImportModal() {
    var m = $("importModal");
    if (m) m.style.display = "none";
  }

  function showResult(j) {
    var el = $("impResult");
    if (!el) return;
    if (!j || j.success !== true) {
      el.className = "result err";
      el.textContent = "导入失败：" + ((j && j.error) || (j && j.data && j.data.error) || "未知错误");
      return;
    }
    var d = j.data || {};
    var lines = [];
    var added = d.channels_imported != null ? d.channels_imported : (d.imported != null ? d.imported : 0);
    lines.push("导入完成：新增 " + added +
      " · 同名覆盖更新 " + (d.updated != null ? d.updated : 0) +
      " · 清理同名旧副本 " + (d.duplicates_removed != null ? d.duplicates_removed : 0) +
      "，共合并 URL " + (d.total_urls != null ? d.total_urls : d.total) + " 条");
    lines.push("同名频道：导入源自动去重/追加，已有源保留不被删除；编号保留；清单外的频道不动。删除源请在频道内点“删除此源”。");
    lines.push("其中多源频道（同名多 URL 聚合）：" + (d.multi_source_channels != null ? d.multi_source_channels : 0) + " 个");
    // Catch-up (回看) is carried over from the playlist's `catchup-source=`
    // attributes; the exported /iptv.m3u re-emits them for unicast sources.
    if (d.catchup_channels != null) {
      lines.push("其中带回看的频道（catchup-source，仅单播源可播）：" + d.catchup_channels + " 个" +
        (d.extra_attributes
          ? "；另有 " + d.extra_attributes + " 条未识别的 #EXTINF 属性已原样保留（不再静默丢弃）"
          : ""));
    }
    if (d.deduped_sources) {
      lines.push("等价源已合并：" + d.deduped_sources + " 条（同一路的 /rtp/ 与 /udp/、rtp:// 与 udp://、网关代理与直连等写法只保留最优一条）");
    }
    if (d.errors && d.errors.length) {
      lines.push("错误 " + d.errors.length + " 条：" + d.errors.join("；"));
    }
    el.className = "result ok";
    el.innerHTML = lines.map(function (l) { return "<div>" + esc(l) + "</div>"; }).join("");
    loadDiag(function () { renderChannels(); });
  }

  function postImportContent(content, btn) {
    btn = btn || $("impContentBtn");
    setBusy(btn, true);
    fetch("/api/import/m3u", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ content: content }),
    })
      .then(function (r) { return r.json(); })
      .then(showResult)
      .catch(function (e) { var el = $("impResult"); if (el) { el.className = "result err"; el.textContent = "请求失败: " + e.message; } })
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
      .catch(function (e) { var el = $("impResult"); if (el) { el.className = "result err"; el.textContent = "请求失败: " + e.message; } })
      .finally(function () { setBusy(btn, false); });
  }

  // Local .m3u/.m3u8 files are read as UTF-8 in the browser and imported through
  // the same content endpoint (no multipart upload needed). When the decode
  // produced U+FFFD replacement characters the file is probably not UTF-8:
  // warn about garbled results but still try the import.
  function importFromFile() {
    var inp = $("impFile");
    var file = inp && inp.files && inp.files[0];
    if (!file) { alert("请先选择本地 .m3u / .m3u8 文件"); return; }
    if (file.size > IMPORT_MAX_FILE) { alert("文件超过 8 MB，请拆分后再试，或改用 URL / 粘贴导入"); return; }
    var btn = $("impFileBtn");
    setBusy(btn, true);
    var hint = $("impFileHint");
    if (hint) { hint.className = "note"; hint.style.color = ""; hint.textContent = "正在读取 " + file.name + " …"; }
    var reader = new FileReader();
    reader.onload = function () {
      var text = String(reader.result || "");
      if (hint && text.indexOf("\uFFFD") >= 0) {
        hint.style.color = "var(--danger)";
        hint.textContent = "提示：检测到无法按 UTF-8 解码的字符（文件可能不是 UTF-8 编码），导入后中文可能乱码；建议转存为 UTF-8 后重新导入。";
      }
      if (!(text || "").trim()) {
        if (hint) { hint.style.color = "var(--danger)"; hint.textContent = "文件内容为空。"; }
        setBusy(btn, false);
        return;
      }
      postImportContent(text, btn);
    };
    reader.onerror = function () {
      if (hint) { hint.style.color = "var(--danger)"; hint.textContent = "读取文件失败，请重试。"; }
      setBusy(btn, false);
    };
    reader.readAsText(file, "utf-8");
  }

  $("chImportBtn").addEventListener("click", openImportModal);
  var chEmptyImport = $("chEmptyImport");
  if (chEmptyImport) chEmptyImport.addEventListener("click", openImportModal);
  $("impClose").addEventListener("click", closeImportModal);
  $("importModal").addEventListener("click", function (ev) {
    if (ev.target === $("importModal")) closeImportModal();
  });
  $("impUrlBtn").addEventListener("click", importFromUrl);
  $("impFileBtn").addEventListener("click", importFromFile);
  $("impContentBtn").addEventListener("click", function () {
    var c = ($("impContent").value || "").trim();
    if (!c) { alert("请先粘贴 M3U 内容"); return; }
    postImportContent(c, $("impContentBtn"));
  });
