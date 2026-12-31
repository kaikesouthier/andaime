//! What the estimate counts.

use super::*;
use crate::limited::tests::req;
use andaime_core::{Picture, ToolCall, ToolSpec};

#[test]
fn the_estimate_counts_prompt_images_tools_and_answer() {
    let mut r = req();
    r.messages.clear();
    r.system = "x".repeat(400);
    assert_eq!(estimate_tokens(&r), 100 + 100);
    r.max_tokens = None;
    assert_eq!(estimate_tokens(&r), 100 + DEFAULT_OUTPUT_ESTIMATE);
    r.messages = vec![
        ChatMessage::User {
            content: vec![ContentPart::Image { mime: "image/png".into(), data_base64: "A".repeat(1 << 20) }],
        },
        ChatMessage::Assistant {
            reasoning: Some("r".repeat(40)),
            text: Some("t".repeat(40)),
            tool_calls: vec![ToolCall { id: "i".repeat(10), name: "n".repeat(10), arguments: "a".repeat(20) }],
        },
        ChatMessage::tool_text("c".repeat(4), "o".repeat(36)),
    ];
    r.tools = vec![ToolSpec { name: "n".repeat(8), description: "d".repeat(30), parameters: serde_json::json!({}) }];
    // System + 3 message overheads + assistant text and calls + tool result + tool definition.
    let plain = 400 + 3 * MESSAGE_OVERHEAD_BYTES as u64 + 40 + 40 + 40 + 40;
    let replayed = plain + 40;
    assert_eq!(
        estimate_tokens(&r),
        plain.div_ceil(4) + IMAGE_TOKENS + DEFAULT_OUTPUT_ESTIMATE,
        "a 1 MiB image is not a million tokens; stored reasoning is not sent without replay"
    );
    assert_eq!(estimate_prompt_tokens(&r), plain.div_ceil(4) + IMAGE_TOKENS);
    assert_eq!(
        estimate_tokens_for(&r, true),
        replayed.div_ceil(4) + IMAGE_TOKENS + DEFAULT_OUTPUT_ESTIMATE,
        "a provider that passes reasoning back with tools pays for it"
    );
    assert_eq!(estimate_prompt_tokens_for(&r, true), replayed.div_ceil(4) + IMAGE_TOKENS);

    // Without tools the wire omits reasoning even when the provider passes it back otherwise.
    let mut no_tools = r.clone();
    no_tools.tools.clear();
    assert_eq!(estimate_prompt_tokens_for(&no_tools, true), (plain - 40).div_ceil(4) + IMAGE_TOKENS);

    r.messages.push(ChatMessage::User {
        content: vec![ContentPart::Picture(Picture { file: Some("ab.jpg".into()), ..Picture::default() })],
    });
    let plain = plain + MESSAGE_OVERHEAD_BYTES as u64;
    let replayed = replayed + MESSAGE_OVERHEAD_BYTES as u64;
    assert_eq!(
        estimate_prompt_tokens(&r),
        plain.div_ceil(4) + 2 * IMAGE_TOKENS,
        "a picture whose bytes are read later counts as much"
    );
    assert_eq!(estimate_prompt_tokens_for(&r, true), replayed.div_ceil(4) + 2 * IMAGE_TOKENS);
    assert_eq!(estimate_output_tokens(&r), DEFAULT_OUTPUT_ESTIMATE);
    assert_eq!((estimate_text_tokens(0), estimate_text_tokens(1), estimate_text_tokens(8)), (0, 1, 2));
}

#[test]
fn reasoning_counts_only_for_kept_turns_with_tools() {
    let tool = ToolSpec { name: "read".into(), description: "Read.".into(), parameters: serde_json::json!({}) };
    let mut r = req();
    r.messages = vec![
        ChatMessage::user_text("hi"),
        ChatMessage::Assistant {
            reasoning: Some("r".repeat(400)),
            text: Some("answer".into()),
            tool_calls: Vec::new(),
        },
    ];
    r.tools = vec![tool.clone()];
    assert_eq!(estimate_prompt_tokens_for(&r, true) - estimate_prompt_tokens(&r), 100, "400 bytes, four a token");
    assert_eq!(estimate_tokens_for(&r, true) - estimate_tokens(&r), 100);

    let mut none = r.clone();
    if let ChatMessage::Assistant { reasoning, .. } = &mut none.messages[1] {
        *reasoning = None;
    }
    let mut empty = r.clone();
    if let ChatMessage::Assistant { reasoning, .. } = &mut empty.messages[1] {
        *reasoning = Some(String::new());
    }
    assert_eq!(
        estimate_prompt_tokens_for(&none, true),
        estimate_prompt_tokens_for(&empty, true),
        "the wire's empty fallback adds no bytes"
    );

    let mut thought_only = req();
    thought_only.messages =
        vec![ChatMessage::Assistant { reasoning: Some("r".repeat(400)), text: None, tool_calls: Vec::new() }];
    thought_only.tools = vec![tool];
    let mut without = thought_only.clone();
    if let ChatMessage::Assistant { reasoning, .. } = &mut without.messages[0] {
        *reasoning = None;
    }
    assert_eq!(
        estimate_prompt_tokens_for(&thought_only, true),
        estimate_prompt_tokens_for(&without, true),
        "a turn the wire drops does not count its reasoning"
    );
}
