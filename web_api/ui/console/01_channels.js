// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 01_channels.js - Channel management view: search/group/paging, multi-source rows, meta editor, bulk ops, delegated row events.

  // ---------- channel management ----------
  function chanOpLabel(code, label) {
    if (label) return label;
    var k = String(code || "").trim().toLowerCase();
    return ({ telecom: "电信", ctcc: "电信", mobile: "移动", cmcc: "移动", unicast: "联通", unicom: "联通", cucc: "联通", cable: "广电", cbn: "广电", other: "其他" })[k] || "";
  }
  function chanIsUrl(v) {
    var t = String(v || "").trim().toLowerCase();
    return t.indexOf("http://") === 0 || t.indexOf("https://") === 0;
  }
  function chanLineLabel(s) {
    var name = String(s.line_name || "").trim();
    var key = String(s.line_key || "").trim();
    if (name && key && name !== key) return name + "（" + key + "）";
    return name || key;
  }
  function chanSourceMetaBadges(s) {
    var parts = [];
    var op = chanOpLabel(s.operator, s.operator_label);
    if (op) parts.push('<span class="badge b-blue" title="运营商">' + esc(op) + "</span>");
    if (s.role) parts.push('<span class="badge b-gray" title="源角色">' + esc(s.role === "official" ? "官方" : (s.role === "supplement" ? "补全" : s.role)) + "</span>");
    var line = chanLineLabel(s);
    if (line) parts.push('<span class="badge b-amber" title="线路绑定 ' + esc(s.line_key || "") + '">线路 ' + esc(line) + "</span>");
    var iface = String(s.interface_name || "").trim();
    if (iface && !chanIsUrl(iface)) parts.push('<span class="badge b-gray" title="对齐接口 ' + esc(s.owner || "") + '">' + esc(iface) + "</span>");
    else if (s.owner && !line) parts.push('<span class="badge b-gray" title="来源归属">' + esc(s.owner) + "</span>");
    return parts.length ? " " + parts.join(" ") : "";
  }
  function chanChannelOpBadges(sources) {
    var seen = {};
    var lines = {};
    (sources || []).forEach(function (s) {
      var op = chanOpLabel(s.operator, s.operator_label);
      if (op) seen[op] = true;
      var line = chanLineLabel(s);
      if (line) lines[line] = true;
    });
    var html = Object.keys(seen).map(function (op) {
      return ' <span class="badge b-blue" title="该频道含此运营商的源">' + esc(op) + "</span>";
    }).join("");
    var lineKeys = Object.keys(lines);
    if (lineKeys.length === 1) {
      html += ' <span class="badge b-amber" title="该频道源关联的线路">线路 ' + esc(lineKeys[0]) + "</span>";
    } else if (lineKeys.length > 1) {
      html += ' <span class="badge b-amber" title="该频道含多条线路的源：' + esc(lineKeys.join(" / ")) + '">多线路</span>';
    }
    return html;
  }

  // Multi-source expansion state per channel (kept across re-renders).
  var expandedIds = {};

  // Channel list browsing state (group filter / paging / selection).
  var curGroup = "__all";
  var curPage = 1;
  var pageSize = 10;
  var editCid = null;
  // Keep the open "更多" menu attached to its channel while diag snapshots
  // rebuild the cards every few seconds.
  var openMoreId = null;
  var sel = {};         // channel id -> 1 (checked)
  var curPageIds = [];  // channel ids rendered on the current page

  // ---- per-source live tracking ----
  // Only multicast (rtp) sources appear in the streaming registry. The engine
  // watchdog is the authority for 无数据/停滞 (persisted in data_status); the
  // client only computes the green 直播中 badge from real byte/packet growth,
  // so there is exactly ONE no-data verdict (server) instead of two racing
  // implementations.
  var livePrev = {};
  var liveNow = {}; // "ip:port" -> { v, grew, pps, kbps }
  // 单播 / 回看会话索引（diag 已把每个会话匹配到频道 + 1-based 源序号）：
  // uniBySource["<chId>#<源序号>"]、uniByChannel[chId]，供源表格与频道卡片标注
  // "谁正在播这一条"，与组播的观看徽标/在线观看行对齐（用户 2026-12-11 反馈）。
  var uniBySource = {};
  var uniByChannel = {};

  function refreshLive() {
    var groups = (diag && diag.streaming && diag.streaming.channels) || [];
    var seen = {};
    var now = Date.now();
    groups.forEach(function (sg) {
      var key = sg.multicast_ip + ":" + sg.port;
      var v = (sg.subscribers || []).length;
      var pk = sg.packets_total || 0;
      var bt = sg.bytes_total || 0;
      var p = livePrev[key];
      var grew = !!p && (pk > p.packets || bt > p.bytes);
      livePrev[key] = { packets: pk, bytes: bt, ts: now };
      if (v > 0) {
        seen[key] = 1;
        var dt = p && p.ts ? (now - p.ts) / 1000 : 0;
        var pps = p && dt > 0 ? Math.max(0, (pk - p.packets) / dt) : 0;
        var kbps = p && dt > 0 ? Math.max(0, (bt - p.bytes) * 8 / 1000 / dt) : 0;
        liveNow[key] = { v: v, grew: grew, pps: pps, kbps: kbps };
      } else {
        delete liveNow[key];
      }
    });
    Object.keys(livePrev).forEach(function (k) { if (!seen[k]) delete livePrev[k]; });

    // 单播 / 回看：与组播同样的"这些源正在被播"视图。后端把会话匹配回
    // 「频道 id + 1-based 源序号」（见 handlers::match_unicast_channel），
    // 这里按频道与源各建索引；未登记频道的会话只在 /status 出现。
    uniBySource = {};
    uniByChannel = {};
    ((diag && diag.streaming && diag.streaming.unicast) || []).forEach(function (u) {
      var c = u.channel;
      if (!c || c.id == null) return;
      var rec = {
        peer: u.peer || "-",
        mode: u.mode || "live",
        modeTxt: u.mode === "live" ? "直播" : (u.mode === "timeshift" ? "时移" : "回看"),
        kind: u.kind || "",
        index: c.index,
        age_secs: u.age_secs || 0,
      };
      (uniByChannel[c.id] = uniByChannel[c.id] || []).push(rec);
      if (c.index != null) {
        var sk = c.id + "#" + c.index;
        (uniBySource[sk] = uniBySource[sk] || []).push(rec);
      }
    });
  }

  function fmtRateKbps(k) {
    if (k >= 1024) return (k / 1024).toFixed(2) + " Mbps";
    return Math.max(0, Math.round(k)) + " kbps";
  }

  // Live badge: green only when bytes/packets are actually growing. The red
  // 无数据 / amber 停滞 verdicts come exclusively from the server data_status.
  function liveBadge(key) {
    var st = key ? liveNow[key] : null;
    if (!st || !st.grew) return "";
    return ' <span class="badge b-green" title="' + st.pps.toFixed(0) +
      " pps · " + fmtRateKbps(st.kbps) + '">直播中</span>';
  }

  // Live viewing sessions that belong to logical channel `chId`, matched via
  // the /api/diag channel tag. 单播 / 回看走的是代理会话表（不是组播注册表），
  // 但后端同样把会话匹配回频道，所以这里把两类合并成同一行"在线观看"。
  function sessionInfo(chId) {
    var st = (diag && diag.streaming && diag.streaming.channels) || [];
    var hits = st.filter(function (sg) {
      return sg.channel && sg.channel.id === chId && (sg.subscribers || []).length > 0;
    });
    var parts = hits.map(function (sg) {
      var subs = (sg.subscribers || []).map(function (s) {
        return '<span style="color:var(--accent-ink);font-family:var(--mono)">' +
          esc(s.peer) + "</span> (" + fmtDur(s.connected_secs) + ")";
      });
      return esc(sg.multicast_ip) + ":" + sg.port +
        " · " + (sg.lifecycle === "active" ? "播放中" : sg.lifecycle) +
        " · " + subs.join(", ");
    });
    (uniByChannel[chId] || []).forEach(function (u) {
      parts.push('<span style="color:var(--accent-ink);font-family:var(--mono)">' +
        esc(u.peer) + "</span> · 单播" + (u.index != null ? " 源" + u.index : "") +
        " · " + u.modeTxt + " (" + fmtDur(u.age_secs) + ")");
    });
    if (!parts.length) return "";
    return "在线观看: " + parts.join("　|　");
  }

  // Extract "ip:port" of a multicast source URL. Accepts both native forms
  // (rtp://… / udp://… with optional iface@) and the HTTP-proxy form
  // (http://host:port/rtp/<ip>:<port>). Returns null when not multicast.
  function srcAddr(url) {
    var s = String(url || "");
    var m = /^(?:rtp|udp):\/\/(?:[^@]+@)?(\d+\.\d+\.\d+\.\d+):(\d+)/i.exec(s)
      || /\/rtp\/(\d+\.\d+\.\d+\.\d+):(\d+)/.exec(s);
    return m ? m[1] + ":" + m[2] : null;
  }

  // Source family: the API's explicit `source_type` wins; legacy rows without
  // it fall back to the old URL-shape inference.
  function srcType(s) {
    var t = String((s && s.source_type) || "").trim().toLowerCase();
    if (t === "multicast") return "multicast";
    if (t === "unicast") return "unicast";
    var u = String((s && s.url) || "");
    return (/^(?:rtp|udp|igmp):\/\//i.test(u) ||
      /\/(?:rtp|udp|live)\/\d+\.\d+\.\d+\.\d+:\d+/i.test(u)) ? "multicast" : "unicast";
  }
  function srcObject(s) {
    return { url: s.url, source_type: srcType(s) };
  }

  // ---- group filter, paging and logo helpers ----
  function buildGroupOptions(list) {
    var sel = $("grpSel");
    var want = curGroup;
    var seen = {};
    list.forEach(function (c) { if (c.group) seen[c.group] = 1; });
    var hasNone = list.some(function (c) { return !c.group; });
    var html = '<option value="__all">全部分组</option>';
    if (hasNone) html += '<option value="__none">未分组</option>';
    Object.keys(seen).sort().forEach(function (g) {
      html += '<option value="' + esc(g) + '">' + esc(g) + "</option>";
    });
    sel.innerHTML = html;
    var ok = want === "__all" || (want === "__none" ? hasNone : seen[want]);
    sel.value = ok ? want : "__all";
    curGroup = sel.value;
  }

  // Logo display: channels WITH a logo show only the logo image; the letter
  // placeholder only appears when there is no logo or the image fails to load.
  function logoHtml(name, logo) {
    var letter = esc(String(name || "?").trim().charAt(0) || "?");
    if (!logo) {
      return '<span class="logo-box"><span class="logo-letter">' + letter + "</span></span>";
    }
    return '<span class="logo-box"><img class="logo-img" src="' + esc(logo) +
      '" alt="" onerror="this.remove();var s=this.nextElementSibling;if(s){s.style.display=&#39;flex&#39;}">' +
      '<span class="logo-letter" style="display:none">' + letter + "</span></span>";
  }

  function setMetaLockBoxes(locks) {
    var set = Array.isArray(locks) ? locks : [];
    $("mLockName").checked = set.indexOf("name") >= 0;
    $("mLockGroup").checked = set.indexOf("group") >= 0;
    $("mLockLogo").checked = set.indexOf("logo") >= 0;
    $("mLockTvg").checked = set.indexOf("tvg_id") >= 0;
  }
  // Ownership, not address family, decides who may use the legacy channel-wide
  // FCC write. Historical untagged manual rows share the default manual scope.
  function hasMixedSourceOwners(sources) {
    var first = null;
    for (var i = 0; i < sources.length; i++) {
      var s = sources[i] || {};
      var role = String(s.role || "").trim().toLowerCase();
      var owner = String(s.owner || "").trim().toLowerCase();
      var region = String(s.region || "").trim().toLowerCase();
      var key = (!role && !owner && !region)
        ? "manual\u0000manual\u0000"
        : role + "\u0000" + owner + "\u0000" + region;
      if (first === null) first = key;
      else if (first !== key) return true;
    }
    return false;
  }
  // Human-readable logo registry state for the edit modal (status comes from
  // /api/diag: ok / pending / missing / none).
  function logoStatusMeta(status, hasLogo) {
    if (!hasLogo) return { cls: "b-gray", txt: "未设置", tip: "该频道当前没有台标，可在下方填入图片地址补全" };
    if (status === "ok") return { cls: "b-green", txt: "已就绪", tip: "台标已就绪，列表中可直接显示" };
    if (status === "pending") return { cls: "b-amber", txt: "等待下载", tip: "保存后由引擎在后台下载并转为本地托管" };
    if (status === "retry") return { cls: "b-amber", txt: "等待重试", tip: "上次下载未完成，引擎会自动重试" };
    if (status === "missing") return { cls: "b-red", txt: "下载失败", tip: "上次下载失败：可检查图片地址，或直接保存新地址后重新尝试" };
    return { cls: "b-gray", txt: "已设置", tip: "台标地址已填写" };
  }
  function refreshLogoEditorStatus() {
    var badge = $("mLogoStatus"), input = $("mLogo");
    if (!badge || !input) return;
    var cur = (input.value || "").trim();
    var initial = (input.dataset.initial || "").trim();
    if (cur !== initial) {
      badge.className = "badge b-blue";
      badge.textContent = cur ? "修改待保存" : "将移除台标";
      badge.title = "保存后生效";
      return;
    }
    var info = logoStatusMeta(input.dataset.status, !!cur);
    badge.className = "badge " + info.cls;
    badge.textContent = info.txt;
    badge.title = info.tip;
  }
  function updateLogoPreview() {
    var box = $("mLogoPreview"), input = $("mLogo");
    if (!box || !input) return;
    var url = (input.value || "").trim();
    box.innerHTML = "";
    if (!url) {
      var empty = document.createElement("div");
      empty.className = "logo-preview-empty";
      var letter = document.createElement("span");
      letter.className = "logo-preview-letter";
      letter.textContent = String($("mName").value || "?").trim().charAt(0) || "?";
      var cap = document.createElement("small");
      cap.textContent = "暂无台标";
      empty.appendChild(letter);
      empty.appendChild(cap);
      box.appendChild(empty);
      return;
    }
    var img = document.createElement("img");
    img.alt = "台标预览";
    img.onerror = function () {
      box.innerHTML = '<div class="logo-preview-fail"><span>暂时无法预览</span><small>保存后由引擎尝试下载</small></div>';
    };
    img.src = url;
    box.appendChild(img);
  }
  function updateSourcesCount() {
    var el = $("mSourcesCount"), tm = $("mSourcesM"), tu = $("mSourcesU");
    if (!el || !tm || !tu) return;
    function lines(ta) {
      return String(ta.value || "").split(/\r?\n/).filter(function (s) { return s.trim().length > 0; });
    }
    var m = lines(tm).length, u = lines(tu).length;
    el.textContent = (m + u) + " 条源（组播 " + m + " · 单播 " + u + "）";
  }
  function closeOpenMore() {
    openMoreId = null;
    document.querySelectorAll("#chBody .chan-more[open]").forEach(function (d) { d.open = false; });
  }
  function openMeta(c, focusField) {
    closeOpenMore();
    editCid = c.id;
    $("mName").value = c.name || "";
    $("mGroup").value = c.group || "";
    var logo = c.logo || "";
    var logoInput = $("mLogo");
    logoInput.value = logo;
    logoInput.dataset.initial = logo;
    logoInput.dataset.status = c.logo_status || (logo ? "pending" : "none");
    logoInput.dataset.dirty = "0";
    $("mTvgId").value = c.tvg_id || "";
    setMetaLockBoxes(c.meta_locks || []);
    var fccEl = $("mFcc");
    var mixedOwners = hasMixedSourceOwners(c.sources || []);
    var fccHint = $("mFccHint");
    if (fccHint) {
      if (mixedOwners) {
        fccHint.textContent = "该频道包含多个来源归属，无法统一改写：请在各条源地址里分别修改 ?fcc= 参数。";
      } else {
        fccHint.innerHTML = "单归属频道修改时重盖组播源；多来源请在各自的源地址里改 <code>?fcc=</code>";
      }
    }
    var fccShown = mixedOwners ? "" : (c.fcc_server || "");
    fccEl.value = fccShown;
    fccEl.disabled = mixedOwners;
    fccEl.dataset.mixed = mixedOwners ? "1" : "0";
    // Save only an explicit edit of the legacy field. Unchanged sources keep
    // their own ?fcc= even when several sources disagree and the summary is "".
    fccEl.dataset.initial = fccShown;
    // `0` = the stored value is still being fetched; save must not send an
    // empty fcc_server in that window (it would clear the channel's ?fcc=).
    fccEl.dataset.loaded = c.fcc_server === undefined ? "0" : "1";
    if (c.fcc_server === undefined) {
      // The list payload is the cheap view; pull full meta so the dialog shows
      // the stored FCC server even when the list endpoint was loaded without
      // `meta=1`.
      fetch("/api/channels/" + c.id + "?meta=1", { cache: "no-store" })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (j && j.success === true && editCid === c.id && j.data) {
            if (fccEl.dataset.mixed !== "1") {
              fccEl.value = j.data.fcc_server || "";
              fccEl.dataset.initial = fccEl.value;
            }
            fccEl.dataset.loaded = "1";
            $("mGroup").value = j.data.group || $("mGroup").value;
            if (logoInput.dataset.dirty !== "1") {
              var serverLogo = j.data.logo || "";
              logoInput.value = serverLogo;
              logoInput.dataset.initial = serverLogo;
              logoInput.dataset.status = j.data.logo_status || c.logo_status || (serverLogo ? "pending" : "none");
              refreshLogoEditorStatus();
              updateLogoPreview();
            }
            $("mTvgId").value = j.data.tvg_id || $("mTvgId").value;
          }
        })
        .catch(function () {});
    }
    var mcastLines = [], uniLines = [];
    (c.sources || []).forEach(function (s) {
      if (srcType(s) === "multicast") mcastLines.push(s.url || "");
      else uniLines.push(s.url || "");
    });
    $("mSourcesM").value = mcastLines.join("\n");
    $("mSourcesU").value = uniLines.join("\n");
    updateSourcesCount();
    var pa = $("mEpgProvider"), pk = $("mEpgKey");
    if (pa) pa.value = "";
    if (pk) pk.value = "";
    $("metaSub").textContent = "频道 #" + c.id + " · " + (c.sources || []).length +
      " 个源 · " + (c.group ? c.group : "未分组") + " · 在此补全台标并维护频道信息";
    var mb = $("metaModal").querySelector(".meta-body");
    if (mb) mb.scrollTop = 0;
    refreshLogoEditorStatus();
    updateLogoPreview();
    $("metaModal").style.display = "flex";
    loadAliases(c.id);
    loadEpgToday(c.id);
    if (focusField === "logo") {
      // Entered from the EPG / logo management view: bring the logo editor
      // into view and put the caret in the URL field so a missing logo can
      // be completed immediately without hunting through the form.
      setTimeout(function () {
        if (editCid !== c.id) return;
        var section = $("metaModal").querySelector(".meta-logo-section");
        if (section && section.scrollIntoView) section.scrollIntoView({ block: "center" });
        var input = $("mLogo");
        if (input) { input.focus(); input.select(); }
      }, 80);
    }
  }
  // Today EPG of a logical channel (right column of the edit modal). Resolves
  // every key (tvg-id + aliases) server-side via /api/epg/channel/:id/programs.
  function fmtHhmm(epoch) {
    if (epoch == null) return "-";
    return new Date((epoch + 8 * 3600) * 1000).toISOString().slice(11, 16);
  }
  function loadEpgToday(cid) {
    var box = $("mEpgToday");
    if (!box) return;
    box.innerHTML = '<p class="note">加载今日 EPG…</p>';
    fetch("/api/epg/channel/" + cid + "/programs", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) {
          var msg = (j && j.error) || "请求失败";
          box.innerHTML = '<p class="note">' + (msg.indexOf("disabled") >= 0
            ? "EPG 功能未启用（[epg].enabled=false）" : esc(msg)) + "</p>";
          return;
        }
        var progs = (j.data && j.data.programs) || [];
        var date = (j.data && j.data.date) || "";
        if (!progs.length) {
          box.innerHTML = '<p class="note">' + date + " 当日无节目 —— 需先绑定 EPG 别名并抓取。</p>";
          return;
        }
        var hh = ['<table style="width:100%;border-collapse:collapse"><thead><tr>' +
          '<th style="text-align:left;padding:2px 4px">时间</th><th style="text-align:left;padding:2px 4px">节目</th>' +
          '<th style="text-align:left;padding:2px 4px">源</th></tr></thead><tbody>'];
        progs.forEach(function (p) {
          var t = fmtHhmm(p.start_time) + "–" + fmtHhmm(p.end_time);
          var extra = (p.provider ? ' <span class="grp-badge">' + esc(p.provider) + "</span>" : "");
          hh.push("<tr><td style='padding:3px 6px;white-space:nowrap;color:var(--accent-ink)'>" + esc(t) +
            "</td><td style='padding:3px 6px'>" + esc(p.program_name) +
            (p.description ? '<div style="color:var(--ink-3);font-size:12px">' + esc(p.description) + "</div>" : "") +
            "</td><td style='padding:3px 6px'>" + extra + "</td></tr>");
        });
        hh.push("</tbody></table>");
        box.innerHTML = hh.join("");
      })
      .catch(function () { box.innerHTML = '<p class="note">网络错误</p>'; });
  }
  function loadAliases(cid) {
    fetch("/api/channels/" + cid + "?meta=1", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (j && j.success === true) {
          if (editCid === cid && j.data && Array.isArray(j.data.meta_locks)) {
            setMetaLockBoxes(j.data.meta_locks);
          }
          renderEpgAliasList(cid, (j.data && j.data.aliases) || []);
        }
      })
      .catch(function () {});
  }
  function renderEpgAliasList(cid, list) {
    var box = $("mEpgAliasList");
    if (!box) return;
    if (!list.length) { box.innerHTML = "现有 EPG 别名：无"; box.onclick = null; return; }
    var rows = list.map(function (a) {
      return "<span class='grp-badge'>" + esc(a.provider) + " = " + esc(a.epg_key) +
        " (" + esc(a.source) + ")</span> " +
        '<button type="button" class="alias-rm" data-prov="' + esc(a.provider) +
        '" data-key="' + esc(a.epg_key) + '">移除</button>';
    });
    box.innerHTML = "现有 EPG 别名：<br>" + rows.join("<br>");
    box.onclick = function (ev) {
      var t = ev.target;
      if (!t || !t.classList || !t.classList.contains("alias-rm")) return;
      var prov = t.getAttribute("data-prov");
      var key = t.getAttribute("data-key");
      fetch("/api/channels/" + cid + "/meta", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ epg_aliases: [{ provider: prov, epg_key: key, remove: true }] }),
      })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) throw new Error((j && j.error) || "移除失败");
          loadAliases(cid);
          loadEpgToday(cid);
        })
        .catch(function (e) { alert("移除失败: " + e.message); });
    };
  }
  function closeMeta() {
    $("metaModal").style.display = "none";
    editCid = null;
  }
  function saveMeta() {
    var name = ($("mName").value || "").trim();
    if (!name) { alert("频道名称不能为空"); return; }
    function readLines(id) {
      return $(id).value.split(/\r?\n/)
        .map(function (s) { return s.trim(); })
        .filter(function (s) { return s.length > 0; });
    }
    var mUrls = readLines("mSourcesM");
    var uUrls = readLines("mSourcesU");
    if (!mUrls.length && !uUrls.length) { alert("源地址至少需要一行"); return; }
    // Duplicate URLs are legitimate: the backend keeps them as distinct sources
    // (`plan_rewritten_source_identity` assigns each its own stable id), which
    // is how one address ends up owned by both an official account and a
    // supplement. Blocking the save here locked every such channel out of the
    // editor, so the check is gone.
    // Multicast box first, then unicast; within each box the typed order is
    // the source priority. Surviving URLs keep their stable source id and the
    // active source follows its id on the backend.
    var sources = mUrls.map(function (u) {
      return { url: u, source_type: "multicast" };
    }).concat(uUrls.map(function (u) {
      return { url: u, source_type: "unicast" };
    }));
    var btn = $("mSave");
    btn.disabled = true;
    var oldLogo = ($("mLogo").dataset.initial || "").trim();
    var payload = {
      name: name,
      group: $("mGroup").value.trim(),
      logo: $("mLogo").value.trim(),
      tvg_id: $("mTvgId").value.trim(),
      sources: sources,
      lock_meta: [],
      unlock_meta: [],
    };
    [["name", "mLockName"], ["group", "mLockGroup"], ["logo", "mLockLogo"], ["tvg_id", "mLockTvg"]]
      .forEach(function (pair) {
        payload[$(pair[1]).checked ? "lock_meta" : "unlock_meta"].push(pair[0]);
      });
    // Mixed-owner channels edit FCC in each source URL. For single-owner ones,
    // send only an explicit change so a plain save never restamps stale values.
    var fccEl = $("mFcc");
    if (fccEl && fccEl.dataset.mixed !== "1"
        && ((fccEl.dataset.loaded === "1" && fccEl.value.trim() !== (fccEl.dataset.initial || ""))
          || (fccEl.dataset.loaded !== "1" && fccEl.value.trim()))) {
      payload.fcc_server = fccEl.value.trim();
    }
    var paEl = $("mEpgProvider"), pkEl = $("mEpgKey");
    var pa = paEl ? (paEl.value || "").trim() : "";
    var pk = pkEl ? (pkEl.value || "").trim() : "";
    if (pa && pk) payload.epg_aliases = [{ provider: pa, epg_key: pk }];
    fetch("/api/channels/" + editCid + "/meta", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        closeMeta();
        loadDiag(function () { renderChannels(); });
        // In local logo mode the engine downloads the new image in the
        // background. Re-poll shortly after so the card badge switches from
        // pending to ok without requiring a manual refresh.
        if (payload.logo !== oldLogo && payload.logo) {
          [1200, 3200, 6500].forEach(function (ms) {
            setTimeout(function () {
              if (diag) loadDiag(function () { renderChannels(); });
            }, ms);
          });
        }
      })
      .catch(function (e) { alert("保存失败: " + e.message); })
      .finally(function () { btn.disabled = false; });
  }

  // Remove one source from a channel (channel metadata PATCH). DB play-status
  // for the channel is cleared server-side so indices stay meaningful.
  async function removeSourceFrom(c, idx) {
    var srcs = (c.sources || []).slice();
    if (idx < 0 || idx >= srcs.length) return;
    if (srcs.length <= 1) { alert("频道至少需要一个源"); return; }
    if (!(await window.uiConfirm("从频道「" + c.name + "」移除源 #" + (idx + 1) + "？\n" + srcs[idx].url,
      { title: "移除源", okText: "移除" }))) return;
    var keep = srcs.map(srcObject);
    keep.splice(idx, 1);
    fetch("/api/channels/" + c.id + "/meta", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: c.name || "",
        group: (c.group != null ? c.group : "") || "",
        logo: (c.logo != null ? c.logo : "") || "",
        tvg_id: (c.tvg_id != null ? c.tvg_id : "") || "",
        sources: keep,
      }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "移除失败");
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("移除失败: " + e.message); });
  }

  // Set (or clear) one source's catch-up template. The playlist supplies these
  // on import (`catchup-source=`); this is the manual path for lists that do not
  // carry one. Only unicast sources can replay an operator window, so the dialog
  // says so when the address is multicast.
  async function editSourceCatchup(c, idx) {
    var srcs = (c.sources || []).slice();
    if (idx < 0 || idx >= srcs.length) return;
    var s = srcs[idx];
    var unicast = srcType(s) === "unicast";
    var tpl = await window.uiPrompt(
      "为源 #" + (idx + 1) + " 设置回看模板（catchup-source）。\n" +
        "留空并保存 = 清除该源的回看标记。\n" +
        "模板里的 ${(b)…} / ${(e)…} 占位符由播放器填充，引擎原样保留。\n" +
        "也可以只写参数段（如 ?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}）：\n" +
        "导出时会标成 catchup=\"append\"，由播放器拼到直播地址后（SrcBox / TiviMate 同规则）。\n" +
        (unicast ? "" : "⚠ 当前地址不是单播（HTTP/RTSP），组播源无法回看。\n") +
        s.url,
      {
        title: "回看模板",
        value: s.catchup_source || "",
        okText: "保存",
        placeholder: "http://网关/http/host:port/id/index.m3u8?starttime=${(b)yyyyMMddHHmmss}",
      }
    );
    if (tpl === null) return;
    fetch("/api/channels/" + c.id + "/meta", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: c.name || "",
        group: (c.group != null ? c.group : "") || "",
        logo: (c.logo != null ? c.logo : "") || "",
        tvg_id: (c.tvg_id != null ? c.tvg_id : "") || "",
        sources: srcs.map(srcObject),
        // Keyed by URL: the backend keeps every other source's metadata as-is.
        catchup: [{ url: s.url, source: tpl, days: s.catchup_days || undefined }],
      }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("保存回看模板失败: " + e.message); });
  }

  // Manually correct (or clear) one source's quality tail. Clearing removes
  // `tag` and `quality` so the source becomes a probe candidate again.
  async function editSourceLabel(c, idx) {
    var srcs = (c.sources || []).slice();
    if (idx < 0 || idx >= srcs.length) return;
    var s = srcs[idx];
    var extra = s.extra || {};
    var details = [];
    if (extra.width != null && extra.height != null) {
      details.push("实测 " + extra.width + "×" + extra.height);
    }
    if (extra.codec) details.push("编码 " + extra.codec);
    if (extra.quality) details.push("画质 " + extra.quality);
    if (extra.portal_tag) details.push("原抓取标签 " + extra.portal_tag);
    var tag = String(extra.tag || "").trim();
    var val = await window.uiPrompt(
      "为源 #" + (idx + 1) + " 设置画质尾标（导出时写在 URL 行尾 $ 之后）。\n" +
        "格式：<模式>-<画质>，如 组播-HD / 单播-UHD；留空保存 = 清除标签，之后可重新用「补缺探测」。\n" +
        (details.length ? "当前信息：" + details.join(" · ") + "\n" : "") +
        s.url,
      {
        title: "画质尾标",
        value: tag,
        okText: "保存",
        placeholder: srcType(s) === "multicast" ? "组播-HD" : "单播-HD",
      }
    );
    if (val === null) return;
    fetch("/api/channels/" + c.id + "/meta", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        sources: srcs.map(srcObject),
        labels: [{ url: s.url, tag: String(val).trim() }],
      }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("保存画质尾标失败: " + e.message); });
  }

  // SPS quality probe: one channel (missing labels only) or the whole library
  // (missing only by default, all=true re-measures and wins over old tags).
  async function probeChannelQuality(c, btn) {
    if (!(await window.uiConfirm(
      "对频道「" + c.name + "」中没有画质标签的源做 SPS 探测？\n" +
        "探测会真实拉流（4K 单路约 24 Mbps），已有标签的源会自动跳过。\n" +
        "若提示未启用，请先到 设置 → 服务器/网络参数 开启「质量探测」并重启引擎。",
      { title: "补缺探测", okText: "开始探测", danger: false }
    ))) return;
    setBusy(btn, true);
    fetch("/api/channels/" + c.id + "/quality-probe", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "探测失败");
        var items = (j.data && j.data.sources) || [];
        var okN = 0, failN = 0, skipN = 0, reasons = [];
        items.forEach(function (it) {
          if (it.skipped) skipN += 1;
          else if (it.ok) okN += 1;
          else { failN += 1; if (it.reason) reasons.push("源" + (it.index + 1) + "：" + it.reason); }
        });
        alert("频道「" + c.name + "」探测完成：成功 " + okN + " · 失败 " + failN +
          " · 跳过（已有标签）" + skipN +
          (reasons.length ? "\n" + reasons.slice(0, 4).join("\n") : ""));
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("探测失败：" + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  async function probeAllChannels(all) {
    var btn = $(all ? "probeAll" : "probeMissing");
    var msg = all
      ? "对全部频道的全部源强制重测？\n会真实拉流并持续一段时间（上次全量约 4 分钟）；已有标签与实测数据不会被覆盖，仅补全缺失字段。"
      : "只对没有画质标签的源做补缺探测？\n会真实拉流并占用 IPTV 专网带宽；已有标签的源自动跳过。\n若提示未启用，请先到 设置 → 服务器/网络参数 开启「质量探测」并重启引擎。";
    if (!(await window.uiConfirm(msg, {
      title: all ? "全量重测" : "补缺探测",
      okText: all ? "开始全量重测" : "开始补缺探测",
      danger: all,
    }))) return;
    setBusy(btn, true);
    fetch("/api/channels/quality-probe" + (all ? "?all=1" : ""), { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "探测失败");
        var d = j.data || {};
        alert("质量探测完成：实际探测 " + (d.probed || 0) + " · 成功 " + (d.ok || 0) +
          " · 失败 " + (d.failed || 0) + " · 跳过已有标签 " + (d.skipped || 0));
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("探测失败：" + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  function renderChannels() {
    if (!isPaneActive("channels")) return; // only (re)draw while this pane is visible
    var body = $("chBody");
    body.innerHTML = "";
    var list = (diag && diag.channels) || [];
    buildGroupOptions(list);
    // Deep link from the EPG / logo registry: open the channel editor on the
    // logo field. Reset list filters so the target is visible behind the modal;
    // if it is not in the cached snapshot, pull diag once and retry.
    var pendingEdit = window.__channelEditTarget;
    var pendingOpen = null;
    if (pendingEdit && pendingEdit.id != null) {
      var target = null;
      list.forEach(function (c) { if (String(c.id) === String(pendingEdit.id)) target = c; });
      if (!target) {
        if (!pendingEdit.refreshRequested) {
          pendingEdit.refreshRequested = true;
          loadDiag(function () { if (isPaneActive("channels")) renderChannels(); });
          return;
        }
        window.__channelEditTarget = null;
        pendingEdit = null;
      } else {
        pendingOpen = target;
        pendingEdit.target = target;
        $("chSearch").value = "";
        curGroup = "__all";
        $("grpSel").value = "__all";
        if ($("epgFlt")) $("epgFlt").value = "all";
      }
    }
    // Group jump requested from the EPG tab coverage panel.
    var jg = window.__epgJumpGroup;
    if (jg) {
      window.__epgJumpGroup = null;
      var gsel = $("grpSel");
      if (gsel && list.some(function (c) { return c.group === jg; })) {
        gsel.value = jg;
        curGroup = jg;
      }
    }

    var q = ($("chSearch").value || "").trim().toLowerCase();
    var base = q
      ? list.filter(function (c) { return String(c.name).toLowerCase().indexOf(q) >= 0; })
      : list.slice();
    if (curGroup === "__none") {
      base = base.filter(function (c) { return !c.group; });
    } else if (curGroup !== "__all") {
      base = base.filter(function (c) { return c.group === curGroup; });
    }
    // EPG/logo/catch-up filter (badge data from /api/diag per-channel fields).
    var epgFlt = $("epgFlt");
    var ef = epgFlt ? epgFlt.value : "all";
    if (ef === "no_epg") {
      base = base.filter(function (c) { return !c.has_epg; });
    } else if (ef === "no_logo") {
      base = base.filter(function (c) { return c.logo_status !== "ok"; });
    } else if (ef === "catchup") {
      base = base.filter(function (c) { return !!c.catchup; });
    } else if (ef === "no_catchup") {
      base = base.filter(function (c) { return !c.catchup; });
    }
    if (pendingEdit && pendingEdit.target) {
      var targetIdx = base.indexOf(pendingEdit.target);
      if (targetIdx >= 0) curPage = Math.floor(targetIdx / pageSize) + 1;
    }
    $("chEmpty").style.display = list.length ? "none" : "block";

    if (!base.length) {
      body.innerHTML = '<div class="empty">' +
        (list.length ? "该分组下无匹配频道" : "暂无频道 —— 点击「导入 M3U」按钮导入播放列表") + "</div>";
      $("chStat").textContent = "共 " + list.length + " 个频道";
      $("pgInfo").textContent = "-";
      return;
    }

    var pages = Math.max(1, Math.ceil(base.length / pageSize));
    if (curPage > pages) curPage = pages;
    if (curPage < 1) curPage = 1;
    var start = (curPage - 1) * pageSize;
    var slice = base.slice(start, start + pageSize);
    curPageIds = slice.map(function (c) { return c.id; });
    $("pgInfo").textContent = curPage + " / " + pages + " 页";
    $("chStat").textContent = "共 " + list.length + " 个频道 · 筛选 " + base.length + " 个";

    // multicast addr -> current viewer count (any channel, from /api/diag).
    var online = {};
    ((diag && diag.streaming && diag.streaming.channels) || []).forEach(function (sg) {
      var n = (sg.subscribers || []).length;
      if (n > 0) online[sg.multicast_ip + ":" + sg.port] = n;
    });

    slice.forEach(function (c) {
      var srcs = c.sources || [];
      var activeIdx = c.active_source != null ? c.active_source : 0;
      if (activeIdx < 0 || activeIdx >= srcs.length) activeIdx = 0;
      var cb = c.circuit || {};
      var cbBadge = cb.open
        ? '<span class="badge b-red">熔断</span>'
        : (cb.failures ? '<span class="badge b-amber">失败 ' + cb.failures + "</span>" : "");
      var epgBadges = c.has_epg
        ? '<span class="badge b-green" title="该频道有 EPG 节目">EPG</span>'
        : '<span class="badge b-gray" title="无 EPG 节目">无EPG</span>';
      var ls = c.logo_status || (c.logo ? "pending" : "none");
      var lsCls = ls === "ok" ? "b-green" : (ls === "missing" ? "b-red" : (ls === "pending" || ls === "retry" ? "b-amber" : "b-gray"));
      var lsTxt = ls === "ok" ? "台标✓" : (ls === "none" ? "无台标" : (ls === "missing" ? "台标失败" : "台标" + ls));
      var logoBadge = '<span class="badge ' + lsCls + '" title="logo_registry: ' + esc(ls) + '">' + lsTxt + "</span>";
      // Catch-up badge: the diag flag already means "a **unicast** source of this
      // channel declares a replay window", so it never advertises something the
      // playlist cannot actually replay (multicast sources are excluded).
      var catchupBadge = c.catchup
        ? ' <span class="badge b-amber" title="该频道有单播源可回看（清单声明 catchup-source，或引擎按 [timeshift] 兜底生成）；导出的 /iptv.m3u 会带 catchup 标签。纯组播频道不会有此标记">回看</span>'
        : "";
      // 该频道此刻有单播 / 回看代理会话在播（与组播的"观看"徽标同一数据源：
      // /api/diag 的 streaming.unicast[].channel）。
      var uniPlayBadge = (uniByChannel[c.id] || []).length
        ? ' <span class="badge b-blue" title="单播 / 回看代理会话正在播放该频道">单播播放中</span>'
        : "";
      // FCC badge: this channel's multicast sources carry the operator FCC
      // server (`?fcc=<ip:port>`), so the player can fast-zap from the unicast
      // burst instead of waiting for the next multicast I-frame.
      var fccBadge = c.fcc_server
        ? ' <span class="badge b-blue" title="FCC 服务器 ' + esc(c.fcc_server) + '：组播源带 ?fcc=，起播先走加速">FCC</span>'
        : "";
      var isExpanded = !!expandedIds[c.id];

      var box = document.createElement("article");
      box.className = "chan-card" + (isExpanded ? " is-open" : "");
      box.setAttribute("data-id", c.id);

      var head = document.createElement("div");
      head.className = "chan-main";
      head.innerHTML =
        '<label class="chk chan-check" title="选择频道">' +
        '<input type="checkbox" class="chkSel" data-id="' + c.id + '"></label>' +
        '<div class="chan-logo">' + logoHtml(c.name, c.logo) + "</div>" +
        '<div class="chan-info">' +
        '<div class="chan-title-row">' +
        '<span class="chan-name" title="' + esc(c.name) + '">' + esc(c.name) + "</span>" +
        (c.group ? '<span class="grp-badge chan-group">' + esc(c.group) + "</span>" : "") +
        '<span class="chan-id">#' + (c.id != null ? c.id : "-") + "</span>" +
        "</div>" +
        '<div class="chan-badges">' + epgBadges + logoBadge + cbBadge + catchupBadge + fccBadge + uniPlayBadge + chanChannelOpBadges(srcs) + "</div>" +
        "</div>" +
        '<div class="chan-actions">' +
        '<button class="btn-play primary" type="button" data-id="' + c.id + '">▶ 播放</button>' +
        '<button class="btnEdit" type="button">编辑</button>' +
        '<details class="chan-more"' + (openMoreId != null && String(openMoreId) === String(c.id) ? " open" : "") + '>' +
        '<summary title="更多操作">更多<span class="more-caret" aria-hidden="true">▾</span></summary>' +
        '<div class="chan-more-menu">' +
        '<button class="btnProbe" type="button" title="只探测该频道没有画质标签的源（会真实拉流，需先在设置启用质量探测）">补缺探测</button>' +
        '<button class="btnEpg" type="button" title="该频道 EPG：探测/绑定">EPG 匹配</button>' +
        '<button class="btnSwitch" type="button">切换当前源</button>' +
        '<button class="btnDelete danger" type="button">删除频道</button>' +
        "</div></details></div>";
      var ck = head.querySelector(".chkSel");
      if (ck) ck.checked = !!sel[c.id];

      // Source details stay folded by default so the list scans as compact
      // channel cards. The summary strip always shows the active source health
      // and address; expanding reveals multicast and unicast sources in
      // separate groups with per-source actions.
      var brief = "";
      var srcWrap = document.createElement("div");
      srcWrap.className = "chan-src-wrap";
      srcWrap.hidden = !isExpanded;
      [
        { kind: "multicast", label: "组播源" },
        { kind: "unicast", label: "单播源" }
      ].forEach(function (def) {
        var idxs = [];
        srcs.forEach(function (s, i) {
          if (srcType(s) === def.kind) idxs.push(i);
        });
        var group = document.createElement("div");
        group.className = "chan-src-group";
        var ghead = document.createElement("div");
        ghead.className = "chan-src-kind";
        ghead.innerHTML = esc(def.label) + ' <span class="src-count">' + idxs.length + "</span>";
        group.appendChild(ghead);
        if (!idxs.length) {
          var empty = document.createElement("div");
          empty.className = "chan-src-empty";
          empty.textContent = "暂无" + def.label;
          group.appendChild(empty);
          srcWrap.appendChild(group);
          return;
        }
        var tbl = document.createElement("table");
        tbl.className = "chan-src-table";
        var html = "<thead><tr><th>源</th><th>健康</th><th>地址</th></tr></thead><tbody>";
        idxs.forEach(function (i) {
          var s = srcs[i];
          var active = i === activeIdx;
          var akey = srcAddr(s.url);
          var watch = akey && online[akey]
            ? ' <span class="badge b-green">观看 ' + online[akey] + "</span>"
            : "";
          // 单播 / 回看：这一条源上是否有代理会话正在播（后端按 host:port+path
          // 匹配回本频道本源序号）。与组播的"观看 N"徽标并排，读法一致。
          var uni = uniBySource[c.id + "#" + (i + 1)] || [];
          var uniWatch = "";
          if (uni.length) {
            var uniModes = {};
            uni.forEach(function (u) { uniModes[u.modeTxt] = true; });
            var uniTip = uni.map(function (u) { return u.peer + " · " + u.modeTxt; }).join("\n");
            uniWatch = ' <span class="badge b-blue" title="单播 / 回看代理会话&#10;' +
              esc(uniTip) + '">单播·' + Object.keys(uniModes).join("/") + " " + uni.length + "</span>";
          }
          if (active) {
            brief = watch + uniWatch + " " + healthBadge(s.health) + " " + playBadge(s.play_status) +
              liveBadge(akey) + dataHistBadge(s.data_status);
          }
          var rowCls = (active ? "src-active" : "") +
            (s.play_status && s.play_status.ok === false ? " src-fail" : "");
          // Quality label from capture / probe, with probe measurements in the
          // tooltip; click to edit the tail or clear it.
          var extra = s.extra || {};
          var tag = String(extra.tag || "").trim();
          var metaParts = [];
          if (extra.width != null && extra.height != null) {
            metaParts.push(String(extra.width) + "×" + String(extra.height));
          }
          if (extra.codec) metaParts.push(String(extra.codec));
          if (extra.portal_tag) metaParts.push("原抓取 " + extra.portal_tag);
          var qTitle = (tag ? "画质尾标：" + tag : "未设置画质尾标") +
            (metaParts.length ? "（" + metaParts.join(" · ") + "）" : "") +
            " · 点击手工设置/修正（清空可重新补缺探测）";
          var qHtml = '<button class="q-src' + (tag ? " on" : "") + '" data-idx="' + i +
            '" type="button" title="' + esc(qTitle) + '">' + (tag ? esc(tag) : "＋标签") + "</button>" +
            (metaParts.length
              ? ' <span class="q-detail" title="' + esc(metaParts.join(" · ")) + '">' +
                esc(metaParts.join(" · ")) + "</span>"
              : "");
          // P1-1 (D2): an https:// source has no engine TLS proxy, so the player
          // talks to the operator directly and no catch-up tag is exported for it.
          var httpsSrc = /^https:\/\//i.test(s.url || "");
          html += '<tr data-src="' + i + '"' + (rowCls ? ' class="' + rowCls.trim() + '"' : "") + ">" +
            "<td>" + (active ? '<span class="badge b-blue">当前源 ' + (i + 1) + "</span>" : '<span class="src-index">源 ' + (i + 1) + "</span>") + watch + uniWatch + "</td>" +
            "<td>" + healthBadge(s.health) + " " + playBadge(s.play_status) +
            liveBadge(akey) + dataHistBadge(s.data_status) + "</td>" +
            '<td class="src-col">' + chanSourceMetaBadges(s) + ' <span class="src-url">' + esc(s.url || "") + "</span> " +
            qHtml +
            (httpsSrc
              ? ' <span class="badge b-gray" title="https 源没有 TLS 代理：播放器直连运营商，引擎不在链路，不导出回看标签（也不会显示回看徽章/会话）">引擎不在链路</span>'
              : (s.catchup_supported === false
                ? ' <span class="badge b-gray" title="门户/清单显式声明该源不支持回看（catchup-supported=0，如 TimeShift=0）：即便存在回看模板或开启兜底也不会导出回看标签">声明不可回看</span>'
                : (s.catchup_source
                  ? ' <button class="ck-src on" data-idx="' + i + '" type="button" title="该源已声明回看：' +
                    esc(s.catchup_source) +
                    (s.catchup_days ? "（可回看 " + s.catchup_days + " 天）" : "") +
                    (s.catchup_window_days ? " · 门户声明窗口 " + s.catchup_window_days + " 天" : "") +
                    ' —— 点击可修改">回看✓</button>'
                  : ' <button class="ck-src" data-idx="' + i + '" type="button" title="为该源设置回看模板（catchup-source，仅单播源有意义）">+回看</button>'))) +
            (srcs.length > 1
              ? ' <button class="rm-src" data-idx="' + i + '" type="button" title="从该频道移除本源">✕ 删源</button>'
              : "") +
            "</td></tr>";
        });
        html += "</tbody>";
        tbl.innerHTML = html;
        // Per-row source actions: catch-up template / quality label / delete.
        tbl.addEventListener("click", function (ev) {
          var t = ev.target;
          while (t && t !== tbl && !(t.classList && (
            t.classList.contains("ck-src") ||
            t.classList.contains("q-src") ||
            t.classList.contains("rm-src")
          ))) {
            t = t.parentNode;
          }
          if (!t || t === tbl) return;
          var idx = parseInt(t.getAttribute("data-idx"), 10);
          if (isNaN(idx)) return;
          if (t.classList.contains("ck-src")) editSourceCatchup(c, idx);
          else if (t.classList.contains("q-src")) editSourceLabel(c, idx);
          else removeSourceFrom(c, idx);
        });
        group.appendChild(tbl);
        srcWrap.appendChild(group);
      });

      var sess = sessionInfo(c.id);
      var bar = document.createElement("div");
      bar.className = "chan-source-bar";
      bar.innerHTML =
        '<button class="btnExpand chan-src-toggle" type="button" aria-expanded="' + (isExpanded ? "true" : "false") + '" title="展开或收起源列表">' +
        '<span class="src-toggle-arrow" aria-hidden="true">▸</span>' +
        '<span class="src-toggle-title">源列表</span>' +
        '<span class="src-count">' + srcs.length + "</span>" +
        '<span class="src-brief">' + (brief || '<span class="note">暂无源状态</span>') +
        '<span class="src-brief-url">' + esc((srcs[activeIdx] && srcs[activeIdx].url) || "无地址") + "</span></span>" +
        "</button>" +
        (sess ? '<div class="chan-session">' + sess + "</div>" : "");

      box.appendChild(head);
      box.appendChild(bar);
      box.appendChild(srcWrap);
      body.appendChild(box);

      head.querySelector(".btnEdit").addEventListener("click", function () {
        openMeta(c);
      });
      var more = head.querySelector(".chan-more");
      if (more) {
        // The card DOM is replaced by every diag refresh. Remember the open
        // menu by channel id so the next snapshot restores it open.
        more.addEventListener("toggle", function () {
          if (!more.isConnected) return;
          if (more.open) openMoreId = String(c.id);
          else if (String(openMoreId) === String(c.id)) openMoreId = null;
        });
      }
      var probeRowBtn = head.querySelector(".btnProbe");
      if (probeRowBtn) {
        probeRowBtn.addEventListener("click", function () {
          closeOpenMore();
          probeChannelQuality(c, probeRowBtn);
        });
      }
      var epgRowBtn = head.querySelector(".btnEpg");
      if (epgRowBtn) {
        epgRowBtn.addEventListener("click", function () {
          closeOpenMore();
          if (window.epgProbeChannel) window.epgProbeChannel(c.name);
        });
      }
      var switchBtn = head.querySelector(".btnSwitch");
      switchBtn.addEventListener("click", function () {
        closeOpenMore();
        switchSource(c.id, switchBtn);
      });
      var deleteBtn = head.querySelector(".btnDelete");
      deleteBtn.addEventListener("click", async function () {
        closeOpenMore();
        if (await window.uiConfirm("确定删除频道「" + c.name + "」？该操作会同时清除内存与数据库记录。",
          { title: "删除频道", okText: "删除" })) {
          deleteChannel(c.id, deleteBtn);
        }
      });
      // Play is handled by ONE delegated pointerdown/click pair on #chBody
      // (registered once below) so an open is not lost when a diag-triggered
      // rebuild replaces this row between mousedown and mouseup.

      var expBtn = bar.querySelector(".btnExpand");
      if (expBtn) {
        expBtn.addEventListener("click", function () {
          expandedIds[c.id] = !expandedIds[c.id];
          var open = !!expandedIds[c.id];
          srcWrap.hidden = !open;
          box.classList.toggle("is-open", open);
          expBtn.setAttribute("aria-expanded", open ? "true" : "false");
        });
      }
    });
    if (pendingOpen) {
      window.__channelEditTarget = null;
      openMeta(pendingOpen, "logo");
    }
    syncSelUI();
  }

  function syncSelUI() {
    var n = Object.keys(sel).length;
    $("selInfo").textContent = n ? "已选 " + n + " 个频道" : "";
    $("bulkDel").style.display = n ? "inline-block" : "none";
    var pageOk = curPageIds.length > 0 && curPageIds.every(function (id) { return !!sel[id]; });
    $("selAll").checked = pageOk;
  }

  async function bulkDelete() {
    var raw = Object.keys(sel);
    var ids = [];
    raw.forEach(function (k) {
      var n = Number(k);
      if (!isNaN(n) && n > 0) ids.push(n);
    });
    if (!ids.length) return;
    if (!(await window.uiConfirm("确定删除选中的 " + ids.length + " 个频道？该操作会同时清除内存与数据库记录。",
      { title: "批量删除频道", okText: "删除" }))) return;
    var btn = $("bulkDel");
    setBusy(btn, true);
    // One channel -> the plain DELETE endpoint; several -> a single batched
    // request (one DB transaction + one policy rebuild) so deleting a
    // selection is as fast as deleting one channel.
    var req = ids.length === 1
      ? fetch("/api/channels/" + ids[0], { method: "DELETE" })
      : fetch("/api/channels/batch-delete", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ ids: ids }),
        });
    req
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { alert("删除失败: " + (j && j.error ? j.error : "未知错误")); return; }
        sel = {};
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  function setBusy(btn, busy) {
    if (!btn) return;
    btn.disabled = !!busy;
    if (busy) { btn._txt = btn.textContent; btn.textContent = "处理中…"; }
    else if (btn._txt) { btn.textContent = btn._txt; }
  }

  // T-32: collapse equivalent spellings of one source inside every channel
  // (`/rtp/` vs `/udp/`, `rtp://` vs `udp://`, gateway hop vs direct join).
  // Previews first (dry run), then applies on confirmation; the server backs the
  // affected rows up to a JSON file next to the database before writing.
  function dedupeSources() {
    var btn = $("dedupeSrc");
    setBusy(btn, true);
    fetch("/api/channels/dedupe-sources?dry_run=1", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(async function (j) {
        if (!j || j.success !== true) { alert("预览失败: " + (j && j.error ? j.error : "未知错误")); return; }
        var d = j.data || {};
        if (!d.channels_changed) {
          alert("没有需要合并的等价源（已扫描 " + (d.channels_scanned || 0) + " 个频道）。");
          return;
        }
        var sample = (d.changes || []).slice(0, 5).map(function (c) {
          return "  · " + (c.name || ("#" + c.number)) + "：" + c.sources_before + " → " + c.sources_after;
        }).join("\n");
        var more = (d.changes || []).length > 5 ? "\n  · …" : "";
        if (!(await window.uiConfirm("将合并 " + d.channels_changed + " 个频道中的 " + d.removed + " 条等价源（每路只保留最优写法，直连优先于网关代理）：\n" +
                     sample + more + "\n\n执行前会自动备份到数据库同目录，确定继续？",
          { title: "合并等价源", okText: "合并" }))) return;
        setBusy(btn, true);
        return fetch("/api/channels/dedupe-sources", { method: "POST" })
          .then(function (r) { return r.json(); })
          .then(function (j2) {
            if (!j2 || j2.success !== true) { alert("合并失败: " + (j2 && j2.error ? j2.error : "未知错误")); return; }
            var r2 = j2.data || {};
            var msg = "已合并 " + r2.channels_applied + " 个频道，移除等价源 " + r2.removed + " 条";
            if (r2.active_remapped) msg += "，重映射当前源 " + r2.active_remapped + " 个";
            if (r2.backup) msg += "。备份：" + r2.backup;
            alert(msg);
            loadDiag(function () { renderChannels(); });
          });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  // 2026-12-25: merge alias-duplicate channels (import variants) and refresh
  // the nine auto groups through POST /api/channels/normalize. Dry-run first,
  // then write with ?apply=1; manual groups and `meta_locks` stay untouched.
  function normalizeChannels() {
    var btn = $("normCh");
    if (!btn) return;
    setBusy(btn, true);
    fetch("/api/channels/normalize", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(async function (j) {
        if (!j || j.success !== true) {
          alert("预览失败: " + (j && j.error ? j.error : "未知错误"));
          return;
        }
        var d = j.data || {};
        var merges = d.merges || [];
        var groups = d.group_changes || [];
        if (!merges.length && !groups.length) {
          alert("没有需要合并的重复频道或重分组（已扫描 " + (d.channels_before || 0) + " 个频道）。");
          return;
        }
        var lines = [];
        merges.slice(0, 5).forEach(function (m) {
          var merged = (m.merged || []).map(function (x) { return x.name || ("#" + x.number); }).join("、");
          lines.push("  · 合并「" + (m.name || ("#" + m.keep)) + "」← " + merged);
        });
        if (merges.length > 5) lines.push("  · …");
        groups.slice(0, 5).forEach(function (g) {
          lines.push("  · 分组 #" + g.number + "：" + (g.from || "空") + " → " + g.to);
        });
        if (groups.length > 5) lines.push("  · …");
        var removed = Math.max(0, (d.channels_before || 0) - (d.channels_after || 0));
        if (!(await window.uiConfirm("将合并 " + merges.length + " 组重复频道（移除 " + removed +
            " 个重复频道），并调整 " + groups.length + " 个频道分组（手工分组与 group 锁保持不变）：\n" +
            lines.join("\n") + "\n\n确定继续？",
            { title: "合并重复频道", okText: "执行" }))) return;
        setBusy(btn, true);
        return fetch("/api/channels/normalize?apply=1", { method: "POST" })
          .then(function (r) { return r.json(); })
          .then(function (j2) {
            if (!j2 || j2.success !== true) {
              alert("合并失败: " + (j2 && j2.error ? j2.error : "未知错误"));
              return;
            }
            var r2 = j2.data || {};
            alert("已完成：频道 " + r2.channels_before + " → " + r2.channels_after +
              "，合并 " + ((r2.merges || []).length) + " 组，分组调整 " +
              ((r2.group_changes || []).length) + " 个。");
            loadDiag(function () { renderChannels(); });
          });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  function switchSource(id, btn) {
    setBusy(btn, true);
    fetch("/api/channels/" + id + "/switch", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { alert("切换失败: " + (j && j.error ? j.error : "未知错误")); return; }
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  function deleteChannel(id, btn) {
    setBusy(btn, true);
    fetch("/api/channels/" + id, { method: "DELETE" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { alert("删除失败: " + (j && j.error ? j.error : "未知错误")); return; }
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("请求失败: " + e.message); })
      .finally(function () { setBusy(btn, false); });
  }

  $("chSearch").addEventListener("input", function () {
    curPage = 1;
    if (diag) renderChannels();
  });
  $("grpSel").addEventListener("change", function () {
    curGroup = this.value;
    curPage = 1;
    if (diag) renderChannels();
  });
  var epgFltEl = $("epgFlt");
  if (epgFltEl) {
    epgFltEl.addEventListener("change", function () {
      curPage = 1;
      if (diag) renderChannels();
    });
  }
  $("pgPrev").addEventListener("click", function () {
    if (curPage > 1) { curPage -= 1; renderChannels(); }
  });
  $("pgNext").addEventListener("click", function () {
    curPage += 1;
    renderChannels();
  });
  $("mCancel").addEventListener("click", closeMeta);
  $("mClose").addEventListener("click", closeMeta);
  $("metaModal").addEventListener("click", function (ev) {
    if (ev.target === $("metaModal")) closeMeta();
  });
  $("mSave").addEventListener("click", saveMeta);
  // Logo editor: live preview, dirty marker and the automatic refresh-protect
  // lock (editing a logo opts out of the scraper overwriting the manual value).
  $("mLogo").addEventListener("input", function () {
    this.dataset.dirty = "1";
    var initial = (this.dataset.initial || "").trim();
    if (this.value.trim() !== initial) $("mLockLogo").checked = true;
    refreshLogoEditorStatus();
    updateLogoPreview();
  });
  $("mLogoClear").addEventListener("click", function () {
    var input = $("mLogo");
    input.value = "";
    input.dataset.dirty = "1";
    $("mLockLogo").checked = true;
    refreshLogoEditorStatus();
    updateLogoPreview();
    input.focus();
  });
  $("mName").addEventListener("input", updateLogoPreview);
  var mSrcM = $("mSourcesM"), mSrcU = $("mSourcesU");
  if (mSrcM) mSrcM.addEventListener("input", updateSourcesCount);
  if (mSrcU) mSrcU.addEventListener("input", updateSourcesCount);
  document.addEventListener("click", function (ev) {
    // Close any open "更多" menus after choosing elsewhere on the page.
    var menus = document.querySelectorAll("#chBody .chan-more[open]");
    var closedOutside = false;
    menus.forEach(function (d) {
      if (!d.contains(ev.target)) { d.open = false; closedOutside = true; }
    });
    // Clear immediately: the async toggle event must not race a diag rebuild
    // that would otherwise restore the menu open.
    if (closedOutside) openMoreId = null;
  });

  // Row selection (delegated - cards are recreated on every refresh).
  $("chBody").addEventListener("change", function (ev) {
    var t = ev.target;
    if (!t || !t.classList || !t.classList.contains("chkSel")) return;
    var id = t.getAttribute("data-id");
    if (t.checked) sel[id] = 1;
    else delete sel[id];
    syncSelUI();
  });

  // Play button: delegated, and triggered on pointerdown (not click) so the
  // player modal opens on press even if a diag refresh rebuilds #chBody and
  // discards the row between mousedown and mouseup — a click event on a
  // destroyed node is never fired, which caused "needs two clicks". Keyboard
  // activation (Enter/Space -> click with event.detail === 0) is kept.
  function chanFromPlayTarget(node) {
    var t = node;
    while (t && t !== $("chBody") && t.classList) {
      if (t.classList.contains("btn-play")) break;
      t = t.parentNode;
    }
    if (!t || t === $("chBody") || !t.getAttribute) return null;
    var id = t.getAttribute("data-id");
    if (id == null || id === "") return null;
    var ch = ((diag && diag.channels) || []).find(function (x) {
      return String(x.id) === String(id);
    });
    return ch || null;
  }
  $("chBody").addEventListener("pointerdown", function (ev) {
    if (ev.button !== 0) return;                 // primary button only
    var ch = chanFromPlayTarget(ev.target);
    if (ch) openPlayerModal(ch);
  });
  $("chBody").addEventListener("click", function (ev) {
    if (ev.detail !== 0) return;                 // pointer clicks: handled above
    var ch = chanFromPlayTarget(ev.target);      // keyboard-originated click
    if (ch) openPlayerModal(ch);
  });
  $("selAll").addEventListener("change", function () {
    var on = this.checked;
    curPageIds.forEach(function (id) {
      if (on) sel[id] = 1; else delete sel[id];
    });
    // Reflect on the visible checkboxes of this page.
    var boxes = $("chBody").querySelectorAll(".chkSel");
    boxes.forEach(function (b) { b.checked = !!sel[b.getAttribute("data-id")]; });
    syncSelUI();
  });
  $("bulkDel").addEventListener("click", bulkDelete);
  $("probeMissing").addEventListener("click", function () { probeAllChannels(false); });
  $("probeAll").addEventListener("click", function () { probeAllChannels(true); });
  $("dedupeSrc").addEventListener("click", dedupeSources);
  $("normCh").addEventListener("click", normalizeChannels);
  $("pageSel").addEventListener("change", function () {
    pageSize = parseInt(this.value, 10) || 100;
    curPage = 1;
    if (diag) renderChannels();
  });
  $("pageSel").value = String(pageSize);
