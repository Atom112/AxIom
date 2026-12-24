'use strict';
// Preload runs with contextIsolation + sandbox. It never loads native modules or exposes the runtime handle.
const { contextBridge, ipcRenderer } = require('electron');

const listeners = new Map();
const approvalListeners = new Set();

contextBridge.exposeInMainWorld('axiom', {
  rootSession: () => ipcRenderer.invoke('axiom:root-session'),
  controlledSession: () => ipcRenderer.invoke('axiom:controlled-session'),
  submit: (sessionId, input) => ipcRenderer.invoke('axiom:submit', sessionId, input),
  cancel: (sessionId, turnId) => ipcRenderer.invoke('axiom:cancel', sessionId, turnId),
  onApproval: (callback) => {
    if (typeof callback !== 'function') throw new TypeError('callback must be a function');
    approvalListeners.add(callback);
    return () => {
      approvalListeners.delete(callback);
    };
  },
  resolveApproval: (invocationId, allow) => ipcRenderer.invoke('axiom:resolve-approval', invocationId, allow),
  subscribe: (sessionId, afterSeq, callback) => {
    if (typeof callback !== 'function') throw new TypeError('callback must be a function');
    const key = `${sessionId}:${Date.now()}:${Math.random()}`;
    const wrapped = (_event, sid, event) => callback(sid, event);
    listeners.set(key, wrapped);
    ipcRenderer.on('axiom:event', wrapped);
    ipcRenderer.send('axiom:subscribe', sessionId, afterSeq);
    return key;
  },
  unsubscribe: (keyOrSessionId) => {
    for (const [key, wrapped] of listeners) {
      if (key === keyOrSessionId || key.startsWith(`${keyOrSessionId}:`)) {
        ipcRenderer.removeListener('axiom:event', wrapped);
        listeners.delete(key);
      }
    }
    ipcRenderer.send('axiom:unsubscribe', keyOrSessionId);
  },
  reportSmoke: (result) => ipcRenderer.invoke('axiom:smoke-result', result),
});

ipcRenderer.on('axiom:approval', (_event, request) => {
  for (const callback of Array.from(approvalListeners)) {
    try {
      callback(request);
    } catch {
      // Listener failures never affect other listeners.
    }
  }
});
