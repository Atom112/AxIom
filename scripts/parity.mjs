// Cross-language parity: runs the same shared contract vectors through Rust, Node and C++.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { validateSchema } from './lib/schema-lite.mjs';
import { npmCommand } from './lib/npm.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const contractsDir = path.join(root, 'tests/contracts');
const outRoot = path.join(root, 'build/sdk/parity');
const languages = ['rust', 'node', 'cpp'];

function run(cmd, args, opts = {}) {
  // npm routes through the node binary + npm-cli.js: bare 'npm' is not
  // spawnable shell-less on GitHub Windows runners (npm is a .cmd shim,
  // EINVAL post CVE-2024-27980) and shell:true is DEP0190. See lib/npm.mjs.
  if (cmd === 'npm') {
    const { cmd: exe, args: prefix } = npmCommand();
    execFileSync(exe, [...prefix, ...args], { cwd: root, stdio: 'inherit', ...opts });
    return;
  }
  execFileSync(cmd, args, { cwd: root, stdio: 'inherit', ...opts });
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

function walkIds(value, sets) {
  if (Array.isArray(value)) {
    for (const item of value) walkIds(item, sets);
    return;
  }
  if (value && typeof value === 'object') {
    for (const [key, val] of Object.entries(value)) {
      if (typeof val === 'number') {
        if (key === 'session_id' || key === 'parent_session_id' || key === 'child_session_id') {
          sets.session.add(val);
        } else if (key === 'turn_id') sets.turn.add(val);
        else if (key === 'invocation_id') sets.invocation.add(val);
        else if (key === 'request_id') sets.request.add(val);
        else if (key === 'hook_id') sets.hook.add(val);
      }
      walkIds(val, sets);
    }
  }
}

function normalizeEvents(eventsByAlias) {
  const sets = { session: new Set(), turn: new Set(), invocation: new Set(), request: new Set(), hook: new Set() };
  walkIds(eventsByAlias, sets);
  const makeMap = (set) => {
    const values = Array.from(set).sort((a, b) => a - b);
    return new Map(values.map((v, i) => [v, i + 1]));
  };
  const maps = {
    session: makeMap(sets.session),
    turn: makeMap(sets.turn),
    invocation: makeMap(sets.invocation),
    request: makeMap(sets.request),
    hook: makeMap(sets.hook),
  };
  const normalize = (value) => {
    if (Array.isArray(value)) return value.map((item) => normalize(item));
    if (value && typeof value === 'object') {
      const out = {};
      for (const [k, val] of Object.entries(value)) {
        if (k === 'ts_ms') out[k] = 0;
        else if (val === null) out[k] = null;
        else if (typeof val === 'number') {
          if (k === 'session_id' || k === 'parent_session_id' || k === 'child_session_id') out[k] = maps.session.get(val) ?? val;
          else if (k === 'turn_id') out[k] = maps.turn.get(val) ?? val;
          else if (k === 'invocation_id') out[k] = maps.invocation.get(val) ?? val;
          else if (k === 'request_id') out[k] = maps.request.get(val) ?? val;
          else if (k === 'hook_id') out[k] = maps.hook.get(val) ?? val;
          else out[k] = val;
        } else out[k] = normalize(val);
      }
      return out;
    }
    return value;
  };
  const out = {};
  for (const [alias, events] of Object.entries(eventsByAlias)) out[alias] = normalize(events);
  return out;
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
  const schema = JSON.parse(fs.readFileSync(path.join(root, 'schema/events.v2.json'), 'utf8'));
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
      if (!result.events || !result.messages) {
        errors.push(`${name}/${language}: missing events or messages object`);
        continue;
      }
      // Validate raw events first, then normalize timestamps/dynamic IDs for comparison.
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
      const normalized = { events: normalizeEvents(result.events || {}), messages: result.messages };
      results.get(name)[language] = normalized;
      const dEvents = firstDiff(normalized.events, scenario.expected_events);
      if (dEvents) errors.push(`${name}/${language}: events differ from expected: ${dEvents}`);
      const dMessages = firstDiff(normalized.messages, scenario.expected_messages);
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

