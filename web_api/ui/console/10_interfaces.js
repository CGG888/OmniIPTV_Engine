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
  return '<button type="button" data-act="' + act + '" data-url="' + ifEsc(url) +
    '" style="padding:4px 11px;font-size:12.5px">' + ifEsc(label || (act === "copy" ? "复制" : "预览")) + "</button>";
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
  var h = '<div style="display:inline-flex;flex-direction:column;align-items:flex-end;gap:8px">';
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
  var json = set.export_json_enabled !== false;
  var epgBadge = ifBadge(epgOn, "已开启", "已关闭（运行时开关 off → 404）");
  var out = [];

  out.push('<div class="panel"><h2>EPG 节目单 <span class="count">XMLTV / gzip / DIYP · 数据来自 [epg] 抓取窗口</span></h2>');
  out.push('<table class="tbl"><tbody>');
  out.push(ifRow("XMLTV", "/epg.xml", "标准 XMLTV 全量节目单（产物缓存 + 304）", epgBadge,
    ifBtn("copy", ifUrl("/epg.xml")) + ifBtn("open", ifUrl("/epg.xml"))));
  out.push(ifRow("XMLTV Gzip", "/epg.xml.gz", "gzip 压缩的 XMLTV，弱设备更省流量", epgBadge,
    ifBtn("copy", ifUrl("/epg.xml.gz")) + ifBtn("open", ifUrl("/epg.xml.gz"))));
  out.push(ifRow("DIYP 节目查询", "/epg?ch=频道名&date=YYYY-MM-DD", "DIYP/百川 逐频道取当日节目（date 可省=今天，+08:00）；<b>超级直播类</b>用 ?channel=频道名；<b>TVBox 类</b>填模板 …/epg?ch={name}&date={date}", epgBadge,
    ifBtn("copy", ifUrl("/epg?ch=频道名&date=YYYY-MM-DD"), "复制 ch") + ifBtn("copy", ifUrl("/epg?channel=频道名"), "复制 channel")));
  out.push("</tbody></table>");
  out.push('<p class="note" style="padding:10px 16px 14px">DIYP/百川/DIYP影音：EPG 地址填 ' + ifEsc("/epg") + '（客户端自动逐频道加 ?ch=&date=）；超级直播：填带 ' + ifEsc("?channel=") +
    ' 的地址；TVBox/影视壳：epg 字段填 ' + ifEsc("/epg?ch={name}&date={date}") + '；标准播放器走 /epg.xml(.gz)。抓取数据为空/未启用时返回 404。</p></div>');

  out.push('<div class="panel"><h2>台标（本地托管） <span class="count">M3U 完整版的 tvg-logo 自动引用</span></h2>');
  out.push('<table class="tbl"><tbody>');
  out.push(ifRow("本地台标", "/logos/{频道key}", "本地模式下载的台标文件（文件名 = 频道规范化 key），随 M3U/JSON 输出为 tvg-logo / logo",
    ifBadge(lgOn, "本地模式", "关闭（需 EPG 总开关开启且台标=本地）"), ""));
  out.push("</tbody></table>");
  if (logos && (logos.mode || lg.mode)) {
    var regTxt = (logos.registry && logos.registry.length) ? "已登记 " + logos.registry.length + " 个" : "";
    out.push('<p class="note" style="padding:10px 16px 12px">模式 ' + ifEsc(logsOkMode(logos, lg)) +
      " · 目录 " + ifEsc(logsDir(logos, lg)) + (regTxt ? " · " + regTxt : "") + "</p>");
  }
  out.push("</div>");

  out.push('<div class="panel"><h2>频道播放列表 <span class="count">播放地址经网关 /stream/频道号</span></h2>');
  out.push('<table class="tbl"><tbody>');
  out.push(ifToggleRow("M3U 播放列表", m3u, "export_m3u_enabled", "/iptv.m3u",
    "EXTM3U 完整版：每频道全部源各一条（当前源在前），地址为网关等价出口（组播 rtp→/rtp/、http/rtsp→引擎代理）；含 分组 / tvg-id / 本地台标，文件头 url-tvg→/epg.xml；别名 /iptv.m3u8；?simple=1 简版、?name=indexed 给同名源加序号",
    "开关即时生效并持久化（settings 表，缺省开）",
    ifBtn("view", ifUrl("/iptv.m3u"), "预览原始列表")));
  out.push(ifToggleRow("JSON 频道列表", json, "export_json_enabled", "/iptv.json",
    "TVBox/影视类壳订阅：name / url（当前源）/ logo / group / tvg / sources[]（全部源）", "开关即时生效并持久化（settings 表，缺省开）",
    ifBtn("view", ifUrl("/iptv.json"), "预览原始 JSON")));
  out.push("</tbody></table>");
  out.push('<p class="note" style="padding:10px 16px 14px">生成地址以打开本页的主机为前缀；如需对外域名，可用 ' +
    ifEsc("?base=http://公网域名:端口") + " 覆盖。播放列表引用本页主机的 /epg.xml 与 /logos/。</p></div>");
  return out.join("\n");
}
function logsOkMode(logos, lg) {
  return logos.mode || lg.mode || "-";
}
function logsDir(logos, lg) {
  return logos.dir || lg.dir || "-";
}

function ifBindActions(root) {
  root.addEventListener("click", function (ev) {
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
  });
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
