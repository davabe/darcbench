// Rebuild in memory so the list comes from modules in the shipped chunks.
// Run after the frozen pnpm build. Unknown modules or different bytes need review.
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { build } from 'vite';

const root = fileURLToPath(new URL('../', import.meta.url));
// This first-party source also ships in the Rust-only console via
// include_str!. No other module outside the web tree is expected.
const sharedReader = resolve(root, '../../crates/darcbench-agent/ui/live.mjs');
const lock = readFileSync(join(root, 'pnpm-lock.yaml'), 'utf8').split('\n');
const packages = new Map();

function record(dir) {
  if (packages.has(dir)) return;
  const read = (file) => readFileSync(join(dir, file), 'utf8');
  const { name, version, license } = JSON.parse(read('package.json'));
  assert.match(name, /^(react|react-dom|scheduler|vite)$/);
  assert.equal(license, 'MIT');
  const index = lock.indexOf('  ' + name + '@' + version + ':');
  assert.ok(index >= 0, 'Missing lockfile entry for ' + name);
  const match = /^    resolution: \{integrity: sha512-([\w+/]{86}==)\}$/.exec(lock[index + 1]);
  assert.ok(match, 'Review the integrity field for ' + name);
  const sha512 = Buffer.from(match[1], 'base64').toString('hex');
  let notice;
  if (name === 'vite') {
    // Vite injects a preload polyfill and bundles the Rollup CommonJS plugin.
    const [core, ...deps] = read('LICENSE.md').split(/^## /m);
    const rollup = deps.filter((line) => line.split('\n')[0].includes('@rollup/plugin-commonjs'));
    assert.equal(rollup.length, 1);
    notice = core.split('# Licenses of bundled dependencies')[0].trim() + '\n\n## ' + rollup[0];
  } else {
    notice = read('LICENSE');
  }
  assert.match(notice, /Copyright/);
  packages.set(dir, { name, version, license, sha512, notice: notice.trimEnd() });
}

const { output } = await build({ root, logLevel: 'silent', build: { write: false } });
const files = output.map((file) => file.fileName).sort();
assert.deepEqual(files, ['assets/app.js', 'assets/index.css', 'index.html']);
const dist = join(root, 'dist');
assert.deepEqual(readdirSync(dist, { recursive: true }).sort(), ['assets', ...files]);
for (const file of output) {
  const data = Buffer.from(file.type === 'chunk' ? file.code : file.source);
  assert.ok(readFileSync(join(dist, file.fileName)).equals(data), 'Different bytes for ' + file.fileName);
  if (file.type !== 'chunk') continue;
  for (const id of Object.keys(file.modules)) {
    if (id === '\0vite/modulepreload-polyfill.js') {
      record(join(root, 'node_modules/vite'));
      continue;
    }
    const path = id.replace(/^\0/, '');
    if (path.startsWith(join(root, 'node_modules/'))) {
      const base = path.slice(0, path.lastIndexOf('/node_modules/') + '/node_modules/'.length);
      const name = path.slice(base.length).split('/')[0];
      record(resolve(base, name));
    } else {
      assert.ok(id === sharedReader || path === join(root, 'index.html') || path.startsWith(join(root, 'src/')),
        'Review the origin of ' + id);
    }
  }
}

const entries = [...packages.values()].sort((a, b) => (a.name > b.name) - (a.name < b.name));
assert.deepEqual(entries.map(({ name }) => name), ['react', 'react-dom', 'scheduler', 'vite']);
console.log(JSON.stringify(entries, null, 2));
