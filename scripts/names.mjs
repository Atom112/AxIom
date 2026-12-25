// Registry name preflight. Read-only: never publishes, claims, or creates packages.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const namesFile = path.join(root, 'release/names.json');
const names = JSON.parse(fs.readFileSync(namesFile, 'utf8'));
const checkOnly = process.argv.includes('--check');

async function npmStatus(name) {
  try {
    const res = await fetch(`https://registry.npmjs.org/${encodeURIComponent(name)}`, {
      method: 'HEAD',
      signal: AbortSignal.timeout(8000),
    });
    if (res.status === 404) return 'available';
    if (res.status === 200) {
      // A taken name only blocks when it is not ours: fetch the manifest and accept it
      // when the latest dist-tag equals the workspace version we are releasing
      // (re-release / preflight of an already-published set).
      try {
        const full = await fetch(`https://registry.npmjs.org/${encodeURIComponent(name)}`, {
          signal: AbortSignal.timeout(8000),
        });
        const info = await full.json();
        const latest = info && info['dist-tags'] && info['dist-tags'].latest;
        if (latest === workspaceVersion()) return 'published-by-us';
      } catch { /* fall through to conflict */ }
      return 'conflict';
    }
    return `unknown(http ${res.status})`;
  } catch (err) {
    return `unknown(${err && err.message ? err.message : 'network error'})`;
  }
}

async function crateStatus(name) {
  try {
    const res = await fetch(`https://crates.io/api/v1/crates/${encodeURIComponent(name)}`, {
      method: 'GET',
      headers: { 'user-agent': 'axiom-names-preflight/0.0.1' },
      signal: AbortSignal.timeout(8000),
    });
    if (res.status === 404) return 'available';
    if (res.status === 200) {
      // A taken name is only acceptable when the published version is ours: the workspace
      // version we are releasing already exists in the registry (re-release / preflight of
      // an already-published set). Any other owned version still blocks.
      try {
        const info = await res.json();
        const current = info && info.versions && info.versions[0] && info.versions[0].num;
        const wanted = workspaceVersion();
        if (current === wanted) return 'published-by-us';
      } catch { /* fall through to conflict */ }
      return 'conflict';
    }
    return `unknown(http ${res.status})`;
  } catch (err) {
    return `unknown(${err && err.message ? err.message : 'network error'})`;
  }
}

function workspaceVersion() {
  const text = fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8');
  const m = /\[workspace\.package\][\s\S]*?\bversion\s*=\s*"([^"]+)"/.exec(text);
  if (!m) throw new Error('cannot read workspace version');
  return m[1];
}

async function main() {
  const report = [];
  let blocked = false;
  const scopeVerified = Boolean(names.scopeAuthorization && names.scopeAuthorization.verified);

  for (const candidate of names.candidates.npm.main) {
    const status = await npmStatus(candidate);
    let state = status;
    if (candidate.startsWith('@') && !scopeVerified && status === 'available') {
      state = 'available-unverified-scope';
    }
    if (state === 'conflict' || state.startsWith('unknown')) blocked = true;
    report.push({ registry: 'npm', name: candidate, status: state, role: candidate === names.npm.main ? 'selected' : 'candidate/fallback' });
  }
  for (const suffix of names.candidates.npm.platformSuffixes) {
    const selected = names.npm.platformPackages[suffix];
    const status = await npmStatus(selected);
    if (status === 'conflict' || status.startsWith('unknown')) blocked = true;
    const scopedCandidate = `@axiom/agent-${suffix}`;
    report.push({ registry: 'npm', name: scopedCandidate, status: scopeVerified ? await npmStatus(scopedCandidate) : 'skipped(unverified scope)', role: 'candidate' });
    report.push({ registry: 'npm', name: selected, status, role: 'selected-platform' });
  }
  for (const crate of names.candidates.crates) {
    const status = await crateStatus(crate);
    if (status === 'conflict' || status.startsWith('unknown')) blocked = true;
    report.push({ registry: 'crates.io', name: crate, status, role: 'selected' });
  }
  const publishedByUs = report.filter((r) => r.status === 'published-by-us').length;

  console.log(`AxIom name preflight (${checkOnly ? 'check' : 'report'})`);
  console.log(`npm candidate main: ${names.candidates.npm.main[0]}`);
  console.log(`npm fallback main: ${names.candidates.npm.main[1]}`);
  console.log(`scope authorization verified: ${scopeVerified}`);
  console.log(`selected npm family: ${names.npm.main} (${names.selection.mode})`);
  console.log(`selected platform packages: ${JSON.stringify(names.npm.platformPackages)}`);
  console.log(`selected crates: ${JSON.stringify(names.crates)}`);
  for (const line of report) {
    console.log(`${line.registry.padEnd(9)} ${line.name.padEnd(40)} ${line.status.padEnd(28)} ${line.role}`);
  }
  if (!scopeVerified) {
    console.log('NOTE: npm scope ownership is unverified; external npm publication remains blocked and the local unscoped fallback family is selected.');
  }
  if (publishedByUs > 0) {
    console.log(`NOTE: ${publishedByUs} name(s) already publish this workspace version (published-by-us); re-publishing that version is a no-op.`);
  }
  if (blocked) {
    console.error('Preflight blocked: at least one selected or candidate name is taken or its status is unknown.');
    process.exitCode = 1;
  }
}

main().catch((err) => {
  console.error('name preflight failed:', err);
  process.exitCode = 1;
});
