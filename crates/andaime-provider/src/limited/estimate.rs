//! How many tokens a request is worth before anybody has counted them.

use andaime_core::{ChatMessage, ChatRequest, ContentPart};

/// Output tokens assumed for a request that sets no `max_tokens`.
const DEFAULT_OUTPUT_ESTIMATE: u64 = 2048;
/// Tokens assumed per picture. What one costs depends on its size and the model: about 1,100 at
/// OpenAI for a desktop screenshot, and one token per 28×28 pixels at Qwen, so 1,800 for
/// 1600×900.
pub const IMAGE_TOKENS: u64 = 1600;
/// Bytes of text per token, roughly, for English prose and code.
const BYTES_PER_TOKEN: u64 = 4;
/// Bytes counted for each message's role and framing.
const MESSAGE_OVERHEAD_BYTES: usize = 16;

/// A rough token estimate for the limiter's token reservation: the prompt
/// ([`estimate_prompt_tokens`]) plus the answer's limit ([`estimate_output_tokens`]). The permit
/// corrects it with the real usage once the stream reports it.
#[must_use]
pub fn estimate_tokens(req: &ChatRequest) -> u64 {
    estimate_prompt_tokens(req).saturating_add(estimate_output_tokens(req))
}

/// The most output tokens a request may be billed: its `max_tokens`, or a default when it sets
/// none.
#[must_use]
pub fn estimate_output_tokens(req: &ChatRequest) -> u64 {
    req.max_tokens.map_or(DEFAULT_OUTPUT_ESTIMATE, u64::from)
}

/// Tokens of `bytes` bytes of text, roughly: about four bytes per token of English prose and
/// code.
#[must_use]
pub fn estimate_text_tokens(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX).div_ceil(BYTES_PER_TOKEN)
}

/// A rough estimate of a request's prompt tokens: about four bytes per token of text (system
/// prompt, messages, tool definitions) and a flat cost per image.
#[must_use]
pub fn estimate_prompt_tokens(req: &ChatRequest) -> u64 {
    let mut bytes = req.system.len();
    let mut images = 0u64;
    for message in &req.messages {
        bytes += MESSAGE_OVERHEAD_BYTES;
        match message {
            ChatMessage::User { content } => {
                for part in content {
                    match part {
                        ContentPart::Text { text } => bytes += text.len(),
                        ContentPart::Image { .. } | ContentPart::Picture(_) => images += 1,
                    }
                }
            }
            ChatMessage::Assistant { reasoning, text, tool_calls } => {
                bytes += reasoning.as_ref().map_or(0, String::len) + text.as_ref().map_or(0, String::len);
                bytes += tool_calls.iter().map(|c| c.id.len() + c.name.len() + c.arguments.len()).sum::<usize>();
            }
            // Its pictures count where a request shows them: in a user message after the results.
            ChatMessage::Tool { call_id, content, .. } => bytes += call_id.len() + content.len(),
        }
    }
    for tool in &req.tools {
        bytes += tool.name.len() + tool.description.len() + tool.parameters.to_string().len();
    }
    estimate_text_tokens(bytes).saturating_add(images.saturating_mul(IMAGE_TOKENS))
}

#[cfg(test)]
#[path = "estimate_tests.rs"]
mod tests;
