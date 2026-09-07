// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 02_settings.js - Settings view: runtime switches, watchdog / breaker forms, log level, effective-config summary.

  // ---------- settings ----------
  function renderConfigSummary(cfg) {
    var el = $("cfgBody");
    var out = [];
    function pushObj(name, o) {
      if (!o) return;
      var keys = Object.keys(o).filter(function (k) {
        return k !== "wired" && k !== "parsed_only" && k !== "deprecated";
      });
      out.push("[" + name + "]");
      keys.forEach(function (k) {
        var v = o[k];
        var s;
        if (v && typeof v === "object" && !Array.isArray(v)) {
          s = "  " + k + " = { " + Object.keys(v).map(function (kk) {
            return kk + "=" + JSON.stringify(v[kk]);
          }).join(", ") + " }";
        } else {
          s = "  " + k + " = " + JSON.stringify(v);
        }
        out.push(s);
      });
      if (Array.isArray(o.parsed_only) && o.parsed_only.length) {
        out.push("  (仅解析未接线: " + o.parsed_only.join(", ") + ")");
      }
      if (Array.isArray(o.deprecated) && o.deprecated.length) {
        out.push("  (deprecated: " + o.deprecated.join(", ") + ")");
      }
    }
    ["server", "server_security", "network", "network_igmp", "splice", "qos",
     "timeshift", "failover", "failover_watchdog", "database", "epg", "logging"
    ].forEach(function (n) { pushObj(n, cfg[n]); });
    el.textContent = out.join("\n");
  }

  // Effective-config summary preview modal: opened from 配置文件管理 → 预览配置.
  // Data is fetched fresh on every open (进程启动加载的 config.toml，只读).
  function refreshConfigPreview() {
    var body = $("cfgBody");
    $("cfgHint").textContent = "加载中…";
    fetch("/api/config", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        renderConfigSummary(j.data || {});
        $("cfgHint").textContent = "来自 /api/config";
      })
      .catch(function () {
        $("cfgHint").textContent = "读取失败";
        body.textContent = "无法获取配置摘要（/api/config 不可用）";
      });
  }

  function openConfigPreview() {
    var modal = $("cfgModal");
    if (!modal) return;
    modal.style.display = "flex";
    $("cfgBody").textContent = "正在读取配置摘要…";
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
        $("logLevel").value = (d.logging && d.logging.level) || "info";
        $("setHint").textContent = "设置来自引擎";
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
        var eff = "当前生效（启动时）：" + sv.bind_address + ":" + sv.port +
          " · TTL " + nw.multicast_ttl +
          " · recv " + nw.multicast_recv_buffer_mb + "MB" +
          " · leave " + nw.igmp_leave_delay_ms + "ms" +
          " · iface " + (nw.multicast_interface || "默认");
        $("netEffective").textContent = eff;
      })
      .catch(function () { $("netEffective").textContent = "无法获取当前生效值"; });
    // Server/network structured editor seed (from the on-disk file).
    loadNetFields();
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
    if (isNaN(sw) || sw < 100 || sw > 3600000) { alert("切源防抖需在 100–3600000ms"); return; }
    if (isNaN(mf) || mf < 1 || mf > 100) { alert("熔断最大失败次数需在 1–100"); return; }
    if (isNaN(cs) || cs < 1 || cs > 86400) { alert("熔断冷却需在 1–86400 秒"); return; }
    var el = $("fbResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ failover: { switch_cooldown_ms: sw, circuit_breaker_max_failures: mf, circuit_breaker_cooldown_secs: cs } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var fo = (j.data || {}).failover || {};
        $("fbSwitch").value = fo.switch_cooldown_ms;
        $("fbMaxFail").value = fo.circuit_breaker_max_failures;
        $("fbCoolSec").value = fo.circuit_breaker_cooldown_secs;
        el.textContent = "已保存（即时生效，含已注册频道；重启后恢复 config.toml 的 [failover] 值）：防抖 " +
          fo.switch_cooldown_ms + "ms · 熔断 " + fo.circuit_breaker_max_failures + " 次 / 冷却 " +
          fo.circuit_breaker_cooldown_secs + "s";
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

