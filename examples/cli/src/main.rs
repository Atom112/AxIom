//! AxIom CLI host example.
//!
//! A terminal host demonstrating the three patterns a CLI agent needs:
//!
//! 1. **Sync-pull event loop** — `EventStream::poll` is a condition-variable wait, so a plain
//!    synchronous `main` drives the runtime without hosting its own async runtime; `Runtime`
//!    owns its Tokio worker pool on a background manager thread.
//! 2. **Human-in-the-loop tool approval** — `register_host_tool` delivers
//!    `tool.invocation_requested` events; the host prints the call and completes it through
//!    `Runtime::complete_tool` after a y/N prompt, entirely from the synchronous main thread.
//! 3. **Signal cancellation** — Ctrl+C (or `--cancel-after-ms`) calls `Session::cancel(turn_id)`;
//!    the turn drains to its single terminal event (`turn.cancelled`) and the loop resumes.
//!
//! The model is scripted through the provider bridge (`register_provider_bridge` +
//! `provider_emit`/`provider_complete`), reusing the exact chunk shapes from
//! `tests/contracts/tool.json`: the first request asks for the `echo` tool (two argument
//! chunks, usage 3/2, finish `tool_calls`), the second answers with a `text_delta` and
//! finishes `stop`. No network or API key is needed.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axiom_runtime::core::{
    AgentProfile, BridgeConfig, ChatRequest, ErrorCode, EventKind, FinishReason, InvocationId,
    RequestId, Role, RuntimeConfig, SessionConfig, StreamChunk, ToolOutput, ToolSpec, TurnId,
    TurnInput, Usage,
};
use axiom_runtime::{EventStream, Runtime, Session};
use clap::Parser;

/// Minimal CLI agent driven by a bridge-scripted model (no network, no API key).
#[derive(Parser, Debug)]
#[command(name = "axiom-cli", about, version)]
struct Args {
    /// Run one turn with this text and exit on the terminal event.
    #[arg(long, value_name = "TEXT")]
    turn: Option<String>,

    /// Cancel the first turn from a timer after this many milliseconds (exercises the
    /// signal-cancellation path without a keyboard; also usable from CI).
    #[arg(long, value_name = "MILLIS")]
    cancel_after_ms: Option<u64>,

    /// Auto-approve tool calls instead of prompting [y/N].
    #[arg(long)]
    yes: bool,
}

/// Shared state reachable from the Ctrl+C handler.
struct Ctx {
    runtime: Runtime,
    session: Session,
    interrupt: AtomicBool,
    /// Turn currently in flight, so the signal handler can cancel it.
    active_turn: Mutex<Option<TurnId>>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let text = args.turn.clone().unwrap_or_else(|| "回显 AxIom".to_owned());

    let runtime = Runtime::new(RuntimeConfig::default()).expect("create runtime");
    runtime
        .register_provider_bridge(BridgeConfig {
            id: "script".into(),
        })
        .expect("register bridge");
    // Host tool: the CLI completes it from a stdin approval (no Rust tool impl involved).
    runtime
        .register_host_tool(ToolSpec {
            name: "echo".into(),
            description: "Echo the provided text".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
                "additionalProperties": false,
            }),
        })
        .expect("register echo tool");

    let mut profile = AgentProfile::new("script", "fixture");
    profile.tools = Some(vec!["echo".into()]);
    let session_id = runtime
        .create_session(SessionConfig {
            profile,
            initial_messages: Vec::new(),
        })
        .expect("create session");
    let session = runtime.session(session_id).expect("get session");
    let stream = session.subscribe(0).expect("subscribe");

    let ctx = Arc::new(Ctx {
        runtime: runtime.clone(),
        session,
        interrupt: AtomicBool::new(false),
        active_turn: Mutex::new(None),
    });

    // Ctrl+C: request cooperative cancellation of the in-flight turn; the loop observes
    // `interrupt` before reading new input. A second Ctrl+C exits without waiting.
    {
        let ctx = Arc::clone(&ctx);
        ctrlc::set_handler(move || {
            if ctx.interrupt.swap(true, Ordering::SeqCst) {
                std::process::exit(130);
            }
            let turn = ctx.active_turn.lock().expect("turn lock").take();
            if let Some(turn) = turn {
                if let Err(e) = ctx.session.cancel(turn) {
                    eprintln!("cancel failed: {e}");
                }
            }
        })
        .expect("install Ctrl+C handler");
    }

    let mut app = App {
        ctx,
        stream,
        auto_approve: args.yes,
        cancel_requested: false,
        line_buf: String::new(),
    };

    let code = if args.turn.is_some() {
        app.run_turn(&text, args.cancel_after_ms)
    } else {
        app.run_interactive(&text, args.cancel_after_ms)
    };
    // Destruction order from docs/embedding.md: drop the stream (releases the consumer
    // cursor), then shutdown (wakes poll waiters and reaps the manager thread).
    drop(app);
    if let Err(e) = runtime.shutdown() {
        eprintln!("shutdown failed: {e}");
    }
    ExitCode::from(code)
}

enum TurnEnd {
    Completed,
    Failed(String),
    Cancelled,
}

struct App {
    ctx: Arc<Ctx>,
    stream: EventStream,
    auto_approve: bool,
    /// Set when the timer or Ctrl+C already asked to cancel the in-flight turn; later
    /// `complete_tool`/`provider_emit` calls may then hit removed entries.
    cancel_requested: bool,
    /// Interactive input buffer shared by the line reader and the approval prompt; a
    /// `BufRead::lines` iterator would steal bytes into its own buffer, so lines are
    /// read manually through `read_line` on this one string.
    line_buf: String,
}

impl App {
    /// One-shot mode: a single turn, exit on its terminal event.
    fn run_turn(&mut self, text: &str, cancel_after_ms: Option<u64>) -> u8 {
        match self.turn(text, cancel_after_ms) {
            Ok(TurnEnd::Completed) => 0,
            Ok(TurnEnd::Cancelled) => 0,
            Ok(TurnEnd::Failed(e)) | Err(e) => {
                eprintln!("cli: {e}");
                1
            }
        }
    }

    /// Interactive mode: read a line, run a turn, repeat until EOF, empty line, or Ctrl+C.
    /// `--cancel-after-ms` applies to the first turn only; the loop then resumes.
    fn run_interactive(&mut self, first: &str, cancel_after_ms: Option<u64>) -> u8 {
        let mut pending_cancel = cancel_after_ms;
        let mut input = Some(first.to_owned());
        println!("axiom-cli interactive — empty line quits, Ctrl+C cancels the running turn");
        loop {
            let text = match input.take() {
                Some(t) => t,
                None => {
                    if self.ctx.interrupt.load(Ordering::SeqCst) {
                        return 0;
                    }
                    print!("> ");
                    if io::stdout().flush().is_err() {
                        return 1;
                    }
                    match self.read_line() {
                        Some(line) => line,
                        None => return 0, // EOF
                    }
                }
            };
            if text.trim().is_empty() {
                return 0;
            }
            match self.turn(&text, pending_cancel.take()) {
                Ok(TurnEnd::Completed) | Ok(TurnEnd::Cancelled) => {}
                Ok(TurnEnd::Failed(e)) | Err(e) => eprintln!("cli: {e}"),
            }
            if self.ctx.interrupt.load(Ordering::SeqCst) {
                return 0;
            }
        }
    }

    /// Reads one line from stdin into the shared buffer; `None` on EOF or read error.
    fn read_line(&mut self) -> Option<String> {
        self.line_buf.clear();
        match io::stdin().lock().read_line(&mut self.line_buf) {
            Ok(0) => None,
            Ok(_) => Some(self.line_buf.trim_end_matches(['\r', '\n']).to_owned()),
            Err(e) => {
                eprintln!("stdin error: {e}");
                None
            }
        }
    }

    /// Drives one turn to its single terminal event. With `--cancel-after-ms` the cancel
    /// fires from the timer the moment a tool approval is pending, deterministically
    /// reproducing Ctrl+C during a human-in-the-loop decision (no stdin race).
    fn turn(&mut self, text: &str, cancel_after_ms: Option<u64>) -> Result<TurnEnd, String> {
        self.cancel_requested = false;
        let turn_id = self
            .ctx
            .session
            .submit(TurnInput {
                text: text.to_owned(),
                images: Vec::new(),
            })
            .map_err(|e| format!("submit failed: {e}"))?;
        *self.ctx.active_turn.lock().expect("turn lock") = Some(turn_id);
        println!("turn {} submitted: {text}", turn_id.get());

        let cancel_at = cancel_after_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut approval_pending = false;

        // Sync-pull loop: poll with a small timeout so cancellation is observed promptly.
        loop {
            if let Some(deadline) = cancel_at
                && !self.cancel_requested
                && approval_pending
                && Instant::now() >= deadline
            {
                self.request_cancel(turn_id, "cancel-after timer");
            }
            let batch = self
                .stream
                .poll(Duration::from_millis(50))
                .map_err(|e| format!("poll failed: {e}"))?;
            let Some(batch) = batch else { continue };
            for event in batch {
                match &event.kind {
                    EventKind::TextDelta(data) => {
                        print!("{}", data.delta);
                        let _ = io::stdout().flush();
                    }
                    EventKind::ProviderRequest(data) => {
                        self.script_provider(data.request_id, &data.request)?;
                    }
                    EventKind::ToolInvocationRequested(data) => {
                        approval_pending = true;
                        if cancel_at.is_some() {
                            // Timer-armed run: drain queued events first so the cancel
                            // deadline (checked above) beats the stdin prompt.
                            continue;
                        }
                        self.approve_and_complete(
                            data.invocation_id,
                            &data.tool_name,
                            &data.arguments,
                        )?;
                    }
                    EventKind::TurnCompleted(_) => {
                        println!();
                        self.clear_active_turn();
                        return Ok(TurnEnd::Completed);
                    }
                    EventKind::TurnFailed(data) => {
                        self.clear_active_turn();
                        return Ok(TurnEnd::Failed(data.error.message.clone()));
                    }
                    EventKind::TurnCancelled(_) => {
                        println!("\nturn {} cancelled", turn_id.get());
                        self.clear_active_turn();
                        return Ok(TurnEnd::Cancelled);
                    }
                    _ => {}
                }
            }
        }
    }

    fn request_cancel(&mut self, turn_id: TurnId, source: &str) {
        self.cancel_requested = true;
        if let Err(e) = self.ctx.session.cancel(turn_id) {
            eprintln!("{source}: {e}");
        }
    }

    /// Whether the timer or Ctrl+C already asked to cancel the in-flight turn, so a
    /// backfill racing the cancellation may legitimately observe `not_found`.
    fn cancellation_in_flight(&self) -> bool {
        self.cancel_requested || self.ctx.interrupt.load(Ordering::SeqCst)
    }

    fn clear_active_turn(&self) {
        *self.ctx.active_turn.lock().expect("turn lock") = None;
    }

    /// Prints the requested tool call, asks y/N, and backfills through `complete_tool`.
    /// EOF (non-interactive run) denies; after a cancellation the pending invocation is
    /// gone and `complete_tool` reports `not_found`, which is expected and ignored.
    fn approve_and_complete(
        &mut self,
        invocation_id: InvocationId,
        tool_name: &str,
        arguments: &serde_json::Value,
    ) -> Result<(), String> {
        println!(
            "\ntool request: {tool_name} {}",
            serde_json::to_string(arguments).unwrap_or_default()
        );
        let allowed = if self.auto_approve {
            true
        } else {
            print!("approve? [y/N] ");
            if io::stdout().flush().is_err() {
                return Err("stdout closed".to_owned());
            }
            match self.read_line() {
                // EOF (non-interactive run) denies.
                None => false,
                Some(answer) => matches!(answer.trim(), "y" | "Y" | "yes"),
            }
        };
        let output = if allowed {
            ToolOutput::success(arguments.get("text").cloned().unwrap_or_default())
        } else {
            println!("denied");
            ToolOutput::failure(ErrorCode::PermissionDenied, "denied by user")
        };
        match self.ctx.runtime.complete_tool(invocation_id, output) {
            Ok(()) => Ok(()),
            Err(e) if self.cancellation_in_flight() && e.code == ErrorCode::NotFound => Ok(()),
            Err(e) => Err(format!("complete_tool failed: {e}")),
        }
    }

    /// Bridge script copied from `tests/contracts/tool.json` (same chunk shapes and
    /// emit/complete sequence as the contract runner): a request without a tool-result
    /// message gets the `echo` tool call in two chunks, usage 3/2, finish `tool_calls`;
    /// the follow-up request gets a `text_delta` and finishes `stop`.
    fn script_provider(
        &mut self,
        request_id: RequestId,
        request: &ChatRequest,
    ) -> Result<(), String> {
        let has_tool_result = request.messages.iter().any(|m| m.role == Role::Tool);
        let chunks: Vec<StreamChunk> = if has_tool_result {
            vec![
                StreamChunk::TextDelta {
                    delta: "AxIom".into(),
                },
                StreamChunk::Usage {
                    usage: Usage {
                        input_tokens: 5,
                        output_tokens: 1,
                    },
                },
                StreamChunk::Finish {
                    reason: FinishReason::Stop,
                },
            ]
        } else {
            vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("echo".into()),
                    arguments_delta: "{\"text\":".into(),
                },
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: None,
                    name: None,
                    arguments_delta: "\"AxIom\"}".into(),
                },
                StreamChunk::Usage {
                    usage: Usage {
                        input_tokens: 3,
                        output_tokens: 2,
                    },
                },
                StreamChunk::Finish {
                    reason: FinishReason::ToolCalls,
                },
            ]
        };
        for chunk in chunks {
            loop {
                match self.ctx.runtime.provider_emit(request_id, chunk.clone()) {
                    Ok(()) => break,
                    // Full queue: yield and resend the same chunk (backpressure contract).
                    Err(e) if e.message == "provider_queue_full" => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    // Cancellation removed the bridge request; the turn ends on its own.
                    Err(e) if self.cancellation_in_flight() && e.code == ErrorCode::NotFound => {
                        return Ok(());
                    }
                    Err(e) => return Err(format!("provider_emit failed: {e}")),
                }
            }
        }
        match self.ctx.runtime.provider_complete(request_id, None) {
            Ok(()) => Ok(()),
            Err(e) if self.cancellation_in_flight() && e.code == ErrorCode::NotFound => Ok(()),
            Err(e) => Err(format!("provider_complete failed: {e}")),
        }
    }
}
