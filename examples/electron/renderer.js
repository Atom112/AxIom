'use strict';
// Renderer has no Node integration, no credentials and no direct runtime handle. It only uses the preload API.
const statusEl = document.getElementById('status');
const logEl = document.getElementById('log');
const smoke = new URLSearchParams(window.location.search).has('smoke');

function log(line) {
  logEl.textContent += `${line}\n`;
}

const rootEvents = [];
const childEvents = [];
const childDeltas = [];
let rootId = null;
let rootTextDeltas = [];
let phase = 'first';
let rootTurn1 = null;
let sawCancelRequest = false;
let finished = false;
const subscriptionKeys = [];

function report(ok, error) {
  if (finished) return;
  finished = true;
  window.axiom.reportSmoke({ ok, error: error ? String(error) : null }).catch(() => {});
}

function fail(error) {
  statusEl.textContent = 'smoke failed';
  if (smoke) report(false, error);
}

async function runSmoke() {
  rootId = await window.axiom.rootSession();
  const key = window.axiom.subscribe(rootId, 0, async (sid, event) => {
    if (sid === rootId) {
      rootEvents.push(event);
      if (event.session_id !== rootId) {
        fail('root stream mirrored a child session event');
        return;
      }
      if (event.type === 'text.delta') rootTextDeltas.push(event.data.delta);
      if (event.type === 'provider.request' && phase === 'cancel') {
        sawCancelRequest = true;
        try {
          await window.axiom.cancel(rootId, event.turn_id);
        } catch (err) {
          fail(err);
        }
      }
      if (event.type === 'turn.completed' && phase === 'first') {
        const finalMessage = event.data.final_message;
        const finalText = (finalMessage.content || []).map((p) => p.text || '').join('');
        if (finalText !== 'root-done') {
          fail(`unexpected root final text: ${finalText}`);
          return;
        }
        if (childDeltas.length === 0) {
          fail('child stream events were not forwarded to the owning window');
          return;
        }
        if (rootTextDeltas.some((d) => d.includes('child-answer'))) {
          fail('parent stream mirrored child text deltas');
          return;
        }
        if (rootEvents.some((ev) => ev.type === 'turn.completed' && ev.session_id !== rootId)) {
          fail('cross-session event leaked into root ownership');
          return;
        }
        phase = 'cancel';
        window.axiom.submit(rootId, { text: 'cancel me' }).catch(fail);
      } else if (event.type === 'turn.cancelled' && phase === 'cancel') {
        if (!sawCancelRequest) {
          fail('cancel was not issued after the second provider request');
          return;
        }
        statusEl.textContent = 'smoke ok';
        wireNormalUi();
        report(true, null);
      } else if (event.type === 'turn.failed' || (event.type === 'turn.cancelled' && phase === 'first')) {
        fail(`unexpected terminal event: ${event.type}`);
      }
    } else {
      childEvents.push(event);
      if (event.type === 'text.delta') childDeltas.push(event.data.delta);
    }
  });
  subscriptionKeys.push(key);
  await window.axiom.submit(rootId, { text: 'smoke subagent' });
}

function wireNormalUi() {
  statusEl.textContent = 'ready';
  document.getElementById('send').onclick = async () => {
    const id = await window.axiom.rootSession();
    await window.axiom.submit(id, { text: 'smoke subagent' });
  };
  // Controlled-session approvals arrive from the main process; the renderer only renders
  // the request and resolves it (in a real host this would be a dialog with Allow/Deny).
  window.axiom.onApproval((request) => {
    log(`approval: ${request.title} (${request.risk})`);
    const allow = window.confirm(`${request.title}\nTool: ${request.tool_name}\nRisk: ${request.risk}`);
    window.axiom.resolveApproval(request.invocation_id, allow).catch(() => {});
  });
  document.getElementById('controlled').onclick = async () => {
    const id = await window.axiom.controlledSession();
    window.axiom.subscribe(id, 0, (_sid, event) => {
      if (event.type === 'text.delta') log(event.data.delta);
    });
    await window.axiom.submit(id, { text: 'controlled demo' });
  };
}

if (smoke) {
  window.addEventListener('DOMContentLoaded', () => {
    runSmoke().catch(fail);
  });
} else {
  window.addEventListener('DOMContentLoaded', () => {
    window.axiom.rootSession().then((id) => {
      rootId = id;
      window.axiom.subscribe(id, 0, (sid, event) => {
        if (sid === id) log(`${event.seq} ${event.type}`);
      });
      wireNormalUi();
    }).catch(fail);
  });
}
