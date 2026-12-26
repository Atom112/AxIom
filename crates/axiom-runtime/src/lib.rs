//! AxIom v1 embedded agent runtime.
//!
//! `Runtime` owns a dedicated Tokio worker pool on a manager thread; host calls return quickly
//! and interact through session event streams and handle completions.

mod bridge;
mod budget;
#[doc(hidden)]
pub mod contract;
mod control;
mod event_bus;
mod extensions;
mod hooks;
pub mod host;
mod invocation;
mod iteration;
mod progress;
mod runtime;
mod session;
mod store;
mod subagent;
mod telemetry;
mod tool;
mod turn;
mod util;

pub use control::{ControlOptions, ControlledSession, TurnOutcome};
pub use event_bus::EventStream;
pub use runtime::Runtime;
pub use session::Session;
pub use store::MemorySessionStore;
pub use telemetry::LogRecord;

pub use axiom_core as core;
