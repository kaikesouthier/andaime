//! An answer, how faults bend it, and how it goes on the wire: the `chat.completion.chunk`
//! events of a stream, or one `chat.completion` object.

use serde_json::{Value, json};

/// Characters per token, roughly, as the usage counts them.
const CHARS_PER_TOKEN: usize = 4;

/// Argument keys that hold a path, for the `absolute_path` fault.
const PATH_KEYS: &[&str] = &["path", "file_path", "file", "filename", "dir", "directory", "cwd"];

/// What the model "says".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) reasoning: String,
    pub(crate) text: String,
    pub(crate) calls: Vec<AnswerCall>,
    pub(crate) finish: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AnswerCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

/// The fields every response object repeats.
#[derive(Clone, Debug)]
pub(crate) struct Meta {
    pub(crate) id: String,
    pub(crate) created: u64,
    pub(crate) model: String,
    pub(crate) prompt_tokens: u64,
}

/// One `data:` payload of a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub(crate) data: String,
    /// Output tokens it carries, for pacing (0 for the framing chunks).
    pub(crate) tokens: u64,
}

impl Answer {
    /// Characters of output: reasoning, text and arguments.
    fn output_chars(&self) -> usize {
        self.reasoning.chars().count()
            + self.text.chars().count()
            + self.calls.iter().map(|c| c.arguments.chars().count()).sum::<usize>()
    }

    /// Tokens of output, as the usage counts them.
    pub(crate) fn output_tokens(&self) -> u64 {
        tokens(self.output_chars())
    }

    /// Keeps the first `keep` characters of output, in the order a model writes them
    /// (reasoning, text, then each call's arguments). Calls that start past the cut are gone.
    pub(crate) fn truncate(&mut self, keep: usize) {
        let mut left = keep;
        for part in [&mut self.reasoning, &mut self.text] {
            left -= cut(part, left);
        }
        let mut kept = 0;
        for call in &mut self.calls {
            if left == 0 {
                break;
            }
            left -= cut(&mut call.arguments, left);
            kept += 1;
        }
        self.calls.truncate(kept);
    }

    /// Cuts the answer in half.
    pub(crate) fn halve(&mut self) {
        self.truncate(self.output_chars() / 2);
    }

    /// Makes relative paths absolute under `prefix`. Whether anything changed.
    pub(crate) fn invent_absolute_paths(&mut self, prefix: &str) -> bool {
        let prefix = prefix.trim_end_matches('/');
        let mut changed = false;
        for call in &mut self.calls {
            let Ok(Value::Object(mut args)) = serde_json::from_str::<Value>(&call.arguments) else { continue };
            let mut touched = false;
            for key in PATH_KEYS {
                if let Some(Value::String(path)) = args.get_mut(*key)
                    && is_relative(path)
                {
                    *path = format!("{prefix}/{}", path.trim_start_matches("./"));
                    touched = true;
                }
            }
            if touched && let Ok(text) = serde_json::to_string(&Value::Object(args)) {
                call.arguments = text;
                changed = true;
            }
        }
        changed
    }

    /// Cuts every call's arguments in half, so that they no longer parse.
    pub(crate) fn break_arguments(&mut self) {
        for call in &mut self.calls {
            let half = call.arguments.chars().count() / 2;
            let mut broken: String = call.arguments.chars().take(half.max(1)).collect();
            if broken.is_empty() || serde_json::from_str::<Value>(&broken).is_ok() {
                broken.insert(0, '{');
            }
            call.arguments = broken;
        }
    }

    /// The usage object.
    pub(crate) fn usage(&self, prompt_tokens: u64) -> Value {
        let completion = self.output_tokens();
        json!({
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion,
            "total_tokens": prompt_tokens.saturating_add(completion),
            "prompt_tokens_details": {"cached_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": tokens(self.reasoning.chars().count())}
        })
    }

    /// The stream's chunks, as a provider sends them: a role chunk, the reasoning and text in
    /// pieces of `chunk_chars`, each tool call opened with its id and name and its arguments
    /// in pieces, the finish reason, then the usage when asked for. `[DONE]` is not included.
    pub(crate) fn chunks(&self, meta: &Meta, chunk_chars: usize, include_usage: bool) -> Vec<Chunk> {
        let frame = |delta: Value, finish: Option<&str>| {
            let mut chunk = json!({
                "id": meta.id,
                "object": "chat.completion.chunk",
                "created": meta.created,
                "model": meta.model,
                "system_fingerprint": "fp_andaime_fake",
                "choices": [{"index": 0, "delta": delta, "logprobs": null, "finish_reason": finish}],
            });
            if include_usage && let Some(object) = chunk.as_object_mut() {
                object.insert("usage".into(), Value::Null);
            }
            chunk.to_string()
        };
        let mut out = vec![Chunk { data: frame(json!({"role": "assistant", "content": ""}), None), tokens: 0 }];
        for piece in pieces(&self.reasoning, chunk_chars) {
            out.push(Chunk {
                tokens: tokens(piece.chars().count()),
                data: frame(json!({"reasoning_content": piece}), None),
            });
        }
        for piece in pieces(&self.text, chunk_chars) {
            out.push(Chunk { tokens: tokens(piece.chars().count()), data: frame(json!({"content": piece}), None) });
        }
        for (index, call) in self.calls.iter().enumerate() {
            let open = json!({"tool_calls": [{
                "index": index, "id": call.id, "type": "function",
                "function": {"name": call.name, "arguments": ""}
            }]});
            out.push(Chunk { data: frame(open, None), tokens: 1 });
            for piece in pieces(&call.arguments, chunk_chars) {
                let delta = json!({"tool_calls": [{"index": index, "function": {"arguments": piece}}]});
                out.push(Chunk { tokens: tokens(piece.chars().count()), data: frame(delta, None) });
            }
        }
        out.push(Chunk { data: frame(json!({}), Some(&self.finish)), tokens: 0 });
        if include_usage {
            let usage = json!({
                "id": meta.id,
                "object": "chat.completion.chunk",
                "created": meta.created,
                "model": meta.model,
                "system_fingerprint": "fp_andaime_fake",
                "choices": [],
                "usage": self.usage(meta.prompt_tokens),
            });
            out.push(Chunk { data: usage.to_string(), tokens: 0 });
        }
        out
    }

    /// The whole answer as one `chat.completion` object.
    pub(crate) fn completion(&self, meta: &Meta) -> Value {
        let mut message = json!({
            "role": "assistant",
            "content": if self.text.is_empty() && !self.calls.is_empty() { Value::Null } else { Value::from(self.text.as_str()) },
        });
        if let Some(object) = message.as_object_mut() {
            if !self.reasoning.is_empty() {
                object.insert("reasoning_content".into(), Value::from(self.reasoning.as_str()));
            }
            if !self.calls.is_empty() {
                let calls = self
                    .calls
                    .iter()
                    .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}}))
                    .collect();
                object.insert("tool_calls".into(), Value::Array(calls));
            }
        }
        json!({
            "id": meta.id,
            "object": "chat.completion",
            "created": meta.created,
            "model": meta.model,
            "system_fingerprint": "fp_andaime_fake",
            "choices": [{"index": 0, "message": message, "logprobs": null, "finish_reason": self.finish}],
            "usage": self.usage(meta.prompt_tokens),
        })
    }
}

/// Tokens for `chars` characters of output.
pub(crate) fn tokens(chars: usize) -> u64 {
    u64::try_from(chars.div_ceil(CHARS_PER_TOKEN)).unwrap_or(u64::MAX)
}

/// Characters of output `max_tokens` allows.
pub(crate) fn chars_for(max_tokens: u32) -> usize {
    usize::try_from(max_tokens).unwrap_or(usize::MAX).saturating_mul(CHARS_PER_TOKEN)
}

/// Keeps the first `keep` characters of `s`; returns how many it kept.
fn cut(s: &mut String, keep: usize) -> usize {
    match s.char_indices().nth(keep) {
        Some((at, _)) => {
            s.truncate(at);
            keep
        }
        None => s.chars().count(),
    }
}

/// `s` in pieces of at most `size` characters.
fn pieces(s: &str, size: usize) -> Vec<&str> {
    let size = size.max(1);
    let mut out = Vec::new();
    let mut start = 0;
    let mut count = 0;
    for (at, _) in s.char_indices() {
        if count == size {
            out.extend(s.get(start..at));
            start = at;
            count = 0;
        }
        count += 1;
    }
    if start < s.len() {
        out.extend(s.get(start..));
    }
    out
}

/// Not absolute: no leading `/`, `\` or `~`, and no drive letter.
fn is_relative(path: &str) -> bool {
    !(path.is_empty() || path.starts_with(['/', '\\', '~']) || path.as_bytes().get(1) == Some(&b':'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: &str) -> AnswerCall {
        AnswerCall { id: "call_1".into(), name: "write".into(), arguments: args.into() }
    }

    fn answer() -> Answer {
        Answer {
            reasoning: "think".into(),
            text: "héllo wörld".into(),
            calls: vec![call(r#"{"path":"a.py"}"#), call(r#"{"path":"b.py"}"#)],
            finish: "tool_calls".into(),
        }
    }

    #[test]
    fn pieces_split_on_characters() {
        assert_eq!(pieces("héllo", 2), ["hé", "ll", "o"]);
        assert_eq!(pieces("", 4), Vec::<&str>::new());
        assert_eq!(pieces("abc", 0), ["a", "b", "c"]);
    }

    #[test]
    fn truncation_keeps_output_in_order() {
        let mut a = answer();
        a.truncate(5 + 11 + 3);
        assert_eq!(a.text, "héllo wörld");
        assert_eq!(a.calls.len(), 1);
        assert_eq!(a.calls[0].arguments, "{\"p");
        let mut a = answer();
        a.truncate(3);
        assert_eq!((a.reasoning.as_str(), a.text.as_str(), a.calls.len()), ("thi", "", 0));
        let mut a = answer();
        a.halve();
        assert_eq!(a.output_chars(), answer().output_chars() / 2);
    }

    #[test]
    fn relative_paths_become_invented_absolute_ones() {
        let mut a = answer();
        a.calls.push(call(r#"{"path":"/already/abs.py","cwd":"./src"}"#));
        a.calls.push(call("not json"));
        assert!(a.invent_absolute_paths("/home/user/project/"));
        assert_eq!(a.calls[0].arguments, r#"{"path":"/home/user/project/a.py"}"#);
        assert_eq!(a.calls[2].arguments, r#"{"cwd":"/home/user/project/src","path":"/already/abs.py"}"#);
        assert_eq!(a.calls[3].arguments, "not json");
        let mut none = Answer { calls: vec![call(r#"{"command":"ls"}"#)], ..Answer::default() };
        assert!(!none.invent_absolute_paths("/x"));
        assert!(!is_relative("C:\\x") && !is_relative("~/x") && is_relative("src/x"));
    }

    #[test]
    fn broken_arguments_never_parse() {
        let mut a =
            Answer { calls: vec![call(r#"{"path":"a.py"}"#), call("{}"), call(""), call("1234")], ..Answer::default() };
        a.break_arguments();
        for c in &a.calls {
            assert!(serde_json::from_str::<Value>(&c.arguments).is_err(), "{:?}", c.arguments);
        }
        assert_eq!(a.calls[0].arguments, r#"{"path""#);
    }

    #[test]
    fn chunks_carry_the_answer_and_end_with_finish_and_usage() {
        let meta = Meta { id: "chatcmpl-1".into(), created: 1, model: "m".into(), prompt_tokens: 10 };
        let chunks = answer().chunks(&meta, 4, true);
        let values: Vec<Value> = chunks.iter().map(|c| serde_json::from_str(&c.data).unwrap()).collect();
        assert_eq!(values[0]["choices"][0]["delta"]["role"], "assistant");
        let last = values.last().unwrap();
        assert_eq!(last["choices"], json!([]));
        assert_eq!(last["usage"]["completion_tokens"], 12);
        assert_eq!(values[values.len() - 2]["choices"][0]["finish_reason"], "tool_calls");
        let opened: Vec<_> =
            values.iter().filter(|v| v["choices"][0]["delta"]["tool_calls"][0]["id"].is_string()).collect();
        assert_eq!(opened.len(), 2);
        let no_usage = answer().chunks(&meta, 4, false);
        assert!(no_usage.iter().all(|c| !c.data.contains("\"usage\"")));
    }

    #[test]
    fn a_completion_object_has_the_message() {
        let meta = Meta { id: "chatcmpl-1".into(), created: 1, model: "m".into(), prompt_tokens: 10 };
        let v = Answer { text: String::new(), ..answer() }.completion(&meta);
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(v["choices"][0]["message"]["tool_calls"][1]["function"]["arguments"], r#"{"path":"b.py"}"#);
        assert_eq!(v["choices"][0]["message"]["reasoning_content"], "think");
        assert_eq!(v["usage"]["prompt_tokens"], 10);
    }
}
