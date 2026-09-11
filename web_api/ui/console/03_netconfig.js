// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 03_netconfig.js - Settings view: server/network structured editor (bind/port, TTL, recv buffer, iface, caps).

  // ---------- server/network structured editor (writes config.toml) ----------
  // Multicast-interface picker: native <select> over GET /api/network/interfaces.
  // A native select lists every host interface on click — a datalist only
  // suggested matches after typing, which hid all but the pre-filled value.
  var netIfaceVal = ""; // last known configured/selected value ('' = keep file)
  // Last values loaded from disk for the upstream request-header overrides:
  // the form only sends a key that the user actually edited, so saving an
  // untouched box never rewrites (or clears) the file's value.
  var netUpUaLoaded = "";
  var netUpRefLoaded = "";

  function ensureNetIfaceOption(name) {
    if (!name) return;
    var sel = $("netIface");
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

  function netIfaceSet(v) {
    netIfaceVal = v || "";
    ensureNetIfaceOption(netIfaceVal);
    $("netIface").value = netIfaceVal;
  }

  function loadNetIfaces() {
    var hint = $("netIfaceHint");
    fetch("/api/network/interfaces", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        var sel = $("netIface");
        var list = d.interfaces || [];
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
        if (d.platform === "linux") {
          hint.textContent = list.length
            ? list.length + " 个接口可下拉（up/mcast/类型提示）；留空=不修改"
            : "未发现接口（/sys/class/net 不可读？可留空不修改）";
        } else {
          hint.textContent = "接口枚举不可用（非 Linux）：仅“（默认 / 不修改）”，可直接在配置文件管理中编辑";
        }
        // Restore the configured/selected value after repopulating.
        netIfaceSet(netIfaceVal);
      })
      .catch(function () {
        hint.textContent = "接口列表不可用（可留空不修改，或直接在配置文件管理中编辑）";
      });
  }

  function loadNetFields() {
    fetch("/api/config/file/fields", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        var sv = d.server || {}, nw = d.network || {};
        $("netBind").value = sv.bind_address != null ? sv.bind_address : "";
        $("netPort").value = sv.port != null ? sv.port : "";
        $("netTtl").value = nw.multicast_ttl != null ? nw.multicast_ttl : "";
        $("netRcv").value = nw.multicast_recv_buffer_mb != null ? nw.multicast_recv_buffer_mb : "";
        netIfaceSet(nw.multicast_interface || "");
        $("netLeave").value = nw.igmp_leave_delay_ms != null ? nw.igmp_leave_delay_ms : "";
        $("netMaxCh").value = nw.max_channels != null ? nw.max_channels : "";
        $("netMaxSub").value = nw.max_subscriptions != null ? nw.max_subscriptions : "";
        // Upstream request-header overrides (null = key absent in the file).
        netUpUaLoaded = nw.upstream_user_agent || "";
        netUpRefLoaded = nw.upstream_referer || "";
        $("netUpUa").value = netUpUaLoaded;
        $("netUpRef").value = netUpRefLoaded;
        var note = $("netResult");
        note.className = "result ok";
        note.textContent = "表单预填自磁盘配置（" + (d.source === "default" ? "文件不存在，显示引擎默认值；保存将新建" : "config.toml") + "）。";
      })
      .catch(function (e) {
        var el = $("netResult");
        el.className = "result err";
        el.textContent = "读取字段失败：" + e.message;
      });
  }

  function saveNetFields() {
    var el = $("netResult");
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
    if (!num("netTtl", fields.network, "multicast_ttl")) return;
    if (!num("netRcv", fields.network, "multicast_recv_buffer_mb")) return;
    if (!num("netLeave", fields.network, "igmp_leave_delay_ms")) return;
    var iface = $("netIface").value.trim();
    if (iface !== "") {
      // Options come from the live enumeration; an entry carrying the
      // "不在当前列表" marker is a config value kept from the file for
      // round-tripping — the backend re-validates existence before saving.
      var opt = $("netIface").querySelector('option[value="' + iface + '"]');
      if (opt && opt.textContent.indexOf("不在当前列表") >= 0) {
        el.className = "result ok";
        el.textContent = "接口 \"" + iface + "\" 不在本机接口列表里，保存时后端会再次校验存在性…";
      }
      fields.network.multicast_interface = iface;
    }
    if (!num("netMaxCh", fields.network, "max_channels")) return;
    if (!num("netMaxSub", fields.network, "max_subscriptions")) return;
    // Only an edited box is sent: blank = remove the override (`key = ""` is
    // read back as "no override"), unchanged = leave the file alone.
    var upUa = $("netUpUa").value.trim();
    if (upUa !== netUpUaLoaded) fields.network.upstream_user_agent = upUa;
    var upRef = $("netUpRef").value.trim();
    if (upRef !== netUpRefLoaded) fields.network.upstream_referer = upRef;
    var payload = { fields: fields };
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
        var leaveHot = upd.indexOf("network.igmp_leave_delay_ms") >= 0;
        el.className = "result ok";
        el.textContent = "已保存（更新：" + upd.join("、") +
          " · 备份：" + (d.backup || "无") + "）。" +
          (leaveHot
            ? "network.igmp_leave_delay_ms 已即时生效，其余字段重启后生效。"
            : "请重启进程后生效。");
        loadNetFields();
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

