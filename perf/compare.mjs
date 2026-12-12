import { readFile } from 'node:fs/promises';

const dimensions = [
  'source', 'destination', 'width', 'height', 'codec', 'target_fps', 'path', 'scenario',
];

const policy = {
  fps: { direction: 'down', absolute: 2, relative: 0.05 },
  rtt_ms: { direction: 'up', absolute: 5, relative: 0.10 },
  kbps: { direction: 'up', absolute: 100, relative: 0.15 },
  drops: { direction: 'up', absolute: 1, relative: 0.10 },
};

const metricNames = Object.keys(policy);
const fields = ['kind', 'trial', 'duration_ms', ...dimensions, ...metricNames];
const minimumTrials = 3;

function validLabel(value) {
  return typeof value === 'string' && value.length > 0 && value.length <= 128
    && value.trim() === value && !/[\x00-\x1f\x7f]/u.test(value);
}

function positiveInteger(value) {
  return Number.isSafeInteger(value) && value > 0;
}

async function load(file, side, kind) {
  let contents;
  try {
    contents = await readFile(file, 'utf8');
  } catch {
    throw new Error('cannot read ' + side + ' input');
  }

  const groups = new Map();
  for (const [index, line] of contents.split(/\r?\n/u).entries()) {
    if (!line.trim()) continue;
    const location = side + ' line ' + (index + 1);
    let sample;
    try {
      sample = JSON.parse(line);
    } catch {
      throw new Error(location + ': invalid JSON');
    }
    if (!sample || typeof sample !== 'object' || Array.isArray(sample)
      || Object.keys(sample).length !== fields.length
      || !fields.every(field => Object.hasOwn(sample, field))) {
      throw new Error(location + ': unexpected sample fields');
    }
    if (sample.kind !== kind) {
      throw new Error(location + ': expected ' + kind + ' input');
    }
    for (const name of ['trial', 'source', 'destination', 'codec', 'path', 'scenario']) {
      if (!validLabel(sample[name])) throw new Error(location + ': invalid ' + name);
    }
    for (const name of ['width', 'height', 'target_fps', 'duration_ms']) {
      if (!positiveInteger(sample[name])) throw new Error(location + ': invalid ' + name);
    }
    for (const name of metricNames) {
      const value = sample[name];
      if (!Number.isFinite(value) || value < 0
        || (name === 'drops' && !Number.isSafeInteger(value))) {
        throw new Error(location + ': invalid ' + name);
      }
    }

    const groupDimensions = Object.fromEntries(dimensions.map(name => [name, sample[name]]));
    const key = JSON.stringify(groupDimensions);
    if (!groups.has(key)) groups.set(key, { dimensions: groupDimensions, trials: new Map() });
    const { trials } = groups.get(key);
    if (trials.has(sample.trial)) throw new Error(location + ': duplicate trial in group');
    trials.set(sample.trial, sample);
  }
  if (groups.size === 0) throw new Error(side + ': no samples');
  return groups;
}

async function loadThresholds(file) {
  if (!file) return policy;
  let config;
  try {
    config = JSON.parse(await readFile(file, 'utf8'));
  } catch {
    throw new Error('cannot read thresholds JSON');
  }
  if (!config || typeof config !== 'object' || Array.isArray(config)
    || Object.keys(config).length !== metricNames.length) {
    throw new Error('thresholds must contain exactly fps, rtt_ms, kbps and drops');
  }
  return Object.fromEntries(metricNames.map(name => {
    const rule = config[name];
    if (!rule || typeof rule !== 'object' || Object.keys(rule).length !== 2
      || ![rule.absolute, rule.relative].every(value => Number.isFinite(value) && value >= 0)
      || rule.relative > 1) {
      throw new Error('invalid thresholds for ' + name);
    }
    return [name, { ...rule, direction: policy[name].direction }];
  }));
}

function median(values) {
  const sorted = values.toSorted((a, b) => a - b);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[middle] : sorted[middle - 1] / 2 + sorted[middle] / 2;
}

function compare(baseline, candidate, thresholds, durationToleranceMs) {
  if (baseline.size !== candidate.size) throw new Error('group sets differ');
  const groups = [];
  for (const key of [...baseline.keys()].sort()) {
    const before = baseline.get(key);
    const after = candidate.get(key);
    if (!after) throw new Error('group sets differ');
    if (before.trials.size !== after.trials.size) throw new Error('trial sets differ within a group');
    if (before.trials.size < minimumTrials) throw new Error('each group needs at least three trials');

    const pairs = [];
    for (const [trial, sample] of before.trials) {
      const match = after.trials.get(trial);
      if (!match) throw new Error('trial sets differ within a group');
      const durationDifference = Math.abs(sample.duration_ms - match.duration_ms);
      if (durationDifference > durationToleranceMs
        || durationDifference > Math.min(sample.duration_ms, match.duration_ms) * 0.05) {
        throw new Error('paired durations differ beyond tolerance');
      }
      // Compare discard counts over the same exposure as the baseline trial.
      const normalized = durationDifference === 0 ? match : {
        ...match, drops: match.drops * (sample.duration_ms / match.duration_ms),
      };
      pairs.push([sample, normalized]);
    }

    const metrics = Object.fromEntries(metricNames.map(name => {
      const rule = thresholds[name];
      const baselineMedian = median(pairs.map(([a]) => a[name]));
      const candidateMedian = median(pairs.map(([, b]) => b[name]));
      const pairedWorsening = median(pairs.map(([a, b]) =>
        rule.direction === 'up' ? b[name] - a[name] : a[name] - b[name]));
      const allowed = Math.max(rule.absolute, baselineMedian * rule.relative);
      return [name, {
        baseline_median: baselineMedian,
        candidate_median: candidateMedian,
        paired_worsening: pairedWorsening,
        allowed,
        regressed: pairedWorsening > allowed,
      }];
    }));
    groups.push({ ...before.dimensions, trials: pairs.length, metrics });
  }
  return groups;
}

async function main(args) {
  const files = [];
  let kind = 'measured';
  let thresholdFile;
  let durationToleranceMs;
  for (let index = 0; index < args.length; index++) {
    const arg = args[index];
    if (arg === '--synthetic' && kind === 'measured') {
      kind = 'synthetic';
    } else if (arg === '--thresholds' && !thresholdFile && args[index + 1]
      && !args[index + 1].startsWith('--')) {
      thresholdFile = args[++index];
    } else if (arg === '--duration-tolerance-ms' && durationToleranceMs === undefined) {
      const value = args[++index];
      durationToleranceMs = Number(value);
      if (!/^\d+$/u.test(value ?? '') || !Number.isSafeInteger(durationToleranceMs)) {
        throw new Error('invalid duration tolerance');
      }
    } else if (!arg.startsWith('--')) {
      files.push(arg);
    } else {
      throw new Error('unknown or invalid option');
    }
  }
  if (files.length !== 2) {
    throw new Error('usage: node perf/compare.mjs BASELINE.jsonl CANDIDATE.jsonl [--thresholds FILE] [--duration-tolerance-ms MS] [--synthetic]');
  }

  const [baseline, candidate, thresholds] = await Promise.all([
    load(files[0], 'baseline', kind),
    load(files[1], 'candidate', kind),
    loadThresholds(thresholdFile),
  ]);
  const groups = compare(baseline, candidate, thresholds, durationToleranceMs ?? 0);
  const passed = groups.every(group => Object.values(group.metrics).every(metric => !metric.regressed));
  console.log(JSON.stringify({ kind, passed, groups }, null, 2));
  return passed ? 0 : 1;
}

try {
  process.exitCode = await main(process.argv.slice(2));
} catch (error) {
  console.error('Invalid performance comparison: ' + error.message);
  process.exitCode = 2;
}
