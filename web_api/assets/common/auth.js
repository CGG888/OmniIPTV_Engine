/* OmniIPTV Engine - admin-token session plumbing, shared by /console and /status.
 *
 * Why this file exists: the engine already gates writes and sensitive reads
 * behind `[server] admin_token_mode` (off | write | all, see
 * web_api/src/admin_token.rs), but the two pages never carried a token, so
 * turning the gate on made them unusable. Browsers cannot set the User-Agent
 * carrier, so the token is kept in the `omniiptv_admin_token` cookie: plain
 * same-origin fetch and the /ws handshake then send it automatically and no
 * call site has to change.
 *
 * What it adds:
 *   - cookie read/write/clear for the token (SameSite=Strict, path=/, 30 days).
 *     Strict is deliberate, not a default: `/api/import/m3u/url` is a
 *     state-changing GET, so even a top-level cross-site navigation must not
 *     carry the token. A cancelled/absent cookie is recovered by the 401 hook
 *     below, which is why the stricter setting costs no usability here;
 *   - `?admin_token=...` bootstrap: store it, then strip it from the address
 *     bar so it does not linger in history. A convenience entry point only: the
 *     page shells are public in every mode, so the dialog below is always the
 *     ordinary way in;
 *   - the header button (#authBtn, hidden until a token exists or a 401 was
 *     seen) plus a themed login dialog that reuses the modal classes from
 *     theme.css and uiConfirm() from theme.js;
 *   - a `window.fetch` wrapper that turns a 401 into an explanation instead of
 *     the generic "connection failed" the pages used to show.
 *
 * Loaded as a blocking <script> in <head> right after theme.js so the wrapper
 * is installed before the first page request.
 */
(function () {
  "use strict";

  var COOKIE = "omniiptv_admin_token";
  var PARAM = "admin_token";
  var MAX_AGE = 60 * 60 * 24 * 30; // 30 days
  var token = "";
  var needsToken = false; // set when the engine answered 401
  var rejected = false; // set when a submitted token was refused
  var prompted = false; // auto-open the dialog at most once per page load

  function readCookie() {
    var parts = String(document.cookie || "").split(";");
    for (var i = 0; i < parts.length; i++) {
      var eq = parts[i].indexOf("=");
      if (eq < 0) continue;
      if (parts[i].slice(0, eq).trim() !== COOKIE) continue;
      var raw = parts[i].slice(eq + 1).trim();
      try { return decodeURIComponent(raw); } catch (e) { return raw; }
    }
    return "";
  }

  function writeCookie(v) {
    document.cookie = COOKIE + "=" + encodeURIComponent(v) +
      "; path=/; SameSite=Strict; max-age=" + MAX_AGE;
  }

  function clearCookie() {
    document.cookie = COOKIE + "=; path=/; SameSite=Strict; max-age=0";
  }

  // ---------- header button ----------
  function setButton() {
    var b = document.getElementById("authBtn");
    if (!b) return;
    b.hidden = !(token || needsToken);
    if (token) {
      b.textContent = "已登录";
      b.title = "已保存管理员令牌；点击可退出登录（清除本机 Cookie）";
    } else if (needsToken) {
      b.textContent = "需要令牌";
      b.title = "引擎已开启管理鉴权，写操作需要 admin_token；点击输入";
    } else {
      b.textContent = "管理员登录";
      b.title = "输入 admin_token（config.toml 的 [server] 小节）";
    }
  }

  // ---------- token dialog (reuses the shared modal classes) ----------
  function askToken(hint) {
    return new Promise(function (resolve) {
      var scrim = document.createElement("div");
      scrim.className = "dlg-scrim";

      var box = document.createElement("div");
      box.className = "dlg-box";
      box.setAttribute("role", "dialog");
      box.setAttribute("aria-modal", "true");

      var title = document.createElement("div");
      title.className = "dlg-title";
      title.textContent = "管理员登录";

      var msg = document.createElement("div");
      msg.className = "dlg-msg";
      msg.textContent = (hint ? hint + "\n" : "") +
        "引擎已开启管理鉴权（admin_token_mode）。请输入 config.toml 里 " +
        "[server] 的 admin_token。" +
        "\n令牌只保存在本机 Cookie，不会转发给上游运营商。";

      var inp = document.createElement("input");
      inp.className = "dlg-input";
      inp.type = "password";
      inp.autocomplete = "off";
      inp.placeholder = "admin_token";

      var actions = document.createElement("div");
      actions.className = "dlg-actions";

      var cancel = document.createElement("button");
      cancel.type = "button";
      cancel.className = "dlg-cancel";
      cancel.textContent = "取消";

      var ok = document.createElement("button");
      ok.type = "button";
      ok.className = "dlg-ok primary";
      ok.textContent = "登录";

      var done = false;
      function close(v) {
        if (done) return;
        done = true;
        document.removeEventListener("keydown", onKey, true);
        if (scrim.parentNode) scrim.parentNode.removeChild(scrim);
        resolve(v);
      }
      function onKey(ev) {
        if (ev.key === "Escape") { ev.preventDefault(); close(null); }
      }

      function submit() {
        var v = String(inp.value || "").trim();
        close(v ? v : null);
      }

      cancel.addEventListener("click", function () { close(null); });
      ok.addEventListener("click", submit);
      inp.addEventListener("keydown", function (ev) {
        if (ev.key === "Enter") { ev.preventDefault(); submit(); }
      });
      scrim.addEventListener("mousedown", function (ev) {
        if (ev.target === scrim) close(null);
      });
      document.addEventListener("keydown", onKey, true);

      actions.appendChild(cancel);
      actions.appendChild(ok);
      box.appendChild(title);
      box.appendChild(msg);
      box.appendChild(inp);
      box.appendChild(actions);
      scrim.appendChild(box);
      document.body.appendChild(scrim);
      inp.focus();
    });
  }

  function reload() {
    // Keeps the hash route (#channels / #settings ...) and re-issues every
    // request with (or without) the cookie.
    location.reload();
  }

  function openLogin(hint) {
    askToken(hint).then(function (v) {
      if (v === null) return;
      writeCookie(v);
      // Probe a sensitive read before committing to the token: a wrong token
      // keeps the dialog open with an explanation instead of a reload loop.
      fetch("/api/diag", { cache: "no-store" }).then(function (res) {
        if (res.status === 401) {
          clearCookie();
          token = "";
          needsToken = true;
          setButton();
          openLogin("上次提交的令牌被拒绝，请重新输入。");
          return;
        }
        token = v;
        needsToken = false;
        reload();
      }).catch(function () {
        // Engine unreachable (not an auth problem): keep the token and reload.
        token = v;
        reload();
      });
    });
  }

  function openLogout() {
    var confirm = window.uiConfirm;
    if (typeof confirm !== "function") {
      clearCookie();
      reload();
      return;
    }
    confirm(
      "当前已保存管理员令牌。退出登录会清除本机 Cookie，" +
      "之后的写操作与配置读取都需要重新输入令牌。",
      { title: "退出登录", okText: "退出登录", danger: false }
    ).then(function (yes) {
      if (!yes) return;
      clearCookie();
      token = "";
      needsToken = false;
      reload();
    });
  }

  function onUnauthorized() {
    needsToken = true;
    setButton();
    if (!prompted) {
      prompted = true;
      openLogin();
    }
  }

  // ---------- bootstrap ----------
  token = readCookie();

  try {
    var qs = new URLSearchParams(location.search);
    var fromUrl = qs.get(PARAM);
    if (fromUrl) {
      writeCookie(fromUrl);
      token = fromUrl;
      needsToken = false;
      qs.delete(PARAM);
      var rest = qs.toString();
      history.replaceState(
        null, "",
        location.pathname + (rest ? "?" + rest : "") + location.hash
      );
    }
  } catch (e) { /* no URLSearchParams / history: keep the token path only */ }

  // Wrap fetch so a gated request explains itself. The response is passed
  // through untouched: existing call sites keep their own error handling.
  if (typeof window.fetch === "function") {
    var inner = window.fetch.bind(window);
    window.fetch = function (input, init) {
      return inner(input, init).then(function (res) {
        if (res && res.status === 401) onUnauthorized();
        return res;
      });
    };
  }

  // Called by the settings form after it saves a token, so this browser is
  // already logged in the moment the gate goes live on the next restart.
  function setToken(v) {
    token = String(v == null ? "" : v);
    if (token) {
      writeCookie(token);
      needsToken = false;
      rejected = false;
    }
    setButton();
  }

  function init() {
    var b = document.getElementById("authBtn");
    if (b) {
      b.addEventListener("click", function () {
        if (token) openLogout(); else openLogin();
      });
    }
    setButton();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }

  window.uiAuth = {
    prompt: openLogin,
    logout: openLogout,
    setToken: setToken,
    hasToken: function () { return token !== ""; },
    invalidate: function () { rejected = true; needsToken = true; setButton(); }
  };
})();
