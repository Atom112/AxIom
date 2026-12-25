// One-command verification. Runs the acceptance lanes from AGENTS.md §3.2 locally.
// Usage: node scripts/verify.mjs [--rust] [--schema] [--names] [--header] [--native] [--node] [--all]
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { npmCommand } from './lib/npm.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

const argv = process.argv.slice(2);
const wants = (flag) => argv.includes(flag);
const all = wants('--all');
const lane = (flag) => all || wants(flag);
const anyLane = ['--rust', '--schema', '--names', '--header', '--native', '--node'].some(lane);
if (argv.length === 0 || !anyLane) {
  console.error('usage: node scripts/verify.mjs [--rust] [--schema] [--names] [--header] [--native] [--node] [--all]');
  process.exit(2);
}

function run(cmd, args, { cwd = root, shell = false, env } = {}) {
  // npm routes through the node binary + npm-cli.js (see lib/npm.mjs): bare
  // 'npm' is not spawnable shell-less on GitHub Windows runners.
  let exe = cmd;
  let exeArgs = args;
  if (cmd === 'npm') {
    const resolved = npmCommand();
    exe = resolved.cmd;
    exeArgs = [...resolved.args, ...args];
  }
  const label = `${cmd} ${args.join(' ')}`;
  console.log(`verify: ${label}`);
  const res = spawnSync(exe, exeArgs, { cwd, stdio: 'inherit', shell, env: env ?? process.env });
  if (res.error) {
    console.error(`verify: failed to start: ${label}: ${res.error.message}`);
    process.exit(1);
  }
  if (res.status !== 0) {
    console.error(`verify: FAILED (exit ${res.status}): ${label}`);
    process.exit(res.status ?? 1);
  }
}

function hasCommand(cmd) {
  const probe = spawnSync(cmd, ['--version'], { stdio: 'ignore' });
  return probe.status === 0;
}

function npm(prefixArgs) {
  const args = ['--prefix', ...prefixArgs];
  run('npm', args);
}

if (lane('--names')) {
  run('node', ['scripts/names.mjs', '--check']);
}

if (lane('--schema')) {
  run('cargo', ['run', '-p', 'axiom-agent-core', '--example', 'export_schema']);
  run('cargo', ['run', '-p', 'axiom-agent-core', '--example', 'export_schema', '--', '--check']);
}

if (lane('--rust')) {
  run('cargo', ['fmt', '--all', '--', '--check']);
  run('cargo', ['clippy', '--workspace', '--all-targets', '--', '-D', 'warnings']);
  run('cargo', ['metadata', '--no-deps', '--format-version', '1']);
  run('cargo', ['test', '-p', 'axiom-agent-core', '--lib']);
  run('cargo', ['test', '-p', 'axiom-agent-core', '--lib', '--test', 'contracts']);
  run('cargo', ['run', '-p', 'axiom-agent-core', '--example', 'export_schema', '--', '--check']);
  run('cargo', ['test', '-p', 'axiom-agent-providers', '--test', 'retry', '--test', 'streaming']);
  run('cargo', ['test', '-p', 'axiom-agent-runtime', '--test', 'contracts', '--test', 'sessions', '--test', 'events', '--test', 'turns', '--test', 'tools', '--test', 'bridge', '--test', 'extensions', '--test', 'host', '--test', 'hooks', '--test', 'context_budget', '--test', 'store', '--test', 'subagent', '--test', 'telemetry']);
  run('cargo', ['test', '-p', 'axiom-agent-capi', '--lib', '--test', 'ffi']);
  run('cargo', ['test', '-p', 'axiom-agent-tauri', '--features', 'tauri', '--test', 'commands']);
}

if (lane('--header')) {
  fs.mkdirSync(path.join(root, 'build'), { recursive: true });
  run('cbindgen', ['--config', 'crates/axiom-capi/cbindgen.toml', '--crate', 'axiom-agent-capi', '--output', 'build/axiom.generated.h']);
  // Same comparison CI uses: git diff --no-index --ignore-cr-at-eol.
  run('git', ['diff', '--no-index', '--ignore-cr-at-eol', '--', 'include/axiom/axiom.h', 'build/axiom.generated.h']);
}

if (lane('--native')) {
  if (!hasCommand('cmake')) {
    if (all) {
      console.log('verify: --native skipped (cmake not found; part of --all)');
    } else {
      console.error('verify: --native requires cmake (and ninja plus a C11/C++17 toolchain)');
      process.exit(1);
    }
  } else {
    run('cmake', ['-S', '.', '-B', 'build/sdk', '-G', 'Ninja', '-DCMAKE_BUILD_TYPE=Release', '-DAXIOM_BUILD_QT=ON']);
    run('cmake', ['--build', 'build/sdk']);
    run('ctest', ['--test-dir', 'build/sdk', '-R', '^(c_|cpp_|qt_)', '--no-tests=error', '--output-on-failure']);
    run('cmake', ['--install', 'build/sdk', '--prefix', 'build/install']);
    run('cmake', ['-S', 'tests/consumer', '-B', 'build/consumer', '-G', 'Ninja', '-DAxIom_DIR:PATH=build/install/lib/cmake/AxIom']);
    run('cmake', ['--build', 'build/consumer']);
    run('ctest', ['--test-dir', 'build/consumer', '--no-tests=error', '--output-on-failure']);
  }
}

if (lane('--node')) {
  if (!hasCommand('npm')) {
    if (all) {
      console.log('verify: --node skipped (npm not found; part of --all)');
    } else {
      console.error('verify: --node requires npm');
      process.exit(1);
    }
  } else {
    npm(['bindings/axiom-napi', 'ci']);
    npm(['bindings/axiom-napi', 'run', 'build']);
    npm(['bindings/axiom-napi', 'test']);
    npm(['bindings/axiom-napi', 'run', 'parity']);
    npm(['bindings/axiom-napi', 'run', 'pack:platform']);
  }
}

console.log('verify ok');
