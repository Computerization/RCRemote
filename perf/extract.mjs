import { createReadStream } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { createInterface } from 'node:readline';

const logLine = /^(?:\[[^\]\r\n]+\] I )?\[client:([a-f0-9]{16})\] (connected|screen|settings|receive) (.*)$/u;
const aliases = ['trial', 'source', 'destination', 'path', 'scenario'];
const fields = [...aliases, 'file', 'session', 'first_window', 'windows',
  'width', 'height', 'codec', 'target_fps', 'transport'];

function integer(value, min = 1, max = Number.MAX_SAFE_INTEGER) {
  return Number.isSafeInteger(value) && value >= min && value <= max;
}

function validateTrial(trial) {
  if (!trial || typeof trial !== 'object' || Array.isArray(trial)
    || Object.keys(trial).some(key => !fields.includes(key))
    || !aliases.every(key => typeof trial[key] === 'string'
      && /^[a-z0-9]+(?:-[a-z0-9]+)*$/u.test(trial[key]) && trial[key].length <= 24)
    || typeof trial.file !== 'string' || !trial.file.trim()
    || (Object.hasOwn(trial, 'session') && (typeof trial.session !== 'string' || !/^[a-f0-9]{16}$/u.test(trial.session)))
    || !integer(trial.first_window) || !integer(trial.windows, 1, 1800)
    || !integer(trial.first_window + trial.windows - 1)
    || !integer(trial.width, 1, 65535) || !integer(trial.height, 1, 65535)
    || !integer(trial.target_fps, 1, 120)
    || !['desktop', 'h264'].includes(trial.codec)
    || !['Direct', 'Relay', 'UdpPunch'].includes(trial.transport)) {
    throw new Error('invalid trial configuration');
  }
}

function logsFields(text) {
  const fields = new Map();
  for (const [, name, value] of text.matchAll(/(?:^|\s)([a-z_][a-z_0-9]*)=(\S+)/gu)) {
    if (fields.has(name)) throw new Error('duplicate field in selected log record');
    fields.set(name, value);
  }
  return fields;
}

function logNumber(fields, name, min = 0) {
  const raw = fields.get(name);
  if (!/^\d+$/u.test(raw ?? '') || !integer(Number(raw), min)) {
    throw new Error('missing or invalid selected metric: ' + name);
  }
  return Number(raw);
}

async function extractTrial(trial, directory, kind) {
  let session = trial.session;
  let seen = false;
  let transport;
  let size;
  let target;
  let configurationChanged = false;
  let window = 0;
  let duration = 0;
  let frames = 0;
  let bitrateTime = 0;
  let rttTime = 0;
  let drops = 0;
  const end = trial.first_window + trial.windows - 1;
  const stream = createReadStream(resolve(directory, trial.file), { encoding: 'utf8' });
  const lines = createInterface({ input: stream, crlfDelay: Infinity });
  try {
    for await (const line of lines) {
      const match = logLine.exec(line);
      if (!match) continue;
      const [, id, event, body] = match;
      session ??= id;
      if (id !== session) {
        if (!trial.session) throw new Error('log has multiple client sessions; select one explicitly');
        continue;
      }
      seen = true;
      if (window >= end) continue;
      const record = logsFields(body);
      if (event === 'connected') {
        const next = record.get('transport');
        configurationChanged ||= transport !== undefined && next !== transport;
        transport = next;
      } else if (event === 'screen') {
        const next = record.get('size');
        // A ScreenInfo update can also indicate a monitor or epoch change.
        configurationChanged ||= size !== undefined;
        size = next;
      } else if (event === 'settings') {
        const next = logNumber(record, 'target_fps', 1);
        configurationChanged ||= window > 0;
        target = next;
      } else {
        window++;
        const changed = configurationChanged;
        configurationChanged = false;
        if (window < trial.first_window) continue;
        if (changed) throw new Error('configuration changed within selected receive window');
        if (transport !== undefined && transport !== trial.transport) {
          throw new Error('connected transport differs from declared transport');
        }
        if (size !== undefined && size !== trial.width + 'x' + trial.height) {
          throw new Error('ScreenInfo size differs from declared resolution');
        }
        if (target !== undefined && target !== trial.target_fps) {
          throw new Error('logged target FPS differs from declared target FPS');
        }
        if (record.get('codec') !== trial.codec) {
          throw new Error('receive codec differs from declared codec or is unavailable');
        }
        const elapsed = logNumber(record, 'window_ms', 1);
        const rtt = logNumber(record, 'rtt_ms');
        const kbps = logNumber(record, 'kbps');
        duration += elapsed;
        frames += logNumber(record, 'frames');
        bitrateTime += kbps * elapsed;
        rttTime += rtt * elapsed;
        drops += logNumber(record, 'invalid') + logNumber(record, 'replaced');
        if (![duration, frames, bitrateTime, rttTime, drops].every(total => integer(total, 0))) {
          throw new Error('selected metrics exceed safe integer range');
        }
      }
    }
  } catch (error) {
    if (error.code) throw new Error('cannot read log input');
    throw error;
  } finally {
    lines.close();
    stream.destroy();
  }
  if (!seen || window < end) throw new Error('selected session or receive windows are missing');
  return {
    kind, trial: trial.trial, source: trial.source, destination: trial.destination,
    width: trial.width, height: trial.height, codec: trial.codec, target_fps: trial.target_fps,
    path: trial.path, scenario: trial.scenario, duration_ms: duration,
    fps: frames / duration * 1000, rtt_ms: rttTime / duration, kbps: bitrateTime / duration, drops,
  };
}

async function main(args) {
  const synthetic = args[1] === '--synthetic';
  if (args.length !== (synthetic ? 2 : 1) || args[0]?.startsWith('-')) {
    throw new Error('usage: node perf/extract.mjs MANIFEST.json [--synthetic]');
  }
  let manifest;
  try {
    manifest = JSON.parse(await readFile(args[0], 'utf8'));
  } catch {
    throw new Error('cannot read manifest JSON');
  }
  const kind = synthetic ? 'synthetic' : 'measured';
  if (!manifest || manifest.kind !== kind || !Array.isArray(manifest.trials) || !manifest.trials.length) {
    throw new Error('manifest needs nonempty trials and kind matching the selected mode');
  }
  const output = [];
  const keys = new Set();
  for (const [index, trial] of manifest.trials.entries()) {
    try {
      validateTrial(trial);
      const sample = await extractTrial(trial, dirname(resolve(args[0])), kind);
      const { duration_ms, fps, rtt_ms, kbps, drops, ...identity } = sample;
      const key = JSON.stringify(identity);
      if (keys.has(key)) throw new Error('duplicate trial within group');
      keys.add(key);
      output.push(JSON.stringify(sample));
    } catch (error) {
      throw new Error('trial ' + (index + 1) + ': ' + error.message);
    }
  }
  process.stdout.write(output.join('\n') + '\n');
}

try {
  await main(process.argv.slice(2));
} catch (error) {
  console.error('Invalid extraction: ' + error.message);
  process.exitCode = 2;
}
