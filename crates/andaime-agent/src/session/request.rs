//! The request of a turn: its messages, its size, and whether an answer was cut off.

use super::routes::{ModelRoute, RouteKey, route_key};
use super::{Ctl, Session};
use crate::ladder::{BadKind, Retry};
use crate::reply::Bad;
use crate::slots::SchedulerSlots;
use crate::talk::Prompt;
use crate::{pictures, reach, reply, shorten};
use andaime_core::{ChatMessage, ChatRequest, ContentPart, ToolChoice};
use andaime_provider::{Ceiling, estimate_prompt_tokens_for};
use std::sync::Arc;

/// The largest answer a retry may ask for after an answer was cut off.
const MAX_TOKENS_CEILING: u32 = 32_768;

impl Session {
    /// The request before a route is chosen: its model and max_tokens are filled in per route.
    pub(super) fn base_request(&self, retry: &Retry) -> ChatRequest {
        let mut messages = self.messages();
        if let Some(nudge) = retry.nudge {
            messages.push(ChatMessage::user_text(format!("[andaime] {}", nudge.text())));
        }
        ChatRequest {
            model: String::new(),
            system: self.spec.system.clone(),
            messages,
            tools: self.spec.tools.clone(),
            max_tokens: None,
            temperature: None,
            tool_choice: if retry.force_tool { ToolChoice::Required } else { ToolChoice::Auto },
        }
    }

    /// The messages of `base` as `route` takes them: the tools' pictures laid out, then all of it
    /// shortened to what the route gives its model whole. The order matters, since the lines of
    /// the pictures are text as well. `None` when they cannot be made short enough: the model
    /// would see only the end of them, so they are never sent.
    pub(super) fn messages_for(base: &ChatRequest, route: &ModelRoute) -> Option<Vec<ChatMessage>> {
        let messages = pictures::lay_out(&base.messages, route.accepts_images);
        let replays_reasoning = route.replays_reasoning(&base.tools);
        match route.breaker.reach().limit() {
            Some(limit) => shorten::fit(messages, reach::fixed_bytes(base), limit, replays_reasoning),
            None => Some(messages),
        }
    }

    /// The request for `route`: its model and answer limit, and the messages as it takes them.
    pub(super) fn request_with(base: &ChatRequest, route: &ModelRoute, max_tokens: u32) -> Option<ChatRequest> {
        Some(ChatRequest {
            model: route.model.clone(),
            system: base.system.clone(),
            messages: Self::messages_for(base, route)?,
            tools: base.tools.clone(),
            max_tokens: Some(max_tokens),
            temperature: base.temperature,
            tool_choice: base.tool_choice.clone(),
        })
    }

    pub(super) fn output_tokens(route: &ModelRoute, retry: &Retry) -> u32 {
        if retry.more_tokens { route.max_tokens.saturating_mul(2).min(MAX_TOKENS_CEILING) } else { route.max_tokens }
    }

    /// Tokens of the prompt of `req` on `route`: the rough count (replayed reasoning counted only
    /// when the route sends it), corrected by what the last one on this route came to when that
    /// was more.
    pub(super) fn prompt_tokens(&self, req: &ChatRequest, route: &ModelRoute) -> u64 {
        let rough = estimate_prompt_tokens_for(req, route.provider.sends_reasoning());
        match self.counted.get(&route.counted_key()) {
            Some(&(taken_for, came_to)) if came_to > taken_for => {
                rough.saturating_mul(came_to).div_ceil(taken_for.max(1))
            }
            _ => rough,
        }
    }

    /// Where a request to `route` takes its stream.
    pub(super) fn slots(&self, route: &ModelRoute, ctl: &Ctl) -> SchedulerSlots {
        SchedulerSlots::new(Arc::clone(&route.scheduler), self.ticket(), ctl.stop.clone(), ctl.gate.clone())
    }

    /// Whether `route` has given no reason lately to go there last.
    pub(super) fn no_worse(&self, route: &ModelRoute) -> bool {
        let key = route_key(route);
        !self.unusable.contains(&key) && self.recent_failures(&key) == 0 && self.route_penalty(&key) == 0
    }

    /// Tells the route's [`Reach`](crate::Reach) how much of a request the model was given. When it
    /// was only a part, the answer is worth nothing, whatever it says: the bad turn to record.
    pub(super) fn was_cut(&self, route: &ModelRoute, sent: Sent, collected: &reply::Collected) -> Option<Bad> {
        let given = collected.prompt_tokens();
        // Pictures are tokens as well, so a prompt with some that looks whole says nothing.
        if sent.pictures && !reach::is_cut(sent.bytes, given) {
            return None;
        }
        let sent = sent.bytes;
        if !route.breaker.reach().saw(sent, given) {
            return None;
        }
        let limit = route.breaker.reach().limit().unwrap_or(sent);
        tracing::warn!(
            agent = %self.spec.agent,
            provider = %route.provider.id(),
            model = %route.model,
            sent,
            given_tokens = given,
            limit,
            "the provider gave the model only part of the prompt: requests on this route are kept shorter for now"
        );
        Some(Bad {
            // Within the lowest limit there is: a retry would send the same again, and get the same.
            kind: if sent <= limit { BadKind::Overflow } else { BadKind::Cut },
            detail: format!(
                "the provider gave the model only {given} tokens of a prompt of {sent} characters; requests on this \
                 route now stay below {limit}"
            ),
            retry_after: None,
            usage: None,
        })
    }

    /// Whether the model was given less of the talk than for the answer before, though more was sent: what
    /// [`was_cut`](Self::was_cut) cannot tell from one request alone. The bad turn to record.
    pub(super) fn lost_a_part(&mut self, route: &ModelRoute, sent: Sent, collected: &reply::Collected) -> Option<Bad> {
        // Pictures are tokens too, and a request that was shortened for its route is no continuation.
        if sent.pictures || route.breaker.reach().limit().is_some() {
            self.talk.forget(&route.model);
            return None;
        }
        let given = collected.prompt_tokens();
        let (kind, expected) = match self.talk.saw(&route.model, sent.bytes, given) {
            Prompt::Whole => return None,
            Prompt::Doubtful { expected } => (BadKind::Cut, expected),
            Prompt::Short { expected } => (BadKind::Overflow, expected),
        };
        tracing::warn!(
            agent = %self.spec.agent,
            provider = %route.provider.id(),
            model = %route.model,
            sent = sent.bytes,
            given_tokens = given,
            expected_tokens = expected,
            again = kind == BadKind::Overflow,
            "the provider counted fewer tokens than for the answer before, though more was sent: the answer is thrown away"
        );
        Some(Bad {
            kind,
            detail: format!(
                "the provider counted {given} tokens of a prompt that has at least {expected}, as the answer before showed"
            ),
            retry_after: None,
            usage: None,
        })
    }
}

/// What a request had, to tell from its answer whether the model was given all of it.
#[derive(Clone, Copy)]
pub(super) struct Sent {
    bytes: usize,
    /// Whether it showed pictures.
    pub(super) pictures: bool,
}

impl Sent {
    pub(super) fn of(route: &ModelRoute, req: &ChatRequest) -> Self {
        let picture = |p: &ContentPart| !matches!(p, ContentPart::Text { .. });
        let pictures =
            req.messages.iter().any(|m| matches!(m, ChatMessage::User { content } if content.iter().any(picture)));
        let replays_reasoning = route.replays_reasoning(&req.tools);
        Self { bytes: reach::text_bytes(req, replays_reasoning), pictures }
    }
}

/// A request on its way to a route: what its answer is held against.
pub(super) struct Asked<'a> {
    pub(super) route: &'a ModelRoute,
    pub(super) key: RouteKey,
    /// The most it can be billed.
    pub(super) ceiling: Ceiling,
    pub(super) sent: Sent,
}

impl<'a> Asked<'a> {
    pub(super) fn of(route: &'a ModelRoute, req: &ChatRequest) -> Self {
        Self {
            route,
            key: route_key(route),
            ceiling: Ceiling::of_for(req, route.provider.sends_reasoning()),
            sent: Sent::of(route, req),
        }
    }
}

/// Whether a person attached a picture: only a model that takes pictures can answer then.
pub(super) fn request_needs_images(req: &ChatRequest) -> bool {
    messages_have_images(&req.messages)
}

pub(super) fn messages_have_images(messages: &[ChatMessage]) -> bool {
    messages.iter().any(|m| match m {
        ChatMessage::User { content } => content.iter().any(|p| matches!(p, ContentPart::Image { .. })),
        _ => false,
    })
}

pub(super) fn text_of(content: &[ContentPart]) -> String {
    content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.as_str()),
            ContentPart::Image { .. } | ContentPart::Picture(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
