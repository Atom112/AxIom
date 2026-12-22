//! Iteration-level stream assembly for the single-session serial turn driver.

use std::collections::{BTreeMap, HashSet};

use axiom_core::{AxiomError, FinishReason, ToolCall, Usage};
use serde_json::{Map, Value};

#[derive(Default)]
pub(crate) struct PartialToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

/// Accumulates one provider attempt's deltas into a complete assistant message and usage snapshot.
#[derive(Default)]
pub(crate) struct Assembler {
    pub(crate) text: String,
    pub(crate) usage: Option<Usage>,
    pub(crate) finish_reason: Option<FinishReason>,
    pub(crate) tool_calls: BTreeMap<u32, PartialToolCall>,
    pub(crate) anthropic_blocks: Option<Vec<Value>>,
}

impl Assembler {
    pub(crate) fn apply_tool_delta(
        &mut self,
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    ) {
        let entry = self.tool_calls.entry(index).or_default();
        if let Some(id) = id {
            entry.id.push_str(&id);
        }
        if let Some(name) = name {
            entry.name.push_str(&name);
        }
        entry.arguments.push_str(&arguments_delta);
    }

    pub(crate) fn into_tool_calls(self) -> Result<Vec<ToolCall>, AxiomError> {
        let mut calls = Vec::with_capacity(self.tool_calls.len());
        let mut seen_ids = HashSet::new();
        for (_index, partial) in self.tool_calls {
            if partial.id.is_empty() {
                return Err(AxiomError::provider_error("tool call is missing an id"));
            }
            if partial.name.is_empty() {
                return Err(AxiomError::provider_error("tool call is missing a name"));
            }
            if !seen_ids.insert(partial.id.clone()) {
                return Err(AxiomError::provider_error("duplicate tool call id"));
            }
            let arguments = if partial.arguments.trim().is_empty() {
                Value::Object(Map::new())
            } else {
                let parsed: Value = serde_json::from_str(&partial.arguments).map_err(|_| {
                    AxiomError::provider_error("tool call arguments are not valid JSON")
                })?;
                if !parsed.is_object() {
                    return Err(AxiomError::provider_error(
                        "tool call arguments must be a JSON object",
                    ));
                }
                parsed
            };
            let call = ToolCall {
                id: partial.id,
                name: partial.name,
                arguments,
            };
            call.validate()?;
            calls.push(call);
        }
        Ok(calls)
    }
}
