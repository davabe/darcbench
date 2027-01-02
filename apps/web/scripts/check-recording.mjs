// Smoke-test the embedded production dashboard in the isolated E2E harness.
// Receive only curl's read-only session jar on stdin. Never log cookies,
// request URLs, raw Playwright errors or page contents on a failed check.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { chromium } from 'playwright-core';

let stage = 'test inputs';

async function check(browser, origin, id, cookie, width) {
  stage = 'opening recording at ' + width + 'px';
  const context = await browser.newContext({
    viewport: { width, height: 850 }, locale: 'en-US', serviceWorkers: 'block',
  });
  try {
    const path = '/api/v1/runs/' + id;
    const review = path + '/review';
    const samples = path + '/samples';
    const score = path + '/score';
    const sheet = path + '/sheet';
    const report = path + '/report';
    const calls = [];
    let violation = false;
    // Restrict even an accidental request before sending it to the server.
    let selection;
    let digest;
    await context.route('**/*', async route => {
      const req = route.request();
      const url = new URL(req.url());
      const { pathname } = url;
      const asset = pathname === '/' || pathname.startsWith('/assets/') || pathname === '/favicon.ico';
      const permitted = pathname === samples
        ? selection && url.searchParams.size === 4
          && Object.entries(selection).every(([key, value]) => url.searchParams.get(key) === value)
        : pathname === score || pathname === sheet
          ? digest && url.searchParams.size === 1 && url.searchParams.get('digest') === digest
          : (asset || pathname === review || pathname === report) && !url.search;
      if (!permitted || url.origin !== origin || req.method() !== 'GET' || 'authorization' in req.headers()) {
        violation = true;
        return route.abort();
      }
      if (!asset) calls.push(pathname);
      return route.continue();
    });
    if (cookie) await context.addCookies([cookie]);
    const page = await context.newPage();
    page.setDefaultTimeout(20000);
    page.on('pageerror', () => { violation = true; });
    const response = endpoint => page.waitForResponse(r => new URL(r.url()).pathname === endpoint);
    const [loaded] = await Promise.all([
      response(review),
      page.goto(origin + '/#recording=' + id, { waitUntil: 'domcontentloaded' }),
    ]);
    stage = 'session boundary';
    assert.equal(loaded.status(), cookie ? 200 : 401);
    assert.equal(await page.evaluate(() => document.cookie), '');
    const result = page.getByRole('heading', { name: 'Recorded result', exact: true });
    if (!cookie) {
      await page.getByRole('alert').waitFor();
      assert.equal(await result.count(), 0);
    } else {
      stage = 'checked review';
      const data = await loaded.json();
      assert.equal(data.run_id, id);
      assert.equal(data.score_reproduced, true);
      await result.waitFor();
      assert.equal(await page.getByRole('heading', { name: 'Run control' }).count(), 0);
      assert.equal(await page.getByText('Events', { exact: true })
        .evaluate(el => el.nextElementSibling.textContent), data.events.toLocaleString('en-US'));
      assert.deepEqual(calls, [review]);
      stage = 'peak variation';
      const { peak } = data.variation.categories.find(row => row.category === 'compute');
      assert.equal(peak.summary_only, false);
      const [module, metric] = peak.key.split('/');
      const cycle = String(peak.cycle);
      const trigger = page.getByRole('button', {
        name: 'Inspect peak CV for ' + peak.key + ' cycle ' + cycle, exact: true,
      });
      await trigger.focus();
      selection = { digest: data.bundle_digest, module, metric, cycle };
      const [fetched] = await Promise.all([response(samples), trigger.press('Enter')]);
      assert.equal(fetched.status(), 200);
      const picked = await fetched.json();
      assert.equal(picked.run_id, id);
      assert.equal(picked.bundle_digest, data.bundle_digest);
      assert.equal(picked.module + '/' + picked.metric, peak.key);
      assert.equal(picked.cycle, peak.cycle);
      stage = 'repetitions and keyboard navigation';
      const dialog = page.getByRole('dialog', { name: 'Repetitions' });
      const table = dialog.getByRole('table', { name: 'Recorded repetitions' });
      await table.waitFor();
      assert.ok(picked.n > 0);
      assert.equal(await table.locator('tbody tr').count(), picked.samples.length);
      assert.equal(await table.locator('tr.measured').count(), picked.n);
      assert.ok(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      assert.ok(await trigger.evaluate(el => el === document.activeElement));
      stage = 'score breakdown';
      digest = data.bundle_digest;
      const explain = page.getByRole('button', { name: 'Explain score', exact: true });
      const [checked] = await Promise.all([response(score), explain.press('Enter')]);
      assert.equal(checked.status(), 200);
      const detail = await checked.json();
      assert.equal(detail.bundle_digest, digest);
      assert.equal(detail.run_id, id);
      assert.equal(detail.breakdown.scored_cycle, data.variation.scored_cycle);
      assert.equal(detail.breakdown.uncalibrated, true);
      const print = page.getByRole('link', { name: 'Printable score sheet', exact: true });
      await print.waitFor({ state: 'visible' });
      assert.equal(await print.evaluate(el => el.href), origin + sheet + '?' + new URLSearchParams({ digest }));
      assert.equal(await print.getAttribute('target'), '_blank');
      assert.equal(await print.getAttribute('rel'), 'noopener noreferrer');
      stage = 'printable score sheet';
      const [tab] = await Promise.all([
        context.waitForEvent('page', { timeout: 20000 }), print.press('Enter'),
      ]);
      await tab.getByRole('heading', { name: 'Score sheet', exact: true }).waitFor({ timeout: 20000 });
      assert.equal(await tab.locator('.digest code').textContent(), digest);
      assert.ok(await tab.evaluate(() => !window.opener && !document.referrer &&
        document.documentElement.scrollWidth <= innerWidth && getComputedStyle(document.querySelector('.hero')).display === 'grid'));
      const paper = await tab.innerText('body');
      assert.ok(!paper.includes(id) && !paper.includes(cookie.value));
      assert.equal(await tab.locator('script, img, iframe, a').count(), 0);
      await tab.close();
      stage = 'full HTML report';
      const full = await context.newPage();
      const html = await full.goto(origin + report);
      assert.equal(html.status(), 200);
      assert.equal(await full.locator('script, img, iframe').count(), 0);
      const tables = full.locator('.scroll[role="group"][tabindex="0"][aria-label] > table');
      await full.locator('details').evaluateAll(items => items.forEach(el => { el.open = true; }));
      assert.equal(await tables.count(), await full.locator('thead').count());
      assert.ok(await full.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
      if (width === 320) {
        const measures = full.locator('.scroll[aria-label^="Raw measurements for cpu.mixed"]').first();
        await measures.focus();
        await measures.press('ArrowRight');
        await full.waitForFunction(() => document.activeElement.scrollLeft > 0, null, { timeout: 5000 });
        assert.ok(await measures.evaluate(el => {
          el.scrollLeft = el.scrollWidth;
          const cells = el.querySelector('thead tr').cells;
          const first = cells[0].getBoundingClientRect();
          const last = cells[cells.length - 1].getBoundingClientRect();
          return first.left >= 0 && last.right <= innerWidth && first.right <= last.left + 1;
        }));
      }
      await full.emulateMedia({ media: 'print' });
      for (const w of [696, 720]) {
        await full.setViewportSize({ width: w, height: 1000 });
        assert.ok(await full.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
        assert.ok(await tables.evaluateAll(items => items.every(table =>
          table.scrollWidth <= table.parentElement.clientWidth + 1)));
      }
      await full.close();
      stage = 'inspect score inputs';
      const compute = detail.breakdown.categories.find(g => g.category === 'compute');
      const summary = page.locator('.score-group summary').filter({ hasText: 'Compute' });
      await summary.press('Enter');
      const inputs = page.getByRole('region', { name: 'Compute score inputs' });
      assert.equal(await inputs.locator('tbody tr').count(), compute.metrics.length);
      assert.ok(await inputs.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
      const chosen = compute.metrics.find(m => !m.summary_only);
      const indexed = detail.breakdown.scored_cycle;
      const button = inputs.getByRole('button', {
        name: 'Inspect score input ' + chosen.key + ' cycle ' + indexed, exact: true,
      });
      const pair = chosen.key.split('/');
      selection = { module: pair[0], metric: pair[1], cycle: String(indexed), digest };
      const [source] = await Promise.all([response(samples), button.press('Enter')]);
      assert.equal(source.status(), 200);
      const series = await source.json();
      assert.equal(series.median, chosen.value);
      assert.equal(series.cycle, indexed);
      assert.equal(series.bundle_digest, digest);
      await table.waitFor();
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      assert.ok(await button.evaluate(el => el === document.activeElement));
      assert.ok(!(await page.innerText('body')).includes(cookie.value));
    }
    stage = 'page width and request inventory';
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    assert.deepEqual(calls, cookie ? [review, samples, score, sheet, report, samples] : [review]);
    assert.equal(violation, false);
  } finally {
    await context.close();
  }
}

async function main() {
  const [port, ...ids] = process.argv.slice(2);
  assert.ok(/^[1-9][0-9]{0,4}$/.test(port) && Number(port) <= 65535);
  assert.ok(ids.length > 0 && ids.every(id => /^run_[0-9a-f]{32}$/.test(id)));
  const origin = 'http://127.0.0.1:' + port;
  const rows = readFileSync(0, 'utf8').split(/\r?\n/).filter(row => row.startsWith('#HttpOnly_'));
  assert.equal(rows.length, 1);
  const fields = rows[0].split('\t');
  assert.deepEqual(fields.slice(0, 4), ['#HttpOnly_127.0.0.1', 'FALSE', '/', 'FALSE']);
  const [, , , , , name, value] = fields;
  assert.ok(/^darcbench_session_[a-f0-9]{12}$/.test(name) && /^[a-f0-9]{64}$/.test(value));
  const cookie = { name, value, url: origin + '/', httpOnly: true, sameSite: 'Strict' };
  stage = 'starting Chrome';
  const browser = await chromium.launch({
    executablePath: '/usr/bin/google-chrome',
    headless: true,
    args: ['--disable-background-networking', '--disable-sync', '--disable-component-update'],
  });
  try {
    await check(browser, origin, ids[0], null, 390);
    for (const id of ids) {
      for (const width of [320, 1366]) await check(browser, origin, id, cookie, width);
    }
  } finally {
    await browser.close();
  }
}

main().catch(() => {
  console.error('Browser check failed during ' + stage);
  process.exitCode = 1;
});
