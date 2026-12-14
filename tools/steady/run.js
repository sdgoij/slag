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

const DIR = __dirname;

function usage(message) {
  if (message) {
    console.error('run.js: ' + message);
  }
  console.error(
    'usage: node tools/steady/run.js --bin <path> [--rounds <n>] [--mode jitless|default]\n' +
      '       node tools/steady/run.js --pair <binA> <binB> [--rounds <n>] [--mode jitless|default]'
  );
  process.exit(2);
}

function parseArgs(argv) {
  const options = { bin: null, pair: null, rounds: 5, mode: 'jitless' };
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
  return options;
}

function runOnce(bin, workload, mode) {
  const args = mode === 'jitless' ? ['--jitless', path.join(DIR, workload.file)] : [path.join(DIR, workload.file)];
  const started = process.hrtime.bigint();
  const result = spawnSync(bin, args, {
    cwd: DIR,
    encoding: 'utf8',
    timeout: RUN_TIMEOUT_MS,
    killSignal: 'SIGKILL',
    maxBuffer: 1 << 20,
    env: { ...process.env },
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

function printSingle(options, cells) {
  console.log('steady: mode=' + options.mode + ' rounds=' + options.rounds);
  console.log('bin: ' + options.bin);
  console.log('spread = (max - min) / min across the rounds');
  const header = 'workload'.padEnd(12) + 'ns/op'.padStart(12) + 'checksum'.padStart(18) + 'spread'.padStart(10);
  console.log(header);
  console.log('-'.repeat(header.length));
  for (const workload of WORKLOADS) {
    const cell = cells.get(workload.name);
    console.log(
      workload.name.padEnd(12) +
        nsPerOp(cell, workload).toFixed(3).padStart(12) +
        cell.checksum.padStart(18) +
        formatSpread(cell).padStart(10)
    );
  }
}

function printPair(options, cells) {
  const [a, b] = options.pair;
  console.log('steady: mode=' + options.mode + ' rounds=' + options.rounds);
  console.log('A: ' + a);
  console.log('B: ' + b);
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
  for (const workload of WORKLOADS) {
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

function runSingle(options) {
  const cells = new Map(WORKLOADS.map((workload) => [workload.name, emptyCell()]));
  for (let round = 0; round < options.rounds; round++) {
    for (const workload of WORKLOADS) {
      record(cells.get(workload.name), runOnce(options.bin, workload, options.mode), workload.name);
    }
  }
  printSingle(options, cells);
}

function runPair(options) {
  const [a, b] = options.pair;
  const cells = new Map(WORKLOADS.map((workload) => [workload.name, { a: emptyCell(), b: emptyCell() }]));
  for (let round = 0; round < options.rounds; round++) {
    const order = round % 2 === 0 ? [[a, 'a'], [b, 'b']] : [[b, 'b'], [a, 'a']];
    for (const workload of WORKLOADS) {
      const cell = cells.get(workload.name);
      for (const [bin, key] of order) {
        record(cell[key], runOnce(bin, workload, options.mode), workload.name);
      }
      if (cell.a.checksum !== cell.b.checksum) {
        throw new Error(
          workload.name + ': checksum mismatch, A=' + cell.a.checksum + ' B=' + cell.b.checksum
        );
      }
    }
  }
  printPair(options, cells);
}

const options = parseArgs(process.argv.slice(2));
try {
  if (options.pair) {
    runPair(options);
  } else {
    runSingle(options);
  }
} catch (error) {
  console.error('steady: ' + error.message);
  process.exit(1);
}
