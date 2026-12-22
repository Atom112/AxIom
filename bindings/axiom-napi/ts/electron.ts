// Electron helpers for the AxIom bindings. Native addons load only in the main process.
declare const process: any;

export const AXIOM_IPC = {
  createSession: 'axiom:create-session',
  submit: 'axiom:submit',
  cancel: 'axiom:cancel',
  event: 'axiom:event',
  toolRequest: 'axiom:tool-request',
  toolComplete: 'axiom:tool-complete',
  unsubscribe: 'axiom:unsubscribe',
  shutdown: 'axiom:shutdown',
} as const;

export function isMainProcess(): boolean {
  return typeof process === 'object' && process !== null && (process.type === 'browser' || process.type === undefined);
}

export function assertMainProcess(): void {
  if (!isMainProcess()) {
    throw new Error('AxIom native bindings may only be loaded in the Electron main process');
  }
}

export interface RendererBridgeOptions {
  send: (channel: string, payload: any) => void;
  on: (channel: string, listener: (event: any, payload: any) => void) => void;
  removeListener: (channel: string, listener: (event: any, payload: any) => void) => void;
}

export interface RendererAxiomApi {
  submit(sessionId: number, text: string): Promise<number>;
  cancel(sessionId: number, turnId: number): Promise<void>;
  onEvent(listener: (payload: any) => void): () => void;
  unsubscribe(sessionId: number): void;
}

/// Builds the object exposed by preload via contextBridge. It never exposes raw native bindings,
/// API keys, or arbitrary IPC channels.
export function createRendererApi(invoke: (channel: string, ...args: any[]) => Promise<any>, options: RendererBridgeOptions): RendererAxiomApi {
  return {
    submit(sessionId: number, text: string): Promise<number> {
      return invoke(AXIOM_IPC.submit, sessionId, text);
    },
    cancel(sessionId: number, turnId: number): Promise<void> {
      return invoke(AXIOM_IPC.cancel, sessionId, turnId);
    },
    onEvent(listener: (payload: any) => void): () => void {
      const wrapped = (_event: any, payload: any) => listener(payload);
      options.on(AXIOM_IPC.event, wrapped);
      return () => options.removeListener(AXIOM_IPC.event, wrapped);
    },
    unsubscribe(sessionId: number): void {
      options.send(AXIOM_IPC.unsubscribe, sessionId);
    },
  };
}
