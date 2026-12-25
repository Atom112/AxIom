'use strict';
// Shared Node test helpers. CommonJS: the test files and package.json have no
// ESM "type" field, so require() is the module system here.

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// AGENTS.md §2.4: a full provider bridge queue returns invalid_state
// 'provider_queue_full'; the host yields and resends the SAME chunk.
async function emitWithRetry(runtime, requestId, chunk) {
  for (;;) {
    try {
      await runtime.providerEmit(requestId, chunk);
      return;
    } catch (err) {
      if (err && err.message === 'provider_queue_full') {
        await sleep(1);
        continue;
      }
      throw err;
    }
  }
}

module.exports = { sleep, emitWithRetry };
