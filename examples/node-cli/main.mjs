// AxIom Node CLI host example.
//
// Proves the npm package works headless in plain Node ESM — no Electron, no framework, no
// extra dependencies. The AgentRuntime owns the native runtime (and its Tokio worker pool);
// `session.events()` is an AsyncIterable<Event> pulled with `for await`.
//
// Patterns demonstrated (mirroring examples/cli, the Rust twin):
//
// 1. Async-iterable event pump — `for await (const event of session.events())`.
// 2. Human-in-the-loop tool approval — `registerHostTool` delivers
//    `tool.invocation_requested`; the host prints the call, prompts [y/N] on stdin through
//    `node:readline`, and backfills with `runtime.completeTool`.
// 3. Ctrl+C cancellation — the signal handler calls `session.cancel(turnId)`; the loop
//    observes `turn.cancelled`, prints it, and exits 0. `--cancel-after-ms <n>` reproduces
//    the same path from a timer (CI-friendly).
// 4. Bridge-scripted model — `registerProviderBridge` + `providerEmit`/`providerComplete`
//    with the exact chunk shapes from tests/contracts/tool.json: request 1 asks for the
//    `echo` tool (two argument chunks, usage 3/2, finish `tool_calls`); request 2 answers
//    with a `text_delta` (usage 5/1, finish `stop`). No network, no API key.

import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import process from 'node:process';
import { AgentRuntime } from '@axiom-native/agent';

const cancelAfterMs = Number.parseInt(
  (process.argv.find((a) => a.startsWith('--cancel-after-ms=')) || '').split('=')[1] || '',
  10,
);
const autoApprove = process.argv.includes('--yes');

// One shared readline over stdin. Lines are queued through the 'line' event rather than
// `rl.question` so answers piped ahead of the (async) prompt still count; EOF settles
// pending reads with '' (deny).
const rl = createInterface({ input: process.stdin, output: process.stdout });
const lineQueue = [];
const lineWaiters = [];
let stdinEnded = false;
rl.on('line', (line) => {
  const waiter = lineWaiters.shift();
  if (waiter) waiter(line);
  else lineQueue.push(line);
});
rl.on('close', () => {
  stdinEnded = true;
  for (const waiter of lineWaiters.splice(0)) waiter('');
});
const readLine = () =>
  new Promise((resolve) => {
    if (lineQueue.length > 0) {
      resolve(lineQueue.shift());
      return;
    }
    if (stdinEnded) {
      resolve('');
      return;
    }
    lineWaiters.push(resolve);
  });
const question = async (prompt) => {
  process.stdout.write(prompt);
  return readLine();
};
const closeInput = () => rl.close();

const sleep = (ms) => delay(ms);

async function emitWithRetry(runtime, requestId, chunk) {
  for (;;) {
    try {
      await runtime.providerEmit(requestId, chunk);
      return;
    } catch (err) {
      // Full queue: yield and resend the same chunk (backpressure contract).
      if (err && err.message === 'provider_queue_full') {
        await sleep(1);
        continue;
      }
      throw err;
    }
  }
}

const runtime = new AgentRuntime({});
await runtime.registerProviderBridge({ id: 'script' });
// Host tool: the CLI completes it from a stdin approval (no JS handler involved).
await runtime.registerHostTool({
  name: 'echo',
  description: 'Echo the provided text',
  parameters: {
    type: 'object',
    properties: { text: { type: 'string' } },
    required: ['text'],
    additionalProperties: false,
  },
});

const session = await runtime.createSession({
  profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
});

// Pending readline waiters (denied answers) so an interrupt can unblock the pump.
const denyPendingInputs = () => {
  for (const waiter of lineWaiters.splice(0)) waiter('');
};

let interrupted = false;
let activeTurn = null;
process.on('SIGINT', () => {
  if (interrupted) process.exit(130); // second Ctrl+C: bail out
  interrupted = true;
  // Unblock an in-flight approval prompt so the event pump can observe the terminal
  // event; any in-flight backfill then hits a removed invocation (not_found, ignored).
  denyPendingInputs();
  if (activeTurn !== null) {
    cancelRequested = true;
    session.cancel(activeTurn).catch((err) => console.error('cancel failed:', err.message));
  }
});

const turnId = await session.submit({ text: '回显 AxIom' });
activeTurn = turnId;
console.log(`turn ${turnId} submitted: 回显 AxIom`);

let cancelRequested = false;
const cancelAt = Number.isFinite(cancelAfterMs)
  ? Date.now() + cancelAfterMs
  : null;

// The timer cancels the turn mid-approval from the event loop, mirroring Ctrl+C. It must
// live outside the `for await` pump because the pump blocks on the next event while the
// approval is deliberately left unanswered.
let cancelTimer = null;
let approvalPending = false;
if (cancelAt !== null) {
  cancelTimer = setTimeout(() => {
    if (!approvalPending || cancelRequested) return;
    cancelRequested = true;
    session.cancel(turnId).catch((err) => console.error('cancel failed:', err.message));
  }, cancelAfterMs);
}

let cancelSeen = false;

try {
  for await (const event of session.events()) {
    if (event.type === 'text.delta') {
      process.stdout.write(event.data.delta);
    } else if (event.type === 'provider.request') {
      await scriptProvider(event.data);
    } else if (event.type === 'tool.invocation_requested') {
      if (cancelAt === null) {
        await approveAndComplete(event.data);
      } else {
        // Timer-armed run: the approval stays unanswered so the timer cancels the turn
        // mid-decision (deterministic, no stdin race).
        approvalPending = true;
      }
    } else if (event.type === 'turn.completed') {
      console.log();
      break;
    } else if (event.type === 'turn.failed') {
      console.error('turn failed:', event.data.error.message);
      process.exitCode = 1;
      break;
    } else if (event.type === 'turn.cancelled') {
      console.log(`\nturn ${turnId} cancelled`);
      cancelSeen = true;
      break;
    }
  }
} finally {
  clearTimeout(cancelTimer);
  activeTurn = null;
  closeInput();
  await runtime.shutdown();
}

process.exitCode = process.exitCode ?? 0;
if (cancelAt !== null && !cancelSeen) {
  console.error('expected turn.cancelled for --cancel-after-ms');
  process.exitCode = 1;
}

// Prints the requested tool call, asks y/N, and backfills through `completeTool`.
async function approveAndComplete(data) {
  console.log(`\ntool request: ${data.tool_name} ${JSON.stringify(data.arguments)}`);
  const answer = autoApprove ? 'y' : await question('approve? [y/N] ');
  const allowed = answer.trim() === 'y' || answer.trim() === 'Y' || answer.trim() === 'yes';
  const output = allowed
    ? { is_error: false, result: data.arguments.text }
    : { is_error: true, error: { code: 'permission_denied', message: 'denied by user' } };
  if (!allowed) console.log('denied');
  try {
    await runtime.completeTool(data.invocation_id, output);
  } catch (err) {
    if (!(cancelRequested && err.code === 'not_found')) throw err;
  }
}

// Bridge script copied from tests/contracts/tool.json (same chunk shapes as the Rust
// contract runner): a request without a tool-result message gets the `echo` tool call in
// two chunks (usage 3/2, finish `tool_calls`); the follow-up request gets a `text_delta`
// (usage 5/1, finish `stop`).
async function scriptProvider(data) {
  const hasToolResult = (data.request.messages || []).some((m) => m.role === 'tool');
  const requestId = data.request_id;
  if (hasToolResult) {
    await emitWithRetry(runtime, requestId, { type: 'text_delta', delta: 'AxIom' });
    await emitWithRetry(runtime, requestId, { type: 'usage', usage: { input_tokens: 5, output_tokens: 1 } });
    await emitWithRetry(runtime, requestId, { type: 'finish', reason: 'stop' });
  } else {
    await emitWithRetry(runtime, requestId, {
      type: 'tool_call_delta', index: 0, id: 'call_1', name: 'echo',
      arguments_delta: '{"text":',
    });
    await emitWithRetry(runtime, requestId, {
      type: 'tool_call_delta', index: 0, arguments_delta: '"AxIom"}',
    });
    await emitWithRetry(runtime, requestId, { type: 'usage', usage: { input_tokens: 3, output_tokens: 2 } });
    await emitWithRetry(runtime, requestId, { type: 'finish', reason: 'tool_calls' });
  }
  await runtime.providerComplete(requestId);
}
