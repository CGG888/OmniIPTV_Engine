'use strict';
'require view';
'require fs';
'require poll';
'require ui';

/*
 * OmniIPTV lifecycle shell.
 *
 * The page is deliberately thin: every fact and every action goes through
 * /usr/libexec/omniiptvctl (one `key=value` line per fact), which owns the
 * init.d calls, the config file and the upgrade download. That keeps the
 * privileged surface small and testable from the command line.
 */

var CTL = '/usr/libexec/omniiptvctl';
var PACKAGE = 'luci-app-omniiptv';

var st = {};
var upgradeState = 'idle';
var upgradeChecking = false;
var upgradeStarting = false;
var upgradeTask = '';
var upgradeBackend = { state: 'idle' };

function run(args) {
	return fs.exec(CTL, args).then(function (r) {
		if (r.code !== 0)
			throw new Error((r.stderr || r.stdout || 'command failed').trim());
		return (r.stdout || '').trim();
	});
}

function kv(text) {
	var out = {};
	(text || '').split('\n').forEach(function (line) {
		var i = line.indexOf('=');
		if (i > 0)
			out[line.slice(0, i).trim()] = line.slice(i + 1).trim();
	});
	return out;
}

function upgradeActive(r) {
	return r && [ 'downloading', 'verifying', 'installing', 'restarting' ].indexOf(r.state) >= 0;
}

function formatBytes(n) {
	n = Number(n) || 0;
	if (n >= 1048576)
		return (n / 1048576).toFixed(1) + ' MB';
	if (n >= 1024)
		return Math.round(n / 1024) + ' KB';
	return n + ' B';
}

function setUpgradeInfo(kind, text) {
	var info = document.getElementById('omni-upgrade-info');
	if (!info)
		return;
	info.className = 'omni-upgrade-info' + (kind ? ' is-' + kind : '');
	info.textContent = text;
}

function syncUpgradeButtons() {
	var active = upgradeActive(upgradeBackend);
	var check = document.getElementById('omni-upgrade-check');
	var install = document.getElementById('omni-upgrade-install');
	var busy = upgradeChecking || upgradeStarting;
	if (check)
		check.disabled = active || busy;
	if (install)
		install.disabled = active || busy || !((window.__omniRelease || {}).url);
}

function acknowledgeUpgrade(taskId) {
	if (!taskId)
		return;
	// Terminal events are one-shot. If this fails, the in-memory task guard
	// below still prevents the same result from being painted twice.
	run([ 'upgrade-ack', taskId ]).catch(function () {});
}

/*
 * An install runs in a detached worker. Poll its state through ctl instead of
 * keeping one fs.exec XHR alive for the download.
 *
 * A check result and a worker notification are separate messages. Polling an
 * idle/terminal backend must never repaint a successful check with an older
 * completion. Only a v2 task envelope can produce a terminal notification.
 */
function refreshUpgrade() {
	return run([ 'upgrade-status' ]).then(function (out) {
		var r = kv(out);
		var state = r.state || 'idle';
		var active = upgradeActive(r);
		upgradeBackend = r;
		if (r.current && r.current !== st.version) {
			st.version = r.current;
			applyState();
		}
		if (upgradeChecking) {
			syncUpgradeButtons();
			return r;
		}
		if (active) {
			upgradeState = state;
			upgradeTask = r.task_id || '';
			syncUpgradeButtons();
			if (state === 'downloading') {
				var text = _('正在下载更新…');
				var bytes = Number(r.bytes) || 0;
				if (bytes > 0)
					text += ' ' + formatBytes(bytes);
				setUpgradeInfo('busy', text);
			} else if (state === 'verifying') {
				setUpgradeInfo('busy', _('下载完成，正在校验更新包…'));
			} else if (state === 'installing') {
				setUpgradeInfo('busy', _('校验通过，正在安装更新…'));
			} else {
				setUpgradeInfo('busy', _('正在重启服务…'));
			}
			return r;
		}
		syncUpgradeButtons();
		if (upgradeStarting)
			return r;
		// Older ctl versions returned a raw file with no task identity. Ignore
		// it here too so a cached LuCI frontend cannot resurrect the old result.
		if (r.schema !== '2' || !r.task_id)
			return r;
		if (state === 'done') {
			// Never claim success for a version other than the running engine.
			if (!r.version || (r.current && r.version !== r.current))
				return r;
			if (upgradeTask === r.task_id && upgradeState === 'done')
				return r;
			upgradeState = 'done';
			upgradeTask = r.task_id;
			window.__omniRelease = null;
			syncUpgradeButtons();
			setUpgradeInfo('ok', _('升级完成，当前版本 %s').format(r.version));
			acknowledgeUpgrade(r.task_id);
		} else if (state === 'failed') {
			if (upgradeTask === r.task_id && upgradeState === 'failed')
				return r;
			upgradeState = 'failed';
			upgradeTask = r.task_id;
			setUpgradeInfo('error', r.error || _('升级失败'));
			acknowledgeUpgrade(r.task_id);
		}
		return r;
	}).catch(function () { return null; });
}

function checkForUpgrade() {
	if (upgradeChecking || upgradeStarting || upgradeActive(upgradeBackend))
		return Promise.resolve();
	upgradeChecking = true;
	window.__omniRelease = null;
	syncUpgradeButtons();
	setUpgradeInfo('busy', _('检查中…'));
	return run([ 'upgrade-check' ]).then(function (out) {
		var r = kv(out);
		if (r.error)
			throw new Error(r.error);
		var current = r.current || st.version || '';
		var latest = r.tag && current && r.tag.replace(/^v/, '') === current;
		if (latest) {
			window.__omniRelease = null;
			setUpgradeInfo('ok', _('已是最新版本 %s（渠道 %s）').format(current, r.channel || 'github'));
		} else {
			window.__omniRelease = r;
			var text = _('发现新版本 %s（当前 %s，渠道 %s）').format(r.tag || '?', current || '?', r.channel || 'github');
			if (r.warn)
				text += ' · ' + r.warn;
			setUpgradeInfo('', text);
		}
	}).catch(function (e) {
		window.__omniRelease = null;
		setUpgradeInfo('error', e.message || String(e));
	}).finally(function () {
		upgradeChecking = false;
		syncUpgradeButtons();
	});
}

function startUpgrade() {
	var r = window.__omniRelease || {};
	if (!r.url) {
		setUpgradeInfo('error', _('请先检查更新'));
		return Promise.resolve();
	}
	var current = r.current || st.version || '';
	if (r.tag && current && r.tag.replace(/^v/, '') === current) {
		window.__omniRelease = null;
		syncUpgradeButtons();
		setUpgradeInfo('ok', _('已是最新版本 %s（渠道 %s）').format(current, r.channel || 'github'));
		return Promise.resolve();
	}
	if (upgradeStarting || upgradeActive(upgradeBackend))
		return Promise.resolve();
	upgradeStarting = true;
	syncUpgradeButtons();
	setUpgradeInfo('busy', _('正在启动升级任务 %s …').format(r.tag || ''));
	return run([ 'upgrade', r.url, r.sha || '', r.tag || '' ])
		.then(function () { return refreshUpgrade(); })
		.catch(function (e) {
			// The dispatch XHR can time out even though the worker started.
			// A live worker owns the state; only report the error if none is active.
			return refreshUpgrade().then(function (currentState) {
				if (!upgradeActive(currentState)) {
					window.__omniRelease = r;
					setUpgradeInfo('error', e.message || String(e));
				}
			});
		}).finally(function () {
			upgradeStarting = false;
			// The first status read may race the detached worker. Read once more
			// after releasing the dispatch guard so an immediate completion is
			// consumed and the old release can never enable another install.
			return refreshUpgrade().then(syncUpgradeButtons);
		});
}

function base() {
	return 'http://' + (st.host || window.location.hostname) + ':' + (st.port || '8089');
}

function consoleUrl() { return base() + '/console'; }
function statusUrl() { return base() + '/status'; }

function tokenModeText() {
	var mode = st.token_mode || 'off';
	return mode === 'off' ? _('关闭') : _('令牌（%s）').format(mode);
}

function actionButton(label, action, kind, id) {
	return E('button', {
		id: id,
		class: 'omni-btn ' + (kind || ''),
		click: ui.createHandlerFn(null, function (ev) {
			// LuCI binds `this` to the handler's first argument (null here),
			// never to the DOM node, so reach the button through the event.
			var btn = ev.currentTarget;
			btn.disabled = true;
			return run([ action ])
				.then(function () { ui.addNotification(null, E('p', _('%s：完成').format(label)), 'info'); })
				.catch(function (e) { ui.addNotification(null, E('p', e.message), 'danger'); })
				.finally(function () { btn.disabled = false; return refresh(); });
		})
	}, [ label ]);
}

function linkButton(label, href, id, solid) {
	return E('a', {
		id: id,
		class: 'omni-linkbtn' + (solid ? ' is-solid' : ''),
		href: href,
		target: '_blank',
		rel: 'noopener noreferrer'
	}, [ label, E('span', { class: 'omni-linkbtn-arrow' }, '↗') ]);
}

function refresh() {
	return run([ 'status' ]).then(function (out) {
		st = kv(out);
		applyState();
	}).catch(function () { /* engine package may be removed mid-session */ });
}

function applyState() {
	var running = st.running === '1';
	var enabled = st.enabled === '1';

	var dot = document.getElementById('omni-dot');
	if (dot) dot.className = 'omni-dot ' + (running ? 'is-ok' : 'is-off');

	var txt = document.getElementById('omni-state-text');
	if (txt) txt.textContent = running ? _('运行中') : _('已停止');

	var meta = document.getElementById('omni-state-meta');
	if (meta) meta.textContent = enabled ? _('开机自启 · 已开启') : _('开机自启 · 已关闭');

	var link = document.getElementById('omni-addr');
	if (link) {
		link.href = consoleUrl();
		link.textContent = (st.host || '?') + ':' + (st.port || '?');
	}

	var c = document.getElementById('omni-console-link');
	if (c) c.href = consoleUrl();
	var s = document.getElementById('omni-status-link');
	if (s) s.href = statusUrl();

	var toggle = document.getElementById('omni-toggle');
	if (toggle) toggle.textContent = enabled ? _('关闭自启') : _('开启自启');

	var startBtn = document.getElementById('omni-btn-start');
	if (startBtn) {
		startBtn.disabled = running;
		startBtn.title = running ? _('服务已在运行') : '';
	}
	var stopBtn = document.getElementById('omni-btn-stop');
	if (stopBtn) {
		stopBtn.disabled = !running;
		stopBtn.title = running ? '' : _('服务已停止');
	}
	var restartBtn = document.getElementById('omni-btn-restart');
	if (restartBtn) {
		restartBtn.disabled = !running;
		restartBtn.title = running ? '' : _('服务已停止，无需重启');
	}

	var port = document.getElementById('omni-port');
	if (port && document.activeElement !== port) port.value = st.port || '8089';
	var version = document.getElementById('omni-version');
	if (version) version.textContent = 'v' + (st.version || '?');
}

function headerCard() {
	var running = st.running === '1';
	var enabled = st.enabled === '1';

	return E('section', { class: 'omni-card omni-hero' }, [
		E('div', { class: 'omni-hero-state' }, [
			E('span', { id: 'omni-dot', class: 'omni-dot ' + (running ? 'is-ok' : 'is-off') }),
			E('div', {}, [
				E('div', { id: 'omni-state-text', class: 'omni-state-text' }, running ? _('运行中') : _('已停止')),
				E('div', { id: 'omni-state-meta', class: 'omni-state-meta' }, enabled ? _('开机自启 · 已开启') : _('开机自启 · 已关闭'))
			])
		]),
		E('div', { class: 'omni-hero-facts' }, [
			E('div', { class: 'omni-fact' }, [
				E('span', { class: 'omni-k' }, _('访问地址')),
				E('span', { class: 'omni-v' }, [
					E('a', { id: 'omni-addr', href: consoleUrl(), target: '_blank', rel: 'noopener noreferrer' },
						[ (st.host || '?') + ':' + (st.port || '?') ])
				])
			]),
			E('div', { class: 'omni-fact' }, [
				E('span', { class: 'omni-k' }, _('鉴权模式')),
				E('span', { class: 'omni-v' }, tokenModeText())
			]),
			E('div', { class: 'omni-fact omni-fact-wide' }, [
				E('span', { class: 'omni-k' }, _('配置文件')),
				E('span', { class: 'omni-v omni-mono' }, st.config || '/etc/omniiptv/config.toml')
			])
		])
	]);
}

function controlCard() {
	var enabled = st.enabled === '1';

	return E('section', { class: 'omni-card' }, [
		E('div', { class: 'omni-card-head' }, [
			E('h3', _('服务控制')),
			E('span', { class: 'omni-muted' }, _('启动、停止或重启引擎进程，自启由 procd 管理。'))
		]),
		E('div', { class: 'omni-actions' }, [
			actionButton(_('启动'), 'start', 'is-primary', 'omni-btn-start'),
			actionButton(_('停止'), 'stop', 'is-danger', 'omni-btn-stop'),
			actionButton(_('重启'), 'restart', '', 'omni-btn-restart'),
			E('button', {
				id: 'omni-toggle',
				class: 'omni-btn',
				click: ui.createHandlerFn(null, function () {
					var next = document.getElementById('omni-toggle').textContent === _('关闭自启') ? 'disable' : 'enable';
					return run([ next ])
						.then(function () { ui.addNotification(null, E('p', _('开机自启已更新')), 'info'); })
						.catch(function (e) { ui.addNotification(null, E('p', e.message), 'danger'); })
						.finally(function () { return refresh(); });
				})
			}, [ enabled ? _('关闭自启') : _('开启自启') ])
		])
	]);
}

function linksCard() {
	return E('section', { class: 'omni-card' }, [
		E('div', { class: 'omni-card-head' }, [
			E('h3', _('快速入口')),
			E('span', { class: 'omni-muted' }, _('在新标签页打开，不打断当前配置。'))
		]),
		E('div', { class: 'omni-links' }, [
			linkButton(_('打开控制台'), consoleUrl(), 'omni-console-link', true),
			linkButton(_('状态页'), statusUrl(), 'omni-status-link', false)
		]),
		E('p', { class: 'omni-muted' }, _('控制台管理频道、接口与播放源；状态页展示实时播放与资源占用。'))
	]);
}

function tokenCard() {
	return E('section', { class: 'omni-card' }, [
		E('div', { class: 'omni-card-head' }, [
			E('h3', _('管理令牌')),
			E('span', { class: 'omni-muted' }, _('来自 [server] admin_token，仅本地登录后可查看。'))
		]),
		E('div', { class: 'omni-token-row' }, [
			E('code', { id: 'omni-token', class: 'omni-token' }, '••••••••••••'),
			E('button', {
				class: 'omni-btn omni-btn-sm',
				click: ui.createHandlerFn(null, function (ev) {
					var code = document.getElementById('omni-token');
					if (code.dataset.shown === '1') {
						code.textContent = '••••••••••••';
						code.dataset.shown = '0';
						ev.target.textContent = _('查看');
						return;
					}
					return run([ 'token' ]).then(function (out) {
						var t = kv(out);
						code.textContent = t.token || _('（未设置）');
						code.dataset.shown = '1';
						ev.target.textContent = _('隐藏');
					});
				})
			}, [ _('查看') ])
		]),
		E('p', { class: 'omni-hint' }, _('控制台与 API 请求需要此令牌（admin_token）。'))
	]);
}

function portCard() {
	return E('section', { class: 'omni-card' }, [
		E('div', { class: 'omni-card-head' }, [
			E('h3', _('访问端口')),
			E('span', { class: 'omni-muted' }, _('修改后引擎会自动重启。'))
		]),
		E('div', { class: 'omni-port-row' }, [
			E('input', { id: 'omni-port', class: 'omni-input', type: 'number', min: 1, max: 65535, value: st.port || '8089' }),
			E('button', {
				class: 'omni-btn is-primary',
				click: ui.createHandlerFn(null, function () {
					var v = document.getElementById('omni-port').value;
					return run([ 'set-port', v ])
						.then(function (out) {
							var r = kv(out);
							if (r.error) throw new Error(r.error);
							ui.addNotification(null, E('p', _('端口已改为 %s，服务已重启').format(r.port)), 'info');
							location.reload();
						})
						.catch(function (e) { ui.addNotification(null, E('p', e.message), 'danger'); });
				})
			}, [ _('保存并重启') ])
		])
	]);
}

function upgradeCard() {
	return E('section', { class: 'omni-card' }, [
		E('div', { class: 'omni-card-head' }, [
			E('h3', _('升级')),
			E('span', { class: 'omni-muted' }, _('从 GitHub Release 取与当前架构匹配的包；直连不可达时自动改走 ghfast.top / gh-proxy.com 镜像，校验 sha256 后替换并迁移配置。'))
		]),
		E('div', { id: 'omni-upgrade-info', class: 'omni-upgrade-info' }, _('尚未检查更新')),
		E('div', { class: 'omni-actions' }, [
			E('button', {
				id: 'omni-upgrade-check',
				class: 'omni-btn',
				click: ui.createHandlerFn(null, checkForUpgrade)
			}, [ _('检查更新') ]),
			E('button', {
				id: 'omni-upgrade-install',
				class: 'omni-btn is-primary',
				disabled: true,
				click: ui.createHandlerFn(null, startUpgrade)
			}, [ _('安装更新') ])
		]),
		E('div', { class: 'omni-danger-zone' }, [
			E('span', { class: 'omni-muted' }, _('卸载会保留 /etc/omniiptv/config.toml 备份。')),
			E('button', {
				class: 'omni-btn is-danger omni-btn-sm',
				click: ui.createHandlerFn(null, function () {
					if (!confirm(_('卸载 OmniIPTV 引擎与 LuCI 页面？配置文件会被保留备份。')))
						return;
					return run([ 'uninstall' ]).then(function () {
						alert(_('已卸载，页面即将失效'));
						location.href = '/cgi-bin/luci/admin';
					});
				})
			}, [ _('卸载') ])
		])
	]);
}

function shellCss() {
	return [
		'.omni-shell{--omni-bg:#f5f6f8;--omni-card:#fff;--omni-line:#e6e8ee;--omni-text:#1f2329;--omni-muted:#6b7280;--omni-accent:#1668dc;--omni-ok:#159a52;--omni-danger:#d4380d;' +
			'font-size:14px;color:var(--omni-text);max-width:980px}',
		'.omni-shell *{box-sizing:border-box}',
		'.omni-shell .omni-pagehead{display:flex;align-items:baseline;gap:10px;flex-wrap:wrap;margin:2px 0 14px}',
		'.omni-shell .omni-pagehead h2{font-size:20px;font-weight:650;margin:0;letter-spacing:.2px}',
		'.omni-shell .omni-chip{font-size:12px;padding:1px 8px;border-radius:999px;background:#eef3ff;color:#1a55c0;border:1px solid #dbe4ff}',
		'.omni-shell .omni-pagehead .omni-sub{font-size:13px;color:var(--omni-muted);margin-left:auto;width:100%}',
		'.omni-shell .omni-card{background:var(--omni-card);border:1px solid var(--omni-line);border-radius:12px;padding:16px 18px;margin:0 0 14px}',
		'.omni-shell .omni-hero{display:flex;gap:28px;align-items:center;flex-wrap:wrap}',
		'.omni-shell .omni-hero-state{display:flex;align-items:center;gap:12px;min-width:190px}',
		'.omni-shell .omni-dot{width:10px;height:10px;border-radius:50%;box-shadow:0 0 0 4px rgba(21,154,82,.14)}',
		'.omni-shell .omni-dot.is-ok{background:var(--omni-ok)}',
		'.omni-shell .omni-dot.is-off{background:#b0b6c0;box-shadow:0 0 0 4px rgba(107,114,128,.14)}',
		'.omni-shell .omni-state-text{font-size:18px;font-weight:650;line-height:1.2}',
		'.omni-shell .omni-state-meta{font-size:12px;color:var(--omni-muted);margin-top:3px}',
		'.omni-shell .omni-hero-facts{display:grid;grid-template-columns:repeat(2,minmax(150px,1fr));gap:10px 28px;flex:1 1 380px}',
		'.omni-shell .omni-fact{display:flex;flex-direction:column;gap:2px;min-width:0}',
		'.omni-shell .omni-fact-wide{grid-column:1/-1}',
		'.omni-shell .omni-k{font-size:12px;color:var(--omni-muted)}',
		'.omni-shell .omni-v{font-size:14px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}',
		'.omni-shell .omni-v a{color:var(--omni-accent);text-decoration:none;border-bottom:1px dashed currentColor}',
		'.omni-shell .omni-mono{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12.5px;color:#3c4350}',
		'.omni-shell .omni-card-head{display:flex;align-items:baseline;justify-content:space-between;gap:12px;flex-wrap:wrap;margin-bottom:12px}',
		'.omni-shell h3{font-size:15px;font-weight:620;margin:0}',
		'.omni-shell .omni-muted{font-size:12.5px;color:var(--omni-muted);margin:0;line-height:1.65}',
		'.omni-shell .omni-actions{display:flex;gap:10px;flex-wrap:wrap;align-items:center;margin-top:12px}',
		'.omni-shell .omni-card-head .omni-muted{font-size:12.5px}',
		'.omni-shell .omni-btn{appearance:none;border:1px solid #d4d8e0;background:#fff;color:#2b3038;font-size:13px;line-height:1;padding:9px 16px;border-radius:8px;cursor:pointer;transition:border-color .15s,background .15s,box-shadow .15s}',
		'.omni-shell .omni-btn:hover{border-color:#b9bfcb;background:#fafbfc}',
		'.omni-shell .omni-btn:focus-visible{outline:none;box-shadow:0 0 0 3px rgba(22,104,220,.22);border-color:var(--omni-accent)}',
		'.omni-shell .omni-btn:disabled{opacity:.55;cursor:progress}',
		'.omni-shell .omni-btn.is-primary:disabled{background:#eef1f5;border-color:#e2e5ea;color:#9aa1ad;opacity:1;cursor:not-allowed}',
		'.omni-shell .omni-btn.is-danger:disabled{background:#fff;border-color:#eceef2;color:#b6bcc6;opacity:1;cursor:not-allowed}',
		'.omni-shell .omni-btn-sm{padding:6px 12px;font-size:12.5px}',
		'.omni-shell .omni-btn.is-primary{background:var(--omni-accent);border-color:var(--omni-accent);color:#fff}',
		'.omni-shell .omni-btn.is-primary:hover{background:#1157bb;border-color:#1157bb}',
		'.omni-shell .omni-btn.is-danger{color:var(--omni-danger);border-color:#f0c3b6;background:#fff}',
		'.omni-shell .omni-btn.is-danger:hover{background:#fff4f0;border-color:#e5a390}',
		'.omni-shell .omni-links{display:flex;gap:10px;flex-wrap:wrap;margin-bottom:10px}',
		'.omni-shell .omni-linkbtn{display:inline-flex;align-items:center;gap:8px;padding:10px 16px;border-radius:8px;background:#f2f6ff;border:1px solid #d6e2ff;color:#1652bd;font-size:13.5px;font-weight:550;text-decoration:none;transition:background .15s,border-color .15s}',
		'.omni-shell .omni-linkbtn:hover{background:#e8f0ff;border-color:#b9cdff;color:#0f439c}',
		'.omni-shell .omni-linkbtn.is-solid{background:var(--omni-accent);border-color:var(--omni-accent);color:#fff}',
		'.omni-shell .omni-linkbtn.is-solid:hover{background:#1157bb;border-color:#1157bb;color:#fff}',
		'.omni-shell .omni-linkbtn:focus-visible{outline:none;box-shadow:0 0 0 3px rgba(22,104,220,.22)}',
		'.omni-shell .omni-linkbtn-arrow{font-size:13px;opacity:.75}',
		'.omni-shell .omni-token-row{display:flex;align-items:center;gap:10px;flex-wrap:wrap}',
		'.omni-shell .omni-token{background:#f3f4f6;border:1px solid #e5e7eb;border-radius:8px;padding:7px 12px;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12.5px;color:#374151;max-width:70%;overflow:auto;white-space:nowrap}',
		'.omni-shell .omni-hint{font-size:12px;color:var(--omni-muted);margin:8px 0 0}',
		'.omni-shell .omni-port-row{display:flex;gap:10px;align-items:center;flex-wrap:wrap}',
		'.omni-shell .omni-input{width:110px;padding:8px 10px;border:1px solid #d4d8e0;border-radius:8px;font-size:13px;color:var(--omni-text)}',
		'.omni-shell .omni-input:focus{outline:none;border-color:var(--omni-accent);box-shadow:0 0 0 3px rgba(22,104,220,.18)}',
		'.omni-shell .omni-upgrade-info{font-size:13px;color:var(--omni-muted);background:#f7f8fa;border:1px solid #eceef2;border-radius:8px;padding:9px 12px;margin:2px 0 2px}',
		'.omni-shell .omni-upgrade-info.is-busy{color:#1652bd;background:#f2f6ff;border-color:#d6e2ff}',
		'.omni-shell .omni-upgrade-info.is-ok{color:#157347;background:#f0f9f3;border-color:#cfe9d8}',
		'.omni-shell .omni-upgrade-info.is-error{color:#b42318;background:#fef3f2;border-color:#f5d3cf}',
		'.omni-shell .omni-danger-zone{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;border-top:1px dashed #e3e6ec;margin-top:16px;padding-top:12px}',
		'.omni-shell .omni-foot{font-size:12px;color:#5b636f;margin-top:16px}',
		'.omni-shell .omni-foot code{background:#f3f4f6;border-radius:6px;padding:2px 6px;font-size:11.5px;color:#4a525e}',
		'@media (max-width:720px){.omni-shell .omni-hero{gap:16px}.omni-shell .omni-hero-facts{grid-template-columns:1fr}.omni-shell .omni-card-head{flex-direction:column;gap:4px}.omni-shell .omni-links{flex-direction:column}.omni-shell .omni-linkbtn{justify-content:center}.omni-shell .omni-danger-zone{flex-direction:column;align-items:flex-start}}'
	].join('\n');
}

return view.extend({
	load: function () {
		return run([ 'status' ]).then(kv);
	},

	render: function (data) {
		st = data || {};

		poll.add(function () { return refresh(); }, 5);
		poll.add(function () { return refreshUpgrade(); }, 2);
		setTimeout(applyState, 0);
		refreshUpgrade();

		return E('div', { class: 'omni-shell' }, [
			E('style', {}, [ shellCss() ]),
			E('div', { class: 'omni-pagehead' }, [
				E('h2', [ 'OmniIPTV 引擎' ]),
				E('span', { id: 'omni-version', class: 'omni-chip' }, 'v' + (st.version || '?')),
				E('span', { class: 'omni-sub' }, _('IPTV 组播网关 · 本地服务控制'))
			]),
			headerCard(),
			linksCard(),
			controlCard(),
			tokenCard(),
			portCard(),
			upgradeCard(),
			E('p', { class: 'omni-foot' }, [
				_('命令行等价入口：'),
				E('code', {}, '/usr/libexec/omniiptvctl status | start | stop | restart | enable | set-port | check | migrate | upgrade')
			])
		]);
	},

	handleSave: null,
	handleReset: null,
	handleSaveApply: null
});
