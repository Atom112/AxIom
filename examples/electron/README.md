# AxIom Electron example

- `main.cjs` loads `axiom-agent-node` only in the main process and owns the runtime, session, bridge script, and tool handlers.
- `preload.cjs` exposes only submit/cancel/subscribe/unsubscribe/rootSession plus a smoke-result hook via `contextBridge`; no runtime handle or credentials reach the renderer.
- The BrowserWindow keeps `sandbox: true`, `contextIsolation: true`, and `nodeIntegration: false`.
- `npm run smoke` launches a hidden window. It passes `--no-sandbox` so Chromium can start in headless/CI environments that cannot use the OS sandbox; the renderer sandbox preference is unchanged.
- Packaged apps must exclude the `.node` file from asar (`asarUnpack`), because native modules cannot be loaded from inside an asar archive.

See the [embedding guide](../../docs/embedding.md) and the [documentation index](../../docs/README.md).
