/* Shared light/dark + accent controller for the public static site.
   Keys and accent names mirror the console theme so one browser keeps the
   same preference across /console, /status and the GitHub Pages site. */

const MODE_KEY = "omniiptv_ui_mode";
const ACCENT_KEY = "omniiptv_ui_accent";
const MODES = ["light", "dark"];
const ACCENTS = ["indigo", "teal", "magenta", "amber"];
const ACCENT_NAMES = { indigo: "靛蓝", teal: "青蓝", magenta: "品红", amber: "琥珀" };
const MODE_COLORS = { light: "#e0e5ec", dark: "#2e333b" };

const root = document.documentElement;

function readPreference(key) {
  try {
    return window.localStorage.getItem(key);
  } catch {
    return null;
  }
}

function writePreference(key, value) {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Private mode or blocked storage: the theme still applies for this page.
  }
}

function preferredMode() {
  const stored = readPreference(MODE_KEY);
  if (MODES.includes(stored)) return stored;
  if (typeof window.matchMedia === "function" && window.matchMedia("(prefers-color-scheme: dark)").matches) {
    return "dark";
  }
  return "light";
}

function preferredAccent() {
  const stored = readPreference(ACCENT_KEY);
  return ACCENTS.includes(stored) ? stored : "indigo";
}

function syncControls() {
  const mode = root.dataset.mode || "light";
  const accent = root.dataset.accent || "indigo";
  document.querySelectorAll("[data-theme-toggle]").forEach((button) => {
    const label = button.querySelector("[data-theme-label]");
    const next = mode === "dark" ? "浅色" : "深色";
    if (label) label.textContent = next;
    button.setAttribute("aria-label", mode === "dark" ? "切换到浅色主题" : "切换到深色主题");
    button.setAttribute("title", mode === "dark" ? "切换到浅色主题" : "切换到深色主题");
  });
  document.querySelectorAll("[data-accent-toggle]").forEach((button) => {
    const label = button.querySelector("[data-accent-label]");
    const name = ACCENT_NAMES[accent] || ACCENT_NAMES.indigo;
    if (label) label.textContent = name;
    button.setAttribute("aria-label", `切换配色，当前${name}`);
    button.setAttribute("title", "切换配色：靛蓝 / 青蓝 / 品红 / 琥珀");
  });
}

function applyTheme(mode, accent) {
  const nextMode = MODES.includes(mode) ? mode : "light";
  const nextAccent = ACCENTS.includes(accent) ? accent : "indigo";
  root.dataset.mode = nextMode;
  root.dataset.accent = nextAccent;
  const meta = document.querySelector('meta[name="theme-color"]');
  if (meta) meta.setAttribute("content", MODE_COLORS[nextMode]);
  syncControls();
  return { mode: nextMode, accent: nextAccent };
}

applyTheme(root.dataset.mode || preferredMode(), root.dataset.accent || preferredAccent());

document.addEventListener("click", (event) => {
  if (!(event.target instanceof Element)) return;
  const themeButton = event.target.closest("[data-theme-toggle]");
  if (themeButton) {
    const next = root.dataset.mode === "dark" ? "light" : "dark";
    applyTheme(next, root.dataset.accent || "indigo");
    writePreference(MODE_KEY, next);
    return;
  }
  const accentButton = event.target.closest("[data-accent-toggle]");
  if (accentButton) {
    const current = ACCENTS.indexOf(root.dataset.accent);
    const next = ACCENTS[(current + 1) % ACCENTS.length];
    applyTheme(root.dataset.mode || "light", next);
    writePreference(ACCENT_KEY, next);
  }
});

// Keep other open tabs on the same choice.
window.addEventListener("storage", (event) => {
  if (event.key === MODE_KEY) applyTheme(event.newValue || preferredMode(), root.dataset.accent || preferredAccent());
  if (event.key === ACCENT_KEY) applyTheme(root.dataset.mode || preferredMode(), event.newValue || preferredAccent());
});

export { ACCENTS, ACCENT_NAMES, MODE_KEY, ACCENT_KEY };
