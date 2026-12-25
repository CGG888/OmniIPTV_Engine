// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the
// single /assets/console/console.js served at runtime. 10_interfaces.js is
// appended AFTER the 00-08 IIFE (top-level global scope), same as 09_epg.js.
// 10_interfaces.js - 对外接口 pane: lists outward-facing client endpoints
// (EPG XMLTV/gzip/DIYP, local logos, M3U/JSON channel lists), shows their
// full subscription URLs and toggles the playlist exports.

function ifEsc(s) {
  return String(s == null ? "" : s).replace(/[&<>"']/g, function (c) {
    return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
  });
}
function ifOrigin() {
  return window.location.origin;
}
function ifUrl(path) {
  return ifOrigin() + path;
}
function ifToast(msg, ok) {
  var el = document.getElementById("ifResult");
  if (!el) return;
  el.className = "result " + (ok ? "ok" : "err");
  el.textContent = msg;
}
function ifCopyText(t) {
  function fallback() {
    var ta = document.createElement("textarea");
    ta.value = t;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      ifToast("已复制：" + t, true);
    } catch (e) {
      ifToast("复制失败，请手动复制：" + t, false);
    }
    document.body.removeChild(ta);
  }
  if (navigator.clipboard && navigator.clipboard.writeText) {
    navigator.clipboard.writeText(t).then(
      function () { ifToast("已复制：" + t, true); },
      fallback
    );
  } else {
    fallback();
  }
}
function ifBadge(on, onTxt, offTxt) {
  return on
    ? '<span class="badge b-green">' + ifEsc(onTxt) + "</span>"
    : '<span class="badge b-gray">' + ifEsc(offTxt) + "</span>";
}
function ifBtn(act, url, label) {
  var fallback = act === "copy" ? "复制" : (act === "open" ? "打开" : "预览");
  return '<button type="button" data-act="' + act + '" data-url="' + ifEsc(url) +
    '" style="padding:4px 11px;font-size:12.5px">' + ifEsc(label || fallback) + "</button>";
}

function renderInterfacesUI() {
  var body = document.getElementById("ifBody");
  var ref = document.getElementById("ifRefresh");
  if (ref) ref.onclick = renderInterfacesUI;
  if (!body) return;
  body.innerHTML = '<p class="note">加载中…</p>';
  Promise.all([
    fetch("/api/config", { cache: "no-store" }).then(function (r) { return r.json(); }).catch(function () { return null; }),
    fetch("/api/settings", { cache: "no-store" }).then(function (r) { return r.json(); }).catch(function () { return null; }),
    // Gated endpoints are the authoritative on/off probe (200 while enabled,
    // 404 when dormant), instead of guessing the [epg] flag from /api/config.
    fetch("/api/epg/admin/status", { cache: "no-store" })
      .then(function (r) { return r.ok ? r.json() : null; })
      .catch(function () { return null; }),
    fetch("/api/epg/logos/status", { cache: "no-store" })
      .then(function (r) { return r.ok ? r.json() : null; })
      .catch(function () { return null; }),
  ]).then(function (res) {
    var cfg = (res[0] && res[0].data) || {};
    var set = (res[1] && res[1].data) || {};
    var admin = res[2];
    var logos = (res[3] && res[3].data) || null;
    var epgOn = !!admin;
    var lgMode = (logos && logos.mode) || (cfg.epg && cfg.epg.logo && cfg.epg.logo.mode) || "";
    var lgOn = epgOn && lgMode === "local";
    body.innerHTML = ifBuild(cfg, set, logos, epgOn, lgOn);
    ifBindActions(body);
    ifBindToggles(body);
  }).catch(function () {
    body.innerHTML = '<p class="note">加载失败，请点「刷新」重试</p>';
  });
}

// Right-hand cell of a table row: a status element (badge / switch) on top and
// action buttons below it, with even spacing in both directions (status ↔
// buttons 8px, button ↔ button 6px) and both groups right-aligned.
function ifRightBlock(topHtml, bottomHtml) {
  // One control row: status badge / switch on the left, actions on the right.
  // Stacking them vertically made every row two lines tall.
  var h = '<div style="display:inline-flex;flex-direction:row;align-items:center;flex-wrap:wrap;justify-content:flex-end;gap:8px">';
  if (topHtml) {
    h += '<div style="display:inline-flex;align-items:center;flex-wrap:wrap;justify-content:flex-end;gap:8px">' + topHtml + "</div>";
  }
  if (bottomHtml) {
    h += '<div style="display:inline-flex;align-items:center;flex-wrap:wrap;justify-content:flex-end;gap:6px">' + bottomHtml + "</div>";
  }
  return h + "</div>";
}

function ifRow(name, path, desc, badgeHtml, actionsHtml) {
  return "<tr><td style='white-space:nowrap;vertical-align:top'>" + name +
    "<div class='note' style='margin-top:4px;white-space:normal'>" + ifEsc(path) + "</div></td>" +
    "<td class='note' style='vertical-align:top'>" + desc + "</td>" +
    "<td style='vertical-align:top;text-align:right'>" + ifRightBlock(badgeHtml || "", actionsHtml || "") + "</td></tr>";
}
function ifToggleRow(name, on, key, path, desc, note, extra) {
  var sw = '<label class="switch" title="开/关"><input type="checkbox" data-key="' + key + '"' +
    (on ? " checked" : "") + "><span></span></label>";
  var bottom = on
    ? ifBtn("copy", ifUrl(path)) + ifBtn("open", ifUrl(path)) + (extra || "")
    : '<span class="note">已停用 · 该地址 404</span>';
  return "<tr><td style='white-space:nowrap;vertical-align:top'>" + name +
    "<div class='note' style='margin-top:4px;white-space:normal'>" + ifEsc(path) + "</div></td>" +
    "<td class='note' style='vertical-align:top'>" + desc +
    (note ? "<div style='margin-top:6px'>" + note + "</div>" : "") + "</td>" +
    "<td style='vertical-align:top;text-align:right'>" + ifRightBlock(sw, bottom) + "</td></tr>";
}

function ifBuild(cfg, set, logos, epgOn, lgOn) {
  var epg = cfg.epg || {};
  var lg = epg.logo || {};
  var m3u = set.export_m3u_enabled !== false;
  var m3uPlay = set.export_m3u_play_enabled !== false;
  var json = set.export_json_enabled !== false;
  var jsonPlay = set.export_json_play_enabled !== false;
  var txt = set.export_txt_enabled !== false;
  var txtPlay = set.export_txt_play_enabled !== false;
  var pb = cfg.playback || {};
  var curStyle = pb.export_style === "play"
    ? "Key 模式（/play 短地址）"
    : "原始地址风格（legacy）";
  var symbolicOn = pb.symbolic_enabled === true;
  var epgBadge = ifBadge(epgOn, "已开启", "已关闭（运行时开关 off → 404）");
  var bar = document.querySelector("#pane-interfaces .subtabs");
  var active = (window.omniSubtabName && window.omniSubtabName(bar)) || "epg";
  function pane(name, html) {
    return '<div class="subpane' + (name === active ? " active" : "") +
      '" data-subpane="' + name + '">' + html + "</div>";
  }

  var out = [];
  out.push('<div class="panel"><h2>节目单地址 <span class="count">XMLTV · gzip · DIYP</span></h2>');
  out.push('<table class="tbl"><tbody>');
  out.push(ifRow("XMLTV", "/epg.xml", "标准 XMLTV 全量节目单", epgBadge,
    ifBtn("copy", ifUrl("/epg.xml")) + ifBtn("open", ifUrl("/epg.xml"))));
  out.push(ifRow("XMLTV gzip", "/epg.xml.gz", "gzip 压缩，弱设备省流量", epgBadge,
    ifBtn("copy", ifUrl("/epg.xml.gz")) + ifBtn("open", ifUrl("/epg.xml.gz"))));
  out.push(ifRow("DIYP 查询", "/epg?ch=频道&date=YYYY-MM-DD", "逐频道取当日节目（date 省 = 今天）", epgBadge,
    ifBtn("copy", ifUrl("/epg?ch=频道名&date=YYYY-MM-DD"), "复制 ch") +
    ifBtn("copy", ifUrl("/epg?channel=频道名"), "复制 channel")));
  out.push("</tbody></table>");
  out.push('<p class="note" style="padding:10px 16px 14px">DIYP / 百川 填 <code>/epg</code>；超级直播填 <code>?channel=</code>；TVBox 填 <code>/epg?ch={name}&date={date}</code>；标准播放器用 /epg.xml(.gz)。未启用或数据为空返回 404。</p></div>');

  var logoHtml = [];
  logoHtml.push('<div class="panel"><h2>本地台标 <span class="count">列表里的 tvg-logo 自动引用</span></h2>');
  logoHtml.push('<table class="tbl"><tbody>');
  // Show the real public route and, when a download has succeeded, a complete
  // copy/open example. std_key already includes the detected image extension.
  var logoRows = (logos && (logos.rows || logos.registry)) || [];
  var logoOk = false, logoKey = "";
  logoRows.forEach(function (r) {
    if (!r || !r.std_key || r.status !== "ok") return;
    if (!logoOk) logoKey = r.std_key;
    logoOk = true;
  });
  var logoUrl = logoOk ? ifUrl("/logos/" + encodeURIComponent(logoKey)) : "";
  var logoActions = (lgOn && logoUrl)
    ? ifBtn("copy", logoUrl, "复制示例") + ifBtn("open", logoUrl)
    : "";
  logoHtml.push(ifRow("台标文件", "/logos/<std_key>",
    ifEsc("对外 GET 路径 = <网关地址>/logos/<std_key>；<std_key> 是托管文件名（规范化频道名 + 真实扩展名，如 cctv1.png），从「EPG / 台标」清单可查；仅本地模式且文件下载成功可访问"),
    ifBadge(lgOn, "本地模式", "关闭（需 EPG 总开关开启且台标 = 本地）"), logoActions));
  logoHtml.push("</tbody></table>");
  if (logos && (logos.mode || lg.mode)) {
    var regTxt = logoRows.length ? " · 已登记 " + logoRows.length + " 个频道" : "";
    logoHtml.push('<p class="note" style="padding:10px 16px 12px">当前模式 ' + ifEsc(logsOkMode(logos, lg)) +
      " · 托管目录 " + ifEsc(logsDir(logos, lg)) + regTxt + "</p>");
  }
  if (lgOn && logoUrl) {
    logoHtml.push('<p class="note" style="padding:0 16px 12px">可用台标示例：<code>' + ifEsc(logoUrl) +
      "</code>（复制/打开使用这台网关地址；换频道只需替换 std_key）</p>");
  } else if (lgOn) {
    logoHtml.push('<p class="note" style="padding:0 16px 12px">尚无下载成功的台标文件；补全后这里会出现可直接复制/打开的完整示例地址。</p>');
  }
  logoHtml.push("</div>");

  var listHtml = [];
  listHtml.push('<div class="panel"><h2>订阅地址 <span class="count">默认风格当前：' + ifEsc(curStyle) +
    ' · symbolic_enabled=' + (symbolicOn ? "true" : "false") + '</span></h2>');
  listHtml.push('<table class="tbl"><tbody>');
  listHtml.push(ifToggleRow("M3U 播放列表（默认风格）", m3u, "export_m3u_enabled", "/iptv.m3u",
    "每频道全部源各一条；跟随 config.toml [playback] export_style（默认 play=与下方 Key 模式相同的短地址；显式 legacy=引擎转发的运营商原始地址与参数）。含分组 / tvg-id / 本地台标与回看属性，头部 url-tvg → /epg.xml。强制原始地址：<code>?style=legacy</code>（默认 play 下匿名访问 403，需管理员 token；config 显式 legacy 或关闭 symbolic_enabled 后匿名可用）",
    "开关即时生效并持久化（缺省开）；按地址最终解析到的风格门控（legacy 用本开关、play 用下方符号列表开关）；关闭=404",
    ifBtn("view", ifUrl("/iptv.m3u"), "预览原始列表")));
  listHtml.push(ifToggleRow("M3U 符号列表（Key 模式）", m3uPlay, "export_m3u_play_enabled", "/iptv.m3u?style=play",
    "keyed 导出：<code>/play/&lt;频道key&gt;[/&lt;源key&gt;]</code>，运营商媒体地址与账号参数不出现；多源按质量优先排序（首条最清晰）；需 config.toml <code>[playback] symbolic_enabled = true</code>（默认 true；关闭时回落 legacy）。固定 Key：<code>?style=play</code>",
    "独立开关（缺省开）；关闭=404",
    ifBtn("view", ifUrl("/iptv.m3u?style=play"), "预览 keyed 列表")));
  listHtml.push(ifToggleRow("JSON 频道列表（默认风格）", json, "export_json_enabled", "/iptv.json",
    "TVBox / 影视壳订阅：name / url / logo / group / tvg / sources[]；风格跟随 <code>export_style</code>（默认 play 短地址；显式 legacy 才输出原始地址）",
    "开关即时生效并持久化（缺省开）；按最终风格门控；关闭=404",
    ifBtn("view", ifUrl("/iptv.json"), "预览原始 JSON")));
  listHtml.push(ifRow("JSON 符号列表（Key 模式）", "/iptv.json?style=play",
    "同 /iptv.json，但 url / sources[] / catchup_source 使用 /play key 地址，并附带 key / sources_detail；需 symbolic_enabled=true（默认 true；关闭回落 legacy）",
    '<label class="switch" title="开/关"><input type="checkbox" data-key="export_json_play_enabled"' +
      (jsonPlay ? " checked" : "") + "><span></span></label>",
    jsonPlay
      ? ifBtn("copy", ifUrl("/iptv.json?style=play")) + ifBtn("open", ifUrl("/iptv.json?style=play")) +
        ifBtn("view", ifUrl("/iptv.json?style=play"), "预览 keyed JSON")
      : '<span class="note">已停用 · 该地址 404</span>'));
  listHtml.push(ifToggleRow("TXT 播放列表（默认风格）", txt, "export_txt_enabled", "/iptv.txt",
    "纯文本直播源：每行 <code>频道名,URL</code>；默认带 <code>分组名,#genre#</code> 分组头（<code>?group=0</code> 关闭）；多源每源一行同名（<code>?name=indexed</code> 追加序号）；风格跟随 <code>export_style</code>（默认 play 短地址；显式 legacy 才输出原始地址）。TXT 不支持回看/台标/EPG（回看请用 M3U/JSON）",
    "开关即时生效并持久化（缺省开）；按最终风格门控；关闭=404",
    ifBtn("view", ifUrl("/iptv.txt"), "预览 TXT")));
  listHtml.push(ifRow("TXT 符号列表（Key 模式）", "/iptv.txt?style=play",
    "同 /iptv.txt，但 URL 使用 <code>/play/&lt;频道key&gt;[/&lt;源key&gt;][/&lt;HLS basename&gt;]</code> 短地址（质量优先、不含运营商参数）；同样支持 <code>?group=0</code> / <code>?name=indexed</code>；需 symbolic_enabled=true（默认 true；关闭回落 legacy）；TXT 不支持回看/台标/EPG",
    '<label class="switch" title="开/关"><input type="checkbox" data-key="export_txt_play_enabled"' +
      (txtPlay ? " checked" : "") + "><span></span></label>",
    txtPlay
      ? ifBtn("copy", ifUrl("/iptv.txt?style=play")) + ifBtn("open", ifUrl("/iptv.txt?style=play")) +
        ifBtn("view", ifUrl("/iptv.txt?style=play"), "预览 keyed TXT")
      : '<span class="note">已停用 · 该地址 404</span>'));
  listHtml.push("</tbody></table>");
  listHtml.push('<p class="note" style="padding:10px 16px 4px">说明：① 6 个入口各有独立开关（持久化、关闭后该地址返回 404）；默认风格行的开关只控制其最终解析到的风格（当前配置 ' +
    ifEsc(curStyle) + '）。② 默认（play）输出 <code>/play</code> 短地址、隐藏运营商地址/账号参数；原始地址（legacy）风格保留，仅在 config.toml 显式 <code>export_style = "legacy"</code>（或关闭 symbolic_enabled）时匿名可用；默认 play 下匿名访问 <code>?style=legacy</code> 返回 403，管理员 token/已登录控制台可预览。③ Key 模式需 <code>[playback] symbolic_enabled = true</code>（默认 true），否则 <code>?style=play</code> 回落 legacy。④ 地址以打开本页的主机为前缀，可用 <code>?base=http://公网域名:端口</code> 覆盖；列表引用本机的 /epg.xml 与 /logos/。</p></div>');

  return pane("epg", out.join("\n")) + pane("logos", logoHtml.join("\n")) + pane("playlist", listHtml.join("\n"));
}
function logsOkMode(logos, lg) {
  return logos.mode || lg.mode || "-";
}
function logsDir(logos, lg) {
  return logos.dir || lg.dir || "-";
}

function ifBindActions(root) {
  // #ifBody is re-rendered every time the 对外接口 tab is opened. The element
  // itself survives innerHTML updates, so an addEventListener() without
  // removing the previous handler stacked one listener per visit — each click
  // then ran window.open() N times (3 visits = 3 tabs). Keep exactly one.
  if (root._ifActionsHandler) root.removeEventListener("click", root._ifActionsHandler);
  root._ifActionsHandler = function (ev) {
    var el = ev.target;
    while (el && el !== root && !(el.tagName === "BUTTON" && el.getAttribute("data-act"))) {
      el = el.parentNode;
    }
    if (!el || el === root) return;
    var act = el.getAttribute("data-act");
    var url = el.getAttribute("data-url");
    if (act === "copy") ifCopyText(url);
    else if (act === "open") window.open(url, "_blank");
    else if (act === "view") ifPreviewRaw(url);
  };
  root.addEventListener("click", root._ifActionsHandler);
}
function ifBindToggles(root) {
  var toggles = root.querySelectorAll("input[data-key]");
  Array.prototype.forEach.call(toggles, function (inp) {
    inp.addEventListener("change", function () {
      var key = inp.getAttribute("data-key");
      var val = inp.checked;
      var o = {};
      o[key] = val;
      fetch("/api/settings", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(o),
      })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
          ifToast(key + " → " + (val ? "开启" : "关闭") + "（已持久化，即时生效）", true);
          var cur = (j.data || {})[key];
          if (cur !== undefined) inp.checked = !!cur;
        })
        .catch(function (e) {
          inp.checked = !val;
          ifToast("保存失败：" + e.message, false);
        });
    });
  });
}

// ---------- Raw text preview (对外接口 → 预览原始列表 / IPTV 接口 → 预览抓取) ----------
// Shows the untouched M3U / JSON / capture text in a modal so it can be read,
// copied and downloaded verbatim — this is what players actually consume.
function ifPreviewRaw(url) {
  ifToast("读取原始内容…", true);
  fetch(url, { cache: "no-store" })
    .then(function (r) {
      if (!r.ok) throw new Error("HTTP " + r.status);
      return r.text();
    })
    .then(function (t) {
      var name = url.split("/").pop().replace(/[?#].*$/, "") || "preview.txt";
      window.omniRawPreview("原始内容预览 · " + name, t, name);
    })
    .catch(function (e) { ifToast("读取失败：" + e.message, false); });
}

(function () {
  var modal = document.getElementById("rawModal");
  if (!modal) return;
  var ta = document.getElementById("rawText");
  var head = document.getElementById("rawTitle");
  var hint = document.getElementById("rawHint");
  var dlName = "preview.txt";
  function close() { modal.style.display = "none"; }
  function download() {
    var blob = new Blob([ta.value], { type: "text/plain;charset=utf-8" });
    var a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = dlName;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    setTimeout(function () { URL.revokeObjectURL(a.href); }, 5000);
  }
  document.getElementById("rawClose").addEventListener("click", close);
  document.getElementById("rawDownload").addEventListener("click", download);
  document.getElementById("rawCopy").addEventListener("click", function () {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(ta.value).then(
        function () { ifToast("已复制全文（" + ta.value.length + " 字符）", true); },
        function () { ta.select(); document.execCommand("copy"); }
      );
    } else {
      ta.select();
      document.execCommand("copy");
      ifToast("已复制全文（" + ta.value.length + " 字符）", true);
    }
  });
  modal.addEventListener("click", function (ev) { if (ev.target === modal) close(); });
  window.omniRawPreview = function (title, text, name) {
    var label = head.firstChild;
    if (label) label.nodeValue = (title || "原始内容预览") + " ";
    hint.textContent = (text || "").split(/\r?\n/).length + " 行 · " + (text || "").length + " 字符";
    ta.value = text || "";
    dlName = name || "preview.txt";
    modal.style.display = "flex";
  };
})();
