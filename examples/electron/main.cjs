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
let childSubscribed = false;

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
        if (!childSubscribed) {
          childSubscribed = true;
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

async function finishSmoke(ok, error) {
  if (shuttingDown) return;
  shuttingDown = true;
  if (smokeTimer) clearTimeout(smokeTimer);
  try { await stopAllStreams(); } catch { /* ignore */ }
  try { if (runtime) await runtime.shutdown(); } catch { /* ignore */ }
  if (isSmoke) {
    if (!ok) console.error('smoke error:', error);
    app.exit(ok ? 0 : 1);
  } else {
    app.quit();
  }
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
    if (isSmoke) finishSmoke(Boolean(result && result.ok), result && result.error);
  });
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
