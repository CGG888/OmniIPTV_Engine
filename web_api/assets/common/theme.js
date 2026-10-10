/* Shared appearance switch for /console and /status.
 *
 * theme.css owns every colour. This file only flips two attributes on <html>
 * (data-mode = light|dark, data-accent = indigo|teal|magenta|amber) and
 * remembers the choice, so adding a skin means editing theme.css and nothing
 * else. It is loaded as a blocking <script> from <head>: the attributes are
 * therefore already in place when the first paint happens and a dark-mode user
 * never sees a light flash.
 *
 * Both pages share the same two keys on purpose - the skin follows the user,
 * not the page they happen to be on.
 */
(function () {
  "use strict";

  var MODE_KEY = "omniiptv_ui_mode";
  var ACCENT_KEY = "omniiptv_ui_accent";
  var MODES = ["light", "dark"];
  var ACCENTS = ["indigo", "teal", "magenta", "amber"];
  var ACCENT_NAME = { indigo: "靛蓝", teal: "青蓝", magenta: "品红", amber: "琥珀" };

  function pick(key, allowed, fallback) {
    var v = null;
    try {
      v = localStorage.getItem(key);
    } catch (e) {
      v = null; // storage disabled (private mode): fall back to the default
    }
    return allowed.indexOf(v) >= 0 ? v : fallback;
  }

  function remember(key, value) {
    try {
      localStorage.setItem(key, value);
    } catch (e) {
      // Storage unavailable; the choice simply will not survive a reload.
    }
  }

  function currentMode() { return pick(MODE_KEY, MODES, "light"); }
  function currentAccent() { return pick(ACCENT_KEY, ACCENTS, "indigo"); }

  function apply(mode, accent) {
    var el = document.documentElement;
    el.setAttribute("data-mode", mode);
    el.setAttribute("data-accent", accent);
    // Canvas cannot read CSS variables, so let listeners (status charts) know
    // they should pick the new colours up.
    try {
      document.dispatchEvent(new CustomEvent("uithemechange", {
        detail: { mode: mode, accent: accent }
      }));
    } catch (e) {
      // CustomEvent is unavailable in very old engines; the skin still applies.
    }
  }

  /* Themed replacement for window.confirm(): a dialog that matches the current
     skin and is centred in the viewport. Returns a Promise<boolean>, so a call
     site reads `if (!(await window.uiConfirm(msg))) return;` (the enclosing
     function therefore has to be async).
     Escape cancels, clicking the scrim cancels, and focus starts on Cancel so
     a stray Enter cancels rather than confirming a destructive action. */
  function uiConfirm(message, opts) {
    opts = opts || {};
    return new Promise(function (resolve) {
      var scrim = document.createElement("div");
      scrim.className = "dlg-scrim";
      var box = document.createElement("div");
      box.className = "dlg-box";
      box.setAttribute("role", "dialog");
      box.setAttribute("aria-modal", "true");

      var title = document.createElement("div");
      title.className = "dlg-title";
      title.textContent = opts.title || "确认操作";
      var msg = document.createElement("div");
      msg.className = "dlg-msg";
      msg.textContent = String(message == null ? "" : message);

      var actions = document.createElement("div");
      actions.className = "dlg-actions";
      var cancel = document.createElement("button");
      cancel.type = "button";
      cancel.className = "dlg-cancel";
      cancel.textContent = opts.cancelText || "取消";
      var ok = document.createElement("button");
      ok.type = "button";
      // Destructive by default; pass { danger: false } for a neutral action.
      ok.className = "dlg-ok " + (opts.danger === false ? "primary" : "danger");
      ok.textContent = opts.okText || "确定";

      var settled = false;
      function close(v) {
        if (settled) return;
        settled = true;
        document.removeEventListener("keydown", onKey, true);
        if (scrim.parentNode) scrim.parentNode.removeChild(scrim);
        resolve(v);
      }
      function onKey(e) {
        if (e.key === "Escape") {
          e.preventDefault();
          close(false);
        } else if (e.key === "Tab") {
          // Two controls: keep the focus inside the dialog.
          e.preventDefault();
          (document.activeElement === ok ? cancel : ok).focus();
        }
      }

      cancel.addEventListener("click", function () { close(false); });
      ok.addEventListener("click", function () { close(true); });
      scrim.addEventListener("mousedown", function (e) {
        if (e.target === scrim) close(false);
      });

      actions.appendChild(cancel);
      actions.appendChild(ok);
      box.appendChild(title);
      box.appendChild(msg);
      box.appendChild(actions);
      scrim.appendChild(box);
      document.body.appendChild(scrim);
      document.addEventListener("keydown", onKey, true);
      cancel.focus();
    });
  }

  /* Themed single-line prompt: the input sibling of uiConfirm(). Returns a
     Promise<string|null> — null when cancelled (Escape, scrim click, 取消),
     otherwise the trimmed text (an empty string is a real answer, so a caller
     can tell "cleared" apart from "cancelled"). Used by the console's source
     editor to set an operator catch-up template. */
  function uiPrompt(message, opts) {
    opts = opts || {};
    return new Promise(function (resolve) {
      var scrim = document.createElement("div");
      scrim.className = "dlg-scrim";
      var box = document.createElement("div");
      box.className = "dlg-box";
      box.setAttribute("role", "dialog");
      box.setAttribute("aria-modal", "true");

      var title = document.createElement("div");
      title.className = "dlg-title";
      title.textContent = opts.title || "输入";
      var msg = document.createElement("div");
      msg.className = "dlg-msg";
      msg.textContent = String(message == null ? "" : message);

      var input = document.createElement("input");
      input.className = "dlg-input";
      input.type = "text";
      input.spellcheck = false;
      input.autocomplete = "off";
      input.value = opts.value == null ? "" : String(opts.value);
      if (opts.placeholder) input.placeholder = opts.placeholder;

      var actions = document.createElement("div");
      actions.className = "dlg-actions";
      var cancel = document.createElement("button");
      cancel.type = "button";
      cancel.className = "dlg-cancel";
      cancel.textContent = opts.cancelText || "取消";
      var ok = document.createElement("button");
      ok.type = "button";
      ok.className = "dlg-ok primary";
      ok.textContent = opts.okText || "保存";

      var settled = false;
      function close(v) {
        if (settled) return;
        settled = true;
        document.removeEventListener("keydown", onKey, true);
        if (scrim.parentNode) scrim.parentNode.removeChild(scrim);
        resolve(v);
      }
      function submit() {
        close(String(input.value == null ? "" : input.value).trim());
      }
      function onKey(e) {
        if (e.key === "Escape") {
          e.preventDefault();
          close(null);
        }
      }

      cancel.addEventListener("click", function () { close(null); });
      ok.addEventListener("click", submit);
      input.addEventListener("keydown", function (e) {
        if (e.key === "Enter") { e.preventDefault(); submit(); }
      });
      scrim.addEventListener("mousedown", function (e) {
        if (e.target === scrim) close(null);
      });

      actions.appendChild(cancel);
      actions.appendChild(ok);
      box.appendChild(title);
      box.appendChild(msg);
      box.appendChild(input);
      box.appendChild(actions);
      scrim.appendChild(box);
      document.body.appendChild(scrim);
      document.addEventListener("keydown", onKey, true);
      input.focus();
      input.select();
    });
  }

  // This runs while <head> is parsed - before anything is painted.
  apply(currentMode(), currentAccent());

  // Page scripts live in their own files/IIFEs; hand the helpers over explicitly.
  window.uiConfirm = uiConfirm;
  window.uiPrompt = uiPrompt;

  document.addEventListener("DOMContentLoaded", function () {
    var modeBtn = document.getElementById("themeMode");
    var accentBtn = document.getElementById("themeAccent");

    function relabel() {
      var mode = currentMode();
      var accent = currentAccent();
      var accentName = ACCENT_NAME[accent] || accent;
      if (modeBtn) {
        // The label always names what the next click switches TO.
        modeBtn.textContent = mode === "dark" ? "浅色" : "深色";
        modeBtn.title = mode === "dark" ? "切换到浅色外观" : "切换到深色外观";
      }
      if (accentBtn) {
        accentBtn.textContent = "配色：" + accentName;
        accentBtn.title = "切换配色（当前：" + accentName + "）";
      }
    }

    if (modeBtn) {
      modeBtn.addEventListener("click", function () {
        var next = currentMode() === "dark" ? "light" : "dark";
        remember(MODE_KEY, next);
        apply(next, currentAccent());
        relabel();
      });
    }
    if (accentBtn) {
      accentBtn.addEventListener("click", function () {
        var next = ACCENTS[(ACCENTS.indexOf(currentAccent()) + 1) % ACCENTS.length];
        remember(ACCENT_KEY, next);
        apply(currentMode(), next);
        relabel();
      });
    }

    relabel();
  });
})();
