// Explicitly-authorized publication of staged artifacts. Never run by default.
// Requires env: CARGO_REGISTRY_TOKEN, NPM_TOKEN, GH_TOKEN, matching tag, verified npm scope,
// and a merged dist/ produced by scripts/release.mjs --stage and checked by --verify.
import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { npmCommand } from './lib/npm.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const dist = path.join(root, 'dist');
const run = (cmd, args, opts = {}) => {
  // npm routes through the node binary + npm-cli.js (see lib/npm.mjs): bare
  // 'npm' is not spawnable shell-less on GitHub Windows runners.
  if (cmd === 'npm') {
    const { cmd: exe, args: prefix } = npmCommand();
    return execFileSync(exe, [...prefix, ...args], { cwd: root, stdio: 'inherit', ...opts });
  }
  return execFileSync(cmd, args, { cwd: root, stdio: 'inherit', ...opts });
};
function fail(msg) { console.error(`publish blocked: ${msg}`); process.exit(1); }
function version() {
  const m = /\[workspace\.package\][\s\S]*?\bversion\s*=\s*"([^"]+)"/.exec(fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8'));
  if (!m) fail('cannot read workspace version');
  return m[1];
}
function sha256(file) { return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex'); }
async function fetchJson(url, headers = {}) {
  const res = await fetch(url, { headers: { 'user-agent': 'axiom-release/0.0.1', ...headers } });
  return { status: res.status, body: res.status === 404 ? null : await res.json().catch(() => null) };
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function main() {
  if (process.env.AXIOM_PUBLISH_AUTHORIZED !== 'true') fail('AXIOM_PUBLISH_AUTHORIZED is not true');
  for (const key of ['CARGO_REGISTRY_TOKEN', 'NPM_TOKEN', 'GH_TOKEN']) if (!process.env[key]) fail(`missing ${key}`);
  const v = version();
  if (process.env.GITHUB_REF_NAME && process.env.GITHUB_REF_NAME !== `v${v}`) fail(`tag ${process.env.GITHUB_REF_NAME} != v${v}`);
  run(process.execPath, ['scripts/release.mjs', '--verify']);
  run(process.execPath, ['scripts/names.mjs', '--check']);
  const names = JSON.parse(fs.readFileSync(path.join(root, 'release/names.json'), 'utf8'));
  if (!names.scopeAuthorization.verified) fail('npm scope ownership is unverified; external npm publication remains blocked');
  // Scope proof: the selected family's org must be accessible with the publishing token.
  // npm pack mangles scoped names to flat tarballs: @axiom-native/agent -> axiom-native-agent-<v>.tgz
  const mangle = (pkgName) => pkgName.replace(/^@([^/]+)\//, '$1-');
  const npmScope = (names.npm.main.match(/^@([^/]+)\//) || [])[1];
  if (npmScope) {
    try {
      const { cmd: exe, args: prefix } = npmCommand();
      execFileSync(exe, [...prefix, 'org', 'ls', npmScope], { cwd: root, stdio: 'pipe' });
    } catch {
      fail(`npm org ls ${npmScope} failed; scope authorization not proven`);
    }
  }

  for (const pkg of ['axiom-agent-core', 'axiom-agent-providers', 'axiom-agent-runtime', 'axiom-agent-capi', 'axiom-agent-tauri']) {
    const crateFile = path.join(dist, `${pkg}-${v}.crate`);
    if (!fs.existsSync(crateFile)) fail(`missing ${crateFile}`);
    const info = await fetchJson(`https://crates.io/api/v1/crates/${pkg}/${v}`);
    if (info.status === 200) {
      const remote = info.body && info.body.version && info.body.version.checksum;
      if (!remote || remote !== sha256(crateFile)) fail(`${pkg}@${v} already published with different checksum`);
      console.log(`${pkg}@${v} already published (checksum matches), skipping`);
      continue;
    }
    if (info.status !== 404) fail(`crates.io preflight for ${pkg} returned ${info.status}`);
    run('cargo', ['publish', '-p', pkg, '--locked']);
    for (let i = 0; i < 30; i += 1) {
      const check = await fetchJson(`https://crates.io/api/v1/crates/${pkg}/${v}`);
      if (check.status === 200) break;
      await sleep(3000);
    }
  }

  const publishNpm = (tarball) => {
    const base = path.basename(tarball);
    const spec = base.replace(/\.tgz$/, '');
    // package name is encoded in the tarball; ask npm for existing version via package.json inside.
    run('npm', ['publish', tarball, '--access', 'public'], { env: { ...process.env, NODE_AUTH_TOKEN: process.env.NPM_TOKEN } });
  };
  const platformPkgs = Object.values(names.npm.platformPackages);
  const platformFiles = platformPkgs.map((p) => path.join(dist, `${mangle(p)}-${v}.tgz`)).filter((f) => fs.existsSync(f));
  if (platformFiles.length !== platformPkgs.length) fail('merged dist must contain all four npm platform tarballs before publication');
  for (const file of platformFiles) publishNpm(file);
  publishNpm(path.join(dist, `${mangle(names.npm.main)}-${v}.tgz`));

  run('gh', ['release', 'create', `v${v}`, ...fs.readdirSync(dist).filter((f) => f !== 'SHA256SUMS').map((f) => path.join(dist, f)), path.join(dist, 'SHA256SUMS'), '--verify-tag', '--generate-notes'], { env: { ...process.env, GH_TOKEN: process.env.GH_TOKEN } });
  console.log(`published AxIom v${v}`);
}

main().catch((err) => { console.error('publish failed:', err); process.exit(1); });
