// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 02_settings.js - Settings view: runtime switches, watchdog / breaker forms, log level, config-file preview.

  // ---------- settings ----------
  // Config-file content preview modal: opened from 配置文件管理 → 预览配置.
  // Reads the CURRENT on-disk config.toml via GET /api/config/file (the same
  // source as the editor textarea) on every open — the preview always shows
  // the latest saved file, not the startup in-memory snapshot.
  function refreshConfigPreview() {
    var body = $("cfgBody");
    $("cfgHint").textContent = "加载中…";
    fetch("/api/config/file", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        var d = j.data || {};
        if (!d.exists) {
          body.textContent = "config.toml 尚不存在（路径：" + (d.path || "") +
            "）——在“配置文件管理”里点「保存并校验」即可创建。";
          $("cfgHint").textContent = "文件不存在";
          return;
        }
        body.textContent = d.content || "（文件为空）";
        $("cfgHint").textContent = "路径：" + (d.path || "");
      })
      .catch(function () {
        $("cfgHint").textContent = "读取失败";
        body.textContent = "无法读取配置文件（/api/config/file 不可用）";
      });
  }

  function openConfigPreview() {
    var modal = $("cfgModal");
    if (!modal) return;
    modal.style.display = "flex";
    $("cfgBody").textContent = "正在读取配置文件…";
    refreshConfigPreview();
  }

  function closeConfigPreview() {
    var modal = $("cfgModal");
    if (modal) modal.style.display = "none";
  }

  function loadSettingsUI() {
    fetch("/api/settings", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        var d = j.data || {};
        $("setPolicy").checked = !!d.source_policy_enabled;
        $("setGroup").checked = !!d.import_group_enabled;
        $("setFollow").checked = !!d.source_follow_enabled;
        var w = d.watchdog || {};
        $("wdPoll").value = w.poll_interval_ms != null ? w.poll_interval_ms : 2000;
        $("wdPolls").value = w.no_data_polls != null ? w.no_data_polls : 3;
        $("wdCool").value = w.switch_cooldown_ms != null ? w.switch_cooldown_ms : 30000;
        var fo = d.failover || {};
        $("fbSwitch").value = fo.switch_cooldown_ms != null ? fo.switch_cooldown_ms : 200;
        $("fbMaxFail").value = fo.circuit_breaker_max_failures != null ? fo.circuit_breaker_max_failures : 3;
        $("fbCoolSec").value = fo.circuit_breaker_cooldown_secs != null ? fo.circuit_breaker_cooldown_secs : 300;
        $("fbAllowSupplement").checked = !!fo.allow_supplement_failover;
        $("fbAllowCrossOperator").checked = !!fo.allow_cross_operator_failover;
        $("logLevel").value = (d.logging && d.logging.level) || "info";
        $("setHint").textContent = "设置来自引擎";
        epgCfgFill(d.epg || {});
      })
      .catch(function () { $("setHint").textContent = "读取失败"; });
    // Effective (startup) server/network values for the editor hint line.
    // The full effective-config summary lives behind the 预览配置 modal
    // (openConfigPreview / refreshConfigPreview above).
    fetch("/api/config", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        var d = j.data || {};
        var sv = d.server || {}, nw = d.network || {};
        var eff = "当前生效（igmp_leave_delay_ms 保存后即时热更新，其余重启生效）：" + sv.bind_address + ":" + sv.port +
          " · TTL " + nw.multicast_ttl +
          " · recv " + nw.multicast_recv_buffer_mb + "MB" +
          " · leave " + nw.igmp_leave_delay_ms + "ms" +
          " · iface " + (nw.multicast_interface || "默认");
        $("netEffective").textContent = eff;
      })
      .catch(function () { $("netEffective").textContent = "无法获取当前生效值"; });
    // Server/network structured editor seed (from the on-disk file).
    loadNetFields();
    // Channel snapshot ([snapshot]) editor seed.
    loadSnapFields();
    // Host interface list for the multicast-interface picker.
    loadNetIfaces();
    // Config file management panel data.
    loadConfigFileUI();
  }

  function saveSetting(key, checked) {
    var body = {};
    body[key] = checked;
    var el = $("setResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var d = j.data || {};
        $("setPolicy").checked = !!d.source_policy_enabled;
        $("setGroup").checked = !!d.import_group_enabled;
        $("setFollow").checked = !!d.source_follow_enabled;
        el.textContent = "已保存：同频道源准入 " + (d.source_policy_enabled ? "开启" : "关闭") +
          " · 导入同名聚合 " + (d.import_group_enabled ? "开启" : "关闭") +
          " · 播放器切源跟随 " + (d.source_follow_enabled ? "开启" : "关闭");
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  function saveWatchdog() {
    var poll = parseInt($("wdPoll").value, 10);
    var polls = parseInt($("wdPolls").value, 10);
    var cool = parseInt($("wdCool").value, 10);
    if (isNaN(poll) || poll < 100) { alert("轮询间隔需 ≥ 100ms"); return; }
    if (isNaN(polls) || polls < 1 || polls > 100) { alert("无数据判定轮数需在 1–100"); return; }
    if (isNaN(cool) || cool < 1000) { alert("自动切源冷却需 ≥ 1000ms"); return; }
    var el = $("wdResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ watchdog: { poll_interval_ms: poll, no_data_polls: polls, switch_cooldown_ms: cool } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var w = (j.data || {}).watchdog || {};
        $("wdPoll").value = w.poll_interval_ms;
        $("wdPolls").value = w.no_data_polls;
        $("wdCool").value = w.switch_cooldown_ms;
        el.textContent = "已保存（即时生效；重启后恢复 config.toml 的 [failover.watchdog] 值）：轮询 " +
          w.poll_interval_ms + "ms · 连续 " + w.no_data_polls + " 轮判定 · 冷却 " + w.switch_cooldown_ms + "ms";
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  function saveFailover() {
    var sw = parseInt($("fbSwitch").value, 10);
    var mf = parseInt($("fbMaxFail").value, 10);
    var cs = parseInt($("fbCoolSec").value, 10);
    var allowSupplement = !!$("fbAllowSupplement").checked;
    var allowCrossOperator = !!$("fbAllowCrossOperator").checked;
    if (isNaN(sw) || sw < 100 || sw > 3600000) { alert("切源防抖需在 100–3600000ms"); return; }
    if (isNaN(mf) || mf < 1 || mf > 100) { alert("熔断最大失败次数需在 1–100"); return; }
    if (isNaN(cs) || cs < 1 || cs > 86400) { alert("熔断冷却需在 1–86400 秒"); return; }
    var el = $("fbResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ failover: {
        switch_cooldown_ms: sw,
        circuit_breaker_max_failures: mf,
        circuit_breaker_cooldown_secs: cs,
        allow_supplement_failover: allowSupplement,
        allow_cross_operator_failover: allowCrossOperator,
      } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var fo = (j.data || {}).failover || {};
        $("fbSwitch").value = fo.switch_cooldown_ms;
        $("fbMaxFail").value = fo.circuit_breaker_max_failures;
        $("fbCoolSec").value = fo.circuit_breaker_cooldown_secs;
        $("fbAllowSupplement").checked = !!fo.allow_supplement_failover;
        $("fbAllowCrossOperator").checked = !!fo.allow_cross_operator_failover;
        el.textContent = "已保存（即时生效，含已注册频道；重启后恢复 config.toml 的 [failover] 值）：防抖 " +
          fo.switch_cooldown_ms + "ms · 熔断 " + fo.circuit_breaker_max_failures + " 次 / 冷却 " +
          fo.circuit_breaker_cooldown_secs + "s · 补全源回退 " +
          (fo.allow_supplement_failover ? "允许" : "禁止") + " · 跨运营商接口 " +
          (fo.allow_cross_operator_failover ? "允许" : "禁止");
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  function saveLogLevel(level) {
    var el = $("setResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ logging: { level: level } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var lv = ((j.data || {}).logging || {}).level;
        $("logLevel").value = lv || "info";
        el.textContent = "日志级别已切换为 " + lv + "（即时生效；重启后恢复 config.toml / RUST_LOG）";
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  // ---------- EPG / logos runtime settings (settings-page panel) ----------
  function epgTimeRow(v) {
    var box = $("epgTimesList");
    if (!box) return;
    var row = document.createElement("div");
    row.className = "row";
    row.style.cssText = "gap:6px";
    var inp = document.createElement("input");
    inp.type = "time";
    inp.step = "60";
    inp.value = v || "04:00";
    inp.style.cssText = "width:120px";
    var del = document.createElement("button");
    del.type = "button";
    del.textContent = "✕";
    del.title = "移除该时刻";
    del.addEventListener("click", function () { box.removeChild(row); });
    row.appendChild(inp);
    row.appendChild(del);
    box.appendChild(row);
  }
  function epgTimesSet(list) {
    var box = $("epgTimesList");
    if (!box) return;
    box.innerHTML = "";
    var arr = (list && list.length) ? list : ["04:00"];
    arr.forEach(function (t) { epgTimeRow(t); });
  }
  function epgTimesRead() {
    var out = [];
    var box = $("epgTimesList");
    if (box) {
      box.querySelectorAll('input[type="time"]').forEach(function (i) {
        if (i.value) out.push(i.value);
      });
    }
    return out;
  }
  function epgNextText(ms) {
    if (!ms) return "未配置/未启用";
    var d = new Date(ms);
    var p = function (n) { return ("0" + n).slice(-2); };
    return p(d.getHours()) + ":" + p(d.getMinutes());
  }
  function epgCfgFill(e) {
    e = e || {};
    $("epgEnabled").checked = !!e.enabled;
    $("epgLogosEnabled").checked = !(e.logo && e.logo.enabled === false);
    epgTimesSet(e.fetch_times);
    $("epgPrefetchDays").value = e.prefetch_days != null ? e.prefetch_days : 3;
    $("epgPastDays").value = e.past_days != null ? e.past_days : 7;
    $("epgRetentionDays").value = e.retention_days != null ? e.retention_days : 10;
    $("epgCoolMin").value = e.failure_cooldown_min != null ? e.failure_cooldown_min : 5;
    $("epgLogoMode").value = (e.logo && e.logo.mode) || "local";
    $("epgLogoDir").value = (e.logo && e.logo.dir) || "/var/lib/omniiptv/logos";
    $("epgLev").value = e.max_levenshtein_distance != null ? e.max_levenshtein_distance : 5;
    var tok = (e.fts5_tokenizer || "trigram").toLowerCase();
    var sel = $("epgTok");
    if (["trigram", "porter", "unicode61", "off"].indexOf(tok) < 0) tok = "trigram";
    sel.value = tok;
    $("epgNextRun").textContent = epgNextText(e.next_run_ms);
    $("epgEffective").textContent = (e.enabled ? "自动抓取已启用" : "自动抓取已停用") +
      " · 台标 " + ((e.logo && e.logo.enabled === false) ? "已关闭" : "已启用") +
      " · 实际目录 " + ((e.logo && e.logo.dir) || "-");
  }
  function saveEpgSettings() {
    var num = function (id, dflt) {
      var v = parseInt($(id).value, 10);
      return isNaN(v) ? dflt : v;
    };
    var payload = {
      epg: {
        enabled: $("epgEnabled").checked,
        fetch_times: epgTimesRead(),
        prefetch_days: num("epgPrefetchDays", 3),
        past_days: Math.max(7, num("epgPastDays", 7)),
        retention_days: num("epgRetentionDays", 10),
        failure_cooldown_min: num("epgCoolMin", 5),
        max_levenshtein_distance: num("epgLev", 5),
        fts5_tokenizer: $("epgTok").value,
        logo: {
          enabled: $("epgLogosEnabled").checked,
          mode: $("epgLogoMode").value,
          dir: ($("epgLogoDir").value || "").trim(),
        },
      },
    };
    var el = $("epgResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var e = (j.data && j.data.epg) || {};
        epgCfgFill(e);
        el.textContent = "已保存（即时生效，重启保留）：自动抓取 " + (e.enabled ? "开" : "关") +
          " · 时刻 " + (((e.fetch_times || []).length ? e.fetch_times.join(" / ") : "未配置")) +
          " · 预取 " + e.prefetch_days + " 天 · 回看 " + e.past_days + " 天 · 保留 " + e.retention_days + " 天 · 台标 " +
          ((e.logo && e.logo.enabled === false) ? "总开关关闭" :
            ((e.logo && e.logo.mode === "local") ? "本地托管" : "仅URL"));
      })
      .catch(function (err) {
        el.className = "result err";
        el.textContent = "保存失败：" + err.message;
      });
  }
