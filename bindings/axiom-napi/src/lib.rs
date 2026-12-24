//! Node/Electron bindings for AxIom. Directly links `axiom-runtime` and exposes typed
//! N-API classes/functions; JSON values cross as native JS values via napi-rs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::config::{ActionConfig, BridgeConfig, HookConfig, RuntimeConfig, SessionConfig};
use axiom_core::{
    AgentProfile, AxiomError, ErrorCode, HookId, HookRequestId, HookResponse, InvocationId,
    MAX_SAFE_ID, Message, ProviderError, RequestId, SessionId, StreamChunk, Tool, ToolContext,
    ToolOutput, ToolSpec, TurnId, TurnInput,
};
use axiom_runtime::{EventStream, Runtime};
use napi::bindgen_prelude::{Either, JsFunction, Result as NapiResult, spawn};
use napi::threadsafe_function::{
    ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{CallContext, Env, JsUnknown};
use napi_derive::napi;
use serde_json::{Value as JsonValue, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_util::sync::CancellationToken;

type CoreResult<T> = std::result::Result<T, AxiomError>;

fn js_error(env: &Env, error: AxiomError) -> napi::Error {
    let _ = env;
    let payload = serde_json::to_string(&error).unwrap_or_else(|_| {
        "{\"code\":\"internal\",\"message\":\"serialization failure\"}".to_owned()
    });
    napi::Error::new(
        napi::Status::GenericFailure,
        format!("AXIOM_ERROR_JSON:{payload}"),
    )
}

fn map_err<T>(env: &Env, result: CoreResult<T>) -> NapiResult<T> {
    result.map_err(|e| js_error(env, e))
}

fn safe_id(value: f64, what: &str) -> CoreResult<u64> {
    if !value.is_finite() || value.fract() != 0.0 || value < 1.0 || value > MAX_SAFE_ID as f64 {
        return Err(AxiomError::invalid_argument(format!(
            "{what} must be a safe positive integer number"
        )));
    }
    Ok(value as u64)
}

fn id_number(value: u64) -> f64 {
    value as f64
}

fn parse_into<T: serde::de::DeserializeOwned>(value: JsonValue, what: &str) -> CoreResult<T> {
    serde_json::from_value(value)
        .map_err(|e| AxiomError::invalid_argument(format!("invalid {what}: {e}")))
}

fn parse_out<T: serde::Serialize>(value: &T) -> CoreResult<JsonValue> {
    serde_json::to_value(value).map_err(|_| AxiomError::internal("failed to serialize JSON"))
}

struct NativeStream {
    stream: Arc<AsyncMutex<Option<EventStream>>>,
    cancel: CancellationToken,
    closed: AtomicBool,
    in_flight: AtomicBool,
    idle: (Mutex<()>, Condvar),
}

impl NativeStream {
    fn new(stream: EventStream) -> Arc<Self> {
        Arc::new(Self {
            stream: Arc::new(AsyncMutex::new(Some(stream))),
            cancel: CancellationToken::new(),
            closed: AtomicBool::new(false),
            in_flight: AtomicBool::new(false),
            idle: (Mutex::new(()), Condvar::new()),
        })
    }

    /// Synchronously releases the consumer cursor so an awaited iterator return can immediately
    /// resubscribe, while waking any in-flight pull through the cancellation token.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        while self.in_flight.load(Ordering::SeqCst) {
            let guard = self.idle.0.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.idle.1.wait_timeout(guard, Duration::from_millis(10));
        }
        let mut guard = self.stream.blocking_lock();
        guard.take();
    }
}

struct JsTool {
    spec: ToolSpec,
    tsfn: ThreadsafeFunction<ToolDispatch>,
}

struct ToolDispatch {
    args: JsonValue,
    ctx: JsonValue,
    reply: oneshot::Sender<std::result::Result<JsonValue, String>>,
}

fn sanitize_message(message: impl Into<String>) -> String {
    let message = message.into().replace('\0', " ");
    if message.len() > 300 {
        let mut end = 300;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message[..end].to_owned()
    } else {
        message
    }
}

#[async_trait]
impl Tool for JsTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(
        &self,
        args: JsonValue,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        let (tx, rx) = oneshot::channel();
        let ctx = json!({
            "session_id": ctx.session_id.get(),
            "turn_id": ctx.turn_id.get(),
            "invocation_id": ctx.invocation_id.get(),
            "tool_call_id": ctx.tool_call_id,
        });
        let status = self.tsfn.call(
            Ok(ToolDispatch {
                args,
                ctx,
                reply: tx,
            }),
            ThreadsafeFunctionCallMode::NonBlocking,
        );
        if status != napi::Status::Ok {
            return Ok(ToolOutput::failure(
                ErrorCode::InvalidState,
                "tool handler queue is full",
            ));
        }
        match rx.await {
            Ok(Ok(value)) => Ok(ToolOutput::success(value)),
            Ok(Err(message)) => Ok(ToolOutput::failure(
                ErrorCode::Internal,
                sanitize_message(message),
            )),
            Err(_) => Ok(ToolOutput::failure(
                ErrorCode::Internal,
                "tool handler did not respond",
            )),
        }
    }
}

#[napi]
pub struct NativeRuntime {
    runtime: Runtime,
    streams: Mutex<HashMap<u64, Arc<NativeStream>>>,
    next_stream: AtomicU64,
    js_tools: Mutex<Vec<String>>,
    shutting_down: AtomicBool,
}

#[napi(js_name = "createNativeRuntime")]
pub fn create_native_runtime(env: Env, config: JsonValue) -> NapiResult<NativeRuntime> {
    let config: RuntimeConfig = map_err(&env, parse_into(config, "runtime config"))?;
    let runtime = map_err(&env, Runtime::new(config))?;
    Ok(NativeRuntime {
        runtime,
        streams: Mutex::new(HashMap::new()),
        next_stream: AtomicU64::new(0),
        js_tools: Mutex::new(Vec::new()),
        shutting_down: AtomicBool::new(false),
    })
}

#[napi]
impl NativeRuntime {
    #[napi]
    pub fn create_session(&self, env: Env, config: JsonValue) -> NapiResult<f64> {
        let config: SessionConfig = map_err(&env, parse_into(config, "session config"))?;
        let id = map_err(&env, self.runtime.create_session(config))?;
        Ok(id_number(id.get()))
    }

    #[napi]
    pub fn list_sessions(&self, _env: Env) -> NapiResult<Vec<f64>> {
        Ok(self
            .runtime
            .list_sessions()
            .into_iter()
            .map(|id| id_number(id.get()))
            .collect())
    }

    #[napi]
    pub fn restore_session(&self, env: Env, restore: JsonValue) -> NapiResult<f64> {
        #[derive(serde::Deserialize)]
        struct RestoreSessionJson {
            session_id: u64,
            profile: AgentProfile,
            messages: Vec<Message>,
        }
        let restore: RestoreSessionJson = map_err(&env, parse_into(restore, "session restore"))?;
        let id = map_err(&env, SessionId::new(restore.session_id))?;
        let id = map_err(
            &env,
            self.runtime
                .import_session(id, restore.profile, restore.messages),
        )?;
        Ok(id_number(id.get()))
    }

    #[napi]
    pub fn list_session_infos(&self, env: Env) -> NapiResult<JsonValue> {
        let mut infos = Vec::new();
        for id in self.runtime.list_sessions() {
            let session = map_err(&env, self.runtime.session(id))?;
            infos.push(json!({
                "session_id": id.get(),
                "profile": session.profile(),
            }));
        }
        map_err(&env, parse_out(&infos))
    }

    #[napi]
    pub fn delete_session(&self, env: Env, session_id: f64) -> NapiResult<()> {
        let id = map_err(&env, safe_id(session_id, "session_id"))?;
        let id = map_err(&env, SessionId::new(id))?;
        map_err(&env, self.runtime.delete_session(id))
    }

    #[napi]
    pub fn submit(&self, env: Env, session_id: f64, input: JsonValue) -> NapiResult<f64> {
        let session_id = map_err(&env, safe_id(session_id, "session_id"))?;
        let session_id = map_err(&env, SessionId::new(session_id))?;
        let input: TurnInput = map_err(&env, parse_into(input, "turn input"))?;
        let session = map_err(&env, self.runtime.session(session_id))?;
        let turn = map_err(&env, session.submit(input))?;
        Ok(id_number(turn.get()))
    }

    #[napi]
    pub fn cancel(&self, env: Env, session_id: f64, turn_id: f64) -> NapiResult<()> {
        let session_id = map_err(&env, safe_id(session_id, "session_id"))?;
        let session_id = map_err(&env, SessionId::new(session_id))?;
        let turn_id = map_err(&env, safe_id(turn_id, "turn_id"))?;
        let turn_id = map_err(&env, TurnId::new(turn_id))?;
        let session = map_err(&env, self.runtime.session(session_id))?;
        map_err(&env, session.cancel(turn_id))
    }

    #[napi]
    pub fn cancel_invocation(
        &self,
        env: Env,
        session_id: f64,
        invocation_id: f64,
    ) -> NapiResult<()> {
        let session_id = map_err(&env, safe_id(session_id, "session_id"))?;
        let session_id = map_err(&env, SessionId::new(session_id))?;
        let invocation_id = map_err(&env, safe_id(invocation_id, "invocation_id"))?;
        let invocation_id = map_err(&env, InvocationId::new(invocation_id))?;
        let session = map_err(&env, self.runtime.session(session_id))?;
        map_err(&env, session.cancel_invocation(invocation_id))
    }

    #[napi]
    pub fn export_messages(&self, env: Env, session_id: f64) -> NapiResult<JsonValue> {
        let session_id = map_err(&env, safe_id(session_id, "session_id"))?;
        let session_id = map_err(&env, SessionId::new(session_id))?;
        let session = map_err(&env, self.runtime.session(session_id))?;
        map_err(&env, parse_out(&session.export_messages()))
    }

    #[napi]
    pub fn set_session_context(
        &self,
        env: Env,
        session_id: f64,
        context: Option<String>,
    ) -> NapiResult<()> {
        let raw = map_err(&env, safe_id(session_id, "session_id"))?;
        let sid = map_err(&env, SessionId::new(raw))?;
        let session = map_err(&env, self.runtime.session(sid))?;
        map_err(&env, session.set_context(context))
    }

    #[napi]
    pub fn subscribe(&self, env: Env, session_id: f64, after_seq: Option<f64>) -> NapiResult<f64> {
        let session_id = map_err(&env, safe_id(session_id, "session_id"))?;
        let session_id = map_err(&env, SessionId::new(session_id))?;
        let after_seq = match after_seq {
            None => 0,
            Some(value) => {
                if !value.is_finite()
                    || value.fract() != 0.0
                    || value < 0.0
                    || value > MAX_SAFE_ID as f64
                {
                    return Err(js_error(
                        &env,
                        AxiomError::invalid_argument(
                            "after_seq must be a safe non-negative integer",
                        ),
                    ));
                }
                value as u64
            }
        };
        let session = map_err(&env, self.runtime.session(session_id))?;
        let stream = map_err(&env, session.subscribe(after_seq))?;
        let key = self.next_stream.fetch_add(1, Ordering::SeqCst) + 1;
        self.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, NativeStream::new(stream));
        Ok(key as f64)
    }

    #[napi]
    pub fn next_stream_batch(
        &self,
        env: Env,
        stream_key: f64,
        callback: JsFunction,
    ) -> NapiResult<()> {
        let key = map_err(&env, safe_id(stream_key, "stream_key"))?;
        let stream = {
            let map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        let Some(stream) = stream else {
            let error = if self.shutting_down.load(Ordering::SeqCst) {
                AxiomError::invalid_state("runtime is shut down")
            } else {
                AxiomError::not_found("event stream not found")
            };
            return Err(js_error(&env, error));
        };
        if stream.in_flight.swap(true, Ordering::SeqCst) {
            return Err(js_error(
                &env,
                AxiomError::invalid_state("event stream already has a next in flight"),
            ));
        }
        let tsfn = match env.create_threadsafe_function(
            &callback,
            1,
            |ctx: ThreadSafeCallContext<(Option<String>, Option<JsonValue>)>| {
                let (error_json, batch) = ctx.value;
                Ok::<Vec<Either<JsUnknown, JsonValue>>, napi::Error>(vec![
                    Either::A(match error_json {
                        Some(json) => ctx.env.create_string(&json)?.into_unknown(),
                        None => ctx.env.get_null()?.into_unknown(),
                    }),
                    Either::B(match batch {
                        Some(value) => value,
                        None => JsonValue::Null,
                    }),
                ])
            },
        ) {
            Ok(tsfn) => tsfn,
            Err(err) => {
                stream.in_flight.store(false, Ordering::SeqCst);
                return Err(err);
            }
        };
        spawn(async move {
            let mut guard = stream.stream.lock().await;
            let result: CoreResult<Vec<JsonValue>> = if stream.closed.load(Ordering::SeqCst) {
                guard.take();
                Err(AxiomError::invalid_state("event stream is closed"))
            } else if let Some(event_stream) = guard.as_mut() {
                tokio::select! {
                    biased;
                    _ = stream.cancel.cancelled() => Err(AxiomError::invalid_state("event stream is closed")),
                    batch = event_stream.next_batch() => match batch {
                        Ok(events) => {
                            events.iter().map(|e| parse_out(&**e)).collect::<CoreResult<Vec<_>>>()
                        }
                        Err(e) => Err(e),
                    }
                }
            } else {
                Err(AxiomError::invalid_state("event stream is closed"))
            };
            if stream.closed.load(Ordering::SeqCst) {
                guard.take();
            }
            drop(guard);
            stream.in_flight.store(false, Ordering::SeqCst);
            stream.idle.1.notify_all();
            let (error_json, batch_json) = match result {
                Ok(events) => (None, Some(JsonValue::Array(events))),
                Err(e) => (
                    Some(serde_json::to_string(&e).unwrap_or_else(|_| {
                        "{\"code\":\"internal\",\"message\":\"error\"}".to_owned()
                    })),
                    None,
                ),
            };
            match tsfn.call(
                Ok((error_json, batch_json)),
                ThreadsafeFunctionCallMode::NonBlocking,
            ) {
                napi::Status::Ok => {}
                _ => {
                    // Delivery failed (JS teardown or full queue). The batch is already
                    // consumed; surface a visible terminal condition instead of dropping
                    // it silently.
                    stream.closed.store(true, Ordering::SeqCst);
                    stream.cancel.cancel();
                }
            }
        });
        Ok(())
    }

    #[napi]
    pub fn close_stream(&self, env: Env, stream_key: f64) -> NapiResult<()> {
        let key = map_err(&env, safe_id(stream_key, "stream_key"))?;
        let stream = {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&key)
        };
        if let Some(stream) = stream {
            stream.close();
            Ok(())
        } else {
            Ok(())
        }
    }

    #[napi]
    pub fn register_tool(&self, env: Env, spec: JsonValue, handler: JsFunction) -> NapiResult<()> {
        let spec: ToolSpec = map_err(&env, parse_into(spec, "tool spec"))?;
        let tool_name = spec.name.clone();
        let tsfn = env
            .create_threadsafe_function(
                &handler,
                64,
                |ctx: ThreadSafeCallContext<ToolDispatch>| -> NapiResult<Vec<Either<JsUnknown, JsonValue>>> {
                    let reply = Mutex::new(Some(ctx.value.reply));
                    let done = ctx.env.create_function_from_closure(
                        "axiomToolDone",
                        move |call: CallContext| -> NapiResult<JsUnknown> {
                            let is_error: bool = call.get(0).unwrap_or(true);
                            let payload: JsonValue = call.get(1).unwrap_or(JsonValue::Null);
                            let sender = reply.lock().unwrap_or_else(|e| e.into_inner()).take();
                            if let Some(sender) = sender {
                                if is_error {
                                    let message = match payload {
                                        JsonValue::String(s) => sanitize_message(s),
                                        _ => "tool handler failed".to_owned(),
                                    };
                                    let _ = sender.send(Err(message));
                                } else {
                                    let _ = sender.send(Ok(payload));
                                }
                            }
                            Ok(call.env.get_undefined()?.into_unknown())
                        },
                    )?;
                    Ok(vec![
                        Either::A(done.into_unknown()),
                        Either::B(ctx.value.args),
                        Either::B(ctx.value.ctx),
                    ])
                },
            )
            .map_err(|e| js_error(&env, AxiomError::internal(e.reason)))?;
        let tool = Arc::new(JsTool { spec, tsfn });
        map_err(&env, self.runtime.register_tool(tool))?;
        self.js_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tool_name);
        Ok(())
    }

    #[napi]
    pub fn register_host_tool(&self, env: Env, spec: JsonValue) -> NapiResult<()> {
        let spec: ToolSpec = map_err(&env, parse_into(spec, "tool spec"))?;
        map_err(&env, self.runtime.register_host_tool(spec))
    }

    #[napi]
    pub fn unregister_tool(&self, env: Env, name: String) -> NapiResult<()> {
        map_err(&env, self.runtime.unregister_tool(&name))
    }

    #[napi]
    pub fn register_provider_bridge(&self, env: Env, config: JsonValue) -> NapiResult<()> {
        let config: BridgeConfig = map_err(&env, parse_into(config, "bridge config"))?;
        map_err(&env, self.runtime.register_provider_bridge(config))
    }

    #[napi]
    pub fn register_hook(&self, env: Env, config: JsonValue) -> NapiResult<f64> {
        let config: HookConfig = map_err(&env, parse_into(config, "hook config"))?;
        let id = map_err(&env, self.runtime.register_host_hook(config))?;
        Ok(id_number(id.get()))
    }

    #[napi]
    pub fn unregister_hook(&self, env: Env, hook_id: f64) -> NapiResult<()> {
        let raw = map_err(&env, safe_id(hook_id, "hook_id"))?;
        let id = map_err(&env, HookId::new(raw))?;
        map_err(&env, self.runtime.unregister_host_hook(id))
    }

    #[napi]
    pub fn hook_respond(&self, env: Env, request_id: f64, response: JsonValue) -> NapiResult<()> {
        let raw = map_err(&env, safe_id(request_id, "request_id"))?;
        let id = map_err(&env, HookRequestId::new(raw))?;
        let response: HookResponse = map_err(&env, parse_into(response, "HookResponse"))?;
        map_err(&env, self.runtime.hook_respond(id, response))
    }

    #[napi]
    pub fn action_register(&self, env: Env, config: JsonValue) -> NapiResult<()> {
        let config: ActionConfig = map_err(&env, parse_into(config, "action config"))?;
        map_err(&env, self.runtime.register_action(config))
    }

    #[napi]
    pub fn action_unregister(&self, env: Env, name: String) -> NapiResult<()> {
        map_err(&env, self.runtime.unregister_action(&name))
    }

    #[napi]
    pub fn provider_emit(&self, env: Env, request_id: f64, chunk: JsonValue) -> NapiResult<()> {
        let id = map_err(&env, safe_id(request_id, "request_id"))?;
        let id = map_err(&env, RequestId::new(id))?;
        let chunk: StreamChunk = map_err(&env, parse_into(chunk, "StreamChunk"))?;
        map_err(&env, self.runtime.provider_emit(id, chunk))
    }

    #[napi]
    pub fn provider_complete(
        &self,
        env: Env,
        request_id: f64,
        error: Option<JsonValue>,
    ) -> NapiResult<()> {
        let id = map_err(&env, safe_id(request_id, "request_id"))?;
        let id = map_err(&env, RequestId::new(id))?;
        let error = match error {
            None | Some(JsonValue::Null) => None,
            Some(value) => Some(map_err(
                &env,
                parse_into::<ProviderError>(value, "ProviderError"),
            )?),
        };
        map_err(&env, self.runtime.provider_complete(id, error))
    }

    #[napi]
    pub fn complete_tool(&self, env: Env, invocation_id: f64, output: JsonValue) -> NapiResult<()> {
        let id = map_err(&env, safe_id(invocation_id, "invocation_id"))?;
        let id = map_err(&env, InvocationId::new(id))?;
        let output: ToolOutput = map_err(&env, parse_into(output, "ToolOutput"))?;
        map_err(&env, self.runtime.complete_tool(id, output))
    }

    #[napi]
    pub fn tool_progress(&self, env: Env, invocation_id: f64, delta: String) -> NapiResult<()> {
        let id = map_err(&env, safe_id(invocation_id, "invocation_id"))?;
        let id = map_err(&env, InvocationId::new(id))?;
        map_err(&env, self.runtime.tool_progress(id, &delta))
    }

    #[napi]
    pub fn shutdown(&self, env: Env) -> NapiResult<()> {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.release_js_tools();
        self.close_all_streams();
        map_err(&env, self.runtime.shutdown())
    }

    fn release_js_tools(&self) {
        let names = std::mem::take(&mut *self.js_tools.lock().unwrap_or_else(|e| e.into_inner()));
        for name in names {
            let _ = self.runtime.unregister_tool(&name);
        }
    }

    fn close_all_streams(&self) {
        let streams: Vec<Arc<NativeStream>> = {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, stream)| stream).collect()
        };
        for stream in streams {
            stream.close();
        }
    }
}

impl Drop for NativeRuntime {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.release_js_tools();
        self.close_all_streams();
        let _ = self.runtime.shutdown();
    }
}
