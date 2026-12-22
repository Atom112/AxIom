'use strict';
// Preload runs with contextIsolation + sandbox. It never loads native modules or exposes the runtime handle.
const { contextBridge, ipcRenderer } = require('electron');

const listeners = new Map();

contextBridge.exposeInMainWorld('axiom', {
  rootSession: () => ipcRenderer.invoke('axiom:root-session'),
  submit: (sessionId, input) => ipcRenderer.invoke('axiom:submit', sessionId, input),
  cancel: (sessionId, turnId) => ipcRenderer.invoke('axiom:cancel', sessionId, turnId),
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
