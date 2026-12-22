// Assembles platform-specific npm subpackages from release/names.json and packs them.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const pkgDir = path.resolve(here, '..');
const repoRoot = path.resolve(pkgDir, '../..');
const packageJson = JSON.parse(fs.readFileSync(path.join(pkgDir, 'package.json'), 'utf8'));
const names = JSON.parse(fs.readFileSync(path.join(repoRoot, 'release/names.json'), 'utf8'));
const outRoot = path.join(pkgDir, 'platforms');
const packDir = path.join(repoRoot, 'build/npm-platform');
fs.mkdirSync(packDir, { recursive: true });
fs.mkdirSync(outRoot, { recursive: true });

const suffixes = [
  { suffix: 'win32-x64-msvc', os: ['win32'], cpu: ['x64'] },
  { suffix: 'darwin-arm64', os: ['darwin'], cpu: ['arm64'] },
  { suffix: 'darwin-x64', os: ['darwin'], cpu: ['x64'] },
  { suffix: 'linux-x64-gnu', os: ['linux'], cpu: ['x64'], libc: ['glibc'] },
];

// Assemble the publishable main package with optionalDependencies for all four platform packages.
const optionalDependencies = {};
for (const entry of suffixes) {
  const pkgName = names.npm.platformPackages[entry.suffix];
  if (!pkgName) throw new Error(`release/names.json missing platform package for ${entry.suffix}`);
  optionalDependencies[pkgName] = packageJson.version;
}
const mainDir = path.join(repoRoot, 'build', 'npm-main-package');
fs.rmSync(mainDir, { recursive: true, force: true });
fs.mkdirSync(mainDir, { recursive: true });
for (const item of ['dist', 'README.md', 'LICENSE']) {
  const src = path.join(pkgDir, item);
  const dst = path.join(mainDir, item);
  if (fs.existsSync(src)) fs.cpSync(src, dst, { recursive: true });
}
const mainManifest = { ...packageJson, optionalDependencies };
fs.writeFileSync(path.join(mainDir, 'package.json'), JSON.stringify(mainManifest, null, 2) + '\n');
const mainTarball = execFileSync('npm', ['pack', mainDir, '--pack-destination', packDir], {
  cwd: pkgDir,
  encoding: 'utf8',
  shell: process.platform === 'win32',
}).trim().split(/\r?\n/).pop();
console.log(`packed ${mainTarball}`);

for (const entry of suffixes) {
  const name = names.npm.platformPackages[entry.suffix];
  if (!name) throw new Error(`release/names.json missing platform package for ${entry.suffix}`);
  const dir = path.join(outRoot, name);
  fs.mkdirSync(dir, { recursive: true });
  const binaryName = `axiom-napi.${entry.suffix}.node`;
  const source = path.join(pkgDir, binaryName);
  const hasBinary = fs.existsSync(source);
  if (hasBinary) fs.copyFileSync(source, path.join(dir, binaryName));
  const manifest = {
    name,
    version: packageJson.version,
    description: `AxIom Node bindings native binary for ${entry.suffix}`,
    license: packageJson.license,
    main: binaryName,
    files: [binaryName],
    os: entry.os,
    cpu: entry.cpu,
    ...(entry.libc ? { libc: entry.libc } : {}),
  };
  fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify(manifest, null, 2) + '\n');
  if (hasBinary) {
    const tarball = execFileSync('npm', ['pack', dir, '--pack-destination', packDir], {
      cwd: pkgDir,
      encoding: 'utf8',
      shell: process.platform === 'win32',
    }).trim().split(/\r?\n/).pop();
    console.log(`packed ${tarball}`);
  } else {
    console.log(`skipped ${name}: local binary ${binaryName} is not built on this platform`);
  }
}
