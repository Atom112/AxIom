// High-level action registry, approvals, and turn runner over a single internal event pump.
// Approval decisions are owned by the runtime hook bridge; this module only answers hook.request
// events and executes registered JS action handlers.

import type { AxiomEvent } from './events';
import type {
  AbortSignal,
  ActionContext,
  ActionRisk,
  HookResponse,
  JsonObject,
  Message,
  ToolOutput,
  TurnInput,
  Usage,
} from './types';
import type { AgentRuntime, Session } from './index';

export type { ActionContext } from './types';

export interface ActionDefinition<Args = unknown> {
  name: string;
  title?: string;
  description: string;
  risk?: ActionRisk;
  parameters: JsonObject;
  execute(args: Args, ctx: ActionContext): Promise<unknown> | unknown;
}

export interface ApprovalRequest {
  session_id: number;
  turn_id: number;
  invocation_id: number;
  tool_call_id: string;
  tool_name: string;
  title: string;
  risk: ActionRisk;
  arguments: unknown;
}

export type ApprovalHandler = (request: ApprovalRequest) => Promise<boolean> | boolean;

export interface ControlOptions {
  approval?: ApprovalHandler;
  autoAllow?: ActionRisk[];
}

export type TurnOutcome =
  | { status: 'completed'; reason: string; final_message: Message; usage: Usage }
  | { status: 'failed'; error: { code: string; message: string } }
  | { status: 'cancelled' };

export class ActionRegistry {
  private readonly actions = new Map<string, ActionDefinition>();

  set(action: ActionDefinition): void {
    this.actions.set(action.name, action);
  }

  delete(name: string): void {
    this.actions.delete(name);
  }

  get(name: string): ActionDefinition | undefined {
    return this.actions.get(name);
  }
}

interface NativeControlRuntime {
  completeTool(invocationId: number, output: ToolOutput): Promise<void> | void;
}

interface HostAbortController {
  readonly signal: AbortSignal;
  abort(): void;
}

// Node's global AbortController is present at runtime; the package compiles without Node typings.
const HostAbortController = (
  globalThis as unknown as { AbortController: new () => HostAbortController }
).AbortController;

interface RunningInvocation {
  controller: HostAbortController;
  turnId: number;
  sessionId: number;
}

export class ControlledSession {
  readonly id: number;
  private readonly listeners = new Set<(event: AxiomEvent) => void>();
  private readonly outcomes = new Map<number, TurnOutcome>();
  private readonly waiters = new Map<number, (outcome: TurnOutcome) => void>();
  private iterator: AsyncIterator<AxiomEvent> | null = null;
  private readonly childPumps = new Map<number, AsyncIterableIterator<AxiomEvent>>();
  private pumpStarted = false;
  private pumpPromise: Promise<void> | null = null;
  private closed = false;
  private hookClaimed = false;
  private readonly running = new Map<number, RunningInvocation>();

  constructor(
    private readonly session: Session,
    private readonly runtime: AgentRuntime,
    private readonly native: NativeControlRuntime,
    private readonly actions: ActionRegistry,
    private readonly options: ControlOptions = {},
  ) {
    this.id = session.id;
  }

  /** Claims the runtime's shared controlled-session approval hook. */
  async initialize(): Promise<void> {
    if (this.hookClaimed) return;
    this.runtime.registerControlledApprovalHook(this);
    this.hookClaimed = true;
  }

  private ensurePump(): void {
    if (this.pumpStarted || this.closed) return;
    this.pumpStarted = true;
    const iterator = this.session.events(0);
    this.iterator = iterator;
    this.pumpPromise = (async () => {
      try {
        for await (const event of iterator) {
          if (this.closed) break;
          this.dispatch(event);
        }
      } catch {
        // The pump stops on stream errors; pending waits are settled by close().
      } finally {
        this.abortWhere((entry) => entry.sessionId === this.id);
      }
    })();
  }

  private abortWhere(predicate: (entry: RunningInvocation) => boolean): void {
    for (const [invocationId, entry] of this.running) {
      if (!predicate(entry)) continue;
      this.running.delete(invocationId);
      entry.controller.abort();
    }
  }

  private dispatch(event: AxiomEvent): void {
    for (const listener of Array.from(this.listeners)) {
      try {
        listener(event);
      } catch {
        // Listener failures never affect the pump or other listeners.
      }
    }
    this.recordTerminal(event);
    if (event.type === 'subagent.started') {
      const childId = event.data.child_session_id;
      if (!this.closed && !this.childPumps.has(childId)) {
        const childSession = this.runtime.session(childId);
        const iterator = childSession.events(0);
        this.childPumps.set(childId, iterator);
        void this.pumpChild(iterator, childId);
      }
    } else if (event.type === 'subagent.finished') {
      this.childPumps.delete(event.data.child_session_id);
    }
    if (event.type === 'hook.request') {
      void this.handleHookRequest(event);
    }
    if (event.type === 'tool.invocation_requested') {
      void this.handleToolInvocation(event);
    }
  }

  private async pumpChild(
    iterator: AsyncIterableIterator<AxiomEvent>,
    childId: number,
  ): Promise<void> {
    try {
      for await (const event of iterator) {
        if (this.closed) break;
        this.dispatch(event);
        if (
          event.type === 'turn.completed'
          || event.type === 'turn.failed'
          || event.type === 'turn.cancelled'
        ) {
          break;
        }
      }
    } catch {
      // Child stream errors (e.g. child session deleted) end the pump silently.
    } finally {
      this.abortWhere((entry) => entry.sessionId === childId);
    }
  }

  private recordTerminal(event: AxiomEvent): void {
    if (event.turn_id === null) return;
    let outcome: TurnOutcome | undefined;
    if (event.type === 'turn.completed') {
      outcome = {
        status: 'completed',
        reason: event.data.reason,
        final_message: event.data.final_message,
        usage: event.data.usage,
      };
    } else if (event.type === 'turn.failed') {
      outcome = { status: 'failed', error: event.data.error };
    } else if (event.type === 'turn.cancelled') {
      outcome = { status: 'cancelled' };
    }
    if (!outcome) return;
    const turnId = event.turn_id;
    this.abortWhere((entry) => entry.turnId === turnId && entry.sessionId === event.session_id);
    this.outcomes.set(turnId, outcome);
    const waiter = this.waiters.get(turnId);
    if (waiter) {
      this.waiters.delete(turnId);
      waiter(outcome);
    }
  }

  private async completeToolSafe(invocationId: number, output: ToolOutput): Promise<void> {
    if (this.closed) return;
    try {
      await this.native.completeTool(invocationId, output);
    } catch {
      // Late/duplicate completions (not_found) and transport errors do not affect the pump.
    }
  }

  private async hookRespondSafe(requestId: number, response: HookResponse): Promise<void> {
    try {
      await this.runtime.hookRespond(requestId, response);
    } catch {
      // Late/duplicate responses (not_found) and transport errors do not affect the pump.
    }
  }

  private async denyHookSafe(requestId: number, message: string): Promise<void> {
    await this.hookRespondSafe(requestId, {
      result: {
        output: {
          is_error: true,
          error: { code: 'permission_denied', message },
        },
      },
    });
  }

  private async handleHookRequest(
    event: Extract<AxiomEvent, { type: 'hook.request' }>,
  ): Promise<void> {
    const data = event.data;
    if (data.kind !== 'on_tool_call') return;
    const payload = data.payload;
    const call = payload.call;
    const approval = payload.approval;
    // Plain on_tool_call requests (no approval metadata) are owned by other hook users.
    if (!call || !approval) return;
    if (this.closed) {
      await this.denyHookSafe(data.request_id, 'denied by user');
      return;
    }
    const autoAllow = this.options.autoAllow ?? ['read'];
    if (autoAllow.includes(approval.risk)) {
      await this.hookRespondSafe(data.request_id, { result: {} });
      return;
    }
    const approvalHandler = this.options.approval;
    if (!approvalHandler) {
      await this.denyHookSafe(data.request_id, 'approval required');
      return;
    }
    let allowed = false;
    try {
      allowed = await approvalHandler({
        session_id: event.session_id,
        turn_id: event.turn_id ?? 0,
        invocation_id: payload.invocation_id ?? 0,
        tool_call_id: payload.tool_call_id ?? call.id,
        tool_name: call.name,
        title: approval.title,
        risk: approval.risk,
        arguments: call.arguments,
      });
    } catch {
      allowed = false;
    }
    if (this.closed) {
      await this.denyHookSafe(data.request_id, 'denied by user');
      return;
    }
    if (allowed) {
      await this.hookRespondSafe(data.request_id, { result: {} });
    } else {
      await this.denyHookSafe(data.request_id, 'denied by user');
    }
  }

  private async handleToolInvocation(
    event: Extract<AxiomEvent, { type: 'tool.invocation_requested' }>,
  ): Promise<void> {
    if (this.closed) return;
    const data = event.data;
    const action = this.actions.get(data.tool_name);
    if (!action) {
      await this.completeToolSafe(data.invocation_id, {
        is_error: true,
        error: { code: 'not_found', message: 'no action registered for tool' },
      });
      return;
    }
    const controller = new HostAbortController();
    this.running.set(data.invocation_id, {
      controller,
      turnId: event.turn_id ?? 0,
      sessionId: event.session_id,
    });
    try {
      let result: unknown;
      try {
        result = await action.execute(data.arguments, {
          session_id: event.session_id,
          turn_id: event.turn_id ?? 0,
          invocation_id: data.invocation_id,
          tool_call_id: data.tool_call_id,
          progress: (delta) => this.runtime.toolProgress(data.invocation_id, delta),
          signal: controller.signal,
        });
      } catch {
        if (controller.signal.aborted) return;
        await this.completeToolSafe(data.invocation_id, {
          is_error: true,
          error: { code: 'internal', message: 'action handler failed' },
        });
        return;
      }
      if (controller.signal.aborted) return;
      await this.completeToolSafe(data.invocation_id, {
        is_error: false,
        result: result === undefined ? null : result,
      });
    } finally {
      const current = this.running.get(data.invocation_id);
      if (current && current.controller === controller) {
        this.running.delete(data.invocation_id);
      }
    }
  }

  onEvent(listener: (event: AxiomEvent) => void): () => void {
    this.ensurePump();
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  async submit(input: TurnInput): Promise<number> {
    this.ensurePump();
    return this.session.submit(input);
  }

  async cancel(turnId: number): Promise<void> {
    return this.session.cancel(turnId);
  }

  async cancelInvocation(invocationId: number): Promise<void> {
    try {
      await this.session.cancelInvocation(invocationId);
    } finally {
      const entry = this.running.get(invocationId);
      if (entry) {
        this.running.delete(invocationId);
        entry.controller.abort();
      }
    }
  }

  async run(input: TurnInput): Promise<TurnOutcome> {
    this.ensurePump();
    const turnId = await this.session.submit(input);
    const existing = this.outcomes.get(turnId);
    if (existing) {
      this.outcomes.delete(turnId);
      return existing;
    }
    return new Promise<TurnOutcome>((resolve) => {
      this.waiters.set(turnId, (outcome) => {
        this.outcomes.delete(turnId);
        resolve(outcome);
      });
    });
  }

  async setContext(text: string | null): Promise<void> {
    return this.session.setContext(text);
  }

  async exportMessages(): Promise<Message[]> {
    return this.session.exportMessages();
  }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    this.abortWhere(() => true);
    this.listeners.clear();
    for (const [turnId, waiter] of this.waiters) {
      this.waiters.delete(turnId);
      waiter({ status: 'cancelled' });
    }
    this.outcomes.clear();
    const iterator = this.iterator;
    if (iterator && typeof iterator.return === 'function') {
      try {
        await iterator.return();
      } catch {
        // ignore close errors during teardown
      }
    }
    const childIterators = [...this.childPumps.values()];
    this.childPumps.clear();
    for (const childIterator of childIterators) {
      if (typeof childIterator.return === 'function') {
        try {
          await childIterator.return();
        } catch {
          // ignore close errors during teardown
        }
      }
    }
    if (this.hookClaimed) {
      this.hookClaimed = false;
      await this.runtime.releaseControlledApprovalHook(this);
    }
  }
}
