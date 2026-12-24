// Console EPG / logo regression tests. The browser exposes the fragment as
// globals, so load it in a VM with only the DOM touchpoints used at import.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const source = readFileSync(new URL('../ui/console/09_epg.js', import.meta.url), 'utf8');
const context = vm.createContext({
  document: { addEventListener() {}, getElementById() { return null; } },
  window: {},
  setTimeout,
  clearTimeout,
  Date,
  console,
});
vm.runInContext(source, context, { filename: '09_epg.js' });

test('EPG helpers escape content and describe unusable logo states', () => {
  assert.equal(context.epgEsc('<img src=x onerror="x">&\''), '&lt;img src=x onerror=&quot;x&quot;&gt;&amp;&#39;');
  assert.match(context.epgLogoBadge({ has_url: false, status: 'ok' }), />无 URL<\/span>$/);
  assert.match(context.epgLogoBadge({ has_url: true, status: 'missing' }), /b-red">缺失<\/span>$/);
  assert.match(context.epgLogoBadge({ has_url: true, status: '<bad>' }), /b-gray">&lt;bad&gt;<\/span>$/);
});

test('logo filters keep status and no-URL semantics and paginate the result', () => {
  context.epgLogosAll = [
    { has_url: false, status: 'ok' },
    { has_url: true, status: 'ok' },
    { has_url: true, status: 'missing' },
    { has_url: true, status: 'pending' },
  ];
  context.epgLogoLimit = 2;
  context.epgLogoFilter = 'all';
  assert.equal(context.epgLogoFiltered().length, 4);
  assert.equal(context.epgLogoPages(4), 2);
  context.epgLogoFilter = 'no_url';
  assert.equal(context.epgLogoFiltered().length, 1);
  context.epgLogoFilter = 'ok';
  assert.equal(context.epgLogoFiltered().length, 1, 'rows without a URL do not count as usable');
  context.epgLogoFilter = 'missing';
  assert.equal(context.epgLogoFiltered()[0].status, 'missing');
  context.epgLogoLimit = 1e9;
  assert.equal(context.epgLogoPages(4), 1);
});

test('job actions keep start/cancel availability aligned with job state', () => {
  const running = context.epgJobActionsHtml({ state: 'running', running_provider_id: 7 });
  assert.match(running, /is-running/);
  assert.match(running, /正在抓取/);
  assert.match(running, /正在处理 数据源 #7/);
  assert.match(running, /disabled onclick="epgFetchAll\(\)"/);
  assert.match(running, /onclick="epgCancel\(\)">取消抓取<\/button>/);

  const idle = context.epgJobActionsHtml({ state: 'idle' });
  assert.match(idle, /onclick="epgFetchAll\(\)">立即抓取全部<\/button>/);
  assert.doesNotMatch(idle, /disabled onclick="epgFetchAll/);
  assert.doesNotMatch(idle, /取消抓取/);

  const failed = context.epgJobActionsHtml({ state: 'failed', cancelled: true });
  assert.match(failed, /is-error/);
  assert.match(failed, /抓取异常/);
  assert.doesNotMatch(failed, /取消抓取/);
});

test('job results preserve not-modified meaning, cap rows, and escape errors', () => {
  assert.match(context.epgJobBodyHtml({}), /本轮还没有抓取记录/);
  const records = Array.from({ length: 9 }, (_, i) => ({
    at_ms: 1700000000000 + i,
    provider_id: i,
    provider_name: i === 0 ? '<b>源</b>' : `源 ${i}`,
    ok: i !== 0,
    read: 10,
    kept: 8,
    changed: 2,
    error: i === 0 ? '<img src=x onerror=alert(1)>' : '',
  }));
  records[1] = { ...records[1], ok: true, read: 20, kept: 15, changed: 5, not_modified: true };
  const html = context.epgJobBodyHtml({ last_results: records });
  assert.equal((html.match(/<tr><td>/g) || []).length, 8, 'at most eight results');
  assert.match(html, /<tr><th>时间<\/th><th>数据源<\/th>/);
  assert.match(html, /title="源文件未变化，未重新导入">未变化<\/span>/);
  assert.match(html, /<td>—<\/td>/);
  assert.match(html, /&lt;b&gt;源&lt;\/b&gt;/);
  assert.match(html, /&lt;img src=x onerror=alert\(1\)&gt;/);
  assert.doesNotMatch(html, /<img src=x/);
});

test('responsive table labels copy from headers without changing cell contents', () => {
  const element = (tagName, textContent = '') => ({
    tagName,
    textContent,
    attrs: {},
    setAttribute(name, value) { this.attrs[name] = String(value); },
  });
  const cells = [element('TD', '运营商 A'), element('TD', '可用'), element('TD', 'extra')];
  const table = {
    attrs: {},
    setAttribute(name, value) { this.attrs[name] = String(value); },
    querySelectorAll(selector) {
      if (selector === 'thead th') return [element('TH', ' 来源 '), element('TH', '状态 ')];
      if (selector === 'tbody tr') return [{ children: cells }];
      return [];
    },
  };
  context.epgLabelTables({ querySelectorAll: () => [table] });
  assert.deepEqual(cells.map((cell) => cell.attrs['data-label']), ['来源', '状态', undefined]);
  assert.deepEqual(cells.map((cell) => cell.textContent), ['运营商 A', '可用', 'extra']);
  assert.equal(table.attrs['data-label-ready'], '1');

  const incomplete = { attrs: {}, setAttribute(name, value) { this.attrs[name] = value; }, querySelectorAll: () => [] };
  context.epgLabelTables({ querySelectorAll: () => [incomplete] });
  assert.equal(incomplete.attrs['data-label-ready'], undefined);
});
