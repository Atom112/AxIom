// AxIom Node/Electron bindings: thin TypeScript facade over the native napi-rs addon.
// Native bindings load only from the platform package or the local build output.
declare const require: any;
declare const __dirname: string;
declare const process: any;

import type {
  BridgeConfig,
  HookConfig,
  HookResponse,
  Message,
  ProviderError,
  RuntimeConfig,
  SessionConfig,
  SessionInfo,
  SessionRestore,
  StreamChunk,
  ToolContext,
  ToolHandler,
  ToolOutput,
  ToolSpec,
  TurnInput,
} from './types';
import type { AxiomEvent } from './events';
import { ActionRegistry, ControlledSession } from './control';
import type { ActionDefinition, ControlOptions } from './control';

export * from './types';
export * from './events';
export * from './control';

function platformTriple(): string {
  const platform = process.platform as string;
  const arch = process.arch as string;
  if (platform === 'win32' && arch === 'x64') return 'win32-x64-msvc';
  if (platform === 'darwin' && arch === 'arm64') return 'darwin-arm64';
  if (platform === 'darwin' && arch === 'x64') return 'darwin-x64';
  if (platform === 'linux' && arch === 'x64') {
    const report = typeof process.report === 'object' && process.report && typeof process.report.getReport === 'function'
      ? process.report.getReport()
      : null;
    if (report && report.header && report.header.glibcVersionRuntime) return 'linux-x64-gnu';
    if (!report) return 'linux-x64-gnu';
    throw new Error('Unsupported Linux libc for @axiom-native/agent: only glibc (linux-x64-gnu) is published');
  }
  throw new Error(`Unsupported platform ${platform}-${arch} for @axiom-native/agent`);
}

let cachedNative: any = null;

function loadNative(): any {
  if (cachedNative) return cachedNative;
  const path = require('path');
  const triple = platformTriple();
  const packageName = `@axiom-native/agent-${triple}`;
  const candidates: string[] = [];
  if (process.env && process.env.AXIOM_NAPI_PATH) candidates.push(process.env.AXIOM_NAPI_PATH);
  candidates.push(path.join(__dirname, '..', `axiom-napi.${triple}.node`));
  candidates.push(path.join(__dirname, `axiom-napi.${triple}.node`));
  candidates.push(packageName);
  const errors: string[] = [];
  for (const candidate of candidates) {
    try {
      cachedNative = require(candidate);
      return cachedNative;
    } catch (err: any) {
      errors.push(`${candidate}: ${err && err.message ? err.message : String(err)}`);
    }
  }
  throw new Error(
    `Failed to load @axiom-native/agent native addon for ${process.platform}-${process.arch} (${triple}). ` +
    `Install the matching optional platform package "${packageName}" or build locally. Tried:\n${errors.join('\n')}`
  );
}

function nativeError(errorJson: string): Error {
  try {
    const parsed = JSON.parse(errorJson);
    const err: any = new Error(parsed && parsed.message ? String(parsed.message) : 'AxIom error');
    err.code = parsed && parsed.code ? String(parsed.code) : 'internal';
    return err;
  } catch {
    const err: any = new Error(errorJson);
    err.code = 'internal';
    return err;
  }
}

function translateNativeError(err: unknown): Error {
  const markerText = 'AXIOM_ERROR_JSON:';
  let message = '';
  if (err && typeof err === 'object' && 'message' in err) {
    message = String((err as { message?: unknown }).message ?? '');
  } else {
    message = String(err ?? '');
  }
  const at = message.indexOf(markerText);
  if (at >= 0) {
    const payload = message.slice(at + markerText.length).trim();
    try {
      const parsed = JSON.parse(payload);
      const out: any = new Error(String(parsed.message ?? 'AxIom error'));
      out.code = String(parsed.code ?? 'internal');
      return out;
    } catch {
      // fall through
    }
  }
  if (err instanceof Error) {
    const out: any = new Error(message || 'native error');
    out.code = (err as any).code ?? 'internal';
    return out;
  }
  const out: any = new Error(message || 'native error');
  out.code = 'internal';
  return out;
}

function callNative<T>(fn: () => T): T {
  try {
    const value = fn();
    if (value instanceof Error) {
      throw value;
    }
    return value;
  } catch (err) {
    throw translateNativeError(err);
  }
}

function invalidState(message: string): Error {
  const err: any = new Error(message);
  err.code = 'invalid_state';
  return err;
}

function invalidArgument(message: string): Error {
  const err: any = new Error(message);
  err.code = 'invalid_argument';
  return err;
}

class EventIterator implements AsyncIterableIterator<AxiomEvent> {
  private streamKey: number | null = null;
  private buffer: AxiomEvent[] = [];
  private inFlight: Promise<AxiomEvent[]> | null = null;
  private rejectInFlight: ((err: Error) => void) | null = null;
  private closed = false;

  constructor(private readonly native: any, private readonly sessionId: number, private readonly afterSeq: number) {}

  private ensureStream(): number {
    let key = this.streamKey;
    if (key === null) {
      key = callNative(() => this.native.subscribe(this.sessionId, this.afterSeq)) as number;
      this.streamKey = key;
    }
    return key;
  }

  private pull(): Promise<AxiomEvent[]> {
    const key = this.ensureStream();
    const promise = new Promise<AxiomEvent[]>((resolve, reject) => {
      this.rejectInFlight = reject;
      try {
        callNative(() => this.native.nextStreamBatch(key, (_nativeErr: unknown, errorJson: string | null, batch: AxiomEvent[] | null) => {
        if (this.rejectInFlight === reject) this.rejectInFlight = null;
        if (errorJson !== null && errorJson !== undefined) {
          reject(nativeError(errorJson));
          return;
        }
        resolve(Array.isArray(batch) ? batch : []);
        }));
      } catch (err) {
        if (this.rejectInFlight === reject) this.rejectInFlight = null;
        reject(translateNativeError(err));
      }
    });
    // Mark as handled so an early return() cannot leave an unhandled rejection.
    promise.catch(() => undefined);
    return promise;
  }

  async next(): Promise<IteratorResult<AxiomEvent>> {
    if (this.closed) return { done: true, value: undefined as any };
    if (this.inFlight !== null) throw invalidState('event iterator already has a next in flight');
    if (this.buffer.length > 0) {
      return { done: false, value: this.buffer.shift() as AxiomEvent };
    }
    const pending = this.pull();
    this.inFlight = pending;
    try {
      const batch = await pending;
      if (this.closed) return { done: true, value: undefined as any };
      if (batch.length === 0) return { done: true, value: undefined as any };
      this.buffer = batch;
      return { done: false, value: this.buffer.shift() as AxiomEvent };
    } catch (err) {
      if (this.closed) return { done: true, value: undefined as any };
      throw err;
    } finally {
      this.inFlight = null;
    }
  }

  async return(): Promise<IteratorResult<AxiomEvent>> {
    this.closed = true;
    this.buffer = [];
    const rejectInFlight = this.rejectInFlight;
    this.rejectInFlight = null;
    if (rejectInFlight !== null) {
      // The native callback may never run (e.g. tsfn delivery failed); settle the
      // in-flight pull so its promise cannot hang forever.
      rejectInFlight(invalidState('event stream is closed'));
    }
    if (this.streamKey !== null) {
      const key = this.streamKey;
      this.streamKey = null;
      try {
        callNative(() => this.native.closeStream(key));
      } catch {
        // ignore close errors during iterator teardown
      }
    }
    return { done: true, value: undefined as any };
  }

  async throw(err?: unknown): Promise<IteratorResult<AxiomEvent>> {
    await this.return();
    throw err;
  }

  [Symbol.asyncIterator](): AsyncIterableIterator<AxiomEvent> {
    return this;
  }
}

export class Session {
  constructor(private readonly native: any, readonly id: number) {}

  async submit(input: TurnInput): Promise<number> {
    return callNative(() => this.native.submit(this.id, input));
  }

  async cancel(turnId: number): Promise<void> {
    return callNative(() => this.native.cancel(this.id, turnId));
  }

  async cancelInvocation(invocationId: number): Promise<void> {
    return callNative(() => this.native.cancelInvocation(this.id, invocationId));
  }

  async setContext(text: string | null): Promise<void> {
    return callNative(() => this.native.setSessionContext(this.id, text));
  }

  events(afterSeq: number = 0): AsyncIterableIterator<AxiomEvent> {
    return new EventIterator(this.native, this.id, afterSeq);
  }

  async exportMessages(): Promise<Message[]> {
    return callNative(() => this.native.exportMessages(this.id));
  }
}

export class AgentRuntime {
  private readonly native: any;
  private readonly actions = new ActionRegistry();
  private approvalHookId: number | null = null;
  private readonly approvalHookUsers = new Set<object>();

  constructor(config: RuntimeConfig = {}) {
    const binding = loadNative();
    this.native = callNative(() => binding.createNativeRuntime(config));
  }

  async createSession(config: SessionConfig): Promise<Session> {
    const id = callNative(() => this.native.createSession(config));
    return new Session(this.native, id);
  }

  async createControlledSession(
    config: SessionConfig,
    options: ControlOptions = {},
  ): Promise<ControlledSession> {
    const session = await this.createSession(config);
    const controlled = new ControlledSession(session, this, this.native, this.actions, options);
    await controlled.initialize();
    return controlled;
  }

  session(id: number): Session {
    return new Session(this.native, id);
  }

  async listSessions(): Promise<number[]> {
    return callNative(() => this.native.listSessions());
  }

  async restoreSession(restore: SessionRestore): Promise<Session> {
    const id = callNative(() => this.native.restoreSession(restore));
    return new Session(this.native, id);
  }

  async listSessionInfos(): Promise<SessionInfo[]> {
    return callNative(() => this.native.listSessionInfos());
  }

  async deleteSession(id: number): Promise<void> {
    return callNative(() => this.native.deleteSession(id));
  }

  async registerTool(spec: ToolSpec, handler: ToolHandler): Promise<void> {
    const wrapper = (
      _calleeError: unknown,
      done: (isError: boolean, payload: unknown) => void,
      args: unknown,
      ctx: ToolContext,
    ) => {
      Promise.resolve()
        .then(() => handler(args, ctx))
        .then(
          (result) => done(false, result === undefined ? null : result),
          () => done(true, 'tool handler failed'),
        );
    };
    callNative(() => this.native.registerTool(spec, wrapper));
  }

  async registerHostTool(spec: ToolSpec): Promise<void> {
    callNative(() => this.native.registerHostTool(spec));
  }

  async unregisterTool(name: string): Promise<void> {
    callNative(() => this.native.unregisterTool(name));
  }

  async registerAction(action: ActionDefinition): Promise<void> {
    if (typeof action.name !== 'string' || action.name.trim().length === 0) {
      throw invalidArgument('action name must not be empty');
    }
    if (
      typeof action.parameters !== 'object'
      || action.parameters === null
      || Array.isArray(action.parameters)
    ) {
      throw invalidArgument('action parameters must be a JSON object');
    }
    callNative(() => this.native.actionRegister({
      tool: {
        name: action.name,
        description: action.description,
        parameters: action.parameters,
      },
      title: action.title ?? '',
      risk: action.risk ?? 'write',
    }));
    this.actions.set(action);
  }

  async unregisterAction(name: string): Promise<void> {
    callNative(() => this.native.actionUnregister(name));
    this.actions.delete(name);
  }

  async registerHook(config: HookConfig): Promise<number> {
    return callNative<number>(() => this.native.registerHook(config));
  }

  async unregisterHook(hookId: number): Promise<void> {
    callNative(() => this.native.unregisterHook(hookId));
  }

  async hookRespond(requestId: number, response: HookResponse): Promise<void> {
    callNative(() => this.native.hookRespond(requestId, response));
  }

  /**
   * Internal: claims the shared controlled-session approval hook. One
   * `on_tool_call` hook is registered per runtime and gates every registered
   * action; the answering ControlledSession applies its own `autoAllow` policy.
   */
  registerControlledApprovalHook(user: object): void {
    if (this.approvalHookUsers.has(user)) return;
    this.approvalHookUsers.add(user);
    if (this.approvalHookId !== null) return;
    try {
      this.approvalHookId = callNative<number>(() =>
        this.native.registerHook({
          kind: 'on_tool_call',
          approval_policy: { auto_allow: [] },
        }),
      );
    } catch (err) {
      this.approvalHookUsers.delete(user);
      throw err;
    }
  }

  /** Internal: releases a claim; unregisters the shared hook when the last session closes. */
  async releaseControlledApprovalHook(user: object): Promise<void> {
    if (!this.approvalHookUsers.delete(user)) return;
    if (this.approvalHookUsers.size > 0) return;
    const hookId = this.approvalHookId;
    this.approvalHookId = null;
    if (hookId !== null) {
      try {
        await this.unregisterHook(hookId);
      } catch {
        // ignore teardown errors
      }
    }
  }

  async registerProviderBridge(config: BridgeConfig): Promise<void> {
    callNative(() => this.native.registerProviderBridge(config));
  }

  async providerEmit(requestId: number, chunk: StreamChunk): Promise<void> {
    callNative(() => this.native.providerEmit(requestId, chunk));
  }

  async providerComplete(requestId: number, error?: ProviderError | null): Promise<void> {
    callNative(() => this.native.providerComplete(requestId, error ?? null));
  }

  async completeTool(invocationId: number, output: ToolOutput): Promise<void> {
    callNative(() => this.native.completeTool(invocationId, output));
  }

  async toolProgress(invocationId: number, delta: string): Promise<void> {
    callNative(() => this.native.toolProgress(invocationId, delta));
  }

  async shutdown(): Promise<void> {
    callNative(() => this.native.shutdown());
  }
}

export default AgentRuntime;
