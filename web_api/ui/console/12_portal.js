// 12_portal.js - Settings sub-tab "多运营商支持": manage data-driven portal
// profiles and the province/city/operator support catalog. All changes are
// persisted through /api/portal/* and take effect without rebuilding the binary.
(function () {
  "use strict";

  var profiles = [];
  var regions = [];
  var lines = [];
  var editingLineId = 0;
  var operators = ["telecom", "unicast", "mobile", "cable", "other"];
  var authKinds = ["eds_oauth_des3", "json_inventory_v1"];
  var feedbackUrl = "https://github.com/CGG888/OmniIPTV_Engine/issues/4";
  var editingProfileId = "";
  var editingRegionKey = "";

  function el(id) { return document.getElementById(id); }
  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }
  function note(ok, msg) {
    var n = el("portalResult");
    if (!n) return;
    n.className = ok ? "note" : "result err";
    n.textContent = msg || "";
  }
  function opLabel(v) {
    return { telecom: "电信", unicast: "联通", mobile: "移动", cable: "广电", other: "其他" }[v] || v || "-";
  }

  function fillSelect(id, values, labelFn, current) {
    var sel = el(id);
    if (!sel) return;
    sel.innerHTML = "";
    values.forEach(function (v) {
      var o = document.createElement("option");
      o.value = v;
      o.textContent = labelFn ? labelFn(v) : v;
      sel.appendChild(o);
    });
    if (current != null && values.indexOf(current) >= 0) sel.value = current;
  }

  function provinceList() {
    var seen = {};
    var out = [];
    regions.forEach(function (r) {
      if (!r.province_code || seen[r.province_code]) return;
      seen[r.province_code] = true;
      out.push({ code: r.province_code, name: r.province_name || r.province_code });
    });
    return out;
  }

  function fillProvinceSelect(id, current, emptyLabel) {
    var sel = el(id);
    if (!sel) return;
    var cur = current != null ? String(current) : (sel.value || "");
    var html = '<option value="">' + esc(emptyLabel || "（选择省份）") + '</option>';
    var seen = {};
    provinceList().forEach(function (p) {
      seen[p.code] = true;
      html += '<option value="' + esc(p.code) + '">' + esc(p.name) + '（' + esc(p.code) + '）</option>';
    });
    if (cur && !seen[cur]) html += '<option value="' + esc(cur) + '">' + esc(cur) + '</option>';
    sel.innerHTML = html;
    sel.value = cur || "";
  }

  function fillLineCitySelect(province, operator, current, level) {
    var sel = el("portalLineCity");
    if (!sel) return;
    var cur = current != null ? String(current) : (sel.value || "");
    var html = '<option value="">' + (level === "province" ? "（全省默认）" : "（选择城市）") + '</option>';
    var seen = {};
    regions.forEach(function (r) {
      if (r.province_code !== province || r.operator !== operator) return;
      if (seen[r.city_code]) return;
      seen[r.city_code] = true;
      html += '<option value="' + esc(r.city_code) + '">' + esc(r.city_name) +
        (r.city_alias ? '（' + esc(r.city_alias) + '）' : '') +
        (r.supported ? '' : ' · 暂不支持') + '</option>';
    });
    if (cur && !seen[cur]) html += '<option value="' + esc(cur) + '">' + esc(cur) + '</option>';
    sel.innerHTML = html;
    sel.value = cur || "";
  }

  function fillLineProfileSelect(current) {
    var sel = el("portalLineProfile");
    if (!sel) return;
    var cur = current != null ? String(current) : (sel.value || "");
    var html = '<option value="">（自动匹配档案）</option>';
    var seen = {};
    profiles.forEach(function (p) {
      seen[p.id] = true;
      html += '<option value="' + esc(p.id) + '">' + esc(p.id + " · " + p.name) + '</option>';
    });
    if (cur && !seen[cur]) html += '<option value="' + esc(cur) + '">' + esc(cur) + '</option>';
    sel.innerHTML = html;
    sel.value = cur || "";
  }

  function fillRelationSelects() {
    fillProvinceSelect("portalProfileProvince", el("portalProfileProvince") ? el("portalProfileProvince").value : "", "（选择归属省份）");
    fillProvinceSelect("portalRegionProvince", el("portalRegionProvince") ? el("portalRegionProvince").value : "", "（选择省份）");
    fillLineProfileSelect(el("portalLineProfile") ? el("portalLineProfile").value : "");
    fillProvinceSelect("portalLineProvince", el("portalLineProvince") ? el("portalLineProvince").value : "", "（选择省份）");
  }

  function renderProfiles() {
    var body = el("portalProfilesBody");
    if (!body) return;
    if (!profiles.length) {
      body.innerHTML = '<tr><td colspan="8" class="note">暂无档案</td></tr>';
      return;
    }
    body.innerHTML = profiles.map(function (p) {
      var canDel = !p.builtin;
      return '<tr>' +
        '<td><code>' + esc(p.id) + '</code></td>' +
        '<td>' + esc(p.name) + '</td>' +
        '<td>' + esc(opLabel(p.operator)) + '</td>' +
        '<td><code>' + esc(p.auth_kind) + '</code></td>' +
        '<td>' + esc(p.province_code || '-') + '</td>' +
        '<td>' + (p.enabled ? "启用" : "停用") + (p.builtin ? " · 内置" : "") + (p.customized ? " · 已定制" : "") + '</td>' +
        '<td>r' + esc(p.revision) + '</td>' +
        '<td><button type="button" data-portal-act="edit-profile" data-id="' + esc(p.id) + '">编辑</button> ' +
        (canDel ? '<button type="button" data-portal-act="del-profile" data-id="' + esc(p.id) + '">删除</button>' : '') +
        '</td></tr>';
    }).join("");
  }

  function renderRegions() {
    var body = el("portalRegionsBody");
    if (!body) return;
    if (!regions.length) {
      body.innerHTML = '<tr><td colspan="8" class="note">暂无地区条目</td></tr>';
      return;
    }
    body.innerHTML = regions.map(function (r) {
      var key = r.province_code + "|" + r.city_code + "|" + r.operator;
      return '<tr>' +
        '<td>' + esc(r.province_name || r.province_code) + ' <code>' + esc(r.province_code) + '</code></td>' +
        '<td>' + esc(r.city_name) + ' <code>' + esc(r.city_code) + '</code></td>' +
        '<td>' + esc(r.city_alias || '-') + '</td>' +
        '<td>' + esc(opLabel(r.operator)) + '</td>' +
        '<td><code>' + esc(r.profile_id || '-') + '</code></td>' +
        '<td>' + (r.supported ? "✅ 已支持" : "⛔ 暂不支持") + '</td>' +
        '<td>' + esc(r.notes || "") + '</td>' +
        '<td><button type="button" data-portal-act="edit-region" data-key="' + esc(key) + '">编辑</button> ' +
        '<button type="button" data-portal-act="del-region" data-key="' + esc(key) + '">删除</button></td>' +
        '</tr>';
    }).join("");
  }

  function renderLines() {
    var body = el("portalLinesBody");
    if (!body) return;
    if (!lines.length) {
      body.innerHTML = '<tr><td colspan="15" class="note">暂无线路绑定（将回退全局 [network] 网卡）</td></tr>';
      return;
    }
    body.innerHTML = lines.map(function (l) {
      return '<tr>' +
        '<td>#' + esc(l.id) + '</td>' +
        '<td><code>' + esc(l.line_key || '-') + '</code>' + (l.name ? ' · ' + esc(l.name) : '') + '</td>' +
        '<td>' + esc(l.province_code) + '</td>' +
        '<td>' + esc(l.city_code || '-') + '</td>' +
        '<td>' + esc(opLabel(l.operator)) + '</td>' +
        '<td>' + (l.level === "province" ? "全省默认" : "市级") + '</td>' +
        '<td>' + esc(l.interface || '-') + '</td>' +
        '<td>' + esc(l.portal_interface || '-') + '</td>' +
        '<td>' + esc(l.unicast_interface || '-') + '</td>' +
        '<td>' + esc(l.multicast_interface || '-') + '</td>' +
        '<td>' + esc(l.fcc_interface || '-') + '</td>' +
        '<td>' + esc(l.priority) + '</td>' +
        '<td>' + (l.fallback_policy === "strict" ? "严格" : "回退全局") + '</td>' +
        '<td>' + (l.enabled ? "启用" : "停用") + '</td>' +
        '<td><button type="button" data-portal-act="edit-line" data-id="' + esc(l.id) + '">编辑</button> ' +
        '<button type="button" data-portal-act="del-line" data-id="' + esc(l.id) + '">删除</button></td>' +
        '</tr>';
    }).join("");
  }

  function renderRelations() {
    var body = el("portalRelationsBody");
    if (!body) return;
    if (!lines.length) {
      body.innerHTML = '<tr><td colspan="11" class="note">暂无线路绑定；请到「网络 → 线路绑定」新建，建立省市/运营商/档案与网卡的绑定关系</td></tr>';
      return;
    }
    function profileName(id) {
      var p = profiles.find(function (x) { return x.id === id; });
      return p ? (p.id + " · " + p.name) : (id || "自动匹配");
    }
    function regionName(l) {
      var r = regions.find(function (x) {
        return x.province_code === l.province_code && x.city_code === l.city_code && x.operator === l.operator;
      });
      return r ? ((r.province_name || r.province_code) + " / " + r.city_name) : (l.province_code + " / " + (l.city_code || "全省"));
    }
    body.innerHTML = lines.map(function (l) {
      return '<tr>' +
        '<td><code>' + esc(l.line_key || '-') + '</code>' + (l.name ? ' · ' + esc(l.name) : '') + '</td>' +
        '<td>' + esc(regionName(l)) + '</td>' +
        '<td>' + esc(opLabel(l.operator)) + '</td>' +
        '<td>' + esc(profileName(l.profile_id)) + '</td>' +
        '<td>' + esc(l.portal_interface || l.interface || '全局回退') + '</td>' +
        '<td>' + esc(l.multicast_interface || l.interface || '全局回退') + '</td>' +
        '<td>' + esc(l.unicast_interface || l.interface || '全局回退') + '</td>' +
        '<td>' + esc(l.fcc_interface || l.interface || '全局回退') + '</td>' +
        '<td>' + (l.fallback_policy === "strict" ? "严格" : "回退全局") + '</td>' +
        '<td>' + (l.enabled ? "启用" : "停用") + '</td>' +
        '<td><button type="button" data-portal-act="goto-line" data-id="' + esc(l.id) + '">编辑线路</button></td>' +
        '</tr>';
    }).join("");
  }

  function gotoNetworkLines(lineId) {
    var netBtn = document.querySelector('#pane-settings > .subtabs .subtab[data-subtab="net"]');
    if (netBtn) netBtn.click();
    var inner = document.querySelector('[data-subtab-scope="network"] .subtabs .subtab[data-subtab="net-lines"]');
    if (inner) inner.click();
    if (lineId) {
      var line = lines.find(function (x) { return x.id === lineId; });
      if (line) fillLineEditor(line);
    }
  }

  function setSelectOptions(id, values, emptyLabel, current) {
    var sel = el(id);
    if (!sel) return;
    var cur = current != null ? String(current) : (sel.value || "");
    var html = '<option value="">' + esc(emptyLabel) + '</option>';
    var seen = {};
    values.forEach(function (v) {
      if (!v || seen[v]) return;
      seen[v] = true;
      html += '<option value="' + esc(v) + '">' + esc(v) + '</option>';
    });
    if (cur && !seen[cur]) {
      html += '<option value="' + esc(cur) + '">' + esc(cur) + '（当前已存）</option>';
    }
    sel.innerHTML = html;
    sel.value = cur && (seen[cur] || html.indexOf('value="' + esc(cur) + '"') >= 0) ? cur : "";
  }

  function refreshLineInterfaceSelects(operator, cur) {
    cur = cur || {};
    var hint = el("portalLineIfaceHint");
    return fetch("/api/portal/operator-interfaces?operator=" + encodeURIComponent(operator || "telecom"), { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取运营商网卡失败");
        var d = j.data || {};
        var cand = d.candidates || {};
        var assigned = d.assigned || {};
        var host = d.host_names || [];
        // Main port: host interfaces plus any assigned role interfaces.
        var mainVals = host.slice();
        Object.keys(assigned).forEach(function (k) {
          (assigned[k] || []).forEach(function (v) { if (mainVals.indexOf(v) < 0) mainVals.push(v); });
        });
        setSelectOptions("portalLineIface", mainVals, "（不配置主口）", cur.interface || "");
        setSelectOptions("portalLinePortal", cand.portal || [], "（继承主口）", cur.portal_interface || "");
        setSelectOptions("portalLineMulticast", cand.multicast || [], "（继承主口）", cur.multicast_interface || "");
        setSelectOptions("portalLineUnicast", cand.unicast || [], "（继承主口）", cur.unicast_interface || "");
        setSelectOptions("portalLineFcc", cand.fcc || [], "（继承主口）", cur.fcc_interface || "");
        // Auto-pick the operator's sole assigned port when the field is empty.
        [["portalLinePortal", "portal"], ["portalLineMulticast", "multicast"], ["portalLineUnicast", "unicast"], ["portalLineFcc", "fcc"]].forEach(function (pair) {
          var sel = el(pair[0]);
          if (sel && !sel.value) {
            var list = assigned[pair[1]] || [];
            if (list.length === 1) sel.value = list[0];
          }
        });
        var opLabelText = opLabel(d.operator || operator);
        var parts = [];
        ["portal", "multicast", "unicast", "fcc"].forEach(function (k) {
          var list = assigned[k] || [];
          if (list.length) parts.push({ portal: "抓取", multicast: "组播", unicast: "单播", fcc: "FCC" }[k] + " " + list.join("/"));
        });
        if (hint) {
          hint.textContent = parts.length
            ? "运营商「" + opLabelText + "」已绑定网卡：" + parts.join(" · ") + "（下拉仅显示该运营商可用网卡）"
            : "运营商「" + opLabelText + "」尚未绑定专用网卡，已列出本机可用网卡；保存后该运营商的下拉将只显示已绑定网卡。";
        }
        return d;
      })
      .catch(function (e) {
        if (hint) hint.textContent = "读取运营商网卡失败：" + e.message;
      });
  }

  function fillLineEditor(l) {
    editingLineId = l ? l.id : 0;
    el("portalLineEditor").style.display = "block";
    el("portalLineKey").value = l ? (l.line_key || "") : "";
    el("portalLineName").value = l ? (l.name || "") : "";
    el("portalLineFallback").value = l ? (l.fallback_policy || "global") : "global";
    el("portalLineLevel").value = l ? l.level : "city";
    var op = l ? l.operator : "telecom";
    fillSelect("portalLineOperator", operators, opLabel, op);
    fillProvinceSelect("portalLineProvince", l ? l.province_code : "", "（选择省份）");
    fillLineCitySelect(l ? l.province_code : "", op, l ? (l.city_code || "") : "", l ? l.level : "city");
    fillLineProfileSelect(l ? (l.profile_id || "") : "");
    el("portalLinePriority").value = l ? l.priority : 100;
    el("portalLineEnabled").checked = l ? !!l.enabled : true;
    el("portalLineNotes").value = l ? (l.notes || "") : "";
    refreshLineInterfaceSelects(op, l || {});
  }

  function fillProfileEditor(p) {
    editingProfileId = p ? p.id : "";
    el("portalProfileEditor").style.display = "block";
    el("portalProfileId").value = p ? p.id : "";
    el("portalProfileId").disabled = !!p;
    el("portalProfileName").value = p ? p.name : "";
    el("portalProfilePlatform").value = p ? p.platform : "";
    el("portalProfileAuthKind").value = p ? p.auth_kind : "eds_oauth_des3";
    fillProvinceSelect("portalProfileProvince", p ? p.province_code : "", "（选择归属省份）");
    el("portalProfileEnabled").checked = p ? !!p.enabled : true;
    el("portalProfileNotes").value = p ? p.notes : "";
    el("portalProfileConfig").value = p ? JSON.stringify(p.config || {}, null, 2) : "{\n  \"eds_url\": \"http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL\"\n}";
    fillSelect("portalProfileOperator", operators, opLabel, p ? p.operator : "telecom");
  }

  function fillRegionEditor(r) {
    editingRegionKey = r ? (r.province_code + "|" + r.city_code + "|" + r.operator) : "";
    el("portalRegionEditor").style.display = "block";
    fillProvinceSelect("portalRegionProvince", r ? r.province_code : "", "（选择省份）");
    el("portalRegionProvinceName").value = r ? r.province_name : "";
    if (r && !el("portalRegionProvinceName").value) {
      var pr = provinceList().find(function (x) { return x.code === r.province_code; });
      if (pr) el("portalRegionProvinceName").value = pr.name;
    }
    el("portalRegionCity").value = r ? r.city_code : "";
    el("portalRegionAlias").value = r ? (r.city_alias || "") : "";
    el("portalRegionCityName").value = r ? r.city_name : "";
    el("portalRegionSupported").checked = r ? !!r.supported : false;
    el("portalRegionNotes").value = r ? (r.notes || "") : "";
    fillSelect("portalRegionOperator", operators, opLabel, r ? r.operator : "telecom");
    var pids = profiles.map(function (p) { return p.id; });
    fillSelect("portalRegionProfile", pids, function (id) {
      var p = profiles.find(function (x) { return x.id === id; });
      return p ? (p.id + " · " + p.name) : id;
    }, r ? r.profile_id : (pids[0] || ""));
  }

  function loadPortal() {
    return fetch("/api/portal/profiles", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        profiles = d.profiles || [];
        regions = d.regions || [];
        lines = d.lines || [];
        if (Array.isArray(d.operators) && d.operators.length) operators = d.operators;
        if (Array.isArray(d.auth_kinds) && d.auth_kinds.length) authKinds = d.auth_kinds;
        if (d.feedback_url) feedbackUrl = d.feedback_url;
        fillSelect("portalProfileAuthKind", authKinds, function (v) { return v; }, null);
        fillSelect("portalProfileOperator", operators, opLabel, null);
        fillSelect("portalRegionOperator", operators, opLabel, null);
        fillSelect("portalRegionProfile", profiles.map(function (p) { return p.id; }), function (id) { return id; }, null);
        fillRelationSelects();
        fillSelect("portalLineOperator", operators, opLabel, null);
        renderProfiles();
        renderRegions();
        renderLines();
        renderRelations();
        note(true, "已载入 " + profiles.length + " 个档案 / " + regions.length + " 个地区条目 / " + lines.length + " 条线路绑定");
      })
      .catch(function (e) { note(false, "读取多运营商数据失败：" + e.message); });
  }

  function saveProfile() {
    var id = el("portalProfileId").value.trim().toLowerCase();
    var configText = el("portalProfileConfig").value.trim() || "{}";
    var config;
    try { config = JSON.parse(configText); } catch (e) {
      note(false, "配置 JSON 解析失败：" + e.message);
      return;
    }
    var body = {
      id: id,
      name: el("portalProfileName").value.trim(),
      operator: el("portalProfileOperator").value,
      platform: el("portalProfilePlatform").value.trim(),
      auth_kind: el("portalProfileAuthKind").value,
      province_code: el("portalProfileProvince").value.trim().toUpperCase(),
      config: config,
      enabled: !!el("portalProfileEnabled").checked,
      notes: el("portalProfileNotes").value.trim(),
    };
    var url = "/api/portal/profiles";
    var method = "POST";
    if (editingProfileId) {
      url += "/" + encodeURIComponent(editingProfileId);
      method = "PUT";
    }
    note(true, "保存档案中…");
    fetch(url, {
      method: method,
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        el("portalProfileEditor").style.display = "none";
        editingProfileId = "";
        return loadPortal();
      })
      .catch(function (e) { note(false, "保存档案失败：" + e.message); });
  }

  function saveRegion() {
    var body = {
      province_code: el("portalRegionProvince").value.trim().toUpperCase(),
      province_name: el("portalRegionProvinceName").value.trim(),
      city_code: el("portalRegionCity").value.trim().toUpperCase(),
      city_alias: el("portalRegionAlias").value.trim().toUpperCase(),
      city_name: el("portalRegionCityName").value.trim(),
      operator: el("portalRegionOperator").value,
      profile_id: el("portalRegionProfile").value,
      supported: !!el("portalRegionSupported").checked,
      notes: el("portalRegionNotes").value.trim(),
    };
    note(true, "保存地区条目中…");
    fetch("/api/portal/regions", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        el("portalRegionEditor").style.display = "none";
        editingRegionKey = "";
        return loadPortal();
      })
      .catch(function (e) { note(false, "保存地区失败：" + e.message); });
  }

  function saveLine() {
    var body = {
      line_key: el("portalLineKey").value.trim().toLowerCase(),
      name: el("portalLineName").value.trim(),
      fallback_policy: el("portalLineFallback").value,
      province_code: el("portalLineProvince").value.trim().toUpperCase(),
      city_code: el("portalLineCity").value.trim().toUpperCase(),
      operator: el("portalLineOperator").value,
      level: el("portalLineLevel").value,
      profile_id: el("portalLineProfile").value.trim().toLowerCase(),
      interface: el("portalLineIface").value.trim(),
      portal_interface: el("portalLinePortal").value.trim(),
      unicast_interface: el("portalLineUnicast").value.trim(),
      multicast_interface: el("portalLineMulticast").value.trim(),
      fcc_interface: el("portalLineFcc").value.trim(),
      priority: Number(el("portalLinePriority").value) || 100,
      enabled: !!el("portalLineEnabled").checked,
      notes: el("portalLineNotes").value.trim(),
    };
    var url = "/api/portal/lines";
    var method = "POST";
    if (editingLineId) { url += "/" + editingLineId; method = "PUT"; }
    note(true, "保存线路绑定中…");
    fetch(url, {
      method: method,
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        el("portalLineEditor").style.display = "none";
        editingLineId = 0;
        return loadPortal();
      })
      .catch(function (e) { note(false, "保存线路失败：" + e.message); });
  }

  function onPortalClick(ev) {
    var btn = ev.target && ev.target.closest ? ev.target.closest("button[data-portal-act]") : null;
    if (!btn) return;
    var act = btn.getAttribute("data-portal-act");
    if (act === "edit-profile") {
      var id = btn.getAttribute("data-id");
      var p = profiles.find(function (x) { return x.id === id; });
      if (p) fillProfileEditor(p);
    } else if (act === "del-profile") {
      var pid = btn.getAttribute("data-id");
      if (!window.confirm("确定删除门户档案 " + pid + "？")) return;
      fetch("/api/portal/profiles/" + encodeURIComponent(pid), { method: "DELETE" })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "删除失败");
          return loadPortal();
        })
        .catch(function (e) { note(false, "删除档案失败：" + e.message); });
    } else if (act === "edit-region") {
      var key = btn.getAttribute("data-key");
      var r = regions.find(function (x) { return (x.province_code + "|" + x.city_code + "|" + x.operator) === key; });
      if (r) fillRegionEditor(r);
    } else if (act === "del-region") {
      var parts = (btn.getAttribute("data-key") || "").split("|");
      if (parts.length !== 3 || !window.confirm("确定删除该地区条目？")) return;
      fetch("/api/portal/regions/" + parts.map(encodeURIComponent).join("/"), { method: "DELETE" })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "删除失败");
          return loadPortal();
        })
        .catch(function (e) { note(false, "删除地区失败：" + e.message); });
    } else if (act === "edit-line") {
      var lid = parseInt(btn.getAttribute("data-id"), 10) || 0;
      var line = lines.find(function (x) { return x.id === lid; });
      if (line) fillLineEditor(line);
    } else if (act === "del-line") {
      var delId = parseInt(btn.getAttribute("data-id"), 10) || 0;
      if (!delId || !window.confirm("确定删除该线路绑定？")) return;
      fetch("/api/portal/lines/" + delId, { method: "DELETE" })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "删除失败");
          return loadPortal();
        })
        .catch(function (e) { note(false, "删除线路失败：" + e.message); });
    } else if (act === "goto-line") {
      gotoNetworkLines(parseInt(btn.getAttribute("data-id"), 10) || 0);
    }
  }

  function wirePortal() {
    if (!el("portalReload")) return;
    el("portalReload").addEventListener("click", loadPortal);
    el("portalProfileNew").addEventListener("click", function () { fillProfileEditor(null); });
    el("portalProfileSave").addEventListener("click", saveProfile);
    el("portalProfileCancel").addEventListener("click", function () { el("portalProfileEditor").style.display = "none"; });
    el("portalRegionSave").addEventListener("click", saveRegion);
    el("portalRegionCancel").addEventListener("click", function () { el("portalRegionEditor").style.display = "none"; });
    el("portalProfilesTable").addEventListener("click", onPortalClick);
    el("portalRegionsTable").addEventListener("click", onPortalClick);
    if (el("portalLinesTable")) el("portalLinesTable").addEventListener("click", onPortalClick);
    if (el("portalRelationsTable")) el("portalRelationsTable").addEventListener("click", onPortalClick);
    if (el("portalLineOperator")) el("portalLineOperator").addEventListener("change", function () {
      // Operator switch refreshes the city list (province+operator relation)
      // and the role NIC lists; never keep the previous operator's NICs.
      fillLineCitySelect(el("portalLineProvince").value, this.value, "", el("portalLineLevel").value);
      refreshLineInterfaceSelects(this.value, {});
    });
    if (el("portalLineProvince")) el("portalLineProvince").addEventListener("change", function () {
      fillLineCitySelect(this.value, el("portalLineOperator").value, "", el("portalLineLevel").value);
    });
    if (el("portalLineLevel")) el("portalLineLevel").addEventListener("change", function () {
      fillLineCitySelect(el("portalLineProvince").value, el("portalLineOperator").value, el("portalLineCity").value, this.value);
      if (this.value === "province") el("portalLineCity").value = "";
    });
    if (el("portalLineCity")) el("portalLineCity").addEventListener("change", function () {
      if (el("portalLineProfile").value) return;
      var r = regions.find(function (x) {
        return x.province_code === el("portalLineProvince").value &&
          x.city_code === el("portalLineCity").value &&
          x.operator === el("portalLineOperator").value;
      });
      if (r && r.profile_id) fillLineProfileSelect(r.profile_id);
    });
    if (el("portalRegionProvince")) el("portalRegionProvince").addEventListener("change", function () {
      var code = this.value;
      var pr = provinceList().find(function (x) { return x.code === code; });
      if (pr && !el("portalRegionProvinceName").value) el("portalRegionProvinceName").value = pr.name;
    });
    if (el("portalLineSave")) el("portalLineSave").addEventListener("click", saveLine);
    if (el("portalLineCancel")) el("portalLineCancel").addEventListener("click", function () { el("portalLineEditor").style.display = "none"; });
    if (el("portalLineNew")) el("portalLineNew").addEventListener("click", function () { fillLineEditor(null); });
    if (el("portalGotoLines")) el("portalGotoLines").addEventListener("click", function () { gotoNetworkLines(0); });
    // Keep both views in sync whenever the user switches into the network or
    // portal tabs; the underlying state is shared (loadPortal).
    document.querySelectorAll('#pane-settings .subtab[data-subtab="net"], [data-subtab-scope="network"] .subtab[data-subtab="net-lines"], [data-subtab-scope="network"] .subtab[data-subtab="net-portal"]').forEach(function (b) {
      b.addEventListener("click", function () { loadPortal(); });
    });
    window.omniiptvSubtabHooks = window.omniiptvSubtabHooks || {};
    window.omniiptvSubtabHooks["net-portal"] = loadPortal;
    window.omniiptvSubtabHooks["net-lines"] = loadPortal;
    if (window.omniSubtabHooksReady) window.omniSubtabHooksReady();
    loadPortal();
  }

  wirePortal();
})();
