# AxIom Qt example

Minimal Qt6 Core example using `AxiomClient`: it registers a handler, subscribes to a session, streams
events through the Qt event loop, fills a host tool request, and demonstrates cancellation. A handler
blocks on a barrier while a `QTimer` on the main event loop releases it, proving tool work never blocks
the GUI thread. Build with `find_package(AxIom CONFIG REQUIRED COMPONENTS Qt)` (requires Qt6 Core).

See the [embedding guide](../../docs/embedding.md) and the [documentation index](../../docs/README.md).
