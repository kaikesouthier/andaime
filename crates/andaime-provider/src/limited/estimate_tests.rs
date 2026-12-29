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
    let bytes = 400 + 3 * MESSAGE_OVERHEAD_BYTES as u64 + 120 + 40 + 40;
    assert_eq!(
        estimate_tokens(&r),
        bytes.div_ceil(4) + IMAGE_TOKENS + DEFAULT_OUTPUT_ESTIMATE,
        "a 1 MiB image is not a million tokens"
    );
    assert_eq!(estimate_prompt_tokens(&r), bytes.div_ceil(4) + IMAGE_TOKENS);
    r.messages.push(ChatMessage::User {
        content: vec![ContentPart::Picture(Picture { file: Some("ab.jpg".into()), ..Picture::default() })],
    });
    let bytes = bytes + MESSAGE_OVERHEAD_BYTES as u64;
    assert_eq!(
        estimate_prompt_tokens(&r),
        bytes.div_ceil(4) + 2 * IMAGE_TOKENS,
        "a picture whose bytes are read later counts as much"
    );
    assert_eq!(estimate_output_tokens(&r), DEFAULT_OUTPUT_ESTIMATE);
    assert_eq!((estimate_text_tokens(0), estimate_text_tokens(1), estimate_text_tokens(8)), (0, 1, 2));
}
