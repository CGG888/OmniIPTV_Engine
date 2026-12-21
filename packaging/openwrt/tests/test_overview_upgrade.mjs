// Offline LuCI regression tests for upgrade status ownership and one-shot acks.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const sourcePath = fileURLToPath(new URL('../pkg/luci-app-omniiptv/root/www/luci-static/resources/view/omniiptv/overview.js', import.meta.url));
const source = fs.readFileSync(sourcePath, 'utf8');
const instrumented = source
	.replace('return view.extend({', 'var exportedView = view.extend({')
	.replace(/\n\}\);\s*$/, `\n});
return {
	refreshUpgrade: refreshUpgrade,
	checkForUpgrade: checkForUpgrade,
	startUpgrade: startUpgrade,
	syncUpgradeButtons: syncUpgradeButtons,
	getState: function () {
		return {
			upgradeState: upgradeState,
			upgradeTask: upgradeTask,
			upgradeBackend: upgradeBackend,
			upgradeChecking: upgradeChecking,
			upgradeStarting: upgradeStarting
		};
	},
	setState: function (value) { st = value || {}; }
};`);
assert.notEqual(instrumented, source, 'test instrumentation must find the view export');

function harness() {
	const elements = {
		'omni-version': { textContent: 'v0.1.9' },
		'omni-upgrade-info': { className: 'omni-upgrade-info', textContent: '尚未检查更新' },
		'omni-upgrade-check': { disabled: false },
		'omni-upgrade-install': { disabled: true }
	};
	const document = { getElementById: (id) => elements[id] || null, activeElement: null };
	const windowObj = {};
	const calls = [];
	const handlers = {
		'upgrade-status': () => response('current=0.1.9\nstate=idle\nbytes=0'),
		'upgrade-check': () => response('tag=v0.1.10\ncurrent=0.1.9\nchannel=github\nurl=https://example.test/update.tgz\nsha=abc123'),
		'upgrade': () => response('started=1\nstate=downloading\ntask_id=T1'),
		'upgrade-ack': () => response('acked=1')
	};
	const fsObj = {
		exec(file, args) {
			calls.push({ file, args: args.slice() });
			return Promise.resolve(handlers[args[0]](args));
		}
	};
	const poll = { add() {} };
	const ui = { createHandlerFn: (_scope, fn) => fn, addNotification() {} };
	function _(text) {
		const value = new String(text);
		value.format = (...args) => text.replace(/%s/g, () => String(args.shift()));
		return value;
	}
	function E(tag, attrs, children) { return { tag, attrs, children }; }
	const view = { extend: (obj) => obj };
	const api = new Function(
		'fs', 'poll', 'ui', 'E', '_', 'view', 'document', 'window',
		`${instrumented}`
	)(fsObj, poll, ui, E, _, view, document, windowObj);
	return {
		api,
		elements,
		window: windowObj,
		calls,
		handlers,
		actions: (name) => calls.filter((call) => call.args[0] === name),
		info: () => String(elements['omni-upgrade-info'].textContent),
		infoKind: () => elements['omni-upgrade-info'].className,
		release: () => windowObj.__omniRelease
	};
}

function response(stdout, code = 0, stderr = '') {
	return { code, stdout, stderr };
}

function terminalDone(task, current = '0.1.10') {
	return `current=${current}\nschema=2\ntask_id=${task}\nstarted_at=1\nupdated_at=2\ntarget_version=0.1.10\nstate=done\nversion=${current}\nerror=\nbytes=0`;
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

test('a newer release survives idle polling and enables install', async () => {
	const h = harness();
	await h.api.refreshUpgrade();
	await h.api.checkForUpgrade();
	assert.match(h.info(), /发现新版本 v0\.1\.10/);
	assert.equal(h.release().url, 'https://example.test/update.tgz');
	assert.equal(h.elements['omni-upgrade-install'].disabled, false);
	await h.api.refreshUpgrade();
	assert.match(h.info(), /发现新版本 v0\.1\.10/);
	assert.equal(h.elements['omni-upgrade-install'].disabled, false);
	assert.equal(h.elements['omni-upgrade-check'].disabled, false);
});

test('the latest version stays reported as latest after an idle poll', async () => {
	const h = harness();
	h.handlers['upgrade-check'] = () => response('tag=v0.1.9\ncurrent=0.1.9\nchannel=github');
	await h.api.checkForUpgrade();
	assert.match(h.info(), /已是最新版本 0\.1\.9/);
	assert.match(h.infoKind(), /is-ok/);
	assert.equal(h.release(), null);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	await h.api.refreshUpgrade();
	assert.match(h.info(), /已是最新版本 0\.1\.9/);
});

test('an idle poll completing during a network check cannot overwrite its result', async () => {
	const h = harness();
	let resolveCheck;
	h.handlers['upgrade-check'] = () => new Promise((resolve) => { resolveCheck = resolve; });
	const checking = h.api.checkForUpgrade();
	assert.match(h.info(), /检查中/);
	assert.equal(h.elements['omni-upgrade-check'].disabled, true);
	await h.api.refreshUpgrade();
	assert.match(h.info(), /检查中/);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	resolveCheck(response('tag=v0.1.10\ncurrent=0.1.9\nchannel=github\nurl=https://example.test/update.tgz'));
	await checking;
	assert.match(h.info(), /发现新版本 v0\.1\.10/);
	assert.equal(h.elements['omni-upgrade-check'].disabled, false);
	assert.equal(h.elements['omni-upgrade-install'].disabled, false);
});

test('an immediate worker completion is consumed once and never leaves install armed', async () => {
	const h = harness();
	h.window.__omniRelease = { url: 'https://example.test/update.tgz', sha: 'abc', tag: 'v0.1.10', current: '0.1.9' };
	h.api.setState({ version: '0.1.9' });
	h.handlers['upgrade'] = () => {
		h.handlers['upgrade-status'] = () => response(terminalDone('T1'));
		return response('started=1\nstate=downloading\ntask_id=T1');
	};
	await h.api.startUpgrade();
	await flush();
	assert.equal(h.info(), '升级完成，当前版本 0.1.10');
	assert.match(h.infoKind(), /is-ok/);
	assert.equal(h.elements['omni-version'].textContent, 'v0.1.10');
	assert.equal(h.release(), null);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	assert.deepEqual(h.actions('upgrade-ack').map((call) => call.args), [['upgrade-ack', 'T1']]);
	assert.equal(h.api.getState().upgradeTask, 'T1');

	const before = h.actions('upgrade-ack').length;
	h.elements['omni-upgrade-info'].textContent = 'sentinel';
	await h.api.refreshUpgrade();
	assert.equal(h.info(), 'sentinel', 'same terminal task must not repaint');
	assert.equal(h.actions('upgrade-ack').length, before, 'same terminal task must not be acknowledged twice');
});

test('active worker progress disables controls and terminal done clears the release', async () => {
	const h = harness();
	h.api.setState({ version: '0.1.9' });
	h.window.__omniRelease = { url: 'https://example.test/update.tgz', sha: 'abc', tag: 'v0.1.10' };
	h.handlers['upgrade-status'] = () => response('current=0.1.9\nschema=2\ntask_id=T3\nstate=downloading\nbytes=5242880');
	await h.api.refreshUpgrade();
	assert.equal(h.info(), '正在下载更新… 5.0 MB');
	assert.match(h.infoKind(), /is-busy/);
	assert.equal(h.elements['omni-upgrade-check'].disabled, true);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	assert.equal(h.api.getState().upgradeTask, 'T3');
	assert.equal(h.actions('upgrade-ack').length, 0);

	h.handlers['upgrade-status'] = () => response(terminalDone('T3'));
	await h.api.refreshUpgrade();
	await flush();
	assert.equal(h.info(), '升级完成，当前版本 0.1.10');
	assert.equal(h.elements['omni-upgrade-check'].disabled, false);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	assert.equal(h.release(), null);
	assert.equal(h.actions('upgrade-ack').length, 1);
});

test('failed terminal task is shown once, acknowledged, and keeps the release for retry', async () => {
	const h = harness();
	h.api.setState({ version: '0.1.9' });
	const release = { url: 'https://example.test/update.tgz', sha: 'abc', tag: 'v0.1.10' };
	h.window.__omniRelease = release;
	h.handlers['upgrade-status'] = () => response('current=0.1.9\nschema=2\ntask_id=T2\nstate=failed\nerror=sha256 mismatch\nbytes=0');
	await h.api.refreshUpgrade();
	await flush();
	assert.equal(h.info(), 'sha256 mismatch');
	assert.match(h.infoKind(), /is-error/);
	assert.equal(h.release(), release);
	assert.equal(h.elements['omni-upgrade-install'].disabled, false);
	assert.deepEqual(h.actions('upgrade-ack').map((call) => call.args), [['upgrade-ack', 'T2']]);
	h.elements['omni-upgrade-info'].textContent = 'sentinel';
	await h.api.refreshUpgrade();
	assert.equal(h.info(), 'sentinel');
	assert.equal(h.actions('upgrade-ack').length, 1);
});

test('legacy completion and mismatched v2 done are ignored without acknowledgement', async () => {
	const h = harness();
	h.window.__omniRelease = { url: 'https://example.test/update.tgz', tag: 'v0.1.10' };
	h.elements['omni-upgrade-info'].textContent = 'sentinel';
	h.handlers['upgrade-status'] = () => response('current=0.1.9\nstate=done\nversion=0.1.8\nerror=\nbytes=0');
	await h.api.refreshUpgrade();
	assert.equal(h.info(), 'sentinel');
	assert.notEqual(h.release(), null);
	assert.equal(h.actions('upgrade-ack').length, 0);

	h.handlers['upgrade-status'] = () => response('current=0.1.9\nschema=2\ntask_id=OLD\nstate=done\nversion=0.1.8\nerror=\nbytes=0');
	await h.api.refreshUpgrade();
	assert.equal(h.info(), 'sentinel');
	assert.equal(h.actions('upgrade-ack').length, 0);
	assert.equal(h.api.getState().upgradeTask, '');
});

test('installing the version already reported by the release is rejected locally', async () => {
	const h = harness();
	h.api.setState({ version: '0.1.9' });
	h.window.__omniRelease = { url: 'https://example.test/update.tgz', tag: 'v0.1.9', current: '0.1.9' };
	await h.api.startUpgrade();
	assert.equal(h.actions('upgrade').length, 0);
	assert.match(h.info(), /已是最新版本 0\.1\.9/);
	assert.equal(h.release(), null);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
});

test('check failure is visible and is not replaced by an idle poll', async () => {
	const h = harness();
	h.handlers['upgrade-check'] = () => response('error=network unavailable', 1);
	await h.api.checkForUpgrade();
	assert.match(h.info(), /network unavailable/);
	assert.match(h.infoKind(), /is-error/);
	assert.equal(h.release(), null);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	assert.equal(h.elements['omni-upgrade-check'].disabled, false);
	await h.api.refreshUpgrade();
	assert.match(h.info(), /network unavailable/);
});

test('a timed-out dispatch does not overwrite the state of a live worker', async () => {
	const h = harness();
	h.api.setState({ version: '0.1.9' });
	const release = { url: 'https://example.test/update.tgz', sha: 'abc', tag: 'v0.1.10' };
	h.window.__omniRelease = release;
	h.handlers['upgrade'] = () => response('', 1, 'rpc timed out');
	h.handlers['upgrade-status'] = () => response('current=0.1.9\nschema=2\ntask_id=T4\nstate=downloading\nbytes=1024');
	await h.api.startUpgrade();
	assert.equal(h.info(), '正在下载更新… 1 KB');
	assert.match(h.infoKind(), /is-busy/);
	assert.equal(h.release(), release);
	assert.equal(h.elements['omni-upgrade-check'].disabled, true);
	assert.equal(h.elements['omni-upgrade-install'].disabled, true);
	assert.equal(h.actions('upgrade-ack').length, 0);
});

test('a rejected dispatch with no live worker restores the release and shows the error', async () => {
	const h = harness();
	h.api.setState({ version: '0.1.9' });
	const release = { url: 'https://example.test/update.tgz', sha: 'abc', tag: 'v0.1.10' };
	h.window.__omniRelease = release;
	h.handlers['upgrade'] = () => response('error=invalid target version', 1);
	await h.api.startUpgrade();
	assert.match(h.info(), /invalid target version/);
	assert.match(h.infoKind(), /is-error/);
	assert.equal(h.release(), release);
	assert.equal(h.elements['omni-upgrade-check'].disabled, false);
	assert.equal(h.elements['omni-upgrade-install'].disabled, false);
});
