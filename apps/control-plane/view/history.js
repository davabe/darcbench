'use strict';
const get = id => document.getElementById(id);
const rows = JSON.parse(get('data').textContent);
const runs = rows.filter(row => row.status === 'processed');
const number = value => Number.isFinite(value) ? value.toFixed(2) : '—';
const short = row => row.id ? row.id.slice(4, 12) : 'No run ID';
const entry = row => (Number.isSafeInteger(row.input) ? '#' + row.input + ' · ' : '') + short(row);
function utc(row) {
  if (!row.started) return '';
  const instant = new Date(row.started);
  return Number.isFinite(instant.getTime()) ? instant.toISOString().slice(0, 16).replace('T', ' ') + ' UTC' : '';
}
const el = (tag, text, color) => {
  const node = document.createElement(tag);
  if (color) node.className = color;
  if (text != null) node.textContent = text;
  return node;
};
const svg = (tag, attrs, text) => {
  const node = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [attr, value] of Object.entries(attrs)) node.setAttribute(attr, value);
  if (text != null) node.textContent = text;
  return node;
};
function dial(a, b) {
  const n = card => card.categories.reduce((s, c) => s + c.count, 0);
  const first = n(a), second = n(b);
  const ticks = Math.min(140, Math.max(first, second, 40));
  const face = get('dial');
  face.replaceChildren();
  for (const r of [92, 141, 193]) {
    face.append(svg('circle', { cx: 205, cy: 205, r, fill: 'none', stroke: '#485254' }));
  }
  for (const [count, start, color] of [[first, 147, '#95e7ed'], [second, 99, '#ff743b']]) {
    const ring = svg('g', {});
    for (let t = 0; t < ticks; t++) {
      const active = t < count / Math.max(ticks, first, second) * ticks;
      ring.append(svg('line', {
        x1: 205, y1: 205 - start, x2: 205, y2: 205 - start - 36,
        transform: 'rotate(' + (360 * t / ticks) + ' 205 205)',
        stroke: active ? color : '#30393a', 'stroke-width': Math.min(10, 410 / ticks)
      }));
    }
    face.append(ring);
  }
  face.append(svg('text', { x: 205, y: 213 }, first + ' / ' + second),
    svg('text', { class: 'sub', x: 205, y: 240 }, 'METRICS'));
}
let compare = false;
function evidence(row) {
  const known = n => Number.isSafeInteger(n) && n >= 0;
  const count = n => known(n) ? n : '—';
  const metrics = row.state.toUpperCase() + ' · ' + count(row.sampled) + ' metrics with samples, ' +
    count(row.summaries) + ' summary only.';
  const counts = [row.checked, row.unknown, row.incomplete, row.unattempted];
  const slots = counts.every(n => !known(n))
    ? ' Module contract coverage unavailable.'
    : ' Module slots · ' + count(row.checked) + ' checked, ' + count(row.unknown) +
      ' unknown contract, ' + count(row.incomplete) + ' incomplete, ' +
      count(row.unattempted) + ' unattempted.';
  const facts = known(row.unverified)
    ? ' Module attempts without verified comparison facts · ' + row.unverified + '.'
    : ' Comparison coverage unavailable.';
  const changed = known(row.changed)
    ? ' Modules with changed settings across cycles · ' + row.changed + '.'
    : ' Changes across cycles unchecked.';
  const unresolved = ' Unresolved metrics · Storage tails ' + count(row.storageTails) +
    ', cache latencies ' + count(row.cacheLatencies) + ', network paths ' + count(row.networkPaths) +
    ', Web latencies ' + count(row.webLatencies) + '.';
  const idle = ' Web capacity windows with no requests dispatched · ' + count(row.idleWebWindows) + '.';
  const cpu = ' Reported CPU allocation gaps · ' + count(row.cpuAllocationGaps) + '.';
  const inventory = ' Other relevant inventory gaps · ' + count(row.systemInventoryGaps) + '.';
  const storage = ' Storage attempts without a verified device · ' + count(row.storageTargets) +
    '. QD1 p99 series below 100 operations per repetition · ' + count(row.shortStorageTails) + '.';
  const validator = row.validator ? ' Validator ' + row.validator + '.' : '';
  return metrics + slots + facts + changed + cpu + inventory + storage + unresolved + idle +
    validator + ' Bundle only. Event log unchecked.';
}
function paper(left, right) {
  const selected = compare ? [left, right] : [left];
  get('plate').textContent = compare ? '02 RUNS  /  SIDE BY SIDE' : '01 RUN  /  SCORE CHECK';
  get('identity').replaceChildren();
  get('provenance').replaceChildren();
  selected.forEach((row, i) => {
    const tag = compare ? (i ? 'B' : 'A') : 'A + B';
    const tone = compare ? (i ? 'b' : 'a') : '';
    get('identity').append(el('div', tag + '  /  ' + short(row) + '  /  ' + row.b.profile.toUpperCase(), tone));
    const record = el('div', null, 'record');
    record.append(el('span', tag, tone), el('span', row.id), el('span', utc(row)));
    get('provenance').append(record);
  });
}
function render() {
  if (compare && get('a').selectedIndex === get('b').selectedIndex) {
    get('b').selectedIndex = (get('a').selectedIndex + 1) % runs.length;
  }
  const left = runs[get('a').selectedIndex];
  const right = compare ? runs[get('b').selectedIndex] : left;
  const a = compare ? left.b : left.a;
  const b = right.b;
  get('second').hidden = !compare;
  get('model').setAttribute('aria-pressed', String(!compare));
  get('pair').setAttribute('aria-pressed', String(compare));
  get('note').textContent = (a.uncalibrated || b.uncalibrated ? 'UNCALIBRATED' : 'OFFLINE') +
    '  /  ' + (compare ? 'TWO RUNS' : 'ONE RUN') + '  /  UNRANKED';
  get('ma').textContent = 'A · ' + a.model.replace('dbs/', '');
  get('mb').textContent = 'B · ' + b.model.replace('dbs/', '');
  get('ta').textContent = number(a.total);
  get('tb').textContent = number(b.total);
  const change = a.total > 0 && Number.isFinite(b.total) ? 100 * (b.total / a.total - 1) : null;
  get('delta').textContent = compare || change === null ? '—' :
    (change >= 0.005 ? '+' : '') + number(Math.abs(change) < 0.005 ? 0 : change) + '%';
  get('dlabel').textContent = compare ? 'Unranked' : 'Model effect';
  get('caption').textContent = compare ?
    (a.profile === b.profile ? 'Same profile. ' : 'Different profiles. ') +
    'Two recalculated cards, shown side by side. Hardware and workloads may differ.' :
    (a.model === b.model ? 'Same model. The recalculation checks the signed score.' :
    'A is the signed score. B uses the same measurements under another model. The machine did not run again.');
  if (!compare && a.model === 'dbs/0.1.0-dev' && b.model === 'dbs/0.2.0-dev' &&
      a.categories.some(c => c.key === 'network' && c.count === 7) &&
      b.categories.some(c => c.key === 'network' && c.count === 2)) {
    get('caption').textContent = 'Same measurements. Model B scores download throughput and leaves five latency and jitter metrics out of the score.';
  }
  if (b.model === 'dbs/0.3.0-dev' && b.categories.some(c => c.key === 'network')) {
    get('caption').textContent += ' In model 0.3, Network is a separate diagnostic outside the local total.';
  }
  const chart = get('chart');
  chart.replaceChildren();
  const keys = new Set([...a.categories, ...b.categories].map(c => c.key));
  for (const key of keys) {
    const values = [a, b].map(card => card.categories.find(c => c.key === key)?.score);
    const row = el('div', null, 'stat');
    const strip = el('div', null, 'strip');
    for (const v of values) {
      const line = el('i');
      line.style.width = 100 * (v ?? 0) / Math.max(1, ...values.map(x => x ?? 0)) + '%';
      strip.append(line);
    }
    row.append(el('span', key), strip, el('span', number(values[0]), 'a'), el('span', number(values[1]), 'b'));
    chart.append(row);
  }
  dial(a,b);
  paper(left, right);
  const coverage = compare ? 'A · ' + evidence(left) + ' B · ' + evidence(right) : evidence(left);
  get('evidence').textContent = 'Bars scale within each category. ' + coverage +
    (coverage.includes('—') ? ' A dash means the check is unavailable.' : '');
}
get('count').textContent = runs.length + ' SELECTABLE / ' + rows.length + ' RECORDS';
get('summary').textContent = runs.length ? 'Select a run to see the signed score and the recalculation. The last column shows the recalculated total.' : 'No selectable runs in this snapshot.';
if (rows.some(row => row.status === 'duplicate' || row.status === 'conflict')) {
  get('summary').textContent += ' Repeated inputs count once. Conflicting bundles with the same run ID are excluded from selection.';
}
if (rows.some(row => row.status === 'needs_validation')) {
  get('summary').textContent += ' Some runs await scheduling for the current model and validator.';
}
for (const row of rows) {
  const line = el('div', null, 'entry');
  if (row.status === 'processed') {
    const name = entry(row) + ' · ' + row.b.profile;
    for (const id of ['a', 'b']) get(id).add(new Option(name));
    const button = el('button', entry(row));
    button.title = row.id;
    button.onclick = () => {
      get('a').selectedIndex = runs.indexOf(row);
      compare = false;
      render();
      get('a').focus();
    };
    const started = utc(row);
    button.textContent += ' · ' + row.b.profile;
    line.append(button, el('span', started), el('span', row.state), el('span', number(row.b.total), 'b'));
  } else {
    line.append(el('span', entry(row)), el('span', row.status), el('span', row.error || '—'));
  }
  get('rows').append(line);
}
if (runs.length) {
  get('board').hidden = false;
  get('print').hidden = false;
  get('print').onclick = () => window.print();
  get('pair').disabled = runs.length < 2;
  if (runs.length > 1) get('b').selectedIndex = 1;
  get('model').onclick = () => { compare = false; render(); };
  get('pair').onclick = () => { compare = true; render(); };
  for (const id of ['a','b']) {
    get(id).onchange = () => {
      if (compare && get('a').selectedIndex === get('b').selectedIndex) {
        get(id === 'a' ? 'b' : 'a').selectedIndex = (get(id).selectedIndex + 1) % runs.length;
      }
      render();
    };
  }
  render();
}
