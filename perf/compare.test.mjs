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

const extractor = fileURLToPath(new URL('./extract.mjs', import.meta.url));
const session = '0123456789abcdef';
const metadata = {
  file: 'fixture.log', trial: 'trial-1', first_window: 2, windows: 2,
  source: 'host-a', destination: 'viewer-a', width: 1920, height: 1080,
  codec: 'desktop', target_fps: 60, transport: 'Direct', path: 'direct-lan', scenario: 'motion',
};
const log = (event, id = session) => '[17:03:26.745] I [client:' + id + '] ' + event;
const receive = (ms, frames, kbps, rtt, invalid, replaced) =>
  log('receive window_ms=' + ms + ' frames=' + frames + ' fps=55 kbps=' + kbps
    + ' rtt_ms=' + rtt + ' quic_rtt_ms=33 codec=desktop invalid=' + invalid
    + ' replaced=' + replaced + ' gap_recoveries=9 receive_ms=100 decode_wait_ms=2');
const fixture = [
  'unrelated secret=example-sensitive-value',
  log('connected transport=Direct host_version=1.8.40 encrypted=true attempts=1'),
  log('settings target_fps=60 bitrate_kbps=0 true_color=false'),
  log('screen monitor=0 count=1 size=1920x1080'),
  receive(2000, 30, 5000, '-', 100, 100),
  receive(2000, 110, 2000, 20, 1, 2),
  receive(2200, 120, 3000, 40, 2, 4),
  log('receive_p90_p99_ms assembly=42 decode_wait=1'),
];

function extract(logLines, trials = [metadata], kind = 'synthetic', args = ['--synthetic']) {
  const dir = mkdtempSync(join(tmpdir(), 'rcr-log-extract-'));
  try {
    writeFileSync(join(dir, 'fixture.log'), logLines.join('\r\n') + '\r\n');
    const manifest = join(dir, 'manifest.json');
    writeFileSync(manifest, JSON.stringify({ kind, trials }));
    const result = spawnSync(process.execPath, [extractor, manifest, ...args], { encoding: 'utf8' });
    if (result.error) throw result.error;
    return result;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('extracts weighted receiver windows and emits only comparator fields', () => {
  const result = extract(fixture);
  assert.equal(result.status, 0, result.stderr);
  const row = JSON.parse(result.stdout);
  assert.deepEqual(row, {
    kind: 'synthetic', trial: 'trial-1', source: 'host-a', destination: 'viewer-a',
    width: 1920, height: 1080, codec: 'desktop', target_fps: 60, path: 'direct-lan',
    scenario: 'motion', duration_ms: 4200, fps: 230 / 4200 * 1000,
    rtt_ms: 128000 / 4200, kbps: 10600000 / 4200, drops: 9,
  });
  const rows = [1, 2, 3].map(index => ({ ...row, trial: 'trial-' + index }));
  assert.equal(run(rows, rows).status, 0);
  for (const privateValue of [session, 'fixture.log', 'example-sensitive-value', '17:03:26.745']) {
    assert.ok(!result.stdout.includes(privateValue));
  }
});

test('rejects ambiguous sessions, incompatible windows, missing RTT, and mixed provenance', () => {
  const other = log('connected transport=Relay', 'fedcba9876543210');
  assert.equal(extract([...fixture, other]).status, 2);
  assert.equal(extract([...fixture, other], [{ ...metadata, session }]).status, 0);
  assert.equal(extract(fixture, [{ ...metadata, first_window: 1 }]).status, 2);
  assert.equal(extract(fixture, [{ ...metadata, windows: 3 }]).status, 2);
  assert.equal(extract(fixture, [{ ...metadata, transport: 'Relay' }]).status, 2);
  assert.equal(extract(fixture, [{ ...metadata, width: 1280 }]).status, 2);
  assert.equal(extract(fixture, [{ ...metadata, target_fps: 30 }]).status, 2);
  assert.equal(extract(fixture, [{ ...metadata, codec: 'h264' }]).status, 2);
  assert.equal(extract(fixture, [metadata], 'synthetic', []).status, 2);
  assert.equal(extract(fixture, [metadata], 'measured').status, 2);
  const changed = [...fixture.slice(0, 6), log('screen monitor=1 count=2 size=1920x1080'),
    ...fixture.slice(6)];
  const result = extract(changed);
  assert.equal(result.status, 2);
  assert.equal(result.stdout, '');
  assert.doesNotMatch(result.stderr, /fixture\.log|0123456789abcdef|example-sensitive-value/u);
});

test('duration tolerance is opt-in and scales candidate discard exposure', () => {
  const before = synthetic.map(row => ({ ...row, duration_ms: 10000, drops: 100 }));
  const after = before.map(row => ({ ...row, duration_ms: 10200, drops: 102 }));
  assert.equal(run(before, after).status, 2);
  const accepted = run(before, after, ['--synthetic', '--duration-tolerance-ms', '200']);
  assert.equal(accepted.status, 0, accepted.stderr);
  assert.equal(JSON.parse(accepted.stdout).groups[0].metrics.drops.paired_worsening, 0);
  assert.equal(run(before, after, ['--synthetic', '--duration-tolerance-ms', '199']).status, 2);
  assert.equal(run(before, after.map(row => ({ ...row, duration_ms: 11000 })),
    ['--synthetic', '--duration-tolerance-ms', '1000']).status, 2);
});
