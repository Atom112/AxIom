# AxIom Qt example

Minimal Qt6 Core example using `AxiomClient`: it registers a handler, subscribes to a session, streams
events through the Qt event loop, fills a host tool request, and demonstrates cancellation. A handler
blocks on a barrier while a `QTimer` on the main event loop releases it, proving tool work never blocks
the GUI thread.

After the first text turn it also exercises the new host APIs:

- Restore round-trip: `exportMessages`, `unsubscribe`, `deleteSession` (idle), `restoreSession` with
  the preserved `{session_id, profile, messages}` JSON, `listSessionsInfo` membership, then
  `subscribe(session, 0)` again for the next turn.
- Tool progress and per-invocation cancellation: the `slow` host tool has no handler, so its
  `toolRequested` is answered with `toolProgress("working")`; the `tool.progress` event then calls
  `cancelInvocation(session, invocation)`, and the example asserts `tool.progress` precedes the
  cancelled `tool.completed` (`is_error: true`, `error.code === "cancelled"`) before the turn
  continues and completes.

Build with `find_package(AxIom CONFIG REQUIRED COMPONENTS Qt)` (requires Qt6 Core). The executable
exits 0 when all assertions pass (including the existing barrier-tool and turn-cancel checks) and
non-zero on failure.

See the [embedding guide](../../docs/embedding.md) and the [documentation index](../../docs/README.md).
