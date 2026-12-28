//! Shortening a request to what its route gives its model whole ([`Reach`](crate::Reach)).
//!
//! Only the request is shortened; the conversation keeps everything. What the agent misses least
//! goes first:
//!
//! 1. results that later calls replaced: a part of a file it read again or wrote anew, a command
//!    it ran again;
//! 2. what it wrote into files, which is on the disk;
//! 3. what its other tools said more than a few answers ago;
//! 4. all other earlier results, the oldest first. So the files it read stay longest, which it
//!    would read again. That goes for one it has edited since as well: most of it still holds.
//!    Of a file, what it defines and where stays ([`outline`]), until that takes too much room too;
//! 5. only if that is not enough: the middle of its own long texts, then of the newest results,
//!    which no model has seen yet.
//!
//! An agent whose files do not all fit reads them in turn, and each one pushes out the next it needs.
//! So a file it reads for the third time without having changed it comes with the advice to write
//! down what it needs from it: its own words stay.
//!
//! Every call keeps a result and arguments in valid JSON, so providers take the conversation.
//!
//! A provider reads everything after a changed message anew instead of from its prompt cache. So a
//! request that has grown over the limit is taken some way below it, and those after it only grow
//! again. No state is kept for that: each answer was given to the messages before it, so going
//! through them again gives the same cuts, after a restart too.

use crate::outline;
use crate::reach::{bytes_of, message_bytes};
use andaime_core::{ChatMessage, ToolCall};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// Results and texts up to this many bytes stay as they are, and no cut one gets shorter.
const SMALL: usize = 600;
/// Texts longer than this in the arguments of a call that changed a file are left out.
const SMALL_ARGUMENT: usize = 200;
/// The answers, the newest included, whose results are not yet old: a test that failed is still
/// being worked on.
const RECENT: usize = 3;
/// From this reading on of the same unchanged lines, an agent is told that it goes round in circles.
const CIRCLES: usize = 3;
/// Of so many readings of that kind, told or not, the agent does not get out by itself.
const LOST: usize = 4;
/// The start and the end of the note that stands for a text in a call's arguments.
const NOTE: (&str, &str) = ("[andaime: ", " characters left out; they are in the file]");
/// The tools that change files.
const WRITERS: [&str; 3] = ["write", "edit", "apply_patch"];
/// How their results start when they did.
const WRITTEN: [&str; 4] = ["Created ", "Updated ", "Edited ", "Applied "];

/// `messages`, shortened so that with the `fixed` bytes of the rules and the tools the request
/// has at most `limit` bytes of text, or `None` when they cannot be made short enough. The first
/// message, the task, always stays.
#[must_use]
pub(crate) fn fit(messages: Vec<ChatMessage>, fixed: usize, limit: usize) -> Option<Vec<ChatMessage>> {
    if fixed + bytes_of(&messages) <= limit {
        return Some(messages);
    }
    // The room to spare: a fifth of the limit, but no more than a quarter of what the turns have.
    let room = limit.saturating_sub(fixed + messages.first().map_or(0, message_bytes));
    let goal = limit - (room / 4).min(limit / 5);
    let answers = messages.iter().enumerate().filter(|(_, m)| is_answer(m)).map(|(at, _)| at);
    let mut request = Shortened::new(&messages, fixed);
    let (mut from, mut full) = (0, false);
    for end in answers.chain([messages.len()]) {
        request.size += bytes_of(messages.get(from..end).unwrap_or_default());
        if full {
            request.advise(from..end);
        }
        if request.size > limit {
            request.shorten(end, limit, goal);
            full = true;
        }
        from = end;
    }
    (request.size <= limit).then_some(request.out)
}

/// `messages` as short as [`fit`] can make them.
#[must_use]
pub(crate) fn shortest(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut request = Shortened::new(messages, bytes_of(messages));
    request.shorten(messages.len(), 0, 0);
    request.out
}

/// `messages` without the results that later ones of them replaced.
#[must_use]
pub(crate) fn without_repeats(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut request = Shortened::new(messages, bytes_of(messages));
    request.leave_out_replaced(messages.len());
    request.out
}

/// Whether the agent goes round in circles: several times it read again what it had read twice before
/// and not changed. Only a summary gets it out, for that is written while all of it is there.
#[must_use]
pub(crate) fn in_circles(messages: &[ChatMessage]) -> bool {
    let request = Shortened::new(messages, 0);
    (0..messages.len()).filter(|at| request.times_read(*at) >= CIRCLES).take(LOST).count() == LOST
}

/// Where the turns start that read the two newest files, or parts of one, the agent has.
#[must_use]
pub(crate) fn newest_files(messages: &[ChatMessage]) -> Vec<usize> {
    let request = Shortened::new(messages, 0);
    let replaced = request.replaced(messages.len());
    let files = request
        .facts
        .iter()
        .enumerate()
        .rev()
        .filter(|(at, fact)| fact.as_ref().is_some_and(Fact::is_file) && !replaced.contains(at));
    files.take(2).filter_map(|(at, _)| messages.iter().take(at).rposition(is_answer)).collect()
}

/// Whether a text in a call's arguments is the note for one that was left out. A model that sees
/// its own earlier calls that way may copy the note, and would write it into the file.
#[must_use]
pub(crate) fn has_note(arguments: &Value) -> bool {
    match arguments {
        Value::String(text) => text.trim().starts_with(NOTE.0) && text.trim().ends_with(NOTE.1),
        Value::Array(items) => items.iter().any(has_note),
        Value::Object(fields) => fields.values().any(has_note),
        _ => false,
    }
}

/// What a tool result says about files.
struct Fact<'a> {
    call: &'a ToolCall,
    /// The file it shows, and the first and the last line.
    read: Option<(String, usize, usize)>,
    /// The files the call wrote anew or removed.
    replaced: Vec<String>,
    /// Those it changed a part of.
    edited: Vec<String>,
}

/// A request while it is shortened.
struct Shortened<'a> {
    full: &'a [ChatMessage],
    /// For each message that is a result.
    facts: Vec<Option<Fact<'a>>>,
    out: Vec<ChatMessage>,
    /// Bytes of the request.
    size: usize,
}

impl<'a> Shortened<'a> {
    fn new(full: &'a [ChatMessage], size: usize) -> Self {
        let mut calls: &[ToolCall] = &[];
        let facts = full
            .iter()
            .map(|message| match message {
                ChatMessage::Assistant { tool_calls, .. } => {
                    calls = tool_calls;
                    None
                }
                ChatMessage::Tool { call_id, content, .. } => {
                    calls.iter().find(|call| call.id == *call_id).map(|call| Fact::new(call, content))
                }
                ChatMessage::User { .. } => None,
            })
            .collect();
        Self { full, facts, out: full.to_vec(), size }
    }

    /// Shortens the request that ends before message `end`: to `limit` bytes with whatever it
    /// takes, and on to `goal` with what the agent misses least.
    fn shorten(&mut self, end: usize, limit: usize, goal: usize) {
        let full = self.full;
        let after = |at: usize| full.get(at + 1..).unwrap_or_default();
        let answers = || full.iter().enumerate().take(end).rev().filter(|(_, m)| is_answer(m)).map(|(at, _)| at);
        let newest = answers().next().unwrap_or(0);
        let recent = answers().nth(RECENT - 1).unwrap_or(0);
        let (earlier, answer, results) = (0..newest, newest..newest + 1, newest + 1..end);
        let files: Vec<bool> = self.facts.iter().map(|fact| fact.as_ref().is_some_and(Fact::is_file)).collect();
        let line = |at: usize, message: &ChatMessage| left_out(message, full.get(at)?);
        let output = |at: usize, message: &ChatMessage| if files.get(at)? == &true { None } else { line(at, message) };

        self.leave_out_replaced(end);
        self.pass(earlier.clone(), limit, goal, |at, message| without_contents(message, after(at)));
        self.pass(0..recent, limit, goal, output);
        let facts = &self.facts;
        let outline = |at: usize, message: &ChatMessage| {
            let (path, ..) = facts.get(at)?.as_ref()?.read.as_ref()?;
            let shown = result(message).filter(|shown| shown.len() > SMALL && !shown.starts_with(outline::START))?;
            Some(with_result(message, outline::of(path, shown)?))
        };
        pass(&mut self.out, &mut self.size, earlier.clone(), (limit, goal), outline);
        let is_outline = |message: &ChatMessage| result(message).is_some_and(|shown| shown.starts_with(outline::START));
        self.pass(
            earlier.clone(),
            limit,
            goal,
            |at, message| if is_outline(message) { None } else { line(at, message) },
        );
        // An outline is short: together they may take a third of the room to spare.
        self.pass(earlier.clone(), limit, goal + (limit - goal) / 3, line);

        self.pass(earlier, limit, limit, |_, message| with_ends(message));
        self.pass(answer.clone(), limit, limit, |at, message| without_contents(message, after(at)));
        self.pass(answer, limit, limit, |_, message| with_ends(message));
        let mut lengths: Vec<usize> =
            self.out.iter().take(end).skip(results.start).filter_map(|m| result(m).map(str::len)).collect();
        lengths.sort_unstable();
        let most = most_each(&lengths, self.size.saturating_sub(limit));
        self.pass(results, limit, limit, |_, message| {
            let long = result(message).filter(|content| content.len() > most)?;
            Some(with_result(message, ends(long, most, " Ask for that part alone if you need it.")))
        });
    }

    /// Replaces every result before message `end` that later calls replaced by a line. All of them
    /// at once: nothing is lost with them.
    fn leave_out_replaced(&mut self, end: usize) {
        let replaced = self.replaced(end);
        self.pass(0..end, 0, 0, |at, message| {
            let line = "[andaime] Left out: a later call of yours replaced this.";
            replaced.contains(&at).then(|| with_result(message, line.to_owned()))
        });
    }

    /// [`pass`] over the messages of `range`.
    fn pass(
        &mut self,
        range: Range<usize>,
        limit: usize,
        goal: usize,
        how: impl Fn(usize, &ChatMessage) -> Option<ChatMessage>,
    ) {
        pass(&mut self.out, &mut self.size, range, (limit, goal), how);
    }

    /// Adds, to each result among the messages `new` that shows what the agent has read twice before
    /// and not changed since, the advice to write down what it needs.
    fn advise(&mut self, new: Range<usize>) {
        for at in new {
            let times = self.times_read(at);
            let Some(message) = self.out.get_mut(at).filter(|_| times >= CIRCLES) else { continue };
            let Some(shown) = result(message) else { continue };
            let advised = with_result(
                message,
                format!(
                    "{}\n[andaime] You have read this {times} times, and it has not changed. Your files do not all fit \
                     in one request, so each one you read again pushes another out. Write in your answer what you \
                     need from this one (names, signatures, line numbers): your own words stay. Then make the first \
                     change before you read on.",
                    shown.trim_end()
                ),
            );
            self.size += message_bytes(&advised).saturating_sub(message_bytes(message));
            *message = advised;
        }
    }

    /// How many times the agent has read the lines that the result `at` shows, this time included,
    /// since the file last changed.
    fn times_read(&self, at: usize) -> usize {
        let Some(Some(Fact { read: Some((path, first, last)), .. })) = self.facts.get(at) else { return 0 };
        let changed = |fact: &Fact<'_>| fact.replaced.contains(path) || fact.edited.contains(path);
        let earlier = self.facts.iter().take(at).rev().flatten().take_while(|fact| !changed(fact));
        let same = earlier
            .filter_map(|fact| fact.read.as_ref())
            .filter(|(p, from, to)| p == path && from <= last && first <= to);
        same.count() + 1
    }

    /// The results before message `end` that later calls replaced.
    fn replaced(&self, end: usize) -> HashSet<usize> {
        let mut replaced = HashSet::new();
        let mut calls = HashSet::new();
        // What later calls showed of a file; one that wrote it anew counts as all of it.
        let mut shown: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
        for (at, fact) in self.facts.iter().enumerate().take(end).rev() {
            let Some(fact) = fact else { continue };
            let again = !calls.insert((&fact.call.name, &fact.call.arguments));
            if let Some((path, first, last)) = &fact.read {
                let parts = shown.entry(path).or_default();
                if parts.iter().any(|(from, to)| from <= first && last <= to) {
                    replaced.insert(at);
                }
                parts.push((*first, *last));
            } else if again {
                replaced.insert(at);
            }
            for path in &fact.replaced {
                shown.entry(path).or_default().push((0, usize::MAX));
            }
        }
        replaced
    }
}

/// Shortens the messages of `range` with `how`, one after the other, until the request of `size`
/// bytes has `goal`. Once it is within `limit`, it stops before a message that would take it below
/// the goal: room to spare is not worth a long result.
fn pass(
    messages: &mut [ChatMessage],
    size: &mut usize,
    range: Range<usize>,
    (limit, goal): (usize, usize),
    how: impl Fn(usize, &ChatMessage) -> Option<ChatMessage>,
) {
    for (at, message) in messages.iter_mut().enumerate().take(range.end).skip(range.start) {
        if *size <= goal {
            return;
        }
        let Some(shorter) = how(at, message) else { continue };
        let gain = message_bytes(message).saturating_sub(message_bytes(&shorter));
        if gain == 0 {
            continue;
        }
        if *size <= limit && *size - gain < goal {
            return;
        }
        *size -= gain;
        *message = shorter;
    }
}

impl<'a> Fact<'a> {
    fn new(call: &'a ToolCall, content: &str) -> Self {
        let mut fact = Self { call, read: None, replaced: Vec::new(), edited: Vec::new() };
        let writes = writes(call, content);
        if call.name != "read" && !writes {
            return fact;
        }
        let Ok(arguments) = serde_json::from_str::<Value>(&call.arguments) else { return fact };
        let path = path_of(&arguments);
        match call.name.as_str() {
            "read" => {
                // The lines it shows, not those it asked for: a long file comes in parts.
                let number = |line: &str| line.split_once('\t')?.0.trim().parse::<usize>().ok();
                let (first, last) = (content.lines().find_map(number), content.lines().rev().find_map(number));
                fact.read = path.zip(first).zip(last).map(|((path, first), last)| (path, first, last));
            }
            "write" => fact.replaced.extend(path),
            _ => {
                let changes = arguments.get("changes").and_then(Value::as_array).into_iter().flatten();
                let (edits, anew): (Vec<_>, Vec<_>) =
                    changes.partition(|change| change.get("op").is_none_or(|op| op == "edit"));
                fact.replaced.extend(anew.into_iter().filter_map(path_of));
                fact.edited.extend(path.into_iter().chain(edits.into_iter().filter_map(path_of)));
            }
        }
        fact
    }

    /// Whether the result shows a file.
    fn is_file(&self) -> bool {
        self.read.is_some()
    }
}

/// Whether `call`, answered with `content`, changed files.
fn writes(call: &ToolCall, content: &str) -> bool {
    WRITERS.contains(&call.name.as_str()) && WRITTEN.iter().any(|start| content.starts_with(start))
}

/// The file a call or a change of `apply_patch` is about, under any name the tools take for the
/// argument.
fn path_of(arguments: &Value) -> Option<String> {
    let path = ["path", "file_path", "filePath"].iter().find_map(|key| arguments.get(key)?.as_str())?;
    Some(path.trim().trim_start_matches("./").to_owned())
}

fn is_answer(message: &ChatMessage) -> bool {
    matches!(message, ChatMessage::Assistant { .. })
}

fn result(message: &ChatMessage) -> Option<&str> {
    match message {
        ChatMessage::Tool { content, .. } => Some(content),
        ChatMessage::User { .. } | ChatMessage::Assistant { .. } => None,
    }
}

/// `message`, a tool's result, with `content` in place of what it says.
fn with_result(message: &ChatMessage, content: String) -> ChatMessage {
    let mut message = message.clone();
    if let ChatMessage::Tool { content: old, .. } = &mut message {
        *old = content;
    }
    message
}

/// A long result as a line, which is short, as a long session has many. `full` is the result as it
/// was before its middle was left out, if it was.
fn left_out(message: &ChatMessage, full: &ChatMessage) -> Option<ChatMessage> {
    result(message).filter(|content| content.len() > SMALL || content.starts_with(outline::START))?;
    let long = result(full)?.chars().count();
    Some(with_result(message, format!("[andaime] {long} characters left out. Call again if you need them.")))
}

/// An answer without the texts it wrote into files. `after` are the messages after it: the text of
/// a call that failed is nowhere else, so it stays.
fn without_contents(message: &ChatMessage, after: &[ChatMessage]) -> Option<ChatMessage> {
    with_calls(message, SMALL_ARGUMENT, |call, text| {
        let written = after.iter().take_while(|m| !is_answer(m)).any(
            |m| matches!(m, ChatMessage::Tool { call_id, content, .. } if *call_id == call.id && writes(call, content)),
        );
        written.then(|| format!("{}{}{}", NOTE.0, text.chars().count(), NOTE.1))
    })
}

/// An answer with only the start and the end of its long texts, those in its calls included.
fn with_ends(message: &ChatMessage) -> Option<ChatMessage> {
    let calls = with_calls(message, SMALL, |_, text| Some(ends(text, SMALL, "")));
    let ChatMessage::Assistant { text: Some(long), .. } = message else { return calls };
    if long.len() <= SMALL {
        return calls;
    }
    let mut message = calls.unwrap_or_else(|| message.clone());
    if let ChatMessage::Assistant { text, .. } = &mut message {
        *text = Some(ends(long, SMALL, ""));
    }
    Some(message)
}

/// An answer in which every text of more than `long` bytes in a call's arguments is what
/// `how(call, text)` makes of it, if anything; `None` for a message without such a call.
fn with_calls(
    message: &ChatMessage,
    long: usize,
    how: impl Fn(&ToolCall, &str) -> Option<String>,
) -> Option<ChatMessage> {
    let is_long = |call: &ToolCall| call.arguments.len() > long;
    if !matches!(message, ChatMessage::Assistant { tool_calls, .. } if tool_calls.iter().any(is_long)) {
        return None;
    }
    let mut message = message.clone();
    let ChatMessage::Assistant { tool_calls, .. } = &mut message else { return None };
    for call in tool_calls.iter_mut().filter(|call| is_long(call)) {
        let Ok(mut arguments) = serde_json::from_str::<Value>(&call.arguments) else { continue };
        rewrite(&mut arguments, &|text| if text.len() > long { how(call, text) } else { None });
        call.arguments = arguments.to_string();
    }
    Some(message)
}

/// Puts `how(text)` in place of every text in `value` it gives one for.
fn rewrite(value: &mut Value, how: &impl Fn(&str) -> Option<String>) {
    match value {
        Value::String(text) => {
            if let Some(new) = how(text) {
                *text = new;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| rewrite(item, how)),
        Value::Object(fields) => fields.values_mut().for_each(|field| rewrite(field, how)),
        _ => {}
    }
}

/// The most bytes each of the results of `lengths` (sorted) may keep so that together they lose
/// `over` bytes: the longest give up the most.
fn most_each(lengths: &[usize], over: usize) -> usize {
    let mut room = lengths.iter().sum::<usize>().saturating_sub(over);
    for (i, length) in lengths.iter().enumerate() {
        let share = room / (lengths.len() - i);
        if *length > share {
            return share.max(SMALL);
        }
        room -= length;
    }
    usize::MAX
}

/// The start and the end of `text`, with a line between them for what is left out and `hint`
/// after it, in at most `most` bytes.
fn ends(text: &str, most: usize, hint: &str) -> String {
    let half = most.saturating_sub(160) / 2;
    let mut head = half.min(text.len());
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len().saturating_sub(half).max(head);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let part = |range: Range<usize>| text.get(range).unwrap_or_default();
    let (start, middle, end) = (part(0..head), part(head..tail), part(tail..text.len()));
    let left_out = middle.chars().count();
    format!("{start}\n[andaime] {left_out} characters are left out here to keep the request short.{hint}\n{end}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// One call: its id, tool and arguments.
    type Call<'a> = (&'a str, &'a str, Value);

    fn answer(calls: &[Call<'_>]) -> ChatMessage {
        ChatMessage::Assistant {
            reasoning: Some("thought ".repeat(500)),
            text: None,
            tool_calls: calls
                .iter()
                .map(|(id, name, arguments)| ToolCall {
                    id: (*id).into(),
                    name: (*name).into(),
                    arguments: arguments.to_string(),
                })
                .collect(),
        }
    }

    /// A turn with one call and its result.
    fn turn(id: &str, name: &str, arguments: Value, result: impl Into<String>) -> [ChatMessage; 2] {
        [answer(&[(id, name, arguments)]), ChatMessage::tool_text(id, result.into())]
    }

    /// Lines `from` to `to` of a file as `read` shows them, 108 bytes each.
    fn lines(from: usize, to: usize) -> String {
        (from..=to).map(|n| format!("{n:>6}\t{}\n", "x".repeat(100))).collect()
    }

    fn read(id: &str, path: &str, from: usize, to: usize) -> [ChatMessage; 2] {
        turn(id, "read", json!({"path": path, "offset": from}), lines(from, to))
    }

    fn talk(turns: &[[ChatMessage; 2]]) -> Vec<ChatMessage> {
        std::iter::once(ChatMessage::user_text("the task")).chain(turns.iter().flatten().cloned()).collect()
    }

    /// `messages` shortened by `over` bytes in one step, as when only the newest made them too long.
    fn by(over: usize, messages: &[ChatMessage]) -> Vec<ChatMessage> {
        let all = bytes_of(messages);
        let mut request = Shortened::new(messages, all);
        request.shorten(messages.len(), all - over, all - over);
        assert_eq!(request.size, bytes_of(&request.out));
        request.out
    }

    fn contents(messages: &[ChatMessage]) -> Vec<&str> {
        messages.iter().filter_map(result).collect()
    }

    fn arguments(message: &ChatMessage) -> Vec<Value> {
        let ChatMessage::Assistant { tool_calls, .. } = message else { panic!("{message:?}") };
        tool_calls.iter().map(|call| serde_json::from_str(&call.arguments).expect("valid JSON")).collect()
    }

    #[test]
    fn the_oldest_results_go_first_and_only_as_many_as_needed() {
        let messages = talk(&[
            turn("1", "shell", json!({"command": "a"}), "x".repeat(20_000)),
            turn("2", "shell", json!({"command": "b"}), "x".repeat(100)),
            turn("3", "shell", json!({"command": "c"}), "x".repeat(20_000)),
            turn("4", "shell", json!({"command": "d"}), "x".repeat(20_000)),
        ]);
        let bytes = bytes_of(&messages);
        assert!(bytes < 61_000, "reasoning is not counted: {bytes}");
        assert_eq!(fit(messages.clone(), 0, bytes).unwrap(), messages, "nothing to do");

        let fitted = fit(messages.clone(), 5_000, bytes).unwrap();
        let shown = contents(&fitted);
        assert!(shown[0].contains("20000 characters left out."), "{}", shown[0]);
        assert_eq!((shown[1].len(), shown[2].len(), shown[3].len()), (100, 20_000, 20_000));
        assert_eq!(fitted[0], messages[0], "the task stays");
        assert_eq!(fitted.len(), messages.len(), "every call keeps its result");

        // The newest result gives up its middle only once every older one is gone.
        let fitted = fit(messages, 0, 15_000).unwrap();
        let shown = contents(&fitted);
        assert!(shown[2].contains("20000 characters left out."));
        assert!(shown[3].starts_with("xxx") && shown[3].ends_with("xxx"));
        assert!(shown[3].contains("characters are left out here"), "{}", shown[3].len());
        assert!((14_000..=15_000).contains(&bytes_of(&fitted)), "{}", bytes_of(&fitted));
    }

    #[test]
    fn what_later_calls_replaced_goes_before_anything_else() {
        let delete = json!({"changes": [{"op": "delete", "path": "src/c.rs"}, {"op": "edit", "path": "src/b.rs"}]});
        let messages = talk(&[
            turn("1", "shell", json!({"command": "ls"}), "old and long ".repeat(500)),
            read("2", "src/a.rs", 1, 50),
            read("3", "./src/a.rs", 40, 90),
            read("4", "src/b.rs", 1, 50),
            read("5", "src/c.rs", 1, 50),
            read("6", "src/d.rs", 7, 50),
            turn("7", "shell", json!({"command": "npm test"}), "3 tests fail ".repeat(100)),
            turn("8", "write", json!({"path": "src/d.rs", "content": "short"}), "Updated src/d.rs (1 line)."),
            turn("9", "apply_patch", delete, "Applied 2 changes:"),
            turn("10", "shell", json!({"command": "npm test"}), "2 tests fail ".repeat(100)),
            read("11", "src/a.rs", 1, 60),
        ]);
        let fitted = by(1, &messages);
        let gone: Vec<usize> = contents(&fitted)
            .iter()
            .enumerate()
            .filter(|(_, content)| content.contains("a later call of yours replaced this"))
            .map(|(at, _)| at)
            .collect();
        // Lines read again, a file removed, one written anew, and the tests that ran again. Not the
        // lines 61 to 90, nor a file that was only edited.
        assert_eq!(gone, [1, 4, 5, 6]);
        assert_eq!(newest_files(&messages), [21, 7], "the last read, and the one of b.rs");
        assert_eq!(fitted.iter().zip(&messages).filter(|(a, b)| a != b).count(), gone.len(), "the rest is whole");
    }

    #[test]
    fn what_is_on_the_disk_goes_next_then_old_output_then_the_files_it_read() {
        let patch = json!({"changes": [
            {"op": "edit", "path": "src/b.rs", "old_string": "x".repeat(900), "new_string": "y".repeat(900)},
            {"op": "move", "path": "src/c.rs", "to": "src/d.rs"},
        ]});
        let messages = talk(&[
            read("1", "src/a.rs", 1, 50),
            turn("2", "write", json!({"path": "src/new.rs", "content": "w\n".repeat(4_000)}), "Created src/new.rs."),
            turn("3", "shell", json!({"command": "ls"}), "o".repeat(5_000)),
            turn("4", "apply_patch", patch, "Applied 2 changes:\n1. edited src/b.rs (+1 -1)"),
            turn("5", "write", json!({"path": "no/a.rs", "content": "f".repeat(5_000)}), "Error: outside the lease"),
            turn("6", "shell", json!({"command": "npm test"}), "e".repeat(4_000)),
            read("7", "src/b.rs", 1, 50),
            turn("8", "shell", json!({"command": "git diff"}), "ok"),
        ]);
        let fitted = by(10_000, &messages);
        assert_eq!(
            arguments(&fitted[3]),
            [json!({"path": "src/new.rs", "content": "[andaime: 8000 characters left out; they are in the file]"})]
        );
        assert_eq!(fitted.iter().zip(&messages).filter(|(a, b)| a != b).count(), 1, "that is enough");

        // Then old output, though the file it read is older; and that before a test that just failed.
        let shown = |fitted: &[ChatMessage]| -> Vec<bool> {
            [0, 2, 5, 6].iter().map(|at| contents(fitted)[*at].contains("left out. Call again")).collect()
        };
        assert_eq!(shown(&by(16_000, &messages)), [false, true, false, false]);
        assert_eq!(shown(&by(20_000, &messages)), [true, true, false, false]);
        assert_eq!(shown(&by(25_000, &messages)), [true, true, true, false]);

        // As short as it gets: a text that no file has keeps its ends, and every call its result.
        let least = shortest(&messages);
        assert_eq!(least.len(), messages.len());
        let changes = &arguments(&least[7])[0]["changes"];
        assert_eq!((&changes[0]["path"], &changes[1]["to"]), (&json!("src/b.rs"), &json!("src/d.rs")));
        assert!(has_note(&changes[0]["old_string"]) && has_note(&changes[0]["new_string"]));
        let failed = arguments(&least[9])[0]["content"].as_str().unwrap().to_owned();
        assert!(failed.starts_with("fff") && failed.ends_with("fff") && failed.len() <= SMALL, "{failed}");
        assert!(bytes_of(&least) < 2_000, "{}", bytes_of(&least));
    }

    /// A file of 60 functions, about 6,000 bytes, as `read` shows it.
    fn source(id: &str, path: &str) -> [ChatMessage; 2] {
        let lines = (1..=120).map(|n| {
            if n % 2 == 1 { format!("{n:>6}\tdef f{n}():\n") } else { format!("{n:>6}\t    {}\n", "x".repeat(80)) }
        });
        turn(id, "read", json!({"path": path}), lines.collect::<String>())
    }

    #[test]
    fn a_file_that_goes_leaves_what_it_defines_and_then_a_line() {
        let messages = talk(&[source("1", "a.py"), source("2", "b.py"), source("3", "c.py"), source("4", "d.py")]);
        let fitted = by(8_000, &messages);
        let shown = contents(&fitted);
        for (at, path) in [(0, "a.py"), (1, "b.py")] {
            assert!(shown[at].starts_with(outline::START) && shown[at].contains(path), "{}", shown[at]);
            assert!(shown[at].contains("\n1\tdef f1():") && shown[at].len() < 1_600, "{}", shown[at]);
        }
        assert_eq!((shown[2], shown[3]), (contents(&messages)[2], contents(&messages)[3]));
        // The outlines go too when even they are too much, the oldest first.
        let fitted = by(bytes_of(&messages) - 8_500, &messages);
        let shown = contents(&fitted);
        assert!(shown[0].contains("left out. Call again") && shown[2].starts_with(outline::START), "{shown:?}");
        let least = shortest(&messages);
        assert!(contents(&least)[..3].iter().all(|shown| shown.contains("left out. Call again")));
    }

    #[test]
    fn an_agent_that_reads_the_same_in_circles_is_told_so() {
        let files = ["a.py", "b.py", "c.py", "d.py"];
        let mut turns: Vec<_> = (0..12).map(|n| source(&format!("c{n}"), files[n % 4])).collect();
        let advised = |turns: &[[ChatMessage; 2]], limit: usize| -> Vec<usize> {
            let fitted = fit(talk(turns), 0, limit).unwrap();
            assert!(bytes_of(&fitted) <= limit);
            let circles = |shown: &&str| shown.contains("and it has not changed");
            contents(&fitted).iter().enumerate().filter(|(_, shown)| circles(shown)).map(|(at, _)| at).collect()
        };
        assert!(!in_circles(&talk(&turns[..11])) && in_circles(&talk(&turns)), "the third time for each of four files");
        let sent = fit(talk(&turns), 0, 20_000).unwrap();
        assert!(contents(&sent)[11].contains("You have read this 3 times"), "{}", contents(&sent)[11]);
        assert!(advised(&turns, 200_000).is_empty(), "all of it fits");
        // An edit makes it worth another look.
        let edit = json!({"path": "a.py", "old_string": "x", "new_string": "y"});
        turns.push(turn("e", "edit", edit, "Edited a.py: 1 replacement at line 3."));
        turns.push(source("again", "a.py"));
        assert!(!advised(&turns, 20_000).contains(&13));
    }

    #[test]
    fn a_long_text_of_the_newest_answer_goes_before_what_no_model_has_seen() {
        let page = json!({"path": "src/page.tsx", "content": "p".repeat(40_000)});
        let mut messages = talk(&[turn("1", "write", page.clone(), "Created src/page.tsx.")]);
        assert_eq!(arguments(&fit(messages.clone(), 0, 41_000).unwrap()[1])[0], page);
        let fitted = fit(messages.clone(), 0, 30_000).unwrap();
        assert!(has_note(&arguments(&fitted[1])[0]), "it is on the disk");

        messages.pop();
        messages.push(ChatMessage::tool_text("1", "Error: the disk is full"));
        if let ChatMessage::Assistant { text, .. } = &mut messages[1] {
            *text = Some("t".repeat(20_000));
        }
        let fitted = fit(messages, 0, 30_000).unwrap();
        let ChatMessage::Assistant { text: Some(text), .. } = &fitted[1] else { panic!() };
        assert!(text.contains("characters are left out here") && text.len() <= SMALL);
        assert_eq!(contents(&fitted), ["Error: the disk is full"]);
    }

    #[test]
    fn a_growing_conversation_keeps_its_start_the_same_over_several_turns() {
        // An agent that reads, changes and tests: about 4,000 bytes a turn, in room for 45,000.
        let turns: Vec<[ChatMessage; 2]> = (0..60)
            .map(|n| {
                let (id, file) = (format!("c{n}"), format!("src/{}.rs", n % 7));
                match n % 3 {
                    0 => read(&id, &file, 1, 70),
                    1 => {
                        let edit = json!({"path": file, "old_string": "a".repeat(700), "new_string": "b".repeat(700)});
                        turn(&id, "edit", edit, format!("Edited {file}: 1 replacement at line 3."))
                    }
                    _ => turn(&id, "shell", json!({"command": format!("npm test {n}")}), "t".repeat(3_000)),
                }
            })
            .collect();
        let (fixed, limit) = (40_000, 85_000);
        let mut before = Vec::new();
        let mut anew = 0;
        for n in 1..=turns.len() {
            let sent = fit(talk(&turns[..n]), fixed, limit).unwrap();
            assert!(fixed + bytes_of(&sent) <= limit);
            assert_eq!(contents(&sent).last(), contents(&talk(&turns[..n])).last(), "the newest stays whole");
            anew += usize::from(!sent.starts_with(&before));
            before = sent;
        }
        assert!((3..=60 / 3).contains(&anew), "the start changed {anew} times in 60 turns");
    }

    #[test]
    fn of_several_new_results_the_longest_give_up_the_most() {
        let calls: Vec<Call<'_>> = ["1", "2", "3"].map(|id| (id, "shell", json!({"command": id}))).to_vec();
        let messages = vec![
            ChatMessage::user_text("task"),
            answer(&calls),
            ChatMessage::tool_text("1", "x".repeat(5_000)),
            ChatMessage::tool_text("2", "x".repeat(90_000)),
            ChatMessage::tool_text("3", "x".repeat(40_000)),
        ];
        let fitted = fit(messages, 0, 65_000).unwrap();
        let lengths: Vec<usize> = contents(&fitted).iter().map(|c| c.len()).collect();
        assert_eq!(lengths[0], 5_000);
        assert!(lengths[1].abs_diff(lengths[2]) < 20, "{lengths:?}");
        assert!((64_000..=65_000).contains(&bytes_of(&fitted)), "{lengths:?}");
    }

    #[test]
    fn a_request_whose_task_is_too_long_does_not_fit() {
        let mut messages = talk(&[read("1", "a", 1, 80), read("2", "b", 1, 80)]);
        messages[0] = ChatMessage::user_text("t".repeat(50_000));
        assert_eq!(fit(messages.clone(), 0, 50_000), None);
        assert_eq!(fit(messages.clone(), 50_000, 100_000), None);
        assert!(fit(messages.clone(), 0, 51_500).is_some());
        assert!((50_500..51_500).contains(&bytes_of(&shortest(&messages))));
        assert_eq!(fit(vec![messages[0].clone()], 0, 40_000), None);
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        for size in 4_990..5_010 {
            let text = "é✓".repeat(size);
            let cut = ends(&text, 4_000, " Ask for that part alone if you need it.");
            assert!(cut.len() <= 4_000 && cut.starts_with('é') && cut.ends_with('✓'), "{}", cut.len());
        }
        assert!(ends(&"y".repeat(5_000), 10, "").contains("5000 characters"));
    }

    #[test]
    fn only_a_text_that_is_the_note_counts_as_one() {
        let note = format!("{}8661{}", NOTE.0, NOTE.1);
        assert!(has_note(&json!({"path": "a", "content": format!("{note}\n")})));
        assert!(has_note(&json!({"changes": [{"op": "write", "path": "a", "content": note.clone()}]})));
        assert!(!has_note(&json!({"path": "a", "content": format!("a file about {note} and more")})));
        assert!(!has_note(&json!({"path": "a", "limit": 3})));
    }
}
