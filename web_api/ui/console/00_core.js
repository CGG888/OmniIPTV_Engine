// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 00_core.js - Shared state/helpers, connection dot, URL-hash tab router, overview & diag polling (IIFE opens here).

(function () {
  "use strict";
  var $ = function (id) { return document.getElementById(id); };
  // Single source of operator labels (legacy + v3 codes) shared by all console fragments.
  var OPERATOR_LABELS = { telecom: "电信", ctcc: "电信", mobile: "移动", cmcc: "移动", unicast: "联通", unicom: "联通", cucc: "联通", cable: "广电", cbn: "广电", other: "其他" };
  function operatorLabel(code, label) {
    if (label) return label;
    var k = String(code || "").trim().toLowerCase();
    return OPERATOR_LABELS[k] || "";
  }
  // 09+ fragments are concatenated after 08_boot closes this IIFE, so expose
  // the helper on window for those fragments (e.g. 11_iptv.js).
  window.operatorLabel = operatorLabel;
  var diag = null;
  var timer = null;
  var diagBusy = false; // in-flight guard: never stack a /api/diag poll

  function esc(s) {
    return String(s).replace(/[&<>"']/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    });
  }
  function fmtDur(s) {
    s = Math.max(0, Math.floor(s));
    var d = Math.floor(s / 86400), h = Math.floor(s % 86400 / 3600), m = Math.floor(s % 3600 / 60);
    if (d > 0) return d + "天 " + h + "小时";
    if (h > 0) return h + "小时 " + m + "分";
    return m + "分";
  }
  function healthBadge(h) {
    // health metadata is never actually maintained at runtime — drop the
    // always-true "Healthy" marker; only real signals (play / data verdicts)
    // are shown.
    if (h === "healthy") return "";
    if (h === "failed") return '<span class="badge b-red">Failed</span>';
    if (h && typeof h.degraded === "number")
      return '<span class="badge b-amber">Degraded ' + (h.degraded * 100).toFixed(1) + "%</span>";
    return "";
  }
  // Play-result badge: reflects the LAST actual play attempt from the console
  // (persisted in DB). Real playback is the only trustworthy signal.
  function fmtClock(ms) {
    if (!ms) return "";
    var d = new Date(ms);
    return ("0" + d.getHours()).slice(-2) + ":" + ("0" + d.getMinutes()).slice(-2);
  }
  function playBadge(st) {
    if (!st) return '<span class="badge b-gray">未播放</span>';
    if (st.ok) return '<span class="badge b-green" title="最近一次播放成功">正常 · ' +
      fmtClock(st.at_ms) + "</span>";
    return '<span class="badge b-red" title="' + esc(st.err || "播放失败") + '">播放失败 ' +
      fmtClock(st.at_ms) + "</span>";
  }
  // Server-persisted no-data/stalled verdict (single authority). Shows while
  // the group is live too, so a red 无数据 appears as soon as the watchdog
  // records it (≈6 s) rather than relying on a client-side guess.
  function dataHistBadge(st) {
    if (!st) return "";
    if (st.state !== "nodata" && st.state !== "stalled") return "";
    var red = st.state === "nodata";
    var lbl = red ? "无数据" : "停滞";
    var t = st.at_ms ? fmtClock(st.at_ms) : "";
    return ' <span class="badge ' + (red ? "b-red" : "b-amber") + '" title="' + lbl +
      " " + t + '（服务端判定，已落盘）">' + lbl + " " + t + "</span>";
  }

  function setConn(ok) {
    var dot = $("connDot");
    dot.classList.toggle("ok", !!ok);
    $("connTxt").textContent = ok ? "已连接" : "引擎不可达";
  }

  // ---------- tabs (URL-hash state: refresh / deep-link / back restore the tab) ----------
  var TAB_NAMES = ["overview", "channels", "epg", "interfaces", "settings"];
  // Legacy deep links: the standalone M3U 导入 tab was folded into 频道管理.
  var TAB_ALIAS = { "import": "channels" };
  var booted = false;

  function readActiveTab() {
    var h = (location.hash || "").replace(/^#\/?/, "");
    if (TAB_ALIAS[h]) h = TAB_ALIAS[h];
    return TAB_NAMES.indexOf(h) >= 0 ? h : "";
  }
  function isPaneActive(name) {
    var p = $("pane-" + name);
    return !!p && p.classList.contains("active");
  }
  function activateTab(name) {
    if (TAB_NAMES.indexOf(name) < 0) name = "overview";
    var tabs = document.querySelectorAll(".tab");
    tabs.forEach(function (x) { x.classList.toggle("active", x.dataset.tab === name); });
    var panes = document.querySelectorAll(".pane");
    panes.forEach(function (p) { p.classList.toggle("active", p.id === "pane-" + name); });
    // Lazy-load the pane just shown; every pane refreshes only while visible.
    if (name === "channels") renderChannels();
    if (name === "settings") loadSettingsUI();
    if (name === "epg") renderEpgUI();
    if (name === "interfaces") renderInterfacesUI();
    if (name === "overview" && booted) loadDiag();
  }
  var tabs = document.querySelectorAll(".tab");
  tabs.forEach(function (t) {
    t.addEventListener("click", function () {
      var name = t.dataset.tab;
      activateTab(name);
      // Keep the fragment in the URL (no history spam) so a browser refresh or
      // a copied link reopens the same tab instead of always landing on 总览.
      try { history.replaceState(null, "", "#" + name); }
      catch (e) { location.hash = name; }
    });
  });

  // ---------- in-pane sub-tabs ----------
  // #pane-settings (network/snapshot/EPG/runtime/watchdog/breaker/config),
  // #pane-epg (programme guide vs logo registry) and #pane-interfaces (EPG
  // feed / logos / playlists) each split one endless scroll by theme. Every bar
  // remembers its own choice; a bar without data-subtab-key keeps the legacy
  // settings key so previously stored preferences still restore.
  var SUBTAB_LS_KEY = "omniiptv.console.settingsSubtab";
  function subtabKey(bar) {
    return bar.getAttribute("data-subtab-key") || SUBTAB_LS_KEY;
  }
  function subtabPane(bar) {
    // An explicitly scoped bar (e.g. nested playlist format tabs) only owns
    // the subpanes inside its own scope wrapper, never the outer pane's tabs.
    return bar.closest("[data-subtab-scope]") || bar.closest(".pane") || bar.parentNode;
  }
  function ownedSubpanes(bar, pane) {
    var scope = bar.closest("[data-subtab-scope]");
    var list = Array.prototype.slice.call(pane.querySelectorAll(".subpane"));
    if (scope) {
      return list.filter(function (p) { return p.closest("[data-subtab-scope]") === scope; });
    }
    return list.filter(function (p) { return !p.closest("[data-subtab-scope]"); });
  }
  // Name of the sub-tab currently selected in `bar` (or "" when none yet).
  window.omniSubtabName = function (bar) {
    if (!bar) return "";
    var b = bar.querySelector(".subtab.active");
    return b ? (b.dataset.subtab || "") : "";
  };
  function activateSubtab(bar, name, remember) {
    var pane = subtabPane(bar);
    var found = false;
    bar.querySelectorAll(".subtab").forEach(function (b) {
      var on = b.dataset.subtab === name;
      if (on) found = true;
      b.classList.toggle("active", on);
      b.setAttribute("aria-selected", on ? "true" : "false");
    });
    if (!found) return;
    ownedSubpanes(bar, pane).forEach(function (p) {
      p.classList.toggle("active", p.dataset.subpane === name);
    });
    if (remember) { try { localStorage.setItem(subtabKey(bar), name); } catch (e) {} }
    // Per-sub-tab lazy hooks (top-level shards 09+, e.g. the IPTV interface
    // form) so a sub-tab can load its own data only when it becomes visible.
    var hooks = window.omniiptvSubtabHooks;
    if (hooks && typeof hooks[name] === "function") {
      try { hooks[name](); } catch (e) { /* hook failures must not break tabs */ }
    }
  }
  // Bind one sub-tab bar (idempotent; shared by static bars and dynamically
  // rendered bars such as the playlist M3U/JSON/TXT tabs).
  function bindSubtabBar(bar) {
    if (!bar || bar.dataset.subtabBound === "1") return;
    bar.dataset.subtabBound = "1";
    var saved = "";
    try { saved = localStorage.getItem(subtabKey(bar)) || ""; } catch (e) {}
    bar.querySelectorAll(".subtab").forEach(function (b) {
      b.addEventListener("click", function () { activateSubtab(bar, b.dataset.subtab, true); });
    });
    var first = bar.querySelector(".subtab");
    activateSubtab(bar, saved || (first ? first.dataset.subtab : ""), false);
  }
  window.omniBindSubtabs = function (root) {
    (root || document).querySelectorAll(".subtabs").forEach(bindSubtabBar);
  };
  document.querySelectorAll(".subtabs").forEach(bindSubtabBar);
  // Shards load after this file and register their sub-tab loaders on
  // window.omniiptvSubtabHooks. A pane restored from localStorage is already
  // active by then, so it would stay empty until the user re-clicks the tab;
  // each shard calls this once after registering to let that pane load.
  window.omniSubtabHooksReady = function () {
    var hooks = window.omniiptvSubtabHooks;
    if (!hooks) return;
    document.querySelectorAll(".subtabs").forEach(function (bar) {
      var b = bar.querySelector(".subtab.active");
      if (!b) return;
      var fn = hooks[b.dataset.subtab];
      if (typeof fn === "function") {
        try { fn(); } catch (e) { /* a failing loader must not break boot */ }
      }
    });
  };

  window.addEventListener("hashchange", function () {
    activateTab(readActiveTab() || "overview");
  });

  // ---------- diag load & overview ----------
  // The overview is split into a cheap live part (re-rendered from /api/diag)
  // and a slower metadata part (fetch schedules, EPG coverage, logo cache).
  var ovMeta = { iptv: null, summary: null, settings: null, at: 0, nextAt: 0, loading: false, errors: {}, epgJob: null };
  function ovEl(id) { return document.getElementById(id); }
  function ovSet(id, txt) { var e = ovEl(id); if (e) e.textContent = (txt == null ? "" : String(txt)); }
  function ovNum(v) { var n = Number(v); return (isFinite(n) && n > 0) ? n : 0; }
  function ovOpt(v) {
    if (v === null || v === undefined || v === "") return null;
    var n = Number(v);
    return isFinite(n) ? Math.max(0, n) : null;
  }
  function ovPad2(n) { return n < 10 ? "0" + n : "" + n; }
  function ovFmtTime(ms) {
    if (!ms) return "—";
    var d = new Date(Number(ms));
    if (isNaN(d.getTime())) return "—";
    return d.getFullYear() + "-" + ovPad2(d.getMonth() + 1) + "-" + ovPad2(d.getDate()) + " " + ovPad2(d.getHours()) + ":" + ovPad2(d.getMinutes());
  }
  function ovFmtStamp(ms) {
    var d = new Date(Number(ms));
    if (isNaN(d.getTime())) return "";
    return ovPad2(d.getHours()) + ":" + ovPad2(d.getMinutes()) + ":" + ovPad2(d.getSeconds());
  }
  function ovRate(v) {
    if (v === null || v === undefined || v === "") return "—";
    var n = Number(v);
    if (!isFinite(n) || n < 0) return "—";
    if (n >= 1e9) return (n / 1e9).toFixed(2) + " Gbps";
    if (n >= 1e6) return (n / 1e6).toFixed(2) + " Mbps";
    if (n >= 1e3) return (n / 1e3).toFixed(1) + " kbps";
    return Math.round(n) + " bps";
  }
  function ovBytes(bytes) {
    if (bytes === null || bytes === undefined || bytes === "") return "—";
    var n = Number(bytes);
    if (!isFinite(n) || n < 0) return "—";
    if (n >= 1073741824) return (n / 1073741824).toFixed(2) + " GB";
    if (n >= 1048576) return (n / 1048576).toFixed(1) + " MB";
    if (n >= 1024) return Math.round(n / 1024) + " KB";
    return Math.round(n) + " B";
  }
  function ovPct(v) {
    if (v === null || v === undefined || v === "") return "—";
    var n = Number(v);
    return isFinite(n) ? Math.round(n) + "%" : "—";
  }
  function ovIntervalLabel(min) {
    var m = Number(min) || 0;
    if (m <= 0) return "仅手动";
    if (m % 1440 === 0) return "每 " + m + " 分钟（" + Math.floor(m / 1440) + " 天）";
    if (m % 60 === 0) return "每 " + m + " 分钟（" + Math.floor(m / 60) + " 小时）";
    return "每 " + m + " 分钟";
  }
  // Mirrors the backend scheduler: enabled + interval > 0, due when
  // now - last_fetch_at >= interval. First run is triggered within one poll.
  function ovSchedule(it, nowMs) {
    if (!it) return { text: "尚未配置", cls: "is-muted" };
    if (it.enabled === false) return { text: "已停用，不会自动抓取", cls: "is-muted" };
    var interval = Number(it.interval_min) || 0;
    if (interval <= 0) return { text: "未启用自动抓取", cls: "is-muted" };
    var last = Number(it.last_fetch_at_ms) || 0;
    if (!last) return { text: "等待首次抓取（启用后约 1 分钟内）", cls: "is-pending" };
    var next = last + interval * 60000;
    if (nowMs >= next) return { text: "已到期，等待下一轮调度", cls: "is-pending" };
    return { text: ovFmtTime(next), cls: "is-ok" };
  }
  function ovFriendlyName(it) {
    if (!it) return "";
    var name = String(it.name == null ? "" : it.name).trim();
    // Legacy supplement rows may store the whole M3U address as their name.
    // Prefer the playlist filename, matching the source cards on the IPTV tab.
    if (it.role === "supplement" && it.url && (!name || name === it.url || /^https?:\/\//i.test(name))) {
      try {
        var u = new URL(it.url);
        var seg = u.pathname.split("/").filter(Boolean).pop() || u.hostname;
        try { seg = decodeURIComponent(seg); } catch (e) { /* keep the raw path segment */ }
        if (seg) return seg;
      } catch (e) { /* fall back to the stored name */ }
    }
    if (name) return name;
    return ((it && it.role === "supplement") ? "地方补全源 #" : "运营商来源 #") + (it && it.id != null ? it.id : "");
  }
  function ovIsActiveMc(c) {
    if (!c || typeof c !== "object" || c.verdict === "ended") return false;
    var n = ovNum(c.viewers);
    if (!n && Array.isArray(c.subscribers)) n = c.subscribers.length;
    return n > 0;
  }
  function ovChannelLookup(d, id) {
    if (id == null) return null;
    var list = Array.isArray(d.channels) ? d.channels : [];
    for (var i = 0; i < list.length; i++) {
      if (list[i] && String(list[i].id) === String(id)) return list[i];
    }
    return null;
  }
  function ovStreamName(d, item) {
    var ch = item && item.channel;
    if (ch && ch.name) return ch.name;
    var known = ovChannelLookup(d, ch && ch.id);
    if (known && known.name) return known.name;
    if (ch && ch.id != null) return "频道 #" + ch.id;
    return "未知频道";
  }
  function ovFccText(v) {
    return ({ requesting: "切换中", unicast: "单播快进", multicast: "组播快进", refused: "未获准" })[v] || String(v);
  }
  function ovVerdict(v) {
    if (v === "ok") return { text: "正常", cls: "is-ok" };
    if (v === "stalled") return { text: "停滞", cls: "is-danger" };
    if (v === "starting") return { text: "启动中", cls: "is-muted" };
    if (v === "ended") return { text: "已结束", cls: "is-muted" };
    return { text: v ? String(v) : "等待数据", cls: "is-muted" };
  }
  function ovStateHtml(v) {
    return '<span class="ov-state ' + v.cls + '"><i></i>' + esc(v.text) + "</span>";
  }
  function ovOpLabel(code, label) {
    return operatorLabel(code, label);
  }
  function ovIfaceShort(name) {
    var t = String(name || "").trim();
    if (!t) return "";
    if (/^https?:\/\//i.test(t)) {
      try { return new URL(t).hostname; } catch (e) { return t.slice(0, 48) + (t.length > 48 ? "…" : ""); }
    }
    return t.length > 48 ? t.slice(0, 48) + "…" : t;
  }
  function ovLineLabel(ch) {
    var name = String((ch && ch.line_name) || "").trim();
    var key = String((ch && ch.line_key) || "").trim();
    if (name && key && name !== key) return name + "（" + key + "）";
    return name || key;
  }
  function ovScopeTags(ch) {
    if (!ch) return "";
    var op = ovOpLabel(ch.operator, ch.operator_label);
    var html = "";
    if (op) html += '<span class="ov-tag is-op" title="运营商">' + esc(op) + "</span>";
    var line = ovLineLabel(ch);
    if (line) html += '<span class="ov-tag is-line" title="线路绑定">线路 ' + esc(line) + "</span>";
    var iface = String(ch.interface_name || "").trim();
    if (iface && !/^https?:\/\//i.test(iface)) html += '<span class="ov-tag is-iface" title="对齐接口：' + esc(iface) + '">接口 ' + esc(ovIfaceShort(iface)) + "</span>";
    return html;
  }
  function ovScopeMeta(ch) {
    if (!ch) return "";
    var parts = [];
    var op = ovOpLabel(ch.operator, ch.operator_label);
    if (op) parts.push("运营商 " + op);
    var line = ovLineLabel(ch);
    if (line) parts.push("线路 " + line);
    var iface = String(ch.interface_name || "").trim();
    if (iface && !/^https?:\/\//i.test(iface)) parts.push("接口 " + iface);
    return parts.length ? " · " + parts.join(" · ") : "";
  }

  function ovRenderPlayers(d, mc, uc) {
    var box = ovEl("ovPlayers");
    var foot = ovEl("ovPlayersFoot");
    if (!box) return;
    ovSet("ovPlayersCount", (mc.length + uc.length) + " 路");
    var rows = [];
    var mcSorted = mc.slice().sort(function (a, b) {
      var av = ovNum(a.viewers) || (Array.isArray(a.subscribers) ? a.subscribers.length : 0);
      var bv = ovNum(b.viewers) || (Array.isArray(b.subscribers) ? b.subscribers.length : 0);
      return bv - av;
    });
    mcSorted.forEach(function (c) {
      var viewers = ovNum(c.viewers) || (Array.isArray(c.subscribers) ? c.subscribers.length : 0);
      if (!viewers) viewers = 1;
      var tags = '<span class="ov-tag is-mc">组播</span>';
      if (c.fcc && c.fcc !== "none" && c.fcc !== "off") tags += '<span class="ov-tag is-fcc">FCC · ' + esc(ovFccText(c.fcc)) + "</span>";
      var where = (c.multicast_ip ? c.multicast_ip + (c.port ? ":" + c.port : "") : (c.source_kind || "multicast"));
      rows.push('<div class="ov-player-row">'
        + '<div class="ov-player-main"><div class="ov-player-name-row"><span class="ov-player-name">' + esc(ovStreamName(d, c)) + "</span>" + tags + ovScopeTags(c.channel) + "</div>"
        + '<div class="ov-player-meta">' + esc(where) + esc(ovScopeMeta(c.channel)) + "</div></div>"
        + '<div class="ov-player-viewers"><b>' + viewers + "</b><span>人观看</span></div>"
        + '<div class="ov-player-rate"><span>↓ ' + esc(ovRate(ovOpt(c.rx_bps))) + "</span><span>↑ " + esc(ovRate(ovOpt(c.tx_bps))) + "</span></div>"
        + ovStateHtml(ovVerdict(c.verdict)) + "</div>");
    });
    uc.forEach(function (u) {
      var kind = String(u.kind || "unicast").toUpperCase();
      var mode = u.mode === "catchup" ? "回看" : "直播";
      var meta = kind + " · " + mode + (u.peer ? " · " + u.peer : "");
      var code = Number(u.last_status) || 0;
      var state = code >= 400 ? { text: "HTTP " + code, cls: "is-danger" } : (code >= 200 ? { text: "正常", cls: "is-ok" } : { text: "活跃", cls: "is-muted" });
      rows.push('<div class="ov-player-row">'
        + '<div class="ov-player-main"><div class="ov-player-name-row"><span class="ov-player-name">' + esc(ovStreamName(d, u)) + '</span><span class="ov-tag is-uc">单播</span>' + ovScopeTags(u.channel) + "</div>"
        + '<div class="ov-player-meta">' + esc(meta) + esc(ovScopeMeta(u.channel)) + "</div></div>"
        + '<div class="ov-player-viewers"><b>1</b><span>路会话</span></div>'
        + '<div class="ov-player-rate"><span>↓ ' + esc(ovRate(ovOpt(u.rx_bps))) + "</span><span>↑ " + esc(ovRate(ovOpt(u.tx_bps))) + "</span></div>"
        + ovStateHtml(state) + "</div>");
    });
    if (!rows.length) {
      box.innerHTML = '<div class="ov-empty"><div class="ov-empty-mark" aria-hidden="true">'
        + '<svg viewBox="0 0 24 24" width="26" height="26" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><rect x="2.5" y="4.5" width="19" height="13" rx="2"></rect><path d="M8 20h8M12 17.5V20"></path><path d="M10 9.2l4 1.8-4 1.8z" fill="currentColor" stroke="none"></path></svg>'
        + '</div><div class="ov-empty-copy"><b>当前无人观看</b><span>有播放器连接后，这里会实时显示频道、观看人数、速率与健康状态。</span></div></div>';
    } else {
      box.innerHTML = rows.join("");
    }
    if (foot) {
      var caps = (d.streaming && d.streaming.caps) || {};
      var sub = (d.streaming && d.streaming.subscription_count != null) ? d.streaming.subscription_count : "—";
      var act = (d.streaming && d.streaming.channel_count != null) ? d.streaming.channel_count : "—";
      foot.innerHTML = "订阅连接 <b>" + esc(sub) + "</b> / " + esc(caps.max_subscriptions != null ? caps.max_subscriptions : "—")
        + '<span class="ov-sep">·</span>活跃频道 <b>' + esc(act) + "</b> / " + esc(caps.max_channels != null ? caps.max_channels : "—");
    }
  }
  function ovSegBar(total, rows, field) {
    if (!(total > 0)) return '<div class="ov-segbar is-empty" aria-hidden="true"></div>';
    var used = 0;
    var segs = "";
    rows.forEach(function (r) {
      var v = ovNum(r[field]);
      if (!v) return;
      var pct = Math.min(100, v / total * 100);
      used += pct;
      segs += '<i style="width:' + pct.toFixed(2) + "%;background:" + r.color + '"></i>';
    });
    if (!segs) return '<div class="ov-segbar" aria-hidden="true"><i style="width:100%;background:var(--ink-4)"></i></div>';
    if (used < 99.999) segs += '<i style="width:' + Math.max(0, 100 - used).toFixed(2) + "%;background:var(--ink-4)" + '"></i>';
    return '<div class="ov-segbar" aria-hidden="true">' + segs + "</div>";
  }
  function ovRenderTraffic(sys) {
    var box = ovEl("ovTraffic");
    if (!box) return;
    var rx = ovOpt(sys.play_rx_bps), tx = ovOpt(sys.play_tx_bps);
    var rows = [
      { label: "组播", rx: ovNum(sys.play_rx_multicast_bps), tx: ovNum(sys.play_tx_multicast_bps), color: "var(--chart-rx)" },
      { label: "FCC 快进", rx: ovNum(sys.play_rx_fcc_bps), tx: ovNum(sys.play_tx_fcc_bps), color: "var(--chart-cpu)" },
      { label: "单播 / 回看", rx: ovNum(sys.play_rx_unicast_bps), tx: ovNum(sys.play_tx_unicast_bps), color: "var(--chart-tx)" }
    ];
    var nets = (Array.isArray(sys.net_ifaces) ? sys.net_ifaces : []).map(function (n) {
      return typeof n === "string" ? n : (n && (n.name || n.ifname || n.dev)) || "";
    }).filter(Boolean);
    var scope = sys.net_scoped === false ? "全部网卡" : (nets.length ? ((nets.length > 2 ? nets.slice(0, 2).join("、") + " 等 " + nets.length + " 个" : nets.join("、")) + " IPTV 线路网卡") : "网卡统计");
    var html = '<div class="ov-traffic-top">'
      + '<div class="ov-traffic-metric"><span>接收 <small>RX</small></span><strong>' + esc(ovRate(rx)) + "</strong></div>"
      + '<div class="ov-traffic-metric"><span>发送 <small>TX</small></span><strong>' + esc(ovRate(tx)) + "</strong></div></div>"
      + '<div class="ov-traffic-bars">'
      + '<div class="ov-traffic-bar"><span class="ov-bar-tag">RX</span>' + ovSegBar(rx, rows, "rx") + "</div>"
      + '<div class="ov-traffic-bar"><span class="ov-bar-tag">TX</span>' + ovSegBar(tx, rows, "tx") + "</div></div>"
      + '<div class="ov-breakdown"><div class="ov-break-head"><span>来源类型</span><span>接收 ↓</span><span>发送 ↑</span></div>';
    rows.forEach(function (r) {
      html += '<div class="ov-break-row"><span class="ov-break-name"><i style="background:' + r.color + '"></i>' + esc(r.label) + "</span><span>" + esc(ovRate(r.rx)) + "</span><span>" + esc(ovRate(r.tx)) + "</span></div>";
    });
    html += '</div><div class="ov-net"><div class="ov-net-head"><span>线路网卡吞吐</span><b>' + esc(scope) + '</b></div><div class="ov-net-values"><span>线路接收 ↓ ' + esc(ovRate(ovOpt(sys.net_rx_bps))) + "</span><span>线路上行 ↑ " + esc(ovRate(ovOpt(sys.net_tx_bps))) + "</span></div></div>"
      + '<div class="ov-footnote">播放流量按当前播放会话采样（发送 = 向播放器交付）；线路网卡吞吐为 ' + esc(scope) + ' 的 /proc/net/dev 总量（含协议头；接收 = 线路下行，上行 = 线路上行，不含经 LAN 发往播放器的流量）。</div>';
    box.innerHTML = html;
  }
  function ovMeter(label, value, pct, sub, color) {
    var w = (typeof pct === "number" && isFinite(pct)) ? Math.max(0, Math.min(100, pct)) : 0;
    return '<div class="ov-meter"><div class="ov-meter-head"><span>' + esc(label) + "</span><b>" + esc(value) + '</b></div><div class="ov-meter-bar"><i style="width:' + w.toFixed(1) + "%;background:" + color + '"></i></div><div class="ov-meter-sub">' + esc(sub) + "</div></div>";
  }
  function ovRenderLoad(sys) {
    var box = ovEl("ovLoad");
    if (!box) return;
    var cpu = ovOpt(sys.cpu_pct), mem = ovOpt(sys.mem_used_pct), ncpu = ovOpt(sys.ncpu), pcpu = ovOpt(sys.proc_cpu_pct);
    var rssKb = ovOpt(sys.proc_rss_kb), totalKb = ovOpt(sys.mem_total_kb), availKb = ovOpt(sys.mem_avail_kb);
    var rssBytes = rssKb != null ? rssKb * 1024 : null;
    var totalBytes = totalKb != null ? totalKb * 1024 : null;
    var cpuSub = "本进程 " + (pcpu != null ? pcpu.toFixed(1) + "%" : "—") + (ncpu != null ? " · " + Math.round(ncpu) + " 核" : "");
    var memSub = (availKb != null ? "可用 " + ovBytes(availKb * 1024) : "可用 —") + (totalBytes != null ? " / 总量 " + ovBytes(totalBytes) : "");
    box.innerHTML = ovMeter("CPU", ovPct(cpu), cpu, cpuSub, "var(--chart-cpu)")
      + ovMeter("内存", ovPct(mem), mem, memSub, "var(--chart-rx)")
      + ovMeter("进程 RSS", ovBytes(rssBytes), (rssBytes != null && totalBytes) ? rssBytes / totalBytes * 100 : null, "引擎常驻内存占用", "var(--chart-proc)");
    ovSet("ovLoadSub", (cpu == null && mem == null && rssBytes == null) ? "负载数据暂不可用" : "CPU、内存与进程占用");
  }
  function ovMetaDone() {
    ovMeta.loading = false;
    ovMeta.nextAt = Date.now() + 15000;
    ovMeta.at = Date.now();
    if (isPaneActive("overview") && typeof diag !== "undefined" && diag) renderOverview(diag);
  }
  function ovMetaEnsure(force) {
    var now = Date.now();
    if (ovMeta.loading) return;
    if (!force && ovMeta.nextAt && now < ovMeta.nextAt) return;
    ovMeta.loading = true;
    var jobs = [["iptv", "/api/iptv/interfaces"], ["summary", "/api/epg/summary"], ["settings", "/api/settings"]];
    var left = jobs.length, errors = {};
    jobs.forEach(function (job) {
      fetch(job[1], { cache: "no-store" })
        .then(function (r) { if (!r.ok) throw new Error("HTTP " + r.status); return r.json(); })
        .then(function (j) { if (!j || j.success !== true) throw new Error("bad payload"); ovMeta[job[0]] = j.data || {}; })
        .catch(function () { errors[job[0]] = true; })
        .then(function () {
          left--;
          if (left === 0) { ovMeta.errors = errors; ovMetaDone(); }
        });
    });
  }
  function ovProgress(pct) {
    var w = isFinite(pct) ? Math.max(0, Math.min(100, pct)) : 0;
    return '<div class="ov-progress"><i style="width:' + w.toFixed(1) + '%"></i></div>';
  }
  function ovUpdateStat(label, value) {
    return '<div class="ov-update-stat"><span>' + esc(label) + "</span><b>" + esc(value) + "</b></div>";
  }
  function ovStaleCopy(label) {
    return '<div class="ov-skel is-error">' + esc(label) + "数据暂不可用，稍后自动重试。</div>";
  }
  function ovRenderUpdates(nowMs) {
    var sbox = ovEl("ovSources"), ebox = ovEl("ovEpg"), lbox = ovEl("ovLogos");
    if (!sbox || !ebox || !lbox) return;
    // -- source schedules --
    if (!ovMeta.iptv) {
      sbox.innerHTML = ovMeta.errors.iptv ? ovStaleCopy("抓取计划") : '<div class="ov-skel">正在同步抓取计划…</div>';
    } else {
      var list = Array.isArray(ovMeta.iptv.interfaces) ? ovMeta.iptv.interfaces.slice() : (Array.isArray(ovMeta.iptv.items) ? ovMeta.iptv.items.slice() : []);
      function rank(it) {
        if (it.enabled === false) return 2;
        return (Number(it.interval_min) || 0) > 0 ? 0 : 1;
      }
      list.sort(function (a, b) { return rank(a) - rank(b); });
      if (!list.length) {
        sbox.innerHTML = '<div class="ov-empty-mini">还没有配置 IPTV 来源。<button type="button" class="ov-link" data-ov-tab="settings" data-ov-sub="iptv">去添加 →</button></div>';
      } else {
        var shown = list.slice(0, 4);
        sbox.innerHTML = shown.map(function (it) {
          var sch = ovSchedule(it, nowMs);
          var role = it.role === "supplement" ? "地方补全" : "运营商";
          var roleCls = it.role === "supplement" ? "is-supp" : "is-mc";
          return '<div class="ov-source-row' + (it.enabled === false ? " is-off" : "") + '">'
            + '<div class="ov-source-info"><div class="ov-source-title"><span class="ov-source-name">' + esc(ovFriendlyName(it)) + '</span><span class="ov-tag ' + roleCls + '">' + role + "</span></div>"
            + '<div class="ov-source-sub">上次抓取 ' + esc(it.last_fetch_at_ms ? ovFmtTime(it.last_fetch_at_ms) : "尚未抓取") + "</div></div>"
            + '<div class="ov-source-sched"><div class="ov-source-interval"><span>抓取频率</span><b>' + esc(ovIntervalLabel(it.interval_min)) + "</b></div>"
            + '<div class="ov-source-next ' + sch.cls + '"><span>下次抓取</span><b>' + esc(sch.text) + "</b></div></div></div>";
        }).join("");
        if (list.length > shown.length) {
          sbox.innerHTML += '<div class="ov-more">另有 ' + (list.length - shown.length) + ' 个来源，<button type="button" class="ov-link" data-ov-tab="settings" data-ov-sub="iptv">查看全部 →</button></div>';
        }
      }
    }
    // -- EPG coverage and schedule --
    if (!ovMeta.summary) {
      ebox.innerHTML = ovMeta.errors.summary ? ovStaleCopy("节目单") : '<div class="ov-skel">正在统计节目单覆盖…</div>';
      lbox.innerHTML = ovMeta.errors.summary ? ovStaleCopy("台标") : '<div class="ov-skel">正在统计台标缓存…</div>';
    } else {
      var sum = ovMeta.summary || {}, ec = sum.channels || {}, es = sum.epg || {}, lg = sum.logos || {};
      var tot = ovNum(ec.total), withEpg = ovNum(ec.with_epg), epgPct = tot ? withEpg / tot * 100 : 0;
      var epgCfg = (ovMeta.settings && ovMeta.settings.epg) || {};
      var epgOn = epgCfg.enabled !== undefined ? epgCfg.enabled !== false : sum.enabled !== false;
      var times = Array.isArray(epgCfg.fetch_times) ? epgCfg.fetch_times.filter(Boolean) : [];
      var autoText = !epgOn ? "自动收集已停用" : (times.length ? "每天 " + times.join("、") : "自动收集已开启");
      var job = ovMeta.epgJob;
      if (epgOn && job && job.state && job.state !== "idle") autoText += " · 正在收集";
      var nextText = !epgOn ? "—" : (epgCfg.next_run_ms ? ovFmtTime(epgCfg.next_run_ms) : (ovMeta.settings ? "等待下一次计划" : "—"));
      var range = "";
      if (es.distinct_days != null) range += ovNum(es.distinct_days) + " 天";
      if (es.min_date && es.max_date) range += (range ? " · " : "") + es.min_date + " 至 " + es.max_date;
      ebox.innerHTML = '<div class="ov-update-hero"><div><b>' + withEpg + " / " + tot + "</b><span>频道已有节目单</span></div><em>" + Math.round(epgPct) + "%</em></div>"
        + ovProgress(epgPct)
        + ovUpdateStat("节目单范围", range || "暂无节目单数据")
        + ovUpdateStat("自动收集", autoText)
        + ovUpdateStat("下次收集", nextText);
      var ok = ovNum(lg.ok), pending = ovNum(lg.pending), noUrl = ovNum(lg.no_url), logoPct = tot ? ok / tot * 100 : 0;
      lbox.innerHTML = '<div class="ov-update-hero"><div><b>' + ok + " / " + tot + "</b><span>频道已有台标缓存</span></div><em>" + Math.round(logoPct) + "%</em></div>"
        + ovProgress(logoPct)
        + ovUpdateStat("待下载", pending + " 个（已有地址，尚未缓存成功）")
        + ovUpdateStat("未配置地址", noUrl + " 个（可在频道管理中补全）");
    }
  }
  function ovAlertHtml(tone, title, body, actionLabel, tab, sub) {
    var action = "";
    if (tab) action = '<button type="button" class="ov-alert-action" data-ov-tab="' + esc(tab) + '"' + (sub ? ' data-ov-sub="' + esc(sub) + '"' : "") + ">" + esc(actionLabel) + " →</button>";
    return '<div class="ov-alert is-' + esc(tone) + '"><i class="ov-alert-mark"></i><div class="ov-alert-copy"><b>' + esc(title) + "</b><span>" + esc(body) + "</span></div>" + action + "</div>";
  }
  function ovAlerts(d) {
    var alerts = [];
    var st = d.streaming || {};
    var streamCh = Array.isArray(st.channels) ? st.channels : [];
    var stalled = [], nodata = [], circuits = [];
    streamCh.forEach(function (c) {
      if (!ovIsActiveMc(c) || c.verdict !== "stalled") return;
      var n = ovStreamName(d, c);
      if (stalled.indexOf(n) < 0) stalled.push(n);
    });
    (Array.isArray(d.channels) ? d.channels : []).forEach(function (c) {
      if (!c) return;
      var cn = c.name || ("频道 #" + (c.id != null ? c.id : "?"));
      if (c.circuit && c.circuit.open && circuits.indexOf(cn) < 0) circuits.push(cn);
      var sourceStalled = false;
      (Array.isArray(c.sources) ? c.sources : []).forEach(function (s) {
        var ds = s && s.data_status;
        if (!ds || (ds.state !== "nodata" && ds.state !== "stalled")) return;
        var a = srcAddr(s.url);
        if (!(a && liveNow[a] && liveNow[a].v > 0)) return;
        if (ds.state === "stalled") sourceStalled = true;
        else if (nodata.indexOf(cn) < 0) nodata.push(cn);
      });
      if (sourceStalled && stalled.indexOf(cn) < 0) stalled.push(cn);
    });
    if (stalled.length) alerts.push(ovAlertHtml("warn", "播放停滞", stalled.join("、") + " 有观看订阅，但长时间没有新数据", "检查频道", "channels"));
    if (nodata.length) alerts.push(ovAlertHtml("warn", "观看中无数据", nodata.join("、") + " 的当前来源被判定为无数据", "检查来源", "settings", "iptv"));
    if (circuits.length) alerts.push(ovAlertHtml("warn", "源熔断保护中", circuits.join("、") + " 暂时停止调度故障来源", "查看频道", "channels"));
    var sys = d.sys || {};
    var cpu = ovOpt(sys.cpu_pct), mem = ovOpt(sys.mem_used_pct);
    var hot = [];
    if (cpu != null && cpu >= 90) hot.push("CPU " + Math.round(cpu) + "%");
    if (mem != null && mem >= 90) hot.push("内存 " + Math.round(mem) + "%");
    if (hot.length) alerts.push(ovAlertHtml("warn", "设备负载偏高", hot.join(" · ") + "，可能影响播放稳定性", "检查负载", "overview"));
    var items = (ovMeta.iptv && Array.isArray(ovMeta.iptv.interfaces)) ? ovMeta.iptv.interfaces : [];
    var failed = items.filter(function (it) { return it && it.enabled !== false && it.last_fetch_ok === false && it.last_fetch_at_ms; }).map(ovFriendlyName);
    if (failed.length) alerts.push(ovAlertHtml("warn", "来源抓取失败", failed.join("、") + " 最近一次抓取失败，请检查账号或来源地址", "检查来源", "settings", "iptv"));
    var errNames = [];
    if (ovMeta.errors.iptv) errNames.push("抓取计划");
    if (ovMeta.errors.summary) errNames.push("EPG 与台标");
    if (ovMeta.errors.settings) errNames.push("运行设置");
    if (errNames.length) alerts.push(ovAlertHtml("warn", "部分数据未同步", errNames.join("、") + " 暂不可用，已保留其他实时数据", "", ""));
    return alerts;
  }
  function ovRenderMeta(d) {
    ovRenderUpdates(Date.now());
    var stamp = ovMeta.at ? "更新于 " + ovFmtStamp(ovMeta.at) : "正在同步…";
    var errCount = 0;
    ["iptv", "summary", "settings"].forEach(function (k) { if (ovMeta.errors[k]) errCount++; });
    if (errCount) stamp += " · 部分数据暂不可用";
    ovSet("ovMetaStamp", stamp);
    var alertsBox = ovEl("ovAlerts"), health = ovEl("ovHealth");
    if (!ovMeta.at) {
      if (alertsBox) { alertsBox.hidden = true; alertsBox.innerHTML = ""; }
      if (health) { health.className = "ov-health is-loading"; ovSet("ovHealthText", "状态同步中"); }
      return;
    }
    var alerts = ovAlerts(d);
    if (health) {
      var danger = alerts.some(function (a) { return a.indexOf("is-danger") >= 0; });
      health.className = "ov-health " + (alerts.length ? (danger ? "is-danger" : "is-warn") : "is-ok");
      ovSet("ovHealthText", alerts.length ? alerts.length + " 项需关注" : "运行正常");
    }
    if (alertsBox) {
      alertsBox.hidden = !alerts.length;
      alertsBox.innerHTML = alerts.join("");
    }
  }
  function ovRenderTech(d, chans, st, db, ws, pol, ctr) {
    var box = ovEl("ovTech");
    if (!box) return;
    var drops = (Array.isArray(st.channels) ? st.channels : []).reduce(function (a, c) { return a + ovNum(c && c.dropped_subs_total); }, 0);
    var snap = st.snapshot || {};
    var om = d.operator_mode || {};
    var omLabel = (om.mode === "multi" ? "多运营商" : "单运营商") +
      "（" + (Array.isArray(om.operators) && om.operators.length ? om.operators.map(function (x) { return operatorLabel(x) || x; }).join(" / ") : "未配置") + "）";
    var stat = function (label, value) { return "<div><span>" + esc(label) + "</span><b>" + esc(value) + "</b></div>"; };
    var opCards = (Array.isArray(om.operator_details) ? om.operator_details : []).map(function (o) {
      return '<span class="badge b-blue" title="运营商配置汇总">' + esc(o.label || operatorLabel(o.code) || o.code) +
        " · 接口 " + ovNum(o.enabled_interfaces) + " · 线路 " + ovNum(o.enabled_lines) + "</span>";
    }).join(" ");
    var ifaceRows = (Array.isArray(om.interfaces) ? om.interfaces : []).map(function (it) {
      var state = it.last_fetch_ok ? '<span class="badge b-green">抓取正常</span>'
        : (it.last_fetch_error ? '<span class="badge b-red" title="' + esc(it.last_fetch_error) + '">抓取失败</span>'
          : '<span class="badge b-gray">未抓取</span>');
      var meta = [it.operator_label || opLabelMap[it.operator] || it.operator, it.profile_id,
        [it.province_code, it.city_code].filter(Boolean).join("/"), it.line_key || (it.line_id ? "#" + it.line_id : ""),
        it.enabled ? "" : "已停用"].filter(Boolean).join(" · ");
      return '<div><b>' + esc(it.name || ("接口 #" + it.id)) + '</b> <span class="note">' + esc(meta) + '</span> ' + state +
        (it.last_fetch_channels ? ' <span class="note">' + ovNum(it.last_fetch_channels) + ' 频道</span>' : '') + '</div>';
    }).join("");
    box.innerHTML = '<div class="ov-tech-grid">'
      + stat("运营商运行模式", omLabel)
      + stat("逻辑频道", chans.length)
      + stat("控制台 WebSocket", (ws.connections != null ? ws.connections : "—") + " 个连接")
      + stat("数据库连接池", "使用 " + (db.open != null ? db.open : "—") + " / 空闲 " + (db.idle != null ? db.idle : "—"))
      + stat("受管频道 / 组播源", ovNum(pol.managed_channels) + " / " + ovNum(pol.managed_sources))
      + stat("源准入重定向", ovNum(pol.redirects_total))
      + stat("无源目标拒绝", ovNum(pol.rejected_no_target_total))
      + stat("慢客户端丢弃", drops)
      + stat("IGMP 续订", ovNum(ctr.join_refreshes_total))
      + stat("上游组播 / 播放订阅", (st.channel_count != null ? st.channel_count : "—") + " / " + (st.subscription_count != null ? st.subscription_count : "—"))
      + stat("快照生成", "成功 " + ovNum(snap.ok) + " / 忙 " + ovNum(snap.busy) + " / 失败 " + ovNum(snap.failed) + " / 合并 " + ovNum(snap.coalesced))
      + "</div>"
      + (opCards || ifaceRows ? '<div class="ov-tech-notes"><div><b>运营商 / 接口</b><span>' + (opCards || "未配置运营商") + '</span></div>' + (ifaceRows ? '<div><b>接口明细</b><span>' + ifaceRows + '</span></div>' : '') + '</div>' : '')
      + '<div class="ov-tech-notes">'
      + '<div><b>组播 UDP</b><span>IGMP 加入共享上游；Source Policy 负责同频道准入（当前源放行 / 备份源 302 / follow 提升）；RTP 剥离后经 splice 零拷贝扇出，慢客户端丢弃不阻塞，无数据自动续订或切源。</span></div>'
      + '<div><b>单播代理</b><span>HTTP / RTSP 直连透传，不经源准入或熔断；切源在频道管理中操作，或调用 /api/channels/:id/switch。</span></div>'
      + '<div><b>时移回看</b><span>运营商 catchup-source 模板随源保存，播放器把起止时间展开到 /http/ 或 /rtsp/ 请求，引擎按 [timeshift] seek_* 重写时间后代理、不录制；窗口取门户 TimeShiftLength 与 7 天较大值。三模 Router（default_mode / local_rolling / http_template / rtsp_bridge）未接线，仅解析配置。</span></div>'
      + "</div>";
  }
  function renderOverview(d) {
    if (!isPaneActive("overview")) return; // only (re)draw while this pane is visible
    d = d || {};
    ovMetaEnsure(false);
    var srv = d.server || {}, st = d.streaming || {}, db = d.db || {}, ws = d.ws_console || {}, pol = d.policy || {}, ctr = st.counters || {}, sys = d.sys || {};
    ovMeta.epgJob = (d.epg && d.epg.job) ? d.epg.job : null;
    var ver = "v" + (srv.version || "-");
    var ftVer = $("ftVer");
    if (ftVer) ftVer.textContent = ver;
    ovSet("ovGreeting", "已运行 " + fmtDur(srv.uptime_seconds || 0) + " · " + ver + (srv.public_addr ? " · " + srv.public_addr : ""));
    var om = d.operator_mode || {};
    var modeEl = $("ovOperatorMode");
    if (modeEl) {
      var opNames = Array.isArray(om.operators) ? om.operators.map(function (x) {
        return operatorLabel(x) || x;
      }) : [];
      var isMulti = om.mode === "multi";
      modeEl.className = "ov-mode " + (isMulti ? "is-multi" : "is-single");
      modeEl.textContent = isMulti
        ? "多运营商运行 · " + om.operator_count + " 个运营商（" + opNames.join(" / ") + "）· " + (om.enabled_line_count != null ? om.enabled_line_count : 0) + " 条启用线路"
        : "单运营商运行" + (opNames.length ? " · " + opNames.join(" / ") : " · 未配置线路") +
          (om.enabled_line_count != null ? " · " + om.enabled_line_count + " 条启用线路" : "");
    }
    var chans = Array.isArray(d.channels) ? d.channels : [];
    var streamCh = Array.isArray(st.channels) ? st.channels : [];
    var mc = streamCh.filter(ovIsActiveMc);
    var uc = Array.isArray(st.unicast) ? st.unicast : [];
    var active = mc.length + uc.length;
    ovSet("ovKpiViewers", active);
    ovSet("ovKpiViewersHint", active ? ("组播 " + mc.length + " 路 · 单播 " + uc.length + " 路") : "当前无人观看");
    var playRx = ovOpt(sys.play_rx_bps), playTx = ovOpt(sys.play_tx_bps);
    ovSet("ovKpiRate", ovRate(playTx));
    ovSet("ovKpiRateHint", "接收 " + ovRate(playRx) + " · 当前播放发送速率");
    ovSet("ovKpiMc", st.channel_count != null ? st.channel_count : "—");
    ovSet("ovKpiMcHint", mc.length ? "正在分发 " + mc.length + " 路 · 共享上游组播" : "IGMP 上游通道");
    var sum = ovMeta.summary;
    if (sum) {
      var ec = sum.channels || {}, es = sum.epg || {}, lg = sum.logos || {};
      var withEpg = ovNum(ec.with_epg), total = ovNum(ec.total);
      ovSet("ovKpiGuide", total ? withEpg + " / " + total : "—");
      var days = (es.distinct_days != null ? es.distinct_days + " 天节目单" : "节目单");
      ovSet("ovKpiGuideHint", days + " · 台标已缓存 " + ovNum(lg.ok) + " / " + total + (ovMeta.errors.summary ? " · 稍后重试" : ""));
    } else {
      ovSet("ovKpiGuide", "—");
      ovSet("ovKpiGuideHint", ovMeta.errors.summary ? "节目单数据暂不可用，稍后重试" : "节目单与台标准备进度");
    }
    ovRenderPlayers(d, mc, uc);
    ovRenderTraffic(sys);
    ovRenderLoad(sys);
    ovRenderTech(d, chans, st, db, ws, pol, ctr);
    ovRenderMeta(d);
  }

  function loadDiag(cb) {
    if (diagBusy) return; // coalesce: skip a refresh whose request is still in flight
    diagBusy = true;
    fetch("/api/diag", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        diag = j.data || {};
        setConn(true);
        refreshLive();
        renderOverview(diag);
        if (typeof cb === "function") cb(diag);
      })
      .catch(function () { setConn(false); })
      .finally(function () { diagBusy = false; });
  }
