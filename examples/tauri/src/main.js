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
        tools: ['echo', 'rust_echo', 'axiom_spawn_subagent'],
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
    }
    if (event.type === 'tool.completed') {
      if (event.data.tool_call_id === 'call_rust') {
        rustToolResult = event.data.result;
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
      if (childId === null) throw new Error('child session never started');
      if (frontendToolCalls !== 2) throw new Error(`expected two frontend tool calls, got ${frontendToolCalls}`);
      if (rustToolResult !== 'rust-hi') throw new Error(`unexpected rust tool result ${rustToolResult}`);
      if (!childDeltas.includes('child-ok')) throw new Error('child stream was not delivered separately');
      if (rootEvents.some((ev) => ev.session_id !== rootId)) throw new Error('parent stream mirrored child events');
      const messages = await invoke('axiom_export_messages', { sessionId: rootId });
      log(`root messages ${messages.length}`);
      for (const sid of Array.from(subscribed)) {
        await invoke('axiom_unsubscribe', { sessionId: sid });
      }
      statusEl.textContent = 'smoke ok';
      await finish(0, null);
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
