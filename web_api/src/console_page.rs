//! Standalone control page.
//!
//! Served at `GET /console`. A self-contained dark-theme page (no external
//! dependencies) that operates the implemented engine features:
//! - overview tiles (runtime / connections / DB / join-admission policy)
//! - channel management: list, per-channel multi-source view, source switch,
//!   channel deletion
//! - M3U import: paste content or fetch from a URL; identical channel names
//!   collapse into one channel with multiple sources

/// Inline HTML/CSS/JS. Raw-string delimited with `r##"..."##`; the content
/// intentionally never contains the `"##` sequence.
pub const HTML: &str = r##"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>OmniIPTV Engine · 控制台</title>
<link rel="icon" type="image/x-icon" href="/favicon.ico">
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    background: #0b1120; color: #e2e8f0;
    font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif;
    font-size: 14px; min-height: 100vh;
  }
  .wrap { max-width: 1200px; margin: 0 auto; padding: 20px 16px 60px; }
  header { display: flex; align-items: center; justify-content: space-between;
    border-bottom: 1px solid #1e293b; padding-bottom: 14px; margin-bottom: 14px; flex-wrap: wrap; gap: 8px; }
  h1 { font-size: 20px; font-weight: 700; display: flex; align-items: center; gap: 10px; }
  h1 > svg { width: 32px; height: 32px; flex: none; }
  h1 small { color: #64748b; font-weight: 500; margin-left: 2px; font-size: 13px; }
  .conn { display: inline-flex; align-items: center; gap: 8px; font-size: 13px; color: #94a3b8; }
  .dot { width: 9px; height: 9px; border-radius: 50%; display: inline-block; background: #f87171; }
  .dot.ok { background: #4ade80; box-shadow: 0 0 6px #4ade80; }
  .tabs { display: flex; gap: 4px; border-bottom: 1px solid #1e293b; margin-bottom: 18px; }
  .tab { background: none; border: none; color: #94a3b8; padding: 10px 16px; font-size: 14px;
    cursor: pointer; border-bottom: 2px solid transparent; }
  .tab:hover { color: #e2e8f0; }
  .tab.active { color: #60a5fa; border-bottom-color: #60a5fa; }
  .pane { display: none; }
  .pane.active { display: block; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 12px; margin-bottom: 16px; }
  .card { background: #0f172a; border: 1px solid #1e293b; border-radius: 10px; padding: 12px 14px; }
  .card .lbl { color: #94a3b8; font-size: 12px; margin-bottom: 6px; }
  .card .val { font-size: 22px; font-weight: 700; }
  .card .hint { color: #64748b; font-size: 11px; margin-top: 4px; }
  .panel { background: #0f172a; border: 1px solid #1e293b; border-radius: 10px; margin-bottom: 16px; overflow: hidden; }
  .panel > h2 { font-size: 15px; font-weight: 600; padding: 12px 16px; border-bottom: 1px solid #1e293b;
    display: flex; align-items: center; gap: 10px; }
  .panel > h2 .count { color: #64748b; font-size: 12px; font-weight: 400; margin-left: auto; }
  table { width: 100%; border-collapse: collapse; }
  th { text-align: left; color: #64748b; font-size: 12px; padding: 8px 16px; border-bottom: 1px solid #1e293b; white-space: nowrap; }
  td { padding: 10px 16px; border-bottom: 1px solid #111c2f; vertical-align: top; }
  tr:last-child td { border-bottom: none; }
  .empty { color: #64748b; text-align: center; padding: 24px; }
  .badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 12px; white-space: nowrap; }
  .b-green { background: #14532d; color: #86efac; }
  .b-amber { background: #713f12; color: #fde68a; }
  .b-red { background: #7f1d1d; color: #fecaca; }
  .b-blue { background: #1e3a8a; color: #bfdbfe; }
  .b-gray { background: #334155; color: #cbd5e1; }
  .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 12.5px; }
  .src-url { color: #64748b; font-family: ui-monospace, Menlo, Consolas, monospace; font-size: 11.5px; word-break: break-all; }
  .src-line { font-size: 12.5px; color: #94a3b8; margin: 3px 0; display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  button { background: #1e293b; color: #e2e8f0; border: 1px solid #334155; border-radius: 6px;
    padding: 6px 12px; font-size: 13px; cursor: pointer; }
  button:hover { background: #334155; }
  button.primary { background: #1d4ed8; border-color: #2563eb; }
  button.primary:hover { background: #2563eb; }
  button.danger { background: #7f1d1d; border-color: #991b1b; }
  button.danger:hover { background: #991b1b; }
  button:disabled { opacity: .5; cursor: not-allowed; }
  input[type=text], textarea { background: #0b1526; color: #e2e8f0; border: 1px solid #334155;
    border-radius: 6px; padding: 8px 10px; font-size: 13px; width: 100%; }
  textarea { font-family: ui-monospace, Menlo, Consolas, monospace; min-height: 180px; resize: vertical; }
  .row { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
  .note { color: #94a3b8; font-size: 12.5px; line-height: 1.7; }
  .note b { color: #e2e8f0; }
  .result { display: none; border-radius: 8px; padding: 12px 14px; margin-top: 12px; font-size: 13px; line-height: 1.8; }
  .result.ok { display: block; background: #052e16; border: 1px solid #14532d; color: #bbf7d0; }
  .result.err { display: block; background: #450a0a; border: 1px solid #7f1d1d; color: #fecaca; }
  .chan-head { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }
  .chan-head .name { font-weight: 600; }
  .chan-head .id { color: #64748b; font-size: 12px; }
  .ops { margin-left: auto; display: flex; gap: 8px; }
  footer { color: #475569; font-size: 12px; text-align: center; margin-top: 24px; }
  .counters { display: flex; flex-wrap: wrap; gap: 16px; color: #94a3b8; font-size: 12px; padding: 10px 16px; border-top: 1px solid #1e293b; }
  .counters b { color: #e2e8f0; font-weight: 600; }
  .setting { display: flex; align-items: flex-start; justify-content: space-between; gap: 16px; padding: 14px 0; }
  .s-name { color: #e2e8f0; font-weight: 600; margin-bottom: 4px; }
  .switch { position: relative; display: inline-block; width: 44px; height: 24px; flex: 0 0 auto; margin-top: 2px; }
  .switch input { opacity: 0; width: 0; height: 0; }
  .switch span { position: absolute; inset: 0; background: #334155; border-radius: 999px; transition: background .2s; }
  .switch span:before { content: ""; position: absolute; width: 18px; height: 18px; left: 3px; top: 3px;
    background: #cbd5e1; border-radius: 50%; transition: transform .2s; }
  .switch input:checked + span { background: #2563eb; }
  .switch input:checked + span:before { transform: translateX(20px); }
  .logo-box { position: relative; width: 52px; height: 32px; flex: 0 0 auto;
    border-radius: 4px; overflow: hidden; background: #1e293b; display: inline-flex;
    align-items: center; justify-content: center; }
  .chan-row { display: flex; align-items: center; gap: 10px; }
  .chan-row-main { display: flex; align-items: center; gap: 10px; padding: 12px 16px; }
  .chan-info { flex: 1; min-width: 0; }
  .chan-name-row { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .chan-name-row .name { font-weight: 600; font-size: 14px; }
  .chan-meta { color: #64748b; font-size: 12px; margin-top: 2px; }
  .chan-ops { display: flex; gap: 8px; padding: 6px 16px 10px; border-top: 1px solid #111c2f; flex-wrap: wrap; }
  td.src-col { min-width: 220px; max-width: 380px; }
  .flow { display: grid; grid-template-columns: repeat(3, 1fr); gap: 12px; margin: 14px 0 0; }
  .flow-col { background: #0b1526; border: 1px solid #1e293b; border-radius: 10px; padding: 14px; display: flex; flex-direction: column; gap: 0; }
  .flow-head { display: flex; align-items: center; gap: 8px; margin-bottom: 10px; }
  .flow-icon { width: 36px; height: 36px; border-radius: 8px; display: flex; align-items: center; justify-content: center; font-size: 18px; flex: 0 0 auto; }
  .flow-icon.mc { background: #1e3a5f; }
  .flow-icon.uc { background: #3b1e5f; }
  .flow-icon.ts { background: #1e3f2a; }
  .flow-title { font-size: 13px; font-weight: 700; color: #e2e8f0; }
  .flow-sub { font-size: 11px; color: #64748b; margin-top: 1px; }
  .flow-steps { display: flex; flex-direction: column; gap: 4px; margin: 6px 0 8px; }
  .flow-step { display: flex; align-items: center; gap: 6px; font-size: 12px; color: #94a3b8; padding: 4px 8px; background: #0f172a; border-radius: 5px; }
  .flow-step b { color: #60a5fa; font-weight: 500; }
  .flow-arrow { text-align: center; font-size: 11px; color: #334155; padding: 2px 0; }
  .flow-out { font-size: 12px; color: #cbd5e1; background: #1e293b; border-radius: 6px; padding: 6px 10px; text-align: center; }
  .flow-out span { color: #86efac; font-family: ui-monospace, Menlo, Consolas, monospace; }
  .flow-note { font-size: 11px; color: #475569; margin-top: 6px; text-align: center; }
  .flow-hint { font-size: 11px; color: #475569; margin-top: 8px; text-align: center; border-top: 1px solid #1e293b; padding-top: 8px; }
  .logo-img { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: contain; }
  .logo-letter { color: #94a3b8; font-size: 18px; font-weight: 700; }
  .grp-badge { color: #60a5fa; font-size: 12px; margin-left: 6px; }
  /* ---------- Player Modal ---------- */
  #playerModal{display:none;position:fixed;inset:0;background:rgba(2,6,23,.72);backdrop-filter:blur(3px);
    z-index:200;align-items:center;justify-content:center}
  .player-box{width:min(860px,94vw);background:#111a2c;border:1px solid #1e2b45;
    border-radius:14px;overflow:hidden}
  .player-head{padding:10px 16px;border-bottom:1px solid #1e2b45;display:flex;align-items:center;gap:10px}
  .player-head .pm-title{font-size:14px;font-weight:600;color:#e2e8f0;flex:1;min-width:0;
    overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
  .pm-close{margin-left:auto;cursor:pointer;color:#64748b;font-size:18px;line-height:1;padding:2px 4px;
    border-radius:4px;background:transparent;border:none}
  .pm-close:hover{color:#e2e8f0;background:#1e293b}
  .player-screen{aspect-ratio:16/9;background:#060a14;position:relative;
    display:flex;align-items:center;justify-content:center;overflow:hidden}
  .player-bars{position:absolute;inset:0;opacity:.4;
    background:repeating-linear-gradient(115deg,transparent 0 34px,#0e3f66 34px 68px)}
  .pm-video{position:absolute;inset:0;width:100%;height:100%;object-fit:contain;z-index:2;display:none}
  .pm-note{position:relative;z-index:3;color:#64748b;text-align:center;font-size:13px;padding:0 24px;pointer-events:none}
  .pm-note.err{color:#f87171}
  .player-srcs{display:flex;align-items:center;gap:10px;padding:8px 16px;
    border-top:1px solid #1e2b45;flex-wrap:wrap}
  .pm-src-sel{background:#0d1526;color:#e2e8f0;border:1px solid #1e2b45;border-radius:8px;
    padding:4px 8px;font-size:12px;max-width:260px;outline:none}
  .pm-src-sel:focus{border-color:#3da9fc}
  .pm-url{font-family:ui-monospace,Menlo,Consolas,monospace;font-size:11px;color:#60a5fa;
    word-break:break-all;flex:1;min-width:0}
  .player-url{padding:8px 16px;font-family:ui-monospace,Menlo,Consolas,monospace;
    font-size:11px;color:#475569;border-top:1px solid #1e2b45}
  .btn-play{background:#15203a;color:#3da9fc;border:1px solid #1e2b45;border-radius:8px;
    padding:4px 10px;cursor:pointer;font-size:12px}
  .btn-play:hover{border-color:#3da9fc}
  tr.src-fail td { background: rgba(185, 28, 28, .09); }
  .rm-src { margin-left: 6px; background: #7f1d1d; color: #fecaca;
    border: 1px solid #991b1b; border-radius: 5px; padding: 1px 7px;
    font-size: 11px; cursor: pointer; vertical-align: middle; }
  .rm-src:hover { background: #991b1b; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <h1><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512"><defs><linearGradient id="ring" x1="86" y1="120" x2="440" y2="400" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#4F46E5"/><stop offset="45%" stop-color="#6366F1"/><stop offset="75%" stop-color="#8B5CF6"/><stop offset="100%" stop-color="#A855F7"/></linearGradient><radialGradient id="coreGlow" cx="50%" cy="50%" r="50%"><stop offset="0%" stop-color="#7C3AED" stop-opacity="0.45"/><stop offset="55%" stop-color="#6D28D9" stop-opacity="0.15"/><stop offset="100%" stop-color="#6D28D9" stop-opacity="0"/></radialGradient><filter id="soft" x="-30%" y="-30%" width="160%" height="160%"><feGaussianBlur stdDeviation="4"/></filter><filter id="dotGlow" x="-200%" y="-200%" width="500%" height="500%"><feGaussianBlur stdDeviation="9"/></filter><filter id="triShadow" x="-30%" y="-30%" width="160%" height="160%"><feDropShadow dx="0" dy="6" stdDeviation="9" flood-color="#1E1B4B" flood-opacity="0.45"/></filter></defs><circle cx="256" cy="256" r="170" fill="none"
          stroke="#A5B4FC" stroke-opacity="0.18" stroke-width="2.5"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="url(#ring)" stroke-width="11" stroke-linecap="round"
          pathLength="100" stroke-dasharray="27 73" transform="rotate(-90 256 256)"
          opacity="0.95"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="#A855F7" stroke-width="22" stroke-linecap="round"
          pathLength="100" stroke-dasharray="25 75" transform="rotate(-90 256 256)"
          opacity="0.14" filter="url(#soft)"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="url(#ring)" stroke-width="9" stroke-linecap="round"
          pathLength="100" stroke-dasharray="18 82" transform="rotate(30 256 256)"
          opacity="0.7"/><circle cx="256" cy="256" r="170" fill="none"
          stroke="url(#ring)" stroke-width="8" stroke-linecap="round"
          pathLength="100" stroke-dasharray="15 85" transform="rotate(150 256 256)"
          opacity="0.9"/><circle cx="171" cy="109" r="16" fill="#22D3EE" opacity="0.28" filter="url(#dotGlow)"/><circle cx="171" cy="109" r="7.5" fill="#E0F2FE"/><circle cx="171" cy="109" r="3.5" fill="#FFFFFF"/><circle cx="256" cy="256" r="120" fill="url(#coreGlow)"/><polygon points="226,216 226,296 286,256"
           fill="#FFFFFF" filter="url(#triShadow)"/></svg>OmniIPTV Engine<small>控制台</small></h1>
    <div class="row">
      <span class="conn"><span class="dot" id="connDot"></span><span id="connTxt">连接中…</span></span>
      <label style="color:#94a3b8;font-size:13px">刷新
        <select id="refreshSel" title="页面刷新间隔" style="background:#1e293b;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:5px 6px;font-size:13px;margin-left:4px">
          <option value="0.5">0.5秒</option>
          <option value="1">1秒</option>
          <option value="2">2秒</option>
          <option value="3" selected>3秒</option>
          <option value="5">5秒</option>
          <option value="10">10秒</option>
        </select>
      </label>
      <button id="refreshBtn" type="button">刷新</button>
    </div>
  </header>

  <nav class="tabs">
    <button class="tab active" data-tab="overview" type="button">总览</button>
    <button class="tab" data-tab="channels" type="button">频道管理</button>
    <button class="tab" data-tab="import" type="button">M3U 导入</button>
    <button class="tab" data-tab="settings" type="button">设置</button>
  </nav>

  <!-- ============ Overview ============ -->
  <section class="pane active" id="pane-overview">
    <div class="grid">
      <div class="card"><div class="lbl">运行时长</div><div class="val" id="oUptime">-</div><div class="hint" id="oVer">-</div></div>
      <div class="card"><div class="lbl">逻辑频道</div><div class="val" id="oCh">-</div><div class="hint">已入库并受准入管理</div></div>
      <div class="card"><div class="lbl">播放订阅</div><div class="val" id="oSub">-</div><div class="hint">所有观看客户端</div></div>
      <div class="card"><div class="lbl">已加入组播</div><div class="val" id="oMc">-</div><div class="hint">IGMP 上游通道</div></div>
      <div class="card"><div class="lbl">WS 控制台 / DB</div><div class="val" id="oWs">-</div><div class="hint" id="oDb">-</div></div>
      <div class="card"><div class="lbl">源准入重定向</div><div class="val" id="oPol">-</div><div class="hint" id="oPolHint">备份源被302到当前源</div></div>
      <div class="card"><div class="lbl">无数据源</div><div class="val" id="oNoData">0</div><div class="hint">服务端判定：观看中无流量</div></div>
    </div>
    <div class="panel">
      <div class="counters">
        <span>受管频道: <b id="oPolCh">0</b></span>
        <span>受管组播源: <b id="oPolSrc">0</b></span>
        <span>无源目标拒绝: <b id="oPolRej">0</b></span>
        <span>慢客户端丢弃: <b id="oDrop">0</b></span>
        <span>IGMP 续订: <b id="oRefresh">0</b></span>
      </div>
    </div>
    <div class="flow">
      <!-- 组播列 -->
      <div class="flow-col">
        <div class="flow-head">
          <div class="flow-icon mc">📡</div>
          <div>
            <div class="flow-title">组播 UDP</div>
            <div class="flow-sub">RTP/UDP Multicast</div>
          </div>
        </div>
        <div class="flow-steps">
          <div class="flow-step">🚪 <b>Source Policy</b> — 同频道准入（当前源放行 / 备份源 302 / follow 提升）</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">📥 <b>IGMP Join</b> — 加入组播组（同频道共享 1 个 join + rx 线程）</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">📦 <b>RTP 剥离</b> — 自动识别 raw TS / RTP 并去头</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">🔄 <b>共享扇出</b> — 每订阅者独立管道；慢客户端丢弃不阻塞</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">⚙️ <b>splice()</b> — 管道 → TCP 内核零拷贝出向</div>
        </div>
        <div class="flow-out">输出 → <span>/rtp/IP:PORT</span></div>
        <div class="flow-hint">无数据自动续订 IGMP · 无数据自动切源（服务端 watchdog）· drain 窗口保留 join</div>
      </div>
      <!-- 单播列 -->
      <div class="flow-col">
        <div class="flow-head">
          <div class="flow-icon uc">🌐</div>
          <div>
            <div class="flow-title">单播代理</div>
            <div class="flow-sub">HTTP / RTSP / HTTP</div>
          </div>
        </div>
        <div class="flow-steps">
          <div class="flow-step">📥 <b>HTTP Proxy</b> — 直连转发 HTTP 上游</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">📥 <b>RTSP Proxy</b> — 直连透传 RTSP 流</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">ℹ️ <b>直连透传</b> — 不经准入/熔断；切源走频道管理</div>
        </div>
        <div class="flow-out">输出 → <span>/http/*</span> 或 <span>/rtsp/*</span></div>
        <div class="flow-hint">无需 IGMP · 频道级切源/熔断请用 /api/channels/:id/switch</div>
      </div>
      <!-- 时移列 -->
      <div class="flow-col">
        <div class="flow-head">
          <div class="flow-icon ts">⏪</div>
          <div>
            <div class="flow-title">时移回看</div>
            <div class="flow-sub">Time-Shift Replay</div>
          </div>
        </div>
        <div class="flow-steps">
          <div class="flow-step">⏸️ <b>未启用</b> — 时移三模组件在库（HTTP 模板 / RTSP 桥接 / SSD 本地滚动）</div>
          <div class="flow-arrow">↓</div>
          <div class="flow-step">💡 <b>规划中</b> — 尚未接入任何拉流 / 回看入口</div>
        </div>
        <div class="flow-out">当前无回看入口</div>
        <div class="flow-hint">已入库的时移配置暂不生效</div>
      </div>
    </div>
    <p class="note">
      <b>同频道源准入已开启：</b>导入 M3U 后引擎认识每个频道的源地址；播放器并发请求该频道多个源时，
      只有<b>当前源</b>会被 join，其它备份源请求自动 <b>302 重定向</b>到当前源，避免多路全量组播同时占用带宽。
      详细逐频道/逐客户端连接情况见 <a href="/status" style="color:#60a5fa">/status</a> 状态页。
    </p>
    <p class="note">
      <b>尚未接入流路径的能力（规划中）：</b>RTP Jitter Buffer 乱序重排、SMPTE 2022-1 FEC、本地 GOP / FCC
      快速切台，以及时移回看三模。对应 config.toml 的 <code>[qos]</code> / <code>[timeshift]</code>
      键当前仅被解析，修改不会改变播放行为（FCC 已无独立配置节，公开 <code>/rtp/</code> 忽略 <code>?fcc=</code>）；
      <code>[splice]</code> 与 <code>[server.security]</code> 同理。详见项目分析报告。
    </p>
  </section>

  <!-- ============ Channels ============ -->
  <section class="pane" id="pane-channels">
    <div class="panel">
      <div class="row" style="padding:12px 16px;gap:12px;flex-wrap:wrap">
        <label title="全选当前页" style="display:inline-flex;align-items:center;color:#94a3b8;font-size:13px;cursor:pointer">
          <input type="checkbox" id="selAll" style="margin-right:4px;width:15px;height:15px">全选本页
        </label>
        <button id="bulkDel" class="danger" type="button" style="display:none">批量删除</button>
        <span class="note" id="selInfo"></span>
        <input type="text" id="chSearch" placeholder="搜索频道名称…" style="max-width:280px">
        <select id="grpSel" title="按分组过滤" style="background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:8px 10px;font-size:13px;max-width:220px">
          <option value="__all">全部分组</option>
        </select>
        <button id="pgPrev" type="button" style="padding:4px 12px">上一页</button>
        <span class="note" id="pgInfo">-</span>
        <button id="pgNext" type="button" style="padding:4px 12px">下一页</button>
        <label style="display:inline-flex;align-items:center;color:#94a3b8;font-size:13px">每页
          <select id="pageSel" style="background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:6px;font-size:13px;margin-left:4px">
            <option value="10" selected>10</option>
            <option value="50">50</option>
            <option value="100">100</option>
            <option value="200">200</option>
          </select>
        </label>
        <span class="note" id="chStat" style="margin-left:auto"></span>
      </div>
      <div id="chBody"></div>
      <div id="chEmpty" class="empty" style="display:none">暂无频道 —— 请先到「M3U 导入」导入列表</div>
    </div>
  </section>

  <!-- Channel metadata editor modal -->
  <div id="metaModal" style="display:none;position:fixed;inset:0;background:rgba(2,6,23,.72);z-index:50;align-items:center;justify-content:center">
    <div class="panel" style="width:min(480px,92vw);margin:0">
      <h2>编辑频道信息</h2>
      <div style="padding:14px 16px">
        <label style="display:block;color:#94a3b8;font-size:12px;margin:8px 0 4px">频道名称</label>
        <input type="text" id="mName" style="width:100%">
        <label style="display:block;color:#94a3b8;font-size:12px;margin:8px 0 4px">分组 (group-title，留空清除)</label>
        <input type="text" id="mGroup" style="width:100%">
        <label style="display:block;color:#94a3b8;font-size:12px;margin:8px 0 4px">台标 URL (留空清除)</label>
        <input type="text" id="mLogo" style="width:100%">
        <label style="display:block;color:#94a3b8;font-size:12px;margin:8px 0 4px">tvg-id (留空清除)</label>
        <input type="text" id="mTvgId" style="width:100%">
        <label style="display:block;color:#94a3b8;font-size:12px;margin:10px 0 4px">源地址（每行一条，可增删改顺序）</label>
        <textarea id="mSources" style="min-height:120px;font-family:ui-monospace,Menlo,Consolas,monospace"></textarea>
        <div class="row" style="margin-top:16px;justify-content:flex-end">
          <button id="mCancel" type="button">取消</button>
          <button id="mSave" class="primary" type="button">保存</button>
        </div>
      </div>
    </div>
  </div>

  <!-- ============ Import ============ -->
  <section class="pane" id="pane-import">
    <div class="panel">
      <h2>从 URL 拉取导入</h2>
      <div style="padding:14px 16px">
        <div class="row">
          <input type="text" id="impUrl" placeholder="http://…/playlist.m3u 或本地 http 地址" style="max-width:560px">
          <button class="primary" id="impUrlBtn" type="button">从 URL 导入</button>
        </div>
      </div>
    </div>
    <div class="panel">
      <h2>粘贴 M3U 内容导入</h2>
      <div style="padding:14px 16px">
        <textarea id="impContent" placeholder="#EXTM3U&#10;#EXTINF:-1 tvg-name=&#34;CCTV-1&#34;,CCTV-1 综合&#10;rtp://239.77.1.150:5146&#10;#EXTINF:-1 tvg-name=&#34;CCTV-1&#34;,CCTV-1 综合&#10;rtp://239.77.1.33:5146&#10;…"></textarea>
        <div style="margin-top:12px" class="row">
          <button class="primary" id="impContentBtn" type="button">导入</button>
          <span class="note">同名（tvg-id / tvg-name / 名称）的多行 URL 会聚合成一个频道、多个源</span>
        </div>
      </div>
    </div>
    <div id="impResult" class="result"></div>
    <p class="note" style="padding:0 16px">
      导入后的频道可在「频道管理」查看与切换当前源。注意：当前版本每次导入会<b>新增</b>频道，
      如需整表替换可先删除旧频道再导入。
    </p>
  </section>

  <!-- ============ Settings ============ -->
  <section class="pane" id="pane-settings">
    <div class="panel">
      <h2>运行开关 <span class="count" id="setHint"></span></h2>
      <div style="padding:6px 16px 14px">
        <div class="setting">
          <div>
            <div class="s-name">同频道源准入</div>
            <div class="note">开启时，同一逻辑频道的备份源请求会被 302 重定向到当前源，只有当前源会被 join；
              关闭则放行全部组播源（用于对比/排查，不推荐长期关闭）。</div>
          </div>
          <label class="switch"><input type="checkbox" id="setPolicy"><span></span></label>
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">M3U 导入同名聚合</div>
            <div class="note">开启时导入 M3U 会把同一 tvg-id / tvg-name / 名称的多行 URL 聚合成一个频道多源；
              关闭则每行 URL 生成一个独立频道。</div>
          </div>
          <label class="switch"><input type="checkbox" id="setGroup"><span></span></label>
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">播放器切源自动跟随</div>
            <div class="note">开启时，播放器连接到该频道的备份源会直接放行并把该源提升为“当前源”（不再 302 弹回
              列表第一个源）；播放客户端订阅与频道管理的当前源/观看标记随播放器实际选择的源变化。</div>
          </div>
          <label class="switch"><input type="checkbox" id="setFollow"><span></span></label>
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">日志级别</div>
            <div class="note">即时生效（进程内）；重启后恢复 config.toml / RUST_LOG。输出格式与位置需改配置重启。</div>
          </div>
          <select id="logLevel" style="background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
            <option value="trace">trace</option>
            <option value="debug">debug</option>
            <option value="info">info</option>
            <option value="warn">warn</option>
            <option value="error">error</option>
          </select>
        </div>
      </div>
    </div>
    <div id="setResult" class="result"></div>
    <p class="note" style="padding:0 4px">以上运行开关自动保存，重启后保留。引擎其余配置（网络/日志/数据库等）来自 config.toml，
      修改后需重启进程生效；其中部分键当前版本仅解析、不影响行为（见「总览」说明与项目分析报告）。</p>
    <div class="panel">
      <h2>自动切源看门狗 <span class="count">在线调整 · 重启后以 config.toml 为准</span></h2>
      <div style="padding:4px 16px 12px">
        <div class="setting">
          <div>
            <div class="s-name">轮询间隔 (ms)</div>
            <div class="note">扫描播放订阅的最小周期，最小 100ms；越小发现“无数据”越快。</div>
          </div>
          <input type="number" id="wdPoll" min="100" step="100" value="2000"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">无数据判定轮数</div>
            <div class="note">连续多少轮无流量增长判定为 no-data（1–100，默认 3，≈3×轮询间隔）。</div>
          </div>
          <input type="number" id="wdPolls" min="1" max="100" value="3"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">自动切源冷却 (ms)</div>
            <div class="note">同一频道两次自动切源的最小间隔（≥1000，默认 30000），防抖动。</div>
          </div>
          <input type="number" id="wdCool" min="1000" step="1000" value="30000"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <button class="primary" id="wdSave" type="button" style="margin-top:12px">保存看门狗参数</button>
        <div id="wdResult" class="result"></div>
      </div>
    </div>
    <div class="panel">
      <h2>熔断与切源防抖 <span class="count">在线调整 · 重启后以 config.toml 为准</span></h2>
      <div style="padding:4px 16px 12px">
        <div class="setting">
          <div>
            <div class="s-name">切源防抖 (ms)</div>
            <div class="note">同一频道两次切源的最小间隔（100–3600000，默认 200），防抖动。</div>
          </div>
          <input type="number" id="fbSwitch" min="100" max="3600000" step="100" value="200"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">熔断最大失败次数</div>
            <div class="note">连续失败达到该次数后打开熔断（1–100，默认 3）。</div>
          </div>
          <input type="number" id="fbMaxFail" min="1" max="100" value="3"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">熔断冷却 (秒)</div>
            <div class="note">熔断打开后允许重试的等待时间（1–86400，默认 300）。</div>
          </div>
          <input type="number" id="fbCoolSec" min="1" max="86400" step="10" value="300"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <button class="primary" id="fbSave" type="button" style="margin-top:12px">保存熔断参数</button>
        <div id="fbResult" class="result"></div>
      </div>
    </div>
    <div class="panel">
      <h2>服务器 / 网络参数 <span class="count">写 config.toml · 重启后生效</span></h2>
      <div style="padding:4px 16px 12px">
        <div class="setting">
          <div>
            <div class="s-name">监听地址 [server]</div>
            <div class="note">引擎公开端口绑定地址。保存后需重启进程生效；改错可能无法再访问本控制台（可用「配置文件管理」
              的备份恢复回滚）。</div>
          </div>
          <div class="row" style="gap:8px;flex-wrap:wrap">
            <input type="text" id="netBind" spellcheck="false" placeholder="0.0.0.0"
              style="width:180px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
            <input type="number" id="netPort" min="1" max="65535" placeholder="8080"
              style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
            <span class="note">地址 : 端口</span>
          </div>
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">组播 TTL</div>
            <div class="note">出向组播包的 TTL（1–255，默认 64）。</div>
          </div>
          <input type="number" id="netTtl" min="1" max="255" placeholder="64"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">组播接收缓冲 (MB)</div>
            <div class="note">每频道 UDP 接收缓冲（1–512，默认 16）。实际生效还受系统 net.core.rmem_max 上限约束。</div>
          </div>
          <input type="number" id="netRcv" min="1" max="512" placeholder="16"
            style="width:120px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">组播接口</div>
            <div class="note">选择<b>运行引擎的设备</b>上的组播入接口（下拉列表来自 GET /api/network/interfaces，
              即本机 sysfs；点击即可列出全部本机接口）。通常选组播源所在侧接口（WAN 上行口），而非 br-lan。
              留空 = 保持文件现状；频道 URL 的 rtp://&lt;iface&gt;@ 前缀会覆盖。</div>
          </div>
          <div class="row" style="gap:8px;flex-wrap:wrap">
            <select id="netIface" title="选择本机组播入接口；留空 = 保持文件现状"
              style="max-width:320px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
              <option value="">（默认 / 不修改）</option>
            </select>
            <span id="netIfaceHint" class="note">接口列表加载中…</span>
          </div>
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">IGMP leave 延迟 (ms)</div>
            <div class="note">最后一个观看者离开后保留组播 join 的时长（100–3600000，默认 10000）。</div>
          </div>
          <input type="number" id="netLeave" min="100" max="3600000" step="100" placeholder="10000"
            style="width:140px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
        </div>
        <div class="setting" style="border-top:1px solid #1e293b">
          <div>
            <div class="s-name">频道 / 订阅上限（可选）</div>
            <div class="note">留空 = 不修改（保持自动推导或文件值）；填数则写入固定上限，重启生效。</div>
          </div>
          <div class="row" style="gap:8px;flex-wrap:wrap">
            <input type="number" id="netMaxCh" min="1" max="100000" placeholder="max_channels（留空不改）"
              style="width:200px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
            <input type="number" id="netMaxSub" min="1" max="100000" placeholder="max_subscriptions（留空不改）"
              style="width:200px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:7px 10px">
          </div>
        </div>
        <button class="primary" id="netSave" type="button" style="margin-top:12px">保存服务器/网络参数</button>
        <span id="netEffective" class="note" style="margin-left:10px"></span>
        <div id="netResult" class="result"></div>
        <p class="note" style="padding:0 2px">保存仅写入磁盘的 [server] / [network] 节并自动备份（保留最近 5 份）；注释与其它节原样保留。
          <b>需重启进程生效</b>。未开放：igmp_version / igmp_join_delay_ms / auto_fallback（当前版本仅解析，修改不改变行为）。</p>
      </div>
    </div>
    <div class="panel">
      <h2>配置文件管理 <span class="count">config.toml · 保存后需重启生效</span>
        <button id="cfgPreview" type="button" title="查看引擎当前生效的配置摘要（只读，来自 GET /api/config）">预览配置</button></h2>
      <div style="padding:6px 16px 12px">
        <div id="cfMeta" class="note" style="padding:0;margin-bottom:8px"></div>
        <textarea id="cfContent" spellcheck="false"
          style="width:100%;min-height:220px;background:#0b1526;color:#cbd5e1;border:1px solid #334155;border-radius:8px;padding:10px;
                 font-family:ui-monospace,Menlo,Consolas,monospace;font-size:12px;line-height:1.6;white-space:pre;resize:vertical"></textarea>
        <div class="row" style="margin-top:10px;gap:8px;flex-wrap:wrap">
          <button class="primary" id="cfSave" type="button">保存并校验</button>
          <button id="cfDownload" type="button">下载</button>
          <span class="note">备份：</span>
          <select id="cfBakSel" style="max-width:260px;background:#0b1526;color:#e2e8f0;border:1px solid #334155;border-radius:6px;padding:6px 8px"></select>
          <button id="cfRestore" type="button">恢复所选备份</button>
          <button id="cfDefault" type="button" style="border-color:#7f1d1d">恢复默认模板</button>
        </div>
        <div id="cfResult" class="result"></div>
        <p class="note" style="padding:0 2px;margin-top:8px">保存仅写入磁盘并自动生成备份（保留最近 5 份）；引擎需<b>重启进程</b>后新配置生效。
          在线调整请用上方“运行开关 / 看门狗 / 熔断 / 日志级别”表单。</p>
      </div>
    </div>
  </section>

  <!-- Effective-config summary preview modal (opened from 配置文件管理 → 预览配置) -->
  <div id="cfgModal" style="display:none;position:fixed;inset:0;background:rgba(2,6,23,.72);z-index:80;align-items:center;justify-content:center">
    <div class="panel" style="width:min(900px,94vw);margin:0;display:flex;flex-direction:column;max-height:88vh">
      <h2>生效配置摘要（只读） <span class="count" id="cfgHint"></span>
        <button id="cfgRefresh" type="button" title="重新读取配置摘要" style="flex:none">刷新</button>
        <button id="cfgClose" type="button" title="关闭" style="flex:none">✕</button></h2>
      <div id="cfgBody"
        style="padding:12px 16px;overflow:auto;flex:1;font-family:ui-monospace,Menlo,Consolas,monospace;font-size:12px;line-height:1.9;color:#94a3b8;white-space:pre-wrap;word-break:break-all"></div>
      <p class="note" style="padding:8px 16px;border-top:1px solid #1e293b">来源为启动时加载的 config.toml；
        标记“仅解析/未接线”的键不改变行为，修改文件后需重启进程生效。数据来自 GET /api/config。</p>
    </div>
  </div>

  <footer>OmniIPTV Engine 控制台 · 数据来自 /api/diag 与 /api/import、/api/channels</footer>
</div>

<script>
(function () {
  "use strict";
  var $ = function (id) { return document.getElementById(id); };
  var diag = null;
  var timer = null;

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
    return m + "分";
  }
  function healthBadge(h) {
    // health metadata is never actually maintained at runtime — drop the
    // always-true "Healthy" marker; only real signals (play / data verdicts)
    // are shown.
    if (h === "healthy") return "";
    if (h === "failed") return '<span class="badge b-red">Failed</span>';
    if (h && typeof h.degraded === "number")
      return '<span class="badge b-amber">Degraded ' + (h.degraded * 100).toFixed(1) + "%</span>";
    return "";
  }
  // Play-result badge: reflects the LAST actual play attempt from the console
  // (persisted in DB). Real playback is the only trustworthy signal.
  function fmtClock(ms) {
    if (!ms) return "";
    var d = new Date(ms);
    return ("0" + d.getHours()).slice(-2) + ":" + ("0" + d.getMinutes()).slice(-2);
  }
  function playBadge(st) {
    if (!st) return '<span class="badge b-gray">未播放</span>';
    if (st.ok) return '<span class="badge b-green" title="最近一次播放成功">正常 · ' +
      fmtClock(st.at_ms) + "</span>";
    return '<span class="badge b-red" title="' + esc(st.err || "播放失败") + '">播放失败 ' +
      fmtClock(st.at_ms) + "</span>";
  }
  // Server-persisted no-data/stalled verdict (single authority). Shows while
  // the group is live too, so a red 无数据 appears as soon as the watchdog
  // records it (≈6 s) rather than relying on a client-side guess.
  function dataHistBadge(st) {
    if (!st) return "";
    if (st.state !== "nodata" && st.state !== "stalled") return "";
    var red = st.state === "nodata";
    var lbl = red ? "无数据" : "停滞";
    var t = st.at_ms ? fmtClock(st.at_ms) : "";
    return ' <span class="badge ' + (red ? "b-red" : "b-amber") + '" title="' + lbl +
      " " + t + '（服务端判定，已落盘）">' + lbl + " " + t + "</span>";
  }

  function setConn(ok) {
    var dot = $("connDot");
    dot.classList.toggle("ok", !!ok);
    $("connTxt").textContent = ok ? "已连接" : "引擎不可达";
  }

  // ---------- tabs ----------
  var tabs = document.querySelectorAll(".tab");
  tabs.forEach(function (t) {
    t.addEventListener("click", function () {
      tabs.forEach(function (x) { x.classList.remove("active"); });
      t.classList.add("active");
      var panes = document.querySelectorAll(".pane");
      panes.forEach(function (p) { p.classList.remove("active"); });
      $("pane-" + t.dataset.tab).classList.add("active");
      if (t.dataset.tab === "channels") renderChannels();
      if (t.dataset.tab === "settings") loadSettingsUI();
    });
  });

  // ---------- diag load & overview ----------
  function renderOverview(d) {
    var srv = d.server || {}, st = d.streaming || {}, db = d.db || {},
        ws = d.ws_console || {}, pol = d.policy || {}, ctr = st.counters || {};
    $("oUptime").textContent = fmtDur(srv.uptime_seconds || 0);
    $("oVer").textContent = "v" + (srv.version || "-") + " · " + (srv.public_addr || "");
    var chans = d.channels || [];
    $("oCh").textContent = chans.length;
    $("oSub").textContent = st.subscription_count != null ? st.subscription_count : "-";
    $("oMc").textContent = st.channel_count != null ? st.channel_count : "-";
    $("oWs").textContent = ws.connections != null ? ws.connections : "-";
    $("oDb").textContent = "DB open " + (db.open != null ? db.open : "-") + " / idle " + (db.idle != null ? db.idle : "-");
    $("oPol").textContent = (pol.redirects_total || 0);
    $("oPolCh").textContent = pol.managed_channels || 0;
    $("oPolSrc").textContent = pol.managed_sources || 0;
    $("oPolRej").textContent = pol.rejected_no_target_total || 0;
    $("oDrop").textContent = (st.channels || []).reduce(function (a, c) { return a + (c.dropped_subs_total || 0); }, 0);
    $("oRefresh").textContent = ctr.join_refreshes_total || 0;
    var nd = $("oNoData");
    if (nd) {
      // Count sources currently being watched whose server verdict is bad.
      var bad = 0;
      chans.forEach(function (c) {
        (c.sources || []).forEach(function (s) {
          var st = s.data_status;
          if (!st || (st.state !== "nodata" && st.state !== "stalled")) return;
          var a = srcAddr(s.url);
          if (a && liveNow[a]) bad++;
        });
      });
      nd.textContent = bad;
      nd.parentNode.classList.toggle("warn", bad > 0);
    }
  }

  function loadDiag(cb) {
    fetch("/api/diag", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        diag = j.data || {};
        setConn(true);
        refreshLive();
        renderOverview(diag);
        if (typeof cb === "function") cb(diag);
      })
      .catch(function () { setConn(false); });
  }

  // ---------- channel management ----------
  // Multi-source expansion state per channel (kept across re-renders).
  var expandedIds = {};

  // Channel list browsing state (group filter / paging / selection).
  var curGroup = "__all";
  var curPage = 1;
  var pageSize = 10;
  var editCid = null;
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
  // the /api/diag channel tag on each active multicast group.
  function sessionInfo(chId) {
    var st = (diag && diag.streaming && diag.streaming.channels) || [];
    var hits = st.filter(function (sg) {
      return sg.channel && sg.channel.id === chId && (sg.subscribers || []).length > 0;
    });
    if (!hits.length) return "";
    var parts = hits.map(function (sg) {
      var subs = (sg.subscribers || []).map(function (s) {
        return '<span style="color:#7dd3fc;font-family:ui-monospace,Menlo,Consolas,monospace">' +
          esc(s.peer) + "</span> (" + fmtDur(s.connected_secs) + ")";
      });
      return esc(sg.multicast_ip) + ":" + sg.port +
        " · " + (sg.lifecycle === "active" ? "播放中" : sg.lifecycle) +
        " · " + subs.join(", ");
    });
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

  function openMeta(c) {
    editCid = c.id;
    $("mName").value = c.name || "";
    $("mGroup").value = c.group || "";
    $("mLogo").value = c.logo || "";
    $("mTvgId").value = c.tvg_id || "";
    var urls = (c.sources || []).map(function (s) { return s.url || ""; });
    $("mSources").value = urls.join("\n");
    $("metaModal").style.display = "flex";
  }
  function closeMeta() {
    $("metaModal").style.display = "none";
    editCid = null;
  }
  function saveMeta() {
    var name = ($("mName").value || "").trim();
    if (!name) { alert("频道名称不能为空"); return; }
    var sources = $("mSources").value.split(/\r?\n/)
      .map(function (s) { return s.trim(); })
      .filter(function (s) { return s.length > 0; });
    if (!sources.length) { alert("源地址至少需要一行"); return; }
    var btn = $("mSave");
    btn.disabled = true;
    fetch("/api/channels/" + editCid + "/meta", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: name,
        group: $("mGroup").value.trim(),
        logo: $("mLogo").value.trim(),
        tvg_id: $("mTvgId").value.trim(),
        sources: sources,
      }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        closeMeta();
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("保存失败: " + e.message); })
      .finally(function () { btn.disabled = false; });
  }

  // Remove one source from a channel (channel metadata PATCH). DB play-status
  // for the channel is cleared server-side so indices stay meaningful.
  function removeSourceFrom(c, idx) {
    var srcs = (c.sources || []).slice();
    if (idx < 0 || idx >= srcs.length) return;
    if (srcs.length <= 1) { alert("频道至少需要一个源"); return; }
    if (!confirm("从频道「" + c.name + "」移除源 #" + (idx + 1) + "？\n" + srcs[idx].url)) return;
    var urls = srcs.map(function (s) { return s.url; });
    urls.splice(idx, 1);
    fetch("/api/channels/" + c.id + "/meta", {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: c.name || "",
        group: (c.group != null ? c.group : "") || "",
        logo: (c.logo != null ? c.logo : "") || "",
        tvg_id: (c.tvg_id != null ? c.tvg_id : "") || "",
        sources: urls,
      }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "移除失败");
        loadDiag(function () { renderChannels(); });
      })
      .catch(function (e) { alert("移除失败: " + e.message); });
  }

  function renderChannels() {
    var body = $("chBody");
    body.innerHTML = "";
    var list = (diag && diag.channels) || [];
    buildGroupOptions(list);

    var q = ($("chSearch").value || "").trim().toLowerCase();
    var base = q
      ? list.filter(function (c) { return String(c.name).toLowerCase().indexOf(q) >= 0; })
      : list.slice();
    if (curGroup === "__none") {
      base = base.filter(function (c) { return !c.group; });
    } else if (curGroup !== "__all") {
      base = base.filter(function (c) { return c.group === curGroup; });
    }
    $("chEmpty").style.display = list.length ? "none" : "block";

    if (!base.length) {
      body.innerHTML = '<div class="empty">' +
        (list.length ? "该分组下无匹配频道" : "暂无频道 —— 请先到「M3U 导入」导入列表") + "</div>";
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
      var isExpanded = !!expandedIds[c.id];

      var box = document.createElement("div");
      box.className = "panel";
      box.style.marginBottom = "10px";

      var head = document.createElement("div");
      head.style.padding = "0";
      head.innerHTML =
        '<div class="chan-row-main">' +
        '<label class="chk" title="选择" style="display:inline-flex;align-items:center;margin-right:2px">' +
        '<input type="checkbox" class="chkSel" data-id="' + c.id + '" style="width:15px;height:15px"></label>' +
        logoHtml(c.name, c.logo) +
        '<div class="chan-info">' +
        '<div class="chan-name-row">' +
        '<span class="name">' + esc(c.name) + "</span>" +
        (c.group ? '<span class="grp-badge">[' + esc(c.group) + "]</span>" : "") +
        cbBadge +
        "</div>" +
        '<div class="chan-meta"><span class="id">#' + (c.id != null ? c.id : "-") + " · " + srcs.length + " 个源</span></div>" +
        "</div>" +
        "</div>" +
        '<div class="chan-ops">' +
        '<button class="btn-play" type="button" data-id="' + c.id + '">▶ 播放</button>' +
        '<button class="btnEdit" type="button">编辑</button>' +
        '<button class="btnSwitch" type="button">切换源</button>' +
        '<button class="btnDelete danger" type="button">删除</button>' +
        "</div>";
      box.appendChild(head);
      var ck = head.querySelector(".chkSel");
      if (ck) ck.checked = !!sel[c.id];

      // Source table: only the current (active) source row is visible by
      // default; the rest stay folded behind an expand button.
      var tbl = document.createElement("table");
      var html = "<tr><th>源</th><th>健康</th><th>地址</th></tr>";
      srcs.forEach(function (s, i) {
        var active = i === activeIdx;
        var show = srcs.length <= 1 || isExpanded || i === activeIdx;
        var akey = srcAddr(s.url);
        var watch = akey && online[akey]
          ? ' <span class="badge b-green">观看 ' + online[akey] + "</span>"
          : "";
        html += '<tr data-src="' + i + '"' +
          (s.play_status && s.play_status.ok === false ? ' class="src-fail"' : "") +
          ' style="display:' + (show ? "" : "none") + '">' +
          "<td>" + (active ? '<span class="badge b-blue">当前源 ' + (i + 1) + "</span>" : "源 " + (i + 1)) + watch + "</td>" +
          "<td>" + healthBadge(s.health) + " " + playBadge(s.play_status) +
            liveBadge(akey) + dataHistBadge(s.data_status) + "</td>" +
          '<td class="src-col"><span class="src-url">' + esc(s.url || "") + "</span>" +
          (srcs.length > 1
            ? ' <button class="rm-src" data-idx="' + i + '" type="button" title="从该频道移除本源">✕ 删源</button>'
            : "") +
          "</td></tr>";
      });
      if (srcs.length > 1) {
        html += '<tr><td colspan="3" style="text-align:right">' +
          '<button class="btnExpand" type="button">' +
          (isExpanded ? "收起其他源" : "展开全部 " + srcs.length + " 个源") +
          "</button></td></tr>";
      }
      tbl.innerHTML = html;
      box.appendChild(tbl);
      var sess = sessionInfo(c.id);
      if (sess) {
        var sdiv = document.createElement("div");
        sdiv.className = "counters";
        sdiv.style.cssText = "border-top:none;padding:2px 16px 10px;font-size:12px;";
        sdiv.innerHTML = sess;
        box.appendChild(sdiv);
      }
      body.appendChild(box);

      head.querySelector(".btnEdit").addEventListener("click", function () {
        openMeta(c);
      });
      head.querySelector(".btnSwitch").addEventListener("click", function () {
        switchSource(c.id, head.querySelector(".btnSwitch"));
      });
      head.querySelector(".btnDelete").addEventListener("click", function () {
        if (confirm("确定删除频道「" + c.name + "」？该操作会同时清除内存与数据库记录。")) {
          deleteChannel(c.id, head.querySelector(".btnDelete"));
        }
      });
      // Play is handled by ONE delegated pointerdown/click pair on #chBody
      // (registered once below) so an open is not lost when a diag-triggered
      // rebuild replaces this row between mousedown and mouseup.

      var expBtn = tbl.querySelector(".btnExpand");
      if (expBtn) {
        expBtn.addEventListener("click", function () {
          expandedIds[c.id] = !expandedIds[c.id];
          tbl.querySelectorAll("tr[data-src]").forEach(function (tr) {
            var idx = parseInt(tr.getAttribute("data-src"), 10);
            tr.style.display = expandedIds[c.id] || idx === activeIdx ? "" : "none";
          });
          expBtn.textContent = expandedIds[c.id]
            ? "收起其他源"
            : "展开全部 " + srcs.length + " 个源";
        });
      }

      // Row-level "删除此源" (keeps the channel, removes one source).
      tbl.addEventListener("click", function (ev) {
        var t = ev.target;
        while (t && t !== tbl && !(t.classList && t.classList.contains("rm-src"))) {
          t = t.parentNode;
        }
        if (!t || t === tbl) return;
        var idx = parseInt(t.getAttribute("data-idx"), 10);
        if (!isNaN(idx)) removeSourceFrom(c, idx);
      });
    });
    syncSelUI();
  }

  function syncSelUI() {
    var n = Object.keys(sel).length;
    $("selInfo").textContent = n ? "已选 " + n + " 个频道" : "";
    $("bulkDel").style.display = n ? "inline-block" : "none";
    var pageOk = curPageIds.length > 0 && curPageIds.every(function (id) { return !!sel[id]; });
    $("selAll").checked = pageOk;
  }

  function bulkDelete() {
    var ids = Object.keys(sel);
    if (!ids.length) return;
    if (!confirm("确定删除选中的 " + ids.length + " 个频道？该操作会同时清除内存与数据库记录。")) return;
    var btn = $("bulkDel");
    btn.disabled = true;
    var i = 0;
    function nextDel() {
      if (i >= ids.length) {
        sel = {};
        btn.disabled = false;
        loadDiag(function () { renderChannels(); });
        return;
      }
      var id = ids[i];
      i += 1;
      fetch("/api/channels/" + id, { method: "DELETE" })
        .then(function (r) { return r.json(); })
        .then(function () { nextDel(); })
        .catch(function () { nextDel(); });
    }
    nextDel();
  }

  function setBusy(btn, busy) {
    if (!btn) return;
    btn.disabled = !!busy;
    if (busy) { btn._txt = btn.textContent; btn.textContent = "处理中…"; }
    else if (btn._txt) { btn.textContent = btn._txt; }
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
  $("pgPrev").addEventListener("click", function () {
    if (curPage > 1) { curPage -= 1; renderChannels(); }
  });
  $("pgNext").addEventListener("click", function () {
    curPage += 1;
    renderChannels();
  });
  $("mCancel").addEventListener("click", closeMeta);
  $("metaModal").addEventListener("click", function (ev) {
    if (ev.target === $("metaModal")) closeMeta();
  });
  $("mSave").addEventListener("click", saveMeta);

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
  $("pageSel").addEventListener("change", function () {
    pageSize = parseInt(this.value, 10) || 100;
    curPage = 1;
    if (diag) renderChannels();
  });
  $("pageSel").value = String(pageSize);

  // ---------- settings ----------
  function renderConfigSummary(cfg) {
    var el = $("cfgBody");
    var out = [];
    function pushObj(name, o) {
      if (!o) return;
      var keys = Object.keys(o).filter(function (k) {
        return k !== "wired" && k !== "parsed_only" && k !== "deprecated";
      });
      out.push("[" + name + "]");
      keys.forEach(function (k) {
        var v = o[k];
        var s;
        if (v && typeof v === "object" && !Array.isArray(v)) {
          s = "  " + k + " = { " + Object.keys(v).map(function (kk) {
            return kk + "=" + JSON.stringify(v[kk]);
          }).join(", ") + " }";
        } else {
          s = "  " + k + " = " + JSON.stringify(v);
        }
        out.push(s);
      });
      if (Array.isArray(o.parsed_only) && o.parsed_only.length) {
        out.push("  (仅解析未接线: " + o.parsed_only.join(", ") + ")");
      }
      if (Array.isArray(o.deprecated) && o.deprecated.length) {
        out.push("  (deprecated: " + o.deprecated.join(", ") + ")");
      }
    }
    ["server", "server_security", "network", "network_igmp", "splice", "qos",
     "timeshift", "failover", "failover_watchdog", "database", "epg", "logging"
    ].forEach(function (n) { pushObj(n, cfg[n]); });
    el.textContent = out.join("\n");
  }

  // Effective-config summary preview modal: opened from 配置文件管理 → 预览配置.
  // Data is fetched fresh on every open (进程启动加载的 config.toml，只读).
  function refreshConfigPreview() {
    var body = $("cfgBody");
    $("cfgHint").textContent = "加载中…";
    fetch("/api/config", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        renderConfigSummary(j.data || {});
        $("cfgHint").textContent = "来自 /api/config";
      })
      .catch(function () {
        $("cfgHint").textContent = "读取失败";
        body.textContent = "无法获取配置摘要（/api/config 不可用）";
      });
  }

  function openConfigPreview() {
    var modal = $("cfgModal");
    if (!modal) return;
    modal.style.display = "flex";
    $("cfgBody").textContent = "正在读取配置摘要…";
    refreshConfigPreview();
  }

  function closeConfigPreview() {
    var modal = $("cfgModal");
    if (modal) modal.style.display = "none";
  }

  function loadSettingsUI() {
    fetch("/api/settings", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        var d = j.data || {};
        $("setPolicy").checked = !!d.source_policy_enabled;
        $("setGroup").checked = !!d.import_group_enabled;
        $("setFollow").checked = !!d.source_follow_enabled;
        var w = d.watchdog || {};
        $("wdPoll").value = w.poll_interval_ms != null ? w.poll_interval_ms : 2000;
        $("wdPolls").value = w.no_data_polls != null ? w.no_data_polls : 3;
        $("wdCool").value = w.switch_cooldown_ms != null ? w.switch_cooldown_ms : 30000;
        var fo = d.failover || {};
        $("fbSwitch").value = fo.switch_cooldown_ms != null ? fo.switch_cooldown_ms : 200;
        $("fbMaxFail").value = fo.circuit_breaker_max_failures != null ? fo.circuit_breaker_max_failures : 3;
        $("fbCoolSec").value = fo.circuit_breaker_cooldown_secs != null ? fo.circuit_breaker_cooldown_secs : 300;
        $("logLevel").value = (d.logging && d.logging.level) || "info";
        $("setHint").textContent = "设置来自引擎";
      })
      .catch(function () { $("setHint").textContent = "读取失败"; });
    // Effective (startup) server/network values for the editor hint line.
    // The full effective-config summary lives behind the 预览配置 modal
    // (openConfigPreview / refreshConfigPreview above).
    fetch("/api/config", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error("bad payload");
        var d = j.data || {};
        var sv = d.server || {}, nw = d.network || {};
        var eff = "当前生效（启动时）：" + sv.bind_address + ":" + sv.port +
          " · TTL " + nw.multicast_ttl +
          " · recv " + nw.multicast_recv_buffer_mb + "MB" +
          " · leave " + nw.igmp_leave_delay_ms + "ms" +
          " · iface " + (nw.multicast_interface || "默认");
        $("netEffective").textContent = eff;
      })
      .catch(function () { $("netEffective").textContent = "无法获取当前生效值"; });
    // Server/network structured editor seed (from the on-disk file).
    loadNetFields();
    // Host interface list for the multicast-interface picker.
    loadNetIfaces();
    // Config file management panel data.
    loadConfigFileUI();
  }

  function saveSetting(key, checked) {
    var body = {};
    body[key] = checked;
    var el = $("setResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var d = j.data || {};
        $("setPolicy").checked = !!d.source_policy_enabled;
        $("setGroup").checked = !!d.import_group_enabled;
        $("setFollow").checked = !!d.source_follow_enabled;
        el.textContent = "已保存：同频道源准入 " + (d.source_policy_enabled ? "开启" : "关闭") +
          " · 导入同名聚合 " + (d.import_group_enabled ? "开启" : "关闭") +
          " · 播放器切源跟随 " + (d.source_follow_enabled ? "开启" : "关闭");
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  function saveWatchdog() {
    var poll = parseInt($("wdPoll").value, 10);
    var polls = parseInt($("wdPolls").value, 10);
    var cool = parseInt($("wdCool").value, 10);
    if (isNaN(poll) || poll < 100) { alert("轮询间隔需 ≥ 100ms"); return; }
    if (isNaN(polls) || polls < 1 || polls > 100) { alert("无数据判定轮数需在 1–100"); return; }
    if (isNaN(cool) || cool < 1000) { alert("自动切源冷却需 ≥ 1000ms"); return; }
    var el = $("wdResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ watchdog: { poll_interval_ms: poll, no_data_polls: polls, switch_cooldown_ms: cool } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var w = (j.data || {}).watchdog || {};
        $("wdPoll").value = w.poll_interval_ms;
        $("wdPolls").value = w.no_data_polls;
        $("wdCool").value = w.switch_cooldown_ms;
        el.textContent = "已保存（即时生效；重启后恢复 config.toml 的 [failover.watchdog] 值）：轮询 " +
          w.poll_interval_ms + "ms · 连续 " + w.no_data_polls + " 轮判定 · 冷却 " + w.switch_cooldown_ms + "ms";
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  function saveFailover() {
    var sw = parseInt($("fbSwitch").value, 10);
    var mf = parseInt($("fbMaxFail").value, 10);
    var cs = parseInt($("fbCoolSec").value, 10);
    if (isNaN(sw) || sw < 100 || sw > 3600000) { alert("切源防抖需在 100–3600000ms"); return; }
    if (isNaN(mf) || mf < 1 || mf > 100) { alert("熔断最大失败次数需在 1–100"); return; }
    if (isNaN(cs) || cs < 1 || cs > 86400) { alert("熔断冷却需在 1–86400 秒"); return; }
    var el = $("fbResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ failover: { switch_cooldown_ms: sw, circuit_breaker_max_failures: mf, circuit_breaker_cooldown_secs: cs } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var fo = (j.data || {}).failover || {};
        $("fbSwitch").value = fo.switch_cooldown_ms;
        $("fbMaxFail").value = fo.circuit_breaker_max_failures;
        $("fbCoolSec").value = fo.circuit_breaker_cooldown_secs;
        el.textContent = "已保存（即时生效，含已注册频道；重启后恢复 config.toml 的 [failover] 值）：防抖 " +
          fo.switch_cooldown_ms + "ms · 熔断 " + fo.circuit_breaker_max_failures + " 次 / 冷却 " +
          fo.circuit_breaker_cooldown_secs + "s";
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  function saveLogLevel(level) {
    var el = $("setResult");
    el.className = "result ok";
    el.textContent = "保存中…";
    fetch("/api/settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ logging: { level: level } }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var lv = ((j.data || {}).logging || {}).level;
        $("logLevel").value = lv || "info";
        el.textContent = "日志级别已切换为 " + lv + "（即时生效；重启后恢复 config.toml / RUST_LOG）";
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  // ---------- server/network structured editor (writes config.toml) ----------
  // Multicast-interface picker: native <select> over GET /api/network/interfaces.
  // A native select lists every host interface on click — a datalist only
  // suggested matches after typing, which hid all but the pre-filled value.
  var netIfaceVal = ""; // last known configured/selected value ('' = keep file)

  function ensureNetIfaceOption(name) {
    if (!name) return;
    var sel = $("netIface");
    for (var i = 0; i < sel.options.length; i++) {
      if (sel.options[i].value === name) return;
    }
    // Keep a value from the config file selectable even when it is not in the
    // current enumeration (hotplug / stale file); the backend re-validates.
    var o = document.createElement("option");
    o.value = name;
    o.textContent = name + "（不在当前列表，保存时后端校验）";
    sel.appendChild(o);
  }

  function netIfaceSet(v) {
    netIfaceVal = v || "";
    ensureNetIfaceOption(netIfaceVal);
    $("netIface").value = netIfaceVal;
  }

  function loadNetIfaces() {
    var hint = $("netIfaceHint");
    fetch("/api/network/interfaces", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        var sel = $("netIface");
        var list = d.interfaces || [];
        // Keep the first placeholder option; drop previously filled entries.
        while (sel.options.length > 1) sel.remove(sel.options.length - 1);
        list.forEach(function (i) {
          var o = document.createElement("option");
          o.value = i.name;
          o.textContent = i.name + " — " + (i.up ? "up" : "down") +
            (i.loopback ? " · loopback" : (i.multicast ? " · mcast" : "")) +
            " · " + (i.kind || "?");
          sel.appendChild(o);
        });
        if (d.platform === "linux") {
          hint.textContent = list.length
            ? list.length + " 个接口可下拉（up/mcast/类型提示）；留空=不修改"
            : "未发现接口（/sys/class/net 不可读？可留空不修改）";
        } else {
          hint.textContent = "接口枚举不可用（非 Linux）：仅“（默认 / 不修改）”，可直接在配置文件管理中编辑";
        }
        // Restore the configured/selected value after repopulating.
        netIfaceSet(netIfaceVal);
      })
      .catch(function () {
        hint.textContent = "接口列表不可用（可留空不修改，或直接在配置文件管理中编辑）";
      });
  }

  function loadNetFields() {
    fetch("/api/config/file/fields", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        var sv = d.server || {}, nw = d.network || {};
        $("netBind").value = sv.bind_address != null ? sv.bind_address : "";
        $("netPort").value = sv.port != null ? sv.port : "";
        $("netTtl").value = nw.multicast_ttl != null ? nw.multicast_ttl : "";
        $("netRcv").value = nw.multicast_recv_buffer_mb != null ? nw.multicast_recv_buffer_mb : "";
        netIfaceSet(nw.multicast_interface || "");
        $("netLeave").value = nw.igmp_leave_delay_ms != null ? nw.igmp_leave_delay_ms : "";
        $("netMaxCh").value = nw.max_channels != null ? nw.max_channels : "";
        $("netMaxSub").value = nw.max_subscriptions != null ? nw.max_subscriptions : "";
        var note = $("netResult");
        note.className = "result ok";
        note.textContent = "表单预填自磁盘配置（" + (d.source === "default" ? "文件不存在，显示引擎默认值；保存将新建" : "config.toml") + "）。";
      })
      .catch(function (e) {
        var el = $("netResult");
        el.className = "result err";
        el.textContent = "读取字段失败：" + e.message;
      });
  }

  function saveNetFields() {
    var el = $("netResult");
    var fields = { server: {}, network: {} };
    function num(id, dst, key) {
      var v = $(id).value.trim();
      if (v !== "") {
        var n = Number(v);
        if (isNaN(n)) { alert("字段 " + key + " 必须是数字"); return false; }
        dst[key] = n;
      }
      return true;
    }
    var b = $("netBind").value.trim();
    if (b !== "") fields.server.bind_address = b;
    if (!num("netPort", fields.server, "port")) return;
    if (!num("netTtl", fields.network, "multicast_ttl")) return;
    if (!num("netRcv", fields.network, "multicast_recv_buffer_mb")) return;
    if (!num("netLeave", fields.network, "igmp_leave_delay_ms")) return;
    var iface = $("netIface").value.trim();
    if (iface !== "") {
      // Options come from the live enumeration; an entry carrying the
      // "不在当前列表" marker is a config value kept from the file for
      // round-tripping — the backend re-validates existence before saving.
      var opt = $("netIface").querySelector('option[value="' + iface + '"]');
      if (opt && opt.textContent.indexOf("不在当前列表") >= 0) {
        el.className = "result ok";
        el.textContent = "接口 \"" + iface + "\" 不在本机接口列表里，保存时后端会再次校验存在性…";
      }
      fields.network.multicast_interface = iface;
    }
    if (!num("netMaxCh", fields.network, "max_channels")) return;
    if (!num("netMaxSub", fields.network, "max_subscriptions")) return;
    var payload = { fields: fields };
    el.className = "result ok";
    el.textContent = "校验并保存中…";
    fetch("/api/config/file/fields", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        var d = j.data || {};
        el.className = "result ok";
        el.textContent = "已保存（更新：" + (d.fields_updated || []).join("、") +
          " · 备份：" + (d.backup || "无") + "）。请重启进程后生效。";
        loadNetFields();
      })
      .catch(function (e) { el.className = "result err"; el.textContent = "保存失败：" + e.message; });
  }

  // ---------- config file management ----------
  function cfMsg(ok, text) {
    var el = $("cfResult");
    el.className = "result " + (ok ? "ok" : "err");
    el.textContent = text;
  }

  function refreshBackupSelect(list) {
    var sel = $("cfBakSel");
    sel.innerHTML = "";
    (list || []).forEach(function (b) {
      var o = document.createElement("option");
      o.value = b.name;
      o.textContent = b.name;
      sel.appendChild(o);
    });
    if (!list || !list.length) {
      var o = document.createElement("option");
      o.value = "";
      o.textContent = "（无备份）";
      sel.appendChild(o);
    }
  }

  function loadConfigFileUI() {
    fetch("/api/config/file", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "读取失败");
        var d = j.data || {};
        $("cfMeta").textContent = (d.exists
          ? "路径：" + d.path + " · " + (d.size || 0) + " B"
          : "路径：" + d.path + " · 文件不存在（可保存新建）");
        $("cfContent").value = d.content || "";
      })
      .catch(function (e) { $("cfMeta").textContent = "读取配置失败：" + e.message; });
    fetch("/api/config/file/backups", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (j) { refreshBackupSelect(j && j.data && j.data.backups); })
      .catch(function () { refreshBackupSelect([]); });
  }

  function saveConfigFile() {
    var content = $("cfContent").value;
    cfMsg(true, "校验并保存中…");
    fetch("/api/config/file", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ content: content }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "保存失败");
        cfMsg(true, "已保存（备份：" + (j.data.backup || "无") + "）。请重启进程后生效。");
        loadConfigFileUI();
      })
      .catch(function (e) { cfMsg(false, "保存失败：" + e.message); });
  }

  function downloadConfig() {
    var content = $("cfContent").value || "";
    var blob = new Blob([content], { type: "text/plain;charset=utf-8" });
    var a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = "config.toml";
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    setTimeout(function () { URL.revokeObjectURL(a.href); }, 1000);
  }

  function restoreBackup() {
    var name = $("cfBakSel").value;
    if (!name) { alert("没有可恢复的备份"); return; }
    if (!confirm("用备份「" + name + "」覆盖当前 config.toml？")) return;
    cfMsg(true, "恢复中…");
    fetch("/api/config/file/restore", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ name: name }),
    })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "恢复失败");
        cfMsg(true, "已恢复备份。请重启进程后生效。");
        loadConfigFileUI();
      })
      .catch(function (e) { cfMsg(false, "恢复失败：" + e.message); });
  }

  function resetDefaultConfig() {
    if (!confirm("将 config.toml 重置为示例默认模板（当前内容会先备份）？")) return;
    cfMsg(true, "恢复默认中…");
    fetch("/api/config/file/default", { method: "POST" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (!j || j.success !== true) throw new Error((j && j.error) || "操作失败");
        cfMsg(true, "已恢复默认模板（备份：" + (j.data.backup || "无") + "）。请重启进程后生效。");
        loadConfigFileUI();
      })
      .catch(function (e) { cfMsg(false, "操作失败：" + e.message); });
  }

  $("setPolicy").addEventListener("change", function () {
    saveSetting("source_policy_enabled", this.checked);
  });
  $("setGroup").addEventListener("change", function () {
    saveSetting("import_group_enabled", this.checked);
  });
  $("setFollow").addEventListener("change", function () {
    saveSetting("source_follow_enabled", this.checked);
  });
  $("wdSave").addEventListener("click", saveWatchdog);
  $("fbSave").addEventListener("click", saveFailover);
  $("netSave").addEventListener("click", saveNetFields);
  $("logLevel").addEventListener("change", function () {
    saveLogLevel(this.value);
  });
  $("cfSave").addEventListener("click", saveConfigFile);
  $("cfDownload").addEventListener("click", downloadConfig);
  $("cfRestore").addEventListener("click", restoreBackup);
  $("cfDefault").addEventListener("click", resetDefaultConfig);
  $("cfgPreview").addEventListener("click", openConfigPreview);
  $("cfgRefresh").addEventListener("click", refreshConfigPreview);
  $("cfgClose").addEventListener("click", closeConfigPreview);
  $("cfgModal").addEventListener("click", function (ev) {
    if (ev.target === $("cfgModal")) closeConfigPreview();
  });

  // ---------- import ----------
  function showResult(j) {
    var el = $("impResult");
    if (!j || j.success !== true) {
      el.className = "result err";
      el.textContent = "导入失败：" + ((j && j.error) || (j && j.data && j.data.error) || "未知错误");
      return;
    }
    var d = j.data || {};
    var lines = [];
    lines.push("导入完成：新增逻辑频道 " + (d.channels_imported != null ? d.channels_imported : d.imported) + " 个，共合并 URL " + (d.total_urls != null ? d.total_urls : d.total) + " 条");
    lines.push("其中多源频道（同名多 URL 聚合）：" + (d.multi_source_channels != null ? d.multi_source_channels : 0) + " 个");
    if (d.errors && d.errors.length) {
      lines.push("错误 " + d.errors.length + " 条：" + d.errors.join("；"));
    }
    el.className = "result ok";
    el.innerHTML = lines.map(function (l) { return "<div>" + esc(l) + "</div>"; }).join("");
    loadDiag(function () { renderChannels(); });
  }

  function postImportContent(content) {
    var btn = $("impContentBtn");
    setBusy(btn, true);
    fetch("/api/import/m3u", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ content: content }),
    })
      .then(function (r) { return r.json(); })
      .then(showResult)
      .catch(function (e) { var el = $("impResult"); el.className = "result err"; el.textContent = "请求失败: " + e.message; })
      .finally(function () { setBusy(btn, false); });
  }

  function importFromUrl() {
    var url = ($("impUrl").value || "").trim();
    if (!url) { alert("请输入 M3U URL"); return; }
    var btn = $("impUrlBtn");
    setBusy(btn, true);
    fetch("/api/import/m3u/url?url=" + encodeURIComponent(url))
      .then(function (r) { return r.json(); })
      .then(showResult)
      .catch(function (e) { var el = $("impResult"); el.className = "result err"; el.textContent = "请求失败: " + e.message; })
      .finally(function () { setBusy(btn, false); });
  }

  $("impContentBtn").addEventListener("click", function () {
    var c = ($("impContent").value || "").trim();
    if (!c) { alert("请先粘贴 M3U 内容"); return; }
    postImportContent(c);
  });
  $("impUrlBtn").addEventListener("click", importFromUrl);

  // ---------- refresh loop ----------
  $("refreshBtn").addEventListener("click", function () { loadDiag(function () { renderChannels(); }); });

  // Refresh interval picker (0.5/1/2/3/5/10 s), remembered in localStorage.
  var REFRESH_KEY = "omniiptv_console_refresh_sec";
  var REFRESH_ALLOWED = { "0.5": 1, "1": 1, "2": 1, "3": 1, "5": 1, "10": 1 };
  function applyRefreshInterval(sec) {
    if (timer) clearInterval(timer);
    timer = setInterval(function () {
      loadDiag(function () { renderChannels(); }); // keep live badges fresh
    }, Math.round(parseFloat(sec) * 1000));
  }
  function initRefreshSelect() {
    var saved = localStorage.getItem(REFRESH_KEY);
    var val = (saved && REFRESH_ALLOWED[saved]) ? saved : "3";
    $("refreshSel").value = val;
    $("refreshSel").addEventListener("change", function () {
      localStorage.setItem(REFRESH_KEY, this.value);
      applyRefreshInterval(this.value);
    });
    applyRefreshInterval(val);
  }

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
      // Active multicast source: play through the DB-driven /stream/:id route
      // (axum hyper stream). This is the browser-proven console-player path —
      // front /rtp/<ip:port> serves raw close-delimited TS that curl/VLC
      // consume but some browser/MediaSource stacks reject with 404, so the
      // console player regressed when multicast moved to /rtp (4388087).
      // Trade-off: /stream/:id joins its own socket inside axum and is not
      // registered in the front-server ChannelRegistry, so console test plays
      // do not appear on /status (see 4388087 for the opposite trade-off).
      if (idx === (c.active_source != null ? c.active_source : 0)) {
        return base + "/stream/" + c.id;
      }
      // Backup multicast source: keep the front server /rtp/<ip:port> path —
      // policy 302-redirects to the active group (or promotes it in follow
      // mode), and unmanaged groups are joined directly.
      var addr = src.replace(/^rtp:\/\//i, "").replace(/^[^@]*@/, "");
      return base + "/rtp/" + addr;
    }
    if (/^rtsp:\/\//i.test(src)) {
      return base + "/rtsp/" + src.replace(/^rtsp:\/\//i, "");
    }
    if (/^https:\/\//i.test(src)) {
      // No engine TLS proxy exists; play HTTPS media feeds directly.
      return src;
    }
    if (/^http:\/\//i.test(src)) {
      // Same-origin HTTP sources are browser-playable as-is (e.g. another
      // engine's /rtp/ or /stream/ on this box). Playing them directly avoids
      // the redundant double-hop URL seen before:
      //   http://HOST:PORT/http/HOST:PORT/rtp/239.77.0.86:5146
      // (that wrapper re-routed the stream through this engine and could even
      // self-connect when the source pointed back at the console origin).
      try {
        if (new URL(src).origin === window.location.origin) return src;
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

  // ---------- refresh loop ----------
  initRefreshSelect();
  loadDiag();
})();
</script>
</body>
</html>
"##;
