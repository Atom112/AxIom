# AxIom Rust CLI example

A terminal host showing that the Rust binding alone is enough for a CLI agent — no async
runtime, no GUI framework, no API key. The runtime owns its Tokio worker pool on a manager
thread; the synchronous `main` pulls events with `EventStream::poll` (a condition-variable
wait), so the process stays responsive between keystrokes.

What it demonstrates:

- **Sync-pull event loop** — `session.subscribe(0)` + `stream.poll(Duration)` drives turns from
  plain synchronous code (see the [embedding guide](../../docs/embedding.md#rust-embedding)).
- **Human-in-the-loop tool approval** — the `echo` tool is registered with
  `Runtime::register_host_tool`; on `tool.invocation_requested` the CLI prints the call,
  prompts `[y/N]` on stdin, and backfills with `Runtime::complete_tool`. Denial returns a
  `permission_denied` tool result and the turn continues.
- **Signal cancellation** — Ctrl+C (via the `ctrlc` crate) and `--cancel-after-ms` call
  `Session::cancel(turn_id)`; the turn drains to its single `turn.cancelled` terminal event and
  the loop resumes. A second Ctrl+C exits immediately.
- **Bridge-scripted model** — the provider is a `register_provider_bridge` bridge; the CLI
  answers each `provider.request` with the exact chunk shapes from
  [`tests/contracts/tool.json`](../../tests/contracts/tool.json): request 1 emits the `echo`
  tool call in two argument chunks (usage 3/2, finish `tool_calls`), request 2 emits a
  `text_delta` (usage 5/1, finish `stop`). No network is used.

## Run

```sh
cargo run --manifest-path examples/cli/Cargo.toml -- --turn "回显 AxIom"
```

- `--turn <text>` — one-shot mode: submit, print `text.delta` chunks as they arrive, exit 0 on
  the terminal event.
- default (no `--turn`) — interactive REPL: submit each stdin line as a turn; empty line or EOF
  quits.
- `--cancel-after-ms <ms>` — cancels the first turn from a timer while a tool approval is
  pending, deterministically reproducing Ctrl+C mid-approval (CI-friendly; verifies
  `turn.cancelled` and exit 0).
- `--yes` — auto-approve tool calls instead of prompting.

The example is an independent workspace (per the repository examples convention) and never
touches `crates/`, `bindings/`, `include/`, `schema/`, or `tests/`.

See the [embedding guide](../../docs/embedding.md#cli-hosts) for the CLI host patterns and the
[documentation index](../../docs/README.md).
