(function () {
  "use strict";
  var POLL_MS = 2000;
  var paused = false;
  var prev = {};      // channelKey -> { ts, packets, bytes }
  var openKeys = {};  // channelKey -> whether the subscriber detail is expanded
  var OPEN_KEYS_KEY = "omniiptv_status_open_subs";
  function persistOpenKeys() {
    try {
      localStorage.setItem(OPEN_KEYS_KEY, JSON.stringify(Object.keys(openKeys)));
    } catch (e) {}
  }
  function loadOpenKeys() {
    try {
      var raw = localStorage.getItem(OPEN_KEYS_KEY);
      if (!raw) return;
      var arr = JSON.parse(raw);
      if (Array.isArray(arr)) {
        arr.forEach(function (k) { openKeys[k] = true; });
      }
    } catch (e) {}
  }
  var timer = null;
  var diagBusy = false, logBusy = false; // in-flight guards: timer polls skip while a request is pending

  var $ = function (id) { return document.getElementById(id); };

  // ---- log viewer state ----
  var logFiles = [];
  var logCurFile = "";
  var logUserFile = false;   // true once the user picks a file manually
  var logPinned = true;
  var lastLog = null;
  var MAX_LOG_ROWS = 1500;   // DOM row cap (drop oldest silently)
  var logOffset = {};        // file -> bytes already consumed (incremental cursor)
  var logClearHold = false;  // 清屏 EOF sync in flight: drop renders until done
  var logCleared = false;     // 清屏生效中：空态提示应显示等待新日志
  var LOG_WEIGHT = { trace: 0, debug: 1, info: 2, warn: 3, error: 4 };
  var LOG_CLS = ["lg-trace", "lg-debug", "lg-info", "lg-warn", "lg-error"];

  // ---- host-metric history & helpers (CPU / mem / NIC RX-TX) ----
  var histCpu = [], histProc = [], histRx = [], histTx = [];
  var HIST_MAX = 120;
  var lastPollAt = 0;
  var prevDropSum = null;

  function fmtBps(v) {
    v = v || 0;
    if (v >= 1e9) return (v / 1e9).toFixed(2) + " GB/s";
    if (v >= 1e6) return (v / 1e6).toFixed(2) + " MB/s";
    if (v >= 1e3) return (v / 1e3).toFixed(1) + " KB/s";
    return Math.round(v) + " B/s";
  }
  function fmtGB(v) { return (v / 1e9).toFixed(2) + " GB"; }

  // Draw one or two series as a line chart on the given canvas.
  function drawSeries(canvas, series, fixedMax) {
    if (!canvas) return;
    var ctx = canvas.getContext("2d");
    var dpr = window.devicePixelRatio || 1;
    var cw = canvas.clientWidth || 300;
    var ch = canvas.clientHeight || 60;
    canvas.width = Math.round(cw * dpr);
    canvas.height = Math.round(ch * dpr);
    ctx.scale(dpr, dpr);
    ctx.clearRect(0, 0, cw, ch);
    var max = fixedMax;
    if (!max) {
      max = 10;
      series.forEach(function (s) {
        s.data.forEach(function (v) { if (v > max) max = v; });
      });
      max *= 1.1;
    }
    if (max <= 0) max = 1;
    var n = 0;
    series.forEach(function (s) { n = Math.max(n, s.data.length); });
    if (n < 2) return;
    var pad = 2;
    series.forEach(function (s) {
      var pts = s.data.length;
      ctx.strokeStyle = s.color;
      ctx.lineWidth = 1.5;
      ctx.beginPath();
      for (var i = 0; i < pts; i++) {
        var x = pad + (i / (n - 1)) * (cw - pad * 2);
        var y = ch - pad - (Math.max(0, Math.min(s.data[i], max)) / max) * (ch - pad * 2);
        if (i === 0) ctx.moveTo(x, y); else ctx.lineTo(x, y);
      }
      ctx.stroke();
    });
  }

  function renderSys(s) {
    if (!s) return;
    var cpuEl = $("t-cpu"), memEl = $("t-mem"),
        rxEl = $("t-rx"), txEl = $("t-tx");

    var cpu = s.cpu_pct || 0, proc = s.proc_cpu_pct || 0;
    cpuEl.querySelector(".val").textContent = cpu.toFixed(0) + "%";
    $("cpuHint").textContent = "系统负载 · 引擎进程 " + proc.toFixed(0) + "% / " + (s.ncpu || 1) + " 核";
    cpuEl.classList.remove("warn", "bad", "warn2");
    if (cpu > 90) cpuEl.classList.add("bad");
    else if (cpu > 70) cpuEl.classList.add("warn2");

    var rss = s.proc_rss_kb || 0, mt = s.mem_total_kb || 0, ma = s.mem_avail_kb || 0;
    memEl.querySelector(".val").textContent = (rss / 1024).toFixed(1) + " MB";
    var usedPct = mt ? (100 * (mt - ma) / mt) : 0;
    $("memHint").textContent = "引擎 RSS · 系统已用 " + usedPct.toFixed(0) + "% (可用 " +
      (ma / 1048576).toFixed(1) + "G / " + (mt / 1048576).toFixed(1) + "G)";
    memEl.classList.remove("warn", "bad", "warn2");
    if (usedPct > 90) memEl.classList.add("bad");
    else if (usedPct > 75) memEl.classList.add("warn2");

    var rx = s.play_rx_bps || 0, tx = s.play_tx_bps || 0;
    rxEl.querySelector(".val").textContent = fmtBps(rx);
    txEl.querySelector(".val").textContent = fmtBps(tx);
    // Main figure = play traffic (matched by the playing multicast ip:port / unicast
    // upstream host:port; the engine's own in-process ledger). The per-NIC "IPTV line"
    // reading that used to sit on a second line was removed on 2026-10-11: it made the
    // second card row taller than the first.
    $("rxHint").innerHTML = "播放接收(组播组+单播上游) · 累计 " + fmtGB(s.play_rx_total || 0);
    $("txHint").innerHTML = "播放发送(向播放器) · 累计 " + fmtGB(s.play_tx_total || 0);

    // History for the trend canvases.
    var now = Date.now();
    var dt = lastPollAt ? (now - lastPollAt) / 1000 : 0;
    lastPollAt = now;
    histCpu.push(cpu); histProc.push(proc); histRx.push(rx); histTx.push(tx);
    if (histCpu.length > HIST_MAX) histCpu.shift();
    if (histProc.length > HIST_MAX) histProc.shift();
    if (histRx.length > HIST_MAX) histRx.shift();
    if (histTx.length > HIST_MAX) histTx.shift();

    drawTrends();
    $("trCpuNow").textContent = "系统 " + cpu.toFixed(0) + "%";
    $("trNetNow").textContent = fmtBps(rx) + " / " + fmtBps(tx);
    $("trProcNow").textContent = "进程 " + proc.toFixed(0) + "% · " +
      (rss / 1024).toFixed(1) + "MB";
  }

  // A canvas paint cannot read CSS variables, so resolve one to its current
  // computed value: the trend lines then follow whatever skin is active.
  function chartVar(name) {
    var v = (getComputedStyle(document.documentElement).getPropertyValue(name) || "").trim();
    return v || "#888888"; // theme.css always defines these; this is a fallback
  }

  function drawTrends() {
    drawSeries($("trCpu"), [{ data: histCpu, color: chartVar("--chart-cpu") }], 100);
    drawSeries($("trNet"), [
      { data: histRx, color: chartVar("--chart-rx") },
      { data: histTx, color: chartVar("--chart-tx") },
    ], 0);
    drawSeries($("trProc"), [{ data: histProc, color: chartVar("--chart-proc") }], 0);
  }

  // Repaint with the new palette when the user switches skin (same history).
  // The first uithemechange fires while <head> is parsed - before this file
  // runs - so it is only missed once, and the next poll paints correctly.
  document.addEventListener("uithemechange", drawTrends);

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
    if (m > 0) return m + "分 " + (s % 60) + "秒";
    return s + "秒";
  }
  function fmtRate(kbps) {
    if (kbps >= 1024) return (kbps / 1024).toFixed(2) + " Mbps";
    return Math.round(kbps) + " kbps";
  }
  function badge(lifecycle) {
    var map = { active: ["b-green", "播放中"], draining: ["b-amber", "排空等待"],
                joining: ["b-blue", "加入中"], dying: ["b-gray", "关闭中"],
                // FCC unicast phase: the viewer is already being served, but from
                // the operator's burst — the multicast join has not happened yet.
                fcc: ["b-amber", "FCC 快刷中"] };
    var m = map[lifecycle] || ["b-gray", lifecycle];
    return '<span class="badge ' + m[0] + '">' + m[1] + "</span>";
  }
  function modeTxt(mode) {
    var map = { raw_ts: "Raw TS", rtp: "TS-over-RTP", unknown: "未知" };
    return map[mode] || mode;
  }
  // FCC phase of the client-facing stream: a zap is served from the operator's
  // unicast burst first and switches to multicast when the server says so, so
  // this cell changes while the channel keeps playing.
  function fccTxt(fcc) {
    var map = {
      requesting: '<span class="badge b-blue">FCC 请求中</span>',
      unicast: '<span class="badge b-amber">FCC 单播起播</span>',
      multicast: '<span class="badge b-green">FCC 已切组播</span>',
      refused: '<span class="badge b-gray">FCC 不支持</span>',
    };
    return map[fcc] || "";
  }
  function healthBadge(h) {
    if (h === "healthy") return '<span class="badge b-green">Healthy</span>';
    if (h === "failed") return '<span class="badge b-red">Failed</span>';
    if (h && typeof h.degraded === "number")
      return '<span class="badge b-amber">Degraded ' + (h.degraded * 100).toFixed(1) + "%</span>";
    return '<span class="badge b-gray">?</span>';
  }
  function setConn(ok) {    var el = $("conn");
    var dot = el.querySelector(".dot");
    var txt = $("connTxt");
    if (paused) {
      el.classList.add("paused");
      txt.textContent = "已暂停";
    } else if (ok) {
      el.classList.remove("paused");
      dot.classList.add("ok");
      txt.textContent = "实时连接正常";
    } else {
      el.classList.remove("paused");
      dot.classList.remove("ok");
      txt.textContent = "引擎不可达";
    }
  }

  function buildDetail(ch) {
    var subs = ch.subscribers || [];
    var head = "";
    if (ch.channel) {
      head = '<div class="subs">所属频道: <b>' + esc(ch.channel.name || ("#" + ch.channel.id)) +
        "</b> · " + (ch.channel.role === "active" ? "当前源" : "备份源") + "</div>";
    }
    // Reorder-window diagnostics: `recovered > 0` means this operator's network
    // is swapping packets around and the rx-side window rescued them instead of
    // dropping them as "late" (which looks like frame loss to the decoder).
    // `lost` counts the frames the window eventually gave up on.
    if (ch.reorder_recovered_total || ch.reorder_lost_total) {
      head += '<div class="subs">重排窗口: 乱序救回 <b>' +
        (ch.reorder_recovered_total || 0) + "</b> 包 · 窗口放弃 " +
        (ch.reorder_lost_total || 0) + " 包</div>";
    }
    // Backlog overflow: the engine dropped frames because *this* client stopped
    // draining (player stalled / too slow), not because the line lost packets.
    if (ch.pending_drops_total || ch.client_stalls_total) {
      head += '<div class="subs">客户端背压: 停读 <b>' + (ch.client_stalls_total || 0) +
        "</b> 次 · 积压丢弃 <b>" + (ch.pending_drops_total || 0) +
        "</b> 包" + ((ch.client_stalls_total || 0) && !ch.pending_drops_total
          ? "（已全部排队补发，未丢帧）" : "（丢弃是播放器停读太久，非网络丢包）") + "</div>";
    }
    if (subs.length === 0) {
      return head + '<div class="subs">客户端：无客户端（等待播放器接入）</div>';
    }
    var html = head + '<div class="subs" style="margin-top:6px;font-weight:600">客户端（' +
      subs.length + "）：</div>";
    subs.forEach(function (s) {
      html += '<div class="subs" style="padding-left:12px"><span class="peer">' + esc(s.peer) +
        "</span> · 接入 " + fmtDur(s.connected_secs) +
        (s.idle_secs > 3 ? " · 空闲 " + fmtDur(s.idle_secs) : "") +
        // Client-side health: a rising queue means this player drains slower
        // than the stream arrives (its own problem, not the line's).
        (s.pending_frames ? " · 待发 " + s.pending_frames + " 帧" : "") +
        (s.frames_sent != null ? " · 已发 " + s.frames_sent + " 帧" : "") +
        (s.pending_drops ? " · 丢弃 " + s.pending_drops + " 帧" : "") +
        // Measured client throughput vs the stream's own rate: a client below it
        // cannot be served without dropping content (the engine then drops in
        // short, I-frame aligned live-edge skips — `微跳`). This is the difference
        // between "my line is losing packets" and "this client cannot take the
        // channel", visible without reading the log.
        (s.client_kbps > 0
          ? " · 链路 " + fmtRate(s.client_kbps) + (ch.stream_kbps ? "/" + fmtRate(ch.stream_kbps) : "") +
            (s.behind ? ' <span class="badge b-red">跟不上</span>' : "")
          : "") +
        (s.live_skips ? " · 微跳 " + s.live_skips + " 次" : "") +
        ' <button class="kickOne" type="button" data-ip="' + esc(ch.multicast_ip) +
        '" data-port="' + esc(String(ch.port)) + '" data-peer="' + esc(s.peer) +
        '" style="margin-left:6px;padding:1px 8px;font-size:11px;cursor:pointer">断开</button></div>';
    });
    return html;
  }

  // 所属频道 cell: logical channel name + current/backup source badge with the
  // 1-based source number (当前源1 / 备份源2), or 未登记 for unbound addresses.
  function chanNameCell(t) {
    if (!t) return '<span class="badge b-gray">未登记频道</span>';
    var num = (t.index != null && t.index > 0) ? String(t.index) : "";
    var txt = t.role === "active" ? "当前源" : "备份源";
    var cls = t.role === "active" ? "b-blue" : "b-amber";
    return '<div style="font-weight:600">' + esc(t.name || ("#" + t.id)) + "</div>" +
      '<span class="badge ' + cls + '">' + txt + num + "</span>";
  }

  // Fixed-height panels: budget VISIBLE_ROWS table rows and scroll the rest
  // inside the wrapper. With `force`, the wrapper height is ALWAYS the 5-row
  // budget (rows < 5 keep the panel height stable, top-aligned); otherwise the
  // panel only scrolls once it exceeds the budget. Detail rows (expandable
  // subscriber lists) are never counted toward the row budget.
  var VISIBLE_ROWS = 5;
  function capRows(wrapId, force) {
    var wrap = document.getElementById(wrapId);
    if (!wrap) return;
    var rows = [];
    var trs = wrap.querySelectorAll("tbody > tr");
    for (var i = 0; i < trs.length; i++) {
      if (!trs[i].classList.contains("detail-row")) rows.push(trs[i]);
    }
    if (!rows.length) {
      wrap.style.maxHeight = "";
      wrap.style.height = "";
      return;
    }
    var n = Math.min(VISIBLE_ROWS, rows.length);
    var sumH = 0;
    for (var j = 0; j < n; j++) sumH += (rows[j].offsetHeight || 0);
    var avgH = n ? sumH / n : 0;
    var thead = wrap.querySelector("thead");
    var headH = thead ? thead.offsetHeight || 0 : 0;
    var px = Math.max(140, Math.ceil(headH + VISIBLE_ROWS * avgH + 2)) + "px";
    if (force) {
      wrap.style.height = px;
      wrap.style.maxHeight = px;
    } else {
      wrap.style.height = "";
      wrap.style.maxHeight = rows.length > VISIBLE_ROWS ? px : "";
    }
  }

  function renderChannels(list) {
    var body = $("chanBody");
    body.innerHTML = "";
    var now = Date.now();
    var newRows = {};
    var viewers = 0;
    var activeGroups = 0;

    list.forEach(function (ch) {
      var key = (ch.interface || "*") + "|" + ch.multicast_ip + ":" + ch.port;
      viewers += ch.viewers || 0;
      if (ch.lifecycle === "active") activeGroups += 1;

      var p = prev[key];
      var pps = 0, kbps = 0;
      if (p && ch.packets_total >= p.packets && ch.bytes_total >= p.bytes) {
        var dt = (now - p.ts) / 1000;
        if (dt > 0) {
          pps = (ch.packets_total - p.packets) / dt;
          kbps = (ch.bytes_total - p.bytes) * 8 / 1000 / dt;
        }
      }
      prev[key] = { ts: now, packets: ch.packets_total, bytes: ch.bytes_total };

      // 该组的 RX/TX 由服务端账本按 `组播 ip:port` 采样（1s），比页面自己差分
      // 更稳（WS 推送节奏不固定）；字段缺失时才退回本地差分。
      var kbRx = (ch.rx_bps != null) ? (ch.rx_bps * 8 / 1000) : kbps;
      var kbTx = (ch.tx_bps != null) ? (ch.tx_bps * 8 / 1000) : 0;

      var row = document.createElement("tr");
      row.className = "chan-click";
      var isOpen = !!openKeys[key];
      row.innerHTML =
        "<td><b>" + esc(ch.multicast_ip) + ":" + ch.port + "</b>" +
        (ch.interface ? '<div class="src-url">iface: ' + esc(ch.interface) + "</div>" : "") + "</td>" +
        "<td>" + chanNameCell(ch.channel) + "</td>" +
        "<td>" + badge(ch.lifecycle) + "</td>" +
        "<td>" + modeTxt(ch.mode) + (ch.fcc && ch.fcc !== "none" ? "<div>" + fccTxt(ch.fcc) + "</div>" : "") + "</td>" +
        '<td class="num">' + (ch.viewers || 0) + "</td>" +
        '<td class="num">' + (pps ? pps.toFixed(0) : "-") + "</td>" +
        '<td class="num">' + (kbRx ? fmtRate(kbRx) : "-") + "</td>" +
        '<td class="num">' + (kbTx ? fmtRate(kbTx) : "-") + "</td>" +
        '<td class="num">' + (ch.dropped_subs_total || 0) + "</td>" +
        '<td class="num">' + fmtDur(ch.age_secs || 0) + "</td>";

      var detail = document.createElement("tr");
      detail.className = "detail-row";
      detail.style.display = isOpen ? "" : "none";
      var detailCell = document.createElement("td");
      detailCell.colSpan = 10;
      detailCell.innerHTML = buildDetail(ch);
      detail.appendChild(detailCell);

      if (isOpen) row.style.background = "var(--bg-sunken)";

      row.addEventListener("click", function () {
        var show = detail.style.display === "none";
        openKeys[key] = show;
        persistOpenKeys(); // remember the open state across reloads
        detail.style.display = show ? "" : "none";
        row.style.background = show ? "var(--bg-sunken)" : "";
      });

      body.appendChild(row);
      body.appendChild(detail);
      newRows[key] = true;
    });

    // drop stale rate samples and expansion state for channels that left
    Object.keys(prev).forEach(function (k) { if (!newRows[k]) delete prev[k]; });
    var droppedOpen = false;
    Object.keys(openKeys).forEach(function (k) {
      if (!newRows[k]) { delete openKeys[k]; droppedOpen = true; }
    });
    if (droppedOpen) persistOpenKeys();

    $("subCount").textContent = "共 " + viewers + " 个播放客户端 / " + activeGroups + " 个活动频道";
    $("t-sub").querySelector(".val").textContent = viewers;
    $("t-sub").classList.toggle("warn", viewers >= 0 && list.length > 0 && viewers === 0);
  }

  // Channels health panel: summary + issues only — never the full list.
  // Full channel/source browsing and management lives on /console.
  function isSrcIssue(h) {
    return h === "failed" ||
      (h && typeof h.degraded === "number" && h.degraded > 0);
  }

  function renderSources(list) {
    var body = $("srcBody");
    body.innerHTML = "";
    if (!list.length) {
      $("srcEmpty").style.display = "block";
      $("srcCount").textContent = "";
      return;
    }
    $("srcEmpty").style.display = "none";

    var total = list.length, multi = 0, issues = [];
    list.forEach(function (c) {
      var srcs = c.sources || [];
      if (srcs.length > 1) multi += 1;
      var cb = c.circuit || {};
      var bad = [];
      srcs.forEach(function (s, i) {
        if (isSrcIssue(s.health)) bad.push({ n: i + 1, h: s.health });
      });
      var noActive = srcs.length === 0 ||
        (typeof c.active_source === "number" && c.active_source >= srcs.length);
      if (cb.open || bad.length > 0 || noActive) {
        issues.push({ c: c, cb: cb, bad: bad, noActive: noActive });
      }
    });
    $("srcCount").textContent =
      "共 " + total + " 频道 · " + multi + " 多源 · " + issues.length + " 异常";

    if (!issues.length) {
      var ok = document.createElement("tr");
      ok.innerHTML = '<td colspan="3" class="empty">全部源健康正常，无熔断频道</td>';
      body.appendChild(ok);
      return;
    }

    var MAX_ROWS = 60;
    issues.slice(0, MAX_ROWS).forEach(function (it) {
      var c = it.c;
      var row = document.createElement("tr");
      var cells = it.bad.map(function (b) {
        return '<span class="badge b-amber">源 ' + b.n + "</span> " + healthBadge(b.h);
      }).join(" ");
      if (it.noActive) {
        cells += ' <span class="badge b-red">无有效当前源</span>';
      }
      if (!cells) cells = '<span class="badge b-green">源健康</span>';
      var cbHtml = it.cb.open
        ? '<span class="badge b-red">熔断中 (失败 ' + (it.cb.failures || 0) + ")</span>"
        : (it.cb.failures
            ? '<span class="badge b-amber">失败 ' + it.cb.failures + "</span>"
            : '<span class="badge b-green">正常</span>');
      row.innerHTML =
        "<td><b>" + esc(c.name) + "</b> <span class='badge b-gray'>#" +
          (c.id != null ? c.id : "-") + "</span></td>" +
        "<td>" + cells + "</td>" +
        "<td>" + cbHtml + "</td>";
      body.appendChild(row);
    });
    if (issues.length > MAX_ROWS) {
      var more = document.createElement("tr");
      more.innerHTML = '<td colspan="3" class="empty">… 以及其余 ' +
        (issues.length - MAX_ROWS) + " 个异常频道（详见 /console）</td>";
      body.appendChild(more);
    }
  }

  function render(d) {
    if (!d) return;
    var srv = d.server || {};
    var st = d.streaming || {};
    $("t-ch").querySelector(".val").textContent = st.channel_count != null ? st.channel_count : "-";
    $("t-ws").querySelector(".val").textContent = (d.ws_console && d.ws_console.connections != null)
      ? d.ws_console.connections : "-";
    var db = d.db || {};
    $("t-db").querySelector(".val").textContent = db.open != null ? db.open : "-";
    $("dbHint").textContent = "open " + (db.open != null ? db.open : "-") +
      " / idle " + (db.idle != null ? db.idle : "-");
    $("t-src").querySelector(".val").textContent = (d.channels || []).length;
    var caps = st.caps || {};
    $("capTxt").textContent = "组播 " + caps.max_channels + " · 订阅 " + caps.max_subscriptions;
    var counters = st.counters || {};

    // Slow-subscriber drop total + recent per-second rate.
    var dropSum = (st.channels || []).reduce(function (a, c) { return a + (c.dropped_subs_total || 0); }, 0);
    $("t-drop").querySelector(".val").textContent = dropSum;
    var dropRate = 0;
    if (prevDropSum != null && lastPollAt > 0) {
      var dSec = (Date.now() - lastPollAt) / 1000;
      if (dSec > 0) dropRate = (dropSum - prevDropSum) / dSec;
    }
    prevDropSum = dropSum;
    $("dropHint").textContent = "累计 " + dropSum + " · 近期 " + dropRate.toFixed(2) + " 次/秒";

    $("cShed").textContent = counters.shed_total || 0;
    $("cRefresh").textContent = counters.join_refreshes_total || 0;
    $("cRefreshFail").textContent = counters.join_refresh_failures || 0;
    $("cOrphan").textContent = counters.orphans_reaped_total || 0;
    var pol = d.policy || {};
    $("cRedirect").textContent = pol.redirects_total || 0;
    $("cReject").textContent = pol.rejected_no_target_total || 0;
    $("t-redir").querySelector(".val").textContent = pol.redirects_total || 0;
    $("t-rej").querySelector(".val").textContent = pol.rejected_no_target_total || 0;
    $("cUptime").textContent = fmtDur(srv.uptime_seconds || 0);
    var ftVer = $("ftVer");
    if (ftVer) ftVer.textContent = "v" + (srv.version || "-");
    document.title = "OmniIPTV Engine · 连接状态 (" + fmtDur(srv.uptime_seconds || 0) + ")";
    renderSys(d.sys);
    renderChannels(st.channels || []);
    renderUnicast(st.unicast || []);
    renderSources(d.channels || []);
    capRows("chTblWrap", true); // 播放客户端订阅：恒按 5 行固定高度
    capRows("uniTblWrap", true);
    capRows("srcTblWrap");
  }

  // 单播 / 回看会话（HTTP、HLS、RTSP 代理）。频道表只看得见组播 join，所以这些
  // 走代理的播放以前在面板上完全不可见 —— 明明在取流，却像"没工作"。
  function fmtBytes(v) {
    if (!v) return "-";
    if (v >= 1048576) return (v / 1048576).toFixed(2) + " MiB";
    if (v >= 1024) return (v / 1024).toFixed(1) + " KiB";
    return v + " B";
  }
  function renderUnicast(list) {
    var body = $("uniBody");
    var empty = $("uniEmpty");
    var wrap = $("uniTblWrap");
    var cnt = $("uniCount");
    if (cnt) cnt.textContent = list.length ? "(" + list.length + ")" : "";
    if (!list.length) {
      body.innerHTML = "";
      empty.style.display = "";
      wrap.style.display = "none";
      return;
    }
    empty.style.display = "none";
    wrap.style.display = "";
    var kinds = { hls: "HLS 单播/回看", http: "HTTP 单播", rtsp: "RTSP 桥接" };
    // 单播直播 vs 回看（时移）：同一条 /http/* 通路两者都走，只有 query 里带
    // 时间参数（playseek/starttime…）才是回看 —— 后端按同一判据打 `mode` 标记。
    var modes = {
      live: '<span class="badge b-green">单播直播</span>',
      catchup: '<span class="badge b-amber">回看</span>'
    };
    body.innerHTML = list
      .map(function (s) {
        var up = esc(s.authority) + '<div class="src-url">' + esc(s.group) + "</div>";
        var sess = esc(s.example_path) +
          (s.peer ? '<div class="src-url">peer: ' + esc(s.peer) + "</div>" : "");
        var status = s.last_status ? String(s.last_status) : "-";
        var rxb = (s.rx_bytes || 0), txb = (s.tx_bytes || 0);
        // 单播/回看一路既收也发（上游→引擎→播放器），所以收发分两栏：合并成
        // 一个数就无法和顶部"播放 RX / TX"对上账。
        var rates = (s.rx_bps != null || s.tx_bps != null)
          ? '<div class="src-url">' + fmtRate((s.rx_bps || 0) * 8 / 1000) + " / " +
            fmtRate((s.tx_bps || 0) * 8 / 1000) + "</div>"
          : "";
        return (
          "<tr><td>" + (kinds[s.kind] || esc(s.kind)) + " " +
          (modes[s.mode] || "") + "</td>" +
          "<td>" + up + "</td>" +
          "<td>" + sess + "</td>" +
          '<td class="num">' + (s.requests || 0) + "</td>" +
          '<td class="num">' + fmtBytes(rxb) + " / " + fmtBytes(txb) + rates + "</td>" +
          '<td class="num">' + fmtDur(s.idle_secs || 0) + "</td>" +
          '<td class="num">' + status + "</td></tr>"
        );
      })
      .join("");
  }

  // “断开” a single viewer (one client row inside the expanded detail).
  async function kickOne(ip, port, peer, btn) {
    if (!(await window.uiConfirm("确定断开客户端 " + peer + "（组 " + ip + ":" + port + "）？",
      { title: "断开客户端", okText: "断开" }))) return;
    var old = btn.textContent;
    btn.disabled = true;
    btn.textContent = "断开中…";
    fetch("/api/stream/disconnect?ip=" + encodeURIComponent(ip) +
      "&port=" + encodeURIComponent(port) + "&peer=" + encodeURIComponent(peer),
      { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "操作失败");
        load();
      })
      .catch(function (e) { alert("断开失败: " + e.message); })
      .finally(function () { btn.disabled = false; btn.textContent = old; });
  }

  // ---- log viewer: fetch + render ----
  var LEVEL_NAMES = ["TRACE", "DEBUG", "INFO", "WARN", "ERROR"];

  // Parse one log line (JSON or plain full/pretty) into structured parts so
  // the viewer can lay out 时间 | 级别 | 模块 | 消息 like:
  //   2026-09-05T19:22:07.243145Z  INFO omni_core_network::splice_server: msg
  function parseLogLine(line) {
    // Only attempt JSON when the line actually looks like an object — the
    // common "full"/pretty format would otherwise pay a failed JSON.parse
    // cost for every row on every poll.
    if (line.charAt(0) === "{" || line.charAt(0) === "[") {
      try {
        var o = JSON.parse(line);
        if (o && typeof o === "object" && !Array.isArray(o)) {
          var w = LOG_WEIGHT[String(o.level || "").toLowerCase()] != null
            ? LOG_WEIGHT[String(o.level || "").toLowerCase()] : 2;
          var msg = "";
          if (o.fields && typeof o.fields.message === "string") msg = o.fields.message;
          else if (typeof o.message === "string") msg = o.message;
          else if (o.fields) msg = JSON.stringify(o.fields);
          return { w: w, ts: o.timestamp || "", mod: o.target || "", msg: msg, full: line };
        }
      } catch (e) { /* not JSON after all — fall through to plain parsing */ }
    }
    // Plain "full" format: [ts] LEVEL target: message
    var parts = line.split(/\s+/);
    var li = -1;
    for (var i = 0; i < Math.min(parts.length, 4); i++) {
      var lv = (parts[i] || "").toUpperCase();
      if (LOG_WEIGHT[lv.toLowerCase()] != null) { li = i; break; }
    }
    if (li < 0) return { w: 2, ts: "", mod: "", msg: line, full: line };
    var w = LOG_WEIGHT[parts[li].toLowerCase()];
    var ts = li === 1 ? parts[0] : "";
    var rest = parts.slice(li + 1).join(" ");
    var mod = "";
    var msg = rest;
    var ci = rest.indexOf(": ");
    if (ci > 0) { mod = rest.slice(0, ci); msg = rest.slice(ci + 2); }
    return { w: w, ts: ts, mod: mod, msg: msg, full: line };
  }

  function fetchLogs(forceFull, silent) {
    logBusy = true;
    var url = "/api/logs?max_lines=1000";
    if (logCurFile) url += "&file=" + encodeURIComponent(logCurFile);
    var off = logOffset[logCurFile];
    if (!forceFull && off != null) url += "&after=" + off;
    fetch(url, { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("unexpected payload");
        var tail = j.data;
        lastLog = tail;
        if (!tail || !tail.enabled) {
          if (!silent && !logClearHold) renderLog(tail, true);
          return;
        }
        // Keep file list + selection in sync (friendly date labels).
        var filesKey = (tail.files || []).join(",");
        if (filesKey !== logFiles.join(",")) {
          logFiles = tail.files || [];
          var cur = logCurFile || (logFiles[0] || "");
          var sel = $("logFile");
          sel.innerHTML = "";
          logFiles.forEach(function (f) {
            var opt = document.createElement("option");
            opt.value = f;
            opt.textContent = logFileLabel(f);
            sel.appendChild(opt);
          });
          if (logFiles.indexOf(cur) >= 0) sel.value = cur;
          logCurFile = sel.value || cur;
        }
        // Auto-follow the newest file unless the user pinned a specific one.
        if (!logUserFile && logFiles.length && logFiles[0] !== logCurFile) {
          logCurFile = logFiles[0];
          var sel2 = $("logFile");
          if (sel2) sel2.value = logCurFile;
          return fetchLogs(true, silent);
        }
        // Advance the incremental cursor for the file we just read.
        if (tail.file && tail.next_offset != null) logOffset[tail.file] = tail.next_offset;
        var wasFull = !!forceFull || off == null;
        if (silent && logClearHold) {
          logClearHold = false;
          var bx = $("logBox");
          if (bx) bx.innerHTML = "";
          var mt = $("logMeta");
          if (mt) mt.textContent = "已清空 — 之后仅显示新增日志";
          return;
        }
        if (!logClearHold) renderLog(tail, wasFull || !!tail.truncated);
      })
      .catch(function () { /* keep last view; diag connection error is surfaced above */ })
      .finally(function () { logBusy = false; });
  }

  // Friendly label for a file name: prefer the trailing YYYY-MM-DD date.
  function logFileLabel(name) {
    var m = /^omniiptv\.log(?:\.(\d{4}-\d{2}-\d{2}))?$/.exec(name || "");
    return m && m[1] ? m[1] : (name || "");
  }

  // Build one structured log row: ts | level badge | module | message.
  function logRowEl(p) {
    var row = document.createElement("div");
    row.className = "logline " + (LOG_CLS[p.w] || "lg-info");
    if (p.ts) {
      var tEl = document.createElement("span");
      tEl.className = "lg-ts";
      tEl.textContent = p.ts;
      row.appendChild(tEl);
    }
    var bEl = document.createElement("span");
    bEl.className = "lg-badge";
    bEl.textContent = LEVEL_NAMES[p.w] || "INFO";
    row.appendChild(bEl);
    if (p.mod) {
      var moEl = document.createElement("span");
      moEl.className = "lg-mod";
      moEl.textContent = p.mod + ":";
      row.appendChild(moEl);
    }
    var mEl = document.createElement("span");
    mEl.className = "lg-msg";
    mEl.textContent = p.msg || p.full;
    row.appendChild(mEl);
    return row;
  }

  function renderLog(tail, full) {
    var box = $("logBox");
    var meta = $("logMeta");
    if (!box || !meta) return;
    if (!tail || !tail.enabled) {
      box.innerHTML = '<div class="empty">文件日志未启用 —— 请在 config.toml [logging] 设置 dir（目录）后重启。</div>';
      meta.textContent = tail && tail.dir ? "dir=" + tail.dir : "";
      return;
    }
    var thr = LOG_WEIGHT[$("logLevel").value] != null ? LOG_WEIGHT[$("logLevel").value] : -1;
    if ($("logLevel").value === "all") thr = -1;
    var q = ($("logQ").value || "").trim().toLowerCase();
    var lines = tail.lines || [];
    var following = $("logFollow").checked;
    if (full) {
      box.innerHTML = "";
    } else {
      // Drop stale empty placeholders before appending new rows so newly
      // arrived log lines replace the "无匹配/为空" hint instead of hiding under it.
      var emptyNodes = box.querySelectorAll(".empty");
      for (var ei = emptyNodes.length - 1; ei >= 0; ei--) {
        var en = emptyNodes[ei];
        if (en && en.parentNode) en.parentNode.removeChild(en);
      }
    }
    var frag = document.createDocumentFragment();
    var appended = 0;
    for (var i = 0; i < lines.length; i++) {
      var p = parseLogLine(lines[i]);
      if (thr >= 0 && p.w < thr) continue;
      if (q && p.full.toLowerCase().indexOf(q) < 0) continue;
      frag.appendChild(logRowEl(p));
      appended++;
    }
    if (appended) { box.appendChild(frag); logCleared = false; }
    // Keep the DOM bounded: drop oldest rows when over the cap.
    while (box.childElementCount > MAX_LOG_ROWS) box.removeChild(box.firstChild);
    if (box.childElementCount === 0) {
      var empty = document.createElement("div");
      empty.className = "empty";
      empty.textContent = logCleared ? "已清空 — 等待新日志…" : ((q || thr >= 0) ? "无匹配日志行（更改等级/关键字）" : "日志为空 — 等待新日志…");
      box.appendChild(empty);
    }
    var disp = box.querySelectorAll(".logline").length;
    var offTxt = tail.next_offset != null ? " · 游标 " + tail.next_offset + " B" : "";
    var metaTxt = "目录 " + (tail.dir || "-") + " · 捕获级别 " + (tail.configured_level || "-") +
      " · 保留 " + (tail.retention_days || 7) + " 天 · 文件 " +
      logFileLabel(tail.file) + " · " + (tail.total_bytes || 0) + " B · 显示 " + disp + " 行" + offTxt;
    if (tail.truncated) metaTxt += " · 跳转到最近窗口";
    meta.textContent = metaTxt;
    if (following && logPinned) box.scrollTop = box.scrollHeight;
  }

  function applyLogFilter() {
    if (paused) {
      if (lastLog) renderLog(lastLog, true);
    } else {
      fetchLogs(true); // full re-read so the filter applies to the recent window
    }
  }

  var logFilterTimer = null;
  var logBoxEl2 = $("logBox");
  if (logBoxEl2) {
    logBoxEl2.addEventListener("scroll", function () {
      logPinned = (this.scrollTop + this.clientHeight >= this.scrollHeight - 24);
    });
  }
  $("logFile").addEventListener("change", function () {
    logCurFile = this.value;
    logUserFile = true;
    fetchLogs(true);
  });
  $("logLevel").addEventListener("change", applyLogFilter);
  $("logQ").addEventListener("input", function () {
    if (logFilterTimer) clearTimeout(logFilterTimer);
    logFilterTimer = setTimeout(applyLogFilter, 300);
  });
  $("logFollow").addEventListener("change", function () {
    if (this.checked && logBoxEl2) logBoxEl2.scrollTop = logBoxEl2.scrollHeight;
  });
  $("logBottom").addEventListener("click", function () {
    $("logFollow").checked = true;
    if (logBoxEl2) { logBoxEl2.scrollTop = logBoxEl2.scrollHeight; logPinned = true; }
  });
  $("logClear").addEventListener("click", function () {
    var box = $("logBox");
    if (!box) return;
    logClearHold = true;
    logCleared = true;
    box.innerHTML = "";
    var mt = $("logMeta");
    if (mt) mt.textContent = "已清空 — 正在同步游标（仅保留之后新增日志）…";
    fetchLogs(true, true);
  });
  var logDel = $("logDel");
  if (logDel) {
    logDel.addEventListener("click", async function () {
      if (!logCurFile) { alert("没有可删除的日志文件"); return; }
      var file = logCurFile;
      if (!(await window.uiConfirm("删除日志文件 " + logFileLabel(file) + "（" + file + "）？\n当前正在写入的当日文件不可删除。",
        { title: "删除日志文件", okText: "删除" }))) return;
      fetch("/api/logs?file=" + encodeURIComponent(file), { method: "DELETE" })
        .then(function (r) { return r.json(); })
        .then(function (j) {
          if (!j || j.success !== true) { alert((j && j.error) || "删除失败"); return; }
          delete logOffset[file];
          logCurFile = "";
          logUserFile = false;
          var bx = $("logBox");
          if (bx) bx.innerHTML = '<div class="empty">已删除，加载文件列表…</div>';
          var mt2 = $("logMeta");
          if (mt2) mt2.textContent = "";
          fetchLogs(true);
        })
        .catch(function (e) { alert("删除失败: " + e.message); });
    });
  }
  // Delegated handler for per-client “断开” buttons inside expanded details
  // (the detail rows are recreated every poll, so we bind once on the tbody).
  $("chanBody").addEventListener("click", function (ev) {
    var t = ev.target;
    while (t && t !== $("chanBody") && !(t.classList && t.classList.contains("kickOne"))) {
      t = t.parentNode;
    }
    if (!t || t === $("chanBody")) return;
    ev.stopPropagation();
    kickOne(t.getAttribute("data-ip"), t.getAttribute("data-port"),
      t.getAttribute("data-peer"), t);
  });

  // ---- WS live push (Diag frames) with HTTP-poll fallback ----
  // When a Diag frame has been received the periodic load() is skipped and the
  // page is driven by push; any socket failure/staleness flips back to the
  // existing poll (which stays wired as the safety net).
  var live = false;
  var ws = null;
  var wsRetry = null;
  var lastFrameMs = 0;
  var WS_STALE_MS = 15000;
  var wsLogs = false;   // log panel is being fed by WS LogLines frames
  var wsLogFile = "";   // file name carried by the latest LogLines frame

  function wsSend(obj) {
    if (ws && ws.readyState === 1) ws.send(JSON.stringify(obj));
  }
  function wsPing() {
    if (ws && ws.readyState === 1) ws.send("ping");
  }
  function wsSubState() {
    wsSend({ type: "sub", diag: true, logs: true, paused: paused || document.hidden });
  }

  // Append live log lines pushed over WS using the same rendering path as the
  // HTTP tail (metadata base comes from the last /api/logs response).
  function wsAppendLogLines(lines) {
    if (!lines || !lines.length) return;
    // A pinned older file should not mix in lines from today's live file.
    if (logUserFile && logCurFile && wsLogFile && logCurFile !== wsLogFile) return;
    var base = (lastLog && typeof lastLog === "object") ? lastLog : {};
    var tail = Object.assign({}, base, {
      enabled: true,
      file: wsLogFile || logCurFile || base.file || "",
      lines: lines,
      next_offset: null,
    });
    renderLog(tail, false);
  }

  function wsConnect() {
    if (ws && (ws.readyState === 0 || ws.readyState === 1)) return;
    var proto = (location.protocol === "https:") ? "wss://" : "ws://";
    var sock;
    try {
      sock = new WebSocket(proto + location.host + "/ws");
    } catch (e) {
      scheduleWsReconnect();
      return;
    }
    ws = sock;
    sock.onopen = function () { wsSubState(); };
    sock.onmessage = function (ev) {
      lastFrameMs = Date.now();
      var m = null;
      try { m = JSON.parse(ev.data); } catch (e) { return; }
      if (!m) return;
      if (m.type === "Diag" && m.data) {
        live = true;
        setConn(true);
        // A Diag frame proves the socket is subscribed to logs as well
        // (sub {logs:true}), so the log panel can stop its HTTP tail even
        // before the first LogLines frame (a quiet engine pushes none).
        wsLogs = true;
        var el = $("err");
        if (el) el.classList.remove("show");
        render(m.data);
        return;
      }
      if (m.type === "LogLines") {
        wsLogFile = m.file || wsLogFile;
        wsLogs = true;
        wsAppendLogLines(m.lines || []);
      }
    };
    sock.onclose = function () {
      live = false;
      ws = null;
      var hadLogs = wsLogs;
      wsLogs = false;
      wsLogFile = "";
      // Logs fall back to the HTTP tail with one full re-read so the offsets
      // stay in sync with everything that arrived over the socket.
      if (hadLogs) fetchLogs(true, true);
      scheduleWsReconnect();
    };
    sock.onerror = function () {
      try { sock.close(); } catch (e) {}
    };
  }
  function scheduleWsReconnect() {
    if (wsRetry || document.hidden) return;
    wsRetry = setTimeout(function () {
      wsRetry = null;
      wsConnect();
    }, 3000);
  }
  function wsEnsureLive() {
    // Stale watchdog: no frame for WS_STALE_MS → drop and let poll take over
    // until the socket reconnects.
    if (live && lastFrameMs && (Date.now() - lastFrameMs) > WS_STALE_MS) {
      live = false;
      if (ws) { try { ws.close(); } catch (e) {} }
    }
    if (!live) wsConnect();
  }

  // Refresh interval picker (1/2/3/5/10 s — 0.5 s removed so polling cannot
  // drown the engine/log file), remembered in localStorage. Polling pauses
  // while the tab is hidden and resumes with one immediate refresh on return.
  var REFRESH_KEY = "omniiptv_status_refresh_sec";
  var REFRESH_ALLOWED = { "1": 1, "2": 1, "3": 1, "5": 1, "10": 1 };
  var refreshSec = 2;

  function pollTick() {
    if (paused) return;
    wsEnsureLive();          // keep the push alive; reconnect when stale/closed
    if (live) wsPing();      // keep the server's idle timer fresh
    if (!live) load();       // HTTP-poll fallback while no Diag frame is flowing
    if (!wsLogs && !logBusy) fetchLogs(); // HTTP tail only while not on WS push
  }

  function applyRefreshInterval(sec) {
    refreshSec = sec;
    if (timer) clearInterval(timer);
    timer = setInterval(pollTick, Math.round(parseFloat(sec) * 1000));
  }

  function initRefreshSelect() {
    var saved = localStorage.getItem(REFRESH_KEY);
    if (saved === "0.5") saved = "1"; // 0.5 s is no longer offered; keep memory sane
    var val = (saved && REFRESH_ALLOWED[saved]) ? saved : "2";
    $("refreshSel").value = val;
    $("refreshSel").addEventListener("change", function () {
      localStorage.setItem(REFRESH_KEY, this.value);
      applyRefreshInterval(this.value);
      if (!paused) {
        load();
        fetchLogs();
      }
    });
    applyRefreshInterval(val);
  }

  // Stop polling while the tab is hidden so background tabs do not keep the
  // engine busy; refresh immediately on return. WS push pauses likewise.
  document.addEventListener("visibilitychange", function () {
    if (document.hidden) {
      if (timer) { clearInterval(timer); timer = null; }
      wsSubState();
    } else if (!timer) {
      applyRefreshInterval(refreshSec);
      wsSubState();
      if (!paused) {
        // Ask the server for a fresh frame; only fall back to HTTP when the
        // push is not live yet (avoids redundant requests on every tab return).
        if (!live) load();
        if (!wsLogs) fetchLogs();
      }
    }
  });

  function load() {
    if (diagBusy) return; // coalesce: never stack a poll on an in-flight one
    diagBusy = true;
    fetch("/api/diag", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) { throw new Error("unexpected payload"); }
        setConn(true);
        $("err").classList.remove("show");
        render(j.data);
      })
      .catch(function (e) {
        setConn(false);
        var el = $("err");
        el.textContent = "无法获取 /api/diag：" + e.message + "（引擎可能未运行或连接中断）";
        el.classList.add("show");
      })
      .finally(function () { diagBusy = false; });
  }

  $("pauseBtn").addEventListener("click", function () {
    paused = !paused;
    this.textContent = paused ? "继续刷新" : "暂停刷新";
    wsSubState(); // mirror the pause to the server (stops diag pushes)
    if (paused) {
      setConn(false); // reflects the paused state
    } else {
      load();     // next poll outcome decides the real status
      fetchLogs();
    }
  });

  loadOpenKeys(); // restore previously expanded 播放客户端订阅 rows
  initRefreshSelect();
  wsConnect();
  load();
  fetchLogs();
})();