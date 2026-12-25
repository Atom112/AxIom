'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { AgentRuntime } = require('../dist/index.js');
const { sleep, emitWithRetry } = require('./helpers.cjs');

const echoSchema = {
  name: 'echo',
  description: 'Echo the provided text',
  parameters: {
    type: 'object',
    properties: { text: { type: 'string' } },
    required: ['text'],
    additionalProperties: false,
  },
};

function driveScript(rt, responseText) {
  let requests = 0;
  const handle = (event) => {
    if (event.type !== 'provider.request') return;
    requests += 1;
    const rid = event.data.request_id;
    void (async () => {
      if (requests === 1) {
        await emitWithRetry(rt, rid, {
          type: 'tool_call_delta',
          index: 0,
          id: 'call_1',
          name: 'echo',
          arguments_delta: JSON.stringify({ text: 'hi' }),
        });
        await emitWithRetry(rt, rid, {
          type: 'usage',
          usage: { input_tokens: 1, output_tokens: 1 },
        });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else {
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: responseText });
        await emitWithRetry(rt, rid, {
          type: 'usage',
          usage: { input_tokens: 1, output_tokens: 1 },
        });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    })();
  };
  return { handle, getRequests: () => requests };
}

test('read action runs without approval', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let calls = 0;
  await rt.registerAction({
    name: 'echo',
    risk: 'read',
    description: 'Echo',
    parameters: echoSchema.parameters,
    execute: async (args) => {
      calls += 1;
      return args.text;
    },
  });
  const session = await rt.createControlledSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const events = [];
  const driver = driveScript(rt, 'done');
  session.onEvent((event) => {
    events.push(event);
    driver.handle(event);
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  assert.equal(outcome.final_message.content[0].text, 'done');
  assert.equal(calls, 1);
  assert.equal(driver.getRequests(), 2);
  const types = events.map((e) => e.type);
  assert.equal(types[types.length - 1], 'turn.completed');
  const completed = events.find((e) => e.type === 'tool.completed');
  assert.ok(completed);
  assert.equal(completed.data.is_error, false);
  assert.equal(completed.data.result, 'hi');
  await session.close();
  await rt.shutdown();
});

test('write action denied by approval', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let calls = 0;
  let approvals = 0;
  await rt.registerAction({
    name: 'echo',
    title: 'Echo file',
    risk: 'write',
    description: 'Echo',
    parameters: echoSchema.parameters,
    execute: async () => {
      calls += 1;
      return 'should-not-run';
    },
  });
  const session = await rt.createControlledSession(
    { profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] } },
    {
      approval: async (request) => {
        approvals += 1;
        assert.equal(request.tool_name, 'echo');
        assert.equal(request.title, 'Echo file');
        assert.equal(request.risk, 'write');
        assert.deepEqual(request.arguments, { text: 'hi' });
        return false;
      },
    },
  );
  const events = [];
  const driver = driveScript(rt, 'recovered');
  session.onEvent((event) => {
    events.push(event);
    driver.handle(event);
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  assert.equal(outcome.final_message.content[0].text, 'recovered');
  assert.equal(calls, 0);
  assert.equal(approvals, 1);
  const completed = events.find((e) => e.type === 'tool.completed');
  assert.ok(completed);
  assert.equal(completed.data.is_error, true);
  assert.equal(completed.data.error.code, 'permission_denied');
  const requests = events.filter((e) => e.type === 'provider.request');
  assert.equal(requests.length, 2);
  const toolMessage = requests[1].data.request.messages.find((m) => m.role === 'tool');
  assert.ok(toolMessage);
  assert.ok(toolMessage.content[0].text.includes('permission_denied'));
  await session.close();
  await rt.shutdown();
});

test('write action allowed by approval', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let calls = 0;
  let approvals = 0;
  await rt.registerAction({
    name: 'echo',
    risk: 'write',
    description: 'Echo',
    parameters: echoSchema.parameters,
    execute: async (args) => {
      calls += 1;
      return args.text;
    },
  });
  const session = await rt.createControlledSession(
    { profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] } },
    {
      approval: async () => {
        approvals += 1;
        return true;
      },
    },
  );
  const events = [];
  const driver = driveScript(rt, 'done');
  session.onEvent((event) => {
    events.push(event);
    driver.handle(event);
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  assert.equal(calls, 1);
  assert.equal(approvals, 1);
  const completed = events.find((e) => e.type === 'tool.completed');
  assert.ok(completed);
  assert.equal(completed.data.is_error, false);
  assert.equal(completed.data.result, 'hi');
  await session.close();
  await rt.shutdown();
});

test('write action without approval handler is denied', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let calls = 0;
  await rt.registerAction({
    name: 'echo',
    risk: 'write',
    description: 'Echo',
    parameters: echoSchema.parameters,
    execute: async () => {
      calls += 1;
      return 'nope';
    },
  });
  const session = await rt.createControlledSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const events = [];
  const driver = driveScript(rt, 'recovered');
  session.onEvent((event) => {
    events.push(event);
    driver.handle(event);
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  assert.equal(calls, 0);
  const completed = events.find((e) => e.type === 'tool.completed');
  assert.ok(completed);
  assert.equal(completed.data.is_error, true);
  assert.equal(completed.data.error.code, 'permission_denied');
  assert.equal(completed.data.error.message, 'approval required');
  await session.close();
  await rt.shutdown();
});

test('setContext injects system context but export excludes it', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const session = await rt.createControlledSession({
    profile: { provider_id: 'script', model: 'fixture', tools: [] },
  });
  await session.setContext('APP-STATE');
  let requests = 0;
  const seen = [];
  session.onEvent((event) => {
    seen.push(event);
    if (event.type !== 'provider.request') return;
    requests += 1;
    const rid = event.data.request_id;
    void (async () => {
      await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'ok' });
      await emitWithRetry(rt, rid, {
        type: 'usage',
        usage: { input_tokens: 1, output_tokens: 1 },
      });
      await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
      await rt.providerComplete(rid);
    })();
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  assert.equal(requests, 1);
  const request = seen.find((e) => e.type === 'provider.request');
  const system = request.data.request.messages.find((m) => m.role === 'system');
  assert.ok(system);
  assert.equal(system.content[0].text, 'APP-STATE');
  const exported = JSON.stringify(await session.exportMessages());
  assert.ok(!exported.includes('APP-STATE'));
  await session.close();
  await rt.shutdown();
});

test('run resolves for the matching turn id', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const session = await rt.createControlledSession({
    profile: { provider_id: 'script', model: 'fixture', tools: [] },
  });
  const events = [];
  let requests = 0;
  session.onEvent((event) => {
    events.push(event);
    if (event.type !== 'provider.request') return;
    requests += 1;
    const rid = event.data.request_id;
    void (async () => {
      await emitWithRetry(rt, rid, { type: 'text_delta', delta: `reply-${requests}` });
      await emitWithRetry(rt, rid, {
        type: 'usage',
        usage: { input_tokens: 1, output_tokens: 1 },
      });
      await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
      await rt.providerComplete(rid);
    })();
  });
  const outcome = await session.run({ text: 'first' });
  assert.equal(outcome.status, 'completed');
  const firstCompleted = events.find((e) => e.type === 'turn.completed');
  assert.ok(firstCompleted);
  assert.ok(firstCompleted.turn_id !== null);
  assert.equal(firstCompleted.data.final_message.content[0].text, 'reply-1');
  const started = events.filter((e) => e.type === 'turn.started');
  assert.equal(started[0].data.turn_id, firstCompleted.turn_id);

  const nextCompleted = new Promise((resolve) => {
    const off = session.onEvent((event) => {
      if (event.type === 'turn.completed') {
        off();
        resolve(event);
      }
    });
  });
  const turnId = await session.submit({ text: 'second' });
  assert.ok(Number.isInteger(turnId) && turnId > 0);
  const second = await nextCompleted;
  assert.equal(second.turn_id, turnId);
  assert.equal(second.data.final_message.content[0].text, 'reply-2');
  await session.close();
  await rt.shutdown();
});

test('controlled session pumps subagent child host actions', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let childCalls = 0;
  const childArgs = [];
  await rt.registerAction({
    name: 'echo-child',
    risk: 'read',
    description: 'Echo from the child',
    parameters: {
      type: 'object',
      properties: { text: { type: 'string' } },
      required: ['text'],
      additionalProperties: false,
    },
    execute: async (args) => {
      childCalls += 1;
      childArgs.push(args);
      return args.text;
    },
  });
  const session = await rt.createControlledSession(
    {
      profile: {
        provider_id: 'script',
        model: 'fixture',
        tools: ['axiom_spawn_subagent', 'echo-child'],
      },
    },
    { autoAllow: ['read'] },
  );
  const events = [];
  const seenChildSessions = new Set();
  const toolDoneForSession = new Map();
  const deferredFor = (sessionId) => {
    let resolve;
    const promise = new Promise((r) => { resolve = r; });
    return { promise, resolve };
  };
  let childRequests = 0;
  const emitText = async (rid, text) => {
    await emitWithRetry(rt, rid, { type: 'text_delta', delta: text });
    await emitWithRetry(rt, rid, { type: 'usage', usage: { input_tokens: 1, output_tokens: 1 } });
    await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
    await rt.providerComplete(rid);
  };
  const handleChild = async (rid, sessionId) => {
    childRequests += 1;
    if (childRequests === 1) {
      const done = deferredFor(sessionId);
      toolDoneForSession.set(sessionId, done);
      await emitWithRetry(rt, rid, {
        type: 'tool_call_delta',
        index: 0,
        id: 'call_child_echo',
        name: 'echo-child',
        arguments_delta: JSON.stringify({ text: 'from-child' }),
      });
      await emitWithRetry(rt, rid, { type: 'usage', usage: { input_tokens: 1, output_tokens: 1 } });
      await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
      await rt.providerComplete(rid);
      // Complete the child only after the host action answered.
      await done.promise;
    } else {
      await emitText(rid, 'child-answer');
    }
  };
  const drive = (event) => {
    if (event.type === 'provider.request') {
      const rid = event.data.request_id;
      if (event.session_id === session.id) {
        void (async () => {
          const request = event.data.request || {};
          const hasToolResult = (request.messages || []).some((m) => m.role === 'tool');
          if (!hasToolResult) {
            await emitWithRetry(rt, rid, {
              type: 'tool_call_delta',
              index: 0,
              id: 'call_spawn',
              name: 'axiom_spawn_subagent',
              arguments_delta: JSON.stringify({ task: 'do the child job' }),
            });
            await emitWithRetry(rt, rid, {
              type: 'usage',
              usage: { input_tokens: 2, output_tokens: 1 },
            });
            await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
            await rt.providerComplete(rid);
          } else {
            await emitText(rid, 'root-done');
          }
        })();
      } else {
        seenChildSessions.add(event.session_id);
        void handleChild(rid, event.session_id);
      }
    } else if (
      event.type === 'tool.completed'
      && event.data.tool_call_id === 'call_child_echo'
      && event.data.is_error === false
    ) {
      const done = toolDoneForSession.get(event.session_id);
      if (done) done.resolve();
    }
  };
  session.onEvent((event) => {
    events.push(event);
    drive(event);
  });
  let rejectRun;
  const timeout = setTimeout(() => {
    rejectRun(new Error('controlled subagent run timed out'));
  }, 10000);
  const runWithTimeout = Promise.race([
    session.run({ text: 'go' }),
    new Promise((_, reject) => {
      rejectRun = reject;
    }),
  ]);
  try {
    const outcome = await runWithTimeout;
    clearTimeout(timeout);
    assert.equal(outcome.status, 'completed');
    assert.equal(outcome.final_message.content[0].text, 'root-done');
    assert.equal(childCalls, 1);
    assert.deepEqual(childArgs, [{ text: 'from-child' }]);
    assert.ok(seenChildSessions.size >= 1);
    const types = events.map((e) => e.type);
    assert.ok(types.includes('subagent.started'));
    assert.ok(types.includes('subagent.finished'));
    assert.ok(types[types.length - 1] === 'turn.completed');
    const childEcho = events.find(
      (e) => e.type === 'tool.completed' && e.data.tool_call_id === 'call_child_echo',
    );
    assert.ok(childEcho);
    assert.equal(childEcho.data.is_error, false);
    assert.equal(childEcho.data.result, 'from-child');
  } finally {
    await session.close();
    await rt.shutdown();
  }
});

test('thrown approval handler answers deny rather than failing the turn', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let calls = 0;
  let approvals = 0;
  await rt.registerAction({
    name: 'echo',
    title: 'Echo file',
    risk: 'write',
    description: 'Echo',
    parameters: echoSchema.parameters,
    execute: async () => {
      calls += 1;
      return 'should-not-run';
    },
  });
  const session = await rt.createControlledSession(
    { profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] } },
    {
      approval: async () => {
        approvals += 1;
        throw new Error('approval handler exploded');
      },
    },
  );
  const events = [];
  const driver = driveScript(rt, 'recovered');
  session.onEvent((event) => {
    events.push(event);
    driver.handle(event);
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  assert.equal(outcome.final_message.content[0].text, 'recovered');
  assert.equal(calls, 0);
  assert.equal(approvals, 1);
  const completed = events.find((e) => e.type === 'tool.completed');
  assert.ok(completed);
  assert.equal(completed.data.is_error, true);
  assert.equal(completed.data.error.code, 'permission_denied');
  assert.equal(completed.data.error.message, 'denied by user');
  const requests = events.filter((e) => e.type === 'provider.request');
  assert.equal(requests.length, 2);
  const toolMessage = requests[1].data.request.messages.find((m) => m.role === 'tool');
  assert.ok(toolMessage);
  assert.ok(toolMessage.content[0].text.includes('denied by user'));
  await session.close();
  await rt.shutdown();
});

test('shared approval hook across multiple controlled sessions prompts once', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let calls = 0;
  await rt.registerAction({
    name: 'echo',
    title: 'Echo file',
    risk: 'write',
    description: 'Echo',
    parameters: echoSchema.parameters,
    execute: async (args) => {
      calls += 1;
      return `done-${calls}-${args.text}`;
    },
  });
  const driveToolTurn = (responseText) => (event) => {
    if (event.type !== 'provider.request') return;
    const rid = event.data.request_id;
    const messages = event.data.request.messages || [];
    const lastRole = messages.length > 0 ? messages[messages.length - 1].role : '';
    void (async () => {
      if (lastRole === 'user') {
        await emitWithRetry(rt, rid, {
          type: 'tool_call_delta',
          index: 0,
          id: `call_${rid}`,
          name: 'echo',
          arguments_delta: JSON.stringify({ text: 'hi' }),
        });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else {
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: responseText });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    })();
  };
  let approvalsA = 0;
  let approvalsB = 0;
  const eventsA = [];
  const eventsB = [];
  const sessionA = await rt.createControlledSession(
    { profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] } },
    {
      approval: async () => {
        approvalsA += 1;
        return false;
      },
    },
  );
  sessionA.onEvent((event) => eventsA.push(event));
  const sessionB = await rt.createControlledSession(
    { profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] } },
    {
      approval: async (request) => {
        approvalsB += 1;
        assert.equal(request.tool_name, 'echo');
        return true;
      },
    },
  );
  const driverB = driveToolTurn('done');
  sessionB.onEvent((event) => {
    eventsB.push(event);
    driverB(event);
  });

  const first = await sessionB.run({ text: 'go' });
  assert.equal(first.status, 'completed');
  assert.equal(approvalsB, 1);
  assert.equal(approvalsA, 0);
  assert.equal(calls, 1);
  assert.equal(eventsB.filter((e) => e.type === 'hook.request').length, 1);
  assert.equal(eventsA.filter((e) => e.type === 'hook.request').length, 0);
  const completedB = eventsB.find((e) => e.type === 'tool.completed');
  assert.ok(completedB);
  assert.equal(completedB.data.is_error, false);
  assert.equal(completedB.data.result, 'done-1-hi');

  // Closing one controlled session keeps the shared hook for the remaining one.
  await sessionA.close();
  const second = await sessionB.run({ text: 'again' });
  assert.equal(second.status, 'completed');
  assert.equal(approvalsB, 2);
  assert.equal(calls, 2);
  assert.equal(eventsB.filter((e) => e.type === 'hook.request').length, 2);

  // Closing the last controlled session unregisters the shared hook: an action on a
  // plain (non-controlled) session is no longer gated and emits no hook.request.
  await sessionB.close();
  const plain = await rt.createSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const plainEvents = [];
  let toolInvoked = false;
  await plain.submit({ text: 'go' });
  for await (const event of plain.events()) {
    plainEvents.push(event);
    if (event.type === 'provider.request') {
      const rid = event.data.request_id;
      const messages = event.data.request.messages || [];
      const lastRole = messages.length > 0 ? messages[messages.length - 1].role : '';
      if (lastRole === 'user') {
        await emitWithRetry(rt, rid, {
          type: 'tool_call_delta',
          index: 0,
          id: 'call_plain',
          name: 'echo',
          arguments_delta: JSON.stringify({ text: 'raw' }),
        });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else {
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'plain-done' });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    } else if (event.type === 'tool.invocation_requested') {
      toolInvoked = true;
      await rt.completeTool(event.data.invocation_id, { is_error: false, result: 'raw-ok' });
    } else if (event.type === 'turn.completed') {
      break;
    } else if (event.type === 'turn.failed') {
      throw new Error(`plain turn failed: ${JSON.stringify(event.data.error)}`);
    }
  }
  assert.equal(toolInvoked, true);
  assert.equal(plainEvents.filter((e) => e.type === 'hook.request').length, 0);
  assert.equal(calls, 2);
  await rt.shutdown();
});

test('action progress reaches tool.progress before tool.completed', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  await rt.registerAction({
    name: 'echo',
    risk: 'read',
    description: 'Echo with progress',
    parameters: echoSchema.parameters,
    execute: async (args, ctx) => {
      await ctx.progress('halfway');
      return args.text;
    },
  });
  const session = await rt.createControlledSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const events = [];
  const driver = driveScript(rt, 'done');
  session.onEvent((event) => {
    events.push(event);
    driver.handle(event);
  });
  const outcome = await session.run({ text: 'go' });
  assert.equal(outcome.status, 'completed');
  const completed = events.find((e) => e.type === 'tool.completed');
  assert.ok(completed);
  assert.equal(completed.data.is_error, false);
  assert.equal(completed.data.result, 'hi');
  const progress = events.filter(
    (e) => e.type === 'tool.progress' && e.data.invocation_id === completed.data.invocation_id,
  );
  assert.equal(progress.length, 1);
  assert.equal(progress[0].data.delta, 'halfway');
  assert.equal(progress[0].data.tool_call_id, completed.data.tool_call_id);
  assert.ok(progress[0].seq < completed.seq);
  await session.close();
  await rt.shutdown();
});

test('cancelInvocation aborts handler signal and continues the turn', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let signal;
  let resolveHandler;
  await rt.registerAction({
    name: 'echo',
    risk: 'read',
    description: 'Echo pending',
    parameters: echoSchema.parameters,
    execute: async (args, ctx) => {
      signal = ctx.signal;
      return await new Promise((resolve) => {
        resolveHandler = resolve;
      });
    },
  });
  const session = await rt.createControlledSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const events = [];
  const driver = driveScript(rt, 'recovered');
  let resolveInvoked;
  const invoked = new Promise((resolve) => {
    resolveInvoked = resolve;
  });
  session.onEvent((event) => {
    events.push(event);
    if (event.type === 'tool.invocation_requested') resolveInvoked(event);
    driver.handle(event);
  });
  const runPromise = session.run({ text: 'go' });
  const requested = await invoked;
  const invocationId = requested.data.invocation_id;
  await session.cancelInvocation(invocationId);
  assert.equal(signal.aborted, true);
  resolveHandler('late');
  const outcome = await runPromise;
  assert.equal(outcome.status, 'completed');
  assert.equal(outcome.final_message.content[0].text, 'recovered');
  const completed = events.filter(
    (e) => e.type === 'tool.completed' && e.data.invocation_id === invocationId,
  );
  assert.equal(completed.length, 1);
  assert.equal(completed[0].data.is_error, true);
  assert.equal(completed[0].data.error.code, 'cancelled');
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(
    events.filter((e) => e.type === 'tool.completed' && e.data.invocation_id === invocationId).length,
    1,
  );
  await session.close();
  await rt.shutdown();
});

test('close aborts running actions', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  let signal;
  const unhandled = [];
  const onUnhandled = (reason) => {
    unhandled.push(reason);
  };
  process.on('unhandledRejection', onUnhandled);
  try {
    await rt.registerAction({
      name: 'echo',
      risk: 'read',
      description: 'Echo until abort',
      parameters: echoSchema.parameters,
      execute: async (args, ctx) => {
        signal = ctx.signal;
        await new Promise((_, reject) => {
          ctx.signal.addEventListener('abort', () => reject(new Error('action aborted')));
        });
      },
    });
    const session = await rt.createControlledSession({
      profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
    });
    const driver = driveScript(rt, 'never');
    let resolveInvoked;
    const invoked = new Promise((resolve) => {
      resolveInvoked = resolve;
    });
    session.onEvent((event) => {
      if (event.type === 'tool.invocation_requested') resolveInvoked(event);
      driver.handle(event);
    });
    const runPromise = session.run({ text: 'go' });
    await invoked;
    await session.close();
    assert.equal(signal.aborted, true);
    const outcome = await runPromise;
    assert.equal(outcome.status, 'cancelled');
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(unhandled, []);
  } finally {
    process.off('unhandledRejection', onUnhandled);
    await rt.shutdown();
  }
});
