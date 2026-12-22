// AxIom Node/Electron bindings: thin TypeScript facade over the native napi-rs addon.
// Native bindings load only from the platform package or the local build output.
declare const require: any;
declare const __dirname: string;
declare const process: any;

export type JsonObject = { [key: string]: any };

export interface RuntimeConfig {
  worker_threads?: number;
  event_capacity?: number;
  max_subagent_depth?: number;
  max_concurrent_subagents?: number;
  providers?: ProviderConfig[];
  retry?: { max_retries?: number; base_delay_ms?: number; max_delay_ms?: number };
  diagnostics?: boolean;
}

export interface ProviderConfig {
  id: string;
  kind: 'openai-compatible' | 'anthropic';
  api_key: string;
  base_url?: string;
  headers?: Record<string, string>;
  preserve_thinking?: boolean;
}

export interface BridgeConfig { id: string; }
export interface TurnInput { text: string; }
export interface ToolSpec { name: string; description: string; parameters: JsonObject; }
export interface ToolContext {
  session_id: number;
  turn_id: number;
  invocation_id: number;
  tool_call_id: string;
}
export type ToolHandler = (args: any, ctx: ToolContext) => Promise<any> | any;
export interface ToolOutputSuccess { is_error: false; result: any; }
export interface ToolOutputFailure { is_error: true; error: { code: string; message: string }; }
export type ToolOutput = ToolOutputSuccess | ToolOutputFailure;
export type StreamChunk = JsonObject;
export interface ProviderError {
  code: 'provider_error';
  message: string;
  status?: number;
  network?: boolean;
  retry_after_ms?: number;
}
export interface Message {
  role: 'system' | 'user' | 'assistant' | 'tool';
  content: Array<{ type: 'text'; text: string }>;
  tool_calls: Array<{ id: string; name: string; arguments: any }>;
  tool_call_id?: string;
  name?: string;
  anthropic_blocks?: any[];
}
export interface AgentProfile {
  provider_id: string;
  model: string;
  system_prompt?: string;
  params?: JsonObject;
  tools?: string[];
  max_iterations?: number;
  tool_concurrency?: number;
  turn_policy?: 'reject' | 'fifo';
}
export interface SessionConfig { profile: AgentProfile; initial_messages?: Message[]; }
export interface Event {
  schema_version: 1;
  seq: number;
  session_id: number;
  turn_id: number | null;
  ts_ms: number;
  type: string;
  data: any;
}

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
    throw new Error('Unsupported Linux libc for axiom-agent-node: only glibc (linux-x64-gnu) is published');
  }
  throw new Error(`Unsupported platform ${platform}-${arch} for axiom-agent-node`);
}

let cachedNative: any = null;

function loadNative(): any {
  if (cachedNative) return cachedNative;
  const path = require('path');
  const triple = platformTriple();
  const packageName = `axiom-agent-node-${triple}`;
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
    `Failed to load axiom-agent-node native addon for ${process.platform}-${process.arch} (${triple}). ` +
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

class EventIterator implements AsyncIterableIterator<Event> {
  private streamKey: number | null = null;
  private buffer: Event[] = [];
  private inFlight: Promise<Event[]> | null = null;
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

  private pull(): Promise<Event[]> {
    const key = this.ensureStream();
    const promise = new Promise<Event[]>((resolve, reject) => {
      try {
        callNative(() => this.native.nextStreamBatch(key, (_nativeErr: unknown, errorJson: string | null, batchJson: string | null) => {
        if (errorJson !== null && errorJson !== undefined) {
          reject(nativeError(errorJson));
          return;
        }
        if (batchJson === null || batchJson === undefined) {
          resolve([]);
          return;
        }
        try {
          const parsed = JSON.parse(batchJson);
          resolve(Array.isArray(parsed) ? parsed as Event[] : []);
        } catch {
          reject(invalidState('invalid event batch JSON'));
        }
        }));
      } catch (err) {
        reject(translateNativeError(err));
      }
    });
    // Mark as handled so an early return() cannot leave an unhandled rejection.
    promise.catch(() => undefined);
    return promise;
  }

  async next(): Promise<IteratorResult<Event>> {
    if (this.closed) return { done: true, value: undefined as any };
    if (this.inFlight !== null) throw invalidState('event iterator already has a next in flight');
    if (this.buffer.length > 0) {
      return { done: false, value: this.buffer.shift() as Event };
    }
    const pending = this.pull();
    this.inFlight = pending;
    try {
      const batch = await pending;
      if (this.closed) return { done: true, value: undefined as any };
      if (batch.length === 0) return { done: true, value: undefined as any };
      this.buffer = batch;
      return { done: false, value: this.buffer.shift() as Event };
    } catch (err) {
      if (this.closed) return { done: true, value: undefined as any };
      throw err;
    } finally {
      this.inFlight = null;
    }
  }

  async return(): Promise<IteratorResult<Event>> {
    this.closed = true;
    this.buffer = [];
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

  async throw(err?: any): Promise<IteratorResult<Event>> {
    await this.return();
    throw err;
  }

  [Symbol.asyncIterator](): AsyncIterableIterator<Event> {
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

  events(afterSeq: number = 0): AsyncIterableIterator<Event> {
    return new EventIterator(this.native, this.id, afterSeq);
  }

  async exportMessages(): Promise<Message[]> {
    return callNative(() => this.native.exportMessages(this.id));
  }
}

export class AgentRuntime {
  private readonly native: any;

  constructor(config: RuntimeConfig = {}) {
    const binding = loadNative();
    this.native = callNative(() => binding.createNativeRuntime(config));
  }

  async createSession(config: SessionConfig): Promise<Session> {
    const id = callNative(() => this.native.createSession(config));
    return new Session(this.native, id);
  }

  session(id: number): Session {
    return new Session(this.native, id);
  }

  async listSessions(): Promise<number[]> {
    return callNative(() => this.native.listSessions());
  }

  async deleteSession(id: number): Promise<void> {
    return callNative(() => this.native.deleteSession(id));
  }

  async registerTool(spec: ToolSpec, handler: ToolHandler): Promise<void> {
    const wrapper = (
      _calleeError: unknown,
      done: (isError: boolean, payload: unknown) => void,
      argsJson: string,
      ctxJson: string,
    ) => {
      let args: any;
      let ctx: any;
      try {
        args = JSON.parse(argsJson);
        ctx = JSON.parse(ctxJson);
      } catch {
        done(true, 'tool handler failed');
        return;
      }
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

  async shutdown(): Promise<void> {
    callNative(() => this.native.shutdown());
  }
}

export default AgentRuntime;
