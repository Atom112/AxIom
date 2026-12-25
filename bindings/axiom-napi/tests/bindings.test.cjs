'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { AgentRuntime } = require('../dist/index.js');
const { sleep, emitWithRetry } = require('./helpers.cjs');

test('package exports expose root and electron entry points', () => {
  const rootExport = require('@axiom-native/agent');
  assert.equal(typeof rootExport.AgentRuntime, 'function');
  const electronExport = require('@axiom-native/agent/electron');
  assert.equal(typeof electronExport.isMainProcess, 'function');
  assert.equal(typeof electronExport.createRendererApi, 'function');
});

const TERMINALS = new Set(['turn.completed', 'turn.failed', 'turn.cancelled']);

const echoSpec = {
  name: 'echo',
  description: 'Echo',
  parameters: {
    type: 'object',
    properties: { text: { type: 'string' } },
    required: ['text'],
    additionalProperties: false,
  },
};

test('bridge and manual host tool flow preserves events and history', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  await rt.registerHostTool(echoSpec);
  const session = await rt.createSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  assert.equal(session.id, 1);
  const events = [];
  let requests = 0;
  let completed = false;
  const turn = await session.submit({ text: '回显 AxIom' });
  assert.equal(turn, 1);
  for await (const event of session.events()) {
    events.push(event);
    if (event.type === 'provider.request') {
      requests += 1;
      const rid = event.data.request_id;
      if (requests === 1) {
        await emitWithRetry(rt, rid, { type: 'tool_call_delta', index: 0, id: 'call_1', name: 'echo', arguments_delta: '{"text":' });
        await emitWithRetry(rt, rid, { type: 'tool_call_delta', index: 0, arguments_delta: '"AxIom"}' });
        await emitWithRetry(rt, rid, { type: 'usage', usage: { input_tokens: 3, output_tokens: 2 } });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
        await assert.rejects(() => rt.providerComplete(rid), (e) => e.code === 'not_found');
      } else {
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'AxIom' });
        await emitWithRetry(rt, rid, { type: 'usage', usage: { input_tokens: 5, output_tokens: 1 } });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    } else if (event.type === 'tool.invocation_requested') {
      assert.equal(event.data.tool_call_id, 'call_1');
      assert.equal(event.data.tool_name, 'echo');
      assert.equal(event.data.arguments.text, 'AxIom');
      await rt.completeTool(event.data.invocation_id, { is_error: false, result: 'AxIom' });
      await assert.rejects(
        () => rt.completeTool(event.data.invocation_id, { is_error: false, result: 'late' }),
        (e) => e.code === 'not_found',
      );
    } else if (event.type === 'turn.completed') {
      completed = true;
      assert.equal(event.data.reason, 'complete');
      assert.equal(event.data.final_message.content[0].text, 'AxIom');
      assert.deepEqual(event.data.usage, { input_tokens: 8, output_tokens: 3 });
      break;
    }
  }
  assert.ok(completed);
  assert.equal(requests, 2);
  assert.deepEqual(
    events.map((e) => e.type),
    [
      'session.created', 'turn.started', 'iteration.started', 'provider.request',
      'message.completed', 'tool.invocation_requested', 'tool.completed', 'iteration.started',
      'provider.request', 'text.delta', 'message.completed', 'turn.completed',
    ],
  );
  const messages = await session.exportMessages();
  assert.deepEqual(messages.map((m) => m.role), ['user', 'assistant', 'tool', 'assistant']);
  assert.equal(messages[0].content[0].text, '回显 AxIom');
  assert.equal(messages[3].content[0].text, 'AxIom');
  assert.equal(messages[2].tool_call_id, 'call_1');
  await rt.shutdown();
});

test('restoreSession and listSessionInfos round-trip a session', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const profile = { provider_id: 'script', model: 'fixture', tools: [] };
  const session = await rt.createSession({ profile });
  assert.equal(session.id, 1);
  await session.submit({ text: 'remember me' });
  for await (const event of session.events()) {
    if (event.type === 'provider.request') {
      const rid = event.data.request_id;
      await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'saved' });
      await emitWithRetry(rt, rid, { type: 'usage', usage: { input_tokens: 2, output_tokens: 1 } });
      await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
      await rt.providerComplete(rid);
    } else if (event.type === 'turn.completed') {
      break;
    }
  }
  const exported = await session.exportMessages();
  assert.equal(exported.length, 2);
  await rt.shutdown();

  const rt2 = new AgentRuntime({});
  await rt2.registerProviderBridge({ id: 'script' });
  const restore = { session_id: session.id, profile, messages: exported };
  const restored = await rt2.restoreSession(restore);
  assert.equal(restored.id, session.id);
  assert.deepEqual(await restored.exportMessages(), exported);
  const infos = await rt2.listSessionInfos();
  assert.equal(infos.length, 1);
  assert.equal(infos[0].session_id, session.id);
  assert.equal(infos[0].profile.provider_id, 'script');
  assert.equal(infos[0].profile.model, 'fixture');
  assert.equal(infos[0].profile.system_prompt, '');
  assert.deepEqual(infos[0].profile.tools, []);
  await assert.rejects(
    () => rt2.restoreSession(restore),
    (e) => e.code === 'invalid_state',
  );
  await rt2.shutdown();
});

test('listSessionInfos omits a session deleted before the listing', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const profileA = { provider_id: 'script', model: 'model-a', tools: [] };
  const profileB = { provider_id: 'script', model: 'model-b', tools: [] };
  const keep = await rt.createSession({ profile: profileA });
  const drop = await rt.createSession({ profile: profileB });
  await rt.deleteSession(drop.id);
  const infos = await rt.listSessionInfos();
  assert.equal(infos.length, 1);
  assert.equal(infos[0].session_id, keep.id);
  assert.equal(infos[0].profile.model, 'model-a');
  await rt.shutdown();
});

test('registerTool dispatches async handlers once, converts results and failures', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const okSpec = { name: 'js_ok', description: 'ok', parameters: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } };
  const badSpec = { name: 'js_bad', description: 'bad', parameters: { type: 'object' } };
  const calls = { ok: 0, bad: 0 };
  const contexts = [];
  await rt.registerTool(okSpec, async (args, ctx) => {
    calls.ok += 1;
    contexts.push(ctx);
    await sleep(5);
    return args.text;
  });
  await rt.registerTool(badSpec, async () => {
    calls.bad += 1;
    throw new Error('secret stack detail should not leak');
  });
  const session = await rt.createSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['js_ok', 'js_bad'] },
  });
  await session.submit({ text: 'go' });
  const events = [];
  let requests = 0;
  const toolOutputs = [];
  for await (const event of session.events()) {
    events.push(event);
    if (event.type === 'provider.request') {
      requests += 1;
      const rid = event.data.request_id;
      if (requests === 1) {
        await emitWithRetry(rt, rid, { type: 'tool_call_delta', index: 0, id: 'call_ok', name: 'js_ok', arguments_delta: '{"text":"handled"}' });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else if (requests === 2) {
        await emitWithRetry(rt, rid, { type: 'tool_call_delta', index: 0, id: 'call_bad', name: 'js_bad', arguments_delta: '{}' });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else {
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'done' });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    } else if (event.type === 'tool.completed') {
      toolOutputs.push(event.data);
    } else if (event.type === 'turn.completed') {
      break;
    }
  }
  assert.equal(calls.ok, 1);
  assert.equal(calls.bad, 1);
  assert.equal(toolOutputs.length, 2);
  assert.equal(toolOutputs[0].is_error, false);
  assert.equal(toolOutputs[0].result, 'handled');
  assert.equal(toolOutputs[1].is_error, true);
  assert.equal(toolOutputs[1].error.code, 'internal');
  assert.ok(!toolOutputs[1].error.message.includes('secret'));
  assert.ok(contexts[0].session_id >= 1);
  assert.equal(contexts[0].turn_id, 1);
  assert.equal(contexts[0].tool_call_id, 'call_ok');
  assert.ok(contexts[0].invocation_id >= 1);
  const messages = await session.exportMessages();
  assert.equal(messages[messages.length - 1].content[0].text, 'done');
  await rt.shutdown();
});

test('slow consumer backpressure preserves all events; early return releases cursor', async () => {
  const rt = new AgentRuntime({ event_capacity: 4 });
  await rt.registerProviderBridge({ id: 'script' });
  const session = await rt.createSession({ profile: { provider_id: 'script', model: 'fixture', tools: [] } });
  // Early return releases the single consumer cursor.
  const firstIterator = session.events();
  const first = await firstIterator.next();
  assert.equal(first.done, false);
  assert.equal(first.value.type, 'session.created');
  await firstIterator.return();

  await session.submit({ text: 'slow' });
  const deltas = [];
  const seqs = [];
  const iterator = session.events();
  const pendingSecond = iterator.next();
  const concurrentSecond = iterator.next();
  await assert.rejects(() => concurrentSecond, (e) => e.code === 'invalid_state');
  let next = await pendingSecond;
  let requests = 0;
  let emitTask = null;
  let sawQueueFull = false;
  // Observed for diagnostics only: whether provider_queue_full fired depends
  // on machine timing (producer burst rate vs the 3 ms consumer sleep), so
  // it must not be asserted. The invariants below (order, completeness,
  // final message) hold either way — that is the backpressure contract.
  while (!next.done) {
    const event = next.value;
    if (typeof event.seq === 'number') seqs.push(event.seq);
    await sleep(3); // slow consumer
    if (event.type === 'text.delta') deltas.push(event.data.delta);
    if (event.type === 'provider.request') {
      requests += 1;
      const rid = event.data.request_id;
      emitTask = (async () => {
        // This test intentionally observes backpressure: the provider queue
        // (capacity 4) MAY fill while the consumer sleeps, so emit calls go
        // DIRECT (not through emitWithRetry) to surface queue-full errors.
        for (let i = 0; i < 12; i += 1) {
          const chunk = { type: 'text_delta', delta: `d${i}` };
          for (;;) {
            try {
              await rt.providerEmit(rid, chunk);
              break;
            } catch (err) {
              if (err && err.message === 'provider_queue_full') {
                sawQueueFull = true;
                await sleep(2);
                continue;
              }
              throw err;
            }
          }
        }
        for (;;) {
          try {
            await rt.providerEmit(rid, { type: 'finish', reason: 'stop' });
            break;
          } catch (err) {
            if (err && err.message === 'provider_queue_full') {
              sawQueueFull = true;
              await sleep(2);
              continue;
            }
            throw err;
          }
        }
        await rt.providerComplete(rid);
      })();
    }
    if (TERMINALS.has(event.type)) break;
    next = await iterator.next();
  }
  assert.equal(requests, 1);
  if (emitTask) await emitTask;
  assert.deepEqual(deltas, Array.from({ length: 12 }, (_, i) => `d${i}`));
  const firstSeq = seqs.length > 0 ? seqs[0] : 0;
  assert.deepEqual(seqs, Array.from({ length: seqs.length }, (_, i) => firstSeq + i));
  await iterator.return();
  const messages = await session.exportMessages();
  assert.equal(messages[messages.length - 1].content[0].text, Array.from({ length: 12 }, (_, i) => `d${i}`).join(''));
  await rt.shutdown();
});

test('cancel, late fill rejection, and shutdown wake an active iterator', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  await rt.registerHostTool(echoSpec);
  const session = await rt.createSession({ profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] } });
  const turn = await session.submit({ text: 'cancel me' });
  let invocation = null;
  let sawCancelledTool = false;
  let sawTurnCancelled = false;
  for await (const event of session.events()) {
    if (event.type === 'provider.request') {
      const rid = event.data.request_id;
      await emitWithRetry(rt, rid, { type: 'tool_call_delta', index: 0, id: 'call_1', name: 'echo', arguments_delta: '{"text":"x"}' });
      await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
      await rt.providerComplete(rid);
    } else if (event.type === 'tool.invocation_requested') {
      invocation = event.data.invocation_id;
      await session.cancel(turn);
    } else if (event.type === 'tool.completed') {
      assert.equal(event.data.is_error, true);
      assert.equal(event.data.error.code, 'cancelled');
      sawCancelledTool = true;
    } else if (event.type === 'turn.cancelled') {
      sawTurnCancelled = true;
      break;
    }
  }
  assert.ok(sawCancelledTool && sawTurnCancelled);
  assert.ok(invocation !== null);
  await assert.rejects(
    () => rt.completeTool(invocation, { is_error: false, result: 'late' }),
    (e) => e.code === 'not_found',
  );
  assert.deepEqual(await session.exportMessages(), []);

  // Shutdown wakes an in-flight next with invalid_state (fresh session, no replay backlog).
  const waitingSession = await rt.createSession({ profile: { provider_id: 'script', model: 'fixture', tools: [] } });
  await waitingSession.submit({ text: 'waiting' });
  const iterator = waitingSession.events();
  let event = await iterator.next();
  while (!event.done && event.value.type !== 'provider.request') {
    event = await iterator.next();
  }
  assert.equal(event.value.type, 'provider.request');
  await rt.shutdown();
  await assert.rejects(() => iterator.next(), (e) => e.code === 'invalid_state');
  await iterator.return();
  await rt.shutdown(); // idempotent
});

test('ID and entry validation errors carry stable codes', async () => {
  assert.throws(() => new AgentRuntime({ event_capacity: 0 }), (e) => e.code === 'invalid_argument');
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  await assert.rejects(() => rt.registerProviderBridge({ id: 'script' }), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.registerHostTool({ name: '', description: 'x', parameters: { type: 'object' } }), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.deleteSession(1.5), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.deleteSession(2 ** 53), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.deleteSession(0), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.completeTool(1, { is_error: false, result: 1 }), (e) => e.code === 'not_found');
  await assert.rejects(() => rt.providerEmit(0, { type: 'text_delta', delta: 'x' }), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.providerEmit(1, { type: 'bogus' }), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.providerComplete(1, { code: 'internal', message: 'x' }), (e) => e.code === 'invalid_argument');
  const session = await rt.createSession({ profile: { provider_id: 'script', model: 'fixture', tools: [] } });
  await assert.rejects(() => session.submit({ text: '   ' }), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => session.cancel(2 ** 53), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => session.cancel(99), (e) => e.code === 'not_found');
  const phantom = rt.session(999);
  await assert.rejects(() => phantom.submit({ text: 'x' }), (e) => e.code === 'not_found');
  assert.throws(() => new AgentRuntime({ providers: [{ id: 'a', kind: 'gemini', api_key: 'k' }] }));
  await rt.shutdown();
});

test('orphaned in-flight pull settles when the iterator is returned', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const session = await rt.createSession({ profile: { provider_id: 'script', model: 'fixture', tools: [] } });
  await session.submit({ text: 'orphan' });
  const iterator = session.events();
  // Drain replayed events up to the pending provider request; the next pull then
  // blocks natively until more events arrive (which never happens here).
  let event = await iterator.next();
  while (!event.done && event.value.type !== 'provider.request') {
    event = await iterator.next();
  }
  assert.equal(event.value.type, 'provider.request');
  const pending = iterator.next();
  await iterator.return();
  const timeout = sleep(2000).then(() => {
    throw new Error('orphaned pull did not settle within 2s');
  });
  const settled = await Promise.race([pending, timeout]);
  assert.deepEqual(settled, { done: true, value: undefined });
  await rt.shutdown();
});

test('tool progress and per-invocation cancel keep the turn running', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  await rt.registerHostTool(echoSpec);
  const session = await rt.createSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const events = [];
  let requests = 0;
  let invocation = null;
  let progressSeq = null;
  let completedSeq = null;
  let completed = false;
  await session.submit({ text: 'progress' });
  for await (const event of session.events()) {
    events.push(event);
    if (event.type === 'provider.request') {
      requests += 1;
      const rid = event.data.request_id;
      if (requests === 1) {
        await emitWithRetry(rt, rid, {
          type: 'tool_call_delta',
          index: 0,
          id: 'call_1',
          name: 'echo',
          arguments_delta: '{"text":"A"}',
        });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else {
        const toolMessage = event.data.request.messages.find((m) => m.role === 'tool');
        assert.ok(toolMessage);
        assert.match(toolMessage.content[0].text, /cancelled/);
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'done' });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    } else if (event.type === 'tool.invocation_requested') {
      invocation = event.data.invocation_id;
      await rt.toolProgress(invocation, 'step 1');
      await assert.rejects(
        () => rt.toolProgress(invocation, ''),
        (e) => e.code === 'invalid_argument',
      );
    } else if (event.type === 'tool.progress') {
      assert.equal(event.data.invocation_id, invocation);
      assert.equal(event.data.tool_call_id, 'call_1');
      assert.equal(event.data.delta, 'step 1');
      progressSeq = event.seq;
      await session.cancelInvocation(invocation);
      await assert.rejects(
        () => rt.completeTool(invocation, { is_error: false, result: 'late' }),
        (e) => e.code === 'not_found',
      );
    } else if (event.type === 'tool.completed') {
      assert.equal(event.data.invocation_id, invocation);
      assert.equal(event.data.is_error, true);
      assert.equal(event.data.error.code, 'cancelled');
      completedSeq = event.seq;
    } else if (event.type === 'turn.completed') {
      completed = true;
      assert.equal(event.data.reason, 'complete');
      assert.equal(event.data.final_message.content[0].text, 'done');
      break;
    }
  }
  assert.ok(completed);
  assert.equal(requests, 2);
  assert.ok(progressSeq < completedSeq);
  const messages = await session.exportMessages();
  assert.equal(messages[messages.length - 1].content[0].text, 'done');
  await rt.shutdown();
});

test('host hooks deliver hook.request and accept out-of-band responses', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  await rt.registerHostTool(echoSpec);
  const promptHook = await rt.registerHook({ kind: 'prompt_source' });
  const toolHook = await rt.registerHook({ kind: 'on_tool_call' });
  assert.ok(promptHook > 0 && toolHook > promptHook);
  await assert.rejects(
    () => rt.registerHook({ kind: 'before_iteration' }),
    (e) => e.code === 'invalid_argument',
  );
  await assert.rejects(
    () => rt.registerHook({ kind: 'on_tool_call', approval_policy: {}, extra: 1 }),
    (e) => e.code === 'invalid_argument',
  );
  const session = await rt.createSession({
    profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
  });
  const events = [];
  const hookKinds = [];
  let requests = 0;
  let invocationArgs = null;
  await session.submit({ text: 'go' });
  for await (const event of session.events()) {
    events.push(event);
    if (event.type === 'provider.request') {
      requests += 1;
      const rid = event.data.request_id;
      if (requests === 1) {
        const system = event.data.request.messages.find((m) => m.role === 'system');
        assert.equal(system.content[0].text, 'NODE-SYS');
        await emitWithRetry(rt, rid, {
          type: 'tool_call_delta',
          index: 0,
          id: 'call_1',
          name: 'echo',
          arguments_delta: JSON.stringify({ text: 'orig' }),
        });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'tool_calls' });
        await rt.providerComplete(rid);
      } else {
        await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'done' });
        await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
        await rt.providerComplete(rid);
      }
    } else if (event.type === 'hook.request') {
      hookKinds.push(event.data.kind);
      if (event.data.kind === 'prompt_source') {
        assert.equal(event.data.hook_id, promptHook);
        await assert.rejects(
          () => rt.hookRespond(event.data.request_id, { result: { arguments: {} } }),
          (e) => e.code === 'invalid_argument',
        );
        await rt.hookRespond(event.data.request_id, {
          result: {
            fragments: [
              {
                role: 'system',
                content: [{ type: 'text', text: 'NODE-SYS' }],
                tool_calls: [],
              },
            ],
          },
        });
        await assert.rejects(
          () => rt.hookRespond(event.data.request_id, { result: { fragments: [] } }),
          (e) => e.code === 'not_found',
        );
      } else if (event.data.kind === 'on_tool_call') {
        assert.equal(event.data.hook_id, toolHook);
        assert.equal(event.data.payload.call.arguments.text, 'orig');
        await rt.hookRespond(event.data.request_id, {
          result: { arguments: { text: 'rewritten' } },
        });
      }
    } else if (event.type === 'tool.invocation_requested') {
      invocationArgs = event.data.arguments;
      await rt.completeTool(event.data.invocation_id, { is_error: false, result: 'ran' });
    } else if (event.type === 'turn.completed') {
      break;
    }
  }
  assert.deepEqual(invocationArgs, { text: 'rewritten' });
  assert.deepEqual(hookKinds, ['prompt_source', 'on_tool_call']);
  const types = events.map((e) => e.type);
  const hookIndexes = types.map((t, i) => (t === 'hook.request' ? i : -1)).filter((i) => i >= 0);
  assert.ok(hookIndexes[0] > types.indexOf('turn.started'));
  assert.ok(hookIndexes[0] < types.indexOf('iteration.started'));
  assert.ok(hookIndexes[1] > types.indexOf('message.completed'));
  assert.ok(hookIndexes[1] < types.indexOf('tool.invocation_requested'));
  const history = JSON.stringify(await session.exportMessages());
  assert.ok(!history.includes('NODE-SYS'));
  await rt.unregisterHook(promptHook);
  await assert.rejects(() => rt.unregisterHook(promptHook), (e) => e.code === 'not_found');
  await assert.rejects(() => rt.hookRespond(0, { result: {} }), (e) => e.code === 'invalid_argument');
  await assert.rejects(() => rt.hookRespond(9999, { result: {} }), (e) => e.code === 'not_found');
  await rt.shutdown();
});

test('image input passes through bridge, exports verbatim and uses schema_version 2', async () => {
  const rt = new AgentRuntime({});
  await rt.registerProviderBridge({ id: 'script' });
  const sentinel = 'U0VOVElORUxfWFla';
  const initialImage = {
    type: 'image',
    source: { kind: 'base64', media_type: 'image/png', data: 'AAAA' },
  };
  const image = {
    type: 'image',
    source: { kind: 'base64', media_type: 'image/png', data: sentinel },
    detail: 'low',
  };
  const session = await rt.createSession({
    profile: { provider_id: 'script', model: 'fixture', tools: [] },
    initial_messages: [
      { role: 'user', content: [{ type: 'text', text: 'init' }, initialImage], tool_calls: [] },
      { role: 'assistant', content: [{ type: 'text', text: 'ready' }], tool_calls: [] },
    ],
  });
  assert.deepEqual(
    (await session.exportMessages())[0].content,
    [{ type: 'text', text: 'init' }, initialImage],
  );
  await assert.rejects(() => session.submit({ text: '   ' }), (e) => e.code === 'invalid_argument');
  await session.submit({ text: 'look', images: [image] });
  let sawRequest = false;
  let completed = false;
  for await (const event of session.events()) {
    assert.equal(event.schema_version, 2);
    if (event.type === 'provider.request') {
      sawRequest = true;
      const messages = event.data.request.messages;
      assert.deepEqual(messages[0].content, [{ type: 'text', text: 'init' }, initialImage]);
      assert.deepEqual(messages[2].content, [{ type: 'text', text: 'look' }, image]);
      const rid = event.data.request_id;
      await emitWithRetry(rt, rid, { type: 'text_delta', delta: 'done' });
      await emitWithRetry(rt, rid, { type: 'finish', reason: 'stop' });
      await rt.providerComplete(rid);
    } else {
      assert.ok(!JSON.stringify(event).includes(sentinel), `image leaked into ${event.type}`);
      if (event.type === 'turn.completed') {
        assert.deepEqual(event.data.final_message.content, [{ type: 'text', text: 'done' }]);
        completed = true;
        break;
      }
    }
  }
  assert.ok(sawRequest && completed);
  const exported = await session.exportMessages();
  assert.equal(exported.length, 4);
  assert.deepEqual(exported[0].content, [{ type: 'text', text: 'init' }, initialImage]);
  assert.deepEqual(exported[2].content, [{ type: 'text', text: 'look' }, image]);
  await rt.shutdown();
});
