// OmniIPTV Engine console page - assembly fragment (top-level scope, after 10).
// 11_iptv.js - Settings sub-tab "IPTV 接口": configure operator portal capture
// endpoints, preview a capture and import the generated M3U into the channel
// library. The backend merges through the very same path as a manual M3U import,
// so existing channels keep their manual metadata and out-of-list channels stay.

(function () {
  "use strict";

  var API = "/api/iptv/interfaces";
  var items = [];
  var editingId = 0;
  var portalProfiles = [];
  var portalRegions = [];
  var portalLines = [];
  var portalCatalogReady = false;
  var pendingPortalSelection = null;

  function portalOpLabel(v) {
    return { telecom: "电信", unicast: "联通", mobile: "移动", cable: "广电", other: "其他" }[v] || v || "";
  }
  function portalProfile(id) {
    for (var i = 0; i < portalProfiles.length; i++) {
      if (portalProfiles[i].id === id) return portalProfiles[i];
    }
    return null;
  }
  function portalAuthKind(id) {
    var p = portalProfile(id);
    return p ? p.auth_kind : (id === "hn" ? "json_inventory_v1" : "eds_oauth_des3");
  }
  // No-account auth kinds: JSON inventory portals (Hunan Changde / mobile no-auth JSON).
  function authKindNeedsCreds(kind) {
    return kind !== "json_inventory_v1" && kind !== "noauth_json";
  }
  function portalRegionKey(r) {
    return r.profile_id + "|" + r.province_code + "|" + r.city_code + "|" + r.operator;
  }
  function portalProvinceList() {
    var seen = {}, out = [];
    portalRegions.forEach(function (r) {
      if (!r.province_code || seen[r.province_code]) return;
      seen[r.province_code] = 1;
      out.push({ code: r.province_code, name: r.province_name || r.province_code });
    });
    return out;
  }
  function portalCitiesFor(prov) {
    var seen = {}, out = [];
    portalRegions.forEach(function (r) {
      if (r.province_code !== prov || seen[r.city_code]) return;
      seen[r.city_code] = 1;
      out.push({ code: r.city_code, name: r.city_name || r.city_code, alias: r.city_alias || "" });
    });
    return out;
  }
  function portalOperatorsFor(prov, city) {
    var seen = {}, out = [];
    portalRegions.forEach(function (r) {
      if (r.province_code !== prov || r.city_code !== city || seen[r.operator]) return;
      seen[r.operator] = 1;
      out.push({
        code: r.operator,
        label: portalOpLabel(r.operator) + (r.supported ? "" : "（暂不支持）"),
        supported: !!r.supported,
      });
    });
    return out;
  }
  function refreshPortalSelectors(prov, city, op) {
    var provSel = el("iptvProvince");
    if (!provSel) return null;
    var provinces = portalProvinceList();
    if (!provinces.length) return null;
    var curProv = prov || provSel.value || "";
    if (!provinces.some(function (p) { return p.code === curProv; })) {
      var def = null;
      portalRegions.forEach(function (r) {
        if (!def && r.profile_id === "gd" && r.operator === "telecom") def = r;
      });
      if (!def) portalRegions.forEach(function (r) { if (!def && r.supported) def = r; });
      curProv = def ? def.province_code : provinces[0].code;
    }
    var provHtml = "";
    provinces.forEach(function (p) {
      provHtml += '<option value="' + esc(p.code) + '">' + esc(p.name) + "</option>";
    });
    provSel.innerHTML = provHtml;
    provSel.value = curProv;

    var cities = portalCitiesFor(curProv);
    var curCity = city || (el("iptvCity") ? el("iptvCity").value : "") || "";
    if (!cities.some(function (c) { return c.code === curCity; })) {
      var preferredCity = curProv === "GD" ? "441900" : "";
      var cityMatch = null;
      if (preferredCity) {
        cities.forEach(function (c) { if (!cityMatch && c.code === preferredCity) cityMatch = c; });
      }
      curCity = cityMatch ? cityMatch.code : (cities.length ? cities[0].code : "");
    }
    var citySel = el("iptvCity");
    if (citySel) {
      var cityHtml = "";
      cities.forEach(function (c) {
        cityHtml += '<option value="' + esc(c.code) + '">' + esc(c.name) + "</option>";
      });
      citySel.innerHTML = cityHtml;
      citySel.value = curCity;
    }

    var ops = portalOperatorsFor(curProv, curCity);
    var curOp = op || (el("iptvOperator") ? el("iptvOperator").value : "") || "";
    if (!ops.some(function (o) { return o.code === curOp; })) {
      var preferredOp = null;
      ops.forEach(function (o) { if (!preferredOp && o.code === "telecom" && o.supported) preferredOp = o; });
      if (!preferredOp) ops.forEach(function (o) { if (!preferredOp && o.supported) preferredOp = o; });
      curOp = preferredOp ? preferredOp.code : (ops.length ? ops[0].code : "");
    }
    var opSel = el("iptvOperator");
    if (opSel) {
      var opHtml = "";
      ops.forEach(function (o) {
        opHtml += '<option value="' + esc(o.code) + '">' + esc(o.label) + "</option>";
      });
      opSel.innerHTML = opHtml;
      opSel.value = curOp;
    }
    return portalSelection();
  }
  function portalSelection() {
    var prov = el("iptvProvince") ? el("iptvProvince").value : "";
    var city = el("iptvCity") ? el("iptvCity").value : "";
    var op = el("iptvOperator") ? el("iptvOperator").value : "";
    for (var i = 0; i < portalRegions.length; i++) {
      var r = portalRegions[i];
      if (r.province_code === prov && r.city_code === city && r.operator === op) {
        return { profile_id: r.profile_id, province_code: r.province_code, city_code: r.city_code, operator: r.operator };
      }
    }
    // Fallback before the catalog has loaded or for legacy saved values.
    var fallbackProfile = "gd";
    if (prov === "HN") fallbackProfile = "hn";
    else if (prov === "SC") fallbackProfile = "sc";
    else if (prov === "HI") fallbackProfile = "hi";
    else if (prov === "SH") fallbackProfile = "sh";
    return {
      profile_id: fallbackProfile,
      province_code: prov || "GD",
      city_code: city || "441900",
      operator: op || "telecom",
    };
  }
  function loadPortalCatalog() {
    return fetch("/api/portal/profiles", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) return;
        var d = j.data || {};
        portalProfiles = d.profiles || [];
        portalRegions = d.regions || [];
        portalLines = d.lines || [];
        portalCatalogReady = true;
        ["iptvLine", "iptvSuppLine"].forEach(function (sid) {
          var lineSel = el(sid);
          if (!lineSel) return;
          var curLine = lineSel.value || "0";
          var lineHtml = '<option value="0">' + (sid === "iptvSuppLine" ? "请选择线路（必选）" : "自动按省市+运营商匹配") + '</option>';
          portalLines.forEach(function (l) {
            lineHtml += '<option value="' + l.id + '">' + esc((l.name || l.line_key || ("线路 #" + l.id)) +
              " · " + l.province_code + "/" + (l.city_code || "全省") + " · " + portalOpLabel(l.operator)) + '</option>';
          });
          lineSel.innerHTML = lineHtml;
          lineSel.value = curLine;
          if (lineSel.value !== curLine) lineSel.value = "0";
        });
        if (pendingPortalSelection) {
          var pending = pendingPortalSelection;
          pendingPortalSelection = null;
          selectPortalFor(pending);
        } else {
          refreshPortalSelectors();
        }
        syncAuthMode();
      })
      .catch(function () { /* keep legacy options when catalog is unavailable */ });
  }
  function selectPortalFor(it) {
    if (!el("iptvProvince")) return;
    if (!portalRegions.length) {
      pendingPortalSelection = it || {};
      return;
    }
    var profile = (it && it.portal_region) || "gd";
    var city = (it && it.city_code) || "";
    var alias = (it && (it.service_region || it.region)) || "";
    var wantOp = (it && it.operator) || "";
    var row = null;
    for (var i = 0; i < portalRegions.length; i++) {
      var r = portalRegions[i];
      if (r.profile_id !== profile) continue;
      if (wantOp && r.operator !== wantOp) continue;
      if (city && (r.city_code === city || r.city_alias === city)) { row = r; break; }
      if (!city && alias && (r.city_code === alias || r.city_alias === alias)) { row = r; break; }
      if (!row) row = r;
    }
    if (!row && wantOp) {
      for (var j = 0; j < portalRegions.length; j++) {
        var r2 = portalRegions[j];
        if (r2.profile_id === profile && r2.operator === wantOp) { row = r2; break; }
      }
    }
    if (!row) row = portalRegions[0];
    refreshPortalSelectors(row.province_code, row.city_code, row.operator);
  }

  function el(id) { return document.getElementById(id); }

  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }

  function result(ok, msg) {
    var r = el("iptvResult");
    if (!r) return;
    r.className = "result " + (ok ? "ok" : "err");
    r.textContent = msg;
    // Keep the shared status banner visible whether the list or the editor is
    // active (it now lives between the two panels, outside the hidden form).
    if (msg && r.offsetParent !== null && typeof r.scrollIntoView === "function") {
      var rect = r.getBoundingClientRect();
      var vh = window.innerHeight || document.documentElement.clientHeight || 0;
      if (vh && (rect.top < 0 || rect.bottom > vh)) {
        r.scrollIntoView({ block: "nearest" });
      }
    }
  }

  function fmtTime(ms) {
    if (!ms) return "从未";
    var d = new Date(Number(ms));
    if (isNaN(d.getTime())) return "未知";
    function p(n) { return (n < 10 ? "0" : "") + n; }
    return d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate()) + " " +
      p(d.getHours()) + ":" + p(d.getMinutes());
  }

  // The scheduler stores whole minutes (0 = manual). Keep the configured minute
  // value visible and add the equivalent duration so 1440 is easy to read.
  function intervalLabel(min) {
    var left = Math.round(Number(min) || 0);
    if (left <= 0) return "仅手动";
    var parts = [];
    if (left >= 1440) {
      parts.push(Math.floor(left / 1440) + " 天");
      left %= 1440;
    }
    if (left >= 60) {
      parts.push(Math.floor(left / 60) + " 小时");
      left %= 60;
    }
    if (left > 0) parts.push(left + " 分钟");
    return parts.join(" ");
  }

  // Mirror the backend scheduler in run_due(): enabled sources with a positive
  // interval are due when last_fetch_at_ms is missing or interval_min has
  // elapsed. The loop polls once a minute, so an elapsed timestamp means
  // "waiting for the next poll", never a promise of an exact second.
  function fetchSchedule(it, nowMs) {
    var interval = Math.max(0, Math.round(Number(it.interval_min) || 0));
    var enabled = it.enabled !== false;
    var last = Number(it.last_fetch_at_ms);
    var hasLast = it.last_fetch_at_ms != null && isFinite(last) && last > 0;
    var frequency = "仅手动";
    if (interval > 0) {
      var duration = intervalLabel(interval);
      frequency = "每 " + interval + " 分钟" +
        (duration === interval + " 分钟" ? "" : "（" + duration + "）");
    }
    var next = "";
    var state = "manual";
    var nextAt = 0;
    if (!enabled) {
      state = "disabled";
      next = "已停用，不会自动抓取";
    } else if (interval <= 0) {
      state = "manual";
      next = "未启用自动抓取";
    } else if (!hasLast) {
      state = "pending";
      next = "等待首次抓取（下一轮调度）";
    } else {
      nextAt = last + interval * 60000;
      if (nextAt <= nowMs) {
        state = "due";
        next = "已到期，等待下一轮调度";
      } else {
        state = "scheduled";
        next = fmtTime(nextAt);
      }
    }
    return {
      frequency: frequency,
      last: hasLast ? fmtTime(last) : "从未",
      next: next,
      state: state,
      nextAt: nextAt
    };
  }

  function blank(v) { return (v == null ? "" : String(v)).trim(); }
  var protectedFields = [];
  function fillProtected(id, value, it) {
    var n = el(id);
    var hidden = protectedFields.indexOf(value) >= 0;
    n.value = hidden ? "" : (it[value] || "");
    n.placeholder = hidden ? "已保护 · 留空保持原值，输入新值覆盖" : "";
  }
  function clipText(s, max) {
    s = blank(s);
    return s.length > max ? s.slice(0, max - 1) + "…" : s;
  }
  function friendlyName(it) {
    var name = blank(it.name);
    if (it.role === "supplement" && it.url &&
        (!name || name === it.url || /^https?:\/\//i.test(name))) {
      try {
        var u = new URL(it.url);
        var seg = u.pathname.split("/").filter(Boolean).pop() || u.hostname;
        try { seg = decodeURIComponent(seg); } catch (e) { /* keep raw path segment */ }
        if (seg) return seg;
      } catch (e) { /* fall back to the stored name or URL */ }
    }
    return name || (it.auth_mode === "eds" ? "运营商来源" : "未命名来源");
  }
  function hostOf(url) {
    try { return new URL(url).hostname || ""; } catch (e) { return ""; }
  }
  function maskAccount(v) {
    var s = blank(v);
    if (!s) return "未填写";
    return s.length <= 4 ? s : s.slice(0, 2) + "••••" + s.slice(-2);
  }
  function maskMac(v) {
    var s = blank(v).toUpperCase();
    if (!s) return "未填写";
    var p = s.split(/[:-]/).filter(Boolean);
    return p.length === 6 ? p[0] + ":••:••:••:••:" + p[5]
      : (s.length > 5 ? "••••" + s.slice(-5) : s);
  }
  function parseImportSummary(text) {
    var s = blank(text);
    if (!s) return null;
    var m = /^import:\s*(\{[\s\S]*\})\s*$/.exec(s);
    var raw = m ? m[1] : (s.charAt(0) === "{" ? s : "");
    if (!raw) return null;
    try {
      var d = JSON.parse(raw);
      return d && typeof d === "object" && !Array.isArray(d) ? d : null;
    } catch (e) { return null; }
  }
  function importMetricList(d) {
    var out = [];
    function push(label, key) {
      if (d[key] != null && d[key] !== "") out.push({ label: label, value: String(d[key]) });
    }
    push("新增频道", "channels_imported");
    push("更新频道", "updated");
    push("处理源地址", "total_urls");
    push("多源频道", "multi_source_channels");
    if (Number(d.deduped_sources) > 0) push("去重源", "deduped_sources");
    if (Number(d.duplicates_removed) > 0) push("移除重复", "duplicates_removed");
    if (Number(d.stale_channels_removed) > 0) push("清理失效频道", "stale_channels_removed");
    if (Number(d.catchup_channels) > 0) push("库内回看频道", "catchup_channels");
    if (Array.isArray(d.errors) && d.errors.length) out.push({ label: "错误", value: d.errors.length + " 项", tone: "danger" });
    return out;
  }
  function num(id, dflt) {
    var v = parseInt(el(id).value, 10);
    return isNaN(v) ? dflt : v;
  }

  function readForm() {
    var role = el("iptvRole").value;
    var name = blank(el("iptvName").value);
    var interval = parseInt(el("iptvInterval").value, 10);
    interval = isNaN(interval) ? 0 : Math.min(10080, Math.max(0, interval));
    if (role === "supplement") {
      // A supplement only needs its M3U URL plus the shared schedule. Region,
      // auth and list-generation fields stay hidden and keep server defaults.
      var supplementBody = {
        role: "supplement",
        name: name,
        url: blank(el("iptvUrl").value),
        auth_mode: "simple",
        interval_min: interval,
        enabled: !!el("iptvEnabled").checked,
        replace_sources: true,
        logo_template: blank(el("iptvSuppLogoTpl") ? el("iptvSuppLogoTpl").value : ""),
        operator: blank(el("iptvSuppOperator") ? el("iptvSuppOperator").value : ""),
        line_id: Number(blank(el("iptvSuppLine") ? el("iptvSuppLine").value : 0)) || 0,
        service_region: blank(el("iptvSuppServiceRegion") ? el("iptvSuppServiceRegion").value : ""),
      };
      if (editingId) {
        supplementBody.id = editingId;
        if (!supplementBody.url && protectedFields.indexOf("url") >= 0) delete supplementBody.url;
      }
      return supplementBody;
    }
    var resultBody = {
      name: blank(el("iptvName").value),
      // Official interfaces only support carrier authentication. Portal-page
      // direct fetch stays as a legacy server-side format, not a UI choice.
      auth_mode: "eds",
      account: blank(el("iptvAccount").value),
      password: el("iptvPassword").value,
      stb_mac: blank(el("iptvStbMac").value),
      stb_sn: blank(el("iptvStbSn") ? el("iptvStbSn").value : ""),
      stb_ip: blank(el("iptvStbIp") ? el("iptvStbIp").value : ""),
      stb_type: blank(el("iptvStbType") ? el("iptvStbType").value : ""),
      stb_authenticator: el("iptvStbAuthenticator") ? el("iptvStbAuthenticator").value : "",
      eds_url: blank(el("iptvEdsUrl").value),
      bind_interface: blank(el("iptvBindInterface").value),
      dns_server: blank(el("iptvDnsServer").value),
      url: blank(el("iptvUrl").value),
      headers: el("iptvHeaders").value,
      encoding: el("iptvEncoding").value,
      timeout_secs: num("iptvTimeout", 30),
      interval_min: interval,
      enabled: !!el("iptvEnabled").checked,
      import_domain: blank(el("iptvDomain").value),
      region: blank(el("iptvRegion").value),
      service_region: blank(el("iptvServiceRegion").value),
      line_id: Number(blank(el("iptvLine") ? el("iptvLine").value : 0)) || 0,
      portal_region: portalSelection().profile_id.toLowerCase(),
      province_code: portalSelection().province_code,
      city_code: portalSelection().city_code,
      operator: portalSelection().operator,
      role: role,
      tvg_id_field: el("iptvTvgField").value,
      group_rule: el("iptvGroupRule").value,
      group_title: blank(el("iptvGroupTitle").value),
      logo_template: blank(el("iptvLogoTpl").value),
      catchup_template: blank(el("iptvCatchupTpl").value),
      seek_name: blank(el("iptvSeekName") ? el("iptvSeekName").value : ""),
      seek_end_name: blank(el("iptvSeekEndName") ? el("iptvSeekEndName").value : ""),
      seek_offset: blank(el("iptvSeekOffset") ? el("iptvSeekOffset").value : ""),
      default_timezone: blank(el("iptvDefaultTz") ? el("iptvDefaultTz").value : ""),
      fcc_server: blank(el("iptvFcc").value),
      label_template: blank(el("iptvLabelTpl").value),
      fps_hd: num("iptvFpsHd", 50),
      fps_sd: num("iptvFpsSd", 25),
      replace_sources: !!el("iptvReplace").checked,
    };
    if (editingId) resultBody.id = editingId;
    ["url", "headers", "account", "stb_mac", "eds_url"].forEach(function (k) {
      if (resultBody[k] === "" && protectedFields.indexOf(k) >= 0) delete resultBody[k];
    });
    if (!resultBody.password) delete resultBody.password;
    return resultBody;
  }

  function syncAuthMode() {
    var supplement = el("iptvRole").value === "supplement";
    var selPortal = portalSelection();
    var profile = portalProfile(selPortal.profile_id);
    var authKindNow = portalAuthKind(selPortal.profile_id);
    var needsCreds = !supplement && authKindNeedsCreds(authKindNow);
    var regionLabel = profile ? profile.name : (selPortal.profile_id === "hn" ? "湖南电信（全省）" : (selPortal.profile_id === "sc" ? "四川电信（全省）" : "广东电信（全省）"));
    if (supplement) el("iptvReplace").checked = true;
    Array.prototype.forEach.call(document.querySelectorAll("[data-iptv-official-only]"), function (n) {
      n.style.display = supplement ? "none" : (n.getAttribute("data-iptv-display") || "");
      // A bare data-iptv-official-only setting has no inline display value;
      // restore CSS-driven display instead of leaving the previous inline style.
      if (!supplement && !n.getAttribute("data-iptv-display")) n.style.display = "";
    });
    // Guangdong's EDS/OAuth profile needs the STB account credentials; the
    // Hunan Changde ZTE/Mango profile uses private-network JSON endpoints with
    // no account handshake, so those fields are hidden there.
    Array.prototype.forEach.call(document.querySelectorAll("[data-iptv-gd-only]"), function (n) {
      n.style.display = needsCreds ? "" : "none";
    });
    Array.prototype.forEach.call(document.querySelectorAll("[data-iptv-simple-only]"), function (n) {
      n.style.display = "none";
    });
    // Supplement-only controls (artwork override) exist for exactly one role.
    Array.prototype.forEach.call(document.querySelectorAll("[data-iptv-supplement-only]"), function (n) {
      n.style.display = supplement ? "" : "none";
    });
    var eds = !supplement;
    var url = el("iptvUrl");
    var urlField = el("iptvUrlField");
    if (urlField) urlField.style.display = supplement ? "" : "none";
    if (url) {
      url.disabled = !supplement;
      url.style.opacity = "1";
      url.placeholder = "http(s)://… 带分组的 M3U 地址";
    }
    var kind = el("iptvAddressKind");
    if (kind) kind.textContent = "M3U 地址";
    var hint = el("iptvAddressHint");
    if (hint) {
      hint.textContent = supplement
        ? "填写带分组的 M3U 地址；补全源清单固定走外部公网拉取，必须选择关联的运营商专网线路，播放时按该线路的专网网卡出网。"
        : (needsCreds
          ? "使用运营商提供的 IPTV 账号、密码与机顶盒 MAC，无需查找门户地址。"
          : (regionLabel + " 使用专网官方接口，无需 IPTV 账号；请填写可访问 IPTV 专网的绑定网卡（如 pppoe-IPTV）。未列出的城市暂不支持，请先自测并反馈到 Issue #4。"));
    }
    var title = el("iptvFormTitle");
    if (title) {
      title.textContent = (editingId ? "编辑" : "新增") +
        (supplement ? "地方补全源" : "运营商来源") + (editingId ? " #" + editingId : "");
    }
    var lede = el("iptvFormLede");
    if (lede) {
      lede.textContent = supplement
        ? "地方补全源清单从外部公网拉取，并必须绑定运营商专网线路：播放时按该线路的组播/单播/FCC 网卡走专网。"
        : (needsCreds
          ? "填写运营商提供的 IPTV 账号、密码与机顶盒 MAC。"
          : (regionLabel + " 走专网官方频道 / EPG / 台标接口，无需账号；绑定网卡需可访问 IPTV 专网。"));
    }
    var authBtn = el("iptvAuthTest");
    if (authBtn) authBtn.textContent = needsCreds ? "测试鉴权" : "测试官方接口";
    ["iptvAccount", "iptvPassword", "iptvStbMac", "iptvStbSn", "iptvStbIp", "iptvStbType", "iptvStbAuthenticator", "iptvEdsUrl", "iptvBindInterface", "iptvDnsServer"].forEach(function (id) {
      var n = el(id);
      if (n) n.style.opacity = needsCreds ? "1" : "0.5";
    });
    var region = el("iptvRegion");
    if (region) {
      region.required = false;
      region.placeholder = "官方清单的出产地，如 DG";
    }
    var replace = el("iptvReplace");
    if (replace) {
      if (supplement) replace.checked = true;
      replace.disabled = supplement;
      replace.title = supplement
        ? "地方补全接口固定按自己的快照替换，不影响官方源"
        : "抓取并导入时，先删掉本接口自己的旧源再合并（单播 accountinfo 会过期，必须替换）";
    }
    updateIntervalPreview();
  }

  // Show the configured minutes together with a readable duration. Keep the
  // same wording as the source cards so the form and the saved schedule agree.
  function updateIntervalPreview() {
    var preview = el("iptvIntervalPreview");
    var input = el("iptvInterval");
    if (!preview || !input) return;
    var minutes = parseInt(input.value, 10);
    if (isNaN(minutes) || minutes < 0 || minutes > 10080) {
      preview.textContent = "请输入 0–10080 分钟";
      preview.classList.add("is-invalid");
      return;
    }
    preview.classList.remove("is-invalid");
    var text = minutes === 0 ? "仅手动抓取" : "≈ " + intervalLabel(minutes);
    if (el("iptvEnabled") && !el("iptvEnabled").checked) text += " · 已停用，不自动抓取";
    preview.textContent = text;
  }

  function fillForm(it) {
    editingId = it.id || 0;
    el("iptvName").value = it.name || "";
    var legacySimple = it.role !== "supplement" && it.auth_mode === "simple";
    var legacyNote = el("iptvLegacyNote");
    if (legacyNote) legacyNote.style.display = legacySimple ? "block" : "none";
    // Server-side legacy simple stays readable; editing official interfaces
    // always submits carrier authentication (see readForm).
    protectedFields = Array.isArray(it.redacted_fields) ? it.redacted_fields : [];
    fillProtected("iptvAccount", "account", it);
    el("iptvPassword").value = "";
    el("iptvPassword").placeholder = it.id && it.has_password
      ? "IPTV 密码（留空 = 保持已存）"
      : "IPTV 密码";
    fillProtected("iptvStbMac", "stb_mac", it);
    if (el("iptvStbSn")) fillProtected("iptvStbSn", "stb_sn", it);
    if (el("iptvStbIp")) el("iptvStbIp").value = it.stb_ip || "";
    if (el("iptvStbType")) el("iptvStbType").value = it.stb_type || "";
    if (el("iptvStbAuthenticator")) fillProtected("iptvStbAuthenticator", "stb_authenticator", it);
    fillProtected("iptvEdsUrl", "eds_url", it);
    el("iptvBindInterface").value = it.bind_interface || "";
    el("iptvDnsServer").value = it.dns_server || "";
    fillProtected("iptvUrl", "url", it);
    fillProtected("iptvHeaders", "headers", it);
    el("iptvEncoding").value = it.encoding || "auto";
    el("iptvTimeout").value = it.timeout_secs || 30;
    el("iptvInterval").value = it.interval_min || 0;
    el("iptvEnabled").checked = it.enabled !== false;
    el("iptvDomain").value = it.import_domain || "";
    if (el("iptvProvince")) selectPortalFor(it);
    if (el("iptvLine")) el("iptvLine").value = String(it.line_id || 0);
    el("iptvRegion").value = it.region || "";
    if (el("iptvServiceRegion")) el("iptvServiceRegion").value = it.service_region || "";
    if (el("iptvSuppOperator")) el("iptvSuppOperator").value = it.operator || "";
    if (el("iptvSuppLine")) el("iptvSuppLine").value = String(it.line_id || 0);
    if (el("iptvSuppServiceRegion")) el("iptvSuppServiceRegion").value = it.service_region || "";
    el("iptvRole").value = it.role === "supplement" ? "supplement" : "official";
    el("iptvTvgField").value = it.tvg_id_field || "auto";
    el("iptvGroupRule").value = it.group_rule || "auto";
    el("iptvGroupTitle").value = it.group_title || "";
    el("iptvLogoTpl").value = it.logo_template || "";
    if (el("iptvSuppLogoTpl")) el("iptvSuppLogoTpl").value = it.logo_template || "";
    el("iptvCatchupTpl").value = it.catchup_template || "";
    if (el("iptvSeekName")) el("iptvSeekName").value = it.seek_name || "";
    if (el("iptvSeekEndName")) el("iptvSeekEndName").value = it.seek_end_name || "";
    if (el("iptvSeekOffset")) el("iptvSeekOffset").value = it.seek_offset || "";
    if (el("iptvDefaultTz")) el("iptvDefaultTz").value = it.default_timezone || "";
    el("iptvFcc").value = it.fcc_server || "";
    el("iptvLabelTpl").value = it.label_template || "";
    el("iptvFpsHd").value = it.fps_hd || 50;
    el("iptvFpsSd").value = it.fps_sd || 25;
    el("iptvReplace").checked = it.replace_sources !== false;
    syncAuthMode();
  }

  // Placeholder examples are generated on every form (re)fill. They must never
  // be a real subscriber's account or set-top-box MAC: the placeholder is a
  // format hint only, so we mint a random 12-digit account and a random
  // locally-administered MAC each time.
  function randomAccountExample() {
    var s = "0";
    for (var i = 0; i < 11; i++) s += String(Math.floor(Math.random() * 10));
    return s;
  }
  function randomMacExample() {
    var parts = ["02"];
    for (var i = 1; i < 6; i++) {
      parts.push(("0" + Math.floor(Math.random() * 256).toString(16).toUpperCase()).slice(-2));
    }
    return parts.join(":");
  }
  function refreshPlaceholders() {
    var acc = el("iptvAccount");
    if (acc) acc.placeholder = "示例 " + randomAccountExample();
    var mac = el("iptvStbMac");
    if (mac) mac.placeholder = "示例 " + randomMacExample();
  }

  function showFormPanel() {
    var panel = el("iptvFormPanel");
    if (panel) panel.style.display = "";
    if (panel) panel.scrollIntoView({ block: "start" });
  }
  function hideFormPanel() {
    var panel = el("iptvFormPanel");
    if (panel) panel.style.display = "none";
    editingId = 0;
  }
  function resetForm() {
    fillForm({});
    // New sources start disabled; operators enable them explicitly after saving.
    el("iptvEnabled").checked = false;
    refreshPlaceholders();
  }
  function openNewForm() {
    editingId = 0;
    resetForm();
    if (el("iptvResult")) { el("iptvResult").className = "result"; el("iptvResult").textContent = ""; }
    showFormPanel();
  }

  function renderList() {
    var box = el("iptvList");
    var empty = el("iptvEmpty");
    var count = el("iptvCount");
    if (!box) return;
    if (!items.length) {
      box.innerHTML = "";
      if (count) count.textContent = "";
      if (empty) empty.style.display = "block";
      return;
    }
    if (empty) empty.style.display = "none";
    var enabledCount = items.filter(function (x) { return x.enabled !== false; }).length;
    if (count) count.textContent = items.length + " 个来源" + (enabledCount !== items.length ? " · " + enabledCount + " 个启用" : "");
    var html = "";
    items.forEach(function (it) {
      var isSupplement = it.role === "supplement";
      var isEds = !isSupplement && it.auth_mode === "eds";
      var legacyOfficial = !isSupplement && it.auth_mode !== "eds";
      var itProfile = portalProfile(it.portal_region);
      var needsCreds = isEds && portalAuthKind(it.portal_region) === "eds_oauth_des3";
      var regionLabel = itProfile ? itProfile.name : (it.portal_region === "hn" ? "湖南电信（全省）" : (it.portal_region === "sc" ? "四川电信（全省）" : "广东电信（全省）"));
      if (itProfile && it.city_code) regionLabel += " · 城市 " + (it.city_code);
      var displayName = friendlyName(it);
      var roleChip = '<span class="iptv-chip is-role">' + (isSupplement ? "地方补全源" : "官方源") + "</span>";
      var authChip = isSupplement
        ? '<span class="iptv-chip is-plain">M3U 补全</span>'
        : (isEds ? '<span class="iptv-chip is-ok">' + (needsCreds ? "运营商鉴权" : "官方专网") + '</span>'
                 : '<span class="iptv-chip is-warn">旧版直连</span>');
      var boundLine = null;
      if (isSupplement) {
        for (var li = 0; li < portalLines.length; li++) {
          if (portalLines[li].id === it.line_id) { boundLine = portalLines[li]; break; }
        }
      }
      var subline;
      if (isSupplement) {
        var host = hostOf(it.url);
        var lineShort = boundLine ? (boundLine.name || boundLine.line_key || ("线路 #" + boundLine.id)) : "";
        subline = "M3U 补全 · 外部公网拉取" +
          (lineShort ? " · 播放走 " + esc(lineShort) + " 专网" : " · 未绑定线路") +
          (host ? " · 来自 " + esc(host) : "");
      } else if (isEds) {
        subline = !needsCreds
          ? "运营商地区 " + regionLabel + " · 专网官方接口（无需账号）" +
            (blank(it.bind_interface) ? " · 网卡 " + esc(it.bind_interface) : "")
          : "IPTV 账号 " + esc(maskAccount(it.account)) + " · 机顶盒 MAC " + esc(maskMac(it.stb_mac));
      } else {
        subline = "当前保存的是旧版直连数据，编辑保存后将切换为运营商鉴权";
      }
      var statusClass = it.last_fetch_ok === true ? "is-ok"
        : (it.last_fetch_ok === false ? "is-err" : "is-idle");
      var statusText = it.last_fetch_ok == null ? "尚未抓取"
        : (it.last_fetch_ok ? "最近抓取成功" : "最近抓取失败");
      var statusMeta = "";
      if (it.last_fetch_ok != null) {
        if (it.last_fetch_channels != null) statusMeta += " · " + it.last_fetch_channels + " 个频道";
      }
      var statusTitle = it.last_fetch_ok === false && it.last_fetch_error
        ? ' title="' + esc(clipText(it.last_fetch_error, 180)) + '"' : "";
      var schedule = fetchSchedule(it, Date.now());
      var nextTitle = "依据实际调度规则：按上次抓取时间加抓取间隔计算；后台每分钟检查一次到期任务。";
      var scheduleHtml = '<div class="iptv-schedule" data-schedule-state="' + schedule.state + '"' +
        (schedule.nextAt ? ' data-next-at-ms="' + schedule.nextAt + '"' : "") + ">" +
        '<div class="iptv-schedule-item" data-schedule="frequency">' +
          '<span class="iptv-schedule-label">抓取频率</span>' +
          '<span class="iptv-schedule-value' + (schedule.state === "manual" ? " is-muted" : "") + '">' +
            esc(schedule.frequency) + "</span></div>" +
        '<div class="iptv-schedule-item" data-schedule="last">' +
          '<span class="iptv-schedule-label">上次抓取</span>' +
          '<span class="iptv-schedule-value' + (schedule.last === "从未" ? " is-muted" : "") + '">' +
            esc(schedule.last) + "</span></div>" +
        '<div class="iptv-schedule-item" data-schedule="next">' +
          '<span class="iptv-schedule-label">下次抓取</span>' +
          '<span class="iptv-schedule-value' + (schedule.state === "scheduled" ? "" : " is-muted") +
            '" title="' + esc(nextTitle) + '">' + esc(schedule.next) + "</span></div>" +
      "</div>";

      var facts = [];
      function fact(label, value, cls) {
        var v = blank(value);
        if (v) facts.push({ label: label, value: v, cls: cls || "" });
      }
      if (isSupplement) {
        fact("接入方式", "M3U 地方补全");
        if (boundLine) {
          fact("关联线路", (boundLine.name || boundLine.line_key || ("线路 #" + boundLine.id)) +
            " · " + portalOpLabel(boundLine.operator));
          var playNics = [];
          [boundLine.multicast_interface || boundLine.interface,
           boundLine.unicast_interface || boundLine.interface,
           boundLine.fcc_interface || boundLine.interface].forEach(function (n) {
            if (blank(n) && playNics.indexOf(n) < 0) playNics.push(n);
          });
          fact("播放网络", playNics.length ? playNics.join(" / ") + "（专网）" : "未配置播放网卡");
        } else {
          fact("关联线路", "未绑定线路（请编辑选择线路）", "is-warn");
        }
        fact("拉取网络", "外部公网（默认路由）");
        fact("M3U 地址", it.url, "is-code");
        if (blank(it.service_region) || blank(it.region)) fact("服务地区", it.service_region || it.region);
      } else {
        fact("接入方式", isEds
          ? (needsCreds ? "运营商鉴权（EDS / OAuth）" : "运营商官方（专网 JSON 门户）")
          : "旧版直连（兼容保留）");
        fact("运营商地区", regionLabel);
        if (needsCreds) {
          fact("IPTV 账号", blank(it.account) || "未填写");
          fact("机顶盒 MAC", blank(it.stb_mac) || "未填写");
        }
        if (needsCreds) fact("EDS 地址", blank(it.eds_url) || "默认地址");
        if (blank(it.bind_interface)) fact("绑定网卡", it.bind_interface);
        if (blank(it.dns_server)) fact("DNS 服务器", it.dns_server);
        if (blank(it.import_domain)) fact("导入域", it.import_domain);
        fact("来源地区", it.region || "全局");
        fact("服务地区", it.service_region || it.region || "全局");
        fact("抓取周期", schedule.frequency === "仅手动" ? "仅手动抓取" : schedule.frequency);
        fact("导入策略", it.replace_sources === false ? "追加源" : "替换旧源");
        fact("分组规则", it.group_rule === "fixed"
          ? "固定分组：" + (it.group_title || "未填写") : "按频道名自动归类");
        if (it.effective_fcc_server) {
          fact("FCC 服务器", it.effective_fcc_server +
            (it.fcc_server_source === "official" ? "（跟随官方源）"
              : (it.fcc_server_source === "portal" ? "（门户公告自动更新）" : "")));
        }
      }
      fact("最近尝试", fmtTime(it.last_fetch_at_ms));
      if (it.last_success_at_ms != null) {
        fact("上次成功应用", fmtTime(it.last_success_at_ms) + " · " + (it.last_success_channels || 0) + " 个频道");
      } else if (!isSupplement) {
        fact("上次成功应用", "尚无成功记录");
      }
      var factsHtml = facts.map(function (f) {
        return '<div class="iptv-fact"><dt>' + esc(f.label) + '</dt><dd' +
          (f.cls ? ' class="' + f.cls + '"' : "") + ">" + esc(f.value) + "</dd></div>";
      }).join("");

      var summaryRaw = blank(it.last_fetch_summary);
      var importData = parseImportSummary(summaryRaw);
      var metrics = importData ? importMetricList(importData) : [];
      var metricsHtml = "";
      if (metrics.length) {
        metricsHtml = '<div class="iptv-detail-block"><div class="iptv-detail-label">最近导入摘要</div>' +
          '<div class="iptv-metrics">' + metrics.map(function (m) {
            return '<div class="iptv-metric' + (m.tone === "danger" ? " is-danger" : "") + '">' +
              '<span class="iptv-metric-label">' + esc(m.label) + '</span>' +
              '<span class="iptv-metric-value">' + esc(m.value) + "</span></div>";
          }).join("") + "</div></div>";
      } else if (summaryRaw) {
        metricsHtml = '<div class="iptv-detail-block"><div class="iptv-detail-label">最近导入摘要</div>' +
          '<p class="iptv-detail-text">' + esc(clipText(summaryRaw, 400)) + "</p></div>";
      }
      var errorHtml = it.last_fetch_error
        ? '<div class="iptv-notice is-danger"><b>最近抓取失败</b><span>' +
          esc(clipText(it.last_fetch_error, 600)) + "</span></div>" : "";
      var legacyNotice = legacyOfficial
        ? '<p class="iptv-card-warn">旧版直连已停止作为官方源抓取方式。点“编辑”补全 IPTV 账号、密码和机顶盒 MAC 后保存，即可切换为运营商鉴权。</p>'
        : "";

      html += '<article class="iptv-card' + (it.enabled === false ? " is-disabled" : "") +
        (legacyOfficial ? " is-legacy" : "") + '" data-iptv-id="' + esc(it.id) + '">' +
        '<div class="iptv-card-top">' +
          '<div class="iptv-card-main">' +
            '<span class="iptv-source-mark' + (isSupplement ? " is-supplement" : "") + '" aria-hidden="true">' +
              (isSupplement ? "补" : "官") + "</span>" +
            '<div class="iptv-card-copy">' +
              '<div class="iptv-card-name-row">' +
                '<h4 class="iptv-card-name" title="' + esc(displayName) + '">' + esc(displayName) + "</h4>" +
                roleChip + authChip +
                (it.enabled === false ? '<span class="iptv-chip is-muted">已停用</span>' : "") +
              "</div>" +
              '<p class="iptv-card-sub">' + subline + "</p>" +
              '<div class="iptv-card-status ' + statusClass + '"' + statusTitle + ">" +
                '<span class="iptv-status-dot ' + statusClass + '"></span>' +
                "<span>" + statusText + esc(statusMeta) + "</span>" +
              "</div>" +
            "</div>" +
          "</div>" +
          '<div class="iptv-card-actions">' +
            '<button type="button" class="iptv-fetch" data-iptv-act="fetch" data-id="' + esc(it.id) + '">抓取并导入</button>' +
            '<button type="button" data-iptv-act="preview" data-id="' + esc(it.id) + '">预览</button>' +
            '<button type="button" data-iptv-act="edit" data-id="' + esc(it.id) + '">编辑</button>' +
            '<button type="button" class="danger" data-iptv-act="del" data-id="' + esc(it.id) + '">删除</button>' +
          "</div>" +
        "</div>" +
        scheduleHtml +
        legacyNotice +
        '<details class="iptv-card-details">' +
          '<summary><span>配置与导入记录</span><span class="iptv-fold-caret" aria-hidden="true">▾</span></summary>' +
          '<div class="iptv-card-detail-body">' + errorHtml + metricsHtml +
            '<div class="iptv-detail-block"><div class="iptv-detail-label">来源配置</div>' +
              '<dl class="iptv-facts">' + factsHtml + "</dl></div>" +
          "</div>" +
        "</details>" +
        "</article>";
    });
    box.innerHTML = html;
  }

  function load() {
    fetch(API, { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        items = (j.data && j.data.interfaces) || [];
        renderList();
      })
      .catch(function (e) { result(false, "读取接口列表失败：" + e.message); });
  }

  function describe(j) {
    var d = j.data || {};
    var out = ["编码 " + (d.codec || "?") + " · 频道 " + (d.channels || 0) + " 个"];
    if (d.base_url) out.push("门户 " + d.base_url);
    if (d.final_url && d.final_url !== d.url) out.push("实际请求 " + d.final_url);
    if (d.fcc_server) {
      var fccSrc = {
        manual: "手填",
        portal: "官方公告/清单（自动更新）",
        derived: "由媒体服务器推导",
        official: "跟随官方源"
      }[d.fcc_server_source] || "";
      out.push("FCC " + d.fcc_server + (fccSrc ? "（" + fccSrc + "）" : ""));
    }
    if (d.replace === true) out.push("替换旧源" + (d.domain ? "（域 " + d.domain + "）" : ""));
    if (d.catchup_preview) {
      var cp = d.catchup_preview;
      out.push("回看 → " + (cp.exported || cp.template || "-") +
        (cp.days ? "（窗口 " + cp.days + " 天）" : "") +
        (cp.upstream && cp.upstream !== cp.exported ? " · 上游 " + cp.upstream : ""));
    }
    if (d.import) out.push("导入结果 " + JSON.stringify(d.import));
    else out.push("仅预览，未写入频道库");
    return out.join(" · ");
  }

  function authTest() {
    var body = readForm();
    var authKindNow = portalAuthKind(body.portal_region);
    var needsCreds = authKindNeedsCreds(authKindNow);
    if (body.auth_mode !== "eds") {
      result(false, "运营商来源才需要测试鉴权；地方补全源直接填写 M3U 地址即可");
      return;
    }
    if (needsCreds) {
      if (!body.account && !(editingId && protectedFields.indexOf("account") >= 0) ||
          !body.stb_mac && !(editingId && protectedFields.indexOf("stb_mac") >= 0)) {
        result(false, "请先填写 IPTV 账号与机顶盒 MAC");
        return;
      }
    }
    var testHint = !needsCreds
      ? "官方接口测试中…（频道清单 → EPG 试抓 → 官方台标）"
      : (authKindNow === "hwctc_3des"
        ? "鉴权测试中…（HWCTC authLogin → EncryptToken → Authenticator → 频道清单）"
        : (authKindNow === "portal_login"
          ? "鉴权测试中…（门户登录 → 会话/令牌 → 频道清单）"
          : "鉴权测试中…（EDS 跳转 → OAuth authorize → EncryToken → getchannellistHWCTC）"));
    result(true, testHint);
    fetch(API + "/auth-test", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "测试失败");
        var d = j.data || {};
        var parts = [
          d.ok ? "测试成功" : "测试失败",
          "耗时 " + (d.elapsed_ms || 0) + " ms",
          "频道 " + (d.channels || 0) + " 个",
        ];
        if (d.base_url) parts.push("门户 " + d.base_url);
        if (d.codec) parts.push("编码 " + d.codec);
        if (!needsCreds) {
          if (d.epg_items != null) parts.push("EPG 试抓 " + d.epg_items + " 条 / " + (d.epg_days || 0) + " 天");
          parts.push("官方台标 " + (d.logo_ok ? "可达" : "不可达"));
        }
        if (d.sample && d.sample.length) {
          parts.push("示例 " + d.sample.slice(0, 4).map(function (x) {
            return x && typeof x === "object" ? (x.name || x.channel_id || "") : x;
          }).join(" / "));
        }
        if (d.notes && d.notes.length) parts.push("链路 " + d.notes.join(" → "));
        result(!!d.ok, parts.join(" · "));
      })
      .catch(function (e) { result(false, (needsCreds ? "鉴权失败：" : "官方接口测试失败：") + e.message); });
  }

  function save() {
    var body = readForm();
    if (body.role === "supplement") {
      if (body.auth_mode !== "simple") { result(false, "地方补全源只支持直接抓取 M3U"); return; }
      if (!body.line_id) { result(false, "请选择关联线路：补全源必须绑定运营商专网线路"); return; }
      body.replace_sources = true;
    }
    if (body.auth_mode === "eds") {
      // The Hunan Changde profile needs no account handshake; Guangdong keeps
      // the existing EDS/OAuth credential requirements unchanged.
      var kind = portalAuthKind(body.portal_region);
      if (authKindNeedsCreds(kind)) {
        if (!body.account && !(editingId && protectedFields.indexOf("account") >= 0)) { result(false, "运营商鉴权需要填写 IPTV 账号"); return; }
        if (!body.stb_mac && !(editingId && protectedFields.indexOf("stb_mac") >= 0)) { result(false, "运营商鉴权需要填写机顶盒 MAC"); return; }
      }
      if (kind === "eds_oauth_des3") {
        if (!editingId && !body.password) {
          result(false, "首次创建需要填写 IPTV 密码（之后留空 = 保持已存）");
          return;
        }
      } else if (kind === "zte_iptvepg_des") {
        if (!editingId && !body.password) { result(false, "海南电信首次创建需要填写 IPTV 密码（6 位）"); return; }
        if (!body.stb_authenticator && !(editingId && protectedFields.indexOf("stb_authenticator") >= 0)) { result(false, "海南电信需要填写 Authenticator"); return; }
      } else if (kind === "zte_sh_smg") {
        if (!body.stb_sn && !(editingId && protectedFields.indexOf("stb_sn") >= 0)) { result(false, "上海电信需要填写机顶盒 SN"); return; }
        if (!body.stb_ip) { result(false, "上海电信需要填写机顶盒专网 IP"); return; }
      } else if (kind === "hwctc_3des") {
        if (!body.stb_sn && !(editingId && protectedFields.indexOf("stb_sn") >= 0)) { result(false, "HWCTC 需要填写机顶盒 STBID（SN）"); return; }
      }
    } else if (!body.url) {
      result(false, body.role === "supplement" ? "请填写地方补全 M3U 地址" : "请填写运营商提供的 IPTV 认证信息");
      return;
    }
    if (body.group_rule === "fixed" && !body.group_title) {
      result(false, "分组 fixed 时必须填写固定的分组名");
      return;
    }
    var editing = editingId;
    result(true, editing ? "保存中…" : "创建中…");
    fetch(editing ? API + "/" + editing : API, {
      method: editing ? "PATCH" : "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        hideFormPanel();
        load();
      })
      .catch(function (e) { result(false, "保存失败：" + e.message); });
  }

  function previewDraft(body) {
    result(true, "抓取中…");
    fetch(API + "/preview", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body || readForm()),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "抓取失败");
        result(true, describe(j));
        var pre = ((j.data && j.data.preview) || []).slice(0, 5).map(function (row) {
          var tags = (row.source_tags || []).join(" / ");
          return row.name + "（" + (row.quality || "?") + (tags ? "：" + tags : "") + "）← " +
            (row.sources && row.sources.length ? row.sources.join(" | ") : "");
        });
        if (pre.length) result(true, describe(j) + " · 示例：" + pre.join(" · "));
        // The raw M3U is what the channel library / player will actually see;
        // show it verbatim so it can be inspected, copied or downloaded.
        var raw = (j.data && j.data.m3u_text) || "";
        if (raw && window.omniRawPreview) {
          window.omniRawPreview("抓取预览 · 生成的原始 M3U", raw, "iptv-capture.m3u");
          result(true, describe(j) + " · 原始 M3U 已在预览窗口显示（可复制/下载）");
        }
      })
      .catch(function (e) { result(false, "抓取失败：" + e.message); });
  }

  function fetchOne(id, apply) {
    result(true, apply ? "抓取并导入中…" : "抓取中…");
    fetch(API + "/" + id + "/fetch?apply=" + (apply ? "1" : "0"), { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "抓取失败");
        result(true, describe(j));
        load();
      })
      .catch(function (e) { result(false, "抓取失败：" + e.message); });
  }

  function remove(id) {
    var it = null;
    items.forEach(function (x) { if (x.id === id) it = x; });
    var label = it ? friendlyName(it) : ("#" + id);
    if (!window.confirm("删除来源「" + label + "」？只撤下这个来源自己的源，共享频道会保留其他来源。")) return;
    fetch(API + "/" + id, { method: "DELETE" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "删除失败");
        result(true, "已删除来源 #" + id);
        if (editingId === id) hideFormPanel();
        load();
      })
      .catch(function (e) { result(false, "删除失败：" + e.message); });
  }

  function edit(id) {
    var it = null;
    items.forEach(function (x) { if (x.id === id) it = x; });
    if (!it) return;
    fillForm(it);
    showFormPanel();
    result(true, "已载入来源 #" + id + "：点“保存来源”写回修改，或点“预览抓取”按当前表单预览。");
  }

  function onListClick(ev) {
    var btn = ev.target && ev.target.closest ? ev.target.closest("button[data-iptv-act]") : null;
    if (!btn) return;
    var id = parseInt(btn.getAttribute("data-id"), 10) || 0;
    var act = btn.getAttribute("data-iptv-act");
    if (act === "fetch") fetchOne(id, true);
    else if (act === "preview") fetchOne(id, false);
    else if (act === "edit") edit(id);
    else if (act === "del") remove(id);
  }

  function wire() {
    if (!el("iptvSave")) return; // pane absent (older asset bundle)
    el("iptvSave").addEventListener("click", save);
    el("iptvPreview").addEventListener("click", function () { previewDraft(null); });
    el("iptvCancelEdit").addEventListener("click", hideFormPanel);
    if (el("iptvNew")) el("iptvNew").addEventListener("click", openNewForm);
    el("iptvReload").addEventListener("click", load);
    el("iptvList").addEventListener("click", onListClick);
    if (el("iptvAuthTest")) el("iptvAuthTest").addEventListener("click", authTest);
    if (el("iptvRole")) el("iptvRole").addEventListener("change", syncAuthMode);
    if (el("iptvProvince")) el("iptvProvince").addEventListener("change", function () {
      refreshPortalSelectors(this.value, "", "");
      syncAuthMode();
    });
    if (el("iptvCity")) el("iptvCity").addEventListener("change", function () {
      refreshPortalSelectors(el("iptvProvince").value, this.value, "");
      syncAuthMode();
    });
    if (el("iptvOperator")) el("iptvOperator").addEventListener("change", syncAuthMode);
    if (el("iptvLine")) el("iptvLine").addEventListener("change", function () {
      var id = Number(this.value) || 0;
      var line = portalLines.find(function (l) { return l.id === id; });
      if (line && el("iptvProvince")) {
        selectPortalFor({ portal_region: line.profile_id || "gd", city_code: line.city_code, service_region: "" });
      }
      syncAuthMode();
    });
    if (el("iptvSuppLine")) el("iptvSuppLine").addEventListener("change", function () {
      var id = Number(this.value) || 0;
      var line = portalLines.find(function (l) { return l.id === id; });
      if (line && el("iptvSuppOperator")) el("iptvSuppOperator").value = line.operator || "";
    });
    el("iptvGroupRule").addEventListener("change", function () {
      var fixed = el("iptvGroupRule").value === "fixed";
      el("iptvGroupTitle").style.opacity = fixed ? "1" : "0.5";
    });
    if (el("iptvInterval")) el("iptvInterval").addEventListener("input", updateIntervalPreview);
    if (el("iptvEnabled")) el("iptvEnabled").addEventListener("change", updateIntervalPreview);
    loadPortalCatalog().then(function () {
      syncAuthMode();
      updateIntervalPreview();
    });
  }

  wire();
  refreshPlaceholders();
  window.omniiptvSubtabHooks = window.omniiptvSubtabHooks || {};
  window.omniiptvSubtabHooks.iptv = load;
  // The IPTV sub-tab may already be the restored one, in which case 00_core's
  // boot pass ran before this hook existed; run it now so the form is filled.
  if (window.omniSubtabHooksReady) window.omniSubtabHooksReady();
})();
