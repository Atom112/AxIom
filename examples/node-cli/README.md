# AxIom Node CLI example

A headless terminal host proving the npm package alone is enough for a CLI agent — plain
Node ESM, no Electron, no framework, no dependency beyond `@axiom-native/agent`. The runtime
(and its Tokio worker pool) lives in the native addon; `session.events()` is an
`AsyncIterable<Event>` consumed with `for await`.

What it demonstrates:

- **Async-iterable event pump** — `for await (const event of session.events())` with
  `provider_queue_full` yield-and-resend on bridge emits (see the
  [embedding guide](../../docs/embedding.md#node-and-typescript)).
- **Human-in-the-loop tool approval** — `registerHostTool` delivers
  `tool.invocation_requested`; the CLI prints the call, prompts `[y/N]` through
  `node:readline`, and backfills with `runtime.completeTool`. Denial returns a
  `permission_denied` tool result and the turn continues.
- **Ctrl+C cancellation** — the `SIGINT` handler unblocks a pending prompt, calls
  `session.cancel(turnId)`, and the pump exits after `turn.cancelled`. A second Ctrl+C exits
  immediately. `--cancel-after-ms=<n>` reproduces the same path from a timer (CI-friendly).
- **Bridge-scripted model** — `registerProviderBridge` + `providerEmit`/`providerComplete`
  with the exact chunk shapes from
  [`tests/contracts/tool.json`](../../tests/contracts/tool.json): request 1 asks for the
  `echo` tool (two argument chunks, usage 3/2, finish `tool_calls`); request 2 answers with
  a `text_delta` (usage 5/1, finish `stop`). No network, no API key.

## Run

Build the binding package once, then start the example:

```sh
npm --prefix bindings/axiom-napi ci        # or: npm --prefix bindings/axiom-napi install
npm --prefix bindings/axiom-napi run build
npm --prefix examples/node-cli install
npm --prefix examples/node-cli start
```

The example depends on the workspace binding via `file:../../bindings/axiom-napi` and loads
the `.node` addon through the package's own loader (`require('@axiom-native/agent')`), never
by absolute path.

- default — one scripted turn: submit, print `text.delta` chunks, approve the `echo` call on
  stdin, exit 0 on the terminal event. EOF denies the approval.
- `--yes` — auto-approve instead of prompting.
- `-- --cancel-after-ms=<n>` — cancels the turn from a timer while the approval is pending,
  verifies `turn.cancelled`, exits 0 (the `--` separator is npm's; `node main.mjs
  --cancel-after-ms=<n>` runs the file directly).

See the [embedding guide](../../docs/embedding.md#cli-hosts) for the CLI host patterns and
the [documentation index](../../docs/README.md).
