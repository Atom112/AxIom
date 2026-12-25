'use strict';
// Preflight for `npm test`: dist/ (and the native binary) are gitignored build
// outputs. Running tests against a stale binary silently tests old code — this
// happened when a Rust fix landed after the last build. Guard: if the newest
// Rust source under the runtime-linked crates is newer than dist/index.js,
// rebuild first. SKIPS the rebuild (exit 0 immediately) when
// AXIOM_SKIP_DIST_REBUILD=1.

const fs = require('node:fs');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const pkgDir = path.resolve(__dirname, '..');
const repoRoot = path.resolve(pkgDir, '../..');
const distEntry = path.join(pkgDir, 'dist', 'index.js');

if (process.env.AXIOM_SKIP_DIST_REBUILD === '1') process.exit(0);

if (!fs.existsSync(distEntry)) {
  console.log('[ensure-fresh-dist] dist/index.js missing; building…');
} else {
  const distMtime = fs.statSync(distEntry).mtimeMs;
  let newest = 0;
  const walk = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      if (entry.name === 'target' || entry.name.startsWith('.')) continue;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.name.endsWith('.rs')) {
        const m = fs.statSync(full).mtimeMs;
        if (m > newest) newest = m;
      }
    }
  };
  // Rust sources that compile into the .node binary: the runtime-linked crates
  // plus the napi binding crate itself (lib.rs changes need a rebuild too).
  const walkRoots = [
    path.join(repoRoot, 'crates', 'axiom-core', 'src'),
    path.join(repoRoot, 'crates', 'axiom-providers', 'src'),
    path.join(repoRoot, 'crates', 'axiom-runtime', 'src'),
    path.join(pkgDir, 'src'),
  ];
  for (const root of walkRoots) {
    if (fs.existsSync(root)) walk(root);
  }
  if (newest <= distMtime) process.exit(0);
  console.log('[ensure-fresh-dist] Rust sources newer than dist/; rebuilding…');
}

// Note: `process.execPath` is node.exe, not npm — spawn npm explicitly. On
// Windows execFileSync cannot spawn npm.cmd (bat), so go through cmd /c.
const isWin = process.platform === 'win32';
const file = isWin ? process.env.ComSpec || 'cmd.exe' : 'npm';
const args = isWin ? ['/c', 'npm', 'run', 'build'] : ['run', 'build'];
execFileSync(file, args, { cwd: pkgDir, stdio: 'inherit' });
