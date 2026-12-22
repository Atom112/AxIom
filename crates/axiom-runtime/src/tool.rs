//! Tool registry entries, schema compilation, and invocation validation.

use std::sync::Arc;

use axiom_core::{AxiomError, Result, Tool, ToolOutput, ToolSpec};
use jsonschema::Validator;
use serde_json::Value;

/// Tool implementation kind.
pub(crate) enum ToolKind {
    Rust(Arc<dyn Tool>),
    Host,
}

/// Registered tool with a compiled argument-schema validator.
pub(crate) struct RegisteredTool {
    pub spec: ToolSpec,
    pub kind: ToolKind,
    pub validator: Arc<Validator>,
}

impl RegisteredTool {
    pub fn compile(spec: ToolSpec, kind: ToolKind) -> Result<Arc<Self>> {
        spec.validate()?;
        let validator = jsonschema::validator_for(&spec.parameters)
            .map_err(|e| AxiomError::invalid_argument(format!("invalid tool parameters: {e}")))?;
        Ok(Arc::new(Self {
            spec,
            kind,
            validator: Arc::new(validator),
        }))
    }

    pub fn validate_args(&self, args: &Value) -> std::result::Result<(), ToolOutput> {
        if !args.is_object() {
            return Err(ToolOutput::failure(
                axiom_core::ErrorCode::InvalidArgument,
                "tool arguments must be a JSON object",
            ));
        }
        if !self.validator.is_valid(args) {
            return Err(ToolOutput::failure(
                axiom_core::ErrorCode::InvalidArgument,
                "tool arguments do not match the tool schema",
            ));
        }
        Ok(())
    }
}
