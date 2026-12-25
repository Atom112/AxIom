//! Schema, wire, error, config default, and history validation contract tests.

use axiom_core::config::*;
use axiom_core::error::*;
use axiom_core::event::*;
use axiom_core::model::*;
use axiom_core::*;
use serde_json::{Value, json};

fn validator(schema: &Value) -> jsonschema::Validator {
    jsonschema::validator_for(schema).expect("schema compiles")
}

fn ref_schema(full: &Value, name: &str) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": full["$defs"].clone(),
        "$ref": format!("#/$defs/{name}")
    })
}

#[test]
fn error_code_numeric_mapping_is_bijective() {
    assert_eq!(ErrorCode::ALL.len(), 9);
    let mut numeric = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    for code in ErrorCode::ALL {
        assert!(numeric.insert(code.to_i32()));
        assert!(names.insert(code.as_str()));
        assert_eq!(ErrorCode::from_i32(code.to_i32()), Some(code));
        assert_eq!(ErrorCode::from_code(code.as_str()), Some(code));
        let encoded = serde_json::to_value(code).unwrap();
        assert_eq!(encoded, Value::String(code.as_str().to_owned()));
        assert_eq!(serde_json::from_value::<ErrorCode>(encoded).unwrap(), code);
    }
    for unknown in [0, 1, -10, i32::MAX, i32::MIN] {
        assert_eq!(ErrorCode::from_i32(unknown), None);
    }
    assert_eq!(ErrorCode::from_code("unknown"), None);
    assert!(serde_json::from_str::<ErrorCode>("\"unknown\"").is_err());
    assert_eq!(ErrorCode::InvalidArgument.to_i32(), -1);
    assert_eq!(ErrorCode::InvalidState.to_i32(), -2);
    assert_eq!(ErrorCode::NotFound.to_i32(), -3);
    assert_eq!(ErrorCode::SessionBusy.to_i32(), -4);
    assert_eq!(ErrorCode::ProviderError.to_i32(), -5);
    assert_eq!(ErrorCode::Cancelled.to_i32(), -6);
    assert_eq!(ErrorCode::Internal.to_i32(), -7);
    assert_eq!(ErrorCode::AbiMismatch.to_i32(), -8);
    assert_eq!(ErrorCode::PermissionDenied.to_i32(), -9);
}

#[test]
fn committed_schema_files_match_export() {
    let config_text = std::fs::read_to_string("../../schema/config.v2.json").unwrap();
    let events_text = std::fs::read_to_string("../../schema/events.v2.json").unwrap();
    // The frozen v1 schema files stay packaged for reference and are never regenerated.
    let v1_config = std::fs::read_to_string("../../schema/config.v1.json").unwrap();
    let v1_events = std::fs::read_to_string("../../schema/events.v1.json").unwrap();
    let v1_config: Value = serde_json::from_str(&v1_config).unwrap();
    let v1_events: Value = serde_json::from_str(&v1_events).unwrap();
    assert_eq!(v1_config["$defs"]["image"], json!(false));
    assert_eq!(v1_events["$defs"]["image"], json!(false));
    let mut config_expected =
        serde_json::to_string_pretty(&axiom_core::schema::config_schema()).unwrap();
    config_expected.push('\n');
    let mut events_expected =
        serde_json::to_string_pretty(&axiom_core::schema::events_schema()).unwrap();
    events_expected.push('\n');
    assert_eq!(config_text, config_expected);
    assert_eq!(events_text, events_expected);
}

#[test]
fn config_schema_validates_defaults_and_rejects_bad_configs() {
    let schema = axiom_core::schema::config_schema();
    let v = validator(&schema);
    let default = serde_json::to_value(RuntimeConfig::default()).unwrap();
    assert!(v.is_valid(&default), "default config must validate");
    let parsed: RuntimeConfig = serde_json::from_value(json!({})).unwrap();
    assert_eq!(parsed, RuntimeConfig::default());
    assert_eq!(parsed.event_capacity, 4096);
    assert_eq!(parsed.max_subagent_depth, 3);
    assert_eq!(parsed.max_concurrent_subagents, 4);
    assert_eq!(
        parsed.retry,
        RetryConfig {
            max_retries: 3,
            base_delay_ms: 250,
            max_delay_ms: 8000
        }
    );
    assert!(!parsed.diagnostics);
    assert!(parsed.providers.is_empty());
    assert_eq!(parsed.worker_threads, None);
    let round: RuntimeConfig = serde_json::from_value(default.clone()).unwrap();
    assert_eq!(round, parsed);
    let no_retry: RuntimeConfig =
        serde_json::from_value(json!({"retry":{"max_retries":0}})).unwrap();
    assert_eq!(no_retry.retry.max_retries, 0);

    let bad = |value: Value| -> AxiomError {
        let cfg: std::result::Result<RuntimeConfig, _> = serde_json::from_value(value);
        cfg.expect("parses").validate().unwrap_err()
    };
    assert_eq!(
        bad(json!({"worker_threads":0})).code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        bad(json!({"event_capacity":0})).code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        bad(json!({"max_concurrent_subagents":0})).code,
        ErrorCode::InvalidArgument
    );
    assert!(
        serde_json::from_value::<RuntimeConfig>(
            json!({"providers":[{"id":"a","kind":"gemini","api_key":"k"}]})
        )
        .is_err()
    );

    let dup = RuntimeConfig {
        providers: vec![
            ProviderConfig {
                id: "a".into(),
                kind: ProviderKind::Anthropic,
                api_key: "k".into(),
                base_url: None,
                headers: Default::default(),
                preserve_thinking: None,
            },
            ProviderConfig {
                id: "a".into(),
                kind: ProviderKind::Anthropic,
                api_key: "k".into(),
                base_url: None,
                headers: Default::default(),
                preserve_thinking: None,
            },
        ],
        ..Default::default()
    };
    assert_eq!(dup.validate().unwrap_err().code, ErrorCode::InvalidArgument);

    let mut cfg = RuntimeConfig::default();
    cfg.providers.push(ProviderConfig {
        id: "a".into(),
        kind: ProviderKind::OpenAiCompatible,
        api_key: "k".into(),
        base_url: Some("ftp://x".into()),
        headers: Default::default(),
        preserve_thinking: None,
    });
    assert_eq!(cfg.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("Authorization".into(), "leak".into());
    cfg.providers[0].base_url = None;
    cfg.providers[0].headers = headers;
    assert_eq!(cfg.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    cfg.providers[0].headers.clear();
    cfg.providers[0]
        .headers
        .insert("x-test".into(), "line\nbreak".into());
    assert_eq!(cfg.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    cfg.providers[0].headers.clear();
    cfg.providers[0]
        .headers
        .insert("x-test".into(), "ok".into());
    assert!(cfg.validate().is_ok());

    let mut cfg2 = RuntimeConfig::default();
    cfg2.providers.push(ProviderConfig {
        id: "a".into(),
        kind: ProviderKind::OpenAiCompatible,
        api_key: "secret-key".into(),
        base_url: None,
        headers: Default::default(),
        preserve_thinking: Some(true),
    });
    assert_eq!(
        cfg2.validate().unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let debug = format!("{:?}", cfg2.providers[0]);
    assert!(!debug.contains("secret-key"));
    assert!(debug.contains("<redacted>"));
}

#[test]
fn config_base_url_accepts_https_and_loopback_http_only() {
    let validate = |url: &str| {
        let mut cfg = RuntimeConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "a".into(),
            kind: ProviderKind::OpenAiCompatible,
            api_key: "k".into(),
            base_url: Some(url.into()),
            headers: Default::default(),
            preserve_thinking: None,
        });
        cfg.validate()
    };
    for url in [
        "https://api.example.com/v1",
        "http://127.0.0.1:1234/v1",
        "http://localhost:8080/v1",
        "http://[::1]:8080/v1",
        "http://[::1]/v1",
    ] {
        assert!(validate(url).is_ok(), "{url} should be accepted");
    }
    for url in [
        "http://example.com/v1",
        "http://127.0.0.1.evil.example/v1",
        "http://localhost.evil.example/v1",
        "http://10.0.0.5/v1",
        "http://127.0.0.1@evil.example/v1",
        "ftp://x",
    ] {
        let err = validate(url).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{url}");
    }
}

#[test]
fn profile_defaults_tools_semantics_and_spawn_schema() {
    let p: AgentProfile = serde_json::from_value(json!({"provider_id":"p","model":"m"})).unwrap();
    assert_eq!(p.params, GenerationParams::default());
    assert_eq!(p.system_prompt, "");
    assert!(p.tools.is_none());
    assert_eq!(p.max_iterations, 16);
    assert_eq!(p.tool_concurrency, 1);
    assert_eq!(p.turn_policy, TurnPolicy::Reject);
    let p2: AgentProfile =
        serde_json::from_value(json!({"provider_id":"p","model":"m","tools":[]})).unwrap();
    assert_eq!(p2.tools, Some(vec![]));
    assert_eq!(p2.validate(), Ok(()));

    let mut bad = p.clone();
    bad.max_iterations = 0;
    assert_eq!(bad.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    bad.max_iterations = 1;
    bad.tool_concurrency = 0;
    assert_eq!(bad.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    bad.tool_concurrency = 1;
    bad.params.temperature = Some(-1.0);
    assert_eq!(bad.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    bad.params.temperature = Some(f64::NAN);
    assert_eq!(bad.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    bad.params.temperature = Some(0.0);
    bad.params.max_tokens = Some(0);
    assert_eq!(bad.validate().unwrap_err().code, ErrorCode::InvalidArgument);
    bad.params.max_tokens = Some(1);
    assert_eq!(bad.validate(), Ok(()));
    assert!(
        TurnInput {
            text: " \n\t ".into(),
            images: Vec::new()
        }
        .validate()
        .is_err()
    );
    assert!(
        TurnInput {
            text: "hi".into(),
            images: Vec::new()
        }
        .validate()
        .is_ok()
    );

    let schema = serde_json::to_value(schemars::schema_for!(SpawnArgs)).unwrap();
    let v = validator(&schema);
    assert!(v.is_valid(&json!({"task":"do it"})));
    assert!(
        v.is_valid(&json!({"task":"do it","profile_overrides":{"model":"m2","tools":["echo"]}}))
    );
    assert!(!v.is_valid(&json!({})));
    assert!(serde_json::from_value::<SpawnArgs>(json!({"task":"x","provider":"evil"})).is_err());
    assert!(
        serde_json::from_value::<SpawnArgs>(
            json!({"task":"x","profile_overrides":{"api_key":"evil"}})
        )
        .is_err()
    );
    let args: SpawnArgs = serde_json::from_value(
        json!({"task":"x","profile_overrides":{"system_prompt":"s","model":"m","tools":[]}}),
    )
    .unwrap();
    assert_eq!(args.validate(), Ok(()));
    assert!(
        SpawnArgs {
            task: "  ".into(),
            profile_overrides: None
        }
        .validate()
        .is_err()
    );
}

#[test]
fn turn_input_rejects_text_above_max_size() {
    let oversized = TurnInput {
        text: "a".repeat(MAX_TURN_INPUT_BYTES + 1),
        images: Vec::new(),
    };
    assert_eq!(
        oversized.validate().unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let at_limit = TurnInput {
        text: "a".repeat(MAX_TURN_INPUT_BYTES),
        images: Vec::new(),
    };
    assert_eq!(at_limit.validate(), Ok(()));
}

fn sample_history() -> Vec<Message> {
    let assistant = Message {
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
    };
    let tool_out = ToolOutput::success("x");
    let tool_msg = Message {
        role: Role::Tool,
        content: vec![ContentPart::text(serde_json::to_string(&tool_out).unwrap())],
        tool_calls: vec![],
        tool_call_id: Some("call_1".into()),
        name: None,
        anthropic_blocks: None,
    };
    vec![
        Message::user("hi"),
        assistant,
        tool_msg,
        Message::assistant("done"),
    ]
}

#[test]
fn history_validation_accepts_valid_and_rejects_invalid() {
    assert!(validate_history(&[]).is_ok());
    let valid = sample_history();
    assert!(validate_history(&valid).is_ok());
    let mut with_system = vec![Message::system("sys")];
    with_system.extend(valid.clone());
    assert!(validate_history(&with_system).is_ok());

    let mut h = vec![Message::user("hi"), valid[2].clone()];
    assert_eq!(
        validate_history(&h).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    h = vec![Message::user("hi"), valid[1].clone()];
    assert!(validate_history(&h).is_err());
    h = vec![Message::user("hi"), valid[1].clone(), Message::user("next")];
    assert!(validate_history(&h).is_err());
    let dup = vec![
        Message::user("hi"),
        valid[1].clone(),
        valid[2].clone(),
        valid[2].clone(),
    ];
    assert!(validate_history(&dup).is_err());
    let mut wrong = valid.clone();
    wrong[2].tool_call_id = Some("other".into());
    assert!(validate_history(&wrong).is_err());
    assert!(validate_history(&[Message::assistant("a")]).is_err());
    assert!(validate_history(&[Message::user("u")]).is_err());
    assert!(
        validate_history(&[
            Message::user("u"),
            Message::user("u2"),
            Message::assistant("a")
        ])
        .is_err()
    );
    assert!(
        validate_history(&[
            Message::user("u"),
            Message::assistant("a"),
            Message::system("late")
        ])
        .is_err()
    );
    let mut bad_out = valid.clone();
    bad_out[2].content = vec![ContentPart::text("not json")];
    assert!(validate_history(&bad_out).is_err());
    let mut dup_calls = valid.clone();
    let c = dup_calls[1].tool_calls[0].clone();
    dup_calls[1].tool_calls.push(c);
    assert!(validate_history(&dup_calls).is_err());
    let mut bad_args = valid.clone();
    bad_args[1].tool_calls[0].arguments = json!("str");
    assert!(validate_history(&bad_args).is_err());
    assert!(validate_history(&valid[..3]).is_ok());

    // Empty-content guards: user and assistant messages must carry text; an assistant
    // message with only tool calls (empty text) remains valid (Case: valid[..3] above).
    let empty_user = Message {
        role: Role::User,
        content: vec![],
        tool_calls: vec![],
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    let empty_assistant = Message {
        role: Role::Assistant,
        content: vec![],
        tool_calls: vec![],
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    let err = validate_history(&[empty_user, Message::assistant("a")]).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let err = validate_history(&[Message::user("hi"), empty_assistant]).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let tool_only_assistant = Message {
        role: Role::Assistant,
        content: vec![],
        tool_calls: vec![ToolCall {
            id: "call_9".into(),
            name: "echo".into(),
            arguments: json!({"text":"x"}),
        }],
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    assert!(
        validate_history(&[
            Message::user("hi"),
            tool_only_assistant,
            Message {
                role: Role::Tool,
                content: vec![ContentPart::text(
                    serde_json::to_string(&ToolOutput::success("x")).unwrap()
                )],
                tool_calls: vec![],
                tool_call_id: Some("call_9".into()),
                name: None,
                anthropic_blocks: None,
            },
        ])
        .is_ok()
    );
}

#[test]
fn tool_output_shape_is_mutually_exclusive() {
    let ok = ToolOutput::success(json!({"a":1}));
    ok.validate().unwrap();
    let json_ok = serde_json::to_value(&ok).unwrap();
    assert_eq!(json_ok, json!({"is_error":false,"result":{"a":1}}));
    assert_eq!(serde_json::from_value::<ToolOutput>(json_ok).unwrap(), ok);
    let null_result = ToolOutput::success(Value::Null);
    assert_eq!(
        serde_json::to_value(&null_result).unwrap(),
        json!({"is_error":false,"result":null})
    );
    assert_eq!(
        serde_json::from_value::<ToolOutput>(json!({"is_error":false,"result":null})).unwrap(),
        null_result
    );
    let err = ToolOutput::failure(ErrorCode::InvalidArgument, "bad");
    err.validate().unwrap();
    let json_err = serde_json::to_value(&err).unwrap();
    assert_eq!(
        json_err,
        json!({"is_error":true,"error":{"code":"invalid_argument","message":"bad"}})
    );
    assert_eq!(serde_json::from_value::<ToolOutput>(json_err).unwrap(), err);
    assert!(
        serde_json::from_value::<ToolOutput>(
            json!({"is_error":false,"result":1,"error":{"code":"internal","message":"x"}})
        )
        .is_err()
    );
    assert!(serde_json::from_value::<ToolOutput>(json!({"is_error":true,"result":1})).is_err());
    assert!(serde_json::from_value::<ToolOutput>(json!({"is_error":false})).is_err());
    assert!(
        serde_json::from_value::<ToolOutput>(
            json!({"is_error":true,"error":{"code":"invalid_argument"}})
        )
        .is_err()
    );
    let mut broken = ToolOutput::success(1);
    broken.is_error = true;
    assert!(broken.validate().is_err());

    let full = axiom_core::schema::config_schema();
    let v = validator(&ref_schema(&full, "ToolOutput"));
    assert!(v.is_valid(&json!({"is_error":false,"result":1})));
    assert!(v.is_valid(&json!({"is_error":true,"error":{"code":"cancelled","message":"x"}})));
    assert!(!v.is_valid(&json!({"is_error":true,"result":1})));
}

#[test]
fn content_part_rejects_image_ids_validate_and_stream_chunks_round_trip() {
    let full = axiom_core::schema::config_schema();
    let part = validator(&ref_schema(&full, "ContentPart"));
    assert!(part.is_valid(&json!({"type":"text","text":"hi"})));
    assert!(!part.is_valid(&json!({"type":"image","url":"x"})));
    assert!(serde_json::from_value::<ContentPart>(json!({"type":"image","url":"x"})).is_err());
    assert_eq!(
        serde_json::from_value::<ContentPart>(json!({"type":"text","text":"hi"}))
            .unwrap()
            .as_text(),
        "hi"
    );

    for raw in [0u64, MAX_SAFE_ID + 1, u64::MAX] {
        assert!(serde_json::from_value::<SessionId>(json!(raw)).is_err());
        assert!(serde_json::from_value::<TurnId>(json!(raw)).is_err());
        assert!(serde_json::from_value::<InvocationId>(json!(raw)).is_err());
        assert!(serde_json::from_value::<RequestId>(json!(raw)).is_err());
    }
    for raw in [1u64, 42, MAX_SAFE_ID] {
        assert_eq!(
            serde_json::from_value::<SessionId>(json!(raw))
                .unwrap()
                .get(),
            raw
        );
        assert!(SessionId::new(raw).is_ok());
    }
    assert!(SessionId::new(0).is_err());

    let chunks = [
        StreamChunk::TextDelta { delta: "a".into() },
        StreamChunk::ReasoningDelta { delta: "r".into() },
        StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("c".into()),
            name: Some("n".into()),
            arguments_delta: "{".into(),
        },
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 1,
                output_tokens: 2,
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::ToolCalls,
        },
    ];
    let chunk_schema = axiom_core::schema::config_schema();
    let chunk_validator = validator(&ref_schema(&chunk_schema, "StreamChunk"));
    for chunk in &chunks {
        let value = serde_json::to_value(chunk).unwrap();
        assert!(chunk_validator.is_valid(&value), "{value}");
        assert_eq!(
            &serde_json::from_value::<StreamChunk>(value).unwrap(),
            chunk
        );
    }
    let internal = serde_json::to_value(StreamChunk::AnthropicBlocks(vec![
        json!({"type":"text","text":"x"}),
    ]))
    .unwrap();
    assert_eq!(internal["type"], "anthropic_blocks");
    assert!(!chunk_validator.is_valid(&internal));
    assert!(serde_json::from_value::<StreamChunk>(json!({"type":"bogus"})).is_err());

    let pe = ProviderError::http(429, "slow").with_retry_after_ms(Some(100));
    let pe_json = serde_json::to_value(&pe).unwrap();
    assert_eq!(pe_json["code"], "provider_error");
    assert_eq!(pe_json["status"], 429);
    assert_eq!(pe_json["retry_after_ms"], 100);
    assert_eq!(
        serde_json::from_value::<ProviderError>(pe_json).unwrap(),
        pe
    );
    assert!(
        serde_json::from_value::<ProviderError>(json!({"code":"internal","message":"x"})).is_err()
    );
    assert!(pe.is_retryable());
    assert!(!ProviderError::http(401, "no").is_retryable());
    assert!(ProviderError::network("n").is_retryable());
    assert!(ProviderError::http(503, "s").is_retryable());
}

fn sample_events() -> Vec<Event> {
    let sid = SessionId::new(1).unwrap();
    let tid = TurnId::new(1).unwrap();
    let iid = InvocationId::new(1).unwrap();
    let rid = RequestId::new(1).unwrap();
    let profile = AgentProfile::new("script", "fixture");
    let request = ChatRequest {
        model: "fixture".into(),
        messages: vec![Message::user("hi")],
        tools: vec![ToolSpec {
            name: "echo".into(),
            description: "d".into(),
            parameters: json!({"type":"object"}),
        }],
        params: GenerationParams::default(),
    };
    let assistant = Message::assistant("hi");
    let mut seq = 1u64;
    let mut ev = |turn_id: Option<TurnId>, kind: EventKind| {
        let e = Event::new(seq, sid, turn_id, kind, 123);
        seq += 1;
        e
    };
    vec![
        ev(
            None,
            EventKind::SessionCreated(SessionCreatedData {
                session_id: sid,
                parent_session_id: None,
                profile,
            }),
        ),
        ev(
            Some(tid),
            EventKind::TurnStarted(TurnStartedData { turn_id: tid }),
        ),
        ev(
            Some(tid),
            EventKind::IterationStarted(IterationStartedData {
                turn_id: tid,
                iteration: 1,
            }),
        ),
        ev(
            Some(tid),
            EventKind::TextDelta(DeltaData { delta: "h".into() }),
        ),
        ev(
            Some(tid),
            EventKind::ReasoningDelta(DeltaData { delta: "r".into() }),
        ),
        ev(
            Some(tid),
            EventKind::MessageCompleted(MessageCompletedData {
                message: assistant.clone(),
            }),
        ),
        ev(
            Some(tid),
            EventKind::ToolInvocationRequested(ToolInvocationRequestedData {
                invocation_id: iid,
                tool_call_id: "c".into(),
                tool_name: "echo".into(),
                arguments: json!({}),
            }),
        ),
        ev(
            Some(tid),
            EventKind::ToolProgress(ToolProgressData {
                invocation_id: iid,
                tool_call_id: "c".into(),
                delta: "halfway".into(),
            }),
        ),
        ev(
            Some(tid),
            EventKind::ToolCompleted(ToolCompletedData {
                invocation_id: iid,
                tool_call_id: "c".into(),
                output: ToolOutput::success("ok"),
            }),
        ),
        ev(
            Some(tid),
            EventKind::ProviderRequest(ProviderRequestData {
                request_id: rid,
                provider_id: "script".into(),
                request,
            }),
        ),
        ev(
            Some(tid),
            EventKind::ProviderRetry(ProviderRetryData {
                attempt: 1,
                delay_ms: 5,
                error: ProviderError::http(503, "x"),
            }),
        ),
        ev(
            Some(tid),
            EventKind::TurnCompleted(TurnCompletedData {
                reason: TurnCompletedReason::Complete,
                final_message: assistant,
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
            }),
        ),
        ev(
            Some(tid),
            EventKind::TurnFailed(TurnFailedData {
                error: AxiomError::internal("boom"),
            }),
        ),
        ev(
            Some(tid),
            EventKind::TurnCancelled(TurnCancelledData { turn_id: tid }),
        ),
        ev(
            Some(tid),
            EventKind::SubagentStarted(SubagentStartedData {
                parent_session_id: sid,
                child_session_id: SessionId::new(2).unwrap(),
                invocation_id: iid,
                status: SubagentRunningStatus::Running,
            }),
        ),
        ev(
            Some(tid),
            EventKind::SubagentFinished(SubagentFinishedData {
                parent_session_id: sid,
                child_session_id: SessionId::new(2).unwrap(),
                invocation_id: iid,
                status: SubagentFinishedStatus::Completed,
            }),
        ),
        ev(
            Some(tid),
            EventKind::Diagnostic(DiagnosticData {
                level: DiagnosticLevel::Warn,
                target: "axiom".into(),
                message: "w".into(),
                fields: Default::default(),
            }),
        ),
        ev(
            Some(tid),
            EventKind::HookRequest(HookRequestData {
                hook_id: HookId::new(1).unwrap(),
                request_id: HookRequestId::new(1).unwrap(),
                kind: HookKind::OnToolCall,
                payload: json!({
                    "invocation_id": 1,
                    "tool_call_id": "c",
                    "call": {"id": "c", "name": "echo", "arguments": {"text": "x"}}
                }),
            }),
        ),
    ]
}

#[test]
fn event_schema_validates_every_variant_and_rejects_bad_data() {
    let event_schema = axiom_core::schema::single_event_schema();
    let batch_schema = axiom_core::schema::event_batch_schema();
    let ev_schema = validator(&event_schema);
    let batch_v = validator(&batch_schema);
    let events = sample_events();
    for event in &events {
        let value = serde_json::to_value(event).unwrap();
        assert_eq!(value["schema_version"], SCHEMA_VERSION);
        assert!(value.as_object().unwrap().contains_key("turn_id"));
        assert!(ev_schema.is_valid(&value), "event failed schema: {value}");
        let round: Event = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(&round, event);
        let mut with_extra = value.clone();
        with_extra
            .as_object_mut()
            .unwrap()
            .insert("future_field".into(), json!(true));
        assert!(serde_json::from_value::<Event>(with_extra).is_ok());
    }
    let batch = EventBatch(events.clone());
    let batch_json = serde_json::to_value(&batch).unwrap();
    assert!(batch_v.is_valid(&batch_json));

    let mut missing = serde_json::to_value(&events[0]).unwrap();
    missing.as_object_mut().unwrap().remove("turn_id");
    assert!(serde_json::from_value::<Event>(missing.clone()).is_err());
    assert!(!ev_schema.is_valid(&missing));
    for wrong_version in [1u64, 3u64] {
        let mut bad_ver = serde_json::to_value(&events[0]).unwrap();
        bad_ver["schema_version"] = json!(wrong_version);
        assert!(
            serde_json::from_value::<Event>(bad_ver.clone()).is_err(),
            "schema_version {wrong_version} must be rejected"
        );
        assert!(!ev_schema.is_valid(&bad_ver));
    }
    for (key, bad) in [
        ("seq", json!(0)),
        ("seq", json!(MAX_SAFE_ID + 1)),
        ("session_id", json!(0)),
    ] {
        let mut v = serde_json::to_value(&events[0]).unwrap();
        v[key] = bad;
        assert!(serde_json::from_value::<Event>(v).is_err());
    }
    let mut unknown = serde_json::to_value(&events[0]).unwrap();
    unknown["type"] = json!("future.event");
    assert!(serde_json::from_value::<Event>(unknown).is_err());
    let retry = serde_json::to_value(&events[10]).unwrap();
    let mut bad = retry.clone();
    bad["data"].as_object_mut().unwrap().remove("attempt");
    assert!(serde_json::from_value::<Event>(bad).is_err());
    let completed = serde_json::to_value(&events[8]).unwrap();
    let mut bad_completed = completed.clone();
    bad_completed["data"]["is_error"] = json!(true);
    bad_completed["data"]["error"] = json!({"code":"internal","message":"x"});
    assert!(serde_json::from_value::<Event>(bad_completed.clone()).is_err());
    assert!(!ev_schema.is_valid(&bad_completed));

    assert_eq!(events.len(), 18);
    let events_schema = axiom_core::schema::events_schema();
    assert_eq!(
        events_schema["$defs"]["Event"]["oneOf"]
            .as_array()
            .unwrap()
            .len(),
        18
    );
    assert!(events_schema["$defs"].get("image").is_none());
    assert_eq!(
        events_schema["$defs"]["ContentPart"]["oneOf"][1]["properties"]["type"]["const"],
        json!("image")
    );
    assert_eq!(
        events_schema["$defs"]["Event"]["oneOf"][0]["properties"]["schema_version"]["const"],
        json!(2)
    );
}

#[test]
fn hook_request_roundtrip_and_malformed_payloads() {
    let events_schema = axiom_core::schema::events_schema();
    let hook = json!({
        "schema_version": 2,
        "seq": 1,
        "session_id": 1,
        "turn_id": 1,
        "ts_ms": 0,
        "type": "hook.request",
        "data": {
            "hook_id": 1,
            "request_id": 2,
            "kind": "on_tool_call",
            "payload": {
                "invocation_id": 3,
                "tool_call_id": "call_1",
                "call": {"id": "call_1", "name": "echo", "arguments": {"text": "x"}},
                "approval": {"title": "Echo", "risk": "write"}
            }
        }
    });
    let v = validator(&ref_schema(&events_schema, "Event"));
    assert!(v.is_valid(&hook), "hook.request failed schema: {hook}");
    let parsed: Event = serde_json::from_value(hook.clone()).unwrap();
    assert_eq!(
        parsed.kind,
        EventKind::HookRequest(HookRequestData {
            hook_id: HookId::new(1).unwrap(),
            request_id: HookRequestId::new(2).unwrap(),
            kind: HookKind::OnToolCall,
            payload: hook["data"]["payload"].clone(),
        })
    );
    let round = serde_json::to_value(&parsed).unwrap();
    assert_eq!(round, hook);

    let prompt = json!({
        "hook_id": 1, "request_id": 2, "kind": "prompt_source", "payload": {}
    });
    let prompt_v = validator(&ref_schema(&events_schema, "HookRequestData"));
    assert!(prompt_v.is_valid(&prompt));
    assert!(serde_json::from_value::<HookRequestData>(prompt).is_ok());

    // Unknown payload field, missing required payload key, wrong hook_id type, bad kind.
    for bad in [
        json!({"hook_id": 1, "request_id": 2, "kind": "on_tool_call", "payload": {
            "invocation_id": 3, "tool_call_id": "c",
            "call": {"id": "c", "name": "e", "arguments": {}}, "extra": true
        }}),
        json!({"hook_id": 1, "request_id": 2, "kind": "prompt_source", "payload": {"x": 1}}),
        json!({"hook_id": 0, "request_id": 2, "kind": "prompt_source", "payload": {}}),
        json!({"hook_id": 1, "request_id": 2, "kind": "bogus", "payload": {}}),
    ] {
        assert!(
            !prompt_v.is_valid(&bad),
            "schema accepted bad hook request: {bad}"
        );
    }
    assert!(
        serde_json::from_value::<HookRequestData>(json!({
            "hook_id": 1, "request_id": 2, "kind": "bogus", "payload": {}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<HookRequestData>(json!({
            "hook_id": 1, "request_id": 2, "kind": "prompt_source"
        }))
        .is_err()
    );
}

#[test]
fn hook_config_action_config_and_response_validation() {
    let schema = axiom_core::schema::config_schema();
    let hook_v = validator(&ref_schema(&schema, "HookConfig"));
    let action_v = validator(&ref_schema(&schema, "ActionConfig"));
    let response_v = validator(&ref_schema(&schema, "HookResponse"));

    let prompt = json!({"kind": "prompt_source"});
    assert!(hook_v.is_valid(&prompt));
    let parsed: HookConfig = serde_json::from_value(prompt).unwrap();
    assert_eq!(parsed.kind, HookKind::PromptSource);
    assert!(parsed.approval_policy.is_none());

    let on_tool = json!({"kind": "on_tool_call", "approval_policy": {"auto_allow": ["write"]}});
    assert!(hook_v.is_valid(&on_tool));
    let parsed: HookConfig = serde_json::from_value(on_tool).unwrap();
    assert_eq!(
        parsed.approval_policy.unwrap().auto_allow,
        vec![ActionRiskConfig::Write]
    );
    let default_policy: HookConfig =
        serde_json::from_value(json!({"kind": "on_tool_call", "approval_policy": {}})).unwrap();
    assert_eq!(
        default_policy.approval_policy.unwrap().auto_allow,
        vec![ActionRiskConfig::Read]
    );

    // Unknown fields, approval_policy on a non-on_tool_call kind, unknown kind.
    for bad in [
        json!({"kind": "prompt_source", "extra": 1}),
        json!({"kind": "prompt_source", "approval_policy": {}}),
        json!({"kind": "after_iteration", "approval_policy": {"auto_allow": []}}),
        json!({"kind": "bogus"}),
    ] {
        assert!(
            !hook_v.is_valid(&bad),
            "schema accepted bad HookConfig: {bad}"
        );
        assert!(
            serde_json::from_value::<HookConfig>(bad.clone()).is_err(),
            "serde accepted bad HookConfig: {bad}"
        );
        let _ = bad;
    }
    for kind in ["before_iteration", "after_iteration", "tool_provider"] {
        assert!(hook_v.is_valid(&json!({"kind": kind})));
        assert!(serde_json::from_value::<HookConfig>(json!({"kind": kind})).is_ok());
    }

    let spec = json!({"name": "write_note", "description": "Write note", "parameters": {"type": "object"}});
    let action = json!({"tool": spec, "title": "Write note", "risk": "write"});
    assert!(action_v.is_valid(&action));
    let parsed: ActionConfig = serde_json::from_value(action).unwrap();
    assert_eq!(parsed.display_title(), "Write note");
    let mut blank = serde_json::to_value(&parsed).unwrap();
    blank["title"] = json!("  ");
    let blank: ActionConfig = serde_json::from_value(blank).unwrap();
    assert_eq!(blank.display_title(), "write_note");
    assert!(!action_v.is_valid(&json!({"tool": spec, "title": "T", "risk": "bogus"})));
    assert!(
        serde_json::from_value::<ActionConfig>(json!({
            "tool": spec, "title": "T", "risk": "write", "extra": 1
        }))
        .is_err()
    );

    let ok = json!({"result": {}});
    assert!(response_v.is_valid(&ok));
    assert_eq!(
        serde_json::from_value::<HookResponse>(ok).unwrap(),
        HookResponse::from_result(json!({}))
    );
    let err = json!({"error": {"code": "invalid_argument", "message": "blocked"}});
    assert!(response_v.is_valid(&err));
    assert_eq!(
        serde_json::from_value::<HookResponse>(err)
            .unwrap()
            .error
            .unwrap()
            .code,
        ErrorCode::InvalidArgument
    );
    for bad in [
        json!({}),
        json!({"result": {}, "error": {"code": "internal", "message": "x"}}),
        json!({"result": {}, "extra": 1}),
        json!({"error": {"code": "internal"}}),
        json!([]),
        json!("x"),
    ] {
        assert!(
            !response_v.is_valid(&bad),
            "schema accepted bad HookResponse: {bad}"
        );
        assert!(
            serde_json::from_value::<HookResponse>(bad.clone()).is_err(),
            "serde accepted bad HookResponse: {bad}"
        );
    }
}

#[test]
fn profile_context_budget_round_trip_and_validation() {
    let p: AgentProfile = serde_json::from_value(json!({"provider_id":"p","model":"m"})).unwrap();
    assert!(p.context_budget.is_none());
    let encoded = serde_json::to_value(&p).unwrap();
    assert!(
        encoded.get("context_budget").is_none(),
        "omitted when absent"
    );

    let with_budget: AgentProfile = serde_json::from_value(
        json!({"provider_id":"p","model":"m","context_budget":{"max_input_tokens":128}}),
    )
    .unwrap();
    assert_eq!(
        with_budget.context_budget,
        Some(ContextBudget {
            max_input_tokens: 128
        })
    );
    let encoded = serde_json::to_value(&with_budget).unwrap();
    assert_eq!(encoded["context_budget"], json!({"max_input_tokens": 128}));

    // Within a schema version, additive object fields inside the budget are tolerated.
    let tolerant: AgentProfile = serde_json::from_value(
        json!({"provider_id":"p","model":"m","context_budget":{"max_input_tokens":128,"future":true}}),
    )
    .unwrap();
    assert_eq!(
        tolerant.context_budget,
        Some(ContextBudget {
            max_input_tokens: 128
        })
    );

    let mut zero = with_budget.clone();
    zero.context_budget = Some(ContextBudget {
        max_input_tokens: 0,
    });
    let err = zero.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert_eq!(
        err.message,
        "profile.context_budget.max_input_tokens must be a positive integer"
    );

    let cfg = SessionConfig {
        profile: zero,
        initial_messages: Vec::new(),
    };
    assert_eq!(cfg.validate().unwrap_err().code, ErrorCode::InvalidArgument);

    // A subagent override cannot carry a context budget.
    assert!(
        serde_json::from_value::<SpawnArgs>(
            json!({"task":"x","profile_overrides":{"context_budget":{"max_input_tokens":10}}})
        )
        .is_err()
    );
}

fn b64_for(decoded_len: usize) -> String {
    let full = decoded_len / 3;
    let rem = decoded_len % 3;
    let mut out = String::with_capacity(full * 4 + if rem == 0 { 0 } else { 4 });
    for _ in 0..full {
        out.push_str("AAAA");
    }
    match rem {
        0 => {}
        1 => out.push_str("AA=="),
        _ => out.push_str("AAA="),
    }
    out
}

fn image_source_value(media_type: &str, decoded_len: usize) -> Value {
    json!({"kind":"base64","media_type":media_type,"data": b64_for(decoded_len)})
}

fn image_part_value(media_type: &str, decoded_len: usize) -> Value {
    json!({"type":"image","source": image_source_value(media_type, decoded_len)})
}

fn image_content(media_type: &str, decoded_len: usize) -> ContentPart {
    ContentPart::Image {
        source: ImageSource::Base64 {
            media_type: media_type.into(),
            data: b64_for(decoded_len),
        },
        detail: None,
    }
}

#[test]
fn base64_validation_and_decoded_length_are_non_allocating() {
    assert_eq!(base64_decoded_len("AAAA").unwrap(), 3);
    assert_eq!(base64_decoded_len("AAA=").unwrap(), 2);
    assert_eq!(base64_decoded_len("AA==").unwrap(), 1);
    assert_eq!(base64_decoded_len("QQ==").unwrap(), 1);
    for bad in [
        "",
        "A",
        "AA",
        "AAA",
        "AAAAA",
        "A A=",
        "AA===",
        "AA=A",
        "AB=C",
        "====",
        "data:image/png;base64,AAAA",
        "AAAA\n",
        "!!!!",
        "-_-_",
        "SENTINEL_PAYLOAD",
    ] {
        let err = base64_decoded_len(bad).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{bad:?}");
        assert_eq!(err.message, "image data is not valid base64");
    }
}

#[test]
fn image_content_parts_accept_valid_and_reject_invalid() {
    let full = axiom_core::schema::config_schema();
    let part = validator(&ref_schema(&full, "ContentPart"));
    assert!(full["$defs"].get("image").is_none());
    assert!(full["$defs"].get("ImagePart").is_some());
    assert_eq!(
        full["$defs"]["ContentPart"]["oneOf"][1]["properties"]["type"]["const"],
        json!("image")
    );

    for media_type in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
        let plain = image_part_value(media_type, 3);
        assert!(part.is_valid(&plain), "schema rejected {plain}");
        let with_detail = json!({
            "type":"image",
            "source": image_source_value(media_type, 3),
            "detail": "high"
        });
        assert!(part.is_valid(&with_detail));
        let parsed: ContentPart = serde_json::from_value(with_detail.clone()).unwrap();
        assert!(parsed.validate().is_ok());
        assert_eq!(serde_json::to_value(&parsed).unwrap(), with_detail);
    }
    // Detail is optional and omitted when absent; text parts remain byte-compatible.
    for detail in ["low", "high", "auto"] {
        let v = json!({
            "type":"image",
            "source": image_source_value("image/png", 3),
            "detail": detail
        });
        let parsed: ContentPart = serde_json::from_value(v).unwrap();
        assert!(matches!(
            parsed,
            ContentPart::Image {
                detail: Some(_),
                ..
            }
        ));
        parsed.validate().unwrap();
    }
    let parsed: ContentPart = serde_json::from_value(image_part_value("image/png", 3)).unwrap();
    let encoded = serde_json::to_value(&parsed).unwrap();
    assert!(
        encoded.get("detail").is_none(),
        "detail omitted when absent"
    );
    assert_eq!(parsed.as_text(), "");
    assert!(parsed.is_image());
    assert_eq!(parsed.validate().unwrap(), 3);
    assert_eq!(
        serde_json::to_value(ContentPart::text("hi")).unwrap(),
        json!({"type":"text","text":"hi"})
    );

    // Structure errors rejected by both schema and serde.
    for bad in [
        json!({"type":"image","url":"x"}),
        json!({"type":"image"}),
        json!({"type":"image","source":{"kind":"url","url":"https://example.com/a.png"}}),
        json!({"type":"image","source":{"kind":"base64","media_type":"image/png"}}),
        json!({"type":"image","source":{"kind":"base64","data":"AAAA"}}),
        json!({"type":"image","source":{"media_type":"image/png","data":"AAAA"}}),
        json!({"type":"image","source":{"kind":"base64","media_type":"image/png","data":"AAAA","extra":1}}),
        json!({"type":"image","source":image_source_value("image/png", 3),"extra":1}),
        json!({"type":"image","source":image_source_value("image/png", 3),"detail":"huge"}),
        json!({"type":"image","source":image_source_value("image/png", 3),"text":"x"}),
        json!({"type":"text","text":"hi","detail":"low"}),
        json!({"type":"text","text":"hi","source":image_source_value("image/png", 3)}),
        json!({"type":"text"}),
        json!({"type":"text","text":1}),
        json!({"type":"audio","data":"AAAA"}),
        json!({"type":"image","source":"image/png"}),
    ] {
        assert!(!part.is_valid(&bad), "schema accepted {bad}");
        assert!(
            serde_json::from_value::<ContentPart>(bad.clone()).is_err(),
            "serde accepted {bad}"
        );
    }
    // Unsupported MIME types are rejected by schema and by validation.
    for bad_mime in ["image/bmp", "image/svg+xml", "application/octet-stream"] {
        let bad = json!({
            "type":"image",
            "source":{"kind":"base64","media_type":bad_mime,"data":"AAAA"}
        });
        assert!(!part.is_valid(&bad), "schema accepted {bad}");
        let parsed: ContentPart = serde_json::from_value(bad).unwrap();
        let err = parsed.validate().unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(err.message.contains("media_type"));
    }

    // Base64 invalid data fails validation without echoing the payload.
    for bad_data in [
        "",
        "AAA",
        "A A=",
        "AAAA\n",
        "AB=C",
        "data:image/png;base64,AAAA",
        "!!!!",
    ] {
        let v = json!({
            "type":"image",
            "source":{"kind":"base64","media_type":"image/png","data":bad_data}
        });
        let parsed: ContentPart = serde_json::from_value(v).unwrap();
        let err = parsed.validate().unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(!err.message.contains("!!!!"));
    }
}

#[test]
fn image_parts_are_rejected_outside_user_messages() {
    let image = image_content("image/png", 3);
    for role in [Role::System, Role::Assistant, Role::Tool] {
        let msg = Message {
            role,
            content: vec![ContentPart::text("x"), image.clone()],
            tool_calls: Vec::new(),
            tool_call_id: (role == Role::Tool).then(|| "call_1".to_owned()),
            name: None,
            anthropic_blocks: None,
        };
        let err = msg.validate_shape().unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{role:?}");
    }
    // User messages accept text and/or images.
    let user_image_only = Message {
        role: Role::User,
        content: vec![image.clone()],
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    assert!(user_image_only.validate_shape().is_ok());
    assert!(validate_history(&[user_image_only, Message::assistant("ok")]).is_ok());
    assert!(validate_history(&[Message::user("hi"), Message::assistant("ok")]).is_ok());
}

#[test]
fn image_size_and_count_limits_enforced_at_boundaries() {
    // Per-image limit.
    let at = TurnInput {
        text: String::new(),
        images: vec![ImagePart::new(
            ImageSource::Base64 {
                media_type: "image/png".into(),
                data: b64_for(MAX_IMAGE_BYTES),
            },
            None,
        )],
    };
    assert_eq!(at.validate(), Ok(()));
    let over = TurnInput {
        text: String::new(),
        images: vec![ImagePart::new(
            ImageSource::Base64 {
                media_type: "image/png".into(),
                data: b64_for(MAX_IMAGE_BYTES + 1),
            },
            None,
        )],
    };
    let err = over.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_IMAGE_BYTES"));

    // Per-turn image count.
    let tiny = |n: usize| {
        ImagePart::new(
            ImageSource::Base64 {
                media_type: "image/png".into(),
                data: b64_for(n),
            },
            None,
        )
    };
    let max_count = TurnInput {
        text: String::new(),
        images: (0..MAX_IMAGES_PER_MESSAGE).map(|_| tiny(1)).collect(),
    };
    assert_eq!(max_count.validate(), Ok(()));
    let too_many = TurnInput {
        text: String::new(),
        images: (0..=MAX_IMAGES_PER_MESSAGE).map(|_| tiny(1)).collect(),
    };
    assert_eq!(
        too_many.validate().unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    assert!(
        too_many
            .validate()
            .unwrap_err()
            .message
            .contains("MAX_IMAGES_PER_MESSAGE")
    );

    // Per-message image count and byte total.
    let msg_with = |count: usize, bytes_each: usize| Message {
        role: Role::User,
        content: (0..count)
            .map(|_| image_content("image/png", bytes_each))
            .collect(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    assert!(msg_with(MAX_IMAGES_PER_MESSAGE, 1).validate_shape().is_ok());
    assert!(
        msg_with(MAX_IMAGES_PER_MESSAGE + 1, 1)
            .validate_shape()
            .is_err()
    );

    let per_image = MAX_IMAGE_BYTES;
    let full_message = MAX_MESSAGE_IMAGE_BYTES / per_image;
    assert_eq!(full_message, 4);
    let at_message = msg_with(full_message, per_image);
    assert_eq!(at_message.validate_shape(), Ok(()));
    let mut over_message = at_message;
    over_message.content.push(image_content("image/png", 1));
    let err = over_message.validate_shape().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_MESSAGE_IMAGE_BYTES"));

    // Per-turn image byte total.
    let at_turn = TurnInput {
        text: String::new(),
        images: (0..full_message)
            .map(|_| {
                ImagePart::new(
                    ImageSource::Base64 {
                        media_type: "image/png".into(),
                        data: b64_for(per_image),
                    },
                    None,
                )
            })
            .collect(),
    };
    assert_eq!(at_turn.validate(), Ok(()));
    let mut over_turn = at_turn;
    over_turn.images.push(tiny(1));
    let err = over_turn.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_TURN_IMAGE_BYTES"));
}

#[test]
fn history_image_total_limit_enforced_at_boundaries() {
    fn history(total_bytes: usize) -> Vec<Message> {
        let per_turn = MAX_MESSAGE_IMAGE_BYTES;
        let full_turns = total_bytes / per_turn;
        let remaining = total_bytes % per_turn;
        let mut messages = Vec::new();
        for _ in 0..full_turns {
            messages.push(Message {
                role: Role::User,
                content: (0..4)
                    .map(|_| image_content("image/png", MAX_IMAGE_BYTES))
                    .collect(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
                anthropic_blocks: None,
            });
            messages.push(Message::assistant("ok"));
        }
        if remaining > 0 {
            messages.push(Message {
                role: Role::User,
                content: vec![image_content("image/png", remaining)],
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
                anthropic_blocks: None,
            });
            messages.push(Message::assistant("ok"));
        }
        messages
    }
    let at_limit = history(MAX_HISTORY_IMAGE_BYTES);
    assert_eq!(validate_history(&at_limit), Ok(()));
    drop(at_limit);
    let over_limit = history(MAX_HISTORY_IMAGE_BYTES + 1);
    let err = validate_history(&over_limit).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_IMAGE_BYTES"));
}

#[test]
fn history_size_boundary_is_enforced_with_invalid_argument() {
    let base = vec![Message::user("a"), Message::assistant("ok")];
    let base_len = history_json_len(&base);
    assert!(base_len < MAX_HISTORY_BYTES);
    let fill = MAX_HISTORY_BYTES - base_len + 1;
    let mut user_text = "a".repeat(fill);
    let at_limit = vec![Message::user(user_text.clone()), Message::assistant("ok")];
    assert_eq!(history_json_len(&at_limit), MAX_HISTORY_BYTES);
    assert_eq!(validate_history_bounded(&at_limit), Ok(()));
    drop(at_limit);

    user_text.push('b');
    let over_limit = vec![Message::user(user_text), Message::assistant("ok")];
    assert_eq!(history_json_len(&over_limit), MAX_HISTORY_BYTES + 1);
    let err = validate_history_bounded(&over_limit).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"));
    // validate_history itself remains size-agnostic for internal callers.
    assert_eq!(validate_history(&over_limit), Ok(()));
}

#[test]
fn history_size_counts_nested_tool_calls_and_anthropic_blocks() {
    // Small visible text; the tool-call arguments push the estimate over the limit.
    let big = "a".repeat(MAX_HISTORY_BYTES);
    let tool_history = vec![
        Message::user("hi"),
        Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: vec![ToolCall {
                id: "call_1".into(),
                name: "echo".into(),
                arguments: json!({"x": big}),
            }],
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        },
        Message {
            role: Role::Tool,
            content: vec![ContentPart::text(
                serde_json::to_string(&ToolOutput::success("ok")).unwrap(),
            )],
            tool_calls: vec![],
            tool_call_id: Some("call_1".into()),
            name: None,
            anthropic_blocks: None,
        },
    ];
    assert!(history_json_len(&tool_history) > MAX_HISTORY_BYTES);
    let err = validate_history_bounded(&tool_history).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"));
    assert_eq!(validate_history(&tool_history), Ok(()));
    drop(tool_history);

    // Small visible text; preserved anthropic_blocks push the estimate over the limit.
    let big_block = "b".repeat(MAX_HISTORY_BYTES);
    let block_history = vec![
        Message::user("hi"),
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::text("ok")],
            tool_calls: vec![],
            tool_call_id: None,
            name: None,
            anthropic_blocks: Some(vec![json!({"type": "text", "text": big_block})]),
        },
    ];
    assert!(history_json_len(&block_history) > MAX_HISTORY_BYTES);
    let err = validate_history_bounded(&block_history).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"));
    assert_eq!(validate_history(&block_history), Ok(()));
}

#[test]
fn history_size_counts_image_parts() {
    let five_mib = b64_for(MAX_IMAGE_BYTES);
    let image_message = |data: &str| Message {
        role: Role::User,
        content: (0..4)
            .map(|_| ContentPart::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: data.to_string(),
                },
                detail: Some(ImageDetail::High),
            })
            .collect(),
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    // 2 * 20 MiB decoded images stay within MAX_HISTORY_IMAGE_BYTES (64 MiB decoded), but
    // their base64 text exceeds MAX_HISTORY_BYTES (32 MiB estimated JSON).
    let history = vec![
        image_message(&five_mib),
        Message::assistant("ok"),
        image_message(&five_mib),
        Message::assistant("ok"),
    ];
    assert!(history_json_len(&history) > MAX_HISTORY_BYTES);
    let err = validate_history_bounded(&history).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"));
    assert_eq!(validate_history(&history), Ok(()));
}

#[test]
fn session_config_rejects_oversized_initial_messages() {
    let oversized = SessionConfig {
        profile: AgentProfile::new("p", "m"),
        initial_messages: vec![
            Message::user("a".repeat(MAX_HISTORY_BYTES)),
            Message::assistant("ok"),
        ],
    };
    let err = oversized.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"));

    let small = SessionConfig {
        profile: AgentProfile::new("p", "m"),
        initial_messages: vec![Message::user("hi"), Message::assistant("ok")],
    };
    assert_eq!(small.validate(), Ok(()));
}

#[test]
fn turn_input_image_shapes_schema_and_round_trip() {
    let full = axiom_core::schema::config_schema();
    let input_schema = validator(&ref_schema(&full, "TurnInput"));
    let valid = json!({
        "text": "",
        "images": [image_part_value("image/png", 3)]
    });
    assert!(input_schema.is_valid(&valid));
    let parsed: TurnInput = serde_json::from_value(valid.clone()).unwrap();
    assert_eq!(parsed.images.len(), 1);
    assert_eq!(parsed.validate(), Ok(()));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), valid);

    let text_only: TurnInput = serde_json::from_value(json!({"text":"hi"})).unwrap();
    assert!(text_only.images.is_empty());
    assert_eq!(text_only.validate(), Ok(()));
    let encoded = serde_json::to_value(&text_only).unwrap();
    assert_eq!(encoded, json!({"text":"hi"}), "images omitted when empty");
    assert!(input_schema.is_valid(&json!({"text":"hi"})));

    // Invalid image entries are rejected structurally by schema and serde.
    for bad in [
        json!({"text":"hi","images":[{"type":"text","text":"x"}]}),
        json!({"text":"hi","images":[{"type":"image"}]}),
        json!({"text":"hi","images":[{"type":"image","source":{"kind":"url","url":"https://x"}}]}),
    ] {
        assert!(!input_schema.is_valid(&bad), "schema accepted {bad}");
        assert!(
            serde_json::from_value::<TurnInput>(bad.clone()).is_err(),
            "serde accepted {bad}"
        );
    }
    // Blank text is rejected by validation unless images are present (and schema rejects
    // non-image entries / unsupported MIMEs).
    for bad in [
        json!({"text":""}),
        json!({"text":"  \n"}),
        json!({"text":"","images":[]}),
        json!({"text":"hi","images":[image_part_value("image/bmp", 3)]}),
    ] {
        let parsed: TurnInput = serde_json::from_value(bad.clone()).unwrap();
        assert_eq!(
            parsed.validate().unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{bad}"
        );
    }
    assert!(
        !input_schema.is_valid(&json!({"text":"hi","images":[image_part_value("image/bmp", 3)]}))
    );
    let empty_text_with_image: TurnInput =
        serde_json::from_value(json!({"text":"","images":[{"type":"image","source":{"kind":"base64","media_type":"image/png","data":"AAAA"}}]}))
            .unwrap();
    assert_eq!(empty_text_with_image.validate(), Ok(()));

    // Message round-trip and Debug redaction.
    let sentinel = "U0VOVElORUxfWFla";
    let message = Message {
        role: Role::User,
        content: vec![
            ContentPart::text("look"),
            ContentPart::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: sentinel.into(),
                },
                detail: Some(ImageDetail::Auto),
            },
        ],
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    message.validate_shape().unwrap();
    let encoded = serde_json::to_value(&message).unwrap();
    let decoded: Message = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(decoded, message);
    assert_eq!(encoded["content"][1]["detail"], json!("auto"));
    let debug = format!("{message:?}");
    assert!(!debug.contains(sentinel), "Debug leaked base64: {debug}");
    assert!(debug.contains("<base64"), "Debug must redact: {debug}");
}
