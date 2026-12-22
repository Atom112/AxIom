'use strict';
const { execFileSync, spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
const targetDir = path.resolve(root, '..', '..', 'target');
const run = (cmd, args, opts = {}) => {
  execFileSync(cmd, args, { cwd: root, stdio: 'inherit', ...opts });
};

run(process.execPath, [path.join(root, 'node_modules', 'vite', 'bin', 'vite.js'), 'build']);
run('cargo', ['build', '--manifest-path', path.join(root, 'src-tauri', 'Cargo.toml')], { env: { ...process.env, CARGO_TARGET_DIR: targetDir } });

const exe = path.join(
  targetDir,
  'debug',
  process.platform === 'win32' ? 'axiom-tauri-example.exe' : 'axiom-tauri-example'
);
if (!fs.existsSync(exe)) throw new Error(`Tauri example binary missing: ${exe}`);
const result = spawnSync(exe, [], {
  cwd: root,
  stdio: 'inherit',
  timeout: 60000,
  env: { ...process.env, AXIOM_SMOKE: '1' },
});
if (result.error) {
  console.error('Tauri smoke failed to start:', result.error);
  process.exit(1);
}
process.exit(result.status === null ? 1 : result.status);
