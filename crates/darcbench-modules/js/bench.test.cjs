'use strict';

// Exercise the actual interpreter script with a counting filesystem. A
// regression above the limit must never generate extra host I/O in CI.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const script = new vm.Script(require('node:fs').readFileSync(require.resolve('./bench.cjs'), 'utf8'));

async function invoke(count) {
  let payload = 0;
  let reads = 0;
  let status = 0;
  let output;
  const stopped = new Error('exit');
  const fs = { mkdirSync() {}, rmSync() {} };
  const fsp = {
    async writeFile(_file, data) { payload += data.length; },
    async readFile() { reads += 1; return { length: 4096 }; },
  };
  const sandbox = {
    __dirname: '/unused',
    Buffer,
    process: {
      argv: ['node', 'bench.cjs', 'async_fileio', String(count)],
      hrtime: process.hrtime,
      memoryUsage: process.memoryUsage,
      stdout: { write(s) { output = JSON.parse(s); } },
      exit(code) { status = code; throw stopped; },
      set exitCode(code) { status = code; },
    },
    require(name) {
      if (name === 'node:fs') return fs;
      if (name === 'node:fs/promises') return fsp;
      if (['node:crypto', 'node:os', 'node:path'].includes(name)) return require(name);
      throw new Error('unexpected import ' + name);
    },
  };
  try {
    await script.runInNewContext(sandbox);
  } catch (error) {
    if (error !== stopped) throw error;
  }
  return { status, payload, reads, output };
}

test('a full file-I/O invocation writes and reads exactly 32 MiB', async () => {
  const { status, payload, reads, output } = await invoke(8192);
  assert.equal(status, 0);
  assert.equal(payload, 32 * 1024 ** 2);
  assert.equal(reads, 8192);
  assert.equal(output.checksum, payload);
});

test('one operation over budget is refused before any file I/O', async () => {
  const { status, payload, reads, output } = await invoke(8193);
  assert.deepEqual({ status, payload, reads }, { status: 2, payload: 0, reads: 0 });
  assert.equal(output.kind, 'error');
});
