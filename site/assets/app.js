import { FALLBACK_VERSION, displayVersion } from "./core.js";
import "./theme.js";

/* --------------------------------------------------------------------------
   Shared interactions: navigation, copy buttons, release badge, signal demo.
   -------------------------------------------------------------------------- */

function initNavigation() {
  const toggle = document.querySelector("[data-nav-toggle]");
  const header = document.querySelector("[data-header]");
  if (!toggle || !header) return;
  const setOpen = (open) => {
    header.classList.toggle("nav-open", open);
    toggle.setAttribute("aria-expanded", String(open));
    toggle.setAttribute("aria-label", open ? "关闭导航菜单" : "打开导航菜单");
  };
  toggle.addEventListener("click", () => setOpen(!header.classList.contains("nav-open")));
  header.querySelectorAll(".site-nav a").forEach((link) => link.addEventListener("click", () => setOpen(false)));
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && header.classList.contains("nav-open")) {
      setOpen(false);
      toggle.focus();
    }
  });
}

/** Copy text with a fallback for browsers without the async clipboard API. */
export async function copyText(text) {
  if (navigator.clipboard && window.isSecureContext) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Permission or focus failure: fall through to the legacy path.
    }
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  let copied = false;
  try {
    copied = document.execCommand("copy");
  } catch {
    copied = false;
  }
  area.remove();
  return copied;
}

function initCopyButtons() {
  document.addEventListener("click", async (event) => {
    const button = event.target.closest("[data-copy-target]");
    if (!button) return;
    const target = document.getElementById(button.dataset.copyTarget);
    if (!target) return;
    const copied = await copyText(target.innerText.trim());
    const label = button.querySelector("[data-copy-label]");
    const original = button.dataset.originalLabel || label?.textContent || "";
    button.dataset.originalLabel = original;
    button.classList.toggle("copy-ok", copied);
    button.classList.toggle("copy-failed", !copied);
    if (label) label.textContent = copied ? "已复制" : "请手动复制";
    button.setAttribute("aria-label", copied ? "已复制到剪贴板" : "复制失败，请手动选择文本");
    window.clearTimeout(button._copyTimer);
    button._copyTimer = window.setTimeout(() => {
      button.classList.remove("copy-ok", "copy-failed");
      if (label) label.textContent = original;
      button.removeAttribute("aria-label");
    }, 1900);
  });
}

function initReleaseBadge() {
  document.querySelectorAll("[data-year]").forEach((node) => {
    node.textContent = String(new Date().getFullYear());
  });
  const tagNodes = document.querySelectorAll("[data-latest-version]");
  if (!tagNodes.length || typeof fetch !== "function") return;
  const controller = new AbortController();
  const timeout = window.setTimeout(() => controller.abort(), 5500);
  fetch("https://api.github.com/repos/CGG888/OmniIPTV_Engine/releases/latest", {
    headers: { Accept: "application/vnd.github+json" },
    signal: controller.signal,
    referrerPolicy: "no-referrer",
  })
    .then((response) => {
      if (!response.ok) throw new Error(`GitHub API ${response.status}`);
      return response.json();
    })
    .then((release) => {
      const version = displayVersion(release.tag_name);
      if (!version) return;
      tagNodes.forEach((node) => {
        node.textContent = version;
      });
      document.dispatchEvent(new CustomEvent("omniiptv:release", { detail: { version } }));
    })
    .catch(() => {
      // The checked-in fallback remains visible when offline or rate-limited.
    })
    .finally(() => window.clearTimeout(timeout));
}

/** The walkthrough is an explanatory state machine, not measured telemetry. */
const DEMO_PHASES = [
  {
    id: "request",
    clock: "00.0",
    label: "发起请求",
    eyebrow: "REQUEST",
    title: "先向 FCC 要来一条单播快流",
    text: "请求从可解码的媒体开始。此时输出端还在等第一帧，组播尚未成为主角。",
    preview: "等待可解码帧",
    fcc: 72,
    mcast: 0,
    output: 0,
    fccState: "连接中",
    mcastState: "待预热",
    outputState: "等待",
  },
  {
    id: "spark",
    clock: "00.3",
    label: "单播出画",
    eyebrow: "FIRST FRAME",
    title: "先让屏幕亮起来",
    text: "从关键帧开始输出单播媒体，播放器不必等组播稳定才看到第一幅画面。",
    preview: "单播出画",
    fcc: 100,
    mcast: 16,
    output: 100,
    fccState: "稳定供流",
    mcastState: "已订阅 · 预热",
    outputState: "播放中",
  },
  {
    id: "warm",
    clock: "01.2",
    label: "并行预热",
    eyebrow: "DUAL PATH",
    title: "组播在后台悄悄就位",
    text: "组播已加入并建立接收缓冲，单播继续供玩家观看。两条路径并行，但还不急着交接。",
    preview: "单播供流 · 组播预热",
    fcc: 97,
    mcast: 54,
    output: 100,
    fccState: "稳定供流",
    mcastState: "缓冲建立中",
    outputState: "播放中",
  },
  {
    id: "soak",
    clock: "08.0",
    label: "健康观察",
    eyebrow: "HEALTH WINDOW",
    title: "给“稳定”留一段观察时间",
    text: "持续检查单播的连续性、媒体时钟与链路状态。观察窗未通过，就不把播放交给组播；有丢包也不会直接交付坏数据。",
    preview: "单播供流 · 观察中",
    fcc: 96,
    mcast: 88,
    output: 100,
    fccState: "稳定供流 · 健康",
    mcastState: "缓冲就绪",
    outputState: "播放中",
  },
  {
    id: "align",
    clock: "08.6",
    label: "对齐切点",
    eyebrow: "ALIGN & REPAIR",
    title: "在缺口两侧寻找可用的边界",
    text: "若缓冲里有缺口，保留完整的可用前缀和关键帧后缀，压缩跨缺口的媒体时钟。PES、PCR 时间戳与连续性计数器同步修正，只把可解码的边界交给输出。",
    preview: "校准媒体时钟",
    fcc: 90,
    mcast: 100,
    output: 100,
    fccState: "收尾供流",
    mcastState: "切点已对齐",
    outputState: "平滑衔接",
  },
  {
    id: "handoff",
    clock: "08.9",
    label: "交接",
    eyebrow: "HANDOVER",
    title: "把连续的画面交给组播",
    text: "单播终点与组播接续点的媒体时钟对齐，终止后续单播请求；输出端不出现空白、不等待下一次换台。",
    preview: "正在切换信号源",
    fcc: 8,
    mcast: 100,
    output: 100,
    fccState: "请求终止",
    mcastState: "接管输出",
    outputState: "无缝交接",
  },
  {
    id: "done",
    clock: "09.0",
    label: "组播直出",
    eyebrow: "MULTICAST LIVE",
    title: "之后，每一帧都走组播",
    text: "FCC 单播只负责起播与过渡。交接完成后，组播直接供流；异常场景仍由运行监测与容错策略处理。",
    preview: "组播直出",
    fcc: 0,
    mcast: 100,
    output: 100,
    fccState: "已停止",
    mcastState: "稳定供流",
    outputState: "播放中",
  },
];

function initSignalDemo() {
  const root = document.querySelector("[data-signal-demo]");
  if (!root) return;
  const phaseButtons = [...root.querySelectorAll("[data-phase-button]")];
  const playButton = root.querySelector("[data-demo-play]");
  const resetButton = root.querySelector("[data-demo-reset]");
  const progress = root.querySelector("[data-demo-progress]");
  const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  let index = 0;
  let timer = null;
  let playing = false;

  const setText = (selector, value) => {
    const node = root.querySelector(selector);
    if (node) node.textContent = value;
  };

  function setPlaying(nextPlaying) {
    playing = nextPlaying;
    root.classList.toggle("is-playing", playing);
    if (playButton) {
      playButton.setAttribute("aria-pressed", String(playing));
      const label = playButton.querySelector("[data-play-label]");
      if (label) label.textContent = playing ? "暂停演示" : index === DEMO_PHASES.length - 1 ? "重播演示" : "播放演示";
    }
  }

  function stopTimer() {
    if (timer !== null) window.clearTimeout(timer);
    timer = null;
  }

  function render(nextIndex) {
    index = nextIndex;
    const phase = DEMO_PHASES[index];
    root.dataset.phase = phase.id;
    root.style.setProperty("--fcc-level", `${phase.fcc}%`);
    root.style.setProperty("--mcast-level", `${phase.mcast}%`);
    root.style.setProperty("--output-level", `${phase.output}%`);
    root.style.setProperty("--demo-progress", `${Math.round((Number(phase.clock) / 9) * 100)}%`);
    setText("[data-demo-clock]", `${phase.clock} s`);
    setText("[data-demo-eyebrow]", phase.eyebrow);
    setText("[data-demo-title]", phase.title);
    setText("[data-demo-text]", phase.text);
    setText("[data-demo-preview]", phase.preview);
    setText("[data-demo-label]", phase.label);
    setText("[data-fcc-state]", phase.fccState);
    setText("[data-mcast-state]", phase.mcastState);
    setText("[data-output-state]", phase.outputState);
    setText("[data-fcc-value]", `${phase.fcc}%`);
    setText("[data-mcast-value]", `${phase.mcast}%`);
    setText("[data-output-value]", `${phase.output}%`);
    if (progress) progress.style.width = `${Math.round((Number(phase.clock) / 9) * 100)}%`;
    phaseButtons.forEach((button, buttonIndex) => {
      const active = buttonIndex === index;
      button.classList.toggle("is-active", active);
      if (active) button.setAttribute("aria-current", "step");
      else button.removeAttribute("aria-current");
    });
    if (!playing) {
      const label = playButton?.querySelector("[data-play-label]");
      if (label) label.textContent = index === DEMO_PHASES.length - 1 ? "重播演示" : "播放演示";
    }
  }

  function schedule() {
    stopTimer();
    timer = window.setTimeout(() => {
      timer = null;
      if (!playing) return;
      if (index >= DEMO_PHASES.length - 1) {
        setPlaying(false);
        return;
      }
      render(index + 1);
      if (index === DEMO_PHASES.length - 1) setPlaying(false);
      else schedule();
    }, 2100);
  }

  phaseButtons.forEach((button, buttonIndex) => {
    button.addEventListener("click", () => {
      stopTimer();
      setPlaying(false);
      render(buttonIndex);
    });
  });

  playButton?.addEventListener("click", () => {
    if (playing) {
      stopTimer();
      setPlaying(false);
      return;
    }
    if (index === DEMO_PHASES.length - 1) render(0);
    setPlaying(true);
    schedule();
  });

  resetButton?.addEventListener("click", () => {
    stopTimer();
    setPlaying(false);
    render(0);
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden && playing) {
      stopTimer();
      setPlaying(false);
    }
  });

  // Respect prefers-reduced-motion and never autoplay: the visitor starts the
  // walkthrough, or steps through it manually, with no motion in the background.
  root.dataset.reducedMotion = String(reduceMotion);
  render(0);
  setPlaying(false);
}


function initTocSpy() {
  const main = document.querySelector(".guide-main");
  const links = [...document.querySelectorAll('.guide-toc a[href^="#"]')];
  if (!main || !links.length) return;
  const sections = links
    .map((link) => document.getElementById(decodeURIComponent(link.getAttribute("href").slice(1))))
    .filter(Boolean);
  let queued = false;

  const update = () => {
    queued = false;
    const header = document.querySelector("[data-header]");
    const offset = header ? header.getBoundingClientRect().height : 0;
    const threshold = offset + 120;
    const visible = sections.filter((section) => !section.classList.contains("is-filtered-out"));
    let current = visible[0] || null;
    for (const section of visible) {
      if (section.getBoundingClientRect().top <= threshold) current = section;
    }
    const atBottom = window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - 4;
    if (atBottom && visible.length) current = visible[visible.length - 1];
    links.forEach((link) => {
      if (current && link.getAttribute("href") === "#" + current.id) link.setAttribute("aria-current", "location");
      else link.removeAttribute("aria-current");
    });
  };
  const request = () => {
    if (queued) return;
    queued = true;
    requestAnimationFrame(update);
  };
  window.addEventListener("scroll", request, { passive: true });
  window.addEventListener("resize", request);
  links.forEach((link) => link.addEventListener("click", request));
  document.addEventListener("omniiptv:filter", request);
  update();
}

function initConfigFilter() {
  const input = document.querySelector("[data-config-filter]");
  const main = document.querySelector(".guide-main");
  if (!input || !main) return;
  const sections = [...main.querySelectorAll(".guide-section")];
  const count = document.querySelector("[data-filter-count]");
  const empty = document.querySelector("[data-config-empty]");

  const apply = () => {
    // Multiple words narrow the result: every word must appear in a section.
    const words = input.value.trim().toLowerCase().split(/\s+/).filter(Boolean);
    let shown = 0;
    sections.forEach((section) => {
      const text = section.textContent.toLowerCase();
      const match = words.every((word) => text.includes(word));
      section.classList.toggle("is-filtered-out", !match);
      if (match) shown += 1;
    });
    if (count) count.textContent = String(shown);
    if (empty) empty.hidden = shown !== 0;
    document.dispatchEvent(new CustomEvent("omniiptv:filter"));
  };

  input.addEventListener("input", apply);
  input.addEventListener("search", apply);
  input.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && input.value) {
      input.value = "";
      apply();
    }
  });
  apply();
}

initNavigation();
initCopyButtons();
initReleaseBadge();
initSignalDemo();
initTocSpy();
initConfigFilter();

export { DEMO_PHASES, FALLBACK_VERSION };
