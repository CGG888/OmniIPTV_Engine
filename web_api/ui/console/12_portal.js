// 12_portal.js - Settings → 网络: "运营商数据" (province/city/operator filter
// view of the support catalog + portal profile) and "线路绑定" (per-operator
// NIC bindings). All edits go through /api/portal/* and take effect immediately.
(function () {
  "use strict";

  var profiles = [];
  var regions = [];
  var lines = [];
  var catalog = [];
  var operators = ["telecom", "unicast", "mobile", "cable", "other"];
  var authKinds = ["eds_oauth_des3", "json_inventory_v1"];
  var feedbackUrl = "https://github.com/CGG888/OmniIPTV_Engine/issues/4";
  var editingProfileId = "";
  var editingRegionKey = "";
  var editingLineId = 0;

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
  function opClass(v) {
    return { telecom: "is-telecom", unicast: "is-unicast", mobile: "is-mobile", cable: "is-cable" }[v] || "is-other";
  }
  function opLogo(v) {
    var key = ["telecom", "unicast", "mobile", "cable"].indexOf(v) >= 0 ? v : "other";
    var files = { telecom: "telecom.svg", mobile: "mobile.svg", unicast: "unicast.png", cable: "cable.png", other: "other.svg" };
    return '<img class="op-logo" src="/assets/console/operator/' + files[key] + '" alt="' + esc(opLabel(v)) + '">';
  }
  function fillSelect(id, values, labelFn, current) {
    var sel = el(id);
    if (!sel) return;
    var cur = current != null ? String(current) : (sel.value || "");
    sel.innerHTML = "";
    values.forEach(function (v) {
      var o = document.createElement("option");
      o.value = v;
      o.textContent = labelFn ? labelFn(v) : v;
      sel.appendChild(o);
    });
    if (cur && values.indexOf(cur) >= 0) sel.value = cur;
  }
  function provinceList() {
    var seen = {};
    var out = [];
    if (catalog && catalog.length) {
      catalog.forEach(function (p) {
        if (!p.province_code || seen[p.province_code]) return;
        seen[p.province_code] = true;
        out.push({ code: p.province_code, name: p.province_name || p.province_code });
      });
      return out;
    }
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
    var list = cityOptions(province);
    list.forEach(function (c) {
      if (!c.code || seen[c.code]) return;
      seen[c.code] = true;
      var reg = regions.find(function (r) {
        return r.province_code === province && r.city_code === c.code && r.operator === operator;
      });
      var alias = c.alias || (reg ? (reg.city_alias || "") : "");
      html += '<option value="' + esc(c.code) + '">' + esc(c.name) +
        (alias ? '（' + esc(alias) + '）' : '') +
        (reg && reg.supported ? '' : ' · 暂不支持') + '</option>';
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
  // Keep the portal-profile select in sync with the chosen province / city /
  // operator on every change (both new and edit). When the region entry is
  // missing or marked unsupported, tell the operator how to enable it in
  // 「运营商数据」 instead of silently keeping a stale profile.
  function syncLineProfileFromRegion(showAlert) {
    var prov = el("portalLineProvince") ? el("portalLineProvince").value : "";
    var city = el("portalLineCity") ? el("portalLineCity").value : "";
    var op = el("portalLineOperator") ? el("portalLineOperator").value : "";
    var level = el("portalLineLevel") ? el("portalLineLevel").value : "city";
    if (!prov || !op) return;
    if (level === "city" && !city) return;
    var r = null;
    if (city) {
      r = regions.find(function (x) {
        return x.province_code === prov && x.city_code === city && x.operator === op;
      });
    }
    if (!r) {
      r = regions.find(function (x) {
        return x.province_code === prov && !x.city_code && x.operator === op;
      });
    }
    if (!r) {
      r = regions.find(function (x) {
        return x.province_code === prov && x.operator === op;
      });
    }
    if (!r) {
      fillLineProfileSelect("");
      if (showAlert) {
        window.alert(
          "未找到对应的省市运营商地区条目，无法联动门户档案。\n\n" +
          "请前往「运营商数据」选择相同省份/城市/运营商，点击「编辑地区条目」新增或编辑条目并选择门户档案，然后打开「已支持」开关并保存。"
        );
      }
      return;
    }
    fillLineProfileSelect(r.profile_id || "");
    if (!r.supported && showAlert) {
      window.alert(
        "该省市运营商暂不支持：" + (r.province_name || prov) + " · " +
        (r.city_name || city || "全省默认") + " · " + opLabel(op) + "。\n\n" +
        "请前往「运营商数据」选择相同省份/城市/运营商，点击「编辑地区条目」，打开「已支持」开关并保存后再使用；" +
        "也可参考现有模板自测后反馈到 Issue #4。"
      );
    }
  }

  function fillRelationSelects() {
    fillProvinceSelect("portalProfileProvince", el("portalProfileProvince") ? el("portalProfileProvince").value : "", "（选择归属省份）");
    fillProvinceSelect("portalRegionProvince", el("portalRegionProvince") ? el("portalRegionProvince").value : "", "（选择省份）");
    fillLineProfileSelect(el("portalLineProfile") ? el("portalLineProfile").value : "");
    fillProvinceSelect("portalLineProvince", el("portalLineProvince") ? el("portalLineProvince").value : "", "（选择省份）");
  }

  // ---------- 运营商数据: province/city/operator filter ----------
  function cityOptions(province) {
    var seen = {};
    var out = [];
    if (catalog && catalog.length) {
      var p = catalog.find(function (x) { return x.province_code === province; });
      if (p && Array.isArray(p.cities)) {
        p.cities.forEach(function (c) {
          if (!c.city_code || seen[c.city_code]) return;
          seen[c.city_code] = true;
          var reg = regions.find(function (r) {
            return r.province_code === province && r.city_code === c.city_code;
          });
          out.push({ code: c.city_code, name: c.city_name, alias: reg ? (reg.city_alias || "") : "" });
        });
        return out;
      }
    }
    regions.forEach(function (r) {
      if (r.province_code !== province || seen[r.city_code]) return;
      seen[r.city_code] = true;
      out.push({ code: r.city_code, name: r.city_name, alias: r.city_alias || "" });
    });
    return out;
  }
  function operatorOptions(province, city) {
    var seen = {};
    var out = [];
    regions.forEach(function (r) {
      if (r.province_code !== province || r.city_code !== city || seen[r.operator]) return;
      seen[r.operator] = true;
      out.push(r.operator);
    });
    return out;
  }
  function syncFilterOptions(pProvince, pCity, pOperator) {
    var prov = el("opProvince"), city = el("opCity"), op = el("opOperator");
    if (!prov || !city || !op) return;
    var html = '<option value="">请选择省份</option>';
    provinceList().forEach(function (p) {
      html += '<option value="' + esc(p.code) + '">' + esc(p.name) + '（' + esc(p.code) + '）</option>';
    });
    prov.innerHTML = html;
    prov.value = pProvince && provinceList().some(function (x) { return x.code === pProvince; }) ? pProvince : "";
    var chosenProv = prov.value;

    if (!chosenProv) {
      city.innerHTML = '<option value="">请先选择省份</option>';
      city.disabled = true;
      op.innerHTML = '<option value="">请先选择城市</option>';
      op.disabled = true;
      renderOperatorData();
      return;
    }
    var cities = cityOptions(chosenProv);
    var ch = '<option value="">请选择城市</option>';
    cities.forEach(function (c) {
      ch += '<option value="' + esc(c.code) + '">' + esc(c.name) + (c.alias ? '（' + esc(c.alias) + '）' : '') + '</option>';
    });
    city.innerHTML = ch;
    city.disabled = false;
    city.value = pCity && cities.some(function (x) { return x.code === pCity; }) ? pCity : "";
    var chosenCity = city.value;

    if (!chosenCity) {
      op.innerHTML = '<option value="">请先选择城市</option>';
      op.disabled = true;
      renderOperatorData();
      return;
    }
    // Keep all operators selectable so the filter is complete nationwide;
    // combinations without a region row show the empty state with guidance.
    var ops = operators.slice();
    var oh = '<option value="">请选择运营商</option>';
    ops.forEach(function (o) {
      oh += '<option value="' + esc(o) + '">' + esc(opLabel(o)) + '</option>';
    });
    op.innerHTML = oh;
    op.disabled = false;
    op.value = pOperator && ops.indexOf(pOperator) >= 0 ? pOperator : "";
    renderOperatorData();
  }
  function kvRow(label, value, code) {
    if (value == null || value === "") return "";
    return '<div class="op-kv-row"><dt>' + esc(label) + '</dt><dd>' +
      (code ? '<code>' + esc(value) + '</code>' : esc(value)) + '</dd></div>';
  }
  function renderOperatorData() {
    var prov = el("opProvince") ? el("opProvince").value : "";
    var city = el("opCity") ? el("opCity").value : "";
    var op = el("opOperator") ? el("opOperator").value : "";
    var empty = el("opEmpty"), data = el("opData");
    if (!empty || !data) return;
    if (!prov || !city || !op) {
      data.style.display = "none";
      empty.style.display = "block";
      empty.querySelector(".op-empty-title").textContent = "选择省份、城市与运营商后查看运营商数据";
      empty.querySelector(".op-empty-sub").textContent = "数据来自省市支持目录与门户档案；支持状态、鉴权类型与端点信息会在这里汇总展示。";
      return;
    }
    var region = regions.find(function (r) {
      return r.province_code === prov && r.city_code === city && r.operator === op;
    });
    if (!region) {
      data.style.display = "none";
      empty.style.display = "block";
      empty.querySelector(".op-empty-title").textContent = "未找到该条件的运营商数据";
      empty.querySelector(".op-empty-sub").textContent = "可在「新增地区」中补充省市与运营商条目。";
      return;
    }
    var profile = profiles.find(function (p) { return p.id === region.profile_id; });
    if (!profile) {
      profile = profiles.find(function (p) {
        return p.operator === region.operator && (!p.province_code || p.province_code === region.province_code);
      });
    }
    var supportBadge = region.supported
      ? '<span class="op-badge is-ok">已支持</span>'
      : '<span class="op-badge is-warn">暂不支持</span>';
    el("opRegionCard").innerHTML =
      '<div class="op-card-head">' +
        '<div class="op-card-title-wrap"><span class="op-logo-wrap">' + opLogo(region.operator) + '</span><div>' +
        '<div class="op-card-eyebrow">地区条目</div><h3>' + esc(region.province_name || region.province_code) +
        ' · ' + esc(region.city_name) + '</h3></div></div>' +
        '<div class="op-card-badges">' + supportBadge +
          '<span class="op-badge ' + opClass(region.operator) + '">' + esc(opLabel(region.operator)) + '</span></div>' +
      '</div>' +
      '<dl class="op-kv">' +
        kvRow("省份代码", region.province_code, true) +
        kvRow("城市代码 / 别名", region.city_code + (region.city_alias ? " / " + region.city_alias : ""), true) +
        kvRow("门户档案", region.profile_id || "未绑定", true) +
        kvRow("支持说明", region.notes || (region.supported ? "已开放使用" : "暂不支持，可参考现有模板自测后反馈 Issue #4")) +
      '</dl>';

    var profileCard = el("opProfileCard");
    if (!profile) {
      profileCard.innerHTML =
        '<div class="op-card-head"><div><div class="op-card-eyebrow">门户档案</div><h3>未绑定门户档案</h3></div></div>' +
        '<p class="note">该地区尚未关联可用的门户档案，请点击下方「编辑地区条目」选择或先新建档案。</p>';
    } else {
      var cfg = profile.config || {};
      var endpoint = cfg.eds_url || cfg.base_url || "";
      var paths = [];
      if (cfg.authorize_path) paths.push(cfg.authorize_path);
      if (cfg.token_path) paths.push(cfg.token_path);
      if (cfg.channel_list_path) paths.push(cfg.channel_list_path);
      if (cfg.channels_path) paths.push(cfg.channels_path);
      if (cfg.playbill_path) paths.push(cfg.playbill_path);
      var areaCodes = Array.isArray(cfg.area_codes) ? cfg.area_codes.length : 0;
      var pathsHtml = paths.length
        ? '<div class="op-kv-row op-kv-row-paths"><dt>接口路径</dt><dd>' +
          '<div class="op-path-list">' + paths.map(function (p) {
            return '<code class="op-path-item">' + esc(p) + '</code>';
          }).join("") + '</div></dd></div>'
        : "";
      profileCard.innerHTML =
        '<div class="op-card-head">' +
          '<div><div class="op-card-eyebrow">门户档案</div><h3>' + esc(profile.name) + '</h3></div>' +
          '<div class="op-card-badges">' +
            '<span class="op-badge ' + (profile.enabled ? "is-ok" : "is-muted") + '">' + (profile.enabled ? "启用" : "停用") + '</span>' +
            '<span class="op-badge is-muted">' + (profile.builtin ? "内置" : "自定义") + (profile.customized ? " · 已定制" : "") + '</span>' +
          '</div>' +
        '</div>' +
        '<dl class="op-kv">' +
          kvRow("档案 ID", profile.id, true) +
          kvRow("运营商 / 平台", opLabel(profile.operator) + (profile.platform ? " · " + profile.platform : "")) +
          kvRow("鉴权类型", profile.auth_kind, true) +
          kvRow("门户端点", endpoint, true) +
          pathsHtml +
          (areaCodes ? kvRow("区县/区域码", areaCodes + " 个") : "") +
          kvRow("版本", "r" + profile.revision) +
          kvRow("备注", profile.notes) +
        '</dl>';
    }
    empty.style.display = "none";
    data.style.display = "block";
  }

  // ---------- 线路绑定 cards ----------
  function regionLabel(province, city, operator) {
    var r = regions.find(function (x) {
      return x.province_code === province && x.city_code === city && x.operator === operator;
    });
    if (r) return (r.province_name || r.province_code) + " · " + r.city_name;
    return province + (city ? " · " + city : " · 全省默认");
  }
  function profileLabel(id) {
    var p = profiles.find(function (x) { return x.id === id; });
    return p ? p.name : (id || "自动匹配");
  }
  function effectiveNic(role, line) {
    return (line[role] || line.interface || "").trim();
  }
  function renderLines() {
    var list = el("portalLinesList");
    if (!list) return;
    var summary = el("portalLinesSummary");
    if (summary) {
      var enabled = lines.filter(function (l) { return l.enabled; }).length;
      var strict = lines.filter(function (l) { return l.fallback_policy === "strict"; }).length;
      summary.innerHTML = '<span class="op-summary-pill">共 <b>' + lines.length + '</b> 条线路</span>' +
        '<span class="op-summary-pill">启用 <b>' + enabled + '</b></span>' +
        '<span class="op-summary-pill">严格回退 <b>' + strict + '</b></span>';
    }
    if (!lines.length) {
      list.innerHTML = '<div class="op-empty"><div class="op-empty-title">暂无线路绑定</div>' +
        '<div class="op-empty-sub">点击右上角「新建线路绑定」，为运营商绑定独立的抓取 / 组播 / 单播 / FCC 网卡。</div></div>';
      return;
    }
    list.innerHTML = lines.map(function (l) {
      var roles = [
        ["portal", "抓取", "鉴权 / EPG"],
        ["multicast", "组播", "IGMP 接收"],
        ["unicast", "单播", "HTTP / RTSP"],
        ["fcc", "FCC", "快速起播"],
      ];
      var roleHtml = roles.map(function (r) {
        var v = effectiveNic(r[0] + "_interface", l);
        var explicit = (l[r[0] + "_interface"] || "").trim();
        return '<div class="line-role">' +
          '<div class="line-role-label">' + r[1] + '<small>' + r[2] + '</small></div>' +
          '<div class="line-role-nic' + (v ? '' : ' is-empty') + '">' +
            (v ? esc(v) : "全局回退") +
            (v && !explicit ? '<span class="line-role-inherit">继承主口</span>' : '') +
          '</div>' +
        '</div>';
      }).join("");
      return '<article class="line-card' + (l.enabled ? "" : " is-disabled") + '">' +
        '<div class="line-card-head">' +
          '<div class="line-card-title">' +
            '<span class="line-logo">' + opLogo(l.operator) + '</span>' +
            '<div><h3>' + esc(l.name || l.line_key || ("线路 #" + l.id)) + '</h3>' +
            '<div class="line-card-sub"><code>' + esc(l.line_key || "-") + '</code> · ' +
              esc(regionLabel(l.province_code, l.city_code, l.operator)) + ' · ' +
              (l.level === "province" ? "全省默认" : "市级") + '</div></div>' +
          '</div>' +
          '<div class="line-card-badges">' +
            '<span class="op-badge ' + opClass(l.operator) + '">' + esc(opLabel(l.operator)) + '</span>' +
            '<span class="op-badge ' + (l.enabled ? "is-ok" : "is-muted") + '">' + (l.enabled ? "启用" : "停用") + '</span>' +
            '<span class="op-badge ' + (l.fallback_policy === "strict" ? "is-warn" : "is-muted") + '">' +
              (l.fallback_policy === "strict" ? "严格回退" : "回退全局") + '</span>' +
          '</div>' +
        '</div>' +
        '<div class="line-card-meta">' +
          '<span>门户档案：<b>' + esc(profileLabel(l.profile_id)) + '</b></span>' +
          '<span>主网卡：<b>' + esc(l.interface || "未配置") + '</b></span>' +
          '<span>优先级：<b>' + esc(l.priority) + '</b></span>' +
        '</div>' +
        '<div class="line-role-grid">' + roleHtml + '</div>' +
        (l.notes ? '<div class="line-card-note">' + esc(l.notes) + '</div>' : '') +
        '<div class="line-card-actions">' +
          '<button type="button" data-portal-act="edit-line" data-id="' + esc(l.id) + '">编辑</button>' +
          '<button type="button" class="danger" data-portal-act="del-line" data-id="' + esc(l.id) + '">删除</button>' +
        '</div>' +
      '</article>';
    }).join("");
  }

  // ---------- editors ----------
  function fillProfileEditor(p) {
    editingProfileId = p ? p.id : "";
    el("portalProfileEditor").style.display = "block";
    var title = el("portalProfileEditorTitle");
    if (title) title.textContent = p ? "编辑门户档案" : "新建门户档案";
    el("portalProfileId").value = p ? p.id : "";
    el("portalProfileId").disabled = !!p;
    el("portalProfileName").value = p ? p.name : "";
    el("portalProfilePlatform").value = p ? p.platform : "";
    fillSelect("portalProfileAuthKind", authKinds, function (v) { return v; }, p ? p.auth_kind : "eds_oauth_des3");
    fillProvinceSelect("portalProfileProvince", p ? p.province_code : "", "（选择归属省份）");
    el("portalProfileEnabled").checked = p ? !!p.enabled : true;
    el("portalProfileNotes").value = p ? p.notes : "";
    el("portalProfileConfig").value = p
      ? JSON.stringify(p.config || {}, null, 2)
      : "{\n  \"eds_url\": \"http://eds.iptv.gd.cn:8082/EDS/jsp/AuthenticationURL\"\n}";
    fillSelect("portalProfileOperator", operators, opLabel, p ? p.operator : "telecom");
    el("portalProfileEditor").scrollIntoView({ block: "nearest" });
  }
  function fillRegionEditor(r) {
    editingRegionKey = r ? (r.province_code + "|" + r.city_code + "|" + r.operator) : "";
    el("portalRegionEditor").style.display = "block";
    var title = el("portalRegionEditorTitle");
    if (title) title.textContent = r ? "编辑省市条目" : "新增省市条目";
    fillProvinceSelect("portalRegionProvince", r ? r.province_code : (el("opProvince") ? el("opProvince").value : ""), "（选择省份）");
    el("portalRegionProvinceName").value = r ? r.province_name : "";
    if (!el("portalRegionProvinceName").value && el("portalRegionProvince").value) {
      var pr = provinceList().find(function (x) { return x.code === el("portalRegionProvince").value; });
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
    el("portalRegionEditor").scrollIntoView({ block: "nearest" });
  }
  function setSelectOptions(id, values, emptyLabel, current, details) {
    var sel = el(id);
    if (!sel) return;
    var cur = current != null ? String(current) : (sel.value || "");
    var html = '<option value="">' + esc(emptyLabel) + '</option>';
    var seen = {};
    values.forEach(function (v) {
      if (!v || seen[v]) return;
      seen[v] = true;
      var extra = details && details[v] ? ' — ' + details[v] : '';
      html += '<option value="' + esc(v) + '">' + esc(v + extra) + '</option>';
    });
    if (cur && !seen[cur]) html += '<option value="' + esc(cur) + '">' + esc(cur) + '（当前已存）</option>';
    sel.innerHTML = html;
    sel.value = cur || "";
    if (sel.options[sel.selectedIndex]) sel.title = sel.options[sel.selectedIndex].textContent;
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
        var details = {};
        (d.host || []).forEach(function (h) {
          if (!h || !h.name) return;
          var bits = [];
          if (h.up === false) bits.push("down");
          if (h.multicast) bits.push("mcast");
          if (h.kind) bits.push(h.kind);
          if (bits.length) details[h.name] = bits.join(" · ");
        });
        var mainVals = host.slice();
        Object.keys(assigned).forEach(function (k) {
          (assigned[k] || []).forEach(function (v) { if (mainVals.indexOf(v) < 0) mainVals.push(v); });
        });
        setSelectOptions("portalLineIface", mainVals, "（不配置主口）", cur.interface || "", details);
        setSelectOptions("portalLinePortal", cand.portal || [], "（继承主口）", cur.portal_interface || "", details);
        setSelectOptions("portalLineMulticast", cand.multicast || [], "（继承主口）", cur.multicast_interface || "", details);
        setSelectOptions("portalLineUnicast", cand.unicast || [], "（继承主口）", cur.unicast_interface || "", details);
        setSelectOptions("portalLineFcc", cand.fcc || [], "（继承主口）", cur.fcc_interface || "", details);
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
            ? "运营商「" + opLabelText + "」已绑定网卡：" + parts.join(" · ") + "；已绑定网卡优先排列，也可从下拉中选择本机其他可用网卡。"
            : "运营商「" + opLabelText + "」尚未绑定专用网卡；下拉已列出本机全部可用网卡，可按需自由选择。";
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
    var title = el("portalLineEditorTitle");
    if (title) title.textContent = l ? "编辑线路绑定" : "新建线路绑定";
    el("portalLineKey").value = l ? (l.line_key || "") : "";
    el("portalLineName").value = l ? (l.name || "") : "";
    el("portalLineFallback").value = l ? (l.fallback_policy || "global") : "global";
    el("portalLineLevel").value = l ? l.level : "city";
    var op = l ? l.operator : "telecom";
    fillSelect("portalLineOperator", operators, opLabel, op);
    if (el("portalLineEditorLogo")) el("portalLineEditorLogo").innerHTML = opLogo(op);
    fillProvinceSelect("portalLineProvince", l ? l.province_code : "", "（选择省份）");
    fillLineCitySelect(l ? l.province_code : "", op, l ? (l.city_code || "") : "", l ? l.level : "city");
    fillLineProfileSelect(l ? (l.profile_id || "") : "");
    el("portalLinePriority").value = l ? l.priority : 100;
    el("portalLineEnabled").checked = l ? !!l.enabled : true;
    el("portalLineNotes").value = l ? (l.notes || "") : "";
    refreshLineInterfaceSelects(op, l || {});
    el("portalLineEditor").scrollIntoView({ block: "nearest" });
  }

  // ---------- load / save ----------
  function dataMetaText(meta) {
    if (!meta || !meta.source) return "当前数据来源：内置种子数据";
    var src = { builtin: "内置种子数据", url: "远程数据包", payload: "手动数据包" }[meta.source] || meta.source;
    var when = meta.updated_at_ms ? new Date(Number(meta.updated_at_ms)).toLocaleString() : "";
    return "当前数据来源：" + src + (meta.url ? "（" + meta.url + "）" : "") +
      (when ? " · 最近更新 " + when : "") +
      (meta.profiles != null ? " · 档案 " + meta.profiles : "") +
      (meta.regions != null ? " / 地区 " + meta.regions : "") +
      (meta.provinces != null ? " / 省份 " + meta.provinces : "");
  }
  function exportOperatorData() {
    fetch("/api/portal/data/export", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "导出失败");
        var pkg = j.data || {};
        var blob = new Blob([JSON.stringify(pkg, null, 2)], { type: "application/json" });
        var a = document.createElement("a");
        a.href = URL.createObjectURL(blob);
        a.download = "operator-data.json";
        document.body.appendChild(a);
        a.click();
        setTimeout(function () { URL.revokeObjectURL(a.href); a.remove(); }, 500);
        note(true, "已导出数据包 operator-data.json（档案 " + pkg.profiles.length + " / 地区 " + pkg.regions.length + " / 城市 " + pkg.catalog.length + "）");
      })
      .catch(function (e) { note(false, "导出数据包失败：" + e.message); });
  }
  function importOperatorData(file) {
    if (!file) return;
    var reader = new FileReader();
    reader.onload = function () {
      var pkg;
      try { pkg = JSON.parse(String(reader.result || "")); } catch (e) {
        note(false, "数据包 JSON 解析失败：" + e.message);
        return;
      }
      note(true, "正在校验并导入数据包…");
      fetch("/api/portal/data/update", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ data: pkg }),
      })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "导入失败");
          var d = j.data || {};
          note(true, "数据包导入成功：" + (d.note || "已更新"));
          return loadPortal(true);
        })
        .catch(function (e) { note(false, "导入数据包失败：" + e.message); });
    };
    reader.readAsText(file);
  }
  function feedbackToIssue() {
    var r = selectedRegion();
    var p = r ? profiles.find(function (x) { return x.id === r.profile_id; }) : null;
    var lines = [
      "### 📍 基本信息",
      "- 地区：" + (r ? ((r.province_name || r.province_code) + " · " + r.city_name) : "<请填写>"),
      "- 运营商：" + (r ? opLabel(r.operator) : "<请填写>"),
      "- 平台制式：" + (p && p.platform ? p.platform : "<请填写>"),
      "- OmniIPTV Engine 版本：v" + ((window.diag && window.diag.server && window.diag.server.version) || "-"),
      "",
      "### 🔐 认证与清单",
      "- 门户档案：" + (p ? p.id + "（" + p.auth_kind + "）" : "<请填写>"),
      "- 当前支持状态：" + (r ? (r.supported ? "已支持" : "暂不支持") : "未选择地区"),
      "- 端点/路径摘要：" + (p && p.config ? Object.keys(p.config).filter(function (k) { return k !== "area_codes"; }).join(" / ") : "-"),
      "- 区县/区域码数量：" + (p && p.config && Array.isArray(p.config.area_codes) ? p.config.area_codes.length : "-"),
      "- 说明：" + (r && r.notes ? r.notes : "-"),
      "",
      "### 🤖 线路体检",
      "- L1 出口与 DNS：<✅/❌/⚠️/⛔/⚪>",
      "- L2 EDS 入口：<✅/❌/⚠️/⛔/⚪>",
      "- L3 OAuth 鉴权：<✅/❌/⚠️/⛔/⚪>",
      "- L4 频道清单：<✅/❌/⚠️/⛔/⚪>",
      "- L5 实际出流：<✅/❌/⚠️/⛔/⚪>",
      "- L6 EPG 与对齐：<✅/❌/⚠️/⛔/⚪>",
      "- L7 自动刷新：<✅/❌/⚠️/⛔/⚪>",
      "",
      "> 已脱敏：不含账号、密码、MAC、Cookie、Token；请补充实际测试结果后提交到 Issue #4。",
    ].join("\n");
    var done = function () { note(true, "已复制脱敏反馈模板，请在 Issue #4 中粘贴并补充体检结果"); };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(lines).then(done).catch(function () {
        window.prompt("复制以下反馈模板：", lines);
      });
    } else {
      window.prompt("复制以下反馈模板：", lines);
    }
    window.open(feedbackUrl, "_blank", "noopener");
  }
  function updateOperatorData() {
    var btn = el("portalDataUpdate");
    var url = el("portalDataUrl") ? el("portalDataUrl").value.trim() : "";
    if (btn) { btn.disabled = true; btn.textContent = "更新中…"; }
    note(true, url ? "正在从数据源更新运营商数据…" : "正在刷新内置运营商数据…");
    fetch("/api/portal/data/update", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(url ? { url: url } : {}),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "更新失败");
        var d = j.data || {};
        note(true, (d.note || "运营商数据已更新") + "（档案 " + (d.profiles != null ? d.profiles : "-") +
          " / 地区 " + (d.regions != null ? d.regions : "-") + "）");
        return loadPortal(true);
      })
      .catch(function (e) {
        note(false, "更新数据失败：" + e.message + "（已保留更新前数据）");
      })
      .finally(function () {
        if (btn) { btn.disabled = false; btn.textContent = "更新数据"; }
      });
  }

  function loadPortal(preserveFilters) {
    var prev = {
      province: el("opProvince") ? el("opProvince").value : "",
      city: el("opCity") ? el("opCity").value : "",
      operator: el("opOperator") ? el("opOperator").value : "",
    };
    return fetch("/api/portal/profiles", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        profiles = d.profiles || [];
        regions = d.regions || [];
        lines = d.lines || [];
        catalog = d.catalog || [];
        if (Array.isArray(d.operators) && d.operators.length) operators = d.operators;
        if (Array.isArray(d.auth_kinds) && d.auth_kinds.length) authKinds = d.auth_kinds;
        if (d.feedback_url) feedbackUrl = d.feedback_url;
        fillSelect("portalProfileAuthKind", authKinds, function (v) { return v; }, null);
        fillSelect("portalProfileOperator", operators, opLabel, null);
        fillSelect("portalRegionOperator", operators, opLabel, null);
        fillSelect("portalRegionProfile", profiles.map(function (p) { return p.id; }), function (id) { return id; }, null);
        fillSelect("portalLineOperator", operators, opLabel, null);
        fillRelationSelects();
        renderLines();
        syncFilterOptions(preserveFilters ? prev.province : "", preserveFilters ? prev.city : "", preserveFilters ? prev.operator : "");
        var metaEl = el("portalDataMeta");
        if (metaEl) metaEl.textContent = dataMetaText(d.data_meta);
        fetch("/api/portal/load-errors", { cache: "no-store" })
          .then(function (r) { return r.json(); })
          .then(function (e) {
            var errs = (e && e.success && e.data && e.data.errors) || [];
            if (metaEl && errs.length) {
              metaEl.textContent += " · 最近加载错误 " + errs.length + " 条：" + errs[0].message;
            }
          })
          .catch(function () {});
        note(true, "已载入 " + profiles.length + " 个档案 / " + regions.length + " 个地区条目 / " + lines.length + " 条线路绑定");
      })
      .catch(function (e) { note(false, "读取运营商数据失败：" + e.message); });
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
        return loadPortal(true);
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
        return loadPortal(true);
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
        return loadPortal(true);
      })
      .catch(function (e) { note(false, "保存线路失败：" + e.message); });
  }
  function selectedRegion() {
    var prov = el("opProvince") ? el("opProvince").value : "";
    var city = el("opCity") ? el("opCity").value : "";
    var op = el("opOperator") ? el("opOperator").value : "";
    if (!prov || !city || !op) return null;
    return regions.find(function (r) {
      return r.province_code === prov && r.city_code === city && r.operator === op;
    });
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
          return loadPortal(true);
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
          return loadPortal(true);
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
          return loadPortal(true);
        })
        .catch(function (e) { note(false, "删除线路失败：" + e.message); });
    }
  }

  function wirePortal() {
    if (!el("portalReload")) return;
    el("portalReload").addEventListener("click", function () { loadPortal(true); });
    if (el("portalDataUpdate")) el("portalDataUpdate").addEventListener("click", updateOperatorData);
    if (el("portalDataExport")) el("portalDataExport").addEventListener("click", exportOperatorData);
    if (el("portalDataImport")) el("portalDataImport").addEventListener("click", function () {
      if (el("portalDataFile")) { el("portalDataFile").value = ""; el("portalDataFile").click(); }
    });
    if (el("portalDataFile")) el("portalDataFile").addEventListener("change", function () {
      if (this.files && this.files[0]) importOperatorData(this.files[0]);
    });
    if (el("portalFeedback")) el("portalFeedback").addEventListener("click", feedbackToIssue);
    el("portalProfileNew").addEventListener("click", function () { fillProfileEditor(null); });
    el("portalProfileSave").addEventListener("click", saveProfile);
    el("portalProfileCancel").addEventListener("click", function () { el("portalProfileEditor").style.display = "none"; });
    el("portalRegionSave").addEventListener("click", saveRegion);
    el("portalRegionCancel").addEventListener("click", function () { el("portalRegionEditor").style.display = "none"; });
    if (el("portalRegionNew")) el("portalRegionNew").addEventListener("click", function () { fillRegionEditor(null); });
    if (el("opEditRegion")) el("opEditRegion").addEventListener("click", function () {
      var r = selectedRegion();
      if (r) fillRegionEditor(r);
    });
    if (el("opEditProfile")) el("opEditProfile").addEventListener("click", function () {
      var r = selectedRegion();
      if (!r) return;
      var p = profiles.find(function (x) { return x.id === r.profile_id; }) ||
        profiles.find(function (x) { return x.operator === r.operator; });
      if (p) fillProfileEditor(p);
    });
    if (el("portalLinesList")) el("portalLinesList").addEventListener("click", onPortalClick);
    el("portalLineSave").addEventListener("click", saveLine);
    el("portalLineCancel").addEventListener("click", function () { el("portalLineEditor").style.display = "none"; editingLineId = 0; });
    el("portalLineNew").addEventListener("click", function () { fillLineEditor(null); });
    if (el("opReset")) el("opReset").addEventListener("click", function () {
      syncFilterOptions("", "", "");
    });
    ["opProvince", "opCity", "opOperator"].forEach(function (id) {
      if (el(id)) el(id).addEventListener("change", function () {
        syncFilterOptions(el("opProvince").value, el("opCity").value, el("opOperator").value);
      });
    });
    if (el("portalLineOperator")) el("portalLineOperator").addEventListener("change", function () {
      if (el("portalLineEditorLogo")) el("portalLineEditorLogo").innerHTML = opLogo(this.value);
      fillLineCitySelect(el("portalLineProvince").value, this.value, el("portalLineCity").value, el("portalLineLevel").value);
      refreshLineInterfaceSelects(this.value, {});
      syncLineProfileFromRegion(true);
    });
    if (el("portalLineProvince")) el("portalLineProvince").addEventListener("change", function () {
      fillLineCitySelect(this.value, el("portalLineOperator").value, "", el("portalLineLevel").value);
      if (!el("portalLineCity").value) fillLineProfileSelect("");
      syncLineProfileFromRegion(true);
    });
    if (el("portalLineLevel")) el("portalLineLevel").addEventListener("change", function () {
      fillLineCitySelect(el("portalLineProvince").value, el("portalLineOperator").value, el("portalLineCity").value, this.value);
      if (this.value === "province") el("portalLineCity").value = "";
      syncLineProfileFromRegion(true);
    });
    if (el("portalLineCity")) el("portalLineCity").addEventListener("change", function () {
      syncLineProfileFromRegion(true);
    });
    if (el("portalRegionProvince")) el("portalRegionProvince").addEventListener("change", function () {
      var code = this.value;
      var pr = provinceList().find(function (x) { return x.code === code; });
      if (pr && !el("portalRegionProvinceName").value) el("portalRegionProvinceName").value = pr.name;
    });
    document.querySelectorAll('#pane-settings .subtab[data-subtab="net"], [data-subtab-scope="network"] .subtab[data-subtab="net-lines"], [data-subtab-scope="network"] .subtab[data-subtab="net-portal"]').forEach(function (b) {
      b.addEventListener("click", function () { loadPortal(true); });
    });
    window.omniiptvSubtabHooks = window.omniiptvSubtabHooks || {};
    window.omniiptvSubtabHooks["net-portal"] = function () { loadPortal(true); };
    window.omniiptvSubtabHooks["net-lines"] = function () { loadPortal(true); };
    if (window.omniSubtabHooksReady) window.omniSubtabHooksReady();
    loadPortal(false);
  }
  wirePortal();
})();
