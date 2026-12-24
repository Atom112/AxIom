//! Provider streaming protocol tests using local random-port HTTP servers and SSE fixtures.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axiom_core::{
    ChatRequest, ContentPart, FinishReason, GenerationParams, ImageDetail, ImageSource, Message,
    ProviderConfig, ProviderError, ProviderKind, RetryConfig, Role, StreamChunk, ToolCall,
    ToolOutput, ToolSpec, Usage,
};
use axiom_providers::sse::SseDecoder;
use axiom_providers::{Anthropic, OpenAiCompatible, RetryPolicy, build_provider};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const OPENAI_TEXT: &[u8] = include_bytes!("fixtures/openai_text.sse");
const OPENAI_IMAGE_INPUT: &[u8] = include_bytes!("fixtures/openai_image_input.sse");
const ANTHROPIC_IMAGE_INPUT: &[u8] = include_bytes!("fixtures/anthropic_image_input.sse");
const OPENAI_TOOL: &[u8] = include_bytes!("fixtures/openai_tool_interleaved.sse");
const OPENAI_TRUNCATED: &[u8] = include_bytes!("fixtures/openai_truncated.sse");
const OPENAI_MALFORMED: &[u8] = include_bytes!("fixtures/openai_malformed.sse");
const OPENAI_ERROR: &[u8] = include_bytes!("fixtures/openai_error.sse");
const ANTHROPIC_TEXT: &[u8] = include_bytes!("fixtures/anthropic_text.sse");
const ANTHROPIC_THINKING_TOOL: &[u8] = include_bytes!("fixtures/anthropic_thinking_tool.sse");
const ANTHROPIC_UNCLOSED: &[u8] = include_bytes!("fixtures/anthropic_unclosed.sse");
const ANTHROPIC_NO_STOP: &[u8] = include_bytes!("fixtures/anthropic_no_stop_reason.sse");
const ANTHROPIC_TRUNCATED: &[u8] = include_bytes!("fixtures/anthropic_truncated.sse");

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Clone)]
struct ResponseSpec {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    chunk_delay_ms: u64,
    delay_before_headers_ms: u64,
}

impl ResponseSpec {
    fn ok(body: &[u8]) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "text/event-stream".into())],
            chunks: vec![body.to_vec()],
            chunk_delay_ms: 0,
            delay_before_headers_ms: 0,
        }
    }

    fn ok_chunks(body: &[u8], chunk_size: usize) -> Self {
        let mut chunks = Vec::new();
        for piece in body.chunks(chunk_size.max(1)) {
            chunks.push(piece.to_vec());
        }
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "text/event-stream".into())],
            chunks,
            chunk_delay_ms: 0,
            delay_before_headers_ms: 0,
        }
    }

    fn status(status: u16, headers: Vec<(String, String)>) -> Self {
        Self {
            status,
            headers,
            chunks: Vec::new(),
            chunk_delay_ms: 0,
            delay_before_headers_ms: 0,
        }
    }
}

struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_server(responses: Vec<ResponseSpec>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests_clone = requests.clone();
    let task = tokio::spawn(async move {
        loop {
            let spec = {
                let mut q = queue.lock().unwrap();
                q.pop_front()
            };
            let Some(spec) = spec else {
                break;
            };
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let requests = requests_clone.clone();
            if handle_connection(&mut stream, spec, &requests)
                .await
                .is_err()
            {
                // Client cancellation or connection reset is expected in cancellation tests.
            }
            let _ = stream.shutdown().await;
        }
    });
    Server {
        addr,
        requests,
        task,
    }
}

async fn handle_connection(
    stream: &mut tokio::net::TcpStream,
    spec: ResponseSpec,
    requests: &Arc<Mutex<Vec<RecordedRequest>>>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut header_end = None;
    let mut temp = [0u8; 4096];
    while header_end.is_none() {
        let n = stream.read(&mut temp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&temp[..n]);
        header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    }
    let header_end = header_end.unwrap();
    let head = String::from_utf8_lossy(&buf[..header_end - 4]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut temp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&temp[..n]);
    }
    let body_json: Value =
        serde_json::from_slice(&body[..body.len().min(content_length)]).unwrap_or(Value::Null);
    requests.lock().unwrap().push(RecordedRequest {
        method,
        path,
        headers,
        body: body_json,
    });

    if spec.delay_before_headers_ms > 0 {
        tokio::time::sleep(Duration::from_millis(spec.delay_before_headers_ms)).await;
    }
    let reason = match spec.status {
        200 => "OK",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut response = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\n",
        spec.status, reason
    );
    for (k, v) in &spec.headers {
        response.push_str(&format!("{k}: {v}\r\n"));
    }
    response.push_str("\r\n");
    stream.write_all(response.as_bytes()).await?;
    let n_chunks = spec.chunks.len();
    for (i, chunk) in spec.chunks.iter().enumerate() {
        if i > 0 && spec.chunk_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(spec.chunk_delay_ms)).await;
        }
        stream.write_all(chunk).await?;
        stream.flush().await?;
    }
    let _ = n_chunks;
    Ok(())
}

fn openai_config(addr: SocketAddr) -> ProviderConfig {
    let mut headers = BTreeMap::new();
    headers.insert("x-custom".into(), "custom-value".into());
    ProviderConfig {
        id: "openai".into(),
        kind: ProviderKind::OpenAiCompatible,
        api_key: "sk-test-secret-key".into(),
        base_url: Some(format!("http://{addr}/v1")),
        headers,
        preserve_thinking: None,
    }
}

fn anthropic_config(addr: SocketAddr, preserve_thinking: Option<bool>) -> ProviderConfig {
    ProviderConfig {
        id: "anthropic".into(),
        kind: ProviderKind::Anthropic,
        api_key: "ant-test-secret-key".into(),
        base_url: Some(format!("http://{addr}/v1/")),
        headers: Default::default(),
        preserve_thinking,
    }
}

fn chat_request(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![Message::system("system rules"), Message::user("hello")],
        tools: vec![ToolSpec {
            name: "echo".into(),
            description: "Echo".into(),
            parameters: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
        }],
        params: GenerationParams {
            temperature: Some(0.2),
            max_tokens: Some(50),
            extra: serde_json::Map::from_iter([("top_p".to_string(), json!(0.9))]),
        },
    }
}

async fn collect_chunks(
    provider: Arc<dyn axiom_core::Provider>,
    req: ChatRequest,
    cancel: CancellationToken,
) -> Result<Vec<StreamChunk>, ProviderError> {
    let mut stream = provider.stream_chat(req, cancel).await?;
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item?);
    }
    Ok(out)
}

#[test]
fn sse_decoder_byte_splits_crlf_utf8_heartbeats_and_truncation() {
    // Whole vs every-byte split.
    let mut whole = SseDecoder::new();
    let whole_events = whole.push(OPENAI_TEXT).unwrap();
    whole.finish().unwrap();
    assert_eq!(whole_events.len(), 5);
    let mut bytewise = SseDecoder::new();
    let mut split_events = Vec::new();
    for byte in OPENAI_TEXT {
        split_events.extend(bytewise.push(&[*byte]).unwrap());
    }
    bytewise.finish().unwrap();
    assert_eq!(whole_events, split_events);

    // Mixed chunks, CRLF endings, comments, heartbeat and multi-line data, split UTF-8 char.
    let frame = "event: custom\r\n: comment\r\nmulti\r\ndata: line1\r\ndata: 你好\r\n\r\n";
    let bytes = frame.as_bytes();
    let mut dec = SseDecoder::new();
    let mut events = Vec::new();
    // Split blindly through the multi-byte UTF-8 characters.
    for piece in bytes.chunks(3) {
        events.extend(dec.push(piece).unwrap());
    }
    dec.finish().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event.as_deref(), Some("custom"));
    assert_eq!(events[0].data, "line1\n你好");

    // Multiple frames in one chunk and ignored unknown fields.
    let mut dec = SseDecoder::new();
    let events = dec
        .push(b"data: one\n\ndata: two\nid: 7\nretry: 10\n\n")
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].data, "one");
    assert_eq!(events[1].data, "two");

    // Partial trailing frame is an error at EOF.
    let mut dec = SseDecoder::new();
    assert_eq!(dec.push(b"data: partial").unwrap(), Vec::new());
    assert!(dec.finish().is_err());
}

#[test]
fn sse_decoder_mixed_line_endings_whole_and_bytewise() {
    let input = b"data: one\n\r\ndata: two\r\n\ndata: three\n\r\ndata: four\r\rdata: five\r\n\r\n";
    let mut whole = SseDecoder::new();
    let whole_events = whole.push(input);
    whole.finish().unwrap();
    let whole_events = whole_events.unwrap();
    assert_eq!(
        whole_events
            .iter()
            .map(|e| e.data.as_str())
            .collect::<Vec<_>>(),
        vec!["one", "two", "three", "four", "five"]
    );

    let mut bytewise = SseDecoder::new();
    let mut split_events = Vec::new();
    for byte in input {
        split_events.extend(bytewise.push(&[*byte]).unwrap());
    }
    bytewise.finish().unwrap();
    assert_eq!(whole_events, split_events);
}

#[test]
fn sse_decoder_strips_leading_bom_only() {
    let input = b"\xEF\xBB\xBFdata: bom\n\n";
    let mut whole = SseDecoder::new();
    let whole_events = whole.push(input).unwrap();
    whole.finish().unwrap();
    assert_eq!(whole_events.len(), 1);
    assert_eq!(whole_events[0].event, None);
    assert_eq!(whole_events[0].data, "bom");

    let mut bytewise = SseDecoder::new();
    let mut split_events = Vec::new();
    for byte in input {
        split_events.extend(bytewise.push(&[*byte]).unwrap());
    }
    bytewise.finish().unwrap();
    assert_eq!(whole_events, split_events);

    // BOM on a later frame is not stripped; the field name becomes unknown and no event is emitted.
    let mut dec = SseDecoder::new();
    let events = dec
        .push(b"data: first\n\n\xEF\xBB\xBFdata: second\n\n")
        .unwrap();
    dec.finish().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "first");
}

#[test]
fn sse_decoder_rejects_unbounded_frame_and_allows_multiple_frames() {
    let mut dec = SseDecoder::new();
    let err = dec.push(&vec![b'a'; 4 * 1024 * 1024 + 1]).unwrap_err();
    assert!(
        err.to_string().contains("maximum"),
        "unexpected error: {err}"
    );

    let mut dec = SseDecoder::new();
    let events = dec.push(b"data: a\n\ndata: b\n\n").unwrap();
    dec.finish().unwrap();
    assert_eq!(
        events.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"]
    );
}

#[test]
fn sse_decoder_handles_crlf_split_across_chunks() {
    let mut dec = SseDecoder::new();
    let mut events = Vec::new();
    events.extend(dec.push(b"data: x\r").unwrap());
    events.extend(dec.push(b"\n\r").unwrap());
    events.extend(dec.push(b"\n").unwrap());
    dec.finish().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data, "x");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_text_chunking_equivalence_and_request_shape() {
    let server = start_server(vec![
        ResponseSpec::ok(OPENAI_TEXT),
        ResponseSpec::ok_chunks(OPENAI_TEXT, 1),
        ResponseSpec::ok_chunks(OPENAI_TEXT, 7),
    ])
    .await;
    let config = openai_config(server.addr);
    let expected = vec![
        StreamChunk::TextDelta {
            delta: "你好".into(),
        },
        StreamChunk::TextDelta {
            delta: "，世界".into(),
        },
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 5,
                output_tokens: 3,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    ];
    let mut results = Vec::new();
    for _ in 0..3 {
        let provider = build_provider(config.clone()).unwrap();
        let chunks = collect_chunks(provider, chat_request("gpt-test"), CancellationToken::new())
            .await
            .unwrap();
        results.push(chunks);
    }
    assert_eq!(results[0], expected);
    assert_eq!(results[1], expected);
    assert_eq!(results[2], expected);
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-test-secret-key")
    );
    assert_eq!(
        request.headers.get("x-custom").map(String::as_str),
        Some("custom-value")
    );
    assert_eq!(
        request.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    let body = &request.body;
    assert_eq!(body["model"], "gpt-test");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["temperature"], 0.2);
    assert_eq!(body["max_tokens"], 50);
    assert_eq!(body["top_p"], 0.9);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "system rules");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "echo");
    assert!(body.get("api_key").is_none());
    assert!(!body.to_string().contains("sk-test-secret-key"));
    assert!(!request.headers.get("x-custom").unwrap().contains("sk-test"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_interleaved_tools_and_error_classification() {
    let empty_result = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_vec();
    let missing_finish =
        b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\ndata: [DONE]\n\n"
            .to_vec();
    let server = start_server(vec![
        ResponseSpec::ok(OPENAI_TOOL),
        ResponseSpec::status(401, vec![]),
        ResponseSpec::status(429, vec![("Retry-After".into(), "2".into())]),
        ResponseSpec::status(503, vec![]),
        ResponseSpec::ok(OPENAI_MALFORMED),
        ResponseSpec::ok(OPENAI_TRUNCATED),
        ResponseSpec::ok(OPENAI_ERROR),
        ResponseSpec::ok(&empty_result),
        ResponseSpec::ok(&missing_finish),
    ])
    .await;
    let config = openai_config(server.addr);
    let provider = build_provider(config.clone()).unwrap();

    // Interleaved tool calls.
    let chunks = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut calls: BTreeMap<u32, (String, String, String)> = BTreeMap::new();
    let mut tool_delta_count = 0;
    for chunk in &chunks {
        if let StreamChunk::ToolCallDelta {
            index,
            id,
            name,
            arguments_delta,
        } = chunk
        {
            tool_delta_count += 1;
            let entry = calls.entry(*index).or_default();
            if let Some(id) = id {
                entry.0.push_str(id);
            }
            if let Some(name) = name {
                entry.1.push_str(name);
            }
            entry.2.push_str(arguments_delta);
        }
    }
    assert_eq!(tool_delta_count, 4);
    assert_eq!(calls[&0].0, "call_a");
    assert_eq!(calls[&0].1, "echo");
    assert_eq!(calls[&0].2, "{\"text\":\"A\"}");
    assert_eq!(calls[&1].0, "call_b");
    assert_eq!(calls[&1].1, "echo2");
    assert_eq!(calls[&1].2, "{\"text\":\"B\"}");
    assert_eq!(
        chunks[chunks.len() - 2],
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 4,
                output_tokens: 6
            }
        }
    );
    assert_eq!(
        chunks[chunks.len() - 1],
        StreamChunk::Finish {
            reason: FinishReason::ToolCalls
        }
    );

    // 401: non-retryable HTTP error.
    let err = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, Some(401));
    assert!(!err.is_retryable());
    // 429 with Retry-After.
    let err = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, Some(429));
    assert_eq!(err.retry_after_ms, Some(2000));
    assert!(err.is_retryable());
    // 503.
    let err = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, Some(503));
    assert!(err.is_retryable());
    // Errors never include the response body, URL, or headers.
    assert!(!err.message.contains("127.0.0.1"));
    assert!(!err.message.contains("sk-test"));

    // Malformed JSON event.
    let err = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(!err.message.is_empty());
    // Truncated stream without [DONE]: partial chunk yielded first, then error.
    let mut stream = provider
        .stream_chat(chat_request("gpt-test"), CancellationToken::new())
        .await
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(
        first,
        StreamChunk::TextDelta {
            delta: "partial".into()
        }
    );
    assert!(stream.next().await.unwrap().is_err());
    // Error SSE event.
    let err = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(!err.message.is_empty());
    // Empty result still yields usage and finish.
    let chunks = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        chunks,
        vec![
            StreamChunk::Usage {
                usage: Usage {
                    input_tokens: 0,
                    output_tokens: 0
                }
            },
            StreamChunk::Finish {
                reason: FinishReason::Stop
            }
        ]
    );
    // Missing finish_reason before [DONE].
    let err = collect_chunks(
        provider.clone(),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(!err.message.is_empty());

    // Reserved extra field is rejected before any request is sent.
    let before = server.requests.lock().unwrap().len();
    let mut req = chat_request("gpt-test");
    req.params.extra.insert("model".into(), json!("evil"));
    let err = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .err()
        .unwrap();
    assert!(err.message.contains("reserved"));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(server.requests.lock().unwrap().len(), before);
}

fn tool_output_error_text() -> String {
    serde_json::to_string(&ToolOutput::failure(
        axiom_core::ErrorCode::InvalidArgument,
        "bad args",
    ))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_text_request_conversion_and_errors() {
    let server = start_server(vec![
        ResponseSpec::ok(ANTHROPIC_TEXT),
        ResponseSpec::status(401, vec![]),
        ResponseSpec::status(429, vec![("Retry-After".into(), "3".into())]),
        ResponseSpec::ok(ANTHROPIC_UNCLOSED),
        ResponseSpec::ok(ANTHROPIC_NO_STOP),
        ResponseSpec::ok(ANTHROPIC_TRUNCATED),
    ])
    .await;
    let config = anthropic_config(server.addr, None);
    let provider = build_provider(config).unwrap();
    let mut req = chat_request("claude-test");
    req.messages = vec![
        Message::system("sys1"),
        Message::system("sys2"),
        Message::user("hi"),
        Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: vec![ToolCall {
                id: "call_1".into(),
                name: "echo".into(),
                arguments: json!({"text":"x"}),
            }],
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        },
        Message {
            role: Role::Tool,
            content: vec![axiom_core::ContentPart::text(tool_output_error_text())],
            tool_calls: vec![],
            tool_call_id: Some("call_1".into()),
            name: None,
            anthropic_blocks: None,
        },
        Message::user("next"),
    ];
    req.params.max_tokens = None;
    req.params.temperature = Some(0.3);
    req.params.extra =
        serde_json::Map::from_iter([("metadata".to_string(), json!({"user_id":"u1"}))]);
    let chunks = collect_chunks(provider.clone(), req, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        chunks,
        vec![
            StreamChunk::TextDelta {
                delta: "Hello".into()
            },
            StreamChunk::TextDelta {
                delta: ", world".into()
            },
            StreamChunk::Usage {
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 7
                }
            },
            StreamChunk::Finish {
                reason: FinishReason::Stop
            },
        ]
    );
    let requests = server.requests.lock().unwrap().clone();
    let request = &requests[0];
    assert_eq!(request.path, "/v1/messages");
    assert_eq!(
        request.headers.get("x-api-key").map(String::as_str),
        Some("ant-test-secret-key")
    );
    assert_eq!(
        request.headers.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );
    let body = &request.body;
    assert_eq!(body["model"], "claude-test");
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["stream"], true);
    assert_eq!(body["system"], "sys1\n\nsys2");
    assert_eq!(body["temperature"], 0.3);
    assert_eq!(body["metadata"]["user_id"], "u1");
    assert_eq!(body["tools"][0]["name"], "echo");
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["type"], "text");
    assert_eq!(messages[0]["content"][0]["text"], "hi");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "call_1");
    assert_eq!(messages[1]["content"][0]["name"], "echo");
    assert_eq!(messages[1]["content"][0]["input"], json!({"text":"x"}));
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
    assert_eq!(messages[2]["content"][0]["is_error"], true);
    assert_eq!(
        messages[2]["content"][0]["content"],
        tool_output_error_text()
    );
    assert_eq!(messages[2]["content"][1]["type"], "text");
    assert_eq!(messages[2]["content"][1]["text"], "next");
    assert!(!body.to_string().contains("ant-test-secret-key"));

    // Errors: 401/429 classification.
    let err = collect_chunks(
        provider.clone(),
        chat_request("claude-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, Some(401));
    assert!(!err.is_retryable());
    let err = collect_chunks(
        provider.clone(),
        chat_request("claude-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, Some(429));
    assert_eq!(err.retry_after_ms, Some(3000));
    assert!(err.is_retryable());
    // Unclosed tool block before message_stop.
    let err = collect_chunks(
        provider.clone(),
        chat_request("claude-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(!err.message.is_empty());
    // Missing stop reason.
    let err = collect_chunks(
        provider.clone(),
        chat_request("claude-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(!err.message.is_empty());
    // Truncated stream: partial text then error.
    let mut stream = provider
        .stream_chat(chat_request("claude-test"), CancellationToken::new())
        .await
        .unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(
        first,
        StreamChunk::TextDelta {
            delta: "partial".into()
        }
    );
    assert!(stream.next().await.unwrap().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_preserve_thinking_roundtrip_and_guard() {
    let server = start_server(vec![
        ResponseSpec::ok(ANTHROPIC_THINKING_TOOL),
        ResponseSpec::ok(ANTHROPIC_TEXT),
        ResponseSpec::ok(ANTHROPIC_TEXT),
    ])
    .await;
    let preserve = build_provider(anthropic_config(server.addr, Some(true))).unwrap();
    let mut req = chat_request("claude-test");
    req.params.extra = serde_json::Map::from_iter([(
        "thinking".to_string(),
        json!({"type":"enabled","budget_tokens":1024}),
    )]);
    let chunks = collect_chunks(preserve.clone(), req, CancellationToken::new())
        .await
        .unwrap();
    // Extract native blocks.
    let native_blocks = chunks
        .iter()
        .find_map(|c| match c {
            StreamChunk::AnthropicBlocks(blocks) => Some(blocks.clone()),
            _ => None,
        })
        .expect("native blocks emitted when preserve_thinking=true");
    assert_eq!(
        native_blocks,
        vec![
            json!({"type":"thinking","thinking":"think-step","signature":"sig-abc"}),
            json!({"type":"redacted_thinking","data":"opaque-blob"}),
            json!({"type":"text","text":"answer"}),
            json!({"type":"tool_use","id":"toolu_1","name":"echo","input":{"text":"x"}}),
        ]
    );
    assert_eq!(
        chunks,
        vec![
            StreamChunk::ReasoningDelta {
                delta: "think-step".into()
            },
            StreamChunk::TextDelta {
                delta: "answer".into()
            },
            StreamChunk::ToolCallDelta {
                index: 3,
                id: Some("toolu_1".into()),
                name: Some("echo".into()),
                arguments_delta: String::new(),
            },
            StreamChunk::ToolCallDelta {
                index: 3,
                id: None,
                name: None,
                arguments_delta: "{\"text\":\"x\"}".into(),
            },
            StreamChunk::AnthropicBlocks(native_blocks.clone()),
            StreamChunk::Usage {
                usage: Usage {
                    input_tokens: 20,
                    output_tokens: 9
                }
            },
            StreamChunk::Finish {
                reason: FinishReason::ToolCalls
            },
        ]
    );
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[0].body["thinking"]["type"], "enabled");
    }

    // Next request with stored native blocks sends them verbatim, not rebuilt text/tool blocks.
    let assistant = Message {
        role: Role::Assistant,
        content: vec![axiom_core::ContentPart::text("answer")],
        tool_calls: vec![ToolCall {
            id: "toolu_1".into(),
            name: "echo".into(),
            arguments: json!({"text":"x"}),
        }],
        tool_call_id: None,
        name: None,
        anthropic_blocks: Some(native_blocks.clone()),
    };
    let next_req = ChatRequest {
        model: "claude-test".into(),
        messages: vec![Message::user("q"), assistant.clone()],
        tools: vec![],
        params: GenerationParams::default(),
    };
    let _ = collect_chunks(preserve, next_req, CancellationToken::new())
        .await
        .unwrap();
    {
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let messages = requests[1].body["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"], Value::Array(native_blocks.clone()));
    }

    // Without preserve_thinking, thinking requests are rejected before sending.
    let no_preserve = build_provider(anthropic_config(server.addr, None)).unwrap();
    let before = server.requests.lock().unwrap().len();
    let mut req = chat_request("claude-test");
    req.params.extra = serde_json::Map::from_iter([(
        "thinking".to_string(),
        json!({"type":"enabled","budget_tokens":1024}),
    )]);
    let err = no_preserve
        .stream_chat(req, CancellationToken::new())
        .await
        .err()
        .expect("thinking without preserve_thinking must be rejected");
    assert!(err.message.contains("preserve_thinking"));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(server.requests.lock().unwrap().len(), before);

    // Without preserve_thinking, stored anthropic_blocks are ignored and content is rebuilt.
    let rebuilt_req = ChatRequest {
        model: "claude-test".into(),
        messages: vec![Message::user("q"), assistant],
        tools: vec![],
        params: GenerationParams::default(),
    };
    let _ = collect_chunks(no_preserve, rebuilt_req, CancellationToken::new())
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let content = &requests[2].body["messages"][1]["content"];
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "answer");
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["id"], "toolu_1");
    assert!(!content.to_string().contains("signature"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_clients_do_not_follow_redirects() {
    let location = || vec![("Location".into(), "http://127.0.0.1:1/redirected".into())];
    let server = start_server(vec![
        ResponseSpec::status(302, location()),
        ResponseSpec::status(302, location()),
    ])
    .await;

    let openai = build_provider(openai_config(server.addr)).unwrap();
    let err = collect_chunks(openai, chat_request("gpt-test"), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(302));
    assert!(!err.is_retryable());
    assert_eq!(err.message, "provider returned HTTP 302");
    assert!(!err.message.contains("127.0.0.1"));

    let anthropic = build_provider(anthropic_config(server.addr, None)).unwrap();
    let err = collect_chunks(
        anthropic,
        chat_request("claude-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, Some(302));
    assert!(!err.is_retryable());
    assert_eq!(err.message, "provider returned HTTP 302");
    assert!(!err.message.contains("127.0.0.1"));

    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_stops_streaming_and_prevents_requests() {
    let first_frame = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"},\"finish_reason\":null}]}\n\n".to_vec();
    let rest = OPENAI_TEXT.to_vec();
    let mut slow = ResponseSpec::ok(&[]);
    slow.chunks = vec![first_frame, rest];
    slow.chunk_delay_ms = 5000;
    let server = start_server(vec![slow]).await;
    let provider = build_provider(openai_config(server.addr)).unwrap();

    // Already-cancelled token returns immediately and sends no request.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = provider
        .stream_chat(chat_request("gpt-test"), cancel)
        .await
        .err()
        .unwrap();
    assert!(err.message.contains("cancelled"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.requests.lock().unwrap().len(), 0);

    // Cancel mid-stream stops reading promptly.
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream_chat(chat_request("gpt-test"), cancel.clone())
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        first,
        StreamChunk::TextDelta {
            delta: "first".into()
        }
    );
    cancel.cancel();
    let next = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("stream must react to cancellation promptly");
    assert!(matches!(next, Some(Err(_))));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_idle_timeout_fires_and_is_retryable() {
    // Server sends one valid frame, then goes silent: the idle timeout must fire.
    let first_frame = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"},\"finish_reason\":null}]}\n\n".to_vec();
    let mut spec = ResponseSpec::ok(&[]);
    spec.chunks = vec![first_frame, Vec::new()];
    spec.chunk_delay_ms = 5000;
    let server = start_server(vec![spec]).await;
    let provider =
        OpenAiCompatible::with_idle_timeout(openai_config(server.addr), Duration::from_millis(200))
            .unwrap();

    let started = std::time::Instant::now();
    let err = collect_chunks(
        Arc::new(provider),
        chat_request("gpt-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout fired too late"
    );

    assert_eq!(err.network, Some(true));
    assert_eq!(err.status, None);
    assert_eq!(err.message, "stream idle timeout");
    // The timeout error must be classified as retryable (frozen decision #9).
    assert!(err.is_retryable());
    let policy = RetryPolicy::from(RetryConfig::default());
    assert!(policy.delay(&err, 1, 0.5).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_idle_timeout_fires_and_is_retryable() {
    // Server sends message_start, then goes silent: the idle timeout must fire.
    let first_frame =
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n".to_vec();
    let mut spec = ResponseSpec::ok(&[]);
    spec.chunks = vec![first_frame, Vec::new()];
    spec.chunk_delay_ms = 5000;
    let server = start_server(vec![spec]).await;
    let provider = Anthropic::with_idle_timeout(
        anthropic_config(server.addr, None),
        Duration::from_millis(200),
    )
    .unwrap();

    let started = std::time::Instant::now();
    let err = collect_chunks(
        Arc::new(provider),
        chat_request("claude-test"),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout fired too late"
    );

    assert_eq!(err.network, Some(true));
    assert_eq!(err.status, None);
    assert_eq!(err.message, "stream idle timeout");
    assert!(err.is_retryable());
    let policy = RetryPolicy::from(RetryConfig::default());
    assert!(policy.delay(&err, 1, 0.5).is_some());
}

#[test]
fn build_provider_validates_configuration() {
    let mut bad = openai_config("127.0.0.1:1".parse().unwrap());
    bad.base_url = Some("ftp://example.invalid".into());
    assert_eq!(
        build_provider(bad).err().unwrap().code,
        axiom_core::ErrorCode::InvalidArgument
    );
    let mut protected = openai_config("127.0.0.1:1".parse().unwrap());
    protected
        .headers
        .insert("Authorization".into(), "leak".into());
    assert_eq!(
        build_provider(protected).err().unwrap().code,
        axiom_core::ErrorCode::InvalidArgument
    );
    let mut th = anthropic_config("127.0.0.1:1".parse().unwrap(), None);
    th.preserve_thinking = Some(true);
    assert!(build_provider(th).is_ok());
    let mut bad_oai = openai_config("127.0.0.1:1".parse().unwrap());
    bad_oai.preserve_thinking = Some(true);
    assert_eq!(
        build_provider(bad_oai).err().unwrap().code,
        axiom_core::ErrorCode::InvalidArgument
    );
}

const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn image_message(parts: Vec<ContentPart>) -> Message {
    Message {
        role: Role::User,
        content: parts,
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    }
}

fn image_part(media_type: &str, data: &str, detail: Option<ImageDetail>) -> ContentPart {
    ContentPart::Image {
        source: ImageSource::Base64 {
            media_type: media_type.into(),
            data: data.into(),
        },
        detail,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_image_input_request_mapping_and_chunking() {
    let server = start_server(vec![
        ResponseSpec::ok(OPENAI_IMAGE_INPUT),
        ResponseSpec::ok_chunks(OPENAI_IMAGE_INPUT, 1),
        ResponseSpec::ok_chunks(OPENAI_IMAGE_INPUT, 5),
        ResponseSpec::status(400, vec![]),
    ])
    .await;
    let provider = build_provider(openai_config(server.addr)).unwrap();
    let mut req = chat_request("gpt-test");
    req.messages.push(image_message(vec![
        ContentPart::text("describe this"),
        image_part("image/png", TINY_PNG_B64, Some(ImageDetail::Low)),
        image_part("image/webp", "AAAA", None),
    ]));
    let expected_chunks = vec![
        StreamChunk::TextDelta {
            delta: "synthetic".into(),
        },
        StreamChunk::TextDelta {
            delta: " image reply".into(),
        },
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 0,
                output_tokens: 0,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    ];
    for _ in 0..3 {
        let chunks = collect_chunks(
            provider.clone(),
            req.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(chunks, expected_chunks);
    }
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        let body = &request.body;
        // Text-only messages stay plain string content, byte-identical to v1 output.
        assert_eq!(body["messages"][0]["content"], "system rules");
        assert_eq!(body["messages"][1]["content"], "hello");
        assert!(body["messages"][1]["content"].is_string());
        // Image-bearing user message maps to an ordered content array.
        assert_eq!(
            body["messages"][2]["content"],
            json!([
                { "type": "text", "text": "describe this" },
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:image/png;base64,{TINY_PNG_B64}"),
                        "detail": "low"
                    }
                },
                {
                    "type": "image_url",
                    "image_url": { "url": "data:image/webp;base64,AAAA" }
                }
            ])
        );
        assert_eq!(body["messages"][2]["role"], "user");
    }

    // Upstream rejection maps to provider_error and never retries/rewrites as text.
    let err = collect_chunks(provider.clone(), req.clone(), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(400));
    assert_eq!(
        serde_json::to_value(&err).unwrap()["code"],
        json!("provider_error")
    );
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4, "no retry after rejection");
    assert!(
        requests[3].body.to_string().contains("image_url"),
        "rejected request must keep image parts"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_image_input_request_mapping_chunking_and_merge() {
    let server = start_server(vec![
        ResponseSpec::ok(ANTHROPIC_IMAGE_INPUT),
        ResponseSpec::ok(ANTHROPIC_IMAGE_INPUT),
        ResponseSpec::ok_chunks(ANTHROPIC_IMAGE_INPUT, 1),
        ResponseSpec::ok_chunks(ANTHROPIC_IMAGE_INPUT, 5),
        ResponseSpec::status(400, vec![]),
    ])
    .await;
    let provider = build_provider(anthropic_config(server.addr, None)).unwrap();

    // Text-only user message keeps the single text block shape.
    let text_only = chat_request("claude-test");
    collect_chunks(provider.clone(), text_only, CancellationToken::new())
        .await
        .unwrap();
    {
        let requests = server.requests.lock().unwrap().clone();
        let body = &requests[0].body;
        assert_eq!(
            body["messages"],
            json!([{ "role": "user", "content": [{ "type": "text", "text": "hello" }] }])
        );
        assert!(body.to_string().find("detail").is_none());
    }

    let tool_out = |call: &str| Message {
        role: Role::Tool,
        content: vec![ContentPart::text(
            serde_json::to_string(&ToolOutput::success(call)).unwrap(),
        )],
        tool_calls: Vec::new(),
        tool_call_id: Some(call.into()),
        name: None,
        anthropic_blocks: None,
    };
    let mut req = chat_request("claude-test");
    req.messages = vec![
        Message::system("system rules"),
        image_message(vec![
            ContentPart::text("describe this"),
            image_part("image/png", TINY_PNG_B64, Some(ImageDetail::High)),
            image_part("image/jpeg", "AAAA", None),
        ]),
        Message {
            role: Role::Assistant,
            content: Vec::new(),
            tool_calls: vec![
                ToolCall {
                    id: "call_1".into(),
                    name: "echo".into(),
                    arguments: json!({"text":"x"}),
                },
                ToolCall {
                    id: "call_2".into(),
                    name: "echo".into(),
                    arguments: json!({"text":"y"}),
                },
            ],
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        },
        tool_out("call_1"),
        tool_out("call_2"),
    ];
    let expected_chunks = vec![
        StreamChunk::TextDelta {
            delta: "synthetic".into(),
        },
        StreamChunk::TextDelta {
            delta: " image reply".into(),
        },
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 12,
                output_tokens: 4,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    ];
    for _ in 0..3 {
        let chunks = collect_chunks(
            provider.clone(),
            req.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(chunks, expected_chunks);
    }
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    for request in &requests[1..] {
        let body = &request.body;
        assert_eq!(body["system"], "system rules");
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[0]["content"],
            json!([
                { "type": "text", "text": "describe this" },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": TINY_PNG_B64
                    }
                },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/jpeg",
                        "data": "AAAA"
                    }
                }
            ])
        );
        assert!(
            !body.to_string().contains("detail"),
            "anthropic mapping must not emit detail"
        );
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        // Adjacent tool results still merge into one user message.
        assert_eq!(messages[2]["role"], "user");
        let results = messages[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["type"], "tool_result");
        assert_eq!(results[0]["tool_use_id"], "call_1");
        assert_eq!(results[1]["tool_use_id"], "call_2");
    }

    // Rejection maps to provider_error without retrying as text.
    let err = collect_chunks(provider.clone(), req.clone(), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(400));
    assert_eq!(
        serde_json::to_value(&err).unwrap()["code"],
        json!("provider_error")
    );
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5, "no retry after rejection");
    assert!(requests[4].body.to_string().contains("\"type\":\"image\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_preserve_thinking_does_not_alter_user_image_mapping() {
    let server = start_server(vec![
        ResponseSpec::ok(ANTHROPIC_IMAGE_INPUT),
        ResponseSpec::ok(ANTHROPIC_IMAGE_INPUT),
    ])
    .await;
    let blocks = vec![
        json!({"type":"thinking","thinking":"plan","signature":"sig"}),
        json!({"type":"text","text":"done"}),
    ];
    let req = ChatRequest {
        model: "claude-test".into(),
        messages: vec![
            Message::system("system rules"),
            image_message(vec![
                ContentPart::text("look"),
                image_part("image/png", TINY_PNG_B64, Some(ImageDetail::Auto)),
            ]),
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::text("done")],
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
                anthropic_blocks: Some(blocks.clone()),
            },
            Message::user("next"),
        ],
        tools: Vec::new(),
        params: GenerationParams::default(),
    };
    let preserve = build_provider(anthropic_config(server.addr, Some(true))).unwrap();
    let plain = build_provider(anthropic_config(server.addr, None)).unwrap();
    for provider in [preserve, plain] {
        collect_chunks(provider, req.clone(), CancellationToken::new())
            .await
            .unwrap();
    }
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    // User image mapping is identical with and without preserve_thinking.
    assert_eq!(
        requests[0].body["messages"][0],
        requests[1].body["messages"][0]
    );
    assert_eq!(
        requests[0].body["messages"][0]["content"][1]["type"],
        "image"
    );
    // preserve_thinking=true re-sends stored anthropic_blocks unchanged.
    assert_eq!(
        requests[0].body["messages"][1]["content"],
        Value::Array(blocks.clone())
    );
    // preserve_thinking=false rebuilds assistant blocks from text.
    assert_eq!(
        requests[1].body["messages"][1]["content"],
        json!([{ "type": "text", "text": "done" }])
    );
}
