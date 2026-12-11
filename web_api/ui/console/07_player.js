// OmniIPTV Engine console page - assembly fragment.
// web_api/src/web_assets.rs concatenates ui/console/*.js in file order into the single
// /assets/console/console.js served at runtime. Keep edits inside this fragment and never
// add a second IIFE/"use strict" or reorder files - all fragments share one script scope.
// 07_player.js - Playback modal: native-first then mpegts.js (MSE) fallback, per-source switch, outcome reporting.

  // ---------- mpegts.js Player (dual-track: native first, MSE fallback) ----------
  // Modal HTML injected here so DOM is ready when event listeners attach
  document.body.insertAdjacentHTML("beforeend",
    '<div id="playerModal"><div class="player-box">' +
    '<div class="player-head"><b class="pm-title" id="pmName">频道</b>' +
    '<button class="pm-close" id="pmClose" type="button">✕</button></div>' +
    '<div class="player-screen"><div class="player-bars"></div>' +
    '<video id="pmVideo" class="pm-video" autoplay playsinline controls></video>' +
    '<div class="pm-note" id="pmNote">正在加载播放器…</div></div>' +
    '<div class="player-srcs"><select id="pmSrcSel" class="pm-src-sel"></select>' +
    '<span class="pm-url" id="pmCurUrl"></span></div>' +
    '<div class="player-url" id="pmUrlBar"></div></div></div>'
  );

  var mp = null;           // @rtp2httpd/mpegts.js player instance (MSE)
  var mpMod = null;        // cached ESM module
  var mpLoading = false;   // module import in-flight
  var mpQueue = [];        // callbacks while module loads
  var urlProbeSent = {};   // per-playGeneration HEAD probes (diagnostics)
  var playGen = 0;         // guards stale async play attempts
  var curChan = null;      // channel currently in the modal
  // Play-outcome reporting: record the result of an actual play attempt to
  // the per-source DB marker (index persists across restarts).
  var outPending = false;
  var outIdx = -1;
  var outFailMsg = "";
  var outcomeTimer = null;   // 1 s data-flow watcher (12 ticks = 12 s)
  var outcomeTicks = 0;
  var retryTimer = null;     // auto re-connect to the current active source
  var autoRetries = 3;       // budget per manual play / switch
  var lastPlayUrl = "";

  function beginOutcome(idx) {
    outPending = true;
    outIdx = idx;
    outFailMsg = "";
    outcomeTicks = 0;
    if (outcomeTimer) { clearInterval(outcomeTimer); outcomeTimer = null; }
    // Success is decided by ACTUAL DATA FLOW, not by media events alone:
    // a live stream that never delivers produces neither canplay/playing nor
    // error; conversely some browsers suppress those events even when data is
    // flowing. Watch readyState/currentTime every second.
    outcomeTimer = setInterval(function () {
      var v = document.getElementById("pmVideo");
      if (outPending && v && (v.currentTime > 0 || v.readyState >= 2)) {
        finishOutcome(true); // real frames reached the player
        return;
      }
      outcomeTicks++;
      if (outcomeTicks >= 12) {
        finishOutcome(false, "播放无数据/超时");
      }
    }, 1000);
  }
  function finishOutcome(ok, msg) {
    if (outcomeTimer) { clearInterval(outcomeTimer); outcomeTimer = null; }
    if (!outPending || !curChan || outIdx < 0) return;
    outPending = false;
    var chanId = curChan.id;
    var body = { index: outIdx, ok: !!ok, err: ok ? null : (msg || outFailMsg || "播放失败") };
    fetch("/api/channels/" + chanId + "/play-result", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function () { loadDiag(function () { renderChannels(); }); })
      .catch(function () {});
    // On failure of a multicast stream the engine watchdog may have switched
    // the channel's active source — retry against the current active source.
    if (!ok && /\/rtp\//.test(lastPlayUrl)) scheduleAutoRetry();
  }
  function scheduleAutoRetry() {
    if (retryTimer || !curChan || autoRetries <= 0) return;
    var gen = playGen;
    retryTimer = setTimeout(function () {
      retryTimer = null;
      if (gen !== playGen || !curChan) return; // user switched or closed
      autoRetries--;
      var note = document.getElementById("pmNote");
      if (note) {
        note.textContent = "未收到数据，自动尝试当前源…";
        note.className = "pm-note";
        note.style.display = "block";
      }
      loadDiag(function () {
        if (gen !== playGen || !curChan) return;
        var ch = (diag.channels || []).find(function (x) { return x.id === curChan.id; });
        if (!ch || !ch.sources || !ch.sources.length) return;
        var idx = ch.active_source != null ? ch.active_source : 0;
        if (idx < 0 || idx >= ch.sources.length) idx = 0;
        curChan = ch;
        beginOutcome(idx);
        startPlay(buildPlayUrl(ch, idx));
      });
    }, 3000);
  }
  function stopAutoRetry() {
    if (retryTimer) { clearTimeout(retryTimer); retryTimer = null; }
  }

  // Load @rtp2httpd/mpegts.js (CGG888 fork, ESM-only) via dynamic import.
  // NOTE: plain `mpegts.js@3.1.2` does NOT exist on npm (only <=1.8.2); the
  // fork package name is @rtp2httpd/mpegts.js and it ships ESM only.
  function ensureMpegts(cb) {
    if (mpMod) { cb(mpMod); return; }
    mpQueue.push(cb);
    if (mpLoading) return;
    mpLoading = true;
    import("https://cdn.jsdelivr.net/npm/@rtp2httpd/mpegts.js@3.1.2/dist/mpegts.esm.js")
      .then(function (mod) {
        mpMod = mod;
        mpLoading = false;
        var q = mpQueue; mpQueue = [];
        q.forEach(function (f) { try { f(mod); } catch (e) {} });
      })
      .catch(function () {
        mpLoading = false;
        var q = mpQueue; mpQueue = [];
        q.forEach(function (f) { try { f(null); } catch (e) {} });
        var n = document.getElementById("pmNote");
        if (n) { n.textContent = "MSE 播放器加载失败，请检查网络后重试"; n.className = "pm-note err"; }
      });
  }

  function mpDestroy() {
    if (mp) {
      try { if (mp.pause) mp.pause(); } catch (e) {}
      try { if (mp.unload) mp.unload(); } catch (e) {}
      try { if (mp.destroy) mp.destroy(); } catch (e) {}
      mp = null;
    }
    var v = document.getElementById("pmVideo");
    if (v) {
      v.pause();
      v.removeAttribute("src");
      v.load();
      v.style.display = "none";
      v.onerror = null;
      v.oncanplay = null;
      v.onplaying = null;
    }
  }

  function showNote(text, isErr) {
    var n = document.getElementById("pmNote");
    if (!n) return;
    n.textContent = text;
    n.className = "pm-note" + (isErr ? " err" : "");
    n.style.display = "block";
  }

  // Map a channel source URL to a browser-playable (engine-proxied) HTTP URL.
  function buildPlayUrl(c, idx) {
    var srcs = (c && c.sources) || [];
    var src = srcs[idx] && srcs[idx].url || "";
    if (!src) return "";
    var base = window.location.protocol + "//" + window.location.host;
    if (/^rtp:\/\//i.test(src)) {
      // Multicast goes through the public front server's shared streaming
      // path, so console test plays register in the ChannelRegistry and are
      // visible on /status + covered by the no-data watchdog.
      var addr = src.replace(/^rtp:\/\//i, "").replace(/^[^@]*@/, "");
      // Use /rtp/ for multicast streaming
      return base + "/rtp/" + addr;
    }
    if (/^rtsp:\/\//i.test(src)) {
      // The engine's RTSP bridge expects "/rtsp/<host>:<port>/<path>" and
      // answers 400 "Invalid RTSP address format, use host:port[/path]" when
      // the port is missing. Operator RTSP sources usually omit ":554", so
      // default it here — same shape the exported playlist uses.
      var rest = src.replace(/^rtsp:\/\//i, "").replace(/^[^@\/]*@/, "");
      var slash = rest.search(/[\/?#]/);
      var auth = slash >= 0 ? rest.slice(0, slash) : rest;
      var tail = slash >= 0 ? rest.slice(slash) : "";
      var host = auth;
      var port = "554";
      var colon = auth.lastIndexOf(":");
      if (colon > 0) {
        host = auth.slice(0, colon);
        port = auth.slice(colon + 1) || "554";
      }
      return base + "/rtsp/" + host + ":" + port + tail;
    }
    if (/^https:\/\//i.test(src)) {
      // No engine TLS proxy exists; play HTTPS media feeds directly.
      return src;
    }
    if (/^http:\/\//i.test(src)) {
      // A source that points back at THIS engine's own /rtp/<ip:port> or
      // /live/<ip:port> stream (very common: rtp2httpd-style playlists list
      // "http://host:port/rtp/…" addresses) is multicast, not a plain HTTP
      // feed. Route it through the front stream path again under the /live/
      // alias so it stays registered in the ChannelRegistry (/status) and
      // avoids browser rules that block fetch URLs containing "/rtp/".
      try {
        var u = new URL(src);
        if (u.origin === window.location.origin) {
          var m = (u.pathname || "").match(/^\/(?:rtp|live)\/(.+)$/);
          if (m) return base + "/rtp/" + m[1];
          // Other same-origin HTTP media is browser-playable as-is (avoids
          // the redundant double-hop /http/HOST:PORT/… wrapper seen before).
          return src;
        }
      } catch (e) { return src; }
      // Cross-origin http: route through the engine /http/ proxy so the MSE
      // fetch fallback still works without upstream CORS headers.
      var rest = src.replace(/^http:\/\//i, "");          // host[:port]/path
      var slash = rest.indexOf("/");
      var hp = slash >= 0 ? rest.slice(0, slash) : rest;  // host[:port]
      var p = slash >= 0 ? rest.slice(slash + 1) : "";
      if (hp.indexOf(":") < 0) hp += ":80";
      return base + "/http/" + hp + (p ? "/" + p : "");
    }
    return src;
  }

  // MSE playback via @rtp2httpd/mpegts.js (CGG888 fork API).
  function msePlay(url) {
    var v = document.getElementById("pmVideo");
    var myGen = ++playGen;
    showNote("正在加载 MSE 播放器…", false);
    ensureMpegts(function (mod) {
      if (myGen !== playGen) return;          // stale (user switched/closed)
      if (!mod) {                              // library load failed (offline/CDN)
        finishOutcome(false, null);
        return;
      }
      mpDestroy();
      try {
        if (mod.isSupported && !mod.isSupported()) {
          showNote("当前浏览器不支持 MSE 播放", true);
          finishOutcome(false, "当前浏览器不支持 MSE 播放");
          return;
        }
        mp = mod.createPlayer(v, { liveSync: false });
        mp.on("error", function (e) {
          if (myGen !== playGen) return;
          // e is an mpegts error-detail object ({code, msg|message, ...}),
          // not always an Error — extract the real fields instead of
          // String(e) => "[object Object]".
          var det = e || {};
          var code = det.code != null ? det.code : "";
          var msg = det.msg || det.message || "";
          // Diagnostics: print the exact URL the MSE worker fetched, then
          // compare with a main-thread HEAD probe. A worker 404 while the
          // main-thread probe returns 200 points at the worker/absolute-form
          // request path; a 404 on both points outside the engine.
          console.error("[MSE] playback error detail:", e);
          console.error("[MSE] fetch url:", url);
          if (!urlProbeSent[myGen]) {
            urlProbeSent[myGen] = 1;
            try {
              fetch(url, { method: "HEAD", cache: "no-store" })
                .then(function (r) {
                  console.error("[MSE] main-thread HEAD status:", r.status, r.statusText);
                })
                .catch(function (err) {
                  console.error("[MSE] main-thread HEAD failed:", String(err));
                });
            } catch (err) {
              console.error("[MSE] main-thread HEAD threw:", String(err));
            }
          }
          var suffix = (code !== "" ? " (code=" + code + ")" : "") + (msg ? " " + msg : "");
          showNote("MSE 播放错误" + suffix, true);
          finishOutcome(false, "MSE 播放错误" + suffix);
        });
        mp.loadSegments([{ url: url }]);
        v.style.display = "block";
        var n = document.getElementById("pmNote");
        if (n) n.style.display = "none";
        v.oncanplay = function () {
          if (myGen !== playGen) return;
          finishOutcome(true);
        };
        v.onplaying = function () {
          if (myGen !== playGen) return;
          finishOutcome(true);
        };
        v.play().catch(function () {});
      } catch (err) {
        if (myGen === playGen) {
          var em = (err && err.message) || String(err);
          showNote("MSE 播放初始化失败: " + em, true);
          finishOutcome(false, "MSE 初始化失败: " + em);
        }
      }
    });
  }

  // Native HTMLVideoElement playback (browser plays MPEG-TS over HTTP directly).
  function nativePlay(url) {
    var v = document.getElementById("pmVideo");
    var myGen = ++playGen;
    mpDestroy();
    v.style.display = "block";
    showNote("正在播放（原生解码）…", false);
    v.onerror = function () {
      // Native failed (unsupported codec/format) — fall back to MSE.
      if (myGen !== playGen) return;
      outFailMsg = (v.error && (v.error.message || ("code " + v.error.code))) || "原生播放失败";
      v.onerror = null;
      v.oncanplay = null;
      v.onplaying = null;
      msePlay(url);
    };
    v.oncanplay = function () {
      if (myGen !== playGen) return;
      v.onerror = null;
      v.oncanplay = null;
      var n = document.getElementById("pmNote");
      if (n) n.style.display = "none";
      finishOutcome(true);
    };
    v.onplaying = function () {
      if (myGen !== playGen) return;
      v.onerror = null;
      v.oncanplay = null;
      var n = document.getElementById("pmNote");
      if (n) n.style.display = "none";
      finishOutcome(true);
    };
    try {
      v.src = url;
      var p = v.play();
      if (p && p.catch) p.catch(function () {});
    } catch (e) {
      outFailMsg = String(e);
      msePlay(url);
    }
  }

  // Dual-track entry: native first, MSE (@rtp2httpd/mpegts.js) on failure.
  function startPlay(url) {
    if (!url) { showNote("该源无可用播放地址", true); return; }
    lastPlayUrl = url;
    nativePlay(url);
  }

  function openPlayerModal(c) {
    var modal = document.getElementById("playerModal");
    var nameEl = document.getElementById("pmName");
    var sel = document.getElementById("pmSrcSel");
    var urlBar = document.getElementById("pmUrlBar");
    var curUrlEl = document.getElementById("pmCurUrl");
    if (!modal || !nameEl) return;
    curChan = c;
    playGen++; // cancel any in-flight play from a previous open
    mpDestroy();
    var n = document.getElementById("pmNote");
    if (n) { n.className = "pm-note"; n.style.display = "block"; n.textContent = "正在准备播放…"; }
    var v = document.getElementById("pmVideo");
    if (v) { v.style.display = "none"; v.removeAttribute("src"); }
    nameEl.textContent = (c.name || "频道") + " #" + c.id;
    var srcs = (c.sources || []).map(function (s, i) {
      return { url: s.url || "", label: "源 " + (i + 1) + (i === c.active_source ? " ★当前" : "") };
    });
    var activeIdx = c.active_source != null ? c.active_source : 0;
    if (activeIdx < 0 || activeIdx >= srcs.length) activeIdx = 0;
    if (sel) {
      sel.innerHTML = "";
      srcs.forEach(function (s, i) {
        var opt = document.createElement("option");
        opt.value = String(i);
        opt.textContent = s.label;
        sel.appendChild(opt);
      });
      sel.selectedIndex = activeIdx;
    }
    var playUrl = buildPlayUrl(c, activeIdx);
    if (curUrlEl) curUrlEl.textContent = playUrl;
    if (urlBar) urlBar.textContent = "GET " + playUrl;
    modal.style.display = "flex";
    if (srcs.length === 0) {
      showNote("该频道暂无播放源", true);
      return;
    }
    autoRetries = 3; // fresh budget for each manual play / source switch
    stopAutoRetry();
    beginOutcome(activeIdx);
    startPlay(playUrl); // native attempt does NOT wait for the MSE library
  }

  function switchToSrc(idx) {
    if (!curChan) return;
    var playUrl = buildPlayUrl(curChan, idx);
    var curUrlEl = document.getElementById("pmCurUrl");
    var urlBar = document.getElementById("pmUrlBar");
    if (curUrlEl) curUrlEl.textContent = playUrl;
    if (urlBar) urlBar.textContent = "GET " + playUrl;
    autoRetries = 3;
    stopAutoRetry();
    beginOutcome(idx);
    startPlay(playUrl);
  }

  function closePlayerModal() {
    playGen++;
    outPending = false; // never write a late outcome for an aborted play
    if (outcomeTimer) { clearInterval(outcomeTimer); outcomeTimer = null; }
    stopAutoRetry();
    var modal = document.getElementById("playerModal");
    if (modal) modal.style.display = "none";
    mpDestroy();
    curChan = null;
  }

  document.getElementById("pmClose").addEventListener("click", closePlayerModal);
  document.getElementById("pmSrcSel").addEventListener("change", function () {
    var i = parseInt(this.value, 10);
    if (!isNaN(i)) switchToSrc(i);
  });
  document.getElementById("playerModal").addEventListener("click", function (ev) {
    if (ev.target === this) closePlayerModal();
  });

