//! Sustained-load soak test: bounded-duration evidence for the runtime's headline invariants
//! (bounded memory, lossless ordered events, no leaked busy state) under hundreds of turns.
//!
//! - SESSIONS sessions run TURNS_PER_SESSION turns each against per-session ScriptedProviders.
//! - Session 1 drains only every other round, so its bounded event bus (capacity
//!   EVENT_CAPACITY) repeatedly fills and pauses the producer (backpressure churn).
//! - Session 2's consumer is dropped and re-subscribed at the high-water mark every
//!   CYCLE_EVERY rounds (cursor/eviction path).
//! - Session 0 interleaves host-tool turns with tool_progress churn.
//!
//! Deterministic: no real network, no sleeps, generous 30 s wait timeouts.

mod support;

use std::collections::HashMap;
use std::time::Duration;

use axiom_core::event::EventKind;
use axiom_core::{Event, InvocationId, ToolOutput, TurnInput, TurnPolicy};
use support::*;

const SESSIONS: usize = 3;
const TURNS_PER_SESSION: usize = 100;
// Two turns emit ~10-11 events; capacity 8 forces the producer to pause mid-turn-stream
// whenever a session lags one round behind its consumer.
const EVENT_CAPACITY: usize = 8;
const CYCLE_EVERY: usize = 25;
const TOOL_EVERY: usize = 10;
const WAIT: Duration = Duration::from_secs(30);

/// One session's consumer plus everything the soak asserts about its stream.
struct Consumer {
    pump: Pump,
    /// Every observed seq, in arrival order (only for full-history sessions).
    seqs: Vec<u64>,
    /// Highest seq observed so far (resubscribe cursor).
    hw: u64,
    /// tool progress/completed seqs per invocation.
    tools: HashMap<InvocationId, (Vec<u64>, Option<u64>)>,
}

impl Consumer {
    fn new(stream: axiom_runtime::EventStream) -> Self {
        Self {
            pump: Pump::new(stream),
            seqs: Vec::new(),
            hw: 0,
            tools: HashMap::new(),
        }
    }

    /// Drains until `n` terminal events have been observed, recording seqs and tool churn.
    async fn drain_terminals(&mut self, n: usize, runtime: &axiom_runtime::Runtime) {
        let mut terminals = 0;
        while terminals < n {
            let event = self.pump.next(WAIT).await;
            self.seqs.push(event.seq);
            if event.seq > self.hw {
                self.hw = event.seq;
            }
            match &event.kind {
                EventKind::ToolInvocationRequested(data) => {
                    for _ in 0..3 {
                        runtime
                            .tool_progress(data.invocation_id, "delta")
                            .expect("tool_progress");
                    }
                    runtime
                        .complete_tool(data.invocation_id, ToolOutput::success("ok"))
                        .expect("complete_tool");
                    self.tools.entry(data.invocation_id).or_default();
                }
                EventKind::ToolProgress(data) => {
                    self.tools
                        .entry(data.invocation_id)
                        .or_default()
                        .0
                        .push(event.seq);
                }
                EventKind::ToolCompleted(data) => {
                    self.tools
                        .entry(data.invocation_id)
                        .or_default()
                        .1 = Some(event.seq);
                }
                _ => {}
            }
            if is_terminal(&event) {
                terminals += 1;
            }
        }
    }
}

fn is_terminal(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::TurnCompleted(_) | EventKind::TurnFailed(_) | EventKind::TurnCancelled(_)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sustained_load_soak_event_bus_and_turn_lifecycle() {
    // One provider per session: script consumption is FIFO per provider, so per-session
    // preloading keeps the soak deterministic even though sessions interleave.
    let providers: Vec<_> = (0..SESSIONS)
        .map(|i| ScriptedProvider::new(&format!("soak{i}")))
        .collect();
    let mut cfg = zero_retry_config();
    cfg.event_capacity = EVENT_CAPACITY;
    let runtime = runtime_with(cfg);
    for provider in &providers {
        runtime.register_provider(provider.clone()).unwrap();
    }
    runtime.register_host_tool(echo_spec()).unwrap();

    // Session 0 runs host-tool turns; session 1 lags its consumer (Fifo queues turns while
    // the previous one is still blocked on a full bus); session 2 cycles its consumer.
    let mut profiles: Vec<_> = (0..SESSIONS)
        .map(|i| profile(&format!("soak{i}"), "m"))
        .collect();
    profiles[0].tools = Some(vec!["echo".into()]);
    profiles[1].turn_policy = TurnPolicy::Fifo;

    // Preload every request's script, plus one spare per session for the final submit check.
    for turn in 1..=TURNS_PER_SESSION {
        if turn % TOOL_EVERY == 0 {
            providers[0].push(tool_items(
                &format!("call_{turn}"),
                "echo",
                &serde_json::json!({ "text": "soak" }),
                2,
                1,
            ));
            providers[0].push(text_items("done", 1, 1));
        } else {
            providers[0].push(text_items("hi", 1, 1));
        }
    }
    providers[0].push(text_items("final", 1, 1));
    for provider in &providers[1..] {
        for _ in 0..=TURNS_PER_SESSION {
            provider.push(text_items("hi", 1, 1));
        }
    }

    let mut sessions = Vec::new();
    let mut session_ids = Vec::new();
    let mut consumers: Vec<Consumer> = Vec::new();
    for profile in &profiles {
        let sid = runtime.create_session(session_config(profile.clone())).unwrap();
        session_ids.push(sid);
        let session = runtime.session(sid).unwrap();
        let stream = session.subscribe(0).unwrap();
        // Session 2's consumer is cycled mid-soak; it only tracks its high-water mark.
        // Sessions 0 and 1 hold one consumer for the whole soak and track full seq history.
        consumers.push(Consumer::new(stream));
        sessions.push(session);
    }

    let mut pending1: usize = 0; // session 1 turns submitted but not yet drained
    for round in 0..TURNS_PER_SESSION {
        for session in &sessions {
            session
                .submit(TurnInput {
                    text: format!("round {round}"),
                    images: Vec::new(),
                })
                .expect("submit");
        }
        pending1 += 1;

        // Sessions 0 and 2 drain every round.
        consumers[0].drain_terminals(1, &runtime).await;
        consumers[2].drain_terminals(1, &runtime).await;

        // Session 1 drains only on even rounds: its bus fills past capacity in between,
        // pausing producers and exercising backpressure pause/resume churn.
        if round % 2 == 0 {
            let drain = pending1.min(2);
            consumers[1].drain_terminals(drain, &runtime).await;
            pending1 -= drain;
        }

        // Cycle session 2's consumer: drop (releases the slot) and resubscribe at its
        // high-water mark. A cursor-too-old / skip-unread failure here is a real bug.
        if (round + 1) % CYCLE_EVERY == 0 {
            let hw = consumers[2].hw;
            // Drop the old consumer first: the bus allows only one, and the stream is
            // released when its Pump is dropped.
            let old = consumers.pop().expect("consumer 2");
            drop(old);
            let stream = sessions[2]
                .subscribe(hw)
                .expect("resubscribe at high-water mark");
            consumers.push(Consumer::new(stream));
        }
    }
    if pending1 > 0 {
        consumers[1].drain_terminals(pending1, &runtime).await;
    }

    // Lossless ordered events: sessions 0 and 1 saw every seq from 1 with no gaps/repeats.
    for session in [0usize, 1usize] {
        let seqs = &consumers[session].seqs;
        assert!(
            !seqs.is_empty(),
            "session {session} observed no events"
        );
        for (index, seq) in seqs.iter().enumerate() {
            assert_eq!(
                *seq,
                index as u64 + 1,
                "session {session} seq gap/repeat at position {index}"
            );
        }
    }

    // Tool churn: every invocation completed, and every progress delta preceded its completion.
    for (invocation, (progress, completed)) in &consumers[0].tools {
        let completed = completed.unwrap_or_else(|| {
            panic!("invocation {invocation} never completed");
        });
        for seq in progress {
            assert!(
                *seq < completed,
                "tool.progress seq {seq} not before tool.completed seq {completed}"
            );
        }
    }
    assert!(
        !consumers[0].tools.is_empty(),
        "soak exercised no tool invocations"
    );

    // No residual busy state: every session accepts a new turn immediately (active slot free
    // after each terminal event).
    for session in &sessions {
        session
            .submit(TurnInput {
                text: "post-soak".into(),
                images: Vec::new(),
            })
            .expect("submit after soak");
    }
    let listed = runtime.list_sessions();
    for sid in &session_ids {
        assert!(listed.contains(sid), "session {sid} missing from list");
    }

    runtime.shutdown().unwrap();
    runtime.shutdown().unwrap(); // idempotent, no hang
}
