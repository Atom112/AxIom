// Typed event payloads and envelopes matching `crates/axiom-core/src/event.rs` (schema v1).

import type {
  AgentProfile,
  ChatRequest,
  HookKind,
  HookRequestPayload,
  JsonObject,
  Message,
  ProviderError,
  ToolOutput,
  Usage,
} from './types';

export interface SessionCreatedData {
  session_id: number;
  parent_session_id?: number;
  profile: AgentProfile;
}

export interface TurnStartedData {
  turn_id: number;
}

export interface IterationStartedData {
  turn_id: number;
  iteration: number;
}

export interface DeltaData {
  delta: string;
}

export interface MessageCompletedData {
  message: Message;
}

export interface ToolInvocationRequestedData {
  invocation_id: number;
  tool_call_id: string;
  tool_name: string;
  arguments: any;
}

export interface ToolProgressData {
  invocation_id: number;
  tool_call_id: string;
  delta: string;
}

export type ToolCompletedData = {
  invocation_id: number;
  tool_call_id: string;
} & ToolOutput;

export interface HookRequestData {
  hook_id: number;
  request_id: number;
  kind: HookKind;
  payload: HookRequestPayload;
}

export interface ProviderRequestData {
  request_id: number;
  provider_id: string;
  request: ChatRequest;
}

export interface ProviderRetryData {
  attempt: number;
  delay_ms: number;
  error: ProviderError;
}

export interface TurnCompletedData {
  reason: 'complete' | 'max_iterations';
  final_message: Message;
  usage: Usage;
}

export interface TurnFailedData {
  error: { code: string; message: string };
}

export interface TurnCancelledData {
  turn_id: number;
}

export interface SubagentStartedData {
  parent_session_id: number;
  child_session_id: number;
  invocation_id: number;
  status: 'running';
}

export interface SubagentFinishedData {
  parent_session_id: number;
  child_session_id: number;
  invocation_id: number;
  status: 'completed' | 'failed' | 'cancelled';
}

export interface DiagnosticData {
  level: 'trace' | 'debug' | 'info' | 'warn' | 'error';
  target: string;
  message: string;
  fields: JsonObject;
}

export type EventType =
  | 'session.created'
  | 'turn.started'
  | 'iteration.started'
  | 'text.delta'
  | 'reasoning.delta'
  | 'message.completed'
  | 'tool.invocation_requested'
  | 'tool.progress'
  | 'tool.completed'
  | 'hook.request'
  | 'provider.request'
  | 'provider.retry'
  | 'turn.completed'
  | 'turn.failed'
  | 'turn.cancelled'
  | 'subagent.started'
  | 'subagent.finished'
  | 'diagnostic';

export type EventTypeMap = {
  'session.created': SessionCreatedData;
  'turn.started': TurnStartedData;
  'iteration.started': IterationStartedData;
  'text.delta': DeltaData;
  'reasoning.delta': DeltaData;
  'message.completed': MessageCompletedData;
  'tool.invocation_requested': ToolInvocationRequestedData;
  'tool.progress': ToolProgressData;
  'tool.completed': ToolCompletedData;
  'hook.request': HookRequestData;
  'provider.request': ProviderRequestData;
  'provider.retry': ProviderRetryData;
  'turn.completed': TurnCompletedData;
  'turn.failed': TurnFailedData;
  'turn.cancelled': TurnCancelledData;
  'subagent.started': SubagentStartedData;
  'subagent.finished': SubagentFinishedData;
  'diagnostic': DiagnosticData;
};

export type AxiomEvent = {
  [K in EventType]: {
    schema_version: 1;
    seq: number;
    session_id: number;
    turn_id: number | null;
    ts_ms: number;
    type: K;
    data: EventTypeMap[K];
  };
}[EventType];

export type Event = AxiomEvent;
