// Reuse the dashboard's pinned jsdom development dependency. The standalone
// snapshot ships no JavaScript dependencies and runs with the network disabled.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { test } from 'node:test';

const { JSDOM } = createRequire(new URL('../../web/package.json', import.meta.url))('jsdom');
const view = name => readFileSync(new URL('../view/history.' + name, import.meta.url), 'utf8');

function page(t, rows) {
  const html = view('html').replace('@@CSS@@', '').replace('@@DATA@@', JSON.stringify(rows));
  const { window } = new JSDOM(html, { runScripts: 'outside-only' });
  t.after(() => window.close());
  window.eval(view('js'));
  return { window, get: id => window.document.getElementById(id) };
}

function run(key, profile = 'deep') {
  const card = { profile, uncalibrated: true, categories: [{ key: 'memory', score: 12, count: 1 }] };
  return {
    id: 'run_' + key.repeat(32), started: '2026-08-28T01:30:00+02:00',
    status: 'processed', state: 'partial', sampled: 1, summaries: 0,
    a: { ...card, model: 'dbs/0.1.0-dev', total: 100 },
    b: { ...card, model: 'dbs/0.2.0-dev', total: 107 }
  };
}

test('printing follows the selected record, converts to UTC and excludes unrelated runs', t => {
  const a = run('a'), b = run('b'), c = run('c', 'quick');
  const { get, window } = page(t, [a, b, c]);
  assert.equal(get('delta').textContent, '+7.00%');
  assert.match(get('provenance').textContent, /2026-08-27 23:30 UTC/);
  get('pair').click();
  get('b').selectedIndex = 2;
  get('b').dispatchEvent(new window.Event('change'));
  assert.match(get('caption').textContent, /Different profiles/);
  assert.equal(get('delta').textContent, '—');
  let printed;
  window.print = () => { printed = get('provenance').textContent; };
  get('print').click();
  assert.ok(printed.includes(a.id) && printed.includes(c.id) && !printed.includes(b.id));
  get('model').click();
  get('print').click();
  assert.ok(printed.includes(a.id) && !printed.includes(c.id));
});

test('one usable record still prints and missing totals stay unranked', t => {
  const only = run('a');
  only.b.total = null;
  const { get } = page(t, [only, { status: 'rejected', error: 'invalid_signature' }]);
  assert.equal(get('print').hidden, false);
  assert.equal(get('pair').disabled, true);
  assert.equal(get('tb').textContent, '—');
  assert.equal(get('delta').textContent, '—');
  assert.ok(!get('provenance').textContent.includes('invalid_signature'));
});

test('repeated inputs and rejected records keep their ordinals outside the selector', t => {
  const a = { ...run('a'), input: 1 };
  const duplicate = { id: a.id, input: 2, status: 'duplicate' };
  const rejected = { input: 3, status: 'rejected', error: 'unreadable' };
  const { get } = page(t, [a, duplicate, rejected]);
  assert.equal(get('pair').disabled, true);
  assert.equal(get('a').length, 1);
  assert.match(get('rows').textContent, /#2.*duplicate.*#3.*unreadable/);
  assert.match(get('count').textContent, /1 .*3/);
  assert.ok(!get('provenance').textContent.includes('#2'));
});

test('only distinct unambiguous identities enter comparisons and print output', t => {
  const a = run('a'), b = run('b');
  const conflict = { id: run('c').id, status: 'conflict' };
  const { get } = page(t, [a, { id: a.id, status: 'duplicate' }, b, conflict, conflict]);
  assert.equal(get('b').length, 2);
  get('pair').click();
  const print = get('provenance').textContent;
  assert.ok(print.includes(a.id) && print.includes(b.id) && !print.includes(conflict.id));
  assert.match(get('rows').textContent, /conflict/);
});

test('module coverage distinguishes missing checks from zero and follows both records', t => {
  const a = { ...run('a'), checked: 0, unknown: 5, incomplete: 6, unattempted: 0, unverified: 5,
    changed: 2, cpuAllocationGaps: 1, storageTails: 0, cacheLatencies: 1, networkPaths: 4,
    systemInventoryGaps: 2,
    storageTargets: 3, shortStorageTails: 1, idleWebWindows: 5, webLatencies: 2 };
  const b = { ...run('b'), checked: null };
  const { get } = page(t, [a, b]);
  const evidence = () => get('evidence').textContent;
  assert.match(evidence(), /0 checked, 5 unknown contract, 6 incomplete, 0 unattempted/);
  assert.match(evidence(), /without verified comparison facts · 5/);
  assert.match(evidence(), /changed settings across cycles · 2/);
  assert.match(evidence(), /Reported CPU allocation gaps · 1/);
  assert.match(evidence(), /Other relevant inventory gaps · 2/);
  assert.match(evidence(), /Storage attempts without a verified device · 3/);
  assert.match(evidence(), /QD1 p99 series below 100 operations per repetition · 1/);
  assert.match(evidence(), /Module attempts without verified comparison facts · 5/);
  assert.match(evidence(), /Storage tails 0, cache latencies 1, network paths 4/);
  assert.match(evidence(), /Web capacity windows with no requests dispatched · 5/);
  assert.match(evidence(), /Web latencies 2/);
  assert.doesNotMatch(evidence(), /unavailable/);
  get('pair').click();
  assert.match(evidence(), /5 unknown contract.*B · PARTIAL.*contract coverage unavailable/);
  assert.match(evidence(), /B · PARTIAL.*Storage tails —, cache latencies —, network paths —/);
  assert.match(evidence(), /B · PARTIAL.*Web latencies —/);
  assert.match(evidence(), /B · PARTIAL.*Reported CPU allocation gaps · —/);
  assert.match(evidence(), /B · PARTIAL.*Other relevant inventory gaps · —/);
  assert.match(evidence(), /B · PARTIAL.*without a verified device · —/);
  assert.match(evidence(), /B · PARTIAL.*below 100 operations per repetition · —/);
  assert.match(evidence(), /A dash means the check is unavailable/);
  assert.doesNotMatch(evidence(), /null|undefined/);
});

test('older jobs preserve each available count without treating missing checks as zero', t => {
  const { get } = page(t, [{ ...run('a'), sampled: null, summaries: 7, storageTails: 2,
    cacheLatencies: -1, networkPaths: null, unverified: 4 }]);
  const text = get('evidence').textContent;
  assert.match(text, /— metrics with samples, 7 summary only/);
  assert.match(text, /without verified comparison facts · 4/);
  assert.match(text, /Storage tails 2, cache latencies —, network paths —/);
  assert.match(text, /Web capacity windows with no requests dispatched · —/);
  assert.doesNotMatch(text, /null|undefined/);
});

test('no processed rows leaves the index visible without a print action', t => {
  const { get } = page(t, [{ status: 'rejected', error: 'invalid_signature' }]);
  assert.ok(get('board').hidden && get('print').hidden);
  assert.ok(get('rows').textContent.includes('invalid_signature'));
});

test('missing validations and deletion intents stay visible without selectable results', t => {
  const a = { ...run('a'), validator: 'dbv/test' };
  a.b.model = 'dbs/0.3.0-dev';
  a.b.categories = [{ key: 'network', count: 2, score: 45 }];
  const { get } = page(t, [a, { id: run('b').id, status: 'needs_validation' },
    { id: run('c').id, status: 'deleting' }]);
  assert.equal(get('a').length, 1);
  assert.match(get('rows').textContent, /needs_validation.*deleting/);
  assert.match(get('summary').textContent, /await scheduling/);
  assert.match(get('evidence').textContent, /Validator dbv\/test.*Event log unchecked/);
  assert.match(get('caption').textContent, /outside the local total/);
});
