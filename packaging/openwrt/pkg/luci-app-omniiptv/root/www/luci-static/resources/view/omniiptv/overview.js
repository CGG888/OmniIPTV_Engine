'use strict';
'require view';
'require fs';
'require poll';
'require ui';

/*
 * OmniIPTV lifecycle shell.
 *
 * The page is deliberately thin: everything goes through
 * /usr/libexec/omniiptvctl (one `key=value` line per fact), which owns the
 * init.d calls, the config file and the upgrade download. That keeps the
 * privileged surface small and testable from the command line.
 */

var CTL = '/usr/libexec/omniiptvctl';
var PACKAGE = 'luci-app-omniiptv';

var st = {};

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

function badge(ok, text) {
	return E('span', {
		class: 'omni-badge ' + (ok ? 'omni-ok' : 'omni-off')
	}, [ '● ' + text ]);
}

function actionButton(label, action, extraClass) {
	return E('button', {
		class: 'btn cbi-button ' + (extraClass || 'cbi-button-action'),
		click: ui.createHandlerFn(null, function () {
			this.disabled = true;
			return run([ action ])
				.then(function () { ui.addNotification(null, E('p', _('%s: done').format(label)), 'info'); })
				.catch(function (e) { ui.addNotification(null, E('p', e.message), 'danger'); })
				.finally(function () { this.disabled = false; return refresh(); }.bind(this));
		})
	}, [ label ]);
}

function refresh() {
	return run([ 'status' ]).then(function (out) {
		st = kv(out);
		var running = st.running === '1';
		var enabled = st.enabled === '1';
		var r = document.getElementById('omni-state-badge');
		var e = document.getElementById('omni-enabled-badge');
		if (r) { r.textContent = '● ' + (running ? _('运行中') : _('已停止')); r.className = 'omni-badge ' + (running ? 'omni-ok' : 'omni-off'); }
		if (e) { e.textContent = '● ' + (enabled ? _('开机自启开') : _('开机自启关')); e.className = 'omni-badge ' + (enabled ? 'omni-ok' : 'omni-off'); }
	}).catch(function () { /* the engine package may be removed mid-session */ });
}

function tokenCard() {
	return E('div', { class: 'cbi-section omni-card' }, [
		E('h3', _('管理令牌')),
		E('p', { class: 'omni-muted' }, _('令牌保存在 /etc/omniiptv/config.toml 的 [server] admin_token，仅本地登录后可查看。')),
		E('div', { class: 'omni-token-row' }, [
			E('code', { id: 'omni-token' }, '••••••••'),
			E('button', {
				class: 'btn cbi-button',
				click: ui.createHandlerFn(null, function (ev) {
					var code = document.getElementById('omni-token');
					if (code.dataset.shown === '1') {
						code.textContent = '••••••••';
						code.dataset.shown = '0';
						ev.target.textContent = _('查看');
						return;
					}
					return run([ 'token' ]).then(function (out) {
						var t = kv(out);
						code.textContent = t.token || '（未设置）';
						code.dataset.shown = '1';
						ev.target.textContent = _('隐藏');
					});
				})
			}, [ '查看' ])
		])
	]);
}

function portCard() {
	return E('div', { class: 'cbi-section omni-card' }, [
		E('h3', _('访问地址与端口')),
		E('p', { class: 'omni-muted', id: 'omni-url' }, ''),
		E('div', { class: 'omni-row' }, [
			E('label', { for: 'omni-port' }, _('端口')),
			E('input', { id: 'omni-port', type: 'number', min: 1, max: 65535, value: st.port || '8089' }),
			E('button', {
				class: 'btn cbi-button cbi-button-apply',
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
	return E('div', { class: 'cbi-section omni-card' }, [
		E('h3', _('升级')),
		E('p', { class: 'omni-muted' }, _('从 GitHub Release 下载与当前架构匹配的 tar.gz，校验 sha256 后替换二进制并迁移配置。')),
		E('div', { id: 'omni-upgrade-info', class: 'omni-muted' }, ''),
		E('div', { class: 'omni-row' }, [
			E('button', {
				class: 'btn cbi-button',
				click: ui.createHandlerFn(null, function () {
					var info = document.getElementById('omni-upgrade-info');
					info.textContent = _('检查中…');
					return run([ 'upgrade-check' ]).then(function (out) {
						var r = kv(out);
						if (r.error) { info.textContent = r.error; return; }
						window.__omniRelease = r;
						if (r.tag && r.current && r.tag.replace(/^v/, '') === r.current)
							info.textContent = _('已是最新版本 %s（渠道 %s）').format(r.current, r.channel);
						else
							info.textContent = _('发现新版本 %s（当前 %s，渠道 %s）').format(r.tag || '?', r.current || '?', r.channel);
					}).catch(function (e) { info.textContent = e.message; });
				})
			}, [ _('检查更新') ]),
			E('button', {
				class: 'btn cbi-button cbi-button-apply',
				click: ui.createHandlerFn(null, function () {
					var r = window.__omniRelease || {};
					var info = document.getElementById('omni-upgrade-info');
					if (!r.url) { info.textContent = _('先点“检查更新”'); return; }
					info.textContent = _('下载并安装 %s …').format(r.tag);
					return run([ 'upgrade', r.url, r.sha || '' ])
						.then(function (out) {
							var x = kv(out);
							if (x.error) throw new Error(x.error);
							info.textContent = _('升级完成，当前版本 %s').format(x.version || '?');
							setTimeout(function () { location.reload(); }, 800);
						})
						.catch(function (e) { info.textContent = e.message; });
				})
			}, [ _('安装更新') ])
		]),
		E('hr'),
		E('button', {
			class: 'btn cbi-button cbi-button-remove',
			click: ui.createHandlerFn(null, function () {
				if (!confirm(_('卸载 OmniIPTV 引擎与 LuCI 页面？配置文件 /etc/omniiptv/config.toml 会被保留备份。')))
					return;
				return run([ 'uninstall' ]).then(function () {
					alert(_('已卸载，页面即将失效'));
					location.href = '/cgi-bin/luci/admin';
				});
			})
		}, [ _('卸载') ])
	]);
}

return view.extend({
	load: function () {
		return run([ 'status' ]).then(kv);
	},

	render: function (data) {
		st = data || {};
		var running = st.running === '1';
		var enabled = st.enabled === '1';
		var self = this;

		poll.add(function () { return refresh(); }, 5);

		var urlText = 'http://' + (st.host || '?') + ':' + (st.port || '?') + '/console';
		setTimeout(function () {
			var el = document.getElementById('omni-url');
			if (el) el.textContent = _('控制台：%s　状态页：http://%s:%s/status').format(urlText, st.host || '?', st.port || '?');
		}, 0);

		return E('div', { class: 'cbi-map omni-shell' }, [
			E('style', {}, [
				'.omni-shell .omni-card{margin-bottom:16px;padding:14px 16px;border:1px solid #d6d9de;border-radius:10px;background:#fff}' +
				'.omni-shell h3{margin:0 0 10px;font-size:15px}' +
				'.omni-shell .omni-muted{color:#6b7280;font-size:12px;margin:4px 0 10px}' +
				'.omni-shell .omni-row{display:flex;align-items:center;gap:8px;flex-wrap:wrap}' +
				'.omni-shell .omni-row input{width:110px;padding:4px 6px}' +
				'.omni-shell .omni-badge{display:inline-block;padding:2px 10px;border-radius:10px;font-size:12px;margin-right:8px}' +
				'.omni-shell .omni-ok{background:#e7f6ec;color:#1b7f3b;border:1px solid #bfe5cc}' +
				'.omni-shell .omni-off{background:#fdeceb;color:#b3261e;border:1px solid #f6cfcb}' +
				'.omni-shell .omni-token-row{display:flex;align-items:center;gap:8px}' +
				'.omni-shell .omni-token-row code{background:#f4f5f7;padding:3px 8px;border-radius:6px;font-size:12px;max-width:60%;overflow:auto}' +
				'.omni-shell .omni-actions{display:flex;gap:8px;flex-wrap:wrap;margin-top:10px}' +
				'.omni-shell .omni-version{color:#6b7280;font-size:12px;margin-left:auto}' +
				'.omni-shell .cbi-section{box-shadow:none}'
			].join('\n')),
			E('div', { class: 'omni-card' }, [
				E('h3', [ _('OmniIPTV 引擎'), E('span', { class: 'omni-version' }, 'v' + (st.version || '?')) ]),
				E('div', { class: 'omni-row' }, [
					E('span', { id: 'omni-state-badge', class: 'omni-badge ' + (running ? 'omni-ok' : 'omni-off') }, '● ' + (running ? _('运行中') : _('已停止'))),
					E('span', { id: 'omni-enabled-badge', class: 'omni-badge ' + (enabled ? 'omni-ok' : 'omni-off') }, '● ' + (enabled ? _('开机自启开') : _('开机自启关')))
				]),
				E('div', { class: 'omni-actions' }, [
					E('button', { class: 'btn cbi-button cbi-button-action', click: ui.createHandlerFn(null, function () { return run([ 'start' ]).then(refresh); }) }, [ _('启动') ]),
					E('button', { class: 'btn cbi-button cbi-button-reset', click: ui.createHandlerFn(null, function () { return run([ 'stop' ]).then(refresh); }) }, [ _('停止') ]),
					E('button', { class: 'btn cbi-button', click: ui.createHandlerFn(null, function () { return run([ 'restart' ]).then(refresh); }) }, [ _('重启') ]),
					E('button', { class: 'btn cbi-button', click: ui.createHandlerFn(null, function () { return run([ enabled ? 'disable' : 'enable' ]).then(refresh); }) }, [ enabled ? _('关闭自启') : _('开启自启') ])
				])
			]),
			portCard(),
			tokenCard(),
			upgradeCard(),
			E('p', { class: 'omni-muted' }, _('命令行等价入口：/usr/libexec/omniiptvctl status | start | stop | restart | enable | disable | set-port <port> | check | migrate | upgrade-check | upgrade <url> <sha256>'))
		]);
	},

	handleSave: null,
	handleReset: null,
	handleSaveApply: null
});
