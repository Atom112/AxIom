# Sanitized SSE fixtures

Hand-built, account-free SSE samples following the public streaming protocol examples:

- `openai_text.sse`, `openai_tool_interleaved.sse`: OpenAI Chat Completions streaming
  (`choices[].delta`, trailing `choices: []` usage chunk, `data: [DONE]`).
- `anthropic_text.sse`, `anthropic_thinking_tool.sse`: Anthropic Messages streaming
  (`message_start`, `content_block_start/delta/stop`, `message_delta`, `message_stop`).
- Variants (`*.truncated.sse`, `openai_malformed.sse`, `openai_error.sse`,
  `anthropic_unclosed.sse`, `anthropic_no_stop_reason.sse`) exercise protocol failures.

All IDs, tokens, signatures, and content are synthetic.
- `openai_image_input.sse`, `anthropic_image_input.sse`: constructed responses for
  requests containing user image parts (synthetic base64 image bytes, unique content).
