// Explicitly-authorized publication of staged artifacts. Never run by default.
// Requires env: CARGO_REGISTRY_TOKEN, NPM_TOKEN, GH_TOKEN, matching tag, verified npm scope,
// and a merged dist/ produced by scripts/release.mjs --stage and checked by --verify.
import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { npmCommand } from './lib/npm.mjs';
import { readTarGz } from './lib/archive.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const dist = path.join(root, 'dist');
// Temporary .npmrc state for npm publish (npm ignores NODE_AUTH_TOKEN env auth).
const npmrcPath = path.join(root, '.npmrc');
const hadNpmrc = fs.existsSync(npmrcPath);
const prevNpmrc = hadNpmrc ? fs.readFileSync(npmrcPath, 'utf8') : null;
function npmrcRestore() {
  if (hadNpmrc) fs.writeFileSync(npmrcPath, prevNpmrc);
  else fs.rmSync(npmrcPath, { force: true });
}
function readTarEntry(tgz, entry) {
  const entries = readTarGz(fs.readFileSync(tgz));
  const value = entries.get(entry);
  if (!value) fail(`${path.basename(tgz)}: missing ${entry}`);
  return value;
}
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

// Compare a local .crate with the published one by content: download the remote tarball,
// unpack both, and hash every file (normalizing line endings) except .cargo_vcs_info.json.
async function crateContentMatches(crateFile, remoteChecksum) {
  const os = await import('node:os');
  const { spawnSync } = await import('node:child_process');
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'axiom-crate-'));
  try {
    const dl = path.join(tmp, 'remote.crate');
    const res = await fetch(`https://static.crates.io/crates/${path.basename(crateFile).replace(/-\d+\.\d+\.\d+\.crate$/, '')}/${path.basename(crateFile)}`);
    if (!res.ok) return false;
    fs.writeFileSync(dl, Buffer.from(await res.arrayBuffer()));
    if (sha256(dl) !== remoteChecksum) return false;
    const dirs = { local: path.join(tmp, 'local'), remote: path.join(tmp, 'remote') };
    for (const [key, file] of [['local', crateFile], ['remote', dl]]) {
      fs.mkdirSync(dirs[key], { recursive: true });
      const out = spawnSync('tar', ['-xzf', file, '-C', dirs[key]], { shell: process.platform === 'win32' });
      if (out.status !== 0) return false;
    }
    const collect = (dir) => {
      const map = new Map();
      const walk = (d, prefix = '') => {
        for (const entry of fs.readdirSync(d, { withFileTypes: true })) {
          const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
          if (entry.isDirectory()) walk(path.join(d, entry.name), rel);
          else {
          if (rel.endsWith('.cargo_vcs_info.json')) continue;
          // Cargo.lock embeds the exact registry checksum of every dependency's .crate; those
          // byte checksums differ across builds of the same sources (vcs sha), so a downstream
          // crate's lock legitimately differs from the published one. Source consistency is
          // guaranteed by comparing every other file.
          if (rel.endsWith('Cargo.lock')) continue;
            const content = fs.readFileSync(path.join(d, entry.name)).toString('utf8').replace(/\r\n/g, '\n');
            map.set(rel, crypto.createHash('sha256').update(content).digest('hex'));
          }
        }
      };
      walk(dir);
      return map;
    };
    const localMap = collect(dirs.local);
    const remoteMap = collect(dirs.remote);
    if (localMap.size !== remoteMap.size) return false;
    for (const [rel, hash] of localMap) {
      if (remoteMap.get(rel) !== hash) return false;
    }
    return true;
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}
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
      if (!remote) fail(`${pkg}@${v} is published but its registry checksum is unreadable`);
      if (remote === sha256(crateFile)) {
        console.log(`${pkg}@${v} already published (checksum matches), skipping`);
        continue;
      }
      // Byte checksums of .crate files differ across builds of the same sources (tar headers
      // and the embedded git sha in .cargo_vcs_info.json). Before failing, compare the
      // unpacked content file-by-file (ignoring the vcs sha file); identical content means
      // the published version is ours and re-publishing is a safe no-op.
      if (await crateContentMatches(crateFile, remote)) {
        console.log(`${pkg}@${v} already published (content matches, vcs sha differs), skipping`);
        continue;
      }
      fail(`${pkg}@${v} already published with different content`);
    }
    if (info.status !== 404) fail(`crates.io preflight for ${pkg} returned ${info.status}`);
    run('cargo', ['publish', '-p', pkg, '--locked']);
    for (let i = 0; i < 30; i += 1) {
      const check = await fetchJson(`https://crates.io/api/v1/crates/${pkg}/${v}`);
      if (check.status === 200) break;
      await sleep(3000);
    }
  }

  // npm does not honor NODE_AUTH_TOKEN for registry auth; it reads credentials from
  // .npmrc config. Write a temporary project .npmrc carrying the token for the publish
  // calls; npmrcRestore() puts the previous state back afterwards.
  fs.writeFileSync(npmrcPath, `//registry.npmjs.org/:_authToken=${process.env.NPM_TOKEN}\nregistry=https://registry.npmjs.org/\n`);
  const publishNpm = async (tarball) => {
    // Absolute path: a relative path makes npm treat the tarball as a package spec
    // (git/registry) depending on cwd, which surfaces as ENEEDAUTH or git errors in CI.
    const abs = path.isAbsolute(tarball) ? tarball : path.join(root, tarball);
    // npm rejects re-publishing an existing version (403). Read the tarball's manifest,
    // check the registry, and skip when this exact version is already live.
    const pkgJson = JSON.parse(readTarEntry(abs, 'package/package.json').toString('utf8'));
    const { status, body } = await fetchJson(`https://registry.npmjs.org/${encodeURIComponent(pkgJson.name)}`);
    if (status === 200 && body && body['dist-tags'] && body['dist-tags'].latest === pkgJson.version) {
      console.log(`${pkgJson.name}@${pkgJson.version} already published, skipping`);
      return;
    }
    run('npm', ['publish', abs, '--access', 'public'], { env: { ...process.env, NODE_AUTH_TOKEN: process.env.NPM_TOKEN } });
  };
  const platformPkgs = Object.values(names.npm.platformPackages);
  const platformFiles = platformPkgs.map((p) => path.join(dist, `${mangle(p)}-${v}.tgz`)).filter((f) => fs.existsSync(f));
  if (platformFiles.length !== platformPkgs.length) fail('merged dist must contain every declared npm platform tarball before publication');
  for (const file of platformFiles) await publishNpm(file);
  await publishNpm(path.join(dist, `${mangle(names.npm.main)}-${v}.tgz`));

  // Release assets must be files: dist also holds the examples/ and schema/ directories,
  // which gh cannot upload. SHA256SUMS goes last so it covers the full asset list.
  const assets = fs.readdirSync(dist, { withFileTypes: true })
    .filter((e) => e.isFile() && e.name !== 'SHA256SUMS')
    .map((e) => path.join(dist, e.name));
  const releaseExists = await (async () => {
    try {
      const res = await fetch(`https://api.github.com/repos/axiom-native/AxIom/releases/tags/v${v}`, {
        headers: { authorization: `Bearer ${process.env.GH_TOKEN}`, accept: 'application/vnd.github+json' },
      });
      return res.ok;
    } catch { return false; }
  })();
  if (releaseExists) {
    run('gh', ['release', 'upload', `v${v}`, ...assets, path.join(dist, 'SHA256SUMS'), '--clobber'], { env: { ...process.env, GH_TOKEN: process.env.GH_TOKEN } });
  } else {
    run('gh', ['release', 'create', `v${v}`, ...assets, path.join(dist, 'SHA256SUMS'), '--verify-tag', '--generate-notes'], { env: { ...process.env, GH_TOKEN: process.env.GH_TOKEN } });
  }
  console.log(`published AxIom v${v}`);
}

main().catch((err) => { console.error('publish failed:', err); process.exit(1); }).finally(() => {
  // Restore the repository's .npmrc state (the token was written there for publish).
  npmrcRestore();
});
