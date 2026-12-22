// Merge per-platform staged dist trees into one verified dist/ tree.
// Shared platform-independent files (crates, main npm tarball, docs, schema, examples) are taken
// from the Linux stage so CRLF/LF checkout differences on Windows cannot produce conflicting
// checksums. Each platform contributes only its SDK archive, platform npm tarball, and manifest.
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { walkFiles } from './lib/archive.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const stagedDir = path.resolve(root, process.argv[2] || 'staged');
const distDir = path.resolve(root, process.argv[3] || 'dist');

function fail(message) {
  console.error(`release merge failed: ${message}`);
  process.exit(1);
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

function verifyStageSums(stageDist, stageName) {
  const sumsPath = path.join(stageDist, 'SHA256SUMS');
  if (!fs.existsSync(sumsPath)) fail(`${stageName}: missing dist/SHA256SUMS`);
  const sums = new Map();
  for (const line of fs.readFileSync(sumsPath, 'utf8').split(/\r?\n/)) {
    if (!line.trim()) continue;
    const m = /^([0-9a-f]{64})  (.+)$/.exec(line);
    if (!m) fail(`${stageName}: bad SHA256SUMS line: ${line}`);
    sums.set(m[2], m[1]);
  }
  const files = walkFiles(stageDist).filter(({ rel }) => rel !== 'SHA256SUMS');
  const relSet = new Set(files.map(({ rel }) => rel));
  for (const [rel, expected] of sums) {
    if (!relSet.has(rel)) fail(`${stageName}: SHA256SUMS lists missing file ${rel}`);
    const actual = sha256(path.join(stageDist, rel));
    if (actual !== expected) fail(`${stageName}: checksum mismatch for ${rel}`);
  }
  for (const rel of relSet) if (!sums.has(rel)) fail(`${stageName}: file not listed in SHA256SUMS: ${rel}`);
  return files.map(({ rel }) => rel);
}

function copyFile(src, dst) {
  if (!fs.existsSync(src)) fail(`missing staged file ${src}`);
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.copyFileSync(src, dst);
}

function copyTree(src, dst) {
  fs.mkdirSync(dst, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const from = path.join(src, entry.name);
    const to = path.join(dst, entry.name);
    if (entry.isDirectory()) copyTree(from, to);
    else if (entry.isFile()) fs.copyFileSync(from, to);
  }
}

if (!fs.existsSync(stagedDir)) fail(`staged directory not found: ${stagedDir}`);
const stages = fs.readdirSync(stagedDir, { withFileTypes: true })
  .filter((entry) => entry.isDirectory() && entry.name.startsWith('stage-'))
  .map((entry) => entry.name)
  .sort();
if (stages.length === 0) fail(`no stage-* directories in ${stagedDir}`);

const baseStage = stages.find((name) => name.includes('linux'))
  || stages.find((name) => !name.includes('win32'))
  || stages[0];
const baseDist = path.join(stagedDir, baseStage, 'dist');
if (!fs.existsSync(baseDist)) fail(`${baseStage}: missing dist directory`);

for (const stage of stages) {
  const stageDist = path.join(stagedDir, stage, 'dist');
  if (!fs.existsSync(stageDist)) fail(`${stage}: missing dist directory`);
  verifyStageSums(stageDist, stage);
}

fs.rmSync(distDir, { recursive: true, force: true });
copyTree(baseDist, distDir);

for (const stage of stages) {
  if (stage === baseStage) continue;
  const stageDist = path.join(stagedDir, stage, 'dist');
  const manifests = fs.readdirSync(stageDist).filter((f) => /^staging-.*\.json$/.test(f));
  if (manifests.length === 0) fail(`${stage}: no staging manifest found`);
  for (const manifestFile of manifests) {
    const manifest = JSON.parse(fs.readFileSync(path.join(stageDist, manifestFile), 'utf8'));
    for (const rel of [manifestFile, manifest.sdkArchive, manifest.npmPlatformTarball].filter(Boolean)) {
      copyFile(path.join(stageDist, rel), path.join(distDir, rel));
    }
  }
}

const mergedFiles = walkFiles(distDir)
  .filter(({ rel }) => rel !== 'SHA256SUMS')
  .sort((a, b) => a.rel.localeCompare(b.rel));
const lines = mergedFiles.map(({ rel, full }) => `${sha256(full)}  ${rel}`);
fs.writeFileSync(path.join(distDir, 'SHA256SUMS'), `${lines.join('\n')}\n`);
console.log(`release merge complete: ${stages.length} platform stage(s), base ${baseStage}, ${mergedFiles.length + 1} files in dist/`);
