// Spawning npm across platforms without a shell:
//  - bare 'npm' resolves only where an executable (sh script / .exe) exists on PATH —
//    Git Bash locally: yes; GitHub Windows runners with bash steps: NO (npm is a .cmd
//    shim, and Node refuses shell-less .cmd spawns post CVE-2024-27980 with EINVAL).
//  - shell: true concatenates args into a shell string (DEP0190, injection-prone).
// The portable form: run the SAME node binary with npm's own CLI entry
// (npm ships with every Node distribution: <execDir>/node_modules/npm/bin/npm-cli.js).
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const execDir = path.dirname(process.execPath);
const candidates = [
  path.join(execDir, 'node_modules', 'npm', 'bin', 'npm-cli.js'),
  path.join(execDir, '..', 'lib', 'node_modules', 'npm', 'bin', 'npm-cli.js'), // POSIX prefix installs
];

export function npmCommand() {
  for (const cli of candidates) {
    if (fs.existsSync(cli)) return { cmd: process.execPath, args: [cli] };
  }
  return { cmd: 'npm', args: [] }; // fall back to PATH resolution (sh-script installs)
}

export function npmExecFileSync(args, opts = {}) {
  const { cmd, args: prefix } = npmCommand();
  return execFileSync(cmd, [...prefix, ...args], opts);
}
