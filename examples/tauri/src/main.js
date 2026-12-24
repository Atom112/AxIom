import { invoke, Channel } from '@tauri-apps/api/core';

const statusEl = document.getElementById('status');
const logEl = document.getElementById('log');
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
function log(line) { logEl.textContent += `${line}\n`; }

let exitCalled = false;
async function finish(code, error) {
  if (exitCalled) return;
  exitCalled = true;
  if (error) console.error('tauri smoke error:', error);
  if (error) statusEl.textContent = `failed: ${error}`;
  try { await invoke('demo_exit', { code }); } catch (e) { console.error(e); }
}

async function runSmoke() {
  const rootId = await invoke('axiom_create', {
    config: {
      profile: {
        provider_id: 'script',
        model: 'fixture',
        tools: ['echo', 'rust_echo', 'slow', 'axiom_spawn_subagent'],
      },
    },
  });
  log(`root session ${rootId}`);
  const rootEvents = [];
  const childEvents = [];
  const childDeltas = [];
  let childId = null;
  let completedRoot = false;
  let completedChild = false;
  let frontendToolCalls = 0;
  let rustToolResult = null;
  let slowProgressSeen = false;
  let slowProgressBeforeCompleted = false;
  let slowCompleted = null;
  let slowCancelError = null;
  let verifying = false;
  let resolveSlowProgress = null;
  const slowProgressArrived = new Promise((resolve) => { resolveSlowProgress = resolve; });
  const subscribed = new Set();
  const channels = new Map();

  const completeFrontendTool = async (data) => {
    // Frontend tool: the backend forwards tool.invocation_requested, renderer fills it here.
    frontendToolCalls += 1;
    const text = data.arguments && typeof data.arguments.text === 'string' ? data.arguments.text : '';
    await invoke('axiom_complete_tool', {
      invocationId: data.invocation_id,
      output: { is_error: false, result: `${text}-front` },
    });
  };

  const subscribeSession = async (sessionId) => {
    if (subscribed.has(sessionId)) return;
    const channel = new Channel();
    channel.onmessage = (events) => {
      for (const event of events) handleEvent(sessionId, event).catch(finishFailure);
    };
    subscribed.add(sessionId);
    channels.set(sessionId, channel);
    try {
      // Install callback first, then subscribe (camelCase args; payload fields stay snake_case).
      await invoke('axiom_subscribe', { sessionId, afterSeq: 0, onEvent: channel });
    } catch (err) {
      subscribed.delete(sessionId);
      channels.delete(sessionId);
      throw err;
    }
  };

  const handleEvent = async (sessionId, event) => {
    if (event.type === 'tool.invocation_requested') {
      if (event.data.tool_name === 'echo') await completeFrontendTool(event.data);
      if (event.data.tool_name === 'slow') {
        const invocationId = event.data.invocation_id;
        // Report progress, wait until the tool.progress event is delivered, then cancel only this
        // invocation; the turn continues and the model sees the cancelled tool result.
        await invoke('axiom_tool_progress', { invocationId, delta: 'halfway' });
        await slowProgressArrived;
        await invoke('axiom_cancel_invocation', { sessionId: rootId, invocationId });
      }
    }
    if (event.type === 'tool.progress' && event.data.tool_call_id === 'call_slow') {
      if (event.data.delta === 'halfway') {
        slowProgressSeen = true;
        if (slowCompleted === null) slowProgressBeforeCompleted = true;
        resolveSlowProgress();
      }
    }
    if (event.type === 'tool.completed') {
      if (event.data.tool_call_id === 'call_rust') {
        rustToolResult = event.data.result;
      }
      if (event.data.tool_call_id === 'call_slow') {
        slowCompleted = event.data;
        if (event.data.is_error !== true || !event.data.error || event.data.error.code !== 'cancelled') {
          slowCancelError = event.data;
        }
      }
    }
    if (event.type === 'subagent.started' && event.data && event.data.child_session_id) {
      if (sessionId === rootId) childId = event.data.child_session_id;
      // Subscribe every child stream (including nested children) from its own starting seq 0.
      await subscribeSession(event.data.child_session_id);
    }
    if (sessionId === rootId) {
      rootEvents.push(event);
      if (event.session_id !== rootId) throw new Error('root channel received child session event');
      if (event.type === 'turn.completed') {
        completedRoot = true;
        const finalText = (event.data.final_message.content || []).map((p) => p.text || '').join('');
        if (finalText !== 'root-ok') throw new Error(`root final text ${finalText}`);
      }
      if (event.type === 'turn.failed' || event.type === 'turn.cancelled') throw new Error(`root terminal ${event.type}`);
    } else if (sessionId === childId) {
      childEvents.push(event);
      if (event.type === 'text.delta') childDeltas.push(event.data.delta);
      if (event.type === 'turn.completed') {
        completedChild = true;
        const finalText = (event.data.final_message.content || []).map((p) => p.text || '').join('');
        if (finalText !== 'child-ok') throw new Error(`child final text ${finalText}`);
      }
    }
    if (completedRoot && completedChild) {
      if (verifying) return;
      verifying = true;
      try {
        if (childId === null) throw new Error('child session never started');
        if (frontendToolCalls !== 2) throw new Error(`expected two frontend tool calls, got ${frontendToolCalls}`);
        if (rustToolResult !== 'rust-hi') throw new Error(`unexpected rust tool result ${rustToolResult}`);
        if (!childDeltas.includes('child-ok')) throw new Error('child stream was not delivered separately');
        if (rootEvents.some((ev) => ev.session_id !== rootId)) throw new Error('parent stream mirrored child events');
        if (!slowProgressSeen) throw new Error('slow tool.progress "halfway" was not observed');
        if (!slowProgressBeforeCompleted) throw new Error('tool.progress did not precede slow tool completion');
        if (!slowCompleted) throw new Error('slow tool.completed was not observed');
        if (slowCancelError) throw new Error(`slow tool completed without cancelled error: ${JSON.stringify(slowCancelError)}`);
        const messages = await invoke('axiom_export_messages', { sessionId: rootId });
        log(`root messages ${messages.length}`);

        // Restore round-trip: stop the root subscription, delete the idle session, restore the
        // same ID from exported history, verify listing/export, then re-subscribe with a fresh
        // channel and verify the exported history round-trips.
        await invoke('axiom_unsubscribe', { sessionId: rootId });
        subscribed.delete(rootId);
        channels.delete(rootId);
        await invoke('axiom_delete', { sessionId: rootId });
        const restoredId = await invoke('axiom_restore', {
          restoreJson: {
            session_id: rootId,
            profile: {
              provider_id: 'script',
              model: 'fixture',
              tools: ['echo', 'rust_echo', 'slow', 'axiom_spawn_subagent'],
            },
            messages,
          },
        });
        if (restoredId !== rootId) throw new Error(`restored session id ${restoredId} != ${rootId}`);
        const infos = await invoke('axiom_list_sessions');
        const restoredInfo = infos.find((info) => info.session_id === rootId);
        if (!restoredInfo) throw new Error('restored session missing from list_sessions');
        if (!restoredInfo.profile
          || restoredInfo.profile.provider_id !== 'script'
          || restoredInfo.profile.model !== 'fixture') {
          throw new Error(`unexpected restored profile ${JSON.stringify(restoredInfo.profile)}`);
        }
        await subscribeSession(rootId);
        const restoredMessages = await invoke('axiom_export_messages', { sessionId: rootId });
        if (JSON.stringify(restoredMessages) !== JSON.stringify(messages)) {
          throw new Error('restored messages differ from exported messages');
        }
        for (const sid of Array.from(subscribed)) {
          await invoke('axiom_unsubscribe', { sessionId: sid });
        }
        statusEl.textContent = 'smoke ok';
        await finish(0, null);
      } catch (err) {
        finishFailure(err);
      }
    }
  };

  function finishFailure(err) {
    finish(1, err && err.message ? err.message : String(err));
  }

  try {
    await subscribeSession(rootId);
    await invoke('axiom_submit', { sessionId: rootId, input: { text: 'smoke subagent' } });
  } catch (err) {
    finishFailure(err);
  }
}

async function boot() {
  const smoke = await invoke('demo_is_smoke');
  if (smoke) {
    const timeout = setTimeout(() => finish(1, 'smoke timed out'), 20000);
    try {
      await runSmoke();
      clearTimeout(timeout);
    } catch (err) {
      clearTimeout(timeout);
      await finish(1, err);
    }
  } else {
    statusEl.textContent = 'ready';
    const button = document.getElementById('run');
    button.disabled = false;
    button.onclick = () => runSmoke().catch((e) => finish(1, e));
  }
}
boot().catch((err) => console.error(err));
