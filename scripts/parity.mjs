// Cross-language parity: runs the same shared contract vectors through Rust, Node and C++.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { validateSchema } from './lib/schema-lite.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const contractsDir = path.join(root, 'tests/contracts');
const outRoot = path.join(root, 'build/sdk/parity');
const languages = ['rust', 'node', 'cpp'];

function run(cmd, args, opts = {}) {
  const needsShell = process.platform === 'win32' && cmd === 'npm';
  execFileSync(cmd, args, { cwd: root, stdio: 'inherit', shell: needsShell, ...opts });
}

function canonical(value) {
  if (Array.isArray(value)) return value.map(canonical);
  if (value && typeof value === 'object') {
    const out = {};
    for (const key of Object.keys(value).sort()) out[key] = canonical(value[key]);
    return out;
  }
  return value;
}

function firstDiff(a, b, at = '$') {
  if (JSON.stringify(canonical(a)) === JSON.stringify(canonical(b))) return null;
  if (typeof a !== typeof b || a === null || b === null) return `${at}: ${JSON.stringify(a)} != ${JSON.stringify(b)}`;
  if (Array.isArray(a) && Array.isArray(b)) {
    if (a.length !== b.length) return `${at}: length ${a.length} != ${b.length}`;
    for (let i = 0; i < a.length; i += 1) {
      const d = firstDiff(a[i], b[i], `${at}[${i}]`);
      if (d) return d;
    }
  } else if (typeof a === 'object') {
    const keys = new Set([...Object.keys(a), ...Object.keys(b)]);
    for (const k of keys) {
      if (!(k in a)) return `${at}.${k}: missing on left`;
      if (!(k in b)) return `${at}.${k}: missing on right`;
      const d = firstDiff(a[k], b[k], `${at}.${k}`);
      if (d) return d;
    }
  }
  return `${at}: ${JSON.stringify(a)} != ${JSON.stringify(b)}`;
}

function deepEqual(a, b) {
  return JSON.stringify(a) === JSON.stringify(b);
}

function checkStructure(language, scenario, result, errors) {
  const events = result.events || {};
  for (const [alias, list] of Object.entries(events)) {
    if (!Array.isArray(list)) {
      errors.push(`${scenario}/${language}/${alias}: events is not an array`);
      continue;
    }
    let expectedSeq = 1;
    let terminals = 0;
    for (const event of list) {
      if (event.seq !== expectedSeq) {
        errors.push(`${scenario}/${language}/${alias}: seq gap at event ${expectedSeq} (got ${event.seq}, type=${event.type})`);
        break;
      }
      expectedSeq += 1;
      if (['turn.completed', 'turn.failed', 'turn.cancelled'].includes(event.type)) terminals += 1;
    }
    if (terminals !== 1) errors.push(`${scenario}/${language}/${alias}: expected exactly one turn terminal, got ${terminals}`);
  }
}

function main() {
  const verifyOnly = process.argv.includes('--verify-only');
  const schema = JSON.parse(fs.readFileSync(path.join(root, 'schema/events.v1.json'), 'utf8'));
  const scenarios = fs.readdirSync(contractsDir).filter((f) => f.endsWith('.json')).sort();
  fs.mkdirSync(outRoot, { recursive: true });

  if (!verifyOnly) {
    console.log('parity: running Rust contract_runner...');
    run('cargo', ['run', '-q', '-p', 'axiom-agent-runtime', '--example', 'contract_runner', '--', 'tests/contracts', 'build/sdk/parity/rust']);
    console.log('parity: running Node parity...');
    run('npm', ['--prefix', 'bindings/axiom-napi', 'run', 'parity']);
    console.log('parity: running C++ parity via ctest...');
    if (!fs.existsSync(path.join(root, 'build/sdk/CMakeCache.txt'))) {
      console.error('parity: build/sdk is not configured; build the CMake SDK first (see README)');
      process.exit(1);
    }
    run('ctest', ['--test-dir', 'build/sdk', '-R', '^cpp_parity$', '--no-tests=error', '--output-on-failure']);
  }

  const errors = [];
  const results = new Map();
  for (const file of scenarios) {
    const name = file.replace(/\.json$/, '');
    const scenario = JSON.parse(fs.readFileSync(path.join(contractsDir, file), 'utf8'));
    results.set(name, {});
    for (const language of languages) {
      const filePath = path.join(outRoot, language, file);
      if (!fs.existsSync(filePath)) {
        errors.push(`${name}/${language}: missing parity output ${filePath}`);
        continue;
      }
      let result;
      try {
        result = JSON.parse(fs.readFileSync(filePath, 'utf8'));
      } catch (err) {
        errors.push(`${name}/${language}: invalid JSON output: ${err.message}`);
        continue;
      }
      results.get(name)[language] = result;
      if (!result.events || !result.messages) {
        errors.push(`${name}/${language}: missing events or messages object`);
        continue;
      }
      checkStructure(language, name, result, errors);
      for (const [alias, events] of Object.entries(result.events || {})) {
        if (!Array.isArray(events)) continue;
        for (const event of events) {
          const err = validateSchema(schema, event);
          if (err) {
            errors.push(`${name}/${language}/${alias}/seq=${event.seq ?? '?'}: schema validation failed: ${err}`);
            break;
          }
        }
      }
      const dEvents = firstDiff(result.events, scenario.expected_events);
      if (dEvents) errors.push(`${name}/${language}: events differ from expected: ${dEvents}`);
      const dMessages = firstDiff(result.messages, scenario.expected_messages);
      if (dMessages) errors.push(`${name}/${language}: messages differ from expected: ${dMessages}`);
    }
    const present = languages.filter((l) => results.get(name)[l]);
    for (let i = 0; i < present.length; i += 1) {
      for (let j = i + 1; j < present.length; j += 1) {
        const a = present[i], b = present[j];
        const d1 = firstDiff(results.get(name)[a].events, results.get(name)[b].events);
        if (d1) errors.push(`${name}: ${a} vs ${b} events differ: ${d1}`);
        const d2 = firstDiff(results.get(name)[a].messages, results.get(name)[b].messages);
        if (d2) errors.push(`${name}: ${a} vs ${b} messages differ: ${d2}`);
      }
    }
    console.log(`parity: ${name}: ${present.length}/${languages.length} languages checked`);
  }

  if (errors.length > 0) {
    for (const e of errors) console.error(`parity FAIL: ${e}`);
    process.exit(1);
  }
  console.log(`parity ok: ${scenarios.length} scenarios matched across ${languages.join(', ')}`);
}

main();

