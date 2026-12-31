// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 03_netconfig.js - Settings view: server/network structured editor (bind/port, TTL, recv buffer, iface, caps).

  // ---------- server/network structured editor (writes config.toml) ----------
  // Interface pickers: native <select> over GET /api/network/interfaces.
  // A native select lists every host interface on click — a datalist only
  // suggested matches after typing, which hid all but the pre-filled value.
  // Two of them: multicast ingress (`netIface`) + unicast egress (`netIfaceU`)
  // + FCC signaling/media egress (`netIfaceF`).
  var netIfaceVals = { netIface: "", netIfaceU: "", netIfaceF: "" }; // id -> configured value ('' = keep file)
  // Last values loaded from disk for the upstream request-header overrides:
  // the form only sends a key that the user actually edited, so saving an
  // untouched box never rewrites (or clears) the file's value.
  var netUpUaLoaded = "";
  var netUpRefLoaded = "";
  // Admin gate ([server] admin_token_mode / admin_token). The API never sends
  // the token back — only whether one is set — so a blank box in the form means
  // "keep whatever is already on disk".
  var authLoadedMode = "off";
  var authTokenSet = false;

  // Fields the running process re-reads without a restart (see
  // `put_config_file_fields`: leave delay is hot-applied, unicast idle is per
  // new session, snapshot live). Everything else needs a process restart.
  function isHotNetField(name) {
    return name === "network.igmp_leave_delay_ms" ||
      name === "server.unicast_session_idle_secs" ||
      name.indexOf("network.quality_probe_") === 0 ||
      name.indexOf("snapshot.") === 0;
  }

  // Restart the engine and reload the console once it answers again. Any HTTP
  // reply counts as "back": with the admin gate in `all` mode a fresh open tab
  // may get 401 before the cookie is replayed, and that still means the socket
  // is listening.
  function restartEngine(message) {
    var el = $("netResult");
    var sel = $("serverResult");
    if (el) { el.className = "result ok"; el.textContent = message || "正在重启引擎…控制台会在几秒内自动重连。"; }
    if (sel) { sel.className = "result ok"; sel.textContent = message || "正在重启引擎…控制台会在几秒内自动重连。"; }
    fetch("/api/admin/restart", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: "{}",
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "重启请求被拒绝");
        return new Promise(function (resolve, reject) {
          var started = Date.now();
          (function tick() {
            if (Date.now() - started > 90000) {
              reject(new Error("90 秒内没有恢复，请查看日志或手动重启"));
              return;
            }
            fetch("/api/health", { cache: "no-store" })
              .then(function () { resolve(); })
              .catch(function () { setTimeout(tick, 1000); });
          })();
        });
      })
      .then(function () { window.location.reload(); })
      .catch(function (e) {
        if (el) { el.className = "result err"; el.textContent = "重启失败：" + e.message; }
      });
  }

  function ensureNetIfaceOption(selId, name) {
    if (!name) return;
    var sel = $(selId);
    for (var i = 0; i < sel.options.length; i++) {
      if (sel.options[i].value === name) return;
    }
    // Keep a value from the config file selectable even when it is not in the
    // current enumeration (hotplug / stale file); the backend re-validates.
    var o = document.createElement("option");
    o.value = name;
    o.textContent = name + "（不在当前列表，保存时后端校验）";
    sel.appendChild(o);
  }

  function netIfaceSet(selId, v) {
    if (!$(selId)) return;
    netIfaceVals[selId] = v || "";
    ensureNetIfaceOption(selId, netIfaceVals[selId]);
    $(selId).value = netIfaceVals[selId];
  }

  function loadNetIfaces() {
    // The three global NIC pickers moved to 设置 → 网络 → 线路绑定; keep this
    // loader dormant when the legacy controls are absent.
    if (!$("netIface")) return;
    fetch("/api/network/interfaces", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        var list = d.interfaces || [];
        var hintText;
        if (d.platform === "linux") {
          hintText = list.length
            ? list.length + " 个接口可下拉（up/mcast/类型提示）；留空=不修改"
            : "未发现接口（/sys/class/net 不可读？可留空不修改）";
        } else {
          hintText = "接口枚举不可用（非 Linux）：仅“（默认 / 不修改）”，可直接在配置文件管理中编辑";
        }
        Object.keys(netIfaceVals).forEach(function (selId) {
          var sel = $(selId);
          // Keep the first placeholder option; drop previously filled entries.
          while (sel.options.length > 1) sel.remove(sel.options.length - 1);
          list.forEach(function (i) {
            var o = document.createElement("option");
            o.value = i.name;
            o.textContent = i.name + " — " + (i.up ? "up" : "down") +
              (i.loopback ? " · loopback" : (i.multicast ? " · mcast" : "")) +
              " · " + (i.kind || "?");
            sel.appendChild(o);
          });
          // Restore the configured/selected value after repopulating.
          netIfaceSet(selId, netIfaceVals[selId]);
        });
        $("netIfaceHint").textContent = hintText;
        $("netIfaceUHint").textContent = hintText;
        $("netIfaceFHint").textContent = hintText;
      })
      .catch(function () {
        var t = "接口列表不可用（可留空不修改，或直接在配置文件管理中编辑）";
        $("netIfaceHint").textContent = t;
        $("netIfaceUHint").textContent = t;
        $("netIfaceFHint").textContent = t;
      });
  }

  // One-line state summary under the admin-gate controls. Also bound as the
  // `change` listener of #authMode, so the first argument may be an Event.
  // Kept terse: this sits in the narrow right-hand column, and the mode is
  // already spelled out in the row's own note.
  function authHint(prefix) {
    if (typeof prefix !== "string") prefix = "";
    var mode = $("authMode").value;
    var what = mode === "write" ? "仅写操作" : (mode === "all" ? "全部" : "关闭");
    var tok = authTokenSet ? "令牌已设置（留空 = 保持不变）" : "令牌未设置";
    $("authHint").textContent = (prefix ? prefix + " · " : "") + "当前 " + what + " · " + tok;
  }

  // 128-bit token from crypto.getRandomValues. Available on plain HTTP too —
  // only crypto.subtle needs a secure context. There is deliberately no
  // Math.random fallback: a guessable admin token is worse than typing one in.
  function genAuthToken() {
    var t = "";
    if (window.crypto && window.crypto.getRandomValues) {
      var a = new Uint8Array(16);
      window.crypto.getRandomValues(a);
      for (var i = 0; i < a.length; i++) t += (a[i] < 16 ? "0" : "") + a[i].toString(16);
    }
    if (t === "") {
      alert("本浏览器不支持安全随机数（crypto.getRandomValues），请手动填写一个至少 8 位的令牌");
      return;
    }
    $("authToken").value = t;
    $("authToken").focus();
    $("authToken").select();
    authHint("已生成，点保存写入");
  }

  // `keepResult` (optional) is the save confirmation to keep on screen: the
  // reload that follows a save would otherwise replace "已保存（…）" with the
  // "表单预填自磁盘配置" line and the operator would never see what changed.
  function loadNetFields(keepResult) {
    if (typeof keepResult !== "string") keepResult = "";
    fetch("/api/config/file/fields", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        var sv = d.server || {}, nw = d.network || {};
        $("netBind").value = sv.bind_address != null ? sv.bind_address : "";
        $("netPort").value = sv.port != null ? sv.port : "";
        $("netUniIdle").value =
          sv.unicast_session_idle_secs != null ? sv.unicast_session_idle_secs : "";
        $("netTtl").value = nw.multicast_ttl != null ? nw.multicast_ttl : "";
        $("netRcv").value = nw.multicast_recv_buffer_mb != null ? nw.multicast_recv_buffer_mb : "";
        netIfaceSet("netIface", nw.multicast_interface || "");
        netIfaceSet("netIfaceU", nw.unicast_interface || "");
        netIfaceSet("netIfaceF", nw.fcc_interface || "");
        $("netLeave").value = nw.igmp_leave_delay_ms != null ? nw.igmp_leave_delay_ms : "";
        $("netMaxCh").value = nw.max_channels != null ? nw.max_channels : "";
        $("netMaxSub").value = nw.max_subscriptions != null ? nw.max_subscriptions : "";
        $("netStreamIdle").value = nw.stream_idle_timeout_secs != null ? nw.stream_idle_timeout_secs : "";
        $("netStreamMin").value = nw.stream_slow_min_kbps != null ? nw.stream_slow_min_kbps : "";
        $("netStreamGrace").value = nw.stream_slow_grace_secs != null ? nw.stream_slow_grace_secs : "";
        if ($("netProbeEnabled")) $("netProbeEnabled").checked = nw.quality_probe_enabled === true;
        if ($("netProbeTimeout")) $("netProbeTimeout").value =
          nw.quality_probe_timeout_ms != null ? nw.quality_probe_timeout_ms : "";
        if ($("netProbeConcurrency")) $("netProbeConcurrency").value =
          nw.quality_probe_concurrency != null ? nw.quality_probe_concurrency : "";
        // Upstream request-header overrides (null = key absent in the file).
        netUpUaLoaded = nw.upstream_user_agent || "";
        netUpRefLoaded = nw.upstream_referer || "";
        $("netUpUa").value = netUpUaLoaded;
        $("netUpRef").value = netUpRefLoaded;
        // Admin gate: the token itself is never sent back, only whether one is
        // set — so the input always starts blank and blank means "keep it".
        authLoadedMode =
          sv.admin_token_mode === "write" || sv.admin_token_mode === "all"
            ? sv.admin_token_mode
            : "off";
        authTokenSet = sv.admin_token_set === true;
        $("authMode").value = authLoadedMode;
        $("authToken").value = "";
        authHint();
        var note = $("netResult");
        note.className = "result ok";
        note.textContent = keepResult !== ""
          ? keepResult
          : "表单预填自磁盘配置（" + (d.source === "default" ? "文件不存在，显示引擎默认值；保存将新建" : "config.toml") + "）。";
      })
      .catch(function (e) {
        var el = $("netResult");
        el.className = "result err";
        el.textContent = "读取字段失败：" + e.message;
      });
  }

  function saveNetFields() {
    var el = $("netResult");
    var sel = $("serverResult");
    function mirror(cls, text) {
      if (el) { el.className = cls; el.textContent = text; }
      if (sel) { sel.className = cls; sel.textContent = text; }
    }
    var fields = { server: {}, network: {} };
    function num(id, dst, key) {
      var v = $(id).value.trim();
      if (v !== "") {
        var n = Number(v);
        if (isNaN(n)) { alert("字段 " + key + " 必须是数字"); return false; }
        dst[key] = n;
      }
      return true;
    }
    var b = $("netBind").value.trim();
    if (b !== "") fields.server.bind_address = b;
    if (!num("netPort", fields.server, "port")) return;
    if (!num("netUniIdle", fields.server, "unicast_session_idle_secs")) return;
    if (!num("netTtl", fields.network, "multicast_ttl")) return;
    if (!num("netRcv", fields.network, "multicast_recv_buffer_mb")) return;
    if (!num("netLeave", fields.network, "igmp_leave_delay_ms")) return;
    // Interface pickers: only a non-empty selection is sent (blank = keep the
    // file as-is). An option carrying the "不在当前列表" marker is a value kept
    // from the file for round-tripping — the backend re-validates existence.
    function warnUnknownIface(selId, iface) {
      var node = $(selId);
      if (!node) return;
      var opt = node.querySelector('option[value="' + iface + '"]');
      if (opt && opt.textContent.indexOf("不在当前列表") >= 0) {
        el.className = "result ok";
        el.textContent = "接口 \"" + iface + "\" 不在本机接口列表里，保存时后端会再次校验存在性…";
      }
    }
    var mcEl = $("netIface"), ucEl = $("netIfaceU"), fcEl = $("netIfaceF");
    var mcIface = mcEl ? mcEl.value.trim() : "";
    if (mcIface !== "") {
      warnUnknownIface("netIface", mcIface);
      fields.network.multicast_interface = mcIface;
    }
    var ucIface = ucEl ? ucEl.value.trim() : "";
    if (ucIface !== "") {
      warnUnknownIface("netIfaceU", ucIface);
      fields.network.unicast_interface = ucIface;
    }
    var fcIface = fcEl ? fcEl.value.trim() : "";
    if (fcIface !== "") {
      warnUnknownIface("netIfaceF", fcIface);
      fields.network.fcc_interface = fcIface;
    }
    if (!num("netMaxCh", fields.network, "max_channels")) return;
    if (!num("netMaxSub", fields.network, "max_subscriptions")) return;
    if (!num("netStreamIdle", fields.network, "stream_idle_timeout_secs")) return;
    if (!num("netStreamMin", fields.network, "stream_slow_min_kbps")) return;
    if (!num("netStreamGrace", fields.network, "stream_slow_grace_secs")) return;
    if ($("netProbeEnabled")) {
      fields.network.quality_probe_enabled = $("netProbeEnabled").checked === true;
    }
    if (!num("netProbeTimeout", fields.network, "quality_probe_timeout_ms")) return;
    if (!num("netProbeConcurrency", fields.network, "quality_probe_concurrency")) return;
    // Only an edited box is sent: blank = remove the override (`key = ""` is
    // read back as "no override"), unchanged = leave the file alone.
    var upUa = $("netUpUa").value.trim();
    if (upUa !== netUpUaLoaded) fields.network.upstream_user_agent = upUa;
    var upRef = $("netUpRef").value.trim();
    if (upRef !== netUpRefLoaded) fields.network.upstream_referer = upRef;
    // ---- admin gate ([server] admin_token_mode / admin_token) ----
    var authMode = $("authMode").value;
    var newTok = $("authToken").value.trim();
    if (newTok !== "") {
      // The same limits the backend enforces, checked here so the answer is
      // immediate instead of a 400 round trip.
      if (newTok.length < 8) { alert("[server] admin_token 至少 8 个字符"); return; }
      if (/\s/.test(newTok)) { alert("[server] admin_token 不能包含空白字符"); return; }
    }
    if (authMode !== authLoadedMode) fields.server.admin_token_mode = authMode;
    if (newTok !== "") fields.server.admin_token = newTok;
    if (authMode !== "off" && newTok === "" && !authTokenSet) {
      alert("选择「仅写操作」或「全部」时必须先填写或生成 admin_token（否则受保护请求会全部被拒绝）");
      return;
    }
    var turningOn = authLoadedMode === "off" && authMode !== "off";
    var payload = { fields: fields };
    function doSave() {
      el.className = "result ok";
      el.textContent = "校验并保存中…";
      fetch("/api/config/file/fields", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
          var d = j.data || {};
          var upd = d.fields_updated || [];
          var gateOn = authMode !== "off";
          if (gateOn && newTok !== "" && window.uiAuth && window.uiAuth.setToken) {
            // The gate only takes effect after a restart — log this browser in
            // now so enabling it cannot lock the operator out.
            window.uiAuth.setToken(newTok);
          }
          el.className = "result ok";
          var okMsg = "已保存（更新：" + upd.join("、") +
            " · 备份：" + (d.backup || "无") + "）。" +
            (gateOn && newTok !== ""
              ? "令牌已写入，并已存入本机 Cookie（重启后本页无需重新登录）。"
              : "") +
            (!gateOn && newTok !== ""
              ? "注意：鉴权仍是「关闭」，令牌已写入但不会生效。"
              : "");
          // Fields outside the hot set (bind address, TLS, logging, …) are read
          // once at startup, so saving them means restarting: do it right here
          // instead of asking the operator to come back after a manual restart.
          if (upd.length > 0 && !upd.every(isHotNetField)) {
            restartEngine(okMsg + "正在重启引擎使新值生效…");
            return;
          }
          el.textContent = okMsg + (upd.length > 0
            ? "这些字段即时生效，无需重启。"
            : "没有字段变化。");
          loadNetFields(el.textContent);
        })
        .catch(function (e) { mirror("result err", "保存失败：" + e.message); });
    }
    if (!turningOn) { doSave(); return; }
    var msg = "开启管理鉴权后，写操作与配置 / 日志 / 诊断 / WS 都需要 admin_token。" +
      (newTok !== ""
        ? "本机浏览器会把新令牌存进 Cookie，重启后无需重新登录。"
        : "本次没有填写新令牌，重启后本页需要用磁盘上已有的那个令牌登录。") +
      (authMode === "all" ? "「全部」模式下所有接口（含读接口）与 /ws 都需要令牌。" : "") +
      "重启进程后生效。确定保存？";
    window.uiConfirm(msg, { title: "开启管理鉴权", okText: "开启并保存", danger: false })
      .then(function (ok) { if (ok) doSave(); });
  }

  // ---------- channel snapshot ([snapshot]) ----------
  // rtp2httpd-compatible player protocol. Loaded values are remembered so that
  // saving only writes what the user actually changed (a blank box must never
  // clear a file value).
  var snapLoaded = null;

  function loadSnapFields() {
    fetch("/api/config/file/fields", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var s = (j.data && j.data.snapshot) || {};
        snapLoaded = s;
        $("snapEnabled").checked = s.enabled === true;
        $("snapFfmpegPath").value = s.ffmpeg_path != null ? s.ffmpeg_path : "";
        $("snapFfmpegArgs").value = s.ffmpeg_args != null ? s.ffmpeg_args : "";
        $("snapTimeout").value = s.timeout_ms != null ? s.timeout_ms : "";
        $("snapTtl").value = s.cache_ttl_ms != null ? s.cache_ttl_ms : "";
        $("snapMaxConcurrent").value = s.max_concurrent != null ? s.max_concurrent : "";
        $("snapMaxWidth").value = s.max_width != null ? s.max_width : "";
        $("snapGopKb").value = s.gop_cache_kb != null ? s.gop_cache_kb : "";
        $("snapPrefer").value = s.prefer || "";
        var el = $("snapResult");
        el.className = "result ok";
        el.textContent = "当前：视频快照" + (s.enabled === true ? "已开启" : "已关闭（默认）") +
          " · 解码器 " + (s.ffmpeg_path || "ffmpeg") + " " + (s.ffmpeg_args || "") +
          " · 优先级 " + (s.prefer || "auto") +
          " · 超时 " + s.timeout_ms + "ms · 缓存 " + s.cache_ttl_ms + "ms · 并发 " + s.max_concurrent;
      })
      .catch(function (e) {
        var el = $("snapResult");
        el.className = "result err";
        el.textContent = "读取视频快照设置失败：" + e.message;
      });
  }

  function saveSnapFields() {
    var el = $("snapResult");
    var sec = {};
    function changedNum(id, key) {
      var raw = $(id).value.trim();
      if (raw === "") return true; // blank = keep the file's value
      var n = Number(raw);
      if (isNaN(n)) { alert("字段 " + key + " 必须是数字"); return false; }
      if (snapLoaded && Number(snapLoaded[key]) === n) return true; // unchanged
      sec[key] = n;
      return true;
    }
    function changedStr(id, key) {
      var v = $(id).value.trim();
      if (snapLoaded && v === (snapLoaded[key] || "")) return;
      sec[key] = v;
    }
    var wantEnabled = $("snapEnabled").checked;
    if (!snapLoaded || wantEnabled !== (snapLoaded.enabled === true)) sec.enabled = wantEnabled;
    changedStr("snapFfmpegPath", "ffmpeg_path");
    changedStr("snapFfmpegArgs", "ffmpeg_args");
    if (!changedNum("snapTimeout", "timeout_ms")) return;
    if (!changedNum("snapTtl", "cache_ttl_ms")) return;
    if (!changedNum("snapMaxConcurrent", "max_concurrent")) return;
    if (!changedNum("snapMaxWidth", "max_width")) return;
    if (!changedNum("snapGopKb", "gop_cache_kb")) return;
    var prefer = $("snapPrefer").value;
    if (prefer !== "" && (!snapLoaded || prefer !== (snapLoaded.prefer || ""))) sec.prefer = prefer;
    if (Object.keys(sec).length === 0) {
      el.className = "result ok";
      el.textContent = "没有改动，未写入文件。";
      return;
    }
    el.className = "result ok";
    el.textContent = "校验并保存中…";
    fetch("/api/config/file/fields", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ fields: { snapshot: sec } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var d = j.data || {};
        el.className = "result ok";
        el.textContent = "已保存（更新：" + (d.fields_updated || []).join("、") +
          " · 备份：" + (d.backup || "无") + "）。" + (d.note || "");
        loadSnapFields();
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }
