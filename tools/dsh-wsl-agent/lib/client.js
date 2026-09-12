// ---------------------------------------------------------------------------
// dsh-wsl-agent —— 客户端半（浏览器）。
//
// 手写 lazy-CJS bundle，**无需打包器**：协议就是 window.__ModuleLoader__.load，
// 参照 @liustack/modlens/dsh/client.js 的做法。只 require 平台基线模块
// （react 等由 shell 的 staticModules 提供，不必声明 external）。
//
// 左栏入口与主面板是**成对**的：sidebar.panellist 的 id 必须等于 main 的 key，
// 否则点击会让 layout 抛错（ui-layout/lib/client.js:515 会校验 key 存在）。
// ---------------------------------------------------------------------------
window.__ModuleLoader__.load({
  id: 'dsh-wsl-agent',
  factory: (require) => {
    var module = { exports: {} };
    var exports = module.exports;

    const React = require('react');
    let primitives = null;
    try { primitives = require('@deepseek-ai/dsh-client-ui-primitives'); } catch (e) { primitives = null; }

    const PANEL_ID = 'wsl-agent';
    const API = '/wsl-agent';

    function SidebarIcon(props) {
      const size = props.size || 16;
      const opacity = props.active ? 1 : 0.72;
      const Icon = primitives && primitives.IconGaugeOutline16;
      if (Icon) return React.createElement(Icon, { width: size, height: size, style: { opacity } });
      // 兜底：拿不到内置图标时也不要把侧栏画成空的
      return React.createElement('svg', { width: size, height: size, viewBox: '0 0 16 16', style: { opacity } },
        React.createElement('rect', { x: 1.5, y: 2.5, width: 13, height: 11, rx: 2, fill: 'none', stroke: 'currentColor', strokeWidth: 1.4 }),
        React.createElement('path', { d: 'M4.5 6.5h7M4.5 9.5h4', stroke: 'currentColor', strokeWidth: 1.4, fill: 'none' }));
    }

    const dot = (on) => React.createElement('span', {
      style: { display: 'inline-block', width: 8, height: 8, borderRadius: 4, marginRight: 6,
        background: on ? '#4ade80' : '#64748b', boxShadow: on ? '0 0 6px #4ade80' : 'none' },
    });
    const btn = (label, onClick, disabled) => React.createElement('button', {
      type: 'button', onClick, disabled,
      style: { background: '#1e293b', color: '#e2e8f0', border: '1px solid #334155', borderRadius: 6,
        padding: '4px 10px', marginRight: 6, cursor: disabled ? 'not-allowed' : 'pointer', opacity: disabled ? 0.5 : 1 },
    }, label);
    // 锁里存的是 UTC（toISOString），直接显示会与本地时间差时区，必须本地化
    const fmtTime = (v) => { try { return v ? new Date(v).toLocaleString() : ''; } catch (e) { return String(v || ''); } };
    // 每种触发方式对应的说明（下拉一改，下面这行就跟着换）
    const TRIGGER_HELP = {
      push: 'push 成功后自动跑一轮（门禁 sync → check → test，勾了架构才出包）。想推之前先验：先点「本地门禁」。',
      commit: '本地一 commit 就自动跑一轮（只改文件不算），能在推之前发现问题；push 后不会重复跑。',
      manual: '什么都不自动触发。要跑就点「本地门禁」「cargo check」或任务区的 build。',
    };
    const modeText = (m) => (m === 'commit' ? '本地 commit 后触发' : m === 'manual' ? '仅手动（用本地门禁按钮）' : 'push 后触发');
    // 改动类型（agent 侧按 GitHub CI 当年的 paths-ignore 同一套路径规则判定）
    const KIND_TEXT = { docs: '纯文档·免门禁', tools: '工具改动·免验收', mixed: '文档+代码·需门禁', code: '纯代码·需门禁', unknown: '未知' };
    // 实体机验收：出包成功后由人确认，通过才允许推送（pre-push 钩子读同一个结论）
    const ACC_TEXT = { pending: '待验收（请在实体机上试包）', passed: '已验收（允许推送）', failed: '验收未通过（推送被拦）', none: '无' };
    /** 最新一条有验收结论的归档 —— 归档按时间倒序。 */
    const latestAcceptance = (st) => (st && st.commits ? st.commits.find((c) => c.acceptanceState && c.acceptanceState !== 'none') : null);
    // 门禁链：**用 agent 下发的同一份构造**（st.gate.*），界面说的就是真正会跑的，避免两边漂移。
    // 用 productChain/toolsChain：它把并行扇出标出来了（`… → build amd64 ∥ build mipsel`），
    // 只拼 steps 数组看不出"两个架构会同时跑"。老 agent 没有这俩字段时退回数组拼法。
    const gateChain = (st, kind) => {
      const g = (st && st.gate) || {};
      const toolsLike = kind === 'tools' || kind === 'docs';
      const chain = toolsLike ? g.toolsChain : g.productChain;
      if (chain) return chain;
      const steps = toolsLike ? g.toolsSteps : g.productSteps;
      if (steps && steps.length) return steps.join(' → ');
      if (kind === 'docs') return '（纯文档：跳过门禁）';
      return '—（等 agent 状态）';
    };
    // **必须把出包类型显式写出来**：只显示"附加 xxx"时，"一个架构都没勾"和"没配置"在界面上
    // 长得一模一样，用户看不出这一轮到底会不会 build（反馈原文："要显示对应的 build 类型"）。
    const packText = (arch) => (String(arch || '').trim() ? '出包 ' + arch : '不出包（门禁只到 check/test）');
    /** 门禁设置/运行态的一句话描述。设置与运行中各调一次，好让两者能逐字对比。 */
    const gateText = (on, mode, ref, arch) => (!on ? '关'
      : modeText(mode) + (mode === 'push' && ref ? '（' + ref + '）' : '') + ' · ' + packText(arch));
    // 门禁链的"手拼版"：只在设置页（还没拿到 st.gate）用作预览，口径与 agent 的 gateSteps 保持一致
    const stepsOf = (arch, withTest = true) => ['sync', 'check'].concat(withTest ? ['test'] : [])
      .concat(String(arch || '').split(',').filter(Boolean).map((a) => 'build ' + a)).join(' → ');
    const row = (k, v) => React.createElement('div', { style: { margin: '2px 0' } },
      React.createElement('span', { style: { color: '#94a3b8' } }, k + '：'), String(v));
    // 分组按钮行：标签 + 一行按钮，让面板不像一堆堆在一起的方块
    const btnRow = (label, kids) => React.createElement('div', { style: { marginTop: 10, borderTop: '1px solid #1e293b', paddingTop: 8 } },
      React.createElement('div', { style: { color: '#94a3b8', marginBottom: 4 } }, label),
      React.createElement('div', null, kids));

    function Panel() {
      const [list, setList] = React.useState([]);
      const [sel, setSel] = React.useState('');
      const [st, setSt] = React.useState(null);
      const [busy, setBusy] = React.useState('');
      const [actMsg, setActMsg] = React.useState('');
      const [err, setErr] = React.useState('');
      const selRef = React.useRef('');
      selRef.current = sel;

      const loadList = React.useCallback(async () => {
        try {
          const r = await fetch(API + '/list', { headers: { accept: 'application/json' } });
          const j = await r.json();
          if (!j || !j.ok) throw new Error((j && j.error) || ('HTTP ' + r.status));
          setList(j.workspaces || []);
          setErr('');
          if (!selRef.current && (j.workspaces || [])[0]) setSel(j.workspaces[0].key);
        } catch (e) { setErr(String(e && e.message ? e.message : e)); }
      }, []);

      React.useEffect(() => {
        loadList();
        const t = setInterval(loadList, 4000);
        return () => clearInterval(t);
      }, [loadList]);

      const cur = list.filter((w) => w.key === sel)[0] || null;
      const running = !!(cur && cur.running);

      // 选中工作区在跑时，才去代理取它的状态。
      // ★ **自适应轮询**：空闲 5s 一拍，有任务在跑 2s 一拍 —— 过去固定 2.5s 且不看得不得出结论，
      //   于是"任务一跑起来面板反而更卡"（每次轮询都要 agent 现取状态）。`pulse` 由按钮/操作 +1，
      //   用来在动作后**立刻**刷一次（不必等下一个轮询周期）。
      const [pulse, setPulse] = React.useState(0);
      const stRef = React.useRef(null);
      const refreshNow = React.useCallback(() => setPulse((n) => n + 1), []);
      React.useEffect(() => {
        if (!running || !sel) { setSt(null); stRef.current = null; return undefined; }
        let alive = true;
        let timer = null;
        const tick = async () => {
          try {
            const r = await fetch(API + '/proxy/status?ws=' + encodeURIComponent(sel), { headers: { accept: 'application/json' } });
            if (alive && r.ok) { const j = await r.json(); stRef.current = j; setSt(j); }
          } catch (e) { /* 轮询失败不弹错，下一轮再试 */ }
          if (!alive) return;
          const busyNow = !!(stRef.current && (stRef.current.running || (stRef.current.run && stRef.current.run.state === 'running')));
          timer = setTimeout(tick, busyNow ? 2000 : 5000);
        };
        tick();
        return () => { alive = false; if (timer) clearTimeout(timer); };
      }, [running, sel, pulse]);

      const act = async (verb) => {
        if (!sel) return;
        setBusy('svc:' + verb);
        setActMsg('已下发：' + verb + '（等待服务确认…）'); // ★ 先给反馈，别让按钮看起来没反应
        setErr('');
        try {
          await fetch(API + '/' + verb, {
            method: 'POST', headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ key: sel }),
          });
          await new Promise((r) => setTimeout(r, verb === 'stop' ? 900 : 1200));
          await loadList();
          refreshNow();
          setActMsg('已生效：' + verb);
        } catch (e) { setErr(String(e && e.message ? e.message : e)); } finally { setBusy(''); }
      };

      // 本地门禁/编译：都走宿主反代打到 wsl-agent，**不需要 push**
      const gate = async (action, body) => {
        setBusy(action);
        // ★ 立即反馈：POST 只是"下发"，agent 受理后马上回；真正跑起来靠轮询/面板。
        //   过去这里先 setActMsg('') 再等响应，网络一慢按钮就像没反应（用户明确抱怨过）。
        setActMsg('已下发：' + action + '（等待服务确认…）');
        try {
          const r = await fetch(API + '/proxy/' + action + '?ws=' + encodeURIComponent(sel), { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body || {}) });
          const j = await r.json().catch(() => null);
          // agent 对纯文档提交会**拒跑门禁**并给出 reason（那是设计，不是失败）——
          // 直接显示"下发失败"会让人以为坏了。
          setActMsg(j && j.skipped ? ('已跳过：' + (j.reason || '无需门禁'))
            : j && j.ok ? ('已下发：' + action + ' —— 进度看下面「当前任务」') : ('下发失败：' + ((j && j.error) || r.status)));
          if (j && j.ok) { setPulse((n) => n + 1); loadList(); } // 立刻刷一拍，不必等下一个轮询周期
        } catch (e) { setActMsg('下发失败：' + (e && e.message ? e.message : e)); } finally { setBusy(''); }
      };
      /** 「查看反馈」：把 agent 的反馈队列读成文本显示；顺带一键"已读"。 */
      const showFeedback = async (ack = false) => {
        if (!sel) return;
        setBusy('fb'); setActMsg('读取工作区反馈…');
        try {
          if (ack) await postAct('feedback-ack', { all: true }, '标记已读');
          const r = await fetch(API + '/proxy/feedback?plain=1&ws=' + encodeURIComponent(sel), { headers: { accept: 'text/plain' } });
          setActMsg((await r.text()).slice(0, 4000));
        } catch (e) { setActMsg('读取反馈失败：' + (e && e.message ? e.message : e)); } finally { setBusy(''); }
      };
      /** 通用 POST 动作（绑定/清除/推送都走它）：立即反馈 + 把服务端的原因原样显示。 */
      const postAct = async (action, body, label) => {
        setBusy(action);
        setActMsg('已下发：' + (label || action) + '（等待确认…）');
        try {
          const r = await fetch(API + '/proxy/' + action + '?ws=' + encodeURIComponent(sel),
            { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body || {}) });
          const j = await r.json().catch(() => null);
          const tok = j && j.token ? (j.token.fp ? '（指纹 ' + j.token.fp + '，来源 ' + (j.token.source || '—') + '）' : '') : '';
          setActMsg(j && j.ok ? ('完成：' + (label || action) + tok)
            : ('失败：' + ((j && j.error) || r.status) + (j && j.summary ? '｜' + j.summary : '')));
          setPulse((n) => n + 1);
        } catch (e) { setActMsg('失败：' + (e && e.message ? e.message : e)); } finally { setBusy(''); }
      };
      /** 「测试凭据」：让 agent 现问一次 git 凭据（结果只回指纹/来源/告警）。 */
      const testTok = async () => {
        if (!sel) return;
        setBusy('testtok'); setActMsg('正在探测该仓库的推送凭据…');
        try {
          const r = await fetch(API + '/proxy/tokens?ws=' + encodeURIComponent(sel) + '&force=1', { headers: { accept: 'application/json' } });
          const j = await r.json().catch(() => null);
          const cur = j && j.currentRepo ? (j.tokens || []).find((x) => x.repo === j.currentRepo) : null;
          setActMsg(cur ? ('仓库 ' + cur.repo + '：' + (cur.ok ? '已就绪 · 来源 ' + cur.source + ' · 指纹 ' + cur.fp : '未就绪：' + (cur.warn || '—')))
            : ('探测失败：' + ((j && j.error) || r.status)));
          setPulse((n) => n + 1);
        } catch (e) { setActMsg('探测失败：' + (e && e.message ? e.message : e)); } finally { setBusy(''); }
      };
      /** 「测试 GitHub 通道」：让 agent 现场把三条通道各打一枪、并逐个实测候选镜像节点。
       *  为什么放在插件侧而不是 agent 的页面里：agent 那个页面是**内嵌**的，布局尺寸被
       *  `check-wsl-page.mjs` / `measure-cmt-card.mjs` 钉住，加控件会牵动整块布局；
       *  而这里走反代调 `/net`，token 由宿主注入，浏览器拿不到。 */
      const testNet = async () => {
        if (!sel) return;
        setBusy('net');
        setActMsg('正在实测通道（每条一枪 + 逐个镜像节点，最慢约 20s）…');
        try {
          const r = await fetch(API + '/proxy/net?ws=' + encodeURIComponent(sel) + '&force=1&nodes=1',
            { headers: { accept: 'application/json' } });
          const j = await r.json().catch(() => null);
          setActMsg(j && (j.channels || j.mode) ? netReport(j) : ('测试失败：' + ((j && j.error) || r.status)));
        } catch (e) { setActMsg('测试失败：' + (e && e.message ? e.message : e)); } finally { setBusy(''); }
      };
      const retryLast = () => {
        const a = st && st.lastJob && st.lastJob.action;
        if (!a) { setActMsg('还没有可重试的任务'); return; }
        const b = /^build (\\S+)/.exec(a);
        if (b) return gate('build', { arch: b[1] });
        const bare = a.replace(/^auto\\([^)]*\\)\\s*/, '').replace(/ .*$/, '');
        return gate(bare);
      };
      const openFull = () => window.open(API + '/proxy/?ws=' + encodeURIComponent(sel), '_blank', 'noopener');

      return React.createElement('div', { style: { padding: 16, font: '13px/1.6 ui-monospace,Consolas,monospace', color: '#e2e8f0', height: '100%', overflow: 'auto' } },
        React.createElement('h2', { style: { margin: '0 0 4px' } }, 'WSL 构建门禁'),
        React.createElement('div', { style: { color: '#94a3b8', marginBottom: 12 } },
          '每个工作区一份常驻服务，由 DSH 主进程托管（不随对话结束而消失）。'),

        err ? React.createElement('div', { style: { background: '#7f1d1d', padding: '6px 10px', borderRadius: 6, marginBottom: 12 } }, err) : null,

        React.createElement('div', { style: { display: 'flex', gap: 8, marginBottom: 12, flexWrap: 'wrap' } },
          list.map((w) => React.createElement('button', {
            key: w.key, type: 'button', onClick: () => setSel(w.key),
            style: { background: w.key === sel ? '#1d3055' : '#0f1c31', color: '#e2e8f0', border: '1px solid ' + (w.key === sel ? '#60a5fa' : '#334155'),
              borderRadius: 6, padding: '4px 10px', cursor: 'pointer' },
          }, dot(w.running), w.name)),
          !list.length ? React.createElement('span', { style: { color: '#94a3b8' } }, '（插件还没有配置任何工作区）') : null),

        cur ? React.createElement('div', null,
          React.createElement('div', { style: { border: '1px solid #1e293b', borderRadius: 8, padding: 10, marginBottom: 12 } },
            React.createElement('div', { style: { fontWeight: 700, marginBottom: 4 } }, dot(cur.running), cur.running ? '运行中' : '未运行'),
            row('工作区', cur.root),
            row('端口', cur.port),
            row('归属', cur.managed ? '本插件托管（随 DSH 主进程存活）' : (cur.running ? '外部实例（面板仍可停止它）' : '—')),
            cur.agentSource ? row('agent 来源', cur.agentSource === 'bundled'
              ? '插件包自带（agent/wsl-agent.mjs）'
              : (cur.agentSource === 'workspace' ? '工作区里的 tools/wsl-agent.mjs（回退）' : '缺失')) : null,
            row('自动门禁（设置）', gateText(cur.auto, cur.trigger, cur.autoRef, cur.autoArch)),
            row('门禁将执行（本提交按类型）', gateChain(st, cur.kind || 'code')),
            row('门禁链（设置）', gateChain(st, 'code')),
            st && st.watch ? row('自动门禁（运行中）', (st.watch.on === false ? '关（agent 未开自动门禁）'
              : gateText(true, st.watch.mode, st.watch.ref, st.watch.arch))
              + (st.watch.on !== false && (st.watch.mode !== cur.trigger || String(st.watch.arch || '') !== String(cur.autoArch || ''))
                ? ' ← 与设置不一致，重启服务后生效' : '')) : null,
            // 运行参数**生效值**（服务在跑时才有 st）：与设置面板对照一眼，改完能立刻核对有没有生效
            st ? row('运行参数（生效）', '并行 ' + ((st.gate && st.gate.maxParallel) || 2)
              + ' · 单任务超时 ' + Math.round(((st.limits && st.limits.jobTimeoutMs) || 0) / 1000) + 's'
              + ' · 无输出超时 ' + Math.round(((st.limits && st.limits.idleTimeoutMs) || 0) / 1000) + 's'
              + ' · 面板刷新 ' + Math.round(((st.limits && st.limits.refreshMs) || 0) / 1000) + 's') : null,
            st ? row('GitHub 通道', netLine(st.net)) : null,
            st ? row('推送凭据', tokenLine(st.token)) : null,
            st ? row('工作区反馈', fbLine(st.feedback)) : null,
            cur.startedAt ? row('启动于', fmtTime(cur.startedAt)) : null,
            (!cur.ready && cur.reason) ? React.createElement('div', { style: { color: '#fca5a5' } }, '不可启动：' + cur.reason)
              : (cur.lastError ? React.createElement('div', { style: { color: '#fca5a5' } }, '最后错误：' + cur.lastError) : null),
            btnRow('① 服务（随 DSH 主进程存活）', [
              btn(busy === 'svc:start' ? '启动中…' : '启动', () => act('start'), !!busy || cur.running),
              btn(busy === 'svc:stop' ? '停止中…' : '停止服务', () => act('stop'), !!busy || !cur.running),
              btn(busy === 'svc:restart' ? '重启中…' : '重启服务', () => act('restart'), !!busy || !cur.running),
            ]),
            btnRow('② 门禁（本地先跑，通过再推）', [
              btn(busy === 'gate' ? '门禁运行中…' : '本地门禁（' + gateChain(st, cur.kind || 'code') + '）', () => gate('gate'), !!busy || !cur.running),
              btn('重试上一次', retryLast, !!busy || !cur.running),
            ]),
            btnRow('③ 任务（与完整面板同集合、同顺序）', [
              btn('同步源码', () => gate('sync'), !!busy || !cur.running),
              btn(busy === 'check' ? '检查中…' : 'cargo check', () => gate('check'), !!busy || !cur.running),
              btn(busy === 'test' ? '测试中…' : 'cargo test', () => gate('test'), !!busy || !cur.running),
              ['amd64', 'arm64', 'armv7', 'mipsel'].map((a) => btn(busy === 'build:' + a ? '构建中…' : 'build ' + a, () => gate('build', { arch: a }), !!busy || !cur.running)),
              btn('清理', () => gate('clean'), !!busy || !cur.running),
              btn(busy === 'stop' ? '停止中…' : '停止任务', () => gate('stop'), !!busy || !cur.running),
              btn('拉回产物', () => gate('pull'), !!busy || !cur.running),
            ]),
            btnRow('④ 其他', [
              btn('打开完整面板', openFull, !cur.running),
              btn(busy === 'net' ? '测试中…' : '测试 GitHub 通道', () => testNet(), !!busy || !cur.running),
              btn(busy === 'testtok' ? '探测中…' : '测试推送凭据', () => testTok(), !!busy || !cur.running),
              btn(busy === 'fb' ? '读取中…' : '查看反馈', () => showFeedback(false), !!busy || !cur.running),
              btn('反馈标记已读', () => showFeedback(true), !!busy || !cur.running),
            ]),
            // 推送与凭据（**按仓库**）：绑定 = 拉起 git 凭据（GCM 弹窗），token 从不经过浏览器。
            // ★ 按钮文案与标题**跟着状态走**（过去写死"绑定 git 凭据"，绑定成功后看起来像没生效）。
            btnRow('⑥ 推送 · ' + (st && st.token && st.token.repo ? st.token.repo + ' · ' + tokenStateText(st.token) : '读不到仓库'), [
              btn(busy === 'token-bind' ? '绑定中…（在弹窗里操作）'
                : (st && st.token && st.token.ok ? '重新绑定（已绑定 · 指纹 ' + st.token.fp + '）' : '绑定 git 凭据'),
              () => postAct('token-bind', { repo: (st && st.token && st.token.repo) || '' }, '绑定'), !!busy || !cur.running),
              btn('清除凭据', () => postAct('token-clear', { repo: (st && st.token && st.token.repo) || '' }, '清除'), !!busy || !cur.running),
              btn(busy === 'push' ? '推送中…' : '推送到 GitHub',
                () => postAct('push', { ref: (st && st.watch && st.watch.ref) || 'github/main' }, '推送'), !!busy || !st || !st.token || !st.token.ok || !cur.running),
            ]),
            btnRow('⑤ 实体机验收', [
              btn(busy === 'acc' ? '处理中…' : '去完整面板验收', async () => {
                setBusy('acc'); setActMsg('');
                const c = latestAcceptance(st);
                openFull();
                setActMsg(c && c.acceptanceState === 'pending'
                  ? '已打开完整面板：「实体机验收」卡片里勾完清单、填设备/备注，点「验收通过」后会自动推送并删除远端包（本地产物保留）'
                  : '已打开完整面板（验收卡片就在最上方）');
                setBusy('');
              }, !cur.running),
            ]),
            actMsg ? React.createElement('div', { style: { color: '#94a3b8', marginTop: 4 } }, actMsg) : null,

          st ? React.createElement('div', { style: { border: '1px solid #1e293b', borderRadius: 8, padding: 10 } },
            row('HEAD', ((st.commit && st.commit.sha) || '?')
              + (st.commit && st.commit.kind ? '（' + (KIND_TEXT[st.commit.kind] || '未知') + '）' : '')),
            (function () {
              // GitHub 链接由 agent 按远端地址拼好（不需要 token/API）：commit 页 + 该提交的 checks 页
              const c = st && st.commits ? st.commits.find((x) => st.commit && x.sha === st.commit.sha) : null;
              const label = (c && (c.url || c.checksUrl)) ? c.sha : '';
              if (!label) return null;
              return React.createElement('div', { style: { margin: '2px 0' } },
                React.createElement('span', { style: { color: '#94a3b8' } }, 'GitHub：'),
                React.createElement('a', { href: c.url || c.checksUrl, target: '_blank', rel: 'noreferrer', style: { color: '#60a5fa' } }, label),
                c.checksUrl ? React.createElement('span', null, ' · ',
                  React.createElement('a', { href: c.checksUrl, target: '_blank', rel: 'noreferrer', style: { color: '#60a5fa' } }, 'CI 运行')) : null,
                c.releaseUrl ? React.createElement('span', null, ' · ',
                  React.createElement('a', { href: c.releaseUrl, target: '_blank', rel: 'noreferrer', style: { color: '#60a5fa' } }, 'Release ' + (c.tag || ''))) : null);
            })(),
            (function () {
              const c = latestAcceptance(st);
              if (!c) return row('实体机验收', '—');
              const a = c.acceptance || {};
              return row('实体机验收', (ACC_TEXT[a.state] || a.state || '—') + ' · ' + c.sha
                + (a.state === 'passed' && a.at ? '（' + a.at + (a.by ? ' · ' + a.by : '') + '）' : '')
                + (a.state === 'failed' && a.reason ? '（' + a.reason + '）' : ''));
            })(),
            row('当前任务', st.running ? ('#' + st.running.id + ' ' + st.running.action + ' · ' + st.running.seconds + 's') : '空闲'),
            row('最近任务结果', st.lastJob ? ('#' + st.lastJob.id + ' ' + (st.lastJob.exitCode === 0 ? 'PASS' : 'FAIL')
              + (st.lastJob.errorKind && st.lastJob.errorKind !== 'none' ? ' · ' + st.lastJob.errorKind : '')) : '—'),
            row('commit 归档', (st.commits || []).length + ' 个'),
            row('产物', (st.commit && st.commit.subject) || '')) : null)) : null,

        React.createElement(Settings, { onSaved: loadList }),
      );
    }

    // --- 设置：打开插件就能配，不必去改 profile 的 cordis.patch.yml ---------------
    /** 可调**运行参数**的兜底清单（agent 侧的 TUNING 会经 /config 下发；这里只是"连不上时也能显示"）。
     *  与 host-core 的 TUNING 一一对应：旗标 + 默认 + 范围 + 一句人话。 */
    const TUNING_FALLBACK = [
      { key: 'maxParallel', flag: '--max-parallel', def: 2, min: 1, max: 4, label: '并行上限（个）', help: '同时跑几个 build（默认 2）。同架构永不并行。' },
      { key: 'cargoJobs', flag: '--cargo-jobs', def: 4, min: 1, max: 32, label: 'cargo 并发总量', help: '所有在跑的 build 加起来用多少核（默认 4）。' },
      { key: 'refreshMs', flag: '--refresh-interval', def: 10000, min: 2000, max: 600000, label: '面板刷新（毫秒）', help: '周期广播状态（默认 10000 = 10 秒）。' },
      { key: 'autoIntervalMs', flag: '--auto-interval', def: 15000, min: 1000, max: 600000, label: '自动门禁轮询（毫秒）', help: '多久查一次该不该自动跑门禁（默认 15000）。' },
      { key: 'keepArtifacts', flag: '--keep-artifacts', def: 5, min: 0, max: 50, label: '远端产物保留（个）', help: 'WSL 侧 dist/ 保留几个包（0 = 不清理）。' },
      { key: 'jobTimeoutSec', flag: '--job-timeout', def: 1800, min: 60, max: 86400, label: '单任务超时（秒）', help: '一个任务最长跑多久（默认 1800 = 30 分钟）。' },
      { key: 'idleTimeoutSec', flag: '--idle-timeout', def: 600, min: 30, max: 86400, label: '无输出超时（秒）', help: '多久没输出就判定卡死（默认 600 = 10 分钟）。' },
      { key: 'sizeBudgetBytes', flag: '--size-budget-bytes', def: 11534336, min: 1048576, max: 268435456, label: '体积预算（字节）', help: '二进制超限即把 build 阶段判红（默认 11 MiB，与 CI 同尺）。' },
      { key: 'keepGhLogs', flag: '--keep-gh-logs', def: 10, min: 0, max: 100, label: 'CI 日志保留（个）', help: '.tmp/gh-logs/ 保留几个 run（默认 10）。' },
      { key: 'artifactsTtlMs', flag: '--artifacts-ttl', def: 4000, min: 0, max: 60000, label: '产物列表 TTL（毫秒）', help: '多久内直接回快照（默认 4000）；0 = 每次现列。' },
      { key: 'healthTtlMs', flag: '--health-ttl', def: 60000, min: 0, max: 3600000, label: '磁盘体检 TTL（毫秒）', help: '多久内算新鲜（默认 60000）；过期先回旧值再后台刷新。' },
    ];
    const TUNING_FIELDS = TUNING_FALLBACK;
    const tuningOf = (cfg) => {
      const t = (cfg && cfg.tuning) || {};
      // 用 agent 下发的 TUNING 补全文案/范围（版本不一致时以本地兜底为准，绝不因此崩掉设置页）
      return TUNING_FALLBACK.map((f) => Object.assign({}, f, t[f.key] ? { help: t[f.key].help || f.help, min: t[f.key].min, max: t[f.key].max, def: t[f.key].def } : {}));
    };

    // --- GitHub 访问通道（与 agent 的 /status.net、/net 对应）----------------
    /** 与 host-core 的 DEFAULT_GH_PROXY / DEFAULT_GH_MIRROR 保持一致（连不上时也能显示人话）。 */
    const NET_DEFAULTS = { ghProxy: 'http://127.0.0.1:10808', ghMirror: 'https://gh-proxy.org/' };
    const NET_MODE_TEXT = {
      auto: 'auto（直连优先，失败退本地代理）',
      direct: 'direct（只用直连）',
      proxy: 'proxy（只走本地代理）',
      mirror: 'mirror（镜像只服务公开下载；API 仍走直连/代理）',
    };
    /** 一句话状态（按钮标题/状态行共用）：**只显示来源与指纹，绝不显示真值**。 */
    const tokenStateText = (n) => {
      if (!n || n.ok === null) return '未探测';
      if (n.ok) return '已绑定' + (n.source ? '（' + n.source : '') + (n.fp ? ' · 指纹 ' + n.fp : '') + (n.source ? '）' : '');
      return '未就绪';
    };
    /** 状态卡上的一行：**工作区反馈**（未读数 + 最新一条；完整内容走「查看反馈」）。 */
    const fbLine = (f) => {
      if (!f) return '—';
      if (!f.unacked) return `无未读（历史 ${f.total} 条）`;
      const l = f.last || {};
      return `**${f.unacked} 条未读** · 最新 [${l.kind || '?'}] ${l.summary || ''}`;
    };
    /** 状态卡上的一行：**按仓库**的推送凭据（只显示来源/指纹，绝不显示真值）。 */    const tokenLine = (n) => {
      if (!n || !n.repo) return '—（读不到 github 远端）';
      if (n.ok === null) return n.repo + ' · 未探测（点「测试凭据」或「绑定」）';
      const src = n.source ? ' · 来源 ' + n.source : '';
      const fp = n.fp ? ' · 指纹 ' + n.fp : '';
      return n.repo + (n.ok ? ' · 已绑定' + src + fp : ' · **未就绪**' + (n.warn ? '：' + n.warn : ''))
        + (n.credHelper ? '（绑定后端 ' + n.credHelper + '）' : '');
    };

    const netLine = (n) => {
      if (!n) return '—';
      const ch = n.apiChannel === 'proxy' ? '本地代理' : n.apiChannel === 'direct' ? '直连' : n.apiChannel === 'mirror' ? '镜像' : '未探测';
      return (NET_MODE_TEXT[n.mode] || n.mode || '?').split('（')[0] + ' · 生效 ' + ch
        + (n.proxy ? ' · 代理 ' + n.proxy : ' · 无代理')
        + (n.mirror ? ' · 镜像 ' + n.mirror : ' · 无镜像')
        + (n.wslProxy ? ' · WSL 内也走代理' : '')
        + (n.note ? ' ← 最近失败：' + n.note : '');
    };
    /** 「测试通道」结果的人话：每条通道一枪 + 候选镜像节点按耗时排序。 */
    const netReport = (j) => {
      if (!j) return '（无结果）';
      const lines = ['模式 ' + (j.mode || '?') + ' · 生效通道 ' + (j.apiChannel || '无可用通道')];
      for (const c of (j.channels || [])) {
        lines.push((c.ok ? '✓ ' : '✗ ') + c.id + '：' + c.ms + 'ms ' + (c.detail || '') + (c.note ? ' ← ' + c.note : ''));
      }
      const nodes = (j.nodes || []).slice().sort((a, b) => (b.ok - a.ok) || (a.ms - b.ms));
      if (nodes.length) {
        lines.push('候选镜像节点（按可用/耗时）：');
        for (const nd of nodes) lines.push('  ' + (nd.ok ? '✓' : '✗') + ' ' + nd.url + '：' + nd.ms + 'ms' + (nd.note ? ' ← ' + nd.note : ''));
      }
      if (j.bestNode) lines.push('建议镜像：' + j.bestNode + '（填进下面「公共镜像」）');
      if (j.gitProxyArgs) lines.push('直连不通时推送：git ' + j.gitProxyArgs + ' push github main');
      return lines.join('\n');
    };

    function Settings(props) {
      const [open, setOpen] = React.useState(true); // 默认展开：设置藏起来等于没有
      const [cfg, setCfg] = React.useState(null);
      const [msg, setMsg] = React.useState('');
      const [saving, setSaving] = React.useState(false);

      const load = React.useCallback(async () => {
        try {
          const r = await fetch(API + '/config', { headers: { accept: 'application/json' } });
          const j = await r.json();
          if (j && j.ok) setCfg(j.config); else setMsg('读取失败：' + ((j && j.error) || r.status));
        } catch (e) { setMsg('读取失败：' + (e && e.message ? e.message : e)); }
      }, []);
      React.useEffect(() => { if (open && !cfg) load(); }, [open, cfg, load]);

      const patch = (p) => setCfg(Object.assign({}, cfg, p));
      const patchWs = (i, p) => {
        const ws = (cfg.workspaces || []).slice();
        ws[i] = Object.assign({}, ws[i], p);
        patch({ workspaces: ws });
      };
      const save = async () => {
        setSaving(true); setMsg('');
        // 门禁策略（开关/触发方式/引用/架构）是**全体工作区共用**的：表单只编辑顶层，
        // 而每个工作区自己还有一份同名字段、且优先级更高 —— 不一起写下去就会出现
        // "表单说出包 amd64,mipsel、上面那行设置却说不出包"（用户报的正是这个）。
        const payload = Object.assign({}, cfg, {
          workspaces: (cfg.workspaces || []).map((w) => Object.assign({}, w, {
            auto: cfg.auto, trigger: cfg.trigger, autoRef: cfg.autoRef, autoArch: cfg.autoArch,
          })),
        });
        setCfg(payload);
        try {
          const r = await fetch(API + '/config', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(payload) });
          const j = await r.json();
          if (j && j.ok) { setCfg(j.config); setMsg('已保存并生效'); if (props.onSaved) props.onSaved(); }
          else setMsg('保存失败：' + ((j && j.error) || r.status));
        } catch (e) { setMsg('保存失败：' + (e && e.message ? e.message : e)); } finally { setSaving(false); }
      };
      /** 回到"没设置过"的行为：不自动跑、不出包。顶层与**每个工作区**都要改 ——
       *  工作区级的值优先于顶层，只改顶层等于没改（这个坑本插件踩过）。
       *  运行参数（并行/并发/刷新/保留/超时）也一起回默认 —— 它们只有顶层一份。 */
      const resetDefaults = () => {
        const d = { auto: false, trigger: 'commit', autoArch: '' };
        const td = {};
        for (const f of TUNING_FIELDS) td[f.key] = f.def;
        setCfg(Object.assign({}, cfg, d, td, { workspaces: (cfg.workspaces || []).map((w) => Object.assign({}, w, d)) }));
        setMsg('已填入新默认（关 / 本地 commit 触发 / 不出包 / 运行参数回默认）—— 还要点「保存」');
      };

      const box = { background: '#0b1526', color: '#e2e8f0', border: '1px solid #334155', borderRadius: 4, padding: '3px 6px' };
      // ---- 按仓库的推送凭据表（**只有引用**：token 本体在系统 git 凭据里）----
      const [newRepo, setNewRepo] = React.useState('');
      const setCred = (repo, p) => patch({ ghCreds: Object.assign({}, cfg.ghCreds, { [repo]: Object.assign({ source: 'auto', ref: '' }, (cfg.ghCreds || {})[repo], p) }) });
      const delCred = (repo) => {
        const next = Object.assign({}, cfg.ghCreds);
        delete next[repo];
        patch({ ghCreds: next });
      };
      const addCred = () => {
        const key = String(newRepo || '').trim().toLowerCase().replace(/^https?:\/\//, '').replace(/\.git$/, '').replace(/^\/+|\/+$/g, '');
        if (!/^[a-z0-9][a-z0-9.-]*\/[a-z0-9._-]+\/[a-z0-9._-]+$/.test(key)) { setMsg('仓库键要写成 host/owner/repo（小写），例如 github.com/cgg888/omniiptv_engine'); return; }
        setCred(key, { source: 'auto', ref: '' });
        setNewRepo('');
        setMsg('已加行（还要点「保存」）：' + key);
      };
      const input = (label, value, onChange, ph, width) => React.createElement('label', { style: { display: 'block', margin: '6px 0' } },
        React.createElement('span', { style: { color: '#94a3b8', display: 'inline-block', minWidth: 132 } }, label),
        React.createElement('input', { value: value == null ? '' : value, placeholder: ph || '', onChange: (e) => onChange(e.target.value),
          style: Object.assign({}, box, { width: width || 360 }) }));
      const select = (label, value, opts, onChange) => React.createElement('label', { style: { display: 'block', margin: '6px 0' } },
        React.createElement('span', { style: { color: '#94a3b8', display: 'inline-block', minWidth: 132 } }, label),
        React.createElement('select', { value: value || opts[0][0], onChange: (e) => onChange(e.target.value), style: Object.assign({}, box, { width: 220 }) },
          opts.map((o) => React.createElement('option', { key: o[0], value: o[0] }, o[1]))));
      const check = (label, value, onChange) => React.createElement('label', { style: { display: 'block', margin: '6px 0' } },
        React.createElement('input', { type: 'checkbox', checked: !!value, onChange: (e) => onChange(e.target.checked) }),
        React.createElement('span', { style: { color: '#94a3b8', marginLeft: 6 } }, label));

      return React.createElement('div', { style: { border: '1px solid #1e293b', borderRadius: 8, padding: 10, marginTop: 12 } },
        React.createElement('div', { style: { display: 'flex', alignItems: 'center' } },
          React.createElement('b', null, '设置'),
          React.createElement('span', { style: { color: '#94a3b8', margin: '0 8px', flex: 1 } },
            '在面板里改，保存即生效（写 DSH_HOME/wsl-agent.json，优先于 profile 里的 config）'),
          btn(open ? '收起' : '展开', () => setOpen(!open))),
        !open ? null : (!cfg ? React.createElement('div', { style: { color: '#94a3b8', marginTop: 6 } }, '读取中…')
          : React.createElement('div', { style: { marginTop: 6 } },
            React.createElement('div', { style: { color: '#64748b', marginBottom: 6 } },
              '下面 4 项是**门禁策略**，保存时对**所有工作区**一起生效（每个工作区仍是各自独立的常驻服务）。'),
            check('自动门禁（按下面的触发方式自动跑一轮）', cfg.auto, (v) => patch({ auto: v })),
            select('触发方式', cfg.trigger, [
              ['push', '① 与 GitHub 同步后跑（push 才触发）'],
              ['commit', '② 本地先跑（本地 commit 就触发）'],
              ['manual', '③ 只手动（用「本地门禁」按钮）'],
            ], (v) => patch({ trigger: v })),
            React.createElement('div', { style: { color: '#94a3b8', margin: '2px 0 2px 132px' } },
              (TRIGGER_HELP[cfg.trigger] || TRIGGER_HELP.push)),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 8px 132px' } },
              '通用：本地门禁是在干净工作树上跑过的话，随后 push 不会再重复跑一遍。'),
            input('触发引用 autoRef', cfg.autoRef, (v) => patch({ autoRef: v }), 'github/main'),
            React.createElement('div', { style: { margin: '6px 0' } },
              React.createElement('span', { style: { color: '#94a3b8', display: 'inline-block', minWidth: 132 } }, '构建架构（可多选）'),
              ['amd64', 'arm64', 'armv7', 'mipsel'].map((a) => React.createElement('label', { key: a, style: { marginRight: 12, display: 'inline-block' } },
                React.createElement('input', {
                  type: 'checkbox', checked: (cfg.autoArch || '').split(',').indexOf(a) >= 0,
                  onChange: (e) => {
                    const cur = (cfg.autoArch || '').split(',').filter(Boolean);
                    const next = e.target.checked ? cur.concat([a]) : cur.filter((x) => x !== a);
                    patch({ autoArch: ['amd64', 'arm64', 'armv7', 'mipsel'].filter((x) => next.indexOf(x) >= 0).join(',') });
                  },
                }),
                React.createElement('span', { style: { color: '#cbd5e1', marginLeft: 4 } }, a)))),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 8px 132px' } },
              '门禁固定先跑 sync → check（进产物的改动再跑 test），**全部通过后**才按勾选的架构出包；一个架构都不勾 = 只到门禁、不出包（不会再兜底 mipsel）。'),
            select('门禁里的 test', cfg.gateTest || 'product', [
              ['product', '① 只有「进产物」的改动才跑 test（默认）'],
              ['always', '② 一律跑 test（工具改动也跑）'],
              ['never', '③ 不跑 test（只用「cargo test」按钮手动跑）'],
            ], (v) => patch({ gateTest: v })),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 8px 132px' } },
              '门禁链：sync → check（→ test，按上面的策略）→ 按勾选架构出包。**test 不通过就不会出包**；'
              + '纯文档提交整条跳过（可直接推）；工具改动只到 check、不出包、免实体机验收。'),
            React.createElement('div', { style: { color: '#94a3b8', marginTop: 8 } },
              '本地门禁将执行：' + stepsOf(cfg.autoArch) + '（纯文档跳过；工具改动只到 check、不出包）　·　' + packText(cfg.autoArch)),
            input('trustedHosts', (cfg.trustedHosts || []).join(', '),
              (v) => patch({ trustedHosts: v.split(',').map((s) => s.trim()).filter(Boolean) }),
              '局域网访问时填 192.168.x.x:3080，可空', 420),
            React.createElement('div', { style: { color: '#94a3b8', marginTop: 10 } }, '实体机验收（出包后、推送前）'),
            input('验收清单', cfg.acceptChecks == null ? '' : cfg.acceptChecks,
              (v) => patch({ acceptChecks: v }), '逗号分隔；留空 = 不校验勾选', 420),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 6px 132px' } },
              '出包成功后，完整面板的「实体机验收」卡片会按这份清单渲染勾选框；'
              + '全部勾上才允许「验收通过」，通过后推送才被 pre-push 钩子放行。不适用的项目直接从清单里删掉。'),
            input('部署提示', cfg.deployHint == null ? '' : cfg.deployHint,
              (v) => patch({ deployHint: v }), '验收入口里显示的部署步骤', 420),
            React.createElement('div', { style: { color: '#94a3b8', marginTop: 10 } },
              'GitHub 访问通道（保存后自动重启该工作区的服务以生效；点上方「测试 GitHub 通道」可现场实测）'),
            select('通道模式', cfg.ghMode || 'auto', [
              ['auto', '① auto：直连优先，失败自动退到本地代理（推荐）'],
              ['direct', '② direct：只走直连（不使用代理/镜像）'],
              ['proxy', '③ proxy：只走本地代理（本机 10808 实测比直连快）'],
              ['mirror', '④ mirror：公开下载走镜像；带 token 的 API 仍走直连/代理'],
            ], (v) => patch({ ghMode: v })),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 6px 132px' } },
              '红线：带 token 的 API **永不经过公共镜像** —— 实测镜像会剥掉 Authorization 并改用它自己的 token，'
              + '私有库经镜像必然 404。镜像只服务公开下载（Release/raw/archive）。'),
            input('本地代理', cfg.ghProxy == null ? '' : cfg.ghProxy, (v) => patch({ ghProxy: v }),
              'http://127.0.0.1:10808（留空 = 不用代理）', 420),
            input('公共镜像', cfg.ghMirror == null ? '' : cfg.ghMirror, (v) => patch({ ghMirror: v }),
              'https://gh-proxy.org/（留空 = 不用镜像）', 420),
            check('门禁命令也走代理（在 WSL 内 export http(s)_proxy，供 cargo/rustup/SDK 下载用）', cfg.ghWslProxy === true,
              (v) => patch({ ghWslProxy: v })),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 8px 132px' } },
              'WSL1 与 Windows 共用网络栈，所以 `127.0.0.1:10808` 在 WSL 里就是 Windows 侧那个代理；'
              + '默认关（直连可用时不该给 cargo 加一跳）。'),
            cfg.ghProxyInvalid ? React.createElement('div', { style: { color: '#fca5a5', margin: '0 0 6px 132px' } },
              '代理地址不是 http(s) 绝对地址，已落回默认值（' + NET_DEFAULTS.ghProxy + '）') : null,
            cfg.ghMirrorInvalid ? React.createElement('div', { style: { color: '#fca5a5', margin: '0 0 6px 132px' } },
              '镜像地址不是 http(s) 绝对地址，已落回默认值（' + NET_DEFAULTS.ghMirror + '）') : null,
            // ---- 推送凭据（**按仓库**）：这里只配"来源 + 引用"，token 本体在系统 git 凭据里 ----
            React.createElement('div', { style: { color: '#94a3b8', marginTop: 10 } },
              '推送凭据（按仓库；token **不在这里填** —— 它存在系统 git 凭据里，用状态卡的「绑定 git 凭据」拉起 git/GCM 去设置）'),
            Object.entries(cfg.ghCreds || {}).map(([repo, v]) => React.createElement('div', { key: repo },
              React.createElement('div', { style: { color: '#cbd5e1', margin: '6px 0 0 132px' } }, repo),
              select('　来源', (v && v.source) || 'auto', [
                ['auto', 'auto（默认顺序：git 凭据 → store → env）'],
                ['manager', 'manager（Windows 凭据管理器 / DPAPI）'],
                ['store', 'store（明文 .git-credentials）'],
                ['env', 'env：读环境变量'],
                ['file', 'file：读一行秘密文件'],
              ], (x) => setCred(repo, { source: x })),
              input('　引用', (v && v.ref) || '', (x) => setCred(repo, { ref: x }),
                'source=env 填变量名；source=file 填文件路径；auto/manager/store 留空', 400),
              React.createElement('div', { style: { margin: '0 0 4px 132px' } },
                btn('移除此仓库', () => delCred(repo))))),
            React.createElement('div', { style: { margin: '6px 0 2px 132px' } },
              input('新增仓库', newRepo, setNewRepo, 'host/owner/repo（小写；例：github.com/cgg888/omniiptv_engine）', 400),
              btn('加一行', addCred)),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 6px 132px' } },
              '仓库键请用**小写**（展示与聚合用）；真正写/查凭据时 agent 用远端**原样** path，'
              + '并在绑定时同时写「原样 / 去 .git / 小写 / 小写去 .git」几个变体，所以远端写法不同也能命中。'),
            select('绑定写到', cfg.ghCredHelper || 'manager', [
              ['manager', 'manager：Windows 凭据管理器（DPAPI 加密，推荐）'],
              ['store', 'store：明文 %USERPROFILE%\\.git-credentials'],
            ], (v) => patch({ ghCredHelper: v })),
            React.createElement('div', { style: { color: '#94a3b8', marginTop: 10 } },
              '运行参数（可调；保存后自动重启该工作区的服务以生效）'),
            tuningOf(cfg).map((f) => React.createElement('div', { key: f.key },
              input(f.label, cfg[f.key] == null ? f.def : cfg[f.key],
                (v) => patch({ [f.key]: v === '' ? '' : Number(v) }), String(f.def), 110),
              React.createElement('div', { style: { color: '#64748b', margin: '-2px 0 6px 132px' } },
                f.help + '　·　范围 ' + f.min + '–' + f.max + '，越界会被夹回（旗标 ' + f.flag + '）'))),
            check('允许局域网控制（默认关：控制类路由只允许本机 127.0.0.1）', cfg.allowLanControl === true,
              (v) => patch({ allowLanControl: v })),
            check('验收通过后自动推送（点「验收通过」即视为同意推送；pre-push 钩子仍兜底）', cfg.autoPushOnAccept !== false,
              (v) => patch({ autoPushOnAccept: v })),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 8px 132px' } },
              '开着时：验收通过 → 自动 `git push github <ref>`（先过与钩子同一套判定）→ 结果写进验收记录并发一条反馈；'
              + '随后**远端包随验收删除**（`acceptance.remoteDeleted`，本地产物保留 —— 删除要手动点，且只有已验收的包可删）；'
              + '推送失败**不回滚验收、也不阻止删远端**，只在状态卡提示原因，等你/AI 修完再点回查表 HEAD 行的「推送」重试。'),
            React.createElement('div', { style: { color: '#64748b', margin: '0 0 8px 132px' } },
              '关着时：局域网只能**看**（工作区列表 / 设置只读），不能保存设置、起停服务、读 agent 状态、拉 CI 日志 —— '
              + '因为 dsh web 监听 0.0.0.0 而插件路由本身没有身份概念（只有 Host/Origin 围栏），'
              + '打开它等于把本机的构建与验收权限交给整个局域网。'),
            cfg.wslRepoInvalid ? React.createElement('div', { style: { color: '#fca5a5', margin: '6px 0' } },
              '⚠ wslRepo 含非法字符，已拒绝启动服务（只允许字母数字与 . _ -，且不能含 ..）：改正后保存即可') : null,
            cfg.rejectedWorkspaces ? React.createElement('div', { style: { color: '#fca5a5', margin: '6px 0' } },
              '⚠ 有 ' + cfg.rejectedWorkspaces + ' 个工作区因路径含引号/换行被拒绝（像是注入尝试或粘贴事故），未写入配置') : null,
            React.createElement('div', { style: { color: '#94a3b8', marginTop: 10 } }, '工作区'),
            (cfg.workspaces || []).map((w, i) => React.createElement('div', { key: i, style: { display: 'flex', gap: 6, alignItems: 'center', margin: '4px 0' } },
              React.createElement('input', { value: w.name || '', placeholder: '名称', onChange: (e) => patchWs(i, { name: e.target.value }),
                style: Object.assign({}, box, { width: 130 }) }),
              React.createElement('input', { value: w.root || '', placeholder: '仓库绝对路径（agent 由插件自带，仓库里没有也能跑）',
                onChange: (e) => patchWs(i, { root: e.target.value }), style: Object.assign({}, box, { flex: 1, minWidth: 260 }) }),
              React.createElement('input', { value: w.wslRepo || '', placeholder: 'wslRepo', onChange: (e) => patchWs(i, { wslRepo: e.target.value }),
                style: Object.assign({}, box, { width: 110 }) }),
              btn('删除', () => patch({ workspaces: (cfg.workspaces || []).filter((_, j) => j !== i) })))),
            btn('＋ 添加工作区', () => patch({
              workspaces: (cfg.workspaces || []).concat([{ name: '', root: '', wslRepo: cfg.wslRepo || 'omni-build', auto: cfg.auto, autoRef: cfg.autoRef, autoArch: cfg.autoArch }]),
            })),
            React.createElement('div', { style: { marginTop: 10 } },
              btn(saving ? '保存中…' : '保存并生效', save, saving),
              btn('恢复默认（关 / 本地 commit / 不出包）', resetDefaults, saving)),
            msg ? React.createElement('div', { style: { marginTop: 6, color: /失败/.test(msg) ? '#fca5a5' : '#4ade80' } }, msg) : null,
            cfg.path ? React.createElement('div', { style: { marginTop: 6, color: '#94a3b8' } }, '配置文件：' + cfg.path) : null)),
      );
    }

    const inject = ['slots'];

    function apply(ctx) {
      // keyed 槽用 key；必须在 ui-layout 声明 'main' 之后注册，故用 inject 等它出现
      ctx.slots.inject('main', () => ctx.slots.register({ name: 'main', key: PANEL_ID }, Panel));
      // list 槽用 id/order/label；id 必须与 main 的 key 相同
      ctx.slots.inject('sidebar.panellist', () => ctx.slots.register(
        { name: 'sidebar.panellist', id: PANEL_ID, order: 100, label: 'WSL 门禁' }, SidebarIcon));
    }

    exports.apply = apply;
    exports.inject = inject;
    return module.exports;
  },
});
