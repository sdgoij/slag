'use strict';

const { spawnSync } = require('node:child_process');
const path = require('node:path');

const RUN_TIMEOUT_MS = 60_000;

// ops counts the measured operation, not the loop iteration: prop_read and
// prop_write do eight accesses per iteration.
const WORKLOADS = [
  { name: 'arith', file: 'arith.js', ops: 10_000_000 },
  { name: 'prop_read', file: 'prop_read.js', ops: 16_000_000 },
  { name: 'prop_write', file: 'prop_write.js', ops: 16_000_000 },
  { name: 'call', file: 'call.js', ops: 5_000_000 },
  { name: 'array', file: 'array.js', ops: 2_000_000 },
  { name: 'string', file: 'string.js', ops: 2_000_000 },
];

// VM2 fallback-family referee rows. `ops` is the measured iteration count.
const FEATURE_WORKLOADS = [
  { name: 'plain-class', file: 'features/plain-class.js', ops: 3_000_000 },
  { name: 'decorators', file: 'features/decorators.js', ops: 3_000_000 },
  { name: 'fields', file: 'features/fields.js', ops: 500_000 },
  { name: 'plain-field', file: 'features/plain-field.js', ops: 500_000 },
  { name: 'default-derived', file: 'features/default-derived.js', ops: 500_000 },
  { name: 'eval-hot', file: 'features/eval-hot.js', ops: 10_000_000 },
  { name: 'eval-direct', file: 'features/eval-direct.js', ops: 10_000_000 },
];

const SUITES = { steady: WORKLOADS, features: FEATURE_WORKLOADS };

const DIR = __dirname;

function usage(message) {
  if (message) {
    console.error('run.js: ' + message);
  }
  console.error(
    'usage: node tools/steady/run.js --bin <path> [--rounds <n>] [--mode jitless|default]\n' +
      '         [--suite steady|features|all] [--compare-env NAME=VALUE]\n' +
      '       node tools/steady/run.js --pair <binA> <binB> [--rounds <n>] [--mode jitless|default]\n' +
      '         [--suite steady|features|all]\n' +
      '\n' +
      '--compare-env runs the same --bin twice per round: A with NAME unset and B with\n' +
      'NAME=VALUE, interleaved, and reports A/B with matching checksums.'
  );
  process.exit(2);
}

function parseArgs(argv) {
  const options = { bin: null, pair: null, rounds: 5, mode: 'jitless', suite: 'steady', compareEnv: null };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const value = () => {
      i += 1;
      if (i >= argv.length) {
        usage('missing value for ' + arg);
      }
      return argv[i];
    };
    switch (arg) {
      case '--bin':
        options.bin = path.resolve(value());
        break;
      case '--pair': {
        const a = path.resolve(value());
        const b = path.resolve(value());
        options.pair = [a, b];
        break;
      }
      case '--rounds': {
        const raw = value();
        if (!/^[1-9][0-9]*$/.test(raw)) {
          usage('--rounds needs a positive integer');
        }
        options.rounds = Number(raw);
        break;
      }
      case '--mode':
        options.mode = value();
        if (options.mode !== 'jitless' && options.mode !== 'default') {
          usage('--mode is jitless or default');
        }
        break;
      case '--suite':
        options.suite = value();
        if (!Object.prototype.hasOwnProperty.call(SUITES, options.suite) && options.suite !== 'all') {
          usage('--suite is steady, features or all');
        }
        break;
      case '--compare-env': {
        const raw = value();
        const match = /^([A-Za-z_][A-Za-z0-9_]*)=(.+)$/.exec(raw);
        if (!match) {
          usage('--compare-env needs NAME=VALUE');
        }
        options.compareEnv = { name: match[1], value: match[2] };
        break;
      }
      default:
        usage('unknown argument ' + arg);
    }
  }
  if (options.bin && options.pair) {
    usage('pass --bin or --pair, not both');
  }
  if (!options.bin && !options.pair) {
    usage('--bin is required');
  }
  if (options.compareEnv && !options.bin) {
    usage('--compare-env needs --bin (not --pair)');
  }
  return options;
}

function workloadsFor(options) {
  if (options.suite === 'all') {
    return [...WORKLOADS, ...FEATURE_WORKLOADS];
  }
  return SUITES[options.suite];
}

function runOnce(bin, workload, mode, envOverride) {
  const args = mode === 'jitless' ? ['--jitless', path.join(DIR, workload.file)] : [path.join(DIR, workload.file)];
  const env = { ...process.env };
  if (envOverride) {
    if (envOverride.value === null) {
      delete env[envOverride.name];
    } else {
      env[envOverride.name] = envOverride.value;
    }
  }
  const started = process.hrtime.bigint();
  const result = spawnSync(bin, args, {
    cwd: DIR,
    encoding: 'utf8',
    timeout: RUN_TIMEOUT_MS,
    killSignal: 'SIGKILL',
    maxBuffer: 1 << 20,
    env,
    windowsHide: true,
  });
  const ms = Number(process.hrtime.bigint() - started) / 1e6;
  if (result.error) {
    const reason =
      result.error.code === 'ETIMEDOUT'
        ? 'timed out after ' + RUN_TIMEOUT_MS / 1000 + 's'
        : result.error.message;
    throw new Error(workload.name + ': ' + reason);
  }
  if (result.signal) {
    throw new Error(workload.name + ': killed by ' + result.signal);
  }
  if (result.status !== 0) {
    const stderr = (result.stderr || '').trim();
    throw new Error(workload.name + ': exit ' + result.status + (stderr ? '\n' + stderr : ''));
  }
  const lines = (result.stdout || '')
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  if (lines.length !== 1) {
    throw new Error(workload.name + ': expected one checksum line, got ' + lines.length);
  }
  const checksum = lines[0];
  if (!Number.isFinite(Number(checksum))) {
    throw new Error(workload.name + ': checksum is not a number: ' + JSON.stringify(checksum));
  }
  return { ms, checksum };
}

function emptyCell() {
  return { min: Infinity, max: -Infinity, checksum: null };
}

function record(cell, result, label) {
  if (cell.checksum === null) {
    cell.checksum = result.checksum;
  } else if (cell.checksum !== result.checksum) {
    throw new Error(label + ': checksum changed between runs (' + cell.checksum + ' vs ' + result.checksum + ')');
  }
  cell.min = Math.min(cell.min, result.ms);
  cell.max = Math.max(cell.max, result.ms);
}

function nsPerOp(cell, workload) {
  return (cell.min * 1e6) / workload.ops;
}

function spread(cell) {
  return ((cell.max - cell.min) / cell.min) * 100;
}

function formatSpread(cell) {
  return spread(cell).toFixed(1) + '%';
}

function printSingle(options, cells, workloads) {
  console.log('steady: suite=' + options.suite + ' mode=' + options.mode + ' rounds=' + options.rounds);
  console.log('bin: ' + options.bin);
  console.log('spread = (max - min) / min across the rounds');
  const header = 'workload'.padEnd(12) + 'ns/op'.padStart(12) + 'checksum'.padStart(18) + 'spread'.padStart(10);
  console.log(header);
  console.log('-'.repeat(header.length));
  for (const workload of workloads) {
    const cell = cells.get(workload.name);
    console.log(
      workload.name.padEnd(12) +
        nsPerOp(cell, workload).toFixed(3).padStart(12) +
        cell.checksum.padStart(18) +
        formatSpread(cell).padStart(10)
    );
  }
}

function printPair(options, cells, workloads, labelA, labelB) {
  console.log('steady: suite=' + options.suite + ' mode=' + options.mode + ' rounds=' + options.rounds);
  console.log('A: ' + labelA);
  console.log('B: ' + labelB);
  console.log('ratio = A ns/op / B ns/op; spread = (max - min) / min across the rounds');
  const header =
    'workload'.padEnd(12) +
    'A ns/op'.padStart(12) +
    'B ns/op'.padStart(12) +
    'A/B'.padStart(8) +
    'A spread'.padStart(10) +
    'B spread'.padStart(10) +
    'checksum'.padStart(18);
  console.log(header);
  console.log('-'.repeat(header.length));
  for (const workload of workloads) {
    const cell = cells.get(workload.name);
    const aNs = nsPerOp(cell.a, workload);
    const bNs = nsPerOp(cell.b, workload);
    console.log(
      workload.name.padEnd(12) +
        aNs.toFixed(3).padStart(12) +
        bNs.toFixed(3).padStart(12) +
        (aNs / bNs).toFixed(3).padStart(8) +
        formatSpread(cell.a).padStart(10) +
        formatSpread(cell.b).padStart(10) +
        cell.a.checksum.padStart(18)
    );
  }
}

function runSingle(options, workloads) {
  const cells = new Map(workloads.map((workload) => [workload.name, emptyCell()]));
  for (let round = 0; round < options.rounds; round++) {
    for (const workload of workloads) {
      record(cells.get(workload.name), runOnce(options.bin, workload, options.mode), workload.name);
    }
  }
  printSingle(options, cells, workloads);
}

function runInterleaved(options, workloads, entries, labelA, labelB) {
  const cells = new Map(workloads.map((workload) => [workload.name, { a: emptyCell(), b: emptyCell() }]));
  for (let round = 0; round < options.rounds; round++) {
    const order = round % 2 === 0 ? [entries[0], entries[1]] : [entries[1], entries[0]];
    for (const workload of workloads) {
      const cell = cells.get(workload.name);
      for (const [bin, envOverride, key] of order) {
        record(cell[key], runOnce(bin, workload, options.mode, envOverride), workload.name);
      }
      if (cell.a.checksum !== cell.b.checksum) {
        throw new Error(
          workload.name + ': checksum mismatch, A=' + cell.a.checksum + ' B=' + cell.b.checksum
        );
      }
    }
  }
  printPair(options, cells, workloads, labelA, labelB);
}

function runPair(options, workloads) {
  const [a, b] = options.pair;
  runInterleaved(
    options,
    workloads,
    [
      [a, null, 'a'],
      [b, null, 'b'],
    ],
    a,
    b
  );
}

function runSeam(options, workloads) {
  const { name, value } = options.compareEnv;
  runInterleaved(
    options,
    workloads,
    [
      [options.bin, { name, value: null }, 'a'],
      [options.bin, { name, value }, 'b'],
    ],
    options.bin + ' (unset ' + name + ')',
    options.bin + ' (' + name + '=' + value + ')'
  );
}

const options = parseArgs(process.argv.slice(2));
const workloads = workloadsFor(options);
try {
  if (options.compareEnv) {
    runSeam(options, workloads);
  } else if (options.pair) {
    runPair(options, workloads);
  } else {
    runSingle(options, workloads);
  }
} catch (error) {
  console.error('steady: ' + error.message);
  process.exit(1);
}
