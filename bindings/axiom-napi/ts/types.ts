// Shared wire and configuration types for the AxIom Node/Electron bindings.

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
export type ImageDetail = 'low' | 'high' | 'auto';
export type ImageSource = {
  kind: 'base64';
  media_type: 'image/png' | 'image/jpeg' | 'image/webp' | 'image/gif';
  data: string;
};
export interface ImagePart {
  type: 'image';
  source: ImageSource;
  detail?: ImageDetail;
}
export interface TextPart { type: 'text'; text: string; }
export interface TurnInput {
  text: string;
  images?: ImagePart[];
}
export interface ToolSpec { name: string; description: string; parameters: JsonObject; }
export interface ToolContext {
  session_id: number;
  turn_id: number;
  invocation_id: number;
  tool_call_id: string;
}
export type ToolHandler = (args: any, ctx: ToolContext) => Promise<any> | any;
/** Structural subset of the host's global AbortSignal (the package compiles without DOM/Node typings). */
export interface AbortSignal {
  readonly aborted: boolean;
  addEventListener(type: 'abort', listener: () => void): void;
  removeEventListener(type: 'abort', listener: () => void): void;
}
export interface ActionContext extends ToolContext {
  /** Emit one bounded tool.progress delta for this invocation (same rules as AgentRuntime.toolProgress). */
  progress(delta: string): Promise<void>;
  /** Aborted when this invocation is cancelled, its turn ends, or the ControlledSession closes. */
  signal: AbortSignal;
}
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
export interface Usage {
  input_tokens: number;
  output_tokens: number;
}
export interface Message {
  role: 'system' | 'user' | 'assistant' | 'tool';
  content: Array<TextPart | ImagePart>;
  tool_calls: Array<{ id: string; name: string; arguments: any }>;
  tool_call_id?: string;
  name?: string;
  anthropic_blocks?: any[];
}
export interface ChatRequest {
  model: string;
  messages: Message[];
  tools: ToolSpec[];
  params: JsonObject;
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
  context_budget?: { max_input_tokens: number };
}
export interface SessionConfig { profile: AgentProfile; initial_messages?: Message[]; }
export interface SessionRestore { session_id: number; profile: AgentProfile; messages: Message[]; }
export interface SessionInfo { session_id: number; profile: AgentProfile; }

export type HookKind =
  | 'prompt_source'
  | 'before_iteration'
  | 'on_tool_call'
  | 'after_iteration'
  | 'tool_provider';
export type ActionRisk = 'read' | 'write' | 'destructive';
export interface ApprovalPolicyConfig { auto_allow?: ActionRisk[]; }
export interface HookConfig { kind: HookKind; approval_policy?: ApprovalPolicyConfig; }
export interface ActionConfig { tool: ToolSpec; title?: string; risk: ActionRisk; }
export interface HookRequestPayload {
  invocation_id?: number;
  tool_call_id?: string;
  call?: { id: string; name: string; arguments: JsonObject };
  approval?: { title: string; risk: ActionRisk };
}
export interface HookResponse {
  result?: unknown;
  error?: { code: string; message: string };
}
