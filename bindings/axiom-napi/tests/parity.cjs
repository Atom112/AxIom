'use strict';
const fs = require('node:fs');
const path = require('node:path');
const { AgentRuntime } = require('../dist/index.js');

const TERMINALS = new Set(['turn.completed', 'turn.failed', 'turn.cancelled']);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function withTimeout(promise, ms, message) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(message)), ms);
    promise.then((value) => { clearTimeout(timer); resolve(value); }, (err) => { clearTimeout(timer); reject(err); });
  });
}

async function emitWithRetry(runtime, requestId, chunk) {
  for (;;) {
    try {
      await runtime.providerEmit(requestId, chunk);
      return;
    } catch (err) {
      if (err && err.message === 'provider_queue_full') {
        await sleep(1);
        continue;
      }
      throw err;
    }
  }
}

async function runScenario(name, scenario) {
  const runtime = new AgentRuntime(scenario.runtime ?? {});
  await runtime.registerProviderBridge({ id: 'script' });
  for (const hook of scenario.hooks ?? []) await runtime.registerHook(hook);
  for (const action of scenario.actions ?? []) {
    const tool = action.tool;
    await runtime.registerAction({
      name: tool.name,
      description: tool.description,
      parameters: tool.parameters,
      title: action.title,
      risk: action.risk,
      execute: async () => null,
    });
  }
  for (const tool of scenario.tools ?? []) await runtime.registerHostTool(tool);
  const root = await runtime.createSession(scenario.session);
  const aliases = { root: { session: root, events: [] } };
  const aliasOrder = ['root'];
  const terminal = new Set();
  const occurrences = new Map();
  const queue = [];
  const waiters = [];
  const push = (item) => {
    if (waiters.length > 0) waiters.shift()(item);
    else queue.push(item);
  };
  const nextItem = () => {
    if (queue.length > 0) return Promise.resolve(queue.shift());
    return new Promise((resolve) => waiters.push(resolve));
  };
  const startStream = (alias, session, afterSeq) => {
    const iterator = session.events(afterSeq);
    (async () => {
      try {
        for await (const event of iterator) {
          push({ alias, event });
          if (TERMINALS.has(event.type)) break;
        }
      } catch (error) {
        push({ alias, error });
      }
    })();
  };

  const executeAction = async (action, alias, event) => {
    const op = action.op;
    const value = action.value;
    const data = event.data ?? {};
    if (op === 'emit') {
      await emitWithRetry(runtime, data.request_id, value);
    } else if (op === 'complete') {
      if (value === null || value === undefined) await runtime.providerComplete(data.request_id);
      else await runtime.providerComplete(data.request_id, value);
    } else if (op === 'resolve') {
      await runtime.completeTool(data.invocation_id, value);
    } else if (op === 'hook_respond') {
      await runtime.hookRespond(data.request_id, value);
    } else if (op === 'cancel') {
      const session = aliases[alias].session;
      const turnId = event.turn_id ?? data.turn_id;
      await session.cancel(turnId);
    } else if (op === 'subscribe') {
      const childAlias = String(value);
      const childSession = runtime.session(data.child_session_id);
      aliases[childAlias] = { session: childSession, events: [] };
      if (!aliasOrder.includes(childAlias)) aliasOrder.push(childAlias);
      startStream(childAlias, childSession, 0);
    } else {
      throw new Error(`unknown action ${op}`);
    }
  };

  try {
    startStream('root', root, 0);
    await root.submit(scenario.input);
    const deadline = Date.now() + 20000;
    while (!aliasOrder.every((alias) => terminal.has(alias))) {
      if (Date.now() > deadline) throw new Error(`scenario ${name}: timed out`);
      const item = await withTimeout(nextItem(), 5000, `scenario ${name}: event timeout`);
      if (item.error) throw item.error;
      const { alias, event } = item;
      aliases[alias].events.push(event);
      const key = `${alias}\u0000${event.type}`;
      const occurrence = (occurrences.get(key) ?? 0) + 1;
      occurrences.set(key, occurrence);
      for (const step of scenario.steps ?? []) {
        const on = step.on ?? {};
        if (on.session === alias && on.type === event.type && (on.occurrence ?? 1) === occurrence) {
          for (const action of step.actions ?? []) await executeAction(action, alias, event);
        }
      }
      if (TERMINALS.has(event.type)) terminal.add(alias);
    }
    const events = {};
    for (const alias of aliasOrder) events[alias] = aliases[alias].events;
    const messages = {};
    for (const alias of aliasOrder) messages[alias] = await aliases[alias].session.exportMessages();
    return { events, messages };
  } finally {
    await runtime.shutdown();
  }
}

async function main() {
  const contractsDir = path.resolve(process.argv[2] || '../../../tests/contracts');
  const outDir = path.resolve(process.argv[3] || '../../../build/sdk/parity/node');
  fs.mkdirSync(outDir, { recursive: true });
  const names = fs.readdirSync(contractsDir).filter((f) => f.endsWith('.json')).sort();
  for (const file of names) {
    const name = file.replace(/\.json$/, '');
    const scenario = JSON.parse(fs.readFileSync(path.join(contractsDir, file), 'utf8'));
    const result = await runScenario(name, scenario);
    fs.writeFileSync(path.join(outDir, file), JSON.stringify(result, null, 2) + '\n');
    console.log(`${name}: ok`);
  }
}

main().catch((err) => {
  console.error('node parity failed:', err);
  process.exit(1);
});
