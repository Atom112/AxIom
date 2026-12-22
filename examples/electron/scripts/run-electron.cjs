'use strict';
// Ensures a real Electron binary is available (workaround for npm 12 / Node 26 install-script
// blocking and extract-zip hangs), then launches Electron with the given arguments.
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const zlib = require('node:zlib');

const pkgDir = path.resolve(__dirname, '..');
const electronDir = path.join(pkgDir, 'node_modules', 'electron');
const distDir = path.join(electronDir, 'dist');

function platformPath() {
  if (process.platform === 'win32') return 'electron.exe';
  if (process.platform === 'darwin') return 'Electron.app/Contents/MacOS/Electron';
  return 'electron';
}

function extractZip(zipPath, outDir) {
  const buf = fs.readFileSync(zipPath);
  let eocd = -1;
  for (let i = buf.length - 22; i >= Math.max(0, buf.length - 65557); i -= 1) {
    if (buf.readUInt32LE(i) === 0x06054b50) { eocd = i; break; }
  }
  if (eocd < 0) throw new Error('invalid zip: end of central directory not found');
  const total = buf.readUInt16LE(eocd + 10);
  let offset = buf.readUInt32LE(eocd + 16);
  const outRoot = path.resolve(outDir);
  fs.mkdirSync(outRoot, { recursive: true });
  for (let n = 0; n < total; n += 1) {
    if (buf.readUInt32LE(offset) !== 0x02014b50) throw new Error('invalid zip central directory');
    const method = buf.readUInt16LE(offset + 10);
    const compressedSize = buf.readUInt32LE(offset + 20);
    const nameLen = buf.readUInt16LE(offset + 28);
    const extraLen = buf.readUInt16LE(offset + 30);
    const commentLen = buf.readUInt16LE(offset + 32);
    const localOffset = buf.readUInt32LE(offset + 42);
    const rawName = buf.toString('utf8', offset + 46, offset + 46 + nameLen).replace(/\\/g, '/');
    offset += 46 + nameLen + extraLen + commentLen;
    const parts = rawName.split('/').filter((p) => p.length > 0 && p !== '.');
    if (parts.some((p) => p === '..') || rawName.startsWith('/') || /^[A-Za-z]:/.test(rawName)) {
      throw new Error(`unsafe zip entry: ${rawName}`);
    }
    if (parts.length === 0) continue;
    const target = path.join(outRoot, ...parts);
    if (rawName.endsWith('/')) {
      fs.mkdirSync(target, { recursive: true });
      continue;
    }
    if (buf.readUInt32LE(localOffset) !== 0x04034b50) throw new Error('invalid zip local header');
    const lNameLen = buf.readUInt16LE(localOffset + 26);
    const lExtraLen = buf.readUInt16LE(localOffset + 28);
    const dataStart = localOffset + 30 + lNameLen + lExtraLen;
    const compressed = buf.subarray(dataStart, dataStart + compressedSize);
    let data;
    if (method === 0) data = compressed;
    else if (method === 8) data = zlib.inflateRawSync(compressed);
    else throw new Error(`unsupported zip method ${method} for ${rawName}`);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, data);
    if (process.platform !== 'win32') fs.chmodSync(target, 0o755);
  }
}

async function ensureElectron() {
  const electronPkg = JSON.parse(fs.readFileSync(path.join(electronDir, 'package.json'), 'utf8'));
  const exe = path.join(distDir, platformPath());
  const pathTxt = path.join(electronDir, 'path.txt');
  if (fs.existsSync(exe) && fs.existsSync(pathTxt)) return exe;
  const { downloadArtifact } = require('@electron/get');
  const checksums = JSON.parse(fs.readFileSync(path.join(electronDir, 'checksums.json'), 'utf8'));
  const zipPath = await downloadArtifact({
    version: electronPkg.version,
    artifactName: 'electron',
    platform: process.platform,
    arch: process.arch,
    checksums,
  });
  fs.rmSync(distDir, { recursive: true, force: true });
  extractZip(zipPath, distDir);
  fs.writeFileSync(pathTxt, platformPath());
  if (!fs.existsSync(exe)) throw new Error(`Electron binary missing after extraction: ${exe}`);
  return exe;
}

(async () => {
  try {
    const exe = await ensureElectron();
    const result = spawnSync(exe, [pkgDir, ...process.argv.slice(2)], { stdio: 'inherit' });
    if (result.error) throw result.error;
    process.exit(result.status === null ? 1 : result.status);
  } catch (err) {
    console.error('failed to launch Electron:', err);
    process.exit(1);
  }
})();
