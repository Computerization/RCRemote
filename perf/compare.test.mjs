import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const cli = fileURLToPath(new URL('./compare.mjs', import.meta.url));
const synthetic = [1, 2, 3].map(trial => ({
  kind: 'synthetic', trial: String(trial), source: 'sample-host', destination: 'sample-viewer',
  width: 1920, height: 1080, codec: 'h264', target_fps: 60, path: 'direct',
  scenario: 'motion', duration_ms: 30000, fps: 58, rtt_ms: 20, kbps: 3000, drops: 2,
}));

function run(before, after, options = ['--synthetic'], thresholds) {
  const dir = mkdtempSync(join(tmpdir(), 'rcremote-performance-'));
  try {
    const baseline = join(dir, 'baseline.jsonl');
    const candidate = join(dir, 'candidate.jsonl');
    const jsonl = rows => rows.map(row => JSON.stringify(row)).join('\n') + '\n';
    writeFileSync(baseline, jsonl(before));
    writeFileSync(candidate, jsonl(after));
    if (thresholds) {
      const file = join(dir, 'thresholds.json');
      writeFileSync(file, JSON.stringify(thresholds));
      options = [...options, '--thresholds', file];
    }
    const result = spawnSync(process.execPath, [cli, baseline, candidate, ...options], {
      encoding: 'utf8',
    });
    if (result.error) throw result.error;
    return result;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('groups independently and matches trials despite input reordering', () => {
  const relay = synthetic.map(row => ({ ...row, path: 'relay' }));
  const before = [...synthetic, ...relay];
  const after = before.map(row => ({ ...row, fps: row.trial === '1' ? 20 : 57 })).reverse();
  const result = run(before, after);
  assert.equal(result.status, 0, result.stderr);
  const report = JSON.parse(result.stdout);
  assert.equal(report.kind, 'synthetic');
  assert.equal(report.passed, true);
  assert.deepEqual(report.groups.map(group => group.path), ['direct', 'relay']);
  assert.equal(report.groups[0].metrics.fps.paired_worsening, 1);
});

test('regression returns status 1 and the group metric', () => {
  const result = run(synthetic, synthetic.map(row => ({ ...row, fps: 53 })));
  assert.equal(result.status, 1, result.stderr);
  const report = JSON.parse(result.stdout);
  assert.equal(report.passed, false);
  assert.equal(report.groups[0].metrics.fps.regressed, true);
});

test('custom thresholds allow an exact boundary', () => {
  const thresholds = Object.fromEntries(['fps', 'rtt_ms', 'kbps', 'drops']
    .map(metric => [metric, { absolute: 0, relative: 0 }]));
  thresholds.fps.absolute = 5;
  const result = run(synthetic, synthetic.map(row => ({ ...row, fps: 53 })),
    ['--synthetic'], thresholds);
  assert.equal(result.status, 0, result.stderr);
});

test('rejects mismatched dimensions, trials, duration, provenance and invalid metrics', () => {
  const edits = [
    { source: 'other-host' }, { destination: 'other-viewer' }, { width: 1280 },
    { height: 720 }, { codec: 'av1' }, { target_fps: 30 }, { path: 'relay' },
    { scenario: 'idle' }, { trial: '4' }, { trial: '2' }, { duration_ms: 31000 },
    { kind: 'measured' }, { fps: -1 }, { drops: 0.25 }, { private_token: 'synthetic' },
  ];
  for (const edit of edits) {
    const result = run(synthetic, [{ ...synthetic[0], ...edit }, ...synthetic.slice(1)]);
    assert.equal(result.status, 2, JSON.stringify(edit));
    assert.equal(result.stdout, '');
  }
  assert.equal(run(synthetic.slice(0, 2), synthetic.slice(0, 2)).status, 2);
  assert.equal(run(synthetic, synthetic, []).status, 2);
});
