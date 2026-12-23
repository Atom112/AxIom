'use strict';
// Native module is loaded ONLY in the Electron main process.
const { app, BrowserWindow, ipcMain } = require('electron');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { AgentRuntime } = require('axiom-agent-node');

const isSmoke = process.argv.includes('--smoke');
let runtime = null;
let rootSessionId = null;
let mainWindow = null;
let smokeTimer = null;
let shuttingDown = false;
const owners = new Map(); // session id -> webContents id
const streams = new Map(); // session id -> { iterator, stopped }
const subscribedChildren = new Set();
const pendingApprovals = new Map(); // invocation id -> (allow: boolean) => void, set by the renderer
let controlledSession = null;
let controlledSessionId = null;
let controlledRequests = 0;
let controlledDenialSeen = false;
let controlledContextSeen = false;
let readCalls = 0;
let writeCalls = 0;
const approvals = { allow: 0, deny: 0 };
const smokeResults = { renderer: null, controlled: null }; // aggregated smoke verdicts
let controlledSetup = null; // setupControlledSession() promise; awaited by the demo runners

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function emitWithRetry(requestId, chunk) {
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

const echoSpec = {
  name: 'echo',
  description: 'Echo the provided text',
  parameters: {
    type: 'object',
    properties: { text: { type: 'string' } },
    required: ['text'],
    additionalProperties: false,
  },
};

async function handleProviderRequest(sessionId, data) {
  const request = data.request || {};
  const messages = request.messages || [];
  const requestId = data.request_id;
  const lastUser = [...messages].reverse().find((m) => m.role === 'user');
  const lastUserText = lastUser ? lastUser.content.map((p) => p.text || '').join('') : '';
  const hasToolResult = messages.some((m) => m.role === 'tool');

  if (sessionId === rootSessionId) {
    if (lastUserText === 'cancel me') {
      return; // wait for the renderer's cancel command
    }
    if (!hasToolResult) {
      await emitWithRetry(requestId, {
        type: 'tool_call_delta', index: 0, id: 'call_spawn', name: 'axiom_spawn_subagent',
        arguments_delta: JSON.stringify({ task: 'child job' }),
      });
      await emitWithRetry(requestId, { type: 'usage', usage: { input_tokens: 3, output_tokens: 2 } });
      await emitWithRetry(requestId, { type: 'finish', reason: 'tool_calls' });
      await runtime.providerComplete(requestId);
    } else {
      await emitWithRetry(requestId, { type: 'text_delta', delta: 'root-done' });
      await emitWithRetry(requestId, { type: 'usage', usage: { input_tokens: 4, output_tokens: 1 } });
      await emitWithRetry(requestId, { type: 'finish', reason: 'stop' });
      await runtime.providerComplete(requestId);
    }
  } else {
    if (!hasToolResult) {
      await emitWithRetry(requestId, {
        type: 'tool_call_delta', index: 0, id: 'call_echo', name: 'echo',
        arguments_delta: JSON.stringify({ text: 'child-answer' }),
      });
      await emitWithRetry(requestId, { type: 'usage', usage: { input_tokens: 2, output_tokens: 1 } });
      await emitWithRetry(requestId, { type: 'finish', reason: 'tool_calls' });
      await runtime.providerComplete(requestId);
    } else {
      await emitWithRetry(requestId, { type: 'text_delta', delta: 'child-answer' });
      await emitWithRetry(requestId, { type: 'usage', usage: { input_tokens: 3, output_tokens: 1 } });
      await emitWithRetry(requestId, { type: 'finish', reason: 'stop' });
      await runtime.providerComplete(requestId);
    }
  }
}

// Scripted provider for the controlled-session demo. Deterministic request sequence:
//   1: model calls read_note (auto-allowed read action).
//   2: model calls write_note (write action, approved in smoke mode).
//   3: model calls write_note again (denied by the approval handler in smoke mode); the model sees
//      the permission_denied tool result.
//   4: model acknowledges the denial with plain text and the turn completes.
// The session context ("controlled-context") must be present as a system message in request 1.
async function handleControlledProviderRequest(data) {
  const request = data.request || {};
  const messages = request.messages || [];
  const requestId = data.request_id;
  const emitCall = async (id, name, args) => {
    await emitWithRetry(requestId, {
      type: 'tool_call_delta', index: 0, id, name, arguments_delta: JSON.stringify(args),
    });
    await emitWithRetry(requestId, { type: 'usage', usage: { input_tokens: 2, output_tokens: 1 } });
    await emitWithRetry(requestId, { type: 'finish', reason: 'tool_calls' });
    await runtime.providerComplete(requestId);
  };
  const emitText = async (text) => {
    await emitWithRetry(requestId, { type: 'text_delta', delta: text });
    await emitWithRetry(requestId, { type: 'usage', usage: { input_tokens: 2, output_tokens: 1 } });
    await emitWithRetry(requestId, { type: 'finish', reason: 'stop' });
    await runtime.providerComplete(requestId);
  };
  controlledRequests += 1;
  if (controlledRequests === 1) {
    const system = messages.find((m) => m.role === 'system');
    controlledContextSeen = Boolean(
      system && (system.content || []).some((p) => (p.text || '').includes('controlled-context')),
    );
    await emitCall('call_read', 'read_note', { text: 'status' });
  } else if (controlledRequests === 2) {
    await emitCall('call_write', 'write_note', { text: 'approved note' });
  } else if (controlledRequests === 3) {
    await emitCall('call_write_2', 'write_note', { text: 'denied note' });
  } else {
    // The model must have seen the permission_denied tool result from request 3.
    controlledDenialSeen = messages.some(
      (m) => m.role === 'tool' && (m.content || []).some((p) => (p.text || '').includes('permission_denied')),
    );
    await emitText('controlled-done');
  }
}

function ownerWindow(sessionId) {
  if (!mainWindow || mainWindow.isDestroyed()) return null;
  return owners.get(sessionId) === mainWindow.webContents.id ? mainWindow : null;
}

function forwardEvent(sessionId, event) {
  const win = ownerWindow(sessionId);
  if (win) win.webContents.send('axiom:event', sessionId, event);
}

async function pumpSession(sessionId, ownerId, afterSeq = 0) {
  if (streams.has(sessionId)) return;
  const entry = { stopped: false, iterator: null };
  streams.set(sessionId, entry);
  owners.set(sessionId, ownerId);
  try {
    const session = runtime.session(sessionId);
    const iterator = session.events(afterSeq);
    entry.iterator = iterator;
    for await (const event of iterator) {
      if (entry.stopped || shuttingDown) break;
      forwardEvent(sessionId, event);
      if (event.type === 'provider.request') {
        await handleProviderRequest(sessionId, event.data);
      } else if (event.type === 'subagent.started') {
        const childId = event.data.child_session_id;
        if (!subscribedChildren.has(childId)) {
          subscribedChildren.add(childId);
          owners.set(childId, ownerId);
          pumpSession(childId, ownerId, 0).catch((err) => reportFailure(err));
        }
      }
      if (sessionId !== rootSessionId && (event.type === 'turn.completed' || event.type === 'turn.failed' || event.type === 'turn.cancelled')) {
        break;
      }
    }
  } catch (err) {
    if (!entry.stopped && !shuttingDown) reportFailure(err);
  }
}

async function stopSessionStream(sessionId) {
  const entry = streams.get(sessionId);
  if (!entry) return;
  entry.stopped = true;
  streams.delete(sessionId);
  owners.delete(sessionId);
  if (entry.iterator) {
    try { await entry.iterator.return(); } catch { /* ignore */ }
  }
}

async function stopAllStreams() {
  for (const id of Array.from(streams.keys())) await stopSessionStream(id);
}

function reportFailure(err) {
  console.error('electron smoke failure:', err);
  finishSmoke(false, err && err.message ? err.message : String(err));
}

function finishSmoke(ok, error) {
  if (shuttingDown) return;
  shuttingDown = true;
  if (smokeTimer) {
    clearTimeout(smokeTimer);
    smokeTimer = null;
  }
  void (async () => {
    try { await stopAllStreams(); } catch { /* ignore */ }
    try { if (controlledSession) await controlledSession.close(); } catch { /* ignore */ }
    try { if (runtime) await runtime.shutdown(); } catch { /* ignore */ }
    if (isSmoke) {
      const controlled = smokeResults.controlled;
      const controlledOk = Boolean(controlled && controlled.ok);
      const overall = ok && controlledOk;
      if (!controlledOk) console.error('controlled-session failure:', controlled && controlled.error);
      if (!overall && error) console.error('smoke error:', error);
      app.exit(overall ? 0 : 1);
    } else {
      app.quit();
    }
  })();
}

function setupIpc() {
  const senderOwns = (event, sessionId) => {
    const owner = owners.get(sessionId);
    return owner !== undefined && event.sender.id === owner;
  };
  ipcMain.handle('axiom:root-session', (event) => {
    if (!mainWindow || event.sender.id !== mainWindow.webContents.id) throw new Error('forbidden');
    return rootSessionId;
  });
  ipcMain.handle('axiom:controlled-session', (event) => {
    if (!mainWindow || event.sender.id !== mainWindow.webContents.id) throw new Error('forbidden');
    return controlledSessionId;
  });
  ipcMain.handle('axiom:submit', async (event, sessionId, input) => {
    if (!senderOwns(event, sessionId)) throw new Error('session is not owned by this window');
    const session = runtime.session(sessionId);
    return session.submit(input);
  });
  ipcMain.handle('axiom:cancel', async (event, sessionId, turnId) => {
    if (!senderOwns(event, sessionId)) throw new Error('session is not owned by this window');
    const session = runtime.session(sessionId);
    await session.cancel(turnId);
  });
  ipcMain.on('axiom:subscribe', (event, sessionId, afterSeq) => {
    if (!senderOwns(event, sessionId)) return;
    if (sessionId === controlledSessionId) {
      // The ControlledSession owns the single event consumer for this session and already
      // forwards its events to the owning window; a second subscription would fail.
      return;
    }
    pumpSession(sessionId, event.sender.id, afterSeq || 0).catch(reportFailure);
  });
  ipcMain.on('axiom:unsubscribe', (event, keyOrSessionId) => {
    let sessionId = keyOrSessionId;
    if (typeof keyOrSessionId === 'string' && keyOrSessionId.includes(':')) {
      sessionId = Number(keyOrSessionId.split(':')[0]);
    }
    if (senderOwns(event, sessionId)) stopSessionStream(sessionId).catch(() => {});
  });
  ipcMain.handle('axiom:smoke-result', async (event, result) => {
    if (!mainWindow || event.sender.id !== mainWindow.webContents.id) throw new Error('forbidden');
    if (isSmoke) {
      smokeResults.renderer = { ok: Boolean(result && result.ok), error: result && result.error };
      if (controlledSetup) {
        try {
          await controlledSetup;
          await runControlledSmoke();
        } catch (err) {
          reportFailure(err);
        }
      } else {
        finishSmoke(false, 'controlled session was not initialized');
      }
    }
  });
  ipcMain.handle('axiom:resolve-approval', async (event, invocationId, allow) => {
    if (!mainWindow || event.sender.id !== mainWindow.webContents.id) throw new Error('forbidden');
    const resolve = pendingApprovals.get(invocationId);
    if (!resolve) throw new Error(`unknown approval: ${invocationId}`);
    pendingApprovals.delete(invocationId);
    resolve(Boolean(allow));
    return true;
  });
}

// ControlledSession demo: registers read_note (auto-allowed read action) and write_note (write
// action requiring approval), runs one turn through the controlled facade, and verifies all three
// paths in smoke mode: auto-allowed read, approved write, and a denied write whose
// permission_denied result the model sees before completing. Approvals are forwarded to the
// renderer when it has a live approval surface; the smoke driver answers deterministically.
async function setupControlledSession() {
  await runtime.registerAction({
    name: 'read_note',
    title: 'Read note',
    description: 'Read a note',
    risk: 'read',
    parameters: {
      type: 'object',
      properties: { text: { type: 'string' } },
      required: ['text'],
      additionalProperties: false,
    },
    execute: async (args) => {
      readCalls += 1;
      return `note: ${args.text}`;
    },
  });
  await runtime.registerAction({
    name: 'write_note',
    title: 'Write note',
    description: 'Write a note',
    risk: 'write',
    parameters: {
      type: 'object',
      properties: { text: { type: 'string' } },
      required: ['text'],
      additionalProperties: false,
    },
    execute: async (args) => {
      writeCalls += 1;
      return `wrote: ${args.text}`;
    },
  });
  controlledSession = await runtime.createControlledSession(
    {
      profile: {
        provider_id: 'script',
        model: 'fixture',
        tools: ['read_note', 'write_note'],
      },
    },
    {
      autoAllow: ['read'],
      approval: async (request) => {
        const win = ownerWindow(controlledSessionId);
        if (win && !isSmoke) {
          // Interactive UI path: the renderer resolves via axiom:resolve-approval.
          return new Promise((resolve) => {
            pendingApprovals.set(request.invocation_id, resolve);
            win.webContents.send('axiom:approval', request);
          });
        }
        // Smoke path: approve the first write call, deny the second to exercise the denial path.
        const allow = request.tool_call_id === 'call_write';
        if (allow) approvals.allow += 1;
        else approvals.deny += 1;
        return allow;
      },
    },
  );
  controlledSessionId = controlledSession.id;
  owners.set(controlledSessionId, mainWindow ? mainWindow.webContents.id : -1);
  controlledSession.onEvent((event) => {
    if (!isSmoke) forwardEvent(controlledSessionId, event);
    if (event.type === 'turn.started') {
      controlledRequests = 0; // each turn restarts the scripted sequence
    }
    if (event.type === 'provider.request') {
      handleControlledProviderRequest(event.data).catch(reportFailure);
    }
  });
  await controlledSession.setContext('controlled-context');
}

async function runControlledSmoke() {
  const outcome = await controlledSession.run({ text: 'controlled demo' });
  const failures = [];
  if (outcome.status !== 'completed') {
    failures.push(`outcome status ${outcome.status}`);
  } else {
    const finalText = (outcome.final_message.content || []).map((p) => p.text || '').join('');
    if (finalText !== 'controlled-done') failures.push(`final text: ${finalText}`);
  }
  if (!controlledContextSeen) failures.push('session context was not injected');
  if (!controlledDenialSeen) failures.push('model never saw the permission_denied tool result');
  if (readCalls !== 1) failures.push(`read action calls: ${readCalls}`);
  if (writeCalls !== 1) failures.push(`write action calls: ${writeCalls}`);
  if (approvals.allow !== 1) failures.push(`approved requests: ${approvals.allow}`);
  if (approvals.deny !== 1) failures.push(`denied requests: ${approvals.deny}`);
  if (controlledRequests !== 4) failures.push(`provider requests: ${controlledRequests}`);
  smokeResults.controlled = failures.length
    ? { ok: false, error: failures.join('; ') }
    : { ok: true, error: null };
  finishSmoke(
    Boolean(smokeResults.renderer && smokeResults.renderer.ok),
    smokeResults.renderer && smokeResults.renderer.error,
  );
}

async function createWindow() {
  runtime = new AgentRuntime({ event_capacity: 4096 });
  await runtime.registerProviderBridge({ id: 'script' });
  await runtime.registerTool(echoSpec, async (args) => {
    if (!args || typeof args.text !== 'string') throw new Error('bad arguments');
    return args.text;
  });
  const session = await runtime.createSession({
    profile: {
      provider_id: 'script', model: 'fixture',
      tools: ['axiom_spawn_subagent', 'echo'],
    },
  });
  rootSessionId = session.id;
  owners.set(rootSessionId, -1); // assigned to the window after creation

  mainWindow = new BrowserWindow({
    width: 720,
    height: 520,
    show: !isSmoke,
    webPreferences: {
      preload: path.join(__dirname, 'preload.cjs'),
      sandbox: true,
      contextIsolation: true,
      nodeIntegration: false,
    },
  });
  owners.set(rootSessionId, mainWindow.webContents.id);
  mainWindow.webContents.on('console-message', (event) => {
    if (isSmoke && event && event.message) console.log(`[renderer:${event.level}] ${event.message}`);
  });
  mainWindow.on('closed', async () => {
    // Any renderer-facing approvals can no longer be answered.
    for (const resolve of pendingApprovals.values()) resolve(false);
    pendingApprovals.clear();
    await stopAllStreams();
    if (!isSmoke) finishSmoke(true, null);
  });
  const pageUrl = pathToFileURL(path.join(__dirname, 'index.html')).toString() + (isSmoke ? '?smoke=1' : '');
  await mainWindow.loadURL(pageUrl);
  if (isSmoke) {
    smokeTimer = setTimeout(() => reportFailure(new Error('smoke timed out')), 20000);
  }
}

app.whenReady().then(async () => {
  setupIpc();
  await createWindow();
  controlledSetup = setupControlledSession().catch((err) => {
    reportFailure(err);
    throw err;
  });
}).catch((err) => {
  reportFailure(err);
});

app.on('window-all-closed', () => {
  if (!isSmoke) app.quit();
});

app.on('before-quit', (event) => {
  if (shuttingDown) return;
  event.preventDefault();
  finishSmoke(true, null);
});
