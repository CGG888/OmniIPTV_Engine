import {
  FALLBACK_VERSION,
  buildInstallCommand,
  buildQuickLinks,
  buildStreamUrl,
  normalizeGateway,
} from "./core.js";
import { copyText } from "./app.js";

const SVG_NS = "http://www.w3.org/2000/svg";
const $ = (selector) => document.querySelector(selector);

function svgIcon(id, className = "icon") {
  const svg = document.createElementNS(SVG_NS, "svg");
  svg.setAttribute("class", className);
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS(SVG_NS, "use");
  use.setAttribute("href", `./assets/icons.svg#${id}`);
  svg.appendChild(use);
  return svg;
}

/* --------------------------------------------------------------------------
   01 · Gateway quick links
   -------------------------------------------------------------------------- */
const gatewayInput = $("#gateway-input");
const gatewayError = $("#gateway-error");
const gatewayStatus = $("#gateway-status");
const quickLinks = $("#quick-links");
const streamOutput = $("#stream-output");
const streamError = $("#stream-error");
const streamCopy = $('[data-copy-target="stream-output"]');
const installOutput = $("#install-output");
const installError = $("#install-error");
const installCopy = $('[data-copy-target="install-output"]');

const linkPlaceholders = buildQuickLinks(`http://192.168.1.1:8080`);

function renderLinks(result) {
  if (!quickLinks) return;
  const items = result.ok ? buildQuickLinks(result.value) : linkPlaceholders;
  const fragment = document.createDocumentFragment();
  items.forEach((item) => {
    const card = document.createElement("div");
    card.className = `quick-link${result.ok ? "" : " is-disabled"}`;
    const anchor = document.createElement("a");
    anchor.className = "quick-link-anchor";
    if (result.ok) {
      anchor.href = item.href;
      anchor.target = "_blank";
      anchor.rel = "noopener noreferrer";
    } else {
      anchor.setAttribute("aria-disabled", "true");
      anchor.tabIndex = -1;
    }
    const icon = document.createElement("span");
    icon.className = "quick-link-icon";
    icon.appendChild(svgIcon(item.icon));
    const copy = document.createElement("span");
    copy.className = "quick-link-copy";
    const name = document.createElement("b");
    name.textContent = item.label;
    const hint = document.createElement("small");
    hint.textContent = item.hint;
    copy.append(name, hint);
    anchor.append(icon, copy, svgIcon("i-external"));

    const copyButton = document.createElement("button");
    copyButton.type = "button";
    copyButton.className = "quick-copy";
    copyButton.dataset.copyText = item.href;
    copyButton.setAttribute("aria-label", `复制${item.label}地址`);
    if (!result.ok) copyButton.disabled = true;
    copyButton.appendChild(svgIcon("i-copy"));
    card.append(anchor, copyButton);
    fragment.appendChild(card);
  });
  quickLinks.replaceChildren(fragment);
}

quickLinks?.addEventListener("click", async (event) => {
  const button = event.target.closest(".quick-copy");
  if (!button || button.disabled) return;
  const copied = await copyText(button.dataset.copyText || "");
  button.classList.toggle("copy-ok", copied);
  button.classList.toggle("copy-failed", !copied);
  button.setAttribute("aria-label", copied ? "已复制到剪贴板" : "复制失败，请手动选择链接");
  window.setTimeout(() => {
    button.classList.remove("copy-failed");
    button.setAttribute(
      "aria-label",
      copied ? `复制${button.closest(".quick-link")?.querySelector("b")?.textContent || ""}地址` : "复制地址",
    );
  }, 1800);
});

/* --------------------------------------------------------------------------
   02 · Playback URL builder
   -------------------------------------------------------------------------- */
const streamFields = ["#stream-mode", "#stream-ip", "#stream-port", "#fcc-enabled", "#fcc-ip", "#fcc-port"]
  .map((selector) => $(selector))
  .filter(Boolean);

function showOutput(codeNode, errorNode, copyButton, result, prefix) {
  if (!codeNode || !errorNode) return;
  if (result.ok) {
    codeNode.hidden = false;
    codeNode.textContent = result.value;
    errorNode.hidden = true;
    errorNode.textContent = "";
    if (copyButton) copyButton.disabled = false;
  } else {
    codeNode.hidden = true;
    codeNode.textContent = "";
    errorNode.hidden = false;
    errorNode.textContent = `${prefix}${result.error}`;
    if (copyButton) copyButton.disabled = true;
  }
}

function updateStream() {
  if (!streamOutput || !streamError) return;
  const enabled = $("#fcc-enabled")?.checked ?? true;
  const fccFields = $("#fcc-fields");
  if (fccFields) fccFields.hidden = !enabled;
  const gatewayHint = $("#stream-gateway");
  const normalized = normalizeGateway(gatewayInput?.value);
  if (gatewayHint) gatewayHint.textContent = normalized.ok ? normalized.value : "等待有效的网关地址";
  const result = buildStreamUrl(gatewayInput?.value || "", {
    mode: $("#stream-mode")?.value,
    ip: $("#stream-ip")?.value || "",
    port: $("#stream-port")?.value || "",
    useFcc: enabled,
    fccIp: $("#fcc-ip")?.value || "",
    fccPort: $("#fcc-port")?.value || "",
  });
  showOutput(streamOutput, streamError, streamCopy, result, "暂时无法生成：");
}

streamFields.forEach((field) => {
  field.addEventListener("input", updateStream);
  field.addEventListener("change", updateStream);
});

/* --------------------------------------------------------------------------
   03 · OpenWrt installer command
   -------------------------------------------------------------------------- */
const installVersion = $("#install-version");
const installMirror = $("#install-mirror");

function updateInstall() {
  const result = buildInstallCommand({
    version: installVersion?.value ?? FALLBACK_VERSION,
    mirror: installMirror?.value ?? "ghfast",
  });
  showOutput(installOutput, installError, installCopy, result, "暂时无法生成：");
}

installVersion?.addEventListener("input", () => {
  installVersion.dataset.touched = "true";
  updateInstall();
});
installMirror?.addEventListener("change", updateInstall);

document.addEventListener("omniiptv:release", (event) => {
  const version = event.detail?.version;
  if (!version || !installVersion || installVersion.dataset.touched === "true") return;
  installVersion.value = version;
  updateInstall();
});

/* --------------------------------------------------------------------------
   Gateway state + initial paint
   -------------------------------------------------------------------------- */
function updateGateway() {
  if (!gatewayInput || !gatewayStatus || !gatewayError) return;
  const result = normalizeGateway(gatewayInput.value);
  gatewayStatus.classList.toggle("is-ok", result.ok);
  gatewayStatus.classList.toggle("is-invalid", !result.ok);
  if (result.ok) {
    gatewayInput.removeAttribute("aria-invalid");
    gatewayError.textContent = "";
    gatewayStatus.textContent = `本地解析成功 · 规范地址 ${result.value} · 不会自动探测`;
  } else {
    gatewayInput.setAttribute("aria-invalid", "true");
    gatewayError.textContent = result.error;
    gatewayStatus.textContent = "等待有效地址 · 示例：192.168.1.1:8080";
  }
  renderLinks(result);
  updateStream();
}

gatewayInput?.addEventListener("input", updateGateway);

// Release badge can arrive before or after this module; initialise from the
// checked-in fallback first, then adopt the live GitHub release if it differs.
if (installVersion && !installVersion.value) installVersion.value = FALLBACK_VERSION;
renderLinks({ ok: false });
updateGateway();
updateInstall();
