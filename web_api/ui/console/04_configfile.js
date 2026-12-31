// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 04_configfile.js - Settings view: config.toml file manager + backup/restore + effective-config preview modal.

  // ---------- config file management ----------
  function cfMsg(ok, text) {
    var el = $("cfResult");
    el.className = "result " + (ok ? "ok" : "err");
    el.textContent = text;
  }

  function refreshBackupSelect(list) {
    var sel = $("cfBakSel");
    sel.innerHTML = "";
    (list || []).forEach(function (b) {
      var o = document.createElement("option");
      o.value = b.name;
      o.textContent = b.name;
      sel.appendChild(o);
    });
    if (!list || !list.length) {
      var o = document.createElement("option");
      o.value = "";
      o.textContent = "（无备份）";
      sel.appendChild(o);
    }
  }

  function loadConfigFileUI() {
    fetch("/api/config/file", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        $("cfMeta").textContent = (d.exists
          ? "路径：" + d.path + " · " + (d.size || 0) + " B"
          : "路径：" + d.path + " · 文件不存在（可保存新建）");
        $("cfContent").value = d.content || "";
      })
      .catch(function (e) { $("cfMeta").textContent = "读取配置失败：" + e.message; });
    fetch("/api/config/file/backups", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) { refreshBackupSelect(j && j.data && j.data.backups); })
      .catch(function () { refreshBackupSelect([]); });
  }

  function saveConfigFile() {
    var content = $("cfContent").value;
    cfMsg(true, "校验并保存中…");
    fetch("/api/config/file", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ content: content }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        cfMsg(true, "已保存（备份：" + (j.data.backup || "无") + "）。igmp_leave_delay_ms 已即时生效，其余字段重启后生效。");
        loadConfigFileUI();
      })
      .catch(function (e) { cfMsg(false, "保存失败：" + e.message); });
  }

  function downloadConfig() {
    var content = $("cfContent").value || "";
    var blob = new Blob([content], { type: "text/plain;charset=utf-8" });
    var a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = "config.toml";
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    setTimeout(function () { URL.revokeObjectURL(a.href); }, 1000);
  }

  async function restoreBackup() {
    var name = $("cfBakSel").value;
    if (!name) { alert("没有可恢复的备份"); return; }
    if (!(await window.uiConfirm("用备份「" + name + "」覆盖当前 config.toml？", { title: "恢复备份", okText: "覆盖" }))) return;
    cfMsg(true, "恢复中…");
    fetch("/api/config/file/restore", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ name: name }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "恢复失败");
        cfMsg(true, "已恢复备份。igmp_leave_delay_ms 已即时生效，其余字段重启后生效。");
        loadConfigFileUI();
      })
      .catch(function (e) { cfMsg(false, "恢复失败：" + e.message); });
  }

  async function resetDefaultConfig() {
    if (!(await window.uiConfirm("将 config.toml 重置为示例默认模板（当前内容会先备份）？", { title: "重置 config.toml", okText: "重置" }))) return;
    cfMsg(true, "恢复默认中…");
    fetch("/api/config/file/default", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "操作失败");
        cfMsg(true, "已恢复默认模板（备份：" + (j.data.backup || "无") + "）。igmp_leave_delay_ms 已即时生效，其余字段重启后生效。");
        loadConfigFileUI();
      })
      .catch(function (e) { cfMsg(false, "操作失败：" + e.message); });
  }

  $("setPolicy").addEventListener("change", function () {
    saveSetting("source_policy_enabled", this.checked);
  });
  $("setGroup").addEventListener("change", function () {
    saveSetting("import_group_enabled", this.checked);
  });
  $("setFollow").addEventListener("change", function () {
    saveSetting("source_follow_enabled", this.checked);
  });
  $("wdSave").addEventListener("click", saveWatchdog);
  $("fbSave").addEventListener("click", saveFailover);
  function bindNetRestart(id) {
    var b = $(id);
    if (!b) return;
    b.addEventListener("click", function () {
      window.uiConfirm("重启会断开正在播放的流（约 3 秒），确定重启引擎？", {
        title: "重启引擎",
        okText: "重启",
        danger: false,
      }).then(function (ok) { if (ok) restartEngine(); });
    });
  }
  ["netSave", "netSaveS"].forEach(function (id) {
    var b = $(id);
    if (b) b.addEventListener("click", saveNetFields);
  });
  bindNetRestart("netRestart");
  bindNetRestart("netRestartS");
  $("authGen").addEventListener("click", genAuthToken);
  $("authMode").addEventListener("change", authHint);
  $("snapSave").addEventListener("click", saveSnapFields);
  $("logLevel").addEventListener("change", function () {
    saveLogLevel(this.value);
  });
  $("cfSave").addEventListener("click", saveConfigFile);
  $("cfDownload").addEventListener("click", downloadConfig);
  $("cfRestore").addEventListener("click", restoreBackup);
  $("cfDefault").addEventListener("click", resetDefaultConfig);
  $("cfgPreview").addEventListener("click", openConfigPreview);
  $("cfgRefresh").addEventListener("click", refreshConfigPreview);
  $("cfgClose").addEventListener("click", closeConfigPreview);
  $("cfgModal").addEventListener("click", function (ev) {
    if (ev.target === $("cfgModal")) closeConfigPreview();
  });
  // EPG / logos runtime-settings panel (02_settings.js handlers).
  $("epgSave").addEventListener("click", saveEpgSettings);
  $("epgEnabled").addEventListener("change", saveEpgSettings);
  $("epgTimeAdd").addEventListener("click", function () { epgTimeRow(); });
  $("epgRunNow").addEventListener("click", function () {
    // Reuse the EPG/logos-tab fetch entry (global helper from 09_epg.js).
    if (typeof epgFetchAll === "function") { epgFetchAll(); }
    else { saveEpgSettings(); }
  });
  $("epgLogoFetch").addEventListener("click", function () {
    if (typeof epgRefetch === "function") { epgRefetch(false); }
  });

