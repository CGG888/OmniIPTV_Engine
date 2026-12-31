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

  // Render one headline figure as a large tabular number + a quiet unit, so
  // "41.1 MB" reads as one calm metric instead of a line of body text.
  // Only presentation changes: callers still pass the exact measured value.
  function setMetric(id, value) {
    var el = $(id);
    if (!el) return;
    var box = el.querySelector(".val");
    if (!box) return;
    var txt = String(value == null ? "-" : value).trim();
    var m = /^([-+]?\d[\d,]*(?:\.\d+)?)(.*)$/.exec(txt);
    box.innerHTML = "";
    var num = document.createElement("span");
    num.className = "kpi-num";
    var unitTxt = "";
    if (m) {
      num.textContent = m[1] + (m[2] === "%" ? "%" : "");
      unitTxt = m[2] === "%" ? "" : m[2].trim();
    } else {
      num.textContent = txt;
    }
    box.appendChild(num);
    if (unitTxt) {
      var unit = document.createElement("span");
      unit.className = "kpi-unit";
      unit.textContent = unitTxt;
      box.appendChild(unit);
    }
  }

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
  // 合并后的「播放客户端订阅」表：组播行由 renderChannels 写、单播/回看行由
  // renderUnicast 追加，最后 finishClients 统一收尾（空态/标题/行高）。
  var lastClientStats = { viewers: 0, activeGroups: 0 };
  var lastUnicastCount = 0;
  // 单播详情行的展开键（`u|…`）由 renderUnicast 自己维护：组播行的清理循环只看
  // 组播组键，不能把单播的展开状态误删（否则每 2s 轮询都会把它折回去）。
  var lastUniKeys = {};

  function fmtBps(v) {
    v = v || 0;
    if (v >= 1e9) return (v / 1e9).toFixed(2) + " GB/s";
    if (v >= 1e6) return (v / 1e6).toFixed(2) + " MB/s";
    if (v >= 1e3) return (v / 1e3).toFixed(1) + " KB/s";
    return Math.round(v) + " B/s";
  }
  function fmtGB(v) { return (v / 1e9).toFixed(2) + " GB"; }
  // Seconds east of UTC → "UTC+8" / "UTC+5:30" / "UTC-3" / "UTC" (P0-2 detail).
  function fmtUtcOffset(secs) {
    secs = Number(secs || 0);
    if (!secs) return "UTC";
    var sign = secs < 0 ? "-" : "+";
    var total = Math.round(Math.abs(secs) / 60);
    var h = Math.floor(total / 60), m = total % 60;
    return "UTC" + sign + h + (m ? ":" + (m < 10 ? "0" : "") + m : "");
  }

  // Draw one or two series as a soft line chart on the given canvas: three
  // hairline guides, rounded 2px strokes and an optional translucent area for
  // the primary series. Colours always come from the active theme tokens.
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
    var pad = 3;
    var plotH = ch - pad * 2;
    // Horizontal guides only — they orient the eye without becoming chart junk.
    ctx.save();
    ctx.strokeStyle = chartVar("--line-soft", "rgba(128,128,128,.22)");
    ctx.lineWidth = 1;
    ctx.beginPath();
    for (var g = 0; g <= 2; g++) {
      var gy = Math.round(pad + plotH * g / 2) + 0.5;
      ctx.moveTo(pad, gy);
      ctx.lineTo(cw - pad, gy);
    }
    ctx.stroke();
    ctx.restore();
    series.forEach(function (s) {
      var pts = s.data.length;
      if (!pts) return;
      function trace() {
        for (var i = 0; i < pts; i++) {
          var x = pad + (i / (n - 1)) * (cw - pad * 2);
          var y = ch - pad - (Math.max(0, Math.min(s.data[i], max)) / max) * plotH;
          if (i === 0) ctx.moveTo(x, y); else ctx.lineTo(x, y);
        }
      }
      if (s.fill && n > 1) {
        ctx.save();
        ctx.beginPath();
        trace();
        ctx.lineTo(cw - pad, ch - pad);
        ctx.lineTo(pad, ch - pad);
        ctx.closePath();
        ctx.globalAlpha = 0.10;
        ctx.fillStyle = s.color;
        ctx.fill();
        ctx.restore();
      }
      ctx.save();
      ctx.strokeStyle = s.color;
      ctx.lineWidth = 2;
      ctx.lineJoin = "round";
      ctx.lineCap = "round";
      ctx.beginPath();
      trace();
      ctx.stroke();
      // A small endpoint marks the newest sample.
      var lx = pad + ((pts - 1) / (n - 1)) * (cw - pad * 2);
      var ly = ch - pad - (Math.max(0, Math.min(s.data[pts - 1], max)) / max) * plotH;
      ctx.fillStyle = s.color;
      ctx.beginPath();
      ctx.arc(lx, ly, 2.4, 0, Math.PI * 2);
      ctx.fill();
      ctx.restore();
    });
  }

  function renderSys(s) {
    if (!s) return;
    var cpuEl = $("t-cpu"), memEl = $("t-mem"),
        rxEl = $("t-rx"), txEl = $("t-tx");

    var cpu = s.cpu_pct || 0, proc = s.proc_cpu_pct || 0;
    setMetric("t-cpu", cpu.toFixed(0) + "%");
    $("cpuHint").textContent = "系统负载 · 引擎进程 " + proc.toFixed(0) + "% / " + (s.ncpu || 1) + " 核";
    cpuEl.classList.remove("warn", "bad", "warn2");
    if (cpu > 90) cpuEl.classList.add("bad");
    else if (cpu > 70) cpuEl.classList.add("warn2");

    var rss = s.proc_rss_kb || 0, mt = s.mem_total_kb || 0, ma = s.mem_avail_kb || 0;
    setMetric("t-mem", (rss / 1024).toFixed(1) + " MB");
    var usedPct = mt ? (100 * (mt - ma) / mt) : 0;
    $("memHint").textContent = "引擎 RSS · 系统已用 " + usedPct.toFixed(0) + "% (可用 " +
      (ma / 1048576).toFixed(1) + "G / " + (mt / 1048576).toFixed(1) + "G)";
    memEl.classList.remove("warn", "bad", "warn2");
    if (usedPct > 90) memEl.classList.add("bad");
    else if (usedPct > 75) memEl.classList.add("warn2");

    var rx = s.play_rx_bps || 0, tx = s.play_tx_bps || 0;
    setMetric("t-rx", fmtBps(rx));
    setMetric("t-tx", fmtBps(tx));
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
  function chartVar(name, fallback) {
    var v = (getComputedStyle(document.documentElement).getPropertyValue(name) || "").trim();
    return v || fallback || "#888888"; // theme.css always defines these; this is a fallback
  }

  function drawTrends() {
    drawSeries($("trCpu"), [{ data: histCpu, color: chartVar("--chart-cpu"), fill: true }], 100);
    drawSeries($("trNet"), [
      { data: histRx, color: chartVar("--chart-rx"), fill: true },
      { data: histTx, color: chartVar("--chart-tx") },
    ], 0);
    drawSeries($("trProc"), [{ data: histProc, color: chartVar("--chart-proc"), fill: true }], 0);
  }

  // Repaint with the new palette when the user switches skin (same history).
  // The first uithemechange fires while <head> is parsed - before this file
  // runs - so it is only missed once, and the next poll paints correctly.
  document.addEventListener("uithemechange", drawTrends);
  // Canvas bitmaps do not follow CSS layout; redraw once the new width settles.
  var trendResizeTimer = null;
  window.addEventListener("resize", function () {
    if (trendResizeTimer) clearTimeout(trendResizeTimer);
    trendResizeTimer = setTimeout(drawTrends, 120);
  });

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
  // 播放状态三态（用户口径 m07186）：直播 / 时移 / 回看。组播永远是直播；单播由
  // 后端按回看时间窗起点打 `mode`（live / timeshift / catchup），前端只做映射，
  // 不再把 lifecycle（播放中/排空）混进这一列 —— 那是会话生命期，属于流格式侧的副行。
  function playState(mode) {
    var map = {
      live: ["b-green", "直播"],
      timeshift: ["b-amber", "时移"],
      catchup: ["b-blue", "回看"]
    };
    var m = map[mode] || map.live;
    return '<span class="badge ' + m[0] + '">' + m[1] + "</span>";
  }
  // 流格式（链路封装）：组播是运营商送到网卡的 TS over RTP；RTSP 桥是引擎自己发
  // DESCRIBE/SETUP，媒体走 TCP 交织（RTP-over-TCP）；http 直取是 TS-over-HTTP；
  // HLS 是 HTTP 上的分片播放列表（TS 分片，HLS 只是多一层清单）。
  function streamFormat(s) {
    var map = {
      rtsp: "RTSP / RTP-over-TCP",
      http: "TS-over-HTTP",
      hls: "HLS（TS-over-HTTP）"
    };
    return map[s.kind] || esc(s.kind || "-");
  }
  // 表内用的短写法：协议本身已经由「类型」列的彩色微标表达（RTP / RTSP / HTTP /
  // HLS），这一列只留链路封装，避免同一行里重复同一个词、把列宽撑开。
  function formatShort(s) {
    var map = {
      rtp: "TS-over-RTP",
      rtsp: "RTP-over-TCP",
      http: "TS-over-HTTP",
      hls: "HLS"
    };
    return map[s.kind] || esc(s.kind || "-");
  }
  // 类型 / 协议的彩色微标（用户 2026-12-12 要求）：组播蓝、单播绿为实底；协议用
  // 描边小胶囊区分 RTP（灰）/ RTSP（主题色）/ HTTP（绿）/ HLS（琥珀），这样一眼能
  // 分出「这是组播还是单播、走的什么协议」，又不和「状态」列的直播/时移/回看撞色。
  function kindBadge(multicast) {
    return multicast
      ? '<span class="badge pill-kind pill-mc">组播</span>'
      : '<span class="badge pill-kind pill-uc">单播</span>';
  }
  function protoBadge(s) {
    var map = {
      rtp: ["proto-rtp", "RTP"],
      rtsp: ["proto-rtsp", "RTSP"],
      http: ["proto-http", "HTTP"],
      hls: ["proto-hls", "HLS"]
    };
    var k = (s && s.kind) || "rtp";
    var m = map[k] || ["proto-rtp", String(k).toUpperCase()];
    return '<span class="badge pill-proto ' + m[0] + '" title="' +
      esc(streamFormat(s || { kind: k })) + '">' + m[1] + "</span>";
  }
  // FCC phase of the client-facing stream: a zap is served from the operator's
  // unicast burst first and switches to multicast when the server says so, so
  // this cell changes while the channel keeps playing.
  function fccTxt(fcc) {
    var map = {
      requesting: '<span class="badge b-blue">FCC 请求中</span>',
      unicast: '<span class="badge b-amber">FCC 单播活跃</span>',
      multicast: '<span class="badge b-green">组播活跃</span>',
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
  function setConn(ok) {
    var el = $("conn");
    if (!el) return;
    var dot = el.querySelector(".dot");
    var txt = $("connTxt");
    el.classList.remove("paused");
    if (paused) {
      el.classList.add("paused");
      el.dataset.state = "paused";
      if (dot) dot.classList.remove("ok");
      txt.textContent = "已暂停";
    } else if (ok) {
      el.dataset.state = "ok";
      if (dot) dot.classList.add("ok");
      txt.textContent = "实时连接正常";
    } else {
      el.dataset.state = "error";
      if (dot) dot.classList.remove("ok");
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
    var html = head + '<div class="subs detail-title">客户端（' +
      subs.length + "）：</div>";
    subs.forEach(function (s) {
      html += '<div class="subs detail-client"><span class="peer">' + esc(s.peer) +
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
        '">断开</button></div>';
    });
    return html;
  }

  // 单播 / 回看行的展开明细：与组播 detail 同排版 —— 所属频道与源序号、完整上游
  // 地址与请求路径、客户端连接信息（peer / 接入 / 空闲 / 请求次数 / 上游应答），
  // 以及「断开」按钮（POST /api/stream/disconnect-unicast）。组播的断开作用于
  // IGMP 组/订阅者，单播的断开必须按 `peer + authority` 停掉代理并在封禁窗口内
  // 拒绝重连，所以用独立端点。
  function buildUnicastDetail(s) {
    var where = s.channel
      ? "所属频道: <b>" + esc(s.channel.name || ("#" + s.channel.id)) +
        "</b> · 源" + (s.channel.index != null ? s.channel.index : "?")
      : '所属频道: <span class="badge b-gray">未登记频道</span>';
    var html = '<div class="subs">' + where +
      " · 上游 <span class=\"mono\">" + esc(s.authority || "-") + "</span>" +
      " · " + streamFormat(s) +
      " · " + esc(s.mode === "live" ? "直播" : s.mode === "timeshift" ? "时移" : "回看") +
      "</div>";
    // 回看窗口解释/改写（P0-2）：播放器发了什么、引擎按什么规则/时区理解、
    // 最终转发什么 —— 排障"回放偏几小时"时不用翻 debug 日志。
    if (s.rewrite) {
      var w = s.rewrite;
      var ruleText = { "auto": "自动探测", "configured seek_name": "配置 seek_name",
        "url seek_name": "URL seek_name" }[w.rule] || w.rule || "-";
      var tzText = { "ua": "UA TZ/", "config": "配置 default_timezone", "utc": "UTC（未配置时区）" }[w.timezone] || w.timezone || "-";
      html += '<div class="subs">回看参数: <span class="mono">' + esc(w.parameter || "-") + "</span> " +
        esc(w.from || "-") + (w.rewritten ? " → " + esc(w.to || "-") : "（原样透传）") +
        " · 规则 " + esc(ruleText) +
        " · 时区 " + esc(tzText) + " " + esc(fmtUtcOffset(w.tz_offset_secs)) + "</div>";
    }
    var path = s.example_path || "";
    if (path) {
      html += '<div class="subs">完整路径: <span class="mono detail-path">' +
        esc(path) + "</span></div>";
    }
    html += '<div class="subs detail-title">客户端（1）：</div>';
    html += '<div class="subs detail-client"><span class="peer">' +
      esc(s.peer || "-") + "</span> · 接入 " + fmtDur(s.age_secs || 0) +
      (s.idle_secs > 3 ? " · 空闲 " + fmtDur(s.idle_secs) : "") +
      " · 请求 " + (s.requests || 0) + " 次" +
      (s.last_status ? " · 上游应答 " + esc(String(s.last_status)) : "");
    if (s.peer && s.authority) {
      html += ' <button class="kickUni" type="button" data-peer="' + esc(s.peer) +
        '" data-authority="' + esc(s.authority) +
        '" data-label="' + esc(s.channel ? (s.channel.name || ("#" + s.channel.id)) : s.authority) +
        '">断开</button>';
    }
    return html + "</div>";
  }

  // 所属频道 cell: logical channel name + current/backup source badge with the
  // 1-based source number (当前源1 / 备份源2), or 未登记 for unbound addresses.
  function chanNameCell(t) {
    if (!t) return '<span class="badge b-gray">未登记频道</span>';
    var num = (t.index != null && t.index > 0) ? String(t.index) : "";
    var txt = t.role === "active" ? "当前源" : "备份源";
    var cls = t.role === "active" ? "b-blue" : "b-amber";
    return '<div class="chan-name">' + esc(t.name || ("#" + t.id)) + "</div>" +
      '<span class="badge ' + cls + '">' + txt + num + "</span>";
  }

  // 单播行的"频道 / 上游"：与组播同样先给频道名 + 1-based 源序号（后端按请求
  // host:port + path 匹配回频道源；未登记时给灰色徽标），再给上游 authority 与
  // 客户端 peer。**完整请求路径只在展开明细里**（用户 2026-12-12 反馈：单播行仍
  // 有轻微挤压）—— 运营商 PLTV 路径 120+ 字符，留在主行会把数字列挤窄。
  function unicastChannelCell(s) {
    var c = s.channel;
    var head = c
      ? '<div class="chan-name">' + esc(c.name || ("#" + c.id)) + "</div>" +
        '<span class="badge b-blue">源' + (c.index != null ? c.index : "?") + "</span>"
      : '<span class="badge b-gray">未登记频道</span>';
    var peer = s.peer ? ' · peer <span class="mono">' + esc(s.peer) + "</span>" : "";
    return head +
      '<div class="up-main" title="' + esc(s.authority || "-") + '">' +
      '<b class="mono">' + esc(s.authority || "-") + "</b>" + peer + "</div>";
  }

  // Fixed-height panels: budget VISIBLE_ROWS table rows and scroll the rest
  // inside the wrapper. With `force`, the wrapper height is ALWAYS the 5-row
  // budget (rows < 5 keep the panel height stable, top-aligned); otherwise the
  // panel only scrolls once it exceeds the budget. Detail rows (expandable
  // subscriber lists) are never counted toward the row budget.
  var VISIBLE_ROWS = 5;
  // The three detail blocks live in one fixed-height tab box (2026-12-12), so a
  // per-table row budget would fight the pane's flex height: let CSS own the
  // height and keep every table scrolling inside the pane instead.
  var TABBED = true;
  function capRows(wrapId, force) {
    var wrap = document.getElementById(wrapId);
    if (!wrap) return;
    if (TABBED) {
      wrap.style.height = "";
      wrap.style.maxHeight = "";
      return;
    }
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

  // Shared expand/collapse behaviour for multicast and unicast client rows.
  // The highlight is a class now (no inline colours), and rows are reachable
  // from the keyboard just like any other disclosure control.
  function setRowOpen(row, detail, key, show) {
    openKeys[key] = show;
    persistOpenKeys(); // remember the open state across reloads
    detail.style.display = show ? "" : "none";
    row.classList.toggle("is-open", !!show);
    row.setAttribute("aria-expanded", show ? "true" : "false");
  }
  function bindRowToggle(row, detail, key, isOpen) {
    row.classList.toggle("is-open", isOpen);
    row.setAttribute("aria-expanded", isOpen ? "true" : "false");
    row.addEventListener("click", function () {
      setRowOpen(row, detail, key, detail.style.display === "none");
    });
    row.addEventListener("keydown", function (ev) {
      if (ev.target !== row) return;
      if (ev.key === "Enter" || ev.key === " ") {
        ev.preventDefault();
        setRowOpen(row, detail, key, detail.style.display === "none");
      }
    });
  }

  function stOpLabel(code, label) {
    if (label) return label;
    var k = String(code || "").trim().toLowerCase();
    return ({ telecom: "电信", mobile: "移动", unicast: "联通", unicom: "联通", cable: "广电", other: "其他" })[k] || "";
  }
  function stSourceMeta(ch) {
    if (!ch) return "";
    var parts = [];
    var op = stOpLabel(ch.operator, ch.operator_label);
    if (op) parts.push('<span class="badge b-blue" title="运营商">' + esc(op) + "</span>");
    var lname = String(ch.line_name || "").trim();
    var lkey = String(ch.line_key || "").trim();
    var line = (lname && lkey && lname !== lkey) ? (lname + "（" + lkey + "）") : (lname || lkey);
    if (line) parts.push('<span class="badge b-amber" title="线路绑定 ' + esc(lkey) + '">线路 ' + esc(line) + "</span>");
    var iface = String(ch.interface_name || "").trim();
    var low = iface.toLowerCase();
    if (iface && low.indexOf("http://") !== 0 && low.indexOf("https://") !== 0) {
      parts.push('<span class="badge b-gray" title="对齐接口">' + esc(iface) + "</span>");
    }
    return parts.length ? " " + parts.join(" ") : "";
  }

  function renderChannels(list) {
    var body = $("clientBody");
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
      row.tabIndex = 0;
      var isOpen = !!openKeys[key];
      row.innerHTML =
        '<td data-label="类型">' + kindBadge(true) + " " + protoBadge({ kind: "rtp" }) + "</td>" +
        '<td data-label="频道 / 上游">' + chanNameCell(ch.channel) + stSourceMeta(ch.channel) +
        '<div class="up-main"><b class="mono">' + esc(ch.multicast_ip) + ":" + ch.port + "</b>" +
        (ch.interface ? " · iface " + esc(ch.interface) : "") + "</div></td>" +
        '<td data-label="状态">' + playState("live") + "</td>" +
        '<td data-label="流格式">' + modeTxt(ch.mode) +
        '<div class="src-url">' + badge(ch.lifecycle) +
        (ch.fcc && ch.fcc !== "none" ? " " + fccTxt(ch.fcc) : "") + "</div></td>" +
        '<td data-label="观看 / 请求" class="num">' + (ch.viewers || 0) + "</td>" +
        '<td data-label="包/秒" class="num">' + (pps ? pps.toFixed(0) : "-") + "</td>" +
        '<td data-label="下行 RX" class="num">' + (kbRx ? fmtRate(kbRx) : "-") + "</td>" +
        '<td data-label="上行 TX" class="num">' + (kbTx ? fmtRate(kbTx) : "-") + "</td>" +
        '<td data-label="丢弃 / 空闲" class="num">' + (ch.dropped_subs_total || 0) + "</td>" +
        '<td data-label="存活" class="num">' + fmtDur(ch.age_secs || 0) + "</td>";

      var detail = document.createElement("tr");
      detail.className = "detail-row";
      detail.style.display = isOpen ? "" : "none";
      var detailCell = document.createElement("td");
      detailCell.colSpan = 10;
      detailCell.innerHTML = buildDetail(ch);
      detail.appendChild(detailCell);

      bindRowToggle(row, detail, key, isOpen);

      body.appendChild(row);
      body.appendChild(detail);
      newRows[key] = true;
    });

    // drop stale rate samples and expansion state for channels that left
    Object.keys(prev).forEach(function (k) { if (!newRows[k]) delete prev[k]; });
    var droppedOpen = false;
    Object.keys(openKeys).forEach(function (k) {
      // 单播详情键（`u|…`）归 renderUnicast / finishClients 管，这里不能碰。
      if (!newRows[k] && k.indexOf("u|") !== 0) { delete openKeys[k]; droppedOpen = true; }
    });
    if (droppedOpen) persistOpenKeys();

    lastClientStats.viewers = viewers;
    lastClientStats.activeGroups = activeGroups;
    setMetric("t-sub", viewers);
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
        '<td data-label="频道"><b>' + esc(c.name) + "</b> <span class='badge b-gray'>#" +
          (c.id != null ? c.id : "-") + "</span></td>" +
        '<td data-label="异常源 / 状态">' + cells + "</td>" +
        '<td data-label="熔断器">' + cbHtml + "</td>";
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
    setMetric("t-ch", st.channel_count != null ? st.channel_count : "-");
    setMetric("t-ws", (d.ws_console && d.ws_console.connections != null)
      ? d.ws_console.connections : "-");
    var db = d.db || {};
    setMetric("t-db", db.open != null ? db.open : "-");
    $("dbHint").textContent = "open " + (db.open != null ? db.open : "-") +
      " / idle " + (db.idle != null ? db.idle : "-");
    setMetric("t-src", (d.channels || []).length);
    var caps = st.caps || {};
    $("capTxt").textContent = "组播 " + caps.max_channels + " · 订阅 " + caps.max_subscriptions;
    var counters = st.counters || {};

    // Slow-subscriber drop total + recent per-second rate.
    var dropSum = (st.channels || []).reduce(function (a, c) { return a + (c.dropped_subs_total || 0); }, 0);
    setMetric("t-drop", dropSum);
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
    setMetric("t-redir", pol.redirects_total || 0);
    setMetric("t-rej", pol.rejected_no_target_total || 0);
    $("cUptime").textContent = fmtDur(srv.uptime_seconds || 0);
    var ftVer = $("ftVer");
    if (ftVer) ftVer.textContent = "v" + (srv.version || "-");
    document.title = "OmniIPTV Engine · 连接状态 (" + fmtDur(srv.uptime_seconds || 0) + ")";
    renderSys(d.sys);
    renderChannels(st.channels || []);
    renderUnicast(st.unicast || []);
    renderSources(d.channels || []);
    finishClients();
    capRows("srcTblWrap");
  }

  // 单播 / 回看会话（HTTP、HLS、RTSP 代理）。频道表只看得见组播 join，所以这些
  // 走代理的播放以前在面板上完全不可见 —— 明明在取流，却像"没工作"。
  // 单播 / 回看行：结构、列宽、展开明细都与组播行同构（用户 2026-12-11 要求
  // 「让单播和组播的样式布局都一致」）。差异只在"这是一路上游单播"：观看数固定
  // 1（一个 peer），请求次数、链路与断开按钮放进展开明细（与组播的客户端列表同
  // 位置），这样主行不会被长地址和多余字段撑高。
  function renderUnicast(list) {
    lastUnicastCount = list.length;
    if (!list.length) return;
    var body = $("clientBody");
    var seen = {};
    list.forEach(function (s) {
      var key = "u|" + (s.authority || "") + "|" + (s.group || "") + "|" +
        (s.mode || "") + "|" + (s.peer || "");
      seen[key] = true;
      var isOpen = !!openKeys[key];
      // 单播行与组播行同口径：主行只显示实时速率，不显示累计流量（用户
      // 2026-12-11 要求"单播上下行只要实时数据"）；累计字节数留在展开明细里，
      // 需要看总量时点开行即可。
      var rxRate = (s.rx_bps != null) ? fmtRate((s.rx_bps || 0) * 8 / 1000) : "-";
      var txRate = (s.tx_bps != null) ? fmtRate((s.tx_bps || 0) * 8 / 1000) : "-";
      // 「应答」只在真有上游状态码时显示：RTSP 桥不落 `last_status`（=0），以前
      // 恒显示"应答 -"，看起来像失败（用户反馈）。
      var statusLine = s.last_status
        ? '<div class="src-url">应答 ' + esc(String(s.last_status)) + "</div>" : "";
      var row = document.createElement("tr");
      row.className = "chan-click";
      row.tabIndex = 0;
      row.innerHTML =
        '<td data-label="类型">' + kindBadge(false) + " " + protoBadge(s) + "</td>" +
        '<td data-label="频道 / 上游">' + unicastChannelCell(s) + stSourceMeta(s.channel) + "</td>" +
        '<td data-label="状态">' + playState(s.mode) + "</td>" +
        '<td data-label="流格式">' + formatShort(s) + statusLine + "</td>" +
        '<td data-label="观看 / 请求" class="num">1</td>' +
        '<td data-label="包/秒" class="num">-</td>' +
        '<td data-label="下行 RX" class="num">' + rxRate + "</td>" +
        '<td data-label="上行 TX" class="num">' + txRate + "</td>" +
        '<td data-label="丢弃 / 空闲" class="num">' + fmtDur(s.idle_secs || 0) + "</td>" +
        '<td data-label="存活" class="num">' + fmtDur(s.age_secs || 0) + "</td>";

      var detail = document.createElement("tr");
      detail.className = "detail-row";
      detail.style.display = isOpen ? "" : "none";
      var detailCell = document.createElement("td");
      detailCell.colSpan = 10;
      detailCell.innerHTML = buildUnicastDetail(s);
      detail.appendChild(detailCell);
      bindRowToggle(row, detail, key, isOpen);
      body.appendChild(row);
      body.appendChild(detail);
    });
    lastUniKeys = seen;
  }

  // 合并表的收尾：空态、标题计数、5 行固定高度。组播行由 renderChannels 写、
  // 单播/回看行由 renderUnicast 追加，两者共用同一个 tbody，不再分两块。
  function finishClients() {
    var body = $("clientBody");
    var empty = $("clientEmpty");
    var wrap = $("clientTblWrap");
    var rows = body.querySelectorAll("tr:not(.detail-row)");
    if (rows.length) {
      empty.style.display = "none";
      wrap.style.display = "";
    } else {
      empty.style.display = "";
      wrap.style.display = "none";
    }
    var s = lastClientStats;
    // 清掉已消失的单播详情展开键（页面每 2s 重建行）。
    var droppedUni = false;
    Object.keys(openKeys).forEach(function (k) {
      if (k.indexOf("u|") === 0 && !lastUniKeys[k]) { delete openKeys[k]; droppedUni = true; }
    });
    if (droppedUni) persistOpenKeys();
    $("subCount").textContent = "共 " + s.viewers + " 个播放客户端 / " +
      s.activeGroups + " 个活动频道" +
      (lastUnicastCount ? " · 单播代理 " + lastUnicastCount + " 路" : "");
    capRows("clientTblWrap", true);
  }

  // 单播 / 回看行的「断开」：按 peer + authority 停掉代理转发，并在封禁窗口内
  // 拒绝它重连（HLS 播放器会很快重试，见 unicast_sessions::cancel）。
  async function kickUnicast(peer, authority, label, btn) {
    if (!(await window.uiConfirm("确定断开 " + (label || authority) + " 的播放（" + peer + "）？",
      { title: "断开播放", okText: "断开" }))) return;
    var old = btn.textContent;
    btn.disabled = true;
    btn.textContent = "断开中…";
    fetch("/api/stream/disconnect-unicast?peer=" + encodeURIComponent(peer) +
      "&authority=" + encodeURIComponent(authority), { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "操作失败");
        load();
      })
      .catch(function (e) { alert("断开失败: " + e.message); })
      .finally(function () { btn.disabled = false; btn.textContent = old; });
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
  // Two flavours: multicast viewers (kickOne: ip/port/peer) and unicast / catch-up
  // plays (kickUnicast: peer/authority).
  $("clientBody").addEventListener("click", function (ev) {
    var t = ev.target;
    while (t && t !== $("clientBody") &&
      !(t.classList && (t.classList.contains("kickOne") || t.classList.contains("kickUni")))) {
      t = t.parentNode;
    }
    if (!t || t === $("clientBody")) return;
    ev.stopPropagation();
    if (t.classList.contains("kickUni")) {
      kickUnicast(t.getAttribute("data-peer"), t.getAttribute("data-authority"),
        t.getAttribute("data-label"), t);
      return;
    }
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
    var label = $("ftRefresh");
    if (label) label.textContent = String(sec);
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
    this.setAttribute("aria-pressed", paused ? "true" : "false");
    wsSubState(); // mirror the pause to the server (stops diag pushes)
    if (paused) {
      setConn(false); // reflects the paused state
    } else {
      var conn = $("conn");
      if (conn) conn.dataset.state = "loading";
      if (conn) $("connTxt").textContent = "正在刷新…";
      load();     // next poll outcome decides the real status
      fetchLogs();
    }
  });

  loadOpenKeys(); // restore previously expanded 播放客户端订阅 rows
  // Tabs for the three lower blocks. The panes keep a fixed height declared in
  // status.css, so switching never reflows the page; anything that measures the
  // DOM (log auto-scroll) is re-run when its pane becomes visible.
  var TAB_KEY = "omniStatusTab";
  function initTabs() {
    var bar = document.querySelector(".tabs");
    if (!bar) return;
    var tabs = Array.prototype.slice.call(bar.querySelectorAll(".tab"));
    var panes = { clients: $("paneClients"), sources: $("paneSources"), log: $("paneLog") };
    function activate(name, focus) {
      if (!panes[name]) name = "clients";
      var i;
      for (i = 0; i < tabs.length; i++) {
        var on = tabs[i].getAttribute("data-tab") === name;
        tabs[i].classList.toggle("active", on);
        tabs[i].setAttribute("aria-selected", on ? "true" : "false");
      }
      for (var k in panes) if (panes[k]) panes[k].classList.toggle("active", k === name);
      try { localStorage.setItem(TAB_KEY, name); } catch (e) {}
      if (name === "log") {
        var bx = $("logBox");
        if (bx && $("logFollow").checked) bx.scrollTop = bx.scrollHeight;
      }
      if (focus) {
        var btn = bar.querySelector('[data-tab="' + name + '"]');
        if (btn) btn.focus();
      }
    }
    for (var t = 0; t < tabs.length; t++) {
      (function (tab) {
        tab.addEventListener("click", function () { activate(tab.getAttribute("data-tab"), false); });
      })(tabs[t]);
    }
    var saved = null;
    try { saved = localStorage.getItem(TAB_KEY); } catch (e) {}
    activate(saved || "clients", false);
    window.omniStatusTab = activate;
  }

  initTabs();
  initRefreshSelect();
  wsConnect();
  load();
  fetchLogs();
})();
