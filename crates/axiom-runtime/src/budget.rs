//! Deterministic input-token estimate and whole-turn request trimming for `context_budget`.

use axiom_core::{Message, Role, ToolSpec};
use serde::Serialize;

fn tokens_str(text: &str) -> u64 {
    (text.len() as u64).div_ceil(3)
}

fn tokens_json<T: Serialize>(value: &T) -> u64 {
    match serde_json::to_string(value) {
        Ok(text) => tokens_str(&text),
        Err(_) => 0,
    }
}

fn estimate_message(message: &Message) -> u64 {
    let mut total = 4u64;
    for part in &message.content {
        match part {
            axiom_core::ContentPart::Text { text } => {
                total = total.saturating_add(tokens_str(text));
            }
            axiom_core::ContentPart::Image { source, .. } => {
                total = total
                    .saturating_add(tokens_str(source.media_type()))
                    .saturating_add(tokens_str(source.data()))
                    .saturating_add(8);
            }
        }
    }
    for call in &message.tool_calls {
        total = total
            .saturating_add(tokens_str(&call.id))
            .saturating_add(tokens_str(&call.name))
            .saturating_add(tokens_json(&call.arguments))
            .saturating_add(8);
    }
    if let Some(id) = &message.tool_call_id {
        total = total.saturating_add(tokens_str(id));
    }
    if let Some(blocks) = &message.anthropic_blocks {
        total = total.saturating_add(tokens_json(blocks));
    }
    total
}

fn estimate_tool(tool: &ToolSpec) -> u64 {
    4u64.saturating_add(tokens_str(&tool.name))
        .saturating_add(tokens_str(&tool.description))
        .saturating_add(tokens_json(&tool.parameters))
}

pub(crate) fn estimate_messages(messages: &[Message]) -> u64 {
    messages.iter().fold(0u64, |acc, message| {
        acc.saturating_add(estimate_message(message))
    })
}

pub(crate) fn estimate_tools(tools: &[ToolSpec]) -> u64 {
    tools
        .iter()
        .fold(0u64, |acc, tool| acc.saturating_add(estimate_tool(tool)))
}

pub(crate) fn estimate_request(messages: &[Message], tools: &[ToolSpec]) -> u64 {
    estimate_messages(messages).saturating_add(estimate_tools(tools))
}

pub(crate) struct TrimmedRequest {
    pub messages: Vec<Message>,
    pub dropped_messages: usize,
    pub input_tokens: u64,
}

/// Builds the request message list, omitting the oldest whole committed turns so the estimated
/// input size (`messages` + `tools`) stays within `max_input_tokens`.
///
/// Returns `None` when the protected content plus tools already exceeds the budget.
pub(crate) fn build_trimmed_request(
    system_msgs: &[Message],
    committed: &[Message],
    user_frags: &[Message],
    staged: &[Message],
    tools: &[ToolSpec],
    max_input_tokens: u64,
) -> Option<TrimmedRequest> {
    let leading_systems = committed
        .iter()
        .take_while(|message| message.role == Role::System)
        .count();
    let (leading, rest) = committed.split_at(leading_systems);

    // Whole committed turns: each starts at a `user` message and runs until the next one.
    let mut groups: Vec<&[Message]> = Vec::new();
    let mut start = 0usize;
    for (index, message) in rest.iter().enumerate() {
        if index > start && message.role == Role::User {
            groups.push(&rest[start..index]);
            start = index;
        }
    }
    if start < rest.len() {
        groups.push(&rest[start..]);
    }

    let fixed = estimate_messages(system_msgs)
        .saturating_add(estimate_messages(leading))
        .saturating_add(estimate_messages(user_frags))
        .saturating_add(estimate_messages(staged))
        .saturating_add(estimate_tools(tools));
    if fixed > max_input_tokens {
        return None;
    }
    let remaining = max_input_tokens - fixed;

    let mut running = 0u64;
    let mut keep_from = groups.len();
    for index in (0..groups.len()).rev() {
        let cost = estimate_messages(groups[index]);
        let next = running.saturating_add(cost);
        if next <= remaining {
            running = next;
            keep_from = index;
        } else {
            break;
        }
    }

    let dropped_messages: usize = groups[..keep_from].iter().map(|group| group.len()).sum();
    let kept_count: usize = groups[keep_from..].iter().map(|group| group.len()).sum();
    let mut messages = Vec::with_capacity(
        system_msgs.len() + leading.len() + kept_count + user_frags.len() + staged.len(),
    );
    messages.extend(system_msgs.iter().cloned());
    messages.extend(leading.iter().cloned());
    for group in &groups[keep_from..] {
        messages.extend(group.iter().cloned());
    }
    messages.extend(user_frags.iter().cloned());
    messages.extend(staged.iter().cloned());

    Some(TrimmedRequest {
        messages,
        dropped_messages,
        input_tokens: fixed.saturating_add(running),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axiom_core::{ContentPart, ImageSource};

    #[test]
    fn estimate_message_counts_image_bytes() {
        let text_only = Message::user("look");
        let mut with_image = text_only.clone();
        with_image.content.push(ContentPart::Image {
            source: ImageSource::Base64 {
                media_type: "image/png".into(),
                data: "A".repeat(3000),
            },
            detail: None,
        });
        let plain = estimate_message(&text_only);
        let image = estimate_message(&with_image);
        assert!(
            image > plain + 900,
            "image bytes must be estimated: {plain} vs {image}"
        );
    }
}
